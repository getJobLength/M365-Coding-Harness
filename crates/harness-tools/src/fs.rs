use async_trait::async_trait;
use harness_core::{Tool, ToolContext, ToolSpec};
use ignore::WalkBuilder;
use serde_json::Value;

use crate::args;
use crate::paths::{display, resolve};
use crate::text::{cap_bytes, looks_binary, truncate_line};

pub struct ReadFile;

#[async_trait]
impl Tool for ReadFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file",
            args: "{path, start?, end?}",
            description: "read a text file with line numbers; use start/end (1-based, inclusive) for large files",
            mutating: false,
        }
    }

    async fn run(&self, args: Value, ctx: &ToolContext) -> Result<String, String> {
        let path = resolve(&ctx.root, args::str(&args, "path")?)?;
        let bytes = std::fs::read(&path)
            .map_err(|e| format!("cannot read {}: {e}", display(&ctx.root, &path)))?;
        if looks_binary(&bytes) {
            return Err(format!("{} is a binary file", display(&ctx.root, &path)));
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        if total == 0 {
            return Ok(format!("{} is empty", display(&ctx.root, &path)));
        }
        let start = args::opt_usize(&args, "start").unwrap_or(1).clamp(1, total);
        let max = ctx.limits.read_max_lines;
        let requested_end = args::opt_usize(&args, "end")
            .unwrap_or(total)
            .clamp(start, total);
        let end = requested_end.min(start + max - 1);

        let width = end.to_string().len();
        let mut out = String::new();
        for (i, line) in lines[start - 1..end].iter().enumerate() {
            out.push_str(&format!(
                "{:>width$}| {}\n",
                start + i,
                truncate_line(line, ctx.limits.max_line_chars)
            ));
        }
        if start > 1 || end < total {
            out.push_str(&format!("[lines {start}-{end} of {total}]\n"));
        }
        Ok(cap_bytes(out, ctx.limits.max_output_bytes))
    }
}

pub struct ListDir;

#[async_trait]
impl Tool for ListDir {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_dir",
            args: "{path?, depth?}",
            description: "list files and folders (respects .gitignore); depth defaults to 2",
            mutating: false,
        }
    }

    async fn run(&self, args: Value, ctx: &ToolContext) -> Result<String, String> {
        let dir = resolve(&ctx.root, args::opt_str(&args, "path").unwrap_or("."))?;
        if !dir.is_dir() {
            return Err(format!("{} is not a directory", display(&ctx.root, &dir)));
        }
        let depth = args::opt_usize(&args, "depth").unwrap_or(2).clamp(1, 8);
        let mut entries = Vec::new();
        let mut more = 0usize;
        for entry in WalkBuilder::new(&dir)
            .max_depth(Some(depth))
            .sort_by_file_path(|a, b| a.cmp(b))
            .build()
            .flatten()
        {
            if entry.depth() == 0 {
                continue;
            }
            if entries.len() >= ctx.limits.list_max_entries {
                more += 1;
                continue;
            }
            let mut s = display(&ctx.root, entry.path());
            if entry.file_type().is_some_and(|t| t.is_dir()) {
                s.push('/');
            }
            entries.push(s);
        }
        let mut out = entries.join("\n");
        if more > 0 {
            out.push_str(&format!(
                "\n…[{more} more entries; narrow the path or depth]"
            ));
        }
        if out.is_empty() {
            out = "(empty)".into();
        }
        Ok(cap_bytes(out, ctx.limits.max_output_bytes))
    }
}
