//! Cargo builds with a shared cache. The compiler wrapper is in `src/worker`.
mod checkout;
pub mod session;

#[cfg(all(target_os = "linux", feature = "remote-execution"))]
pub mod execution;
#[cfg(target_os = "linux")]
mod proto;
#[cfg(target_os = "linux")]
pub mod remote;
#[cfg(target_os = "linux")]
pub mod worker;

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fmt::Write,
    io::{ErrorKind, Read},
};

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Blob {
    pub hash: String,
    pub size: u64,
}

fn hex(digest: impl AsRef<[u8]>) -> String {
    let mut text = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

impl Blob {
    pub fn bytes(bytes: &[u8]) -> Self {
        Self {
            hash: hex(Sha256::digest(bytes)),
            size: bytes.len() as u64,
        }
    }
    pub fn read(mut input: impl Read) -> Result<Self> {
        let (mut h, mut size) = (Sha256::new(), 0);
        let mut part = vec![0; 128 << 10];
        loop {
            let n = match input.read(&mut part) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            h.update(&part[..n]);
            size += n as u64;
        }
        Ok(Self {
            hash: hex(h.finalize()),
            size,
        })
    }
    pub fn of(value: &impl Serialize) -> Result<Self> {
        Ok(Self::bytes(&serde_json::to_vec(value)?))
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.size <= 64 << 30
                && self.hash.len() == 64
                && self
                    .hash
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "invalid digest"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn digests_are_sha256_in_lower_case() -> Result<()> {
        let known = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(Blob::bytes(b"abc").hash, known);
        // More than one part, and not a whole number of them.
        let zeros = Blob::read(std::io::repeat(0).take(1_000_000))?;
        let known = "d29751f2649b32ff572b5e0a9f541ea660a50f94ff0beedfb0b692b924cc8025";
        assert_eq!((zeros.hash.as_str(), zeros.size), (known, 1_000_000));
        Ok(())
    }
}
