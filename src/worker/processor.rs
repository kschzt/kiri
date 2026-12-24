//! Commands that ask for "native" code. Their result fits this machine's processor,
//! so the processor belongs in the key and the command must run on this machine.
use super::digest::key;
use crate::Blob;
use anyhow::Result;
use std::collections::BTreeSet;

/// True if one of these arguments or variable values has an option such as
/// `-march=native` or `-Ctarget-cpu=native`, also inside another argument.
pub fn native<'a>(texts: impl IntoIterator<Item = &'a str>) -> bool {
    let end = |c: char| c.is_whitespace() || "\x1f,;\"'".contains(c);
    texts.into_iter().flat_map(|t| t.split(end)).any(|w| {
        w.strip_suffix("=native").is_some_and(|o| {
            ["march", "mtune", "mcpu", "target-cpu"]
                .iter()
                .any(|n| o.ends_with(n))
        })
    })
}
/// The key `made`, joined with this machine's processor if the texts ask for it.
pub fn bind<'a>(made: Blob, texts: impl IntoIterator<Item = &'a str>) -> Result<Blob> {
    if !native(texts) {
        return Ok(made);
    }
    key(&("kiri/native/1", made, model()?))
}
/// What compilers look at: the model, its caches and its features.
#[cfg(not(target_os = "macos"))]
fn model() -> Result<BTreeSet<String>> {
    Ok(kept(&std::fs::read_to_string("/proc/cpuinfo")?))
}
#[cfg(not(target_os = "macos"))]
fn kept(all: &str) -> BTreeSet<String> {
    const KEEP: [&str; 13] = [
        "vendor_id",
        "cpu family",
        "model",
        "model name",
        "stepping",
        "cache size",
        "flags",
        "CPU implementer",
        "CPU architecture",
        "CPU variant",
        "CPU part",
        "CPU revision",
        "Features",
    ];
    let counts = |l: &&str| {
        let name = l.split_once(':').map(|(k, _)| k.trim());
        name.is_some_and(|k| KEEP.contains(&k))
    };
    all.lines().filter(counts).map(Into::into).collect()
}
/// The same. Compilers go by the family, and on Intel by the features. Some of these are
/// missing on some processors.
#[cfg(target_os = "macos")]
fn model() -> Result<BTreeSet<String>> {
    let names = [
        "hw.cputype",
        "hw.cpusubtype",
        "hw.cpufamily",
        "hw.cpusubfamily",
        "machdep.cpu.brand_string",
        "machdep.cpu.family",
        "machdep.cpu.model",
        "machdep.cpu.stepping",
        "machdep.cpu.features",
        "machdep.cpu.leaf7_features",
        "machdep.cpu.extfeatures",
    ];
    let o = std::process::Command::new("/usr/sbin/sysctl")
        .args(names)
        .output()?;
    let text = String::from_utf8(o.stdout)?;
    anyhow::ensure!(text.contains("hw.cpufamily"), "unknown processor");
    Ok(text.lines().map(Into::into).collect())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_options_count() {
        for yes in [
            "-march=native",
            "-O2 -mtune=native",
            "-O2\x1f-Ctarget-cpu=native",
            "target-cpu=native",
            "gcc -mcpu=native -g",
            "link-arg=-march=native",
            "-Wl,-mllvm,-mcpu=native",
        ] {
            assert!(native([yes]), "{yes}");
        }
        for no in [
            "-I/src/native/include",
            "native",
            "-L native=/x",
            "-march=armv8-a",
            "kind=native",
        ] {
            assert!(!native([no]), "{no}");
        }
    }
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn processors_differ_by_features_not_speed() {
        let a = "processor\t: 0\nmodel name\t: X\ncpu MHz\t: 1.0\nflags\t: a b\n";
        assert_eq!(
            kept(a),
            kept(&a.replace("1.0", "2.0").replace(": 0", ": 1"))
        );
        assert_ne!(kept(a), kept(&a.replace("a b", "a")));
    }
}
