//! Whether to ask for the result of the whole request before Cargo looks into its target folder.
use crate::{
    cargo_config::Config,
    worker::{clean, TEMPORARY},
};
use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

/// Cargo's target folder for this command, if nothing is in it. In one that is kept Cargo finds
/// things fresh, and a finished one would not fit into it. Also a file of the user's could be what
/// a command reads. And where Cargo has noted the version of the compiler, it does not ask for it,
/// so it would not wait.
///
/// If this is not where Cargo builds after all, nothing is ever stored for it.
pub(super) fn empty_target(args: &[OsString]) -> Option<PathBuf> {
    let cwd = env::current_dir().ok()?;
    let target = target(args, &cwd)?;
    let Ok(inside) = fs::read_dir(&target) else {
        return (!target.exists()).then_some(target);
    };
    let names: Vec<_> = inside.flatten().map(|e| e.file_name()).collect();
    // What a restore works in. One that was killed leaves it.
    let ours = |n: &OsString| n.as_encoded_bytes().starts_with(TEMPORARY.as_bytes());
    if names.iter().any(ours) {
        let _ = clean(&target, TEMPORARY);
    }
    let empty = names.iter().all(|n| n == "CACHEDIR.TAG" || ours(n));
    empty.then_some(target)
}
fn target(args: &[OsString], cwd: &Path) -> Option<PathBuf> {
    let own: Vec<_> = args.iter().take_while(|a| *a != "--").collect();
    let value = |name: &str| {
        (0..own.len()).rev().find_map(|i| {
            if own[i] == name {
                return own.get(i + 1).map(PathBuf::from);
            }
            let rest = own[i].to_str()?.strip_prefix(name)?;
            rest.strip_prefix('=').map(PathBuf::from)
        })
    };
    let var = |name| env::var_os(name).filter(|v| !v.is_empty());
    let config = Config::of(args)?;
    // It runs in another folder, or has its intermediate files in one.
    let elsewhere = own.iter().any(|a| *a == "-C") || config.build("build-dir").is_some();
    if elsewhere {
        return None;
    }
    let named = value("--target-dir").or_else(|| var("CARGO_TARGET_DIR").map(Into::into));
    let set = || config.build("target-dir").map(|(v, dir)| dir.join(v));
    if let Some(target) = named.map(|t| cwd.join(t)).or_else(set) {
        return Some(target);
    }
    let start = match value("--manifest-path") {
        Some(p) => cwd.join(p).parent()?.to_owned(),
        None => cwd.to_owned(),
    };
    Some(workspace(&start)?.join("target"))
}
/// The root of the workspace that `start` is in.
fn workspace(start: &Path) -> Option<PathBuf> {
    let read = |d: &Path| {
        let text = fs::read_to_string(d.join("Cargo.toml")).ok()?;
        text.parse::<toml::Table>().ok()
    };
    let mut found = start.ancestors().filter_map(|d| Some((d, read(d)?)));
    let (package, manifest) = found.next()?;
    if manifest.contains_key("workspace") {
        return Some(package.into());
    }
    let named = manifest.get("package").and_then(|p| p.get("workspace"));
    if let Some(root) = named.and_then(|r| r.as_str()) {
        return package.join(root).canonicalize().ok();
    }
    let root = found.find(|(_, m)| m.contains_key("workspace"));
    Some(root.map_or(package, |(d, _)| d).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_folder_belongs_to_the_workspace() {
        let t = tempfile::tempdir().unwrap();
        let top = t.path().canonicalize().unwrap();
        let write = |p: &str, text: &str| {
            fs::create_dir_all(top.join(p)).unwrap();
            fs::write(top.join(p).join("Cargo.toml"), text).unwrap();
        };
        let package = "[package]\nname='a'\n";
        write("alone", package);
        write("many", "[workspace]\nmembers=['a']\n");
        write("many/a", package);
        write("many/own", &format!("{package}[workspace]\n"));
        write("aside", &format!("{package}workspace='../many'\n"));
        fs::create_dir_all(top.join("many/a/src")).unwrap();
        for (start, root) in [
            ("alone", "alone"),
            ("many", "many"),
            ("many/a/src", "many"),
            ("many/own", "many/own"),
            ("aside", "many"),
        ] {
            assert_eq!(workspace(&top.join(start)), Some(top.join(root)), "{start}");
        }
        assert_eq!(workspace(&top), None);
    }
}
