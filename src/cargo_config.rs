//! Cargo's configuration files, for the few settings that Kiri has to know before Cargo starts.
use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
};
use toml::{Table, Value};

/// What Cargo reads for one command, first what counts before the rest.
pub struct Config {
    /// `--config`, which also counts before variables. Each with the folder from which a
    /// relative path starts.
    given: Vec<(PathBuf, Table)>,
    found: Vec<(PathBuf, Table)>,
    cwd: PathBuf,
    /// Every file that decides about it, whether it is there or not.
    pub files: BTreeSet<PathBuf>,
}
impl Config {
    /// For the command that this process was given.
    pub fn of(args: &[OsString]) -> Option<Self> {
        let vars = ["CARGO_HOME", "HOME"].map(|k| (k, env::var_os(k)));
        let home = home(|k| vars.iter().find(|v| v.0 == k)?.1.as_deref());
        Some(Self::read(args, &env::current_dir().ok()?, home.as_deref()))
    }
    pub fn read(args: &[OsString], cwd: &Path, home: Option<&Path>) -> Self {
        let mut new = Self {
            given: vec![],
            found: vec![],
            cwd: cwd.into(),
            files: BTreeSet::new(),
        };
        // `--config` takes a setting or a file, and the last one counts.
        let own: Vec<_> = (args.iter().take_while(|a| *a != "--"))
            .map(|a| a.to_string_lossy())
            .collect();
        for i in (0..own.len()).rev() {
            let v = match own[i].strip_prefix("--config=") {
                Some(v) => v,
                None if i > 0 && own[i - 1] == "--config" => &own[i],
                None => continue,
            };
            let file = cwd.join(v);
            new.given.extend(match (file.is_file(), v.parse()) {
                (false, Ok(setting)) => vec![(cwd.to_owned(), setting)],
                _ => with_included(file, &mut new.files),
            });
        }
        let dirs = cwd.ancestors().map(|d| d.join(".cargo"));
        for d in dirs.chain(home.map(Into::into)) {
            for n in ["config", "config.toml"] {
                new.found.extend(with_included(d.join(n), &mut new.files));
            }
        }
        new
    }
    /// What Cargo would take for `build.KEY`, and the directory that a relative path starts from.
    pub fn build(&self, key: &str) -> Option<(OsString, PathBuf)> {
        let setting = |(dir, t): &(PathBuf, Table)| {
            let v = match t.get("build")?.get(key)? {
                Value::String(s) => s.clone(),
                Value::Integer(n) => n.to_string(),
                _ => return None,
            };
            Some((v.into(), dir.clone()))
        };
        let variable = || {
            let name = format!("CARGO_BUILD_{}", key.replace('-', "_").to_uppercase());
            Some((env::var_os(name)?, self.cwd.clone()))
        };
        let given = self.given.iter().find_map(setting);
        given
            .or_else(variable)
            .or_else(|| self.found.iter().find_map(setting))
    }
}
/// The file `p`, and then those that it includes: the last of them counts first.
fn with_included(p: PathBuf, seen: &mut BTreeSet<PathBuf>) -> Vec<(PathBuf, Table)> {
    let text = fs::read_to_string(&p).ok();
    let folder = p.parent().unwrap_or(&p).to_owned();
    // One can include itself, also by another name.
    let new = seen.insert(p.canonicalize().unwrap_or_else(|_| p.clone()));
    seen.insert(p);
    if !new {
        return vec![];
    }
    let Some(t) = text.and_then(|t| t.parse::<Table>().ok()) else {
        return vec![];
    };
    let included = match t.get("include") {
        Some(Value::Array(all)) => all.clone(),
        Some(one) => vec![one.clone()],
        None => vec![],
    };
    // Paths in a file start from the folder that has its folder, usually `.cargo`.
    let mut all = vec![(folder.parent().unwrap_or(&folder).to_owned(), t)];
    for one in included.iter().rev() {
        if let Some(name) = one.get("path").unwrap_or(one).as_str() {
            all.extend(with_included(folder.join(name), seen));
        }
    }
    all
}
/// Cargo's own folder, if these are the variables.
pub fn home<'a>(var: impl Fn(&str) -> Option<&'a OsStr>) -> Option<PathBuf> {
    let set = var("CARGO_HOME").map(PathBuf::from);
    set.or_else(|| Some(Path::new(var("HOME")?).join(".cargo")))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_nearest_setting_counts_and_included_ones_after_it() {
        let t = tempfile::tempdir().unwrap();
        let top = t.path().canonicalize().unwrap();
        let write = |p: &str, text: &str| {
            fs::create_dir_all(top.join(p).parent().unwrap()).unwrap();
            fs::write(top.join(p), text).unwrap();
        };
        let include = "include=['../more/one.toml', {path='two.toml', optional=true}]\n";
        write(
            "a/.cargo/config.toml",
            &format!("{include}[build]\nx='file'"),
        );
        write("a/more/one.toml", "[build]\nx='one'\ny='one'\nz='one'");
        write(
            "a/.cargo/two.toml",
            "include='config.toml'\n[build]\ny='two'",
        );
        fs::create_dir_all(top.join("a/b")).unwrap();
        write("home/config.toml", "[build]\nz='home'\njobs=3");
        let args = |all: &[&str]| all.iter().map(Into::into).collect::<Vec<OsString>>();
        let read =
            |all: &[&str]| Config::read(&args(all), &top.join("a/b"), Some(&top.join("home")));
        let c = read(&["build", "--", "--config=build.x='no'"]);
        let value = |c: &Config, k: &str| c.build(k).map(|(v, d)| (v.into_string().unwrap(), d));
        assert_eq!(value(&c, "x"), Some(("file".into(), top.join("a"))));
        assert_eq!(value(&c, "y"), Some(("two".into(), top.join("a"))));
        assert_eq!(value(&c, "z").unwrap().0, "one");
        assert_eq!(value(&c, "jobs").unwrap().0, "3");
        assert_eq!(value(&c, "none"), None);
        assert!(c.files.contains(&top.join("a/b/.cargo/config")));
        let c = read(&["--config", "build.x='1'", "--config=build.x='2'"]);
        assert_eq!(value(&c, "x"), Some(("2".into(), top.join("a/b"))));
        let c = read(&["--config=../more/one.toml"]);
        assert_eq!(value(&c, "x"), Some(("one".into(), top.join("a/b/.."))));
    }
}
