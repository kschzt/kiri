//! While Cargo runs: the console sends Ctrl-C to Cargo too, so Kiri waits for its end.
use anyhow::{ensure, Result};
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
    pub(super) fn finish(self) {}
}
