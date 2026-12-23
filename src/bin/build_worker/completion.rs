//! A compiler exit is authoritative. Optional code never owns the child or
//! the only copy of a result needed by Cargo.
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::{
    fs::File,
    io::{self, Read, Seek, Write},
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output},
    rc::Rc,
};
pub(super) struct Flight {
    child: Child,
    out: File,
    err: File,
}
pub(super) enum Completion {
    Ready,
    Installing(Vec<PathBuf>),
    Running(Flight),
    Exited(Rc<Output>),
    Delivered(ExitStatus),
    Unavailable(String),
}
impl Completion {
    pub fn attempting_restore(&mut self, out: &Path, names: &[String]) -> Result<()> {
        ensure!(matches!(self, Self::Ready));
        self.record_slots(out, names)
    }
    fn record_slots(&mut self, out: &Path, names: &[String]) -> Result<()> {
        let slots: Vec<_> = names.iter().map(|n| out.join(n)).collect();
        ensure!(slots.iter().all(|p| missing(p)), "restore slot occupied");
        *self = Self::Installing(slots);
        Ok(())
    }
    pub fn restoring(&self) -> bool {
        matches!(self, Self::Installing(_))
    }
    pub fn restore_missed(&mut self) {
        *self = Self::Ready;
    }
    pub fn run(&mut self, mut cmd: Command) -> Result<Rc<Output>> {
        ensure!(matches!(self, Self::Ready));
        let out = tempfile::tempfile()?;
        let err = tempfile::tempfile()?;
        cmd.stdout(out.try_clone()?).stderr(err.try_clone()?);
        let child = cmd.spawn()?;
        *self = Self::Running(Flight { child, out, err });
        self.collect()?;
        let result = match self {
            Self::Exited(r) => Rc::clone(r),
            _ => unreachable!(),
        };
        self.deliver()?;
        Ok(result)
    }
    fn collect(&mut self) -> Result<()> {
        let Self::Running(mut f) = std::mem::replace(
            self,
            Self::Unavailable("compiler wait/capture unavailable".into()),
        ) else {
            bail!("no running compiler")
        };
        let status = loop {
            match f.child.wait() {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => break r.context("wait for original compiler")?,
            }
        };
        *self = Self::Unavailable(format!(
            "compiler status {status}, stream/output capture unavailable"
        ));
        let read = |mut f: File| -> Result<Vec<u8>> {
            f.rewind()?;
            let mut b = vec![];
            f.read_to_end(&mut b)?;
            Ok(b)
        };
        let result = Rc::new(Output {
            status,
            stdout: read(f.out)?,
            stderr: read(f.err)?,
        });
        *self = Self::Exited(result);
        Ok(())
    }
    fn deliver(&mut self) -> Result<()> {
        let Self::Exited(r) = std::mem::replace(
            self,
            Self::Unavailable("compiler result delivery incomplete".into()),
        ) else {
            bail!("no compiler result")
        };
        let status = r.status;
        *self = Self::Unavailable(format!(
            "compiler status {status}, result delivery incomplete"
        ));
        io::stdout().write_all(&r.stdout)?;
        io::stderr().write_all(&r.stderr)?;
        *self = Self::Delivered(status);
        Ok(())
    }
    pub fn finish(
        mut self,
        attempt: Result<Option<i32>>,
        fallback: impl FnOnce() -> io::Error,
    ) -> io::Result<i32> {
        if matches!(self, Self::Running(_)) {
            self.collect().map_err(io::Error::other)?;
        }
        if matches!(self, Self::Exited(_)) {
            self.deliver().map_err(io::Error::other)?;
        }
        if let Self::Delivered(status) = self {
            if let Err(ref e) = attempt {
                super::editable::installed_event(
                    serde_json::json!({"phase":"post_emit_refusal","published":false,"reason":e.to_string(),"rc":status.code(),"signal":status.signal()}),
                );
            }
            return propagate(status);
        }
        if let Self::Unavailable(ref why) = self {
            return Err(io::Error::other(format!(
                "{why}: {}",
                attempt.err().unwrap_or_else(|| anyhow!("unknown result"))
            )));
        }
        match attempt {
            Ok(Some(rc)) => Ok(rc),
            rest => {
                if let Self::Installing(slots) = self {
                    if slots.iter().any(|p| !missing(p)) {
                        return Err(io::Error::other(
                            "uncertain restore exposure; discard target",
                        ));
                    }
                }
                if let Err(e) = rest {
                    super::editable::installed_event(
                        serde_json::json!({"phase":"local_exec_attempt","reason":e.to_string()}),
                    );
                }
                Err(fallback())
            }
        }
    }
}
fn missing(p: &Path) -> bool {
    p.symlink_metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}
/// End as the compiler did: with its exit code, or by the same signal.
pub(super) fn propagate(s: ExitStatus) -> io::Result<i32> {
    if let Some(code) = s.code() {
        return Ok(code);
    }
    let sig = s
        .signal()
        .ok_or_else(|| io::Error::other("unknown compiler status"))?;
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, sig);
        libc::signal(sig, libc::SIG_DFL);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        libc::raise(sig);
    }
    // Still here: the signal is ignored for this process.
    Ok(128 + sig)
}
