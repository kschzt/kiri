//! The variables that the project itself sets, in `[env]` of its Cargo configuration.
use crate::worker::{executor::Request, sent::Sent};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

/// Those whose value here is the one that a file of the project has, if a worker can have that
/// file. `own`: the folders of the command. Cargo reads the files from its own folder upwards. Those
/// next to no package, and the one in Cargo's home, are the user's and not the project's. Which
/// file or user has the last word does not matter: another value is not in the file.
pub fn written(request: &Request, own: &[PathBuf]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let home = request.cargo_home();
    let home = home.and_then(|h| h.canonicalize().ok());
    let mut sent = Sent::new(own.iter().cloned());
    for dir in request.cargo.iter().flat_map(|d| d.ancestors()) {
        let settings = dir.join(".cargo");
        let users = settings.canonicalize().ok() == home || !dir.join("Cargo.toml").is_file();
        for name in ["config", "config.toml"].iter().filter(|_| !users) {
            let file = settings.join(name);
            if !file.is_file() || sent.look(&file).is_err() || !sent.whole(&file) {
                continue;
            }
            let text = fs::read_to_string(&file).unwrap_or_default();
            found.extend(same(request, &text, dir));
        }
    }
    found
}
/// The names in this file whose value is the same in the environment. A relative one is a path
/// from `dir`, which Cargo puts before it as it is.
fn same(request: &Request, text: &str, dir: &Path) -> Vec<String> {
    let table = text.parse::<toml::Table>().unwrap_or_default();
    let set = table.get("env").and_then(|e| e.as_table());
    let same = |v: &toml::Value, k: &String| {
        let text = v.as_str().or_else(|| v.get("value")?.as_str())?;
        let relative = v.get("relative").and_then(|r| r.as_bool());
        let now = request.var(k)?;
        Some(match relative.unwrap_or(false) {
            true => now == dir.join(text).as_os_str(),
            false => now == text,
        })
    };
    let names = set.into_iter().flatten();
    let names = names.filter(|(k, v)| same(v, k).unwrap_or(false));
    names.map(|(k, _)| k.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::executor::Request;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn only_what_stands_in_a_file_of_the_project_is_known() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        let sub = top.join("ws/sub");
        for d in [&top, &top.join("ws"), &sub, &top.join("home")] {
            fs::create_dir_all(d.join(".cargo")).unwrap();
            fs::set_permissions(d, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let write = |at: &str, text: &str| fs::write(top.join(at), text).unwrap();
        write(".cargo/config.toml", "[env]\nABOVE = 'a'");
        write("home/.cargo/config.toml", "[env]\nHOME_ONE = 'h'");
        for package in ["ws", "ws/sub", "home"] {
            write(&format!("{package}/Cargo.toml"), "");
        }
        let file = "[env]\nPLAIN = 'p'\nOTHER = 'file'\nUNSET = 'u'\nEMPTY = ''\n\
                    FORCED = { value = 'f', force = true }\n\
                    REL = { value = 'a/../b', relative = true }\n\
                    ABS = { value = '/abs', relative = true }\nNUMBER = 4\n";
        write("ws/.cargo/config.toml", file);
        write("ws/sub/.cargo/config", "[env]\nSUB = { value = 's' }");
        let there = top.join("ws/a/../b").into_os_string();
        let vars = [
            ("ABOVE", "a"),
            ("HOME_ONE", "h"),
            ("PLAIN", "p"),
            ("OTHER", "the user's"),
            ("EMPTY", ""),
            ("FORCED", "f"),
            ("REL", there.to_str().unwrap()),
            ("ABS", "/abs"),
            ("NUMBER", "4"),
            ("SUB", "s"),
            ("CARGO_HOME", top.join("home/.cargo").to_str().unwrap()),
        ]
        .map(|(k, v)| (k.into(), v.into()));
        let request = |cargo: &Path| Request {
            program: "rustc".into(),
            args: vec![],
            cwd: top.join("ws"),
            env: vars.clone().into(),
            script: false,
            doctest: None,
            id: String::new(),
            watch: None,
            announced: false,
            cargo: Some(cargo.into()),
        };
        let names = |cargo: &Path| {
            written(&request(cargo), &[])
                .into_iter()
                .collect::<Vec<_>>()
        };
        let ws = ["ABS", "EMPTY", "FORCED", "PLAIN", "REL"];
        assert_eq!(names(&top.join("ws")), ws);
        assert_eq!(names(&sub), [&ws[..], &["SUB"]].concat());
        assert!(names(&top.join("home")).is_empty());
        // A file that a worker may not have.
        let file = top.join("ws/.cargo/config.toml");
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(names(&sub), ["SUB"]);
    }
}
