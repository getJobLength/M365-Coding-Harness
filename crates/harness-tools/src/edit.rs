use async_trait::async_trait;
use harness_core::{ApprovalKind, ApprovalRequest, Tool, ToolContext, ToolSpec};
use serde_json::Value;
use similar::TextDiff;

use crate::args;
use crate::paths::{display, resolve};

fn unified_diff(old: &str, new: &str, name: &str) -> String {
    TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{name}"), &format!("b/{name}"))
        .to_string()
}

fn change_counts(diff: &str) -> (usize, usize) {
    let mut add = 0;
    let mut del = 0;
    for l in diff.lines() {
        if l.starts_with('+') && !l.starts_with("+++") {
            add += 1;
        } else if l.starts_with('-') && !l.starts_with("---") {
            del += 1;
        }
    }
    (add, del)
}

pub struct EditFile;

#[async_trait]
impl Tool for EditFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit_file",
            args: "{path, old, new, replace_all?}",
            description: "replace an exact snippet `old` with `new`; `old` must match once unless replace_all is true",
            mutating: true,
        }
    }

    async fn run(&self, args: Value, ctx: &ToolContext) -> Result<String, String> {
        let path = resolve(&ctx.root, args::str(&args, "path")?)?;
        let name = display(&ctx.root, &path);
        let old = args::str(&args, "old")?;
        let new = args::str(&args, "new")?;
        if old.is_empty() {
            return Err("`old` is empty; use write_file to create a file".into());
        }
        let content =
            std::fs::read_to_string(&path).map_err(|e| format!("cannot read {name}: {e}"))?;

        // Tolerate CRLF files when the model sends LF snippets.
        let crlf = content.contains("\r\n") && !old.contains("\r\n");
        let (old_n, new_n) = if crlf {
            (old.replace('\n', "\r\n"), new.replace('\n', "\r\n"))
        } else {
            (old.to_string(), new.to_string())
        };

        let count = content.matches(&old_n).count();
        let replace_all = args::opt_bool(&args, "replace_all").unwrap_or(false);
        let updated = match count {
            0 => {
                let hint = if content.contains(old_n.trim()) {
                    " (it matches after trimming whitespace; copy the exact lines including indentation)"
                } else {
                    " (read the file again and copy the exact text)"
                };
                return Err(format!("`old` not found in {name}{hint}"));
            }
            1 => content.replacen(&old_n, &new_n, 1),
            n if replace_all => {
                let _ = n;
                content.replace(&old_n, &new_n)
            }
            n => {
                return Err(format!(
                    "`old` matches {n} times in {name}; include more surrounding lines or set replace_all"
                ));
            }
        };
        if updated == content {
            return Ok(format!("{name}: no change"));
        }
        let diff = unified_diff(&content, &updated, &name);
        ctx.approve(ApprovalRequest {
            kind: ApprovalKind::Edit,
            tool: "edit_file".into(),
            summary: format!("edit {name}"),
            preview: Some(diff.clone()),
            path: Some(name.clone()),
        })
        .await?;
        std::fs::write(&path, &updated).map_err(|e| format!("cannot write {name}: {e}"))?;
        let (add, del) = change_counts(&diff);
        Ok(format!("edited {name} (+{add} -{del})"))
    }
}

pub struct WriteFile;

#[async_trait]
impl Tool for WriteFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write_file",
            args: "{path, content}",
            description: "create a file or replace its whole content; prefer edit_file for changes",
            mutating: true,
        }
    }

    async fn run(&self, args: Value, ctx: &ToolContext) -> Result<String, String> {
        let path = resolve(&ctx.root, args::str(&args, "path")?)?;
        let name = display(&ctx.root, &path);
        let content = args::str(&args, "content")?;
        if path.is_dir() {
            return Err(format!("{name} is a directory"));
        }
        let existing = std::fs::read_to_string(&path).ok();
        let preview = match &existing {
            Some(old) if old == content => return Ok(format!("{name}: no change")),
            Some(old) => unified_diff(old, content, &name),
            None => unified_diff("", content, &name),
        };
        ctx.approve(ApprovalRequest {
            kind: ApprovalKind::Edit,
            tool: "write_file".into(),
            summary: if existing.is_some() {
                format!("overwrite {name}")
            } else {
                format!("create {name}")
            },
            preview: Some(preview),
            path: Some(name.clone()),
        })
        .await?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("cannot create folder: {e}"))?;
        }
        std::fs::write(&path, content).map_err(|e| format!("cannot write {name}: {e}"))?;
        Ok(format!(
            "{} {name} ({} lines)",
            if existing.is_some() {
                "wrote"
            } else {
                "created"
            },
            content.lines().count()
        ))
    }
}
