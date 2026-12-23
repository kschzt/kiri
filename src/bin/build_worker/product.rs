//! Product AC boundary. A discovery record is not an argument to this API.
//! QualifiedInputs has no Deserialize implementation or production constructor
//! from a hint. Admission must bind the current compiler and resolver first.
use anyhow::{ensure, Result};
use cargo_kiri::Blob;
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Serialize)]
pub(super) struct QualifiedInputs {
    // Digests of canonical, versioned manifests; ordered argv includes cwd,
    // environment distinguishes absent values, resolution includes precedence.
    frontend: Blob,
    tools_and_runtime: Blob,
    invocation: Blob,
    rust_inputs: Blob,
    resolved_link_inputs: Blob,
    slots: Vec<(String, u32)>,
}
pub(super) struct Proof {
    pub(super) frontend: Blob,
    pub(super) runtime: Blob,
    pub(super) invocation: Blob,
    pub(super) rust_inputs: Blob,
    pub(super) linked: Blob,
    pub(super) slots: Vec<(String, u32)>,
}
impl QualifiedInputs {
    pub(super) fn from_closed(p: Proof) -> Self {
        Self {
            frontend: p.frontend,
            tools_and_runtime: p.runtime,
            invocation: p.invocation,
            rust_inputs: p.rust_inputs,
            resolved_link_inputs: p.linked,
            slots: p.slots,
        }
    }
    pub(super) fn identity(&self) -> Result<(Blob, Vec<String>, Vec<u32>)> {
        for b in [
            &self.frontend,
            &self.tools_and_runtime,
            &self.invocation,
            &self.rust_inputs,
            &self.resolved_link_inputs,
        ] {
            b.validate()?;
        }
        let mut seen = BTreeSet::new();
        ensure!(!self.slots.is_empty() && self.slots.len() <= 16);
        for (n, m) in &self.slots {
            ensure!(
                !n.is_empty()
                    && n.len() <= 255
                    && n.as_bytes()[0].is_ascii_alphanumeric()
                    && n.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                    && seen.insert(n)
            );
            ensure!(matches!(m, 0o600 | 0o644 | 0o664 | 0o700 | 0o755 | 0o775));
        }
        let (names, modes) = self.slots.iter().cloned().unzip();
        Ok((
            Blob::of(&("kiri/isolated-reported-dso-product/1", self))?,
            names,
            modes,
        ))
    }
}
