//! Facts of the native GNU/Linux host. The worker only ever runs on the machine
//! it was compiled for, so its own architecture selects them; the compiler, cc
//! and every ELF input must then agree. Any other architecture stays local.
use anyhow::{ensure, Context, Result};
use std::{env::consts::ARCH, path::PathBuf};

const ARM64: bool = cfg!(target_arch = "aarch64");
/// ELF `e_machine`.
pub(crate) const MACHINE: u16 = if ARM64 { 183 } else { 62 };

pub(crate) fn triple() -> String {
    format!("{ARCH}-unknown-linux-gnu")
}
/// Target directory below a Rust sysroot.
pub(crate) fn rustlib() -> PathBuf {
    PathBuf::from("lib/rustlib").join(triple())
}
/// Linker-script name of the native ELF format.
pub(crate) fn bfd_format() -> &'static str {
    if ARM64 {
        "elf64-littleaarch64"
    } else {
        "elf64-x86-64"
    }
}
/// rustc's own cc arguments for the bundled LLD. Only x86 GCC accepts -m64.
pub(crate) fn lld_driver_flags() -> Vec<String> {
    let mut flags = vec!["-fuse-ld=lld".to_owned()];
    if !ARM64 {
        flags.insert(0, "-m64".to_owned());
    }
    flags
}
/// rustc links x86-64 GNU executables with its bundled LLD, and ARM64 ones with
/// the system linker. Only LLD's inputs are modeled for executable reuse.
pub(crate) const LINKS_WITH_LLD: bool = !ARM64;

/// Native 64-bit little-endian ELF of this `e_type`.
pub(crate) fn elf(b: &[u8], kind: u16) -> bool {
    b.len() >= 64
        && b.starts_with(b"\x7fELF\x02\x01\x01")
        && b[16..18] == kind.to_le_bytes()
        && b[18..20] == MACHINE.to_le_bytes()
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

/// `_start` that exits with `number()`.
#[cfg(test)]
pub(crate) fn test_start() -> &'static str {
    if ARM64 {
        ".text\n.global _start\n_start: bl number\nmov x8,#93\nsvc #0\n"
    } else {
        ".text\n.global _start\n_start: call number\nmov %eax,%edi\nmov $60,%eax\nsyscall\n.section .note.GNU-stack,\"\",@progbits\n"
    }
}
#[cfg(test)]
pub(crate) fn test_emulation() -> &'static str {
    if ARM64 {
        "aarch64linux"
    } else {
        "elf_x86_64"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archive_names_and_native_elf() -> Result<()> {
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
        let mut e = [0; 64];
        e[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        e[16] = 1;
        for (machine, other) in [(62u16, 183u16), (183, 62)] {
            e[18..20].copy_from_slice(&machine.to_le_bytes());
            assert_eq!(elf(&e, 1), machine == MACHINE && other != MACHINE);
            assert!(!elf(&e, 3));
        }
        Ok(())
    }
}
