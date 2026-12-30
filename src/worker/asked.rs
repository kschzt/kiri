//! The variables that a program asks for: a build script, as few of them declare all, and
//! rustc on a remote worker.
//!
//! A small library is loaded into the program, and only there: it takes itself out of the
//! environment before the program starts. It stands in for `getenv`. A static program
//! does not load it, and on this machine it cannot tell what a program looks at that reads
//! the whole environment at once. On a worker `watch` notices that; see `asked/trap.rs`.
use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};
use tempfile::TempDir;

#[cfg(target_os = "linux")]
const LIBRARY: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/listen.so"));
#[cfg(target_os = "linux")]
const TRAPPING: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/trap.so"));
/// For every program on a worker that is started after this one.
#[cfg(target_os = "linux")]
pub const EVERY: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/every.so"));
#[cfg(not(target_os = "linux"))]
const LIBRARY: &[u8] = &[];
#[cfg(not(target_os = "linux"))]
const TRAPPING: &[u8] = &[];
/// Set to have a worker notice who reads all variables at once.
pub const WANTED: &str = "KIRI_TRAP";
/// In the list of names: it does.
pub const SET: &str = "=";
/// What all other programs on a worker ask for, and before that `=` and the number of the
/// process, as often as one starts that loads `EVERY`.
#[cfg(target_os = "linux")]
pub const HEARD: &str = "/.kiri/heard";
/// Where `asked/trap.rs` has the trap, how long that is, and where the environment is.
#[cfg(target_os = "linux")]
pub const TRAP: usize = 0x2a_0000_0000;
#[cfg(target_os = "linux")]
pub const STEP: usize = 0x1_0000;
#[cfg(target_os = "linux")]
pub const ENVIRONMENT: usize = TRAP + STEP + 8;
const PRELOAD: &str = "LD_PRELOAD";
const LIST: &str = "KIRI_ASKED";
/// PT_INTERP: the header that names the loader.
const INTERPRETER: [u8; 4] = 3u32.to_ne_bytes();

/// Notes what one program asks for.
pub struct Listener(TempDir);
impl Listener {
    /// Keeps its files in a directory of its own in `dir`, where programs can be started.
    /// None if `program` would not load the library. `trap`: `watch` runs it.
    pub fn new(program: &Path, dir: &Path, trap: bool) -> io::Result<Option<Self>> {
        if !loads(program)? {
            return Ok(None);
        }
        // The loader takes these for the end of a name.
        let whole = |d: &Path| {
            !d.as_os_str()
                .as_encoded_bytes()
                .iter()
                .any(|b| b" :".contains(b))
        };
        let temporary = env::temp_dir();
        let Some(dir) = [dir, &temporary].into_iter().find(|d| whole(d)) else {
            return Ok(None);
        };
        let dir = tempfile::Builder::new()
            .prefix(super::stage::TEMPORARY)
            .tempdir_in(dir)?;
        let library = if trap { TRAPPING } else { LIBRARY };
        fs::write(dir.path().join("listen.so"), library)?;
        let listener = Self(dir);
        File::create(listener.list())?;
        Ok(Some(listener))
    }
    /// What to add to the program's environment, given what LD_PRELOAD is without this.
    pub fn variables(&self, preload: Option<&OsStr>) -> [(OsString, OsString); 2] {
        let mut all = self.0.path().join("listen.so").into_os_string();
        if let Some(others) = preload {
            all.push(":");
            all.push(others);
        }
        [(PRELOAD.into(), all), (LIST.into(), self.list().into())]
    }
    /// The file with the names. It goes away with this.
    pub fn list(&self) -> PathBuf {
        self.0.path().join("asked")
    }
}
pub fn names(list: &Path) -> io::Result<BTreeSet<String>> {
    let list = fs::read(list)?;
    let names = list.split(|b| *b == 0).filter(|n| !n.is_empty());
    let text = |n| String::from_utf8_lossy(n).into_owned();
    Ok(names.map(text).collect())
}
/// Whether this is a program for the same processor, with a loader.
fn loads(program: &Path) -> io::Result<bool> {
    let mut start = Vec::new();
    File::open(program)?.take(4096).read_to_end(&mut start)?;
    // The kind of file, up to its version, and the processor.
    let (kind, processor) = (0..7, 18..20);
    if LIBRARY.is_empty()
        || start.get(kind.clone()) != LIBRARY.get(kind)
        || start.get(processor.clone()) != LIBRARY.get(processor)
    {
        return Ok(false);
    }
    Ok(interpreter(&start).is_some())
}
/// Whether this program or library names the place where all variables are, or cannot be read.
/// Else it asks the C library, which has that place, for one after the other.
pub fn takes_all(p: &Path) -> bool {
    let name = p.file_name().unwrap_or_default().to_string_lossy();
    if name.starts_with("libc.so") || name.starts_with("ld-") {
        return false;
    }
    let names = [&b"\0environ\0"[..], b"\0__environ\0", b"\0_environ\0"];
    let takes = |text: Vec<u8>| {
        names
            .iter()
            .any(|n| memchr::memmem::find(&text, n).is_some())
    };
    fs::read(p).map_or(true, takes)
}
/// The loader that a program names which begins with `start`.
#[cfg(target_os = "linux")]
pub fn loader(start: &[u8]) -> Option<&[u8]> {
    let at = interpreter(start)? + 8;
    let name = u64::from_ne_bytes(start.get(at..at + 8)?.try_into().ok()?);
    let name = start.get(usize::try_from(name).ok()?..)?;
    name.split(|b| *b == 0).next()
}
/// Where the header is that names the loader.
fn interpreter(start: &[u8]) -> Option<usize> {
    let half = |at: usize| Some(u16::from_ne_bytes(start.get(at..at + 2)?.try_into().ok()?));
    let first = u64::from_ne_bytes(start.get(32..40)?.try_into().ok()?);
    let (size, count): (usize, usize) = (half(54)?.into(), half(56)?.into());
    let mut headers = (0..count).map(|i| (first as usize).saturating_add(i * size));
    headers.find(|at| start.get(*at..at.saturating_add(4)) == Some(&INTERPRETER))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::process::Command;
    const PROGRAM: &str = r##"
use std::{env, process::Command, thread};
fn main() {
    println!("{:?}", env::vars().collect::<Vec<_>>());
    println!("{:?} {:?} {:?}", env::var("SET"), env::var("UNSET"), env::var("EMPTY"));
    thread::scope(|s| for t in 0..8 {
        s.spawn(move || for n in 0..50 { let _ = env::var(format!("T{t}_{n}")); });
    });
    env::set_var("LATER", "x");
    println!("{:?}", env::var("LATER"));
    let child = Command::new("/bin/sh").args(["-c", "env; cat /proc/self/maps | grep -c listen.so"]).output();
    println!("{}", String::from_utf8(child.unwrap().stdout).unwrap());
}
"##;
    #[test]
    fn a_script_sees_nothing_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("program");
        fs::write(dir.path().join("main.rs"), PROGRAM).unwrap();
        let rustc = |more: &[&str]| {
            let mut c = Command::new("rustc");
            c.args(more).arg("-o").arg(&program);
            assert!(c
                .arg(dir.path().join("main.rs"))
                .status()
                .unwrap()
                .success());
        };
        rustc(&[]);
        for preload in [None, Some("libm.so.6"), Some("libm.so.6:libc.so.6")] {
            let run = |more: Vec<(OsString, OsString)>| {
                let mut c = Command::new(&program);
                c.env_clear()
                    .env("SET", "a=b")
                    .env("EMPTY", "")
                    .env("Z", "");
                c.envs(preload.map(|p| (PRELOAD, p))).envs(more);
                let o = c.output().unwrap();
                assert!(o.status.success());
                (String::from_utf8(o.stdout).unwrap(), o.stderr)
            };
            let listener = Listener::new(&program, dir.path(), false).unwrap().unwrap();
            let more = listener.variables(preload.map(OsStr::new)).to_vec();
            assert_eq!(run(more), run(vec![]));
            let names = names(&listener.list()).unwrap();
            for n in ["SET", "UNSET", "EMPTY", "LATER", "T0_0", "T7_49"] {
                assert!(names.contains(n), "{n} is not in {names:?}");
            }
            assert!(
                !names.contains("Z") && names.iter().filter(|n| n.starts_with('T')).count() >= 400
            );
        }
        rustc(&["-Ctarget-feature=+crt-static"]);
        assert!(Listener::new(&program, dir.path(), false)
            .unwrap()
            .is_none());
    }
}
