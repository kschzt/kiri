//! Product AC boundary. A discovery record is not an argument to this API.
//! QualifiedInputs has no Deserialize implementation or production constructor
//! from a hint. Admission must bind the current compiler and resolver first.
use super::verified_store::Backend;
use anyhow::{ensure, Result};
use cargo_kiri::Blob;
use serde::Serialize;
use std::{collections::BTreeSet, path::Path};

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
    pub(super) async fn publish(
        &self,
        store: &Backend,
        out: &Path,
        stdout: &[u8],
        stderr: &[u8],
    ) -> Result<()> {
        let (key, names, modes) = self.identity()?;
        store
            .publish(&key.hash, &names, out, stdout, stderr, Some(&modes))
            .await?;
        Ok(())
    }
    pub(super) async fn restore(
        &self,
        store: &Backend,
        out: &Path,
    ) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let (key, names, modes) = self.identity()?;
        Ok(store
            .restore(&key.hash, &names, out, true, Some(&modes))
            .await?
            .map(|(a, b, ..)| (a, b)))
    }
}

/// The resolver may use a discovery hint to locate evidence, never as the AC key.
/// None means the resolver could not bind current inputs; no product AC was read.
/// The caller holds its input and output custody throughout this call.
pub(super) enum Lookup {
    Local,
    Miss,
    Installed(Vec<u8>, Vec<u8>),
}
pub(super) async fn lookup_current<H>(
    store: &Backend,
    out: &Path,
    hint: Option<&H>,
    resolve: impl FnOnce(Option<&H>) -> Result<Option<QualifiedInputs>>,
) -> Result<Lookup> {
    let Some(inputs) = resolve(hint)? else {
        return Ok(Lookup::Local);
    };
    Ok(match inputs.restore(store, out).await? {
        Some((a, b)) => Lookup::Installed(a, b),
        None => Lookup::Miss,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, fs::File, os::unix::fs::PermissionsExt, process::Command};
    fn file(p: &Path) -> Result<Blob> {
        Ok(Blob::read(File::open(p)?)?)
    }
    // Store-mechanics test, not an admission fixture. Use real compiler files;
    // the test supplies component digests, not a proof of a complete closure.
    #[test]
    fn real_product_roundtrip_and_rejection() -> Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let t=tempfile::tempdir()?; let d=t.path();
            let src=d.join("main.rs");fs::write(&src,"unsafe extern \"C\" {fn selected()->i32;} fn main(){println!(\"{}\",unsafe{selected()});}")?;
            let native=d.join("libselected.a");
            let library=|n:i32|->Result<()> {fs::write(d.join("selected.c"),format!("int selected(void){{return {n};}}"))?;
                ensure!(Command::new("cc").current_dir(d).args(["-c","selected.c","-o","selected.o"]).status()?.success());
                ensure!(Command::new("ar").current_dir(d).args(["rcs","libselected.a","selected.o"]).status()?.success()); Ok(())};
            library(42)?;
            let out=d.join("out");fs::create_dir(&out)?;
            let args=["main.rs","--emit=dep-info=out/demo.d,link=out/demo","-Lnative=.","-lstatic=selected"];
            let c=Command::new("rustc").args(args).current_dir(d).output()?;ensure!(c.status.success(),"{}",String::from_utf8_lossy(&c.stderr));
            let slots=["demo","demo.d"].into_iter().map(|n|Ok((n.to_owned(),out.join(n).metadata()?.permissions().mode()&0o7777))).collect::<Result<Vec<_>>>()?;
            let mut q=QualifiedInputs{frontend:Blob::bytes(b"test/front"),tools_and_runtime:Blob::bytes(b"test/tools"),invocation:Blob::of(&args)?,rust_inputs:file(&src)?,resolved_link_inputs:file(&native)?,slots};
            let url=format!("file://{}",d.join("cache").display());let w=Backend::new(&url,true).await?;let r=Backend::new(&url,false).await?;
            assert!(matches!(lookup_current(&r,&out,Some(&"found-index"),|_|Ok(None)).await?,Lookup::Local));
            let fresh=d.join("empty");fs::create_dir(&fresh)?;assert!(q.restore(&r,&fresh).await?.is_none());
            q.publish(&w,&out,&c.stdout,&c.stderr).await?;assert_eq!(q.restore(&r,&fresh).await?,Some((c.stdout,c.stderr)));
            for (n,m) in &q.slots {assert_eq!(file(&fresh.join(n))?,file(&out.join(n))?);assert_eq!(fresh.join(n).metadata()?.permissions().mode()&0o7777,*m);}
            assert_eq!(Command::new(fresh.join("demo")).output()?.stdout,b"42\n");
            let old=q.resolved_link_inputs.clone();library(43)?;q.resolved_link_inputs=file(&native)?;assert_ne!(q.resolved_link_inputs,old);
            let miss=d.join("miss");fs::create_dir(&miss)?;assert!(q.restore(&r,&miss).await?.is_none());
            assert!(Command::new("rustc").args(args).current_dir(d).status()?.success());assert_eq!(Command::new(out.join("demo")).output()?.stdout,b"43\n");
            q.resolved_link_inputs=old;let elf=file(&fresh.join("demo"))?;let cas=d.join("cache/objects").join(format!("{}-{}",elf.hash,elf.size));let mut bytes=fs::read(&cas)?;bytes[0]^=1;fs::write(cas,bytes)?;
            assert!(q.restore(&r,&miss).await.is_err());assert!(fs::read_dir(&miss)?.next().is_none()); Ok(())
        })
    }
}
