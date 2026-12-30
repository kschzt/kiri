//! What the session and the processes that Cargo starts say to each other.
use super::{
    server::{named, reach, tell},
    turns::Shared,
};
use crate::process::Process;
use crate::worker::{
    executor::{local, Cost, Request},
    print, Streams,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    os::unix::{net::UnixStream, process::ExitStatusExt},
    path::PathBuf,
    process::ExitStatus,
};

/// Names the socket of a `kiri` command's session to the processes below it.
pub const ENDPOINT: &str = "KIRI_SESSION";

#[derive(Serialize, Deserialize)]
pub enum Ask {
    Do(Request),
    /// Before Cargo starts with this command: is everything stored that it builds in this target
    /// folder, which has nothing yet? The answer is whether it is there now.
    Whole(Request, PathBuf),
    /// Cargo runs. Nobody waits for an answer.
    Started(Process),
    /// Cargo has just started and asks this compiler for its version. Nobody waits for an
    /// answer.
    Compiler(Request),
    /// Cargo starts rustdoc for doctests. The answer is what to start so that Kiri sees their
    /// compiles, or None.
    Rustdoc(Request),
    /// The build has ended. The answer is what to tell the user and how many results are not
    /// stored yet, or why there was no session, and when they are, what else to tell.
    End,
    /// This machine may be gone soon. Store everything now, and then answer what else to tell.
    /// None at once: the build has not ended.
    Finish,
}
#[derive(Serialize, Deserialize)]
pub enum Reply {
    /// There is no result: run this and tell how it goes. With a job server in place of Cargo's.
    Run(Request, Option<Shared>),
    /// The raw exit status, what the command said if nobody has printed it yet, and Kiri's
    /// own line for the user.
    Done(i32, Option<Streams>, String),
    /// Its results are not reused: Cargo's process runs it. With Kiri's own line for the user.
    NotReused(String),
}
/// About a command that runs.
#[derive(Serialize, Deserialize)]
pub enum Told {
    /// The metadata is there, and Cargo starts what waited for it.
    Metadata(PathBuf),
    /// The raw exit status, both streams and what it took.
    Ended(i32, Vec<u8>, Vec<u8>, Option<Cost>),
}
pub fn send(to: &mut UnixStream, message: &impl Serialize) -> io::Result<()> {
    let body = serde_json::to_vec(message)?;
    to.write_all(&(body.len() as u64).to_be_bytes())?;
    to.write_all(&body)
}
pub fn recv<T: DeserializeOwned>(from: &mut UnixStream) -> io::Result<T> {
    let mut len = [0; 8];
    from.read_exact(&mut len)?;
    let mut body = vec![0; u64::from_be_bytes(len) as usize];
    from.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

/// If this `kiri` command has a session, let it look at the compiler while Cargo gets ready.
pub fn announce(request: &Request) {
    if let Some(mut session) = named() {
        let _ = send(&mut session, &Ask::Compiler(request.clone()));
    }
}
/// What to start in place of this rustdoc, so that the session sees what it compiles.
pub fn rustdoc(request: &Request) -> Option<Request> {
    let mut session = reach()?;
    send(&mut session, &Ask::Rustdoc(request.clone())).ok()?;
    recv(&mut session).ok()?
}
/// Let the session do `request`. None: run it as it is. There is no session, it went away
/// before anything ran, or it does not reuse the results of such commands.
pub fn ask(request: &Request) -> Option<ExitStatus> {
    let mut session = reach()?;
    send(&mut session, &Ask::Do(request.clone())).ok()?;
    let mut ran = None;
    loop {
        match recv(&mut session) {
            Ok(Reply::Run(mut request, shared)) => {
                let _open = shared.and_then(|s| s.join(&mut request).ok());
                #[derive(Deserialize)]
                struct Artifact {
                    artifact: PathBuf,
                }
                let ready = |line: &[u8]| {
                    if let Ok(a) = serde_json::from_slice::<Artifact>(line) {
                        let _ = send(&mut session, &Told::Metadata(a.artifact));
                    }
                };
                let run = local(&request, ready).ok()?;
                ran = Some(run.status);
                let status = run.status.into_raw();
                let run = Told::Ended(status, run.stdout, run.stderr, run.cost);
                // If the session is gone, the result is only not stored.
                let _ = send(&mut session, &run);
            }
            Ok(Reply::Done(status, unsaid, said)) => {
                unsaid.map_or(Ok(()), |s| print(&s)).ok()?;
                tell(&said);
                return Some(ExitStatus::from_raw(status));
            }
            Ok(Reply::NotReused(said)) => {
                tell(&said);
                return None;
            }
            Err(_) => return ran,
        }
    }
}
