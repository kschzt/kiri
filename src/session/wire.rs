//! What the session and the processes that Cargo starts say to each other.
use super::server::{named, reach, tell};
use crate::worker::{
    executor::{local, Request},
    print, Streams,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    os::unix::{net::UnixStream, process::ExitStatusExt},
    process::ExitStatus,
};

/// Names the socket of a `kiri` command's session to the processes below it.
pub const ENDPOINT: &str = "KIRI_SESSION";

#[derive(Serialize, Deserialize)]
pub enum Ask {
    Do(Request),
    /// Cargo has just started and asks this compiler for its version. Nobody waits for an
    /// answer.
    Compiler(Request),
    /// The build has ended. The answer is what to tell the user and how many results are not
    /// stored yet, and when they are, what else to tell.
    End,
    /// This machine may be gone soon. If the build has ended, store everything now, and hang up
    /// after that.
    Finish,
}
#[derive(Serialize, Deserialize)]
pub enum Reply {
    /// There is no result: run this and send its exit status, both streams and what it took.
    Run(Request),
    /// The raw exit status. What a restored command printed is not printed yet, nor is
    /// Kiri's own line for the user.
    Done(i32, Option<Streams>, String),
    /// Its results are not reused: Cargo's process runs it.
    NotReused,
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
/// Let the session do `request`. None: run it as it is. There is no session, it went away
/// before anything ran, or it does not reuse the results of such commands.
pub fn ask(request: &Request) -> Option<ExitStatus> {
    let mut session = reach()?;
    send(&mut session, &Ask::Do(request.clone())).ok()?;
    let mut ran = None;
    loop {
        match recv(&mut session) {
            Ok(Reply::Run(request)) => {
                let run = local(&request).ok()?;
                ran = Some(run.status);
                let run = (run.status.into_raw(), run.stdout, run.stderr, run.cost);
                // If the session is gone, the result is only not stored.
                let _ = send(&mut session, &run);
            }
            Ok(Reply::Done(status, restored, said)) => {
                restored.map_or(Ok(()), |s| print(&s)).ok()?;
                tell(&said);
                return Some(ExitStatus::from_raw(status));
            }
            Ok(Reply::NotReused) => return None,
            Err(_) => return ran,
        }
    }
}
