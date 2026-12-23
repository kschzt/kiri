//! Facts of the native GNU/Linux host. The worker only ever runs on the machine
//! it was compiled for, so its own architecture selects them; the compiler, cc
//! and every ELF input must then agree. Any other architecture stays local.
use anyhow::{ensure, Context, Result};
use std::{env::consts::ARCH, path::PathBuf};

const ARM64: bool = cfg!(target_arch = "aarch64");
pub(crate) fn triple() -> String {
    format!("{ARCH}-unknown-linux-gnu")
}
/// Target directory below a Rust sysroot.
pub(crate) fn rustlib() -> PathBuf {
    PathBuf::from("lib/rustlib").join(triple())
}
/// rustc's own cc arguments for the bundled LLD. Only x86 GCC accepts -m64.
pub(crate) fn lld_driver_flags() -> Vec<String> {
    let mut flags = vec!["-fuse-ld=lld".to_owned()];
    if !ARM64 {
        flags.insert(0, "-m64".to_owned());
    }
    flags
}
/// Member names and contents of a regular (not thin) GNU archive, without its
/// symbol and string tables.
pub(crate) fn archive(b: &[u8]) -> Result<Vec<(&[u8], &[u8])>> {
    ensure!(b.starts_with(b"!<arch>\n"), "not a regular archive");
    let mut members = Vec::new();
    let mut names: &[u8] = b"";
    let mut i = 8;
    while i < b.len() {
        let head = b.get(i..i + 60).context("archive header")?;
        ensure!(&head[58..] == b"`\n", "archive header");
        let size: usize = std::str::from_utf8(&head[48..58])?.trim().parse()?;
        let start = i + 60;
        let data = b
            .get(start..start.checked_add(size).context("archive size")?)
            .context("truncated archive")?;
        match head[..16].trim_ascii_end() {
            b"/" | b"/SYM64/" => {}
            b"//" => names = data,
            name => {
                let long = name
                    .strip_prefix(b"/")
                    .map(|n| -> Result<&[u8]> {
                        let at: usize = std::str::from_utf8(n)?.parse()?;
                        let rest = names.get(at..).context("archive name")?;
                        Ok(rest.split(|c| *c == b'\n').next().unwrap_or(rest))
                    })
                    .transpose()?
                    .unwrap_or(name);
                members.push((long.strip_suffix(b"/").unwrap_or(long), data));
            }
        }
        i = start + size + size % 2;
    }
    ensure!(i == b.len(), "truncated archive");
    Ok(members)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archive_names() -> Result<()> {
        let head = |n: &str, size: usize| format!("{n:<16}{:<32}{size:<10}`\n", "");
        let mut b = b"!<arch>\n".to_vec();
        for (n, d) in [
            ("//", "a_long_member.o/\n"),
            ("/0", "one"),
            ("b.o/", "two!"),
        ] {
            b.extend(head(n, d.len()).as_bytes());
            b.extend(d.as_bytes());
            if d.len() % 2 == 1 {
                b.push(b'\n');
            }
        }
        assert_eq!(
            archive(&b)?,
            [(&b"a_long_member.o"[..], &b"one"[..]), (b"b.o", b"two!")]
        );
        assert!(archive(&b[..b.len() - 1]).is_err());
        assert!(archive(b"!<thin>\n").is_err());
        assert!(archive(b"!<arch>\n")?.is_empty());
        Ok(())
    }
}
