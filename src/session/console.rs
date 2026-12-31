//! While Cargo runs: the console sends Ctrl-C to Cargo too, so Kiri waits for its end.
use anyhow::{ensure, Result};
use std::{ffi::OsString, process::Command};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

pub(super) struct Cancelled;
impl Cancelled {
    pub(super) fn watch(_cargo: u32) -> Result<Self> {
        unsafe extern "system" fn wait(_event: u32) -> i32 {
            1
        }
        ensure!(
            unsafe { SetConsoleCtrlHandler(Some(wait), 1) } != 0,
            std::io::Error::last_os_error()
        );
        Ok(Self)
    }
    /// Whether Kiri should end at once.
    pub(super) fn finish(self) -> bool {
        false
    }
}

/// There are no sessions on Windows yet.
pub(super) struct Attached;
impl Attached {
    pub(super) fn new(cargo: &mut Command, args: &[OsString]) -> Self {
        cargo.args(args);
        Self
    }
    pub(super) fn start(&mut self, _cargo: u32) {}
    pub(super) fn finish(self, _succeeded: bool) {}
}
