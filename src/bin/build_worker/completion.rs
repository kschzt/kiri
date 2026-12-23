//! A compiler exit is authoritative. Optional code never owns the child or
//! the only copy of a result needed by Cargo.
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output},
    rc::Rc,
};
use tempfile::TempDir;
pub(super) enum Layout {
    Native(PathBuf),
    Staged(Rc<TempDir>, PathBuf),
}
pub(super) struct Plan {
    layout: Layout,
    names: Vec<String>,
}
pub(super) struct Flight {
    child: Child,
    out: File,
    err: File,
    plan: Plan,
}
pub(super) struct Slot {
    name: String,
    file: File,
}
pub(super) struct ResultFiles {
    result: Rc<Output>,
    slots: Vec<Slot>,
    plan: Plan,
}
pub(super) enum Completion {
    Ready,
    Installing(Vec<PathBuf>),
    Running(Flight),
    Exited(ResultFiles),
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
    pub fn run(
        &mut self,
        mut cmd: Command,
        layout: Layout,
        names: &[String],
    ) -> Result<Rc<Output>> {
        ensure!(matches!(self, Self::Ready));
        let plan = Plan {
            layout,
            names: names.to_vec(),
        };
        let out = tempfile::tempfile()?;
        let err = tempfile::tempfile()?;
        cmd.stdout(out.try_clone()?).stderr(err.try_clone()?);
        fault("pre_spawn")?;
        super::app_phase::mark("compiler_spawn");
        let child = cmd.spawn()?;
        super::app_phase::mark("compiler_wait");
        #[cfg(feature = "completion-fault-controls")]
        if std::env::var("KIRI_TEST_COMPLETION_FAULT").ok().as_deref() == Some("signal_after_wait")
        {
            unsafe {
                libc::kill(child.id() as i32, libc::SIGTERM);
            }
        }
        *self = Self::Running(Flight {
            child,
            out,
            err,
            plan,
        });
        self.collect()?;
        fault("after_wait")?;
        fault("signal_after_wait")?;
        let result = match self {
            Self::Exited(r) => Rc::clone(&r.result),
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
        let cpu = super::app_phase::cpu();
        let status = loop {
            match f.child.wait() {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => break r.context("wait for original compiler")?,
            }
        };
        super::app_phase::end_cpu(cpu);
        super::app_phase::mark("collect_outputs");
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
        let dir = match &f.plan.layout {
            Layout::Native(d) => d.as_path(),
            Layout::Staged(s, _) => s.path(),
        };
        let mut slots = vec![];
        for n in &f.plan.names {
            let p = dir.join(n);
            match fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(p)
            {
                Ok(file) => {
                    ensure!(file.metadata()?.is_file(), "nonregular compiler slot");
                    slots.push(Slot {
                        name: n.clone(),
                        file,
                    })
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        *self = Self::Exited(ResultFiles {
            result,
            slots,
            plan: f.plan,
        });
        Ok(())
    }
    fn deliver(&mut self) -> Result<()> {
        super::app_phase::mark("delivery");
        let Self::Exited(r) = std::mem::replace(
            self,
            Self::Unavailable("compiler result delivery incomplete".into()),
        ) else {
            bail!("no compiler result")
        };
        let status = r.result.status;
        *self = Self::Unavailable(format!(
            "compiler status {status}, result delivery incomplete"
        ));
        let err = match &r.plan.layout {
            Layout::Native(_) => r.result.stderr.clone(),
            Layout::Staged(s, d) => super::editable::transfer::forward_diagnostics(
                &r.result.stderr,
                s.path(),
                d,
                &r.plan.names,
            ),
        };
        io::stdout().write_all(&r.result.stdout)?;
        io::stderr().write_all(&err)?;
        if let Layout::Staged(stage, out) = &r.plan.layout {
            let returns = tempfile::tempdir_in(out)?;
            let mut links = vec![];
            for mut slot in r.slots {
                let dst = out.join(&slot.name);
                let src = stage.path().join(&slot.name);
                let md = slot.file.metadata()?;
                let at = src.symlink_metadata()?;
                ensure!(
                    at.dev() == md.dev() && at.ino() == md.ino(),
                    "compiler slot replaced before delivery"
                );
                let from = if r.plan.names.first() == Some(&slot.name) {
                    let mut raw = vec![];
                    slot.file.read_to_end(&mut raw)?;
                    let tmp = returns.path().join(slot.name);
                    fs::write(
                        &tmp,
                        super::editable::transfer::forward_dep(
                            &raw,
                            stage.path(),
                            out,
                            &r.plan.names,
                        ),
                    )?;
                    fs::set_permissions(&tmp, md.permissions())?;
                    tmp
                } else {
                    src
                };
                links.push((from, dst));
            }
            for (i, (src, dst)) in links.iter().enumerate() {
                if let Err(e) = fs::hard_link(src, dst) {
                    for (s, d) in &links[..i] {
                        if fs::symlink_metadata(d)
                            .ok()
                            .zip(fs::metadata(s).ok())
                            .is_some_and(|(a, b)| a.dev() == b.dev() && a.ino() == b.ino())
                        {
                            fs::remove_file(d)?;
                        }
                    }
                    return Err(e.into());
                }
            }
        }
        *self = Self::Delivered(status);
        super::app_phase::mark("post_delivery");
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
// Deliberate errors exist only in the independently built acceptance binary.
pub(super) fn fault(stage: &str) -> Result<()> {
    #[cfg(feature = "completion-fault-controls")]
    if std::env::var("KIRI_TEST_COMPLETION_FAULT").ok().as_deref() == Some(stage) {
        bail!("control fault: {stage}")
    }
    let _ = stage;
    Ok(())
}
