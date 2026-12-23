//! How the paths of this machine are spelled on a worker.

pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Directories whose absolute paths are rebased below the worker's action root (`$R`).
pub struct Roots(pub Vec<String>);

impl Roots {
    /// Byte ranges in `s` where one of the roots, and the path below it, is spelled out.
    fn mentions(&self, s: &str) -> Vec<(usize, usize)> {
        let word = |c: char| c.is_alphanumeric() || "_-./".contains(c);
        let mut found = Vec::new();
        let mut from = 0;
        while let Some(at) = s[from..].find('/').map(|i| i + from) {
            let before = s[..at].chars().next_back();
            // `-L/path` and `-I/path` attach a path to a one-letter flag.
            let starts = before.is_none_or(|c| !word(c)) || (at == 2 && s.starts_with('-'));
            let root = self.0.iter().any(|r| {
                s[at..]
                    .strip_prefix(r.as_str())
                    .is_some_and(|rest| rest.chars().next().is_none_or(|c| c == '/' || !word(c)))
            });
            if starts && root {
                let end = s[at..]
                    .find(|c: char| c.is_whitespace() || ":;,\"'\u{1f}".contains(c))
                    .map_or(s.len(), |i| i + at);
                found.push((at, end));
                from = end;
            } else {
                from = at + 1;
            }
        }
        found
    }
    /// One shell word with `"$R"` spliced in front of every client path.
    pub fn word(&self, s: &str) -> String {
        let mut out = String::new();
        let mut from = 0;
        for (at, _) in self.mentions(s) {
            if at > from {
                out += &quote(&s[from..at]);
            }
            out += "\"$R\"";
            from = at;
        }
        if from < s.len() || out.is_empty() {
            out += &quote(&s[from..]);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_paths_are_rebased_at_path_boundaries_only() {
        let r = Roots(vec!["/w/src".into(), "/w/target".into()]);
        let q = |s| r.word(s);
        assert_eq!(q("/w/src/a.rs"), r#""$R"'/w/src/a.rs'"#);
        assert_eq!(q("/w/src"), r#""$R"'/w/src'"#);
        assert_eq!(q("dep=/w/target/x"), r#"'dep='"$R"'/w/target/x'"#);
        assert_eq!(q("-L/w/target/x"), r#"'-L'"$R"'/w/target/x'"#);
        assert_eq!(
            q("/w/src/a:/w/target/b"),
            r#""$R"'/w/src/a:'"$R"'/w/target/b'"#
        );
        for same in ["/w/src2/a", "/other/w/src/a", "x/w/src", "/usr/lib"] {
            assert_eq!(q(same), quote(same));
        }
        assert_eq!(q(""), "''");
        assert_eq!(q("it's"), r"'it'\''s'");
    }

    #[test]
    fn a_quoted_word_survives_a_real_shell() {
        let r = Roots(vec!["/w".into()]);
        let raw = "a='$HOME' \"/w/x\" `id` \\ é\n;/w/y";
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("R=/act; printf %s {}", r.word(raw))])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            "a='$HOME' \"/act/w/x\" `id` \\ é\n;/act/w/y"
        );
    }
}
