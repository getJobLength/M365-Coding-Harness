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
            args: "{path, old, new, replace_all?} or {path, edits: [{old, new, replace_all?}, ...]}",
            description: "replace an exact snippet `old` with `new`; `old` must match once unless replace_all is true. Use `edits` to make several changes to one file in one call (applied in order)",
            mutating: true,
        }
    }

    async fn run(&self, args: Value, ctx: &ToolContext) -> Result<String, String> {
        let path = resolve(&ctx.root, args::str(&args, "path")?)?;
        let name = display(&ctx.root, &path);
        let edits: Vec<Value> = match args.get("edits") {
            Some(Value::Array(list)) if !list.is_empty() => list.clone(),
            Some(_) => return Err("`edits` must be a non-empty list of {old, new}".into()),
            None => vec![args.clone()],
        };
        let content =
            std::fs::read_to_string(&path).map_err(|e| format!("cannot read {name}: {e}"))?;
        let mut updated = content.clone();
        let many = edits.len() > 1;
        for (i, e) in edits.iter().enumerate() {
            let which = if many {
                format!("edit {} of {}: ", i + 1, edits.len())
            } else {
                String::new()
            };
            updated = apply_one(&updated, e, &name).map_err(|err| format!("{which}{err}"))?;
        }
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
        ctx.journal.before_write(&path);
        let written = std::fs::write(&path, &updated);
        ctx.journal.after_write(&path);
        written.map_err(|e| format!("cannot write {name}: {e}"))?;
        let (add, del) = change_counts(&diff);
        let n = edits.len();
        let edits_note = if n > 1 {
            format!(", {n} edits")
        } else {
            String::new()
        };
        Ok(format!("edited {name} (+{add} -{del}{edits_note})"))
    }
}

/// Apply one `{old, new, replace_all?}` to `content`.
fn apply_one(content: &str, e: &Value, name: &str) -> Result<String, String> {
    let old = args::str(e, "old")?;
    let new = args::str(e, "new")?;
    if old.is_empty() {
        return Err("`old` is empty; use write_file to create a file".into());
    }
    // Tolerate CRLF files when the model sends LF snippets.
    let crlf = content.contains("\r\n") && !old.contains("\r\n");
    let (old_n, new_n) = if crlf {
        (old.replace('\n', "\r\n"), new.replace('\n', "\r\n"))
    } else {
        (old.to_string(), new.to_string())
    };
    let replace_all = args::opt_bool(e, "replace_all").unwrap_or(false);
    match content.matches(&old_n).count() {
        0 => {
            let hint = if content.contains(old_n.trim()) {
                " (it matches after trimming whitespace; copy the exact lines including indentation)"
            } else {
                " (read the file again and copy the exact text)"
            };
            Err(format!("`old` not found in {name}{hint}"))
        }
        1 => Ok(content.replacen(&old_n, &new_n, 1)),
        _ if replace_all => Ok(content.replace(&old_n, &new_n)),
        n => Err(format!(
            "`old` matches {n} times in {name}; include more surrounding lines or set replace_all"
        )),
    }
}

/// Every file the session changed, as one unified diff (paths relative to
/// `root`). Empty when nothing changed.
pub fn session_diff(journal: &harness_core::FileJournal, root: &std::path::Path) -> String {
    let mut out = String::new();
    for (path, before) in journal.session_changes() {
        let name = display(root, &path);
        let old = before
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        let new = std::fs::read(&path)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        out.push_str(&unified_diff(&old, &new, &name));
    }
    out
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
        ctx.journal.before_write(&path);
        let written = std::fs::write(&path, content);
        ctx.journal.after_write(&path);
        written.map_err(|e| format!("cannot write {name}: {e}"))?;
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
