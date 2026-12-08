use std::path::{Component, Path, PathBuf};

/// Resolve a model-supplied path inside `root` (which must be canonical).
/// Rejects anything that escapes the root lexically or through a symlink.
pub fn resolve(root: &Path, input: &str) -> Result<PathBuf, String> {
    let input = input.trim();
    let raw = Path::new(if input.is_empty() { "." } else { input });
    let rel: PathBuf = if raw.is_absolute() {
        raw.strip_prefix(root)
            .map(Path::to_path_buf)
            .map_err(|_| format!("path `{input}` is outside the workspace"))?
    } else {
        raw.to_path_buf()
    };

    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(c) => parts.push(c.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return Err(format!("path `{input}` escapes the workspace"));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path `{input}` is not relative"));
            }
        }
    }
    let mut out = root.to_path_buf();
    out.extend(parts);

    // Follow symlinks for the longest existing ancestor.
    let mut probe = out.as_path();
    loop {
        if let Ok(real) = probe.canonicalize() {
            if !real.starts_with(root) {
                return Err(format!("path `{input}` resolves outside the workspace"));
            }
            break;
        }
        match probe.parent() {
            Some(p) => probe = p,
            None => break,
        }
    }
    Ok(out)
}

/// Display a path relative to the root with forward slashes.
pub fn display(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let s = rel.to_string_lossy().replace('\\', "/");
    if s.is_empty() { ".".into() } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_escapes() {
        let root = std::env::temp_dir().canonicalize().unwrap();
        assert!(resolve(&root, "../etc/passwd").is_err());
        assert!(resolve(&root, "/etc/passwd").is_err());
        assert!(resolve(&root, "a/../../b").is_err());
        assert_eq!(resolve(&root, "a/./b/../c").unwrap(), root.join("a/c"));
        assert_eq!(resolve(&root, "").unwrap(), root);
    }
}
