//! Whether a failed restore may still fall back to the compiler.
use anyhow::{ensure, Result};
use std::{
    io,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::ExitStatus,
};
pub(super) enum Completion {
    Ready,
    Installing(Vec<PathBuf>),
}
impl Completion {
    pub fn attempting_restore(&mut self, out: &Path, names: &[String]) -> Result<()> {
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
    pub fn finish(
        self,
        attempt: Result<Option<i32>>,
        fallback: impl FnOnce() -> io::Error,
    ) -> io::Result<i32> {
        if let Ok(Some(rc)) = attempt {
            return Ok(rc);
        }
        if let Self::Installing(slots) = self {
            if slots.iter().any(|p| !missing(p)) {
                return Err(io::Error::other(
                    "uncertain restore exposure; discard target",
                ));
            }
        }
        if let Err(e) = attempt {
            super::editable::installed_event(
                serde_json::json!({"phase":"local_exec_attempt","reason":e.to_string()}),
            );
        }
        Err(fallback())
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
