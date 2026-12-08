//! Terminal output and the approval prompt.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use harness_core::{AgentEvents, Approval, ApprovalKind, ApprovalRequest, Approver, ToolCall};
use serde_json::Value;

pub struct Style {
    color: bool,
}

impl Style {
    pub fn detect() -> Self {
        Self {
            color: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        }
    }
    fn paint(&self, code: &str, s: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    pub fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }
    pub fn red(&self, s: &str) -> String {
        self.paint("31", s)
    }
    pub fn green(&self, s: &str) -> String {
        self.paint("32", s)
    }
    pub fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }
}

/// Hides ```tool_call blocks from the live stream; the UI shows the tool
/// line instead. Text is printed as it arrives except for lines that might
/// still turn into a fence.
#[derive(Default)]
pub struct StreamFilter {
    line: String,
    printed: usize,
    in_block: bool,
}

fn is_tool_open(t: &str) -> bool {
    let t = t.to_ascii_lowercase();
    [
        "```tool_call",
        "```tool-call",
        "~~~tool_call",
        "<tool_call>",
    ]
    .iter()
    .any(|p| t.starts_with(p))
}

fn is_close(t: &str) -> bool {
    let t = t.trim();
    (t.len() >= 3 && (t.chars().all(|c| c == '`') || t.chars().all(|c| c == '~')))
        || t.ends_with("</tool_call>")
}

fn could_be_marker(line: &str) -> bool {
    let t = line.trim_start();
    t.is_empty() || t.starts_with('`') || t.starts_with('~') || t.starts_with('<')
}

impl StreamFilter {
    pub fn push(&mut self, delta: &str) -> String {
        let mut out = String::new();
        for ch in delta.chars() {
            if ch == '\n' {
                self.finish_line(&mut out);
            } else {
                self.line.push(ch);
            }
        }
        if !self.in_block && !could_be_marker(&self.line) && self.printed < self.line.len() {
            out.push_str(&self.line[self.printed..]);
            self.printed = self.line.len();
        }
        out
    }

    fn finish_line(&mut self, out: &mut String) {
        let trimmed = self.line.trim_start().to_string();
        if self.in_block {
            if is_close(&trimmed) {
                self.in_block = false;
            }
        } else if self.printed == 0 && is_tool_open(&trimmed) {
            self.in_block = !(trimmed.starts_with('<') && trimmed.contains("</tool_call>"));
        } else {
            out.push_str(&self.line[self.printed..]);
            out.push('\n');
        }
        self.line.clear();
        self.printed = 0;
    }

    pub fn finish(&mut self) -> String {
        let mut out = String::new();
        if !self.in_block && !self.line.is_empty() && !is_tool_open(self.line.trim_start()) {
            out.push_str(&self.line[self.printed..]);
        }
        *self = Self::default();
        out
    }
}

pub struct Printer {
    pub style: Style,
    filter: StreamFilter,
    at_line_start: bool,
}

impl Printer {
    pub fn new() -> Self {
        Self {
            style: Style::detect(),
            filter: StreamFilter::default(),
            at_line_start: true,
        }
    }

    fn write(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(s.as_bytes());
        let _ = stdout.flush();
        self.at_line_start = s.ends_with('\n');
    }

    fn ensure_newline(&mut self) {
        if !self.at_line_start {
            self.write("\n");
        }
    }

    pub fn line(&mut self, s: &str) {
        self.ensure_newline();
        self.write(&format!("{s}\n"));
    }
}

fn call_summary(call: &ToolCall) -> String {
    let mut parts = Vec::new();
    if let Value::Object(map) = &call.args {
        for (k, v) in map {
            let s = match v {
                Value::String(s) => s.lines().next().unwrap_or("").to_string(),
                other => other.to_string(),
            };
            if k == "old" || k == "new" || k == "content" {
                continue;
            }
            parts.push(s);
        }
    }
    let joined = parts.join(" ");
    let short: String = joined.chars().take(90).collect();
    format!("{} {}", call.tool, short)
}

impl AgentEvents for Printer {
    fn on_text(&mut self, delta: &str) {
        let s = self.filter.push(delta);
        self.write(&s);
    }

    fn on_reply_end(&mut self) {
        let s = self.filter.finish();
        self.write(&s);
        self.ensure_newline();
    }

    fn on_tool_start(&mut self, call: &ToolCall) {
        let s = self.style.dim(&format!("  → {}", call_summary(call)));
        self.line(&s);
    }

    fn on_tool_end(&mut self, _call: &ToolCall, ok: bool, output: &str) {
        let first: String = output
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(100)
            .collect();
        let s = if ok {
            self.style.dim(&format!("    ✓ {first}"))
        } else {
            self.style.red(&format!("    ✗ {first}"))
        };
        self.line(&s);
    }

    fn on_notice(&mut self, message: &str) {
        let s = self.style.dim(&format!("  · {message}"));
        self.line(&s);
    }
}

/// Asks on the terminal before any write or command.
pub struct TerminalApprover {
    auto_edits: AtomicBool,
}

impl TerminalApprover {
    pub fn new(auto_edits: bool) -> Self {
        Self {
            auto_edits: AtomicBool::new(auto_edits),
        }
    }
}

fn colorize_diff(style: &Style, diff: &str) -> String {
    diff.lines()
        .map(|l| {
            if l.starts_with("+++") || l.starts_with("---") {
                style.bold(l)
            } else if l.starts_with('+') {
                style.green(l)
            } else if l.starts_with('-') {
                style.red(l)
            } else if l.starts_with("@@") {
                style.dim(l)
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[async_trait]
impl Approver for TerminalApprover {
    async fn approve(&self, request: &ApprovalRequest) -> Approval {
        if request.kind == ApprovalKind::Edit && self.auto_edits.load(Ordering::Relaxed) {
            return Approval::Yes;
        }
        let style = Style::detect();
        let mut text = String::new();
        if let Some(preview) = &request.preview {
            text.push_str(&colorize_diff(&style, preview));
            text.push('\n');
        }
        let question = match request.kind {
            ApprovalKind::Edit => format!(
                "{} [y]es / [n]o / [a]ll edits this session / or type why not: ",
                style.bold(&format!("Apply: {}?", request.summary))
            ),
            ApprovalKind::Shell => format!(
                "{} [y]es / [n]o / or type why not: ",
                style.bold(&format!("Run: {}", request.summary))
            ),
            ApprovalKind::External => format!(
                "{} [y]es / [n]o / or type why not: ",
                style.bold(&format!("Call: {}?", request.summary))
            ),
        };
        text.push_str(&question);
        let kind = request.kind;
        let answer = tokio::task::spawn_blocking(move || {
            let mut out = std::io::stdout().lock();
            let _ = write!(out, "\n{text}");
            let _ = out.flush();
            let mut line = String::new();
            match std::io::stdin().read_line(&mut line) {
                Ok(0) | Err(_) => String::from("n"),
                Ok(_) => line,
            }
        })
        .await
        .unwrap_or_else(|_| "n".into());

        let a = answer.trim();
        match a.to_ascii_lowercase().as_str() {
            "y" | "yes" => Approval::Yes,
            "a" | "all" if kind == ApprovalKind::Edit => {
                self.auto_edits.store(true, Ordering::Relaxed);
                Approval::Yes
            }
            "" | "n" | "no" => Approval::No { reason: None },
            _ => Approval::No {
                reason: Some(a.to_string()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(chunks: &[&str]) -> String {
        let mut f = StreamFilter::default();
        let mut out: String = chunks.iter().map(|c| f.push(c)).collect();
        out.push_str(&f.finish());
        out
    }

    #[test]
    fn hides_tool_blocks_and_keeps_text() {
        let out = run(&[
            "Let me ",
            "check.\n```tool",
            "_call\n{\"tool\":\"x\"}\n```\nDone",
        ]);
        assert_eq!(out, "Let me check.\nDone");
    }

    #[test]
    fn keeps_normal_code_fences() {
        let out = run(&["```rust\nfn a() {}\n```\n"]);
        assert_eq!(out, "```rust\nfn a() {}\n```\n");
    }
}
