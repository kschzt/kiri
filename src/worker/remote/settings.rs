//! The variables that the project itself sets, in `[env]` of its Cargo configuration.
use crate::worker::{executor::Request, sent::Sent};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

/// Cargo's home, and the one that it has if nobody names another. As they are and as they are
/// really called.
fn homes(request: &Request) -> BTreeSet<PathBuf> {
    let usual = request.var("HOME").map(|h| Path::new(h).join(".cargo"));
    let homes = request.cargo_home().into_iter().chain(usual);
    homes.filter_map(|h| h.canonicalize().ok()).collect()
}
/// The folders with Cargo's configuration that it reads from `dir`, without its home. With
/// whether it is the project's: the one of a folder with a package. Any other is the user's.
fn folders(dir: &Path, homes: &BTreeSet<PathBuf>) -> Vec<(PathBuf, bool)> {
    let all = dir.ancestors().map(|d| (d.join(".cargo"), d));
    let all = all.map(|(at, d)| {
        let home = at.canonicalize().is_ok_and(|at| homes.contains(&at));
        (at, !home && d.join("Cargo.toml").is_file())
    });
    all.collect()
}
/// Where Cargo puts the packages that it fetches.
pub fn fetched(request: &Request) -> Vec<PathBuf> {
    let all = homes(request).into_iter();
    all.flat_map(|h| ["registry/src", "git/checkouts"].map(|d| h.join(d)))
        .collect()
}
const FILES: [&str; 2] = ["config", "config.toml"];
/// The real places of what may hold a secret of the user's, whatever its mode is: Cargo's
/// credentials, and a configuration that is not the project's and has a secret in it.
pub fn private(request: &Request) -> BTreeSet<PathBuf> {
    let homes = homes(request);
    let credentials = homes
        .iter()
        .flat_map(|h| ["credentials", "credentials.toml"].map(|n| h.join(n)));
    let above = [request.cargo.as_deref(), Some(&request.cwd)];
    let above = above.into_iter().flatten().flat_map(|d| folders(d, &homes));
    let users = above.filter(|(_, project)| !project).map(|(at, _)| at);
    let users: BTreeSet<_> = homes.iter().cloned().chain(users).collect();
    let files = users.iter().flat_map(|d| FILES.map(|n| d.join(n)));
    let files = files.filter(|p| p.is_file() && !fs::read_to_string(p).is_ok_and(|t| is_open(&t)));
    let all = credentials.chain(files);
    all.filter_map(|p| p.canonicalize().ok()).collect()
}
/// Whether this configuration has nothing that could be a secret, nor names another one.
fn is_open(text: &str) -> bool {
    fn secret(k: &str, v: &toml::Value) -> bool {
        k == "token"
            || k.starts_with("secret-key")
            || match v {
                toml::Value::String(s) => has_password(s),
                toml::Value::Array(all) => all.iter().any(|v| secret("", v)),
                toml::Value::Table(all) => all.iter().any(|(k, v)| secret(k, v)),
                _ => false,
            }
    }
    text.parse::<toml::Table>().is_ok_and(|all| {
        let more = ["env", "include"].iter().any(|k| all.contains_key(*k));
        !more && !all.iter().any(|(k, v)| secret(k, v))
    })
}
/// `user:password@host`, or `https://token@host`. Not `ssh://git@host`.
fn has_password(address: &str) -> bool {
    let (scheme, rest) = address.split_once("://").unwrap_or(("", address));
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let user = host.rsplit_once('@').map(|(user, _)| user);
    user.is_some_and(|u| u.contains(':') || scheme.contains("http"))
}
/// Those whose value here is the one that a file of the project has, if a worker can have that
/// file. `own`: the folders of the command. Which file or user has the last word does not matter:
/// another value is not in the file.
pub fn written(request: &Request, own: &[PathBuf]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut sent = Sent::new(own.iter().cloned(), BTreeSet::new());
    let cargo = request.cargo.iter();
    let folders = cargo.flat_map(|d| folders(d, &homes(request)));
    for (at, _) in folders.filter(|(_, project)| *project) {
        for file in FILES.map(|n| at.join(n)) {
            if !file.is_file() || sent.look(&file).is_err() || !sent.whole(&file) {
                continue;
            }
            let text = fs::read_to_string(&file).unwrap_or_default();
            found.extend(same(request, &text, at.parent().unwrap_or(&at)));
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
        // The folder that the test itself has can be closed to others.
        let names = |cargo: &Path, own: &Path| {
            let names = written(&request(cargo), &[own.to_owned()]);
            names.into_iter().collect::<Vec<_>>()
        };
        let ws = ["ABS", "EMPTY", "FORCED", "PLAIN", "REL"];
        assert_eq!(names(&top.join("ws"), &top), ws);
        assert_eq!(names(&sub, &top), [&ws[..], &["SUB"]].concat());
        assert!(names(&top.join("home"), &top).is_empty());
        // A file that a worker may not have.
        let file = top.join("ws/.cargo/config.toml");
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(names(&sub, &sub), ["SUB"]);
    }
    #[test]
    fn a_configuration_with_a_secret_is_known() {
        for open in [
            "",
            "[net]\ngit-fetch-with-cli = true\n[build]\nrustflags = ['-Clink-arg=-fuse-ld=lld']",
            "[registries.a]\nindex = 'ssh://git@host/index'\ncredential-provider = 'cargo:token'",
            "[source.b]\nregistry = 'sparse+https://host/a@b/'\n[http]\nproxy = 'host:80'",
        ] {
            assert!(is_open(open), "{open}");
        }
        for secret in [
            "not TOML",
            "[registry]\ntoken = 'x'",
            "[registries.a]\nsecret-key = 'x'",
            "registries.a.token = 'x'",
            "[env]\nX = 'x'",
            "include = 'other.toml'",
            "[http]\nproxy = 'user:password@host:80'",
            "[http]\nproxy = 'socks5://user:password@host:80'",
            "[registries.a]\nindex = 'sparse+https://token@host/'",
            "[target.x]\nrunner = ['run', 'https://token@host']",
        ] {
            assert!(!is_open(secret), "{secret}");
        }
    }
}
