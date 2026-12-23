//! Runs a compile on a REAPI worker, at the service that is also the shared store.
//! Sends the client's own toolchain, so the result is what a local compile would make.
use super::*;
use cargo_kiri::{
    execution::cargo::{
        client::Client,
        rustc::{quote, Roots},
        tree::Inputs,
    },
    remote::Remote,
};
use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};

const SWITCH: &str = "KIRI_REMOTE_EXECUTION";
const OUT: &str = ".kiri/out";
/// The script's own exit code, for a result that would differ from a local one.
const UNLIKE_LOCAL: i32 = 125;
const NO_START: i32 = 124;
type Done = (ExitStatus, Vec<u8>, Vec<u8>);

/// The connection that remote compiles use, if they are switched on.
pub(super) async fn connect(stores: &[(&'static str, String)]) -> Result<Option<Client>> {
    if env::var_os(SWITCH).is_none_or(|v| v != "1") {
        return Ok(None);
    }
    let shared = stores.iter().find(|(tier, _)| *tier == "shared");
    let Some(socket) = shared.and_then(|(_, url)| url.strip_prefix("reapi+unix://")) else {
        return Ok(None);
    };
    let instance = env::var("KIRI_STORE_INSTANCE").unwrap_or_default();
    let store = Remote::connect_unix(Path::new(socket), &instance, true);
    Ok(Some(Client::over(within(LOOKUP, store).await?)))
}

/// An error: compile here instead. Nothing has been printed or installed then.
pub(super) async fn library(
    client: &Client,
    tool: &OsStr,
    sys: &Path,
    raw: &[OsString],
    u: &Unit,
) -> Result<Done> {
    // Any other program may add arguments of its own.
    let real = incremental_local::executable(tool)?.canonicalize()?;
    let rustc = sys.join("bin/rustc");
    ensure!(
        real == rustc.canonicalize()? || real.file_name() == Some(OsStr::new("rustup")),
        "RUSTC is not the toolchain's own compiler"
    );
    let package = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").context("manifest directory")?);
    let out_dir = env::var_os("OUT_DIR").map(PathBuf::from);
    let mut files: BTreeSet<PathBuf> = toolchain(sys)?.into_keys().collect();
    let sources = sys.join("lib/rustlib/src/rust/library");
    let mut trees = vec![package.clone(), sources];
    trees.extend(out_dir.clone());
    for t in trees.iter().filter(|t| t.is_dir()) {
        package_files(t, &mut files)?;
    }
    files.insert(u.source.clone());
    files.extend(u.externs.iter().map(|(_, p)| p.clone()));
    for dir in &u.dependency {
        files.extend(crates(dir)?);
    }
    for (kind, dir) in &u.search {
        files.extend(libraries(kind, dir)?.into_iter().flatten().map(|(p, _)| p));
    }

    let mut roots = vec![sys.to_owned(), package, u.cwd.clone()];
    roots.extend(out_dir);
    roots.extend(
        u.externs
            .iter()
            .filter_map(|(_, p)| Some(p.parent()?.into())),
    );
    roots.extend(u.dependency.iter().cloned());
    roots.extend(u.search.iter().map(|(_, d)| d.clone()));
    let roots = roots
        .into_iter()
        .map(|p| p.into_os_string().into_string().ok());
    let roots = Roots(roots.collect::<Option<_>>().context("non-UTF-8 path")?);

    let mut sent = environment()?;
    // Whether variables keep the paths of this machine, for code that embeds them.
    let mut as_here = false;
    loop {
        let mut inputs = Inputs::default();
        inputs.dir(&u.cwd)?;
        for (_, dir) in &u.search {
            inputs.dir(dir)?;
        }
        for p in &files {
            let blob = digest(p)?;
            let mode = fs::metadata(p)?.permissions().mode();
            inputs.put(p, blob.clone(), mode & 0o111 != 0)?;
            inputs.local.insert(blob, p.clone());
        }
        let tmp = tempfile::tempdir()?;
        let script = script(sys, raw, u, &roots, &sent, as_here)?;
        let done = client.run(&script, inputs, OUT, tmp.path()).await?;
        if done.exit != 0 {
            let text = String::from_utf8_lossy(&done.stderr);
            if done.exit == UNLIKE_LOCAL && !as_here {
                as_here = true;
                continue;
            }
            // rustc ends with 1 after reporting errors in the source.
            ensure!(done.exit == 1, "worker cannot run rustc: {}", text.trim());
            let named = named_files(&text, &u.cwd);
            let before = files.len();
            files.extend(named);
            if files.len() > before {
                continue;
            }
            if let Some(what) = lacking(&text, &sent) {
                bail!("the worker may lack an input ({what}): {}", text.trim());
            }
            show(&done.stdout, &done.stderr)?;
            let status = ExitStatus::from_raw(done.exit << 8);
            return Ok((status, done.stdout, done.stderr));
        }
        let made = tempfile::tempdir_in(&u.out)?;
        let mut fetch = BTreeMap::new();
        for n in &u.slots {
            fetch.insert(done.output(n)?, made.path().join(n));
        }
        ensure!(
            fetch.len() == u.slots.len(),
            "two outputs with the same bytes"
        );
        client.fetch(fetch).await?;
        let read = dep::parse(&fs::read(made.path().join(&u.slots[0]))?)?.env;
        let more: Vec<_> = read
            .into_keys()
            .filter(|k| !sent.contains_key(k))
            .filter_map(|k| Some((k.clone(), env::var(k).ok()?)))
            .collect();
        if !more.is_empty() {
            sent.extend(more);
            continue;
        }
        for n in &u.slots {
            let p = made.path().join(n);
            fs::set_permissions(&p, fs::Permissions::from_mode(0o644))?;
            fs::rename(p, u.out.join(n))?;
        }
        show(&done.stdout, &done.stderr)?;
        note(
            json!({"phase":"library_remote","crate":u.name,"action":done.action.hash,
            "cached":done.cached,"worker":done.metadata.worker}),
        );
        return Ok((ExitStatus::from_raw(0), done.stdout, done.stderr));
    }
}
fn show(stdout: &[u8], stderr: &[u8]) -> Result<()> {
    io::stdout().write_all(stdout)?;
    io::stderr().write_all(stderr)?;
    Ok(())
}
/// Everything below `root` that a compile might open, hidden files too.
fn package_files(root: &Path, found: &mut BTreeSet<PathBuf>) -> Result<()> {
    for e in fs::read_dir(root)? {
        let p = e?.path();
        if p.is_file() {
            found.insert(p);
        } else if p.is_dir()
            && p.file_name() != Some(OsStr::new(".git"))
            && !p.join("CACHEDIR.TAG").exists()
        {
            package_files(&p, found)?;
        }
    }
    Ok(())
}
/// The compiled crates in a dependency directory; metadata alone where there is some.
fn crates(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for e in fs::read_dir(dir)? {
        let p = e?.path();
        let kind = p.extension().and_then(OsStr::to_str);
        if matches!(kind, Some("rmeta" | "so"))
            || (kind == Some("rlib") && !p.with_extension("rmeta").exists())
        {
            found.push(p);
        }
    }
    Ok(found)
}
/// What Cargo set for this compile, and what rustc itself reads. The action is stored
/// where others can read it, so the rest of the user's environment stays here.
fn environment() -> Result<BTreeMap<String, String>> {
    let parent = fs::read(format!("/proc/{}/environ", unsafe { libc::getppid() }))?;
    let parent: BTreeSet<&[u8]> = parent.split(|b| *b == 0).collect();
    Ok(env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, v)| {
            !k.starts_with("KIRI_")
                && !matches!(
                    k.as_str(),
                    "RUSTC" | "RUSTC_WRAPPER" | "PATH" | "HOME" | "TMPDIR" | "CARGO_MAKEFLAGS"
                )
                && (!parent.contains(format!("{k}={v}").as_bytes())
                    || package_variable(k)
                    || k.starts_with("LC_")
                    || matches!(k.as_str(), "LANG" | "SOURCE_DATE_EPOCH" | "RUST_BACKTRACE"))
        })
        .collect())
}
/// Files here that the messages quote, such as one included from another directory.
fn named_files(text: &str, cwd: &Path) -> Vec<PathBuf> {
    let quoted = text.split('`').skip(1).step_by(2);
    let files = quoted.map(|p| cwd.join(p)).filter(|p| p.is_file());
    files.collect()
}
/// What an error mentions that only this machine may have.
fn lacking(text: &str, sent: &BTreeMap<String, String>) -> Option<String> {
    let file = ["os error", "No such file", "file not found"];
    let file = file.iter().find(|s| text.contains(**s));
    let word = |k: &str| {
        text.match_indices(k).any(|(i, _)| {
            let part = |c: char| c.is_alphanumeric() || c == '_';
            !text[..i].ends_with(part) && !text[i + k.len()..].starts_with(part)
        })
    };
    file.map(|s| (*s).to_owned()).or_else(|| {
        env::vars_os()
            .filter_map(|(k, _)| k.into_string().ok())
            .find(|k| !sent.contains_key(k) && word(k))
    })
}
/// The client's `/a/b` is `$R/a/b` on the worker. Messages and dep-info come back in the
/// client's spelling.
fn script(
    sys: &Path,
    raw: &[OsString],
    u: &Unit,
    roots: &Roots,
    vars: &BTreeMap<String, String>,
    as_here: bool,
) -> Result<String> {
    let text = |p: &Path| p.to_str().map(str::to_owned).context("non-UTF-8 path");
    let mut words = vec!["env -i PATH=/usr/bin:/bin HOME=\"$K/tmp\" TMPDIR=\"$K/tmp\"".to_owned()];
    words.extend(vars.iter().map(|(k, v)| {
        let pair = format!("{k}={v}");
        // Generated code is included through OUT_DIR, so that must lead somewhere.
        if as_here && k != "OUT_DIR" {
            quote(&pair)
        } else {
            roots.word(&pair)
        }
    }));
    words.push(format!("\"$R\"{}", quote(&text(&sys.join("bin/rustc"))?)));
    words.push("\"--remap-path-prefix=$R/=/\"".into());
    let mut args = raw.iter().map(|a| a.to_str().unwrap_or_default());
    while let Some(a) = args.next() {
        words.push(quote(a));
        if a == "--out-dir" {
            args.next();
            words.pop();
            words.push("--out-dir \"$O\"".into());
        } else {
            words.pop();
            words.push(roots.word(a));
        }
    }
    let out = text(&u.out)?.replace(['\\', '&', '|'], "\\$0");
    Ok(format!(
        "R=$(pwd -P); K=$R/.kiri; O=$R/{OUT}\n\
         mkdir -p \"$K/tmp\" \"$O\" && cd \"$R\"{cwd} || exit {NO_START}\n\
         client() {{ sed -e \"s|$O|\"{out}\"|g\" -e \"s|$R/|/|g\" \"$1\"; }}\n\
         {words} >\"$K/stdout\" 2>\"$K/stderr\"; rc=$?\n\
         if [ $rc = 0 ] && grep -qF -- \"$R\" \"$O\"/*.rmeta \"$O\"/*.rlib; then\n\
         echo 'the result contains a path of the worker' >&2; exit {UNLIKE_LOCAL}; fi\n\
         for f in \"$O\"/*.d; do [ -f \"$f\" ] && client \"$f\" >\"$K/d\" && cat \"$K/d\" >\"$f\"; done\n\
         client \"$K/stdout\"; client \"$K/stderr\" >&2; exit $rc\n",
        cwd = quote(&text(&u.cwd)?),
        out = quote(&out),
        words = words.join(" "),
    ))
}
