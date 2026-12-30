//! A bounded subset of rustc dep-info, not a Makefile reader. Output names are
//! printed verbatim by rustc; prerequisites and their stubs escape spaces. Do
//! not silently drop a rule, an unknown metadata line, or an unsupported escape.
use super::{digest::Digests, held::Held};
use crate::Blob;
use anyhow::{bail, ensure, Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
};

const MAX_BYTES: usize = 64 << 20;
const MAX_FILES: usize = 1 << 20;
const MAX_PATH: usize = 4096;

#[derive(Debug)]
pub struct DepInfo {
    pub outputs: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    pub env: BTreeMap<String, Option<String>>,
}

fn path_char(c: char) -> bool {
    !c.is_control()
        && !matches!(
            c,
            '\\' | ':' | '#' | '$' | '%' | '*' | '?' | '[' | ']' | '|' | ';' | '='
        )
}

/// Split on unescaped spaces only. Return exact spellings too: Path equality
/// normalizes interior `.` and extra slashes, but stubs must agree literally.
fn prerequisites(rhs: &str) -> Result<(Vec<PathBuf>, BTreeSet<&str>)> {
    let mut files = Vec::new();
    let mut stubs = BTreeSet::new();
    // The source came through stdin, and it names no files.
    if rhs.is_empty() {
        return Ok((files, stubs));
    }
    let mut start = 0;
    let mut chars = rhs.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => ensure!(
                matches!(chars.next(), Some((_, ' '))),
                "unsupported path escape"
            ),
            ' ' => {
                push_input(&rhs[start..i], &mut files, &mut stubs)?;
                start = i + 1;
            }
            _ => ensure!(path_char(c), "unsupported prerequisite"),
        }
    }
    push_input(&rhs[start..], &mut files, &mut stubs)?;
    Ok((files, stubs))
}

fn push_input<'a>(
    word: &'a str,
    files: &mut Vec<PathBuf>,
    stubs: &mut BTreeSet<&'a str>,
) -> Result<()> {
    ensure!(
        !word.is_empty() && word.len() <= MAX_PATH && files.len() < MAX_FILES,
        "invalid prerequisite size or count"
    );
    ensure!(stubs.insert(word), "duplicate prerequisite");
    files.push(word.replace("\\ ", " ").into());
    Ok(())
}

fn env_dep(line: &str, env: &mut BTreeMap<String, Option<String>>) -> Result<()> {
    let (key, value) = line
        .split_once('=')
        .map_or((line, None), |(k, v)| (k, Some(v)));
    ensure!(
        !key.is_empty()
            && key.len() <= 256
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
        "unsupported env-dep name"
    );
    ensure!(env.len() < 4096, "too many env-dep entries");
    let value = value
        .map(|v| -> Result<_> {
            ensure!(v.len() <= 128 << 10, "oversized env-dep value");
            let mut result = String::new();
            let mut chars = v.chars();
            while let Some(c) = chars.next() {
                result.push(if c != '\\' {
                    c
                } else {
                    match chars.next() {
                        Some('\\') => '\\',
                        Some('n') => '\n',
                        Some('r') => '\r',
                        _ => bail!("unsupported env-dep escape"),
                    }
                });
            }
            Ok(result)
        })
        .transpose()?;
    ensure!(env.insert(key.into(), value).is_none(), "duplicate env-dep");
    Ok(())
}

pub fn parse(bytes: &[u8]) -> Result<DepInfo> {
    ensure!(
        bytes.len() <= MAX_BYTES && bytes.ends_with(b"\n"),
        "unknown or incomplete dep-info"
    );
    let text = std::str::from_utf8(bytes)?;
    // In particular, never turn a lossy rustc display of an OS path into
    // the identity of a different (valid UTF-8) file.
    ensure!(
        !text.contains(['\0', '\r', '\u{fffd}']),
        "unsupported dep-info encoding"
    );
    let mut result = DepInfo {
        files: Vec::new(),
        outputs: Vec::new(),
        env: BTreeMap::new(),
    };
    let mut expected_rhs = None;
    let mut pending = BTreeSet::new();
    let mut in_stubs = false;
    for line in text.split_terminator('\n').filter(|s| !s.is_empty()) {
        if let Some(record) = line.strip_prefix("# env-dep:") {
            ensure!(
                expected_rhs.is_some() && pending.is_empty(),
                "env-dep before completed rules"
            );
            env_dep(record, &mut result.env)?;
        } else if let Some(stub) = line.strip_suffix(':') {
            ensure!(pending.remove(stub), "unknown or duplicate dep-info stub");
            in_stubs = true;
        } else {
            let (out, rhs) = line.split_once(": ").context("unsupported dep-info rule")?;
            ensure!(
                !in_stubs
                    && result.outputs.len() < 32
                    && !out.is_empty()
                    && out.len() <= MAX_PATH
                    && out.chars().all(|c| c != ' ' && path_char(c)),
                "unsupported output rule"
            );
            let output = PathBuf::from(out);
            ensure!(!result.outputs.contains(&output), "duplicate output");
            result.outputs.push(output);
            if let Some(first) = expected_rhs {
                ensure!(rhs == first, "inconsistent output prerequisites");
            } else {
                (result.files, pending) = prerequisites(rhs)?;
                expected_rhs = Some(rhs);
            }
        }
    }
    ensure!(
        expected_rhs.is_some() && pending.is_empty(),
        "missing dep-info rules or stubs"
    );
    Ok(result)
}
/// Whether a source can make rustc read files that it does not report: assembler
/// includes, which LLVM accepts in any letter case. `x.include` is a field. Returns the
/// paths that are written out, relative to where rustc runs. An error if it names a
/// verbatim native library: only libraries with the usual endings are keyed, so another
/// one could change without a miss.
pub fn unreported(source: &[u8]) -> Result<Option<Vec<PathBuf>>> {
    let found = mentions(source, |before| match before {
        // The end of an escape such as \n in a string.
        [.., b'\\', b'n' | b'r' | b't'] => false,
        [.., c] => c.is_ascii_alphanumeric() || b"_)]?".contains(c),
        [] => false,
    })?;
    let paths = found.iter().filter_map(|i| literal(&source[*i..]));
    Ok((!found.is_empty()).then(|| paths.collect()))
}
/// A path in quotes, which inside a string are escaped. None if it is put together from
/// parts, as in `concat!(".incbin \"", env!("OUT_DIR"), "/x\"")`.
fn literal(b: &[u8]) -> Option<PathBuf> {
    let b = b.trim_ascii_start();
    let escaped = b.strip_prefix(b"\\\"");
    let b = escaped.or_else(|| b.strip_prefix(b"\""))?;
    let mut path = &b[..b.iter().position(|c| *c == b'"')?];
    if escaped.is_some() {
        path = path.strip_suffix(b"\\")?;
    }
    let whole = !path.is_empty() && !path.contains(&b'{');
    whole.then(|| OsStr::from_bytes(path).into())
}
/// The places after each such word in any bytes. `field` tells, from what is before a
/// word, that it is none.
fn mentions(b: &[u8], field: impl Fn(&[u8]) -> bool) -> Result<Vec<usize>> {
    let mut found = vec![];
    // Whole libraries are searched, so look only where one of the words can start.
    for i in memchr::memchr2_iter(b'.', b'+', b) {
        let (before, rest) = b.split_at(i);
        let starts = |word: &[u8]| {
            let start = rest.get(..word.len());
            start.is_some_and(|w| w.eq_ignore_ascii_case(word))
        };
        let operand = |c: &u8| b" \t\"\\".contains(c);
        let end = if starts(b".incbin") {
            b".incbin".len()
        } else if starts(b".include") && rest.get(b".include".len()).is_some_and(operand) {
            b".include".len()
        } else {
            ensure!(
                !starts(b"+verbatim") || field(before),
                "a verbatim native library name"
            );
            continue;
        };
        if !field(before) {
            found.push(i + end);
        }
    }
    Ok(found)
}
/// The same for a finished library, which can export a macro. In its metadata the byte
/// before a string is the string's length, which can look like a letter. So can the length of
/// "Include" and 39 more bytes look like a dot. What is before a length is a zero; text has none,
/// as the metadata keeps what a macro says the way its source spells it.
pub fn exports_unreported(digests: &Digests, library: &Held) -> Result<bool> {
    // Change the name together with the rule.
    let name = ("unreported/5", library.digest(digests)?);
    let answer = |found: bool| Blob::bytes(&[found as u8]);
    let found = digests.remembered(&name, || {
        let is_length = |before: &[u8]| before.ends_with(&[0]);
        let none = mentions(&library.bytes()?, is_length)?.is_empty();
        Ok(answer(!none))
    })?;
    Ok(found == answer(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rustc_rules_and_env_records() {
        let parsed = parse(b"main.d: main.rs input\\ file\n\nlibmain.rmeta: main.rs input\\ file\n\nmain.rs:\ninput\\ file:\n\n# env-dep:A=x\\\\y\\nz\\rt\n# env-dep:B=\n# env-dep:C\n# env-dep:D= =#\t \\n\n").unwrap();
        assert_eq!(
            parsed.outputs,
            [PathBuf::from("main.d"), "libmain.rmeta".into()]
        );
        assert_eq!(
            parsed.files,
            [PathBuf::from("main.rs"), "input file".into()]
        );
        assert_eq!(
            parsed.env,
            BTreeMap::from([
                ("A".into(), Some("x\\y\nz\rt".into())),
                ("B".into(), Some(String::new())),
                ("C".into(), None),
                ("D".into(), Some(" =#\t \n".into()))
            ])
        );
    }

    #[test]
    fn distinct_hyphenated_names_and_values() {
        let d = parse(b"x: a\na:\n# env-dep:CARGO_BIN_EXE_unit-tool\n# env-dep:CARGO_BIN_EXE_unit_tool=\n# env-dep:ANY-other=first=second\n").unwrap();
        assert_eq!(d.env.len(), 3);
        assert_eq!(d.env["CARGO_BIN_EXE_unit-tool"], None);
        assert_eq!(d.env["CARGO_BIN_EXE_unit_tool"].as_deref(), Some(""));
        assert_eq!(d.env["ANY-other"].as_deref(), Some("first=second"));
        assert!(parse(b"x: a\na:\n# env-dep:x-y\n# env-dep:x-y=\n").is_err());
        assert!(parse(b"x: a\na:\n# env-dep:x-y=\xff\n").is_err());
    }

    #[test]
    fn a_source_from_stdin_is_not_listed() {
        let d = parse(b"/t/x.d: \n\n/t/x: \n\n# env-dep:K=v\n").unwrap();
        assert_eq!((d.outputs.len(), d.files.len(), d.env.len()), (2, 0, 1));
    }

    #[test]
    fn refuse_partial_or_ambiguous_evidence() {
        for bad in [
            "",
            "x: a\n",
            "x: a\na:",
            "x: a b\na:\n",
            "x: a\nb:\n",
            "x y: a\na:\n",
            "x: a\ny: b\na:\nb:\n",
            "x: a a\na:\n",
            "x: a\nx: a\na:\n",
            "x: a\\\n b\na:\nb:\n",
            "x: a\tb\na:\nb:\n",
            "x: a\\b\na\\b:\n",
            "x: a$\na$:\n",
            "x: a\na:\n# metadata\n",
            "x: a\na:\n# env-dep:K=\\t\n",
            "x: a\na:\n# env-dep:K\n# env-dep:K=\n",
            "x: a\na:\n# env-dep:=v\n",
        ] {
            assert!(parse(bad.as_bytes()).is_err(), "accepted {bad:?}");
        }
        assert!(parse(b"x: a\na:\n# env-dep:K=\xff\n").is_err());
        assert!(parse(&vec![b'\n'; MAX_BYTES + 1]).is_err());
    }

    #[test]
    fn unreported_file_reads_are_found() {
        for s in [
            ".incbin \"x\"",
            ".INCBIN \"x\"",
            ".IncBin \"x\"",
            " .include \"x\"",
            " .INCLUDE\t\"x\"",
            "asm!(\".include \\\"x\\\"\")",
            r#"nop\n.include "x""#,
            r#"nop\t.include "x""#,
            "nop;.include \"x\"",
            "label:.include \"x\"",
        ] {
            assert!(unreported(s.as_bytes()).unwrap().is_some(), "{s}");
        }
        for s in [
            "match &self.include {",
            "f(x).include \n",
            "x[0].include \n",
            "f()?.include \n",
            "x1.include \n",
        ] {
            assert!(unreported(s.as_bytes()).unwrap().is_none(), "{s}");
        }
        // A string of 65 bytes in metadata.
        assert_eq!(mentions(b"A.include \"x\"", |_| false).unwrap(), [9]);
        for (s, path) in [
            (r#"".incbin \"a/b.bin\"""#, Some("a/b.bin")),
            (r##"r#".incbin "a b", 4"#"##, Some("a b")),
            (r#"concat!(".incbin \"", env!("OUT_DIR"), "/x\"")"#, None),
            (r#"concat!(".incbin \"a/", "x\"")"#, None),
            ("// .incbin", None),
        ] {
            let found = unreported(s.as_bytes()).unwrap().unwrap();
            assert_eq!(found, Vec::from_iter(path.map(PathBuf::from)), "{s}");
        }
        assert!(unreported(b"+verbatim").is_err());
        let other = unreported(b"#include <x> a.includes(b) include_str!()");
        assert!(other.unwrap().is_none());
    }
}
