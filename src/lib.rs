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
use std::io::Read;

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Blob {
    pub hash: String,
    pub size: u64,
}

impl Blob {
    pub fn bytes(bytes: &[u8]) -> Self {
        Self {
            hash: format!("{:x}", Sha256::digest(bytes)),
            size: bytes.len() as u64,
        }
    }
    pub fn read(mut input: impl Read) -> Result<Self> {
        let mut h = Sha256::new();
        let size = std::io::copy(&mut input, &mut h)?;
        Ok(Self {
            hash: format!("{:x}", h.finalize()),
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
