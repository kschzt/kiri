//! Opt-in cache for a build script's C objects and archives.
//!
//! `cc|ar TOOL -- ARG...`. The key holds the tools, arguments, environment and
//! every file read. A command whose inputs cannot all be known runs unchanged.
use super::executor::Text;
use crate::Blob;
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
        process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const USAGE: &str = "expected cc|ar TOOL -- [ARGS...]";

/// Delegate arguments when this process was started as the native tool helper,
/// by name (a link called `kiri-native-tool`) or as `--native-tool`.
pub fn requested() -> Option<Vec<OsString>> {
    let mut args = env::args_os();
    let name = args.next().unwrap_or_default();
    let mut args = args.peekable();
    if Path::new(&name).file_name() != Some(OsStr::new("kiri-native-tool")) {
        args.next_if(|a| a == "--native-tool")?;
    }
    Some(args.collect())
}
/// Returns only for a usage error or a completed product; otherwise becomes the tool.
pub fn run(args: &[OsString]) -> io::Result<i32> {
    let [kind, tool, sep, raw @ ..] = args else {
        return Err(io::Error::other(USAGE));
    };
    if !(kind == "cc" || kind == "ar") || sep != "--" {
        return Err(io::Error::other(USAGE));
    }
    let job = Job {
        cc: kind == "cc",
        tool: Path::new(tool),
        args: raw,
    };
    let root = env::var_os("KIRI_NATIVE_CACHE_DIR").unwrap_or_default();
    if root.is_empty() {
        return Err(job.stock());
    }
    let root = PathBuf::from(root);
    let Ok(plan) = job.plan() else {
        return Err(job.stock());
    };
    if let Ok((out, err)) = plan.restore(&root) {
        return deliver(0, None, &out, &err);
    }
    // Exactly one product command. Cache errors after it must not change its verdict.
    let done = Command::new(job.tool)
        .args(raw)
        .stdin(Stdio::inherit())
        .output()?;
    if done.status.success() {
        let _ = job.publish(&root, &plan, &done.stdout, &done.stderr);
    }
    deliver(
        done.status.code().unwrap_or(1),
        done.status.signal(),
        &done.stdout,
        &done.stderr,
    )
}

struct Job<'a> {
    cc: bool,
    tool: &'a Path,
    args: &'a [OsString],
}
/// Path as named, resolved path, mode and content.
type FileId = (PathBuf, PathBuf, u32, Blob);
#[derive(PartialEq, Serialize)]
enum Inputs {
    Cc {
        text: Blob,
        headers: Vec<FileId>,
        tools: Vec<FileId>,
        specs: Blob,
    },
    Ar {
        tools: Vec<FileId>,
        members: Vec<FileId>,
    },
}
struct Plan {
    out: PathBuf,
    mode: u32,
    key: String,
    inputs: Inputs,
}
#[derive(Serialize, Deserialize)]
struct Record {
    mode: u32,
    object: Blob,
    stdout: Blob,
    stderr: Blob,
}

fn mode(p: &Path) -> Result<u32> {
    Ok(p.metadata()?.mode() & 0o7777)
}
fn file_id(p: &Path) -> Result<FileId> {
    let b = Blob::bytes(&fs::read(p)?);
    Ok((p.into(), p.canonicalize()?, mode(p)?, b))
}
fn probe(c: &mut Command) -> Result<Vec<u8>> {
    let o = c.output()?;
    ensure!(o.status.success() && o.stderr.is_empty(), "tool query");
    Ok(o.stdout)
}
fn on_path(name: &str) -> Result<PathBuf> {
    env::split_paths(&env::var_os("PATH").context("PATH")?)
        .map(|d| d.join(name))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
        })
        .context("tool not on PATH")
}
/// The tools and every shared library their loader selects.
fn identity(tools: &[PathBuf]) -> Result<Vec<FileId>> {
    let mut files: BTreeSet<_> = tools.iter().cloned().collect();
    for t in tools {
        let libs = String::from_utf8(probe(Command::new("ldd").arg(t))?)?;
        for l in libs.lines() {
            let l = l.trim();
            let l = l.rsplit_once(" => ").map_or(l, |v| v.1);
            let l = l.split(" (").next().unwrap_or(l);
            if l.starts_with('/') {
                files.insert(l.into());
            }
        }
    }
    files.iter().map(|p| file_id(p)).collect()
}
fn contains(b: &[u8], word: &[u8]) -> bool {
    b.windows(word.len()).any(|w| w.eq_ignore_ascii_case(word))
}
/// An archive or member, unless ar would load a compiler plugin to read it.
fn member(p: &Path) -> Result<FileId> {
    ensure!(!contains(&fs::read(p)?, b".gnu.lto_"), "LTO object");
    file_id(p)
}
/// Options that select no other file and nothing about the running CPU. GCC
/// itself refuses the ones that belong to another architecture.
fn simple(s: &str) -> bool {
    matches!(
        s,
        "-O0"
            | "-O2"
            | "-ffunction-sections"
            | "-fdata-sections"
            | "-fPIC"
            | "-g"
            | "-gdwarf-4"
            | "-fno-omit-frame-pointer"
            | "-mno-omit-leaf-frame-pointer"
            | "-m64"
            | "-march=x86-64"
            | "-w"
            | "-fvisibility=hidden"
    ) || (s.len() > 2 && (s.starts_with("-D") || s.starts_with("-U")))
}
/// Reading it means setting it. This process has one thread.
fn umask() -> u32 {
    unsafe {
        let mask = libc::umask(0);
        libc::umask(mask);
        mask as u32
    }
}

impl Job<'_> {
    fn stock(&self) -> io::Error {
        Command::new(self.tool).args(self.args).exec()
    }
    fn plan(&self) -> Result<Plan> {
        // These make the compiler write one more file.
        for k in ["DEPENDENCIES_OUTPUT", "SUNPRO_DEPENDENCIES"] {
            ensure!(env::var_os(k).is_none(), "extra compiler output");
        }
        let (out, inputs) = if self.cc {
            self.cc_inputs()?
        } else {
            self.ar_inputs()?
        };
        let mask = umask();
        // Both tools write an existing file in place, and ar adds to it.
        let (mode, prior) = match out.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (0o666 & !mask, None),
            m => {
                let m = m?;
                ensure!(m.is_file() && m.nlink() == 1, "output has another name");
                let prior = if self.cc { None } else { Some(member(&out)?) };
                (m.mode() & 0o7777, prior)
            }
        };
        // Only the key is stored, not raw environment values or input paths.
        let mut vars: Vec<_> = env::vars_os()
            .filter(|(k, _)| k != "KIRI_NATIVE_CACHE_DIR")
            .collect();
        vars.sort();
        let vars: Vec<_> = vars
            .iter()
            .map(|(k, v)| (Text::from(k), Text::from(v)))
            .collect();
        let args: Vec<_> = self.args.iter().map(Text::from).collect();
        let key = Blob::of(&(
            "native-tool/4",
            env::consts::ARCH,
            self.cc,
            self.tool,
            args,
            env::current_dir()?,
            mask,
            vars,
            prior,
            mode,
            &inputs,
        ))?;
        Ok(Plan {
            out,
            mode,
            key: key.hash,
            inputs,
        })
    }
    fn cc_inputs(&self) -> Result<(PathBuf, Inputs)> {
        let (mut src, mut out) = (None, None);
        let mut flags = Vec::new();
        let mut it = self.args.iter().map(|a| a.to_str().context("argument"));
        while let Some(a) = it.next() {
            let a = a?;
            match a {
                "-o" if out.is_none() => out = Some(it.next().context("output")??),
                "-c" if src.is_none() => src = Some(it.next().context("source")??),
                "-I" | "-D" | "-U" => flags.extend([a, it.next().context("operand")??]),
                _ if simple(a) => flags.push(a),
                _ => bail!("unsupported option"),
            }
        }
        let (src, out) = (src.context("source")?, out.context("output")?);
        // Another language has another compiler, and `@file` names more arguments.
        ensure!(src.ends_with(".c") && !self.args.iter().any(|a| a.as_bytes().starts_with(b"@")));
        let cwd = env::current_dir()?;
        let tmp = tempfile::tempdir()?;
        let deps = tmp.path().join("headers.d");
        let text = probe(
            Command::new(self.tool)
                .args(&flags)
                .args(["-Werror=date-time", "-E", "-MD", "-MF"])
                .arg(&deps)
                .args(["-MT", "obj", "-o", "-", src]),
        )?;
        ensure!(
            !contains(&text, b".incbin") && !contains(&text, b".include"),
            "the assembler may read other files"
        );
        let deps = fs::read_to_string(deps)?.replace("\\\n", " ");
        let headers = deps
            .strip_prefix("obj:")
            .context("header list")?
            .split_whitespace()
            .map(|n| file_id(&cwd.join(n)))
            .collect::<Result<_>>()?;
        let mut tools = vec![self.tool.to_owned()];
        for name in ["cc1", "as"] {
            let q = probe(Command::new(self.tool).arg(format!("-print-prog-name={name}")))?;
            let p = PathBuf::from(OsStr::from_bytes(q.trim_ascii()));
            tools.push(if p.is_absolute() { p } else { on_path(name)? });
        }
        let inputs = Inputs::Cc {
            text: Blob::bytes(&text),
            headers,
            tools: identity(&tools)?,
            specs: Blob::bytes(&probe(Command::new(self.tool).arg("-dumpspecs"))?),
        };
        Ok((cwd.join(out), inputs))
    }
    fn ar_inputs(&self) -> Result<(PathBuf, Inputs)> {
        let [op, out, objects @ ..] = self.args else {
            bail!("ar operands")
        };
        ensure!((op == "cqD" && !objects.is_empty()) || (op == "sD" && objects.is_empty()));
        let members = objects
            .iter()
            .map(|p| member(Path::new(p)))
            .collect::<Result<_>>()?;
        let tools = identity(&[self.tool.to_owned()])?;
        Ok((env::current_dir()?.join(out), Inputs::Ar { tools, members }))
    }
    fn publish(&self, root: &Path, plan: &Plan, stdout: &[u8], stderr: &[u8]) -> Result<()> {
        let inputs = if self.cc {
            self.cc_inputs()?.1
        } else {
            self.ar_inputs()?.1
        };
        ensure!(inputs == plan.inputs, "inputs changed while the tool ran");
        ensure!(mode(&plan.out)? == plan.mode, "unexpected output mode");
        let put = |b: &[u8]| -> Result<Blob> {
            let id = Blob::bytes(b);
            store(&root.join("objects"), &id.hash, b)?;
            Ok(id)
        };
        let record = Record {
            mode: plan.mode,
            object: put(&fs::read(&plan.out)?)?,
            stdout: put(stdout)?,
            stderr: put(stderr)?,
        };
        let record = put(&serde_json::to_vec(&record)?)?;
        store(
            &root.join("entries"),
            &plan.key,
            &serde_json::to_vec(&record)?,
        )
    }
}
impl Plan {
    /// Any error is a miss.
    fn restore(&self, root: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
        let fetch = |b: &Blob| -> Result<Vec<u8>> {
            let data = fs::read(root.join("objects").join(&b.hash))?;
            ensure!(Blob::bytes(&data) == *b, "damaged object");
            Ok(data)
        };
        let record = fs::read(root.join("entries").join(&self.key))?;
        let record: Record = serde_json::from_slice(&fetch(&serde_json::from_slice(&record)?)?)?;
        let object = fetch(&record.object)?;
        let streams = (fetch(&record.stdout)?, fetch(&record.stderr)?);
        let mut f = tempfile::NamedTempFile::new_in(self.out.parent().context("output")?)?;
        f.write_all(&object)?;
        f.as_file()
            .set_permissions(fs::Permissions::from_mode(record.mode))?;
        f.persist(&self.out)?;
        Ok(streams)
    }
}
/// Several tools may write one entry at once; each writes a whole file.
fn store(dir: &Path, name: &str, b: &[u8]) -> Result<()> {
    fs::create_dir_all(dir)?;
    let mut f = tempfile::NamedTempFile::new_in(dir)?;
    f.write_all(b)?;
    f.persist(dir.join(name))?;
    Ok(())
}
/// Replay the tool's streams, then its exit status or fatal signal.
fn deliver(code: i32, signal: Option<i32>, stdout: &[u8], stderr: &[u8]) -> io::Result<i32> {
    let result = (|| {
        let mut out = io::stdout().lock();
        out.write_all(stdout)?;
        out.flush()?;
        io::stderr().lock().write_all(stderr)
    })();
    if let Some(sig) = signal {
        unsafe {
            let mut set = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, sig);
            libc::signal(sig, libc::SIG_DFL);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            libc::raise(sig);
        }
    }
    result.map(|()| code)
}
