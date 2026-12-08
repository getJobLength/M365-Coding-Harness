//! Project rules: instructions for coding agents kept in the repository.
//!
//! The repo root's `AGENTS.md` is used, or else `CLAUDE.md`, or else
//! `.github/copilot-instructions.md`. A folder can add its own `AGENTS.md` or
//! `CLAUDE.md`; those are picked up once Copilot works on a file inside it.

use std::path::Path;

use harness_core::ToolCall;

/// Root rule files, in order of preference.
pub const ROOT_RULE_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md", ".github/copilot-instructions.md"];
/// Rule files that apply to a folder and everything under it.
pub const FOLDER_RULE_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

#[derive(Debug, Clone, PartialEq)]
pub struct Rules {
    /// Path relative to the repo root, e.g. `AGENTS.md` or `web/AGENTS.md`.
    pub source: String,
    pub text: String,
}

fn read_capped(path: &Path, max_chars: usize) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push_str("\n…[cut; read the file for the rest]");
    }
    Some(out)
}

/// The repo's main rules file.
pub fn project_rules(root: &Path, max_chars: usize) -> Option<Rules> {
    ROOT_RULE_FILES.iter().find_map(|name| {
        read_capped(&root.join(name), max_chars).map(|text| Rules {
            source: (*name).to_string(),
            text,
        })
    })
}

/// Rules from folders between the repo root (not included) and `rel_path`,
/// outermost first. `rel_path` may be a file or a folder.
pub fn folder_rules(root: &Path, rel_path: &str, max_chars: usize) -> Vec<Rules> {
    let rel = rel_path.trim_start_matches("./").replace('\\', "/");
    if rel.is_empty() || rel.starts_with('/') || rel.split('/').any(|c| c == "..") {
        return Vec::new();
    }
    let target = root.join(&rel);
    let mut dir_parts: Vec<&str> = rel.split('/').filter(|c| !c.is_empty()).collect();
    if !target.is_dir() {
        dir_parts.pop();
    }
    let mut out = Vec::new();
    let mut prefix = String::new();
    for part in dir_parts {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part);
        for name in FOLDER_RULE_FILES {
            let source = format!("{prefix}/{name}");
            if let Some(text) = read_capped(&root.join(&source), max_chars) {
                out.push(Rules { source, text });
                break;
            }
        }
    }
    out
}

/// The path a tool call works on, if any.
pub fn call_path(call: &ToolCall) -> Option<&str> {
    match call.tool.as_str() {
        "read_file" | "edit_file" | "write_file" | "list_dir" => {
            call.args.get("path").and_then(|v| v.as_str())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_rules_fall_back_in_order() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        assert!(project_rules(root, 100).is_none());
        std::fs::create_dir_all(root.join(".github")).unwrap();
        std::fs::write(root.join(".github/copilot-instructions.md"), "gh rules").unwrap();
        assert_eq!(
            project_rules(root, 100).unwrap().source,
            ".github/copilot-instructions.md"
        );
        std::fs::write(root.join("CLAUDE.md"), "claude rules").unwrap();
        assert_eq!(project_rules(root, 100).unwrap().source, "CLAUDE.md");
        std::fs::write(root.join("AGENTS.md"), "x".repeat(50)).unwrap();
        let r = project_rules(root, 10).unwrap();
        assert_eq!(r.source, "AGENTS.md");
        assert!(r.text.starts_with("xxxxxxxxxx\n…[cut"));
    }

    #[test]
    fn folder_rules_apply_to_files_below() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::fs::create_dir_all(root.join("web/src")).unwrap();
        std::fs::write(root.join("AGENTS.md"), "root").unwrap();
        std::fs::write(root.join("web/AGENTS.md"), "use pnpm").unwrap();
        std::fs::write(root.join("web/src/CLAUDE.md"), "tabs").unwrap();
        let r = folder_rules(root, "web/src/app.ts", 100);
        let sources: Vec<&str> = r.iter().map(|r| r.source.as_str()).collect();
        assert_eq!(sources, ["web/AGENTS.md", "web/src/CLAUDE.md"]);
        assert_eq!(folder_rules(root, "web", 100).len(), 1);
        assert!(
            folder_rules(root, "main.rs", 100).is_empty(),
            "root rules are not repeated"
        );
        assert!(folder_rules(root, "../web/x", 100).is_empty());
    }
}
