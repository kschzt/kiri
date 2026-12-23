//! What a rustc command line asks for, and how client paths are spelled on a worker.
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Directories whose absolute paths are rebased below the worker's action root (`$R`).
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Roots(pub Vec<String>);

impl Roots {
    /// Byte ranges in `s` where one of the roots, and the path below it, is spelled out.
    fn mentions(&self, s: &str) -> Vec<(usize, usize)> {
        let word = |c: char| c.is_alphanumeric() || "_-./".contains(c);
        let mut found = Vec::new();
        let mut from = 0;
        while let Some(at) = s[from..].find('/').map(|i| i + from) {
            let before = s[..at].chars().next_back();
            // `-L/path` and `-I/path` attach a path to a one-letter flag.
            let starts = before.is_none_or(|c| !word(c)) || (at == 2 && s.starts_with('-'));
            let root = self.0.iter().any(|r| {
                s[at..]
                    .strip_prefix(r.as_str())
                    .is_some_and(|rest| rest.chars().next().is_none_or(|c| c == '/' || !word(c)))
            });
            if starts && root {
                let end = s[at..]
                    .find(|c: char| c.is_whitespace() || ":;,\"'\u{1f}".contains(c))
                    .map_or(s.len(), |i| i + at);
                found.push((at, end));
                from = end;
            } else {
                from = at + 1;
            }
        }
        found
    }
    pub fn paths(&self, s: &str) -> Vec<PathBuf> {
        self.mentions(s)
            .into_iter()
            .map(|(a, b)| PathBuf::from(&s[a..b]))
            .collect()
    }
    /// One shell word with `"$R"` spliced in front of every client path.
    pub fn word(&self, s: &str) -> String {
        let mut out = String::new();
        let mut from = 0;
        for (at, _) in self.mentions(s) {
            if at > from {
                out += &quote(&s[from..at]);
            }
            out += "\"$R\"";
            from = at;
        }
        if from < s.len() || out.is_empty() {
            out += &quote(&s[from..]);
        }
        out
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Rustc {
    pub crate_name: String,
    pub crate_types: Vec<String>,
    pub test: bool,
    pub out_dir: PathBuf,
    pub externs: Vec<PathBuf>,
    /// Set by the caller: Cargo names every ordinary binary target in the environment.
    pub cargo_bin: bool,
    /// Arguments to forward, without the output directory or local incremental state.
    pub args: Vec<String>,
}

/// Cargo's own questions about the compiler. They build nothing and are answered locally.
pub fn is_probe(args: &[String]) -> bool {
    let has = |f: &str| args.iter().any(|a| a == f);
    has("-vV")
        || has("-V")
        || has("--version")
        || (has("-") && args.iter().any(|a| a.starts_with("--print")))
}

impl Rustc {
    pub fn parse(args: &[String]) -> Result<Self> {
        let mut r = Self::default();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((f, v)) if f.starts_with("--") => (f, Some(v.to_owned())),
                _ => (arg.as_str(), None),
            };
            let mut value = || {
                inline
                    .clone()
                    .or_else(|| it.next().cloned())
                    .with_context(|| format!("{flag} needs a value"))
            };
            match flag {
                "--out-dir" => {
                    r.out_dir = value()?.into();
                    continue;
                }
                "--crate-name" => r.crate_name = value()?,
                "--crate-type" => r.crate_types.extend(value()?.split(',').map(Into::into)),
                "--test" => r.test = true,
                "--extern" => {
                    let v = value()?;
                    if let Some((_, path)) = v.split_once('=') {
                        r.externs.push(path.into());
                    }
                    r.args.extend(["--extern".into(), v]);
                    continue;
                }
                "-C" | "--codegen" => {
                    let v = value()?;
                    if !v.starts_with("incremental=") {
                        r.args.extend(["-C".into(), v]);
                    }
                    continue;
                }
                "-" => bail!("source on standard input would not reach the worker"),
                _ if arg.starts_with("-Cincremental=") => continue,
                _ => {
                    r.args.push(arg.clone());
                    continue;
                }
            }
            r.args.push(flag.into());
            if flag != "--test" {
                let v = match flag {
                    "--crate-name" => r.crate_name.clone(),
                    _ => r.crate_types.last().cloned().unwrap_or_default(),
                };
                r.args.push(v);
            }
        }
        // Cargo names the linker for every target crate. One that never links should not
        // depend on it, or on the toolchain around it.
        if !r.links() {
            let linker = |w: &[String]| w[0] == "-C" && w[1].starts_with("linker=");
            while let Some(i) = r.args.windows(2).position(linker) {
                r.args.drain(i..=i + 1);
            }
        }
        Ok(r)
    }
    pub fn links(&self) -> bool {
        self.test
            || self.crate_types.is_empty()
            || self
                .crate_types
                .iter()
                .any(|t| !matches!(t.as_str(), "lib" | "rlib"))
    }
    /// The only executable Cargo compiles without naming it in `CARGO_BIN_NAME`. Crate names and
    /// directories do not tell: a project may use either for its own binaries.
    pub fn is_build_script(&self) -> bool {
        self.crate_types == ["bin"] && !self.test && !self.cargo_bin
    }
    /// Files a person or a later local step runs or links. Everything else can stay in CAS.
    pub fn is_deliverable(&self, file: &str) -> bool {
        if file.ends_with(".rmeta") || file.ends_with(".rlib") || self.is_build_script() {
            return false;
        }
        self.links() && self.crate_types != ["proc-macro"]
    }
}

/// `libname-hash` with its directory: Cargo's metadata and archive files differ only by suffix.
pub fn stem(path: &Path) -> PathBuf {
    match path.extension().and_then(|e| e.to_str()) {
        Some("rmeta" | "rlib") => path.with_extension(""),
        _ => path.into(),
    }
}

/// The file to supply for a dependency. Linking needs archives; otherwise metadata is enough,
/// but Cargo produces only an archive for a library that is also a `cdylib` or `staticlib`.
pub fn product(stem: &Path, links: bool) -> Result<PathBuf> {
    let with = |suffix| PathBuf::from(format!("{}.{suffix}", stem.display()));
    let (rlib, rmeta) = (with("rlib"), with("rmeta"));
    let order = if links {
        [rlib, stem.into(), rmeta]
    } else {
        [rmeta, rlib, stem.into()]
    };
    let found = order.into_iter().find(|p| p.is_file());
    found.with_context(|| format!("dependency output is missing: {}", stem.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Vec<String> {
        s.split(' ').map(Into::into).collect()
    }

    #[test]
    fn client_paths_are_rebased_at_path_boundaries_only() {
        let r = Roots(vec!["/w/src".into(), "/w/target".into()]);
        let q = |s| r.word(s);
        assert_eq!(q("/w/src/a.rs"), r#""$R"'/w/src/a.rs'"#);
        assert_eq!(q("/w/src"), r#""$R"'/w/src'"#);
        assert_eq!(q("dep=/w/target/x"), r#"'dep='"$R"'/w/target/x'"#);
        assert_eq!(q("-L/w/target/x"), r#"'-L'"$R"'/w/target/x'"#);
        assert_eq!(
            q("/w/src/a:/w/target/b"),
            r#""$R"'/w/src/a:'"$R"'/w/target/b'"#
        );
        for same in ["/w/src2/a", "/other/w/src/a", "x/w/src", "/usr/lib"] {
            assert_eq!(q(same), quote(same));
        }
        assert_eq!(q(""), "''");
        assert_eq!(q("it's"), r"'it'\''s'");
        assert_eq!(
            r.paths("-I/w/src/a b:/w/target/c"),
            [PathBuf::from("/w/src/a"), "/w/target/c".into()]
        );
    }

    #[test]
    fn a_quoted_word_survives_a_real_shell() {
        let r = Roots(vec!["/w".into()]);
        let raw = "a='$HOME' \"/w/x\" `id` \\ é\n;/w/y";
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("R=/act; printf %s {}", r.word(raw))])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            "a='$HOME' \"/act/w/x\" `id` \\ é\n;/act/w/y"
        );
    }

    #[test]
    fn parses_cargo_libraries_macros_and_native_requests_alike() {
        let r = Rustc::parse(&v("--crate-name demo --edition=2021 src/lib.rs --crate-type lib --emit=dep-info,metadata,link -C incremental=/t/i -C opt-level=3 --out-dir /t/deps -L dependency=/t/deps --extern m=/t/deps/libm-1.so --extern noprelude:a=/t/deps/liba-2.rmeta --extern proc_macro -l static=n")).unwrap();
        assert_eq!(r.crate_name, "demo");
        assert_eq!(r.out_dir, Path::new("/t/deps"));
        assert_eq!(
            r.externs,
            [
                PathBuf::from("/t/deps/libm-1.so"),
                "/t/deps/liba-2.rmeta".into()
            ]
        );
        assert!(!r.links());
        let args = r.args.join(" ");
        assert!(!args.contains("incremental") && !args.contains("--out-dir"));
        assert!(
            args.contains("-C opt-level=3") && args.ends_with("--extern proc_macro -l static=n")
        );
        assert!(!r.is_deliverable("libdemo.rlib"));
    }

    #[test]
    fn products_decide_what_returns_to_the_client() {
        let parse = |s: &str| Rustc::parse(&v(s)).unwrap();
        let script =
            parse("--crate-name build_script_build b.rs --crate-type bin --out-dir /t/build/p-1");
        assert!(script.links() && script.is_build_script());
        assert!(!script.is_deliverable("build_script_build-1"));
        let mut bin = parse("--crate-name build_script_x b.rs --crate-type bin --out-dir /t/deps");
        bin.cargo_bin = true;
        assert!(!bin.is_build_script() && bin.is_deliverable("build_script_x-1"));
        let makro = parse("--crate-name m m.rs --crate-type proc-macro --out-dir /t/deps");
        assert!(makro.links() && !makro.is_deliverable("libm-1.so"));
        let test = parse("--crate-name m m.rs --test --out-dir /t/deps");
        assert!(test.links() && test.is_deliverable("m-1"));
        assert!(Rustc::parse(&v("--crate-name m - --out-dir /t")).is_err());
    }

    #[test]
    fn only_linking_crates_depend_on_the_linker() {
        let args = |kind: &str| {
            let line = format!("--crate-name a a.rs --crate-type {kind} -C linker=/t/cc -C debuginfo=0 --out-dir /t");
            Rustc::parse(&v(&line)).unwrap().args.join(" ")
        };
        assert!(args("bin").contains("-C linker=/t/cc -C debuginfo=0"));
        assert!(args("lib").ends_with("--crate-type lib -C debuginfo=0"));
    }

    #[test]
    fn dependencies_use_whichever_product_exists_and_are_never_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let stem = tmp.path().join("liba");
        assert!(product(&stem, false).is_err());
        std::fs::write(tmp.path().join("liba.rlib"), "").unwrap();
        assert!(product(&stem, false).unwrap().ends_with("liba.rlib"));
        std::fs::write(tmp.path().join("liba.rmeta"), "").unwrap();
        assert!(product(&stem, false).unwrap().ends_with("liba.rmeta"));
        assert!(product(&stem, true).unwrap().ends_with("liba.rlib"));
        let so = tmp.path().join("libm.so");
        std::fs::write(&so, "").unwrap();
        assert_eq!(product(&so, true).unwrap(), so);
    }

    #[test]
    fn only_questions_about_the_compiler_are_probes() {
        assert!(is_probe(&v("-vV")));
        assert!(is_probe(&v("- --crate-name ___ --print=file-names")));
        assert!(!is_probe(&v(
            "--crate-name a a.rs --print=native-static-libs"
        )));
        assert!(!is_probe(&v("--crate-name a a.rs")));
    }
}
