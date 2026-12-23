//! What the session and the processes that Cargo starts say to each other.
use crate::worker::{
    executor::{local, Request},
    print, Streams,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    os::unix::{net::UnixStream, process::ExitStatusExt},
    path::Path,
    process::ExitStatus,
};

/// Names the session's socket to the processes that Cargo starts.
pub const ENDPOINT: &str = "KIRI_SESSION";

#[derive(Serialize, Deserialize)]
pub enum Reply {
    /// There is no result: run this and send its exit status, both streams and what it took.
    Run(Request),
    /// The raw exit status, and what the command said if nobody has printed it yet.
    Done(i32, Option<Streams>),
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

/// Let the session do `request`. None: there is no session, or it went away before
/// anything ran. Some(None): it does not reuse the results of such commands.
pub fn ask(request: &Request) -> Option<Option<ExitStatus>> {
    let mut session = UnixStream::connect(Path::new(request.var(ENDPOINT)?)).ok()?;
    send(&mut session, request).ok()?;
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
            Ok(Reply::Done(status, unsaid)) => {
                unsaid.map_or(Ok(()), |s| print(&s)).ok()?;
                return Some(Some(ExitStatus::from_raw(status)));
            }
            Ok(Reply::NotReused) => return Some(None),
            Err(_) => return ran.map(Some),
        }
    }
}
