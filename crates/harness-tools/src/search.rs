use async_trait::async_trait;
use globset::GlobBuilder;
use harness_core::{Tool, ToolContext, ToolSpec};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::Value;
use std::path::Path;

use crate::args;
use crate::paths::{display, resolve};
use crate::text::{cap_bytes, looks_binary, truncate_line};

const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;

pub struct Glob;

#[async_trait]
impl Tool for Glob {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob",
            args: "{pattern}",
            description: "find files by glob, e.g. **/*.rs or src/**/mod.rs",
            mutating: false,
        }
    }

    async fn run(&self, args: Value, ctx: &ToolContext) -> Result<String, String> {
        let pattern = args::str(&args, "pattern")?;
        let matcher = GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|e| format!("bad glob: {e}"))?
            .compile_matcher();
        let mut hits = Vec::new();
        let mut more = 0usize;
        for entry in WalkBuilder::new(&ctx.root)
            .sort_by_file_path(|a, b| a.cmp(b))
            .build()
            .flatten()
        {
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let rel = display(&ctx.root, entry.path());
            if matcher.is_match(&rel) {
                if hits.len() < ctx.limits.list_max_entries {
                    hits.push(rel);
                } else {
                    more += 1;
                }
            }
        }
        if hits.is_empty() {
            return Ok("no files match".into());
        }
        let mut out = hits.join("\n");
        if more > 0 {
            out.push_str(&format!("\n…[{more} more matches]"));
        }
        Ok(cap_bytes(out, ctx.limits.max_output_bytes))
    }
}

pub struct Grep;

#[async_trait]
impl Tool for Grep {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep",
            args: "{pattern, path?, glob?, ignore_case?, context?}",
            description: "regex search in files (respects .gitignore); returns path:line: text; context is 0-3 lines",
            mutating: false,
        }
    }

    async fn run(&self, args: Value, ctx: &ToolContext) -> Result<String, String> {
        let pattern = args::str(&args, "pattern")?;
        let re = RegexBuilder::new(pattern)
            .case_insensitive(args::opt_bool(&args, "ignore_case").unwrap_or(false))
            .size_limit(1 << 20)
            .build()
            .map_err(|e| format!("bad regex: {e}"))?;
        let base = resolve(&ctx.root, args::opt_str(&args, "path").unwrap_or("."))?;
        let file_glob = match args::opt_str(&args, "glob") {
            Some(g) => Some(
                GlobBuilder::new(g)
                    .build()
                    .map_err(|e| format!("bad glob: {e}"))?
                    .compile_matcher(),
            ),
            None => None,
        };
        let context = args::opt_usize(&args, "context").unwrap_or(0).min(3);
        let limits = &ctx.limits;

        let mut out = String::new();
        let mut total = 0usize;
        let mut files_with_hits = 0usize;
        let mut truncated_files = 0usize;
        let mut skipped_hits = 0usize;

        for entry in WalkBuilder::new(&base)
            .sort_by_file_path(|a, b| a.cmp(b))
            .build()
            .flatten()
        {
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let path = entry.path();
            let rel = display(&ctx.root, path);
            if let Some(g) = &file_glob {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if !g.is_match(&rel) && !g.is_match(&name) {
                    continue;
                }
            }
            if entry
                .metadata()
                .map(|m| m.len() > MAX_GREP_FILE_BYTES)
                .unwrap_or(true)
            {
                continue;
            }
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            if looks_binary(&bytes) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let lines: Vec<&str> = text.lines().collect();
            let hits: Vec<usize> = lines
                .iter()
                .enumerate()
                .filter(|(_, l)| re.is_match(l))
                .map(|(i, _)| i)
                .collect();
            if hits.is_empty() {
                continue;
            }
            if total >= limits.grep_max_total {
                skipped_hits += hits.len();
                continue;
            }
            files_with_hits += 1;
            let shown = hits.len().min(limits.grep_max_per_file);
            if hits.len() > shown {
                truncated_files += 1;
            }
            let mut last_printed: Option<usize> = None;
            for &i in hits.iter().take(shown) {
                if total >= limits.grep_max_total {
                    skipped_hits += 1;
                    continue;
                }
                total += 1;
                let from = i.saturating_sub(context);
                let to = (i + context).min(lines.len() - 1);
                if context > 0 && last_printed.is_some_and(|l| from > l + 1) {
                    out.push_str("--\n");
                }
                for (j, line) in lines.iter().enumerate().take(to + 1).skip(from) {
                    if last_printed.is_some_and(|l| j <= l) {
                        continue;
                    }
                    let sep = if j == i { ':' } else { '-' };
                    out.push_str(&format!(
                        "{rel}{sep}{}{sep} {}\n",
                        j + 1,
                        truncate_line(line.trim_end(), limits.max_line_chars)
                    ));
                    last_printed = Some(j);
                }
            }
            if hits.len() > shown {
                out.push_str(&format!(
                    "{rel}: …[{} more matches in this file]\n",
                    hits.len() - shown
                ));
            }
        }

        if out.is_empty() {
            return Ok("no matches".into());
        }
        out.push_str(&format!(
            "[{total} matches shown in {files_with_hits} files"
        ));
        if skipped_hits > 0 || truncated_files > 0 {
            out.push_str("; results capped, narrow the pattern, path or glob");
        }
        out.push_str("]\n");
        Ok(cap_bytes(out, limits.max_output_bytes))
    }
}

/// A compact list of repository files for the system prompt, shallow paths
/// first so the overall layout survives the cap.
pub fn repo_map(root: &Path, max_entries: usize) -> String {
    let mut files: Vec<String> = WalkBuilder::new(root)
        .build()
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(|e| display(root, e.path()))
        .collect();
    let total = files.len();
    files.sort_by(|a, b| {
        let da = a.matches('/').count();
        let db = b.matches('/').count();
        da.cmp(&db).then_with(|| a.cmp(b))
    });
    files.truncate(max_entries);
    files.sort();
    let mut out = files.join("\n");
    if total > max_entries {
        out.push_str(&format!(
            "\n…[{} more files; use glob or list_dir]",
            total - max_entries
        ));
    }
    out
}
