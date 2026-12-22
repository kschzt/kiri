use super::*;
use serde_json::Value;
// Transfer only declared output targets and typed rustc artifact events. Retain all other bytes.
pub(super) fn dep(bytes: &[u8], stage: &Path, out: &Path, names: &[String]) -> Result<Vec<u8>> {
    let mut seen = BTreeSet::new();
    let mut result = String::new();
    for l in std::str::from_utf8(bytes)?.split_inclusive('\n') {
        let mut mapped = false;
        for n in names {
            if let Some(rhs) = l.strip_prefix(&format!("{}: ", stage.join(n).display())) {
                ensure!(seen.insert(n) && !mapped);
                result.push_str(&format!("{}: {rhs}", out.join(n).display()));
                mapped = true;
            }
        }
        if !mapped {
            result.push_str(l)
        }
    }
    ensure!(seen.len() == names.len() && !result.contains(stage.to_str().context("output path")?));
    Ok(result.into_bytes())
}
pub(super) fn diagnostics(
    bytes: &[u8],
    stage: &Path,
    out: &Path,
    names: &[String],
    ok: bool,
) -> Result<Vec<u8>> {
    let mut seen = BTreeSet::new();
    let mut result = String::new();
    for l in std::str::from_utf8(bytes)?.split_inclusive('\n') {
        let v: Value = serde_json::from_str(l)?;
        if v["$message_type"] == "artifact" {
            let p = Path::new(v["artifact"].as_str().context("artifact")?);
            let n = p.file_name().and_then(|n| n.to_str()).context("filename")?;
            ensure!(
                stage.join(n) == p && names.iter().any(|a| a == n) && seen.insert(n.to_string())
            );
            let old = serde_json::to_string(p)?;
            ensure!(l.matches(&old).count() == 1);
            result.push_str(&l.replacen(&old, &serde_json::to_string(&out.join(n))?, 1));
        } else {
            result.push_str(l)
        }
    }
    ensure!(
        (!ok || seen.len() == names.len()) && !result.contains(stage.to_str().context("stage")?)
    );
    Ok(result.into_bytes())
}

// Forward opaque, possibly non-UTF8 lines unchanged. Only the exact declared
// target before the first colon is relocatable; input spellings are not.
pub(crate) fn forward_dep(b: &[u8], stage: &Path, out: &Path, names: &[String]) -> Vec<u8> {
    let mut r = vec![];
    for l in b.split_inclusive(|c| *c == b'\n') {
        let mut done = false;
        for n in names {
            let p = stage.join(n);
            if let Some(rhs) = l.strip_prefix(p.as_os_str().as_encoded_bytes()) {
                if rhs.starts_with(b": ") {
                    r.extend(out.join(n).as_os_str().as_encoded_bytes());
                    r.extend(rhs);
                    done = true;
                    break;
                }
            }
        }
        if !done {
            r.extend(l);
        }
    }
    r
}
pub(crate) fn forward_diagnostics(b: &[u8], stage: &Path, out: &Path, names: &[String]) -> Vec<u8> {
    let mut r = vec![];
    for line in b.split_inclusive(|c| *c == b'\n') {
        if let Ok(mut v) = serde_json::from_slice::<Value>(line) {
            if v["$message_type"] == "artifact" {
                if let Some(n) = names
                    .iter()
                    .find(|n| v["artifact"].as_str() == stage.join(n).to_str())
                {
                    let old = v["artifact"].to_string();
                    let path = out.join(n);
                    let new =
                        serde_json::Value::String(path.to_string_lossy().into_owned()).to_string();
                    if let Ok(l) = std::str::from_utf8(line) {
                        if l.matches(&old).count() == 1 {
                            r.extend(l.replacen(&old, &new, 1).bytes());
                            continue;
                        }
                    }
                    v["artifact"] = serde_json::Value::String(path.to_string_lossy().into_owned());
                    r.extend(v.to_string().bytes());
                    if line.ends_with(b"\n") {
                        r.push(b'\n');
                    }
                    continue;
                }
            }
        }
        r.extend(line);
    }
    r
}
