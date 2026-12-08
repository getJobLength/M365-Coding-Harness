use std::path::{Component, Path, PathBuf};

/// Resolve a model-supplied path inside `root` (which must be canonical).
/// Rejects anything that escapes the root lexically or through a symlink.
pub fn resolve(root: &Path, input: &str) -> Result<PathBuf, String> {
    // Compare without any `\\?\` prefix: `canonicalize` below strips it too.
    let plain_root = simplify(root.to_path_buf());
    let input = input.trim();
    let raw = Path::new(if input.is_empty() { "." } else { input });
    let rel: PathBuf = if raw.is_absolute() {
        raw.strip_prefix(root)
            .or_else(|_| raw.strip_prefix(&plain_root))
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
        if let Ok(real) = canonicalize(probe) {
            if !real.starts_with(&plain_root) {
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

/// `Path::canonicalize` without the Windows verbatim prefix (`\\?\C:\x`
/// becomes `C:\x`), so the root reads normally and matches the absolute paths
/// a model writes. Use it for the workspace root and every comparison with it.
pub fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    path.canonicalize().map(simplify)
}

#[cfg(windows)]
fn simplify(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match s.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => p,
    }
}

#[cfg(not(windows))]
fn simplify(p: PathBuf) -> PathBuf {
    p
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
        let root = canonicalize(&std::env::temp_dir()).unwrap();
        assert!(resolve(&root, "../etc/passwd").is_err());
        assert!(resolve(&root, "/etc/passwd").is_err());
        assert!(resolve(&root, "a/../../b").is_err());
        assert_eq!(resolve(&root, "a/./b/../c").unwrap(), root.join("a/c"));
        assert_eq!(resolve(&root, "").unwrap(), root);
        let abs = root.join("x").to_string_lossy().into_owned();
        assert_eq!(resolve(&root, &abs).unwrap(), root.join("x"));
    }

    #[cfg(windows)]
    #[test]
    fn strips_verbatim_prefix() {
        assert_eq!(
            simplify(PathBuf::from(r"\\?\C:\Users\a")),
            PathBuf::from(r"C:\Users\a")
        );
        assert_eq!(
            simplify(PathBuf::from(r"\\?\UNC\srv\share\a")),
            PathBuf::from(r"\\srv\share\a")
        );
        let root = canonicalize(&std::env::temp_dir()).unwrap();
        assert!(!root.to_string_lossy().starts_with(r"\\?\"));
        assert!(resolve(&root, r"C:\Windows\System32").is_err());
    }
}
