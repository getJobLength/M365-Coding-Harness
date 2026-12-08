//! UI state and how events change it. Kept free of terminal I/O so it can
//! be tested.

use std::collections::BTreeSet;
use std::time::Instant;

use harness_core::{Approval, ApprovalKind, ApprovalRequest, ToolCall};
use tokio::sync::oneshot;

use super::composer::Composer;
use super::theme::Theme;
use super::worker::UiEvent;
use crate::ui::StreamFilter;

#[derive(Debug, Clone, PartialEq)]
pub enum ToolStatus {
    Running,
    Ok(String),
    Err(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    User(String),
    Assistant {
        text: String,
        done: bool,
    },
    Tool {
        name: String,
        summary: String,
        status: ToolStatus,
    },
    Notice(String),
    Error(String),
    /// A unified diff (from /diff).
    Diff(String),
    Shell {
        command: String,
        output: String,
        ok: Option<bool>,
    },
}

pub struct PendingApproval {
    pub request: ApprovalRequest,
    pub reply: Option<oneshot::Sender<Approval>>,
    pub scroll: u16,
    /// Some while the user types a reason for declining.
    pub reason: Option<String>,
}

/// One row of the model picker.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRow {
    pub name: String,
    pub description: String,
}

pub struct ModelPicker {
    pub rows: Vec<ModelRow>,
    pub index: usize,
}

/// The `/resume` list.
pub struct SessionPicker {
    pub rows: Vec<crate::sessions::SessionInfo>,
    pub index: usize,
}

pub struct Session {
    pub repo: String,
    pub branch: Option<String>,
    pub workdir: String,
    /// Project rules file in use, e.g. `AGENTS.md`.
    pub rules: Option<String>,
}

pub struct SlashCommand {
    pub name: &'static str,
    pub help: &'static str,
}

pub const COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "/new",
        help: "start a fresh conversation",
    },
    SlashCommand {
        name: "/clear",
        help: "clear the screen, keep the conversation",
    },
    SlashCommand {
        name: "/tokens",
        help: "show context use",
    },
    SlashCommand {
        name: "/status",
        help: "show login and token expiry",
    },
    SlashCommand {
        name: "/models",
        help: "pick, learn or forget a Copilot model",
    },
    SlashCommand {
        name: "/undo",
        help: "put back the files Copilot changed in the last request",
    },
    SlashCommand {
        name: "/diff",
        help: "show everything changed this session",
    },
    SlashCommand {
        name: "/resume",
        help: "continue a saved session",
    },
    SlashCommand {
        name: "/sidebar",
        help: "show or hide the sidebar",
    },
    SlashCommand {
        name: "/theme",
        help: "switch theme (aurora, paper)",
    },
    SlashCommand {
        name: "/help",
        help: "keys and commands",
    },
    SlashCommand {
        name: "/exit",
        help: "quit",
    },
];

pub struct AppState {
    pub blocks: Vec<Block>,
    pub composer: Composer,
    pub theme: Theme,
    pub session: Session,
    pub sidebar: bool,
    pub busy_since: Option<Instant>,
    pub approval: Option<PendingApproval>,
    /// Lines scrolled up from the bottom; 0 follows new output.
    pub scroll_from_bottom: usize,
    pub tokens: (usize, usize),
    /// Older steps folded into notes to stay under the budget.
    pub summarized: usize,
    pub token_secs_left: Option<i64>,
    pub logged_in_as: Option<String>,
    pub files_touched: BTreeSet<String>,
    pub popup_index: usize,
    pub history: Vec<String>,
    pub history_pos: Option<usize>,
    pub tick: u64,
    pub should_quit: bool,
    /// Name of the model used for the next request.
    pub model: String,
    pub model_picker: Option<ModelPicker>,
    pub session_picker: Option<SessionPicker>,
    /// Some(name) while waiting for a captured request to learn `name`.
    pub learning: Option<String>,
    filter: StreamFilter,
}

impl AppState {
    pub fn new(theme: Theme, session: Session) -> Self {
        Self {
            blocks: Vec::new(),
            composer: Composer::default(),
            theme,
            session,
            sidebar: true,
            busy_since: None,
            approval: None,
            scroll_from_bottom: 0,
            tokens: (0, 0),
            summarized: 0,
            token_secs_left: None,
            logged_in_as: None,
            files_touched: BTreeSet::new(),
            popup_index: 0,
            history: Vec::new(),
            history_pos: None,
            tick: 0,
            should_quit: false,
            model: harness_substrate::DEFAULT_MODEL.into(),
            model_picker: None,
            session_picker: None,
            learning: None,
            filter: StreamFilter::default(),
        }
    }

    pub fn busy(&self) -> bool {
        self.busy_since.is_some()
    }

    /// Commands matching the composer while it holds a bare `/word`.
    pub fn popup_matches(&self) -> Vec<&'static SlashCommand> {
        let t = self.composer.text();
        if !t.starts_with('/')
            || t.contains(char::is_whitespace)
            || self.approval.is_some()
            || self.model_picker.is_some()
            || self.session_picker.is_some()
        {
            return Vec::new();
        }
        COMMANDS.iter().filter(|c| c.name.starts_with(t)).collect()
    }

    /// Show a saved conversation: your messages, Copilot's replies and its
    /// tool calls (results are not kept in detail).
    pub fn replay(&mut self, transcript: &harness_core::Transcript) {
        use harness_core::EntryRole;
        for e in &transcript.entries {
            match e.role {
                EntryRole::User => self.blocks.push(Block::User(e.content.clone())),
                EntryRole::Assistant => {
                    let parsed = harness_core::parse_reply(&e.content);
                    if !parsed.text.trim().is_empty() {
                        self.blocks.push(Block::Assistant {
                            text: parsed.text.trim_end().to_string(),
                            done: true,
                        });
                    }
                    for call in parsed.calls {
                        if (call.tool == "edit_file" || call.tool == "write_file")
                            && let Some(p) = call.args.get("path").and_then(|v| v.as_str())
                        {
                            self.files_touched.insert(p.to_string());
                        }
                        self.blocks.push(Block::Tool {
                            name: call.tool.clone(),
                            summary: call_summary(&call),
                            status: ToolStatus::Ok(String::new()),
                        });
                    }
                }
                EntryRole::Tool => {}
            }
        }
    }

    pub fn push(&mut self, block: Block) {
        self.blocks.push(block);
    }

    pub fn apply(&mut self, event: UiEvent) {
        match event {
            UiEvent::Text(delta) => {
                let shown = self.filter.push(&delta);
                self.append_assistant(&shown);
            }
            UiEvent::ReplyEnd => {
                let rest = self.filter.finish();
                self.append_assistant(&rest);
                if let Some(Block::Assistant { text, done }) = self.blocks.last_mut() {
                    *done = true;
                    let trimmed = text.trim_end().to_string();
                    *text = trimmed;
                    if text.is_empty() {
                        self.blocks.pop();
                    }
                }
            }
            UiEvent::ToolStart(call) => {
                let summary = call_summary(&call);
                self.blocks.push(Block::Tool {
                    name: call.tool.clone(),
                    summary,
                    status: ToolStatus::Running,
                });
            }
            UiEvent::ToolEnd { call, ok, output } => {
                let first: String = output
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(120)
                    .collect();
                let status = if ok {
                    ToolStatus::Ok(first)
                } else {
                    ToolStatus::Err(first)
                };
                if let Some(Block::Tool { status: s, .. }) = self
                    .blocks
                    .iter_mut()
                    .rev()
                    .find(|b| matches!(b, Block::Tool { name, status: ToolStatus::Running, .. } if *name == call.tool))
                {
                    *s = status;
                }
                if ok
                    && (call.tool == "edit_file" || call.tool == "write_file")
                    && let Some(p) = call.args.get("path").and_then(|v| v.as_str())
                {
                    self.files_touched.insert(p.to_string());
                }
            }
            UiEvent::Notice(n) => self.blocks.push(Block::Notice(n)),
            UiEvent::Diff(d) if d.trim().is_empty() => self
                .blocks
                .push(Block::Notice("no file changes this session".into())),
            UiEvent::Diff(d) => self.blocks.push(Block::Diff(d)),
            UiEvent::Undone(still_changed) => {
                self.files_touched = still_changed.into_iter().collect();
            }
            // Handled by the controller, which owns the model store.
            UiEvent::Captured(_) => {}
            UiEvent::Approval(request, reply) => {
                self.approval = Some(PendingApproval {
                    request,
                    reply: Some(reply),
                    scroll: 0,
                    reason: None,
                });
            }
            UiEvent::TaskDone(result) => {
                self.busy_since = None;
                self.filter = StreamFilter::default();
                if let Some(Block::Assistant { done, .. }) = self.blocks.last_mut() {
                    *done = true;
                }
                for b in self.blocks.iter_mut() {
                    if let Block::Tool {
                        status: s @ ToolStatus::Running,
                        ..
                    } = b
                    {
                        *s = ToolStatus::Err("interrupted".into());
                    }
                }
                if let Err(e) = result {
                    if e == "interrupted" {
                        self.blocks.push(Block::Notice("stopped".into()));
                    } else {
                        self.blocks.push(Block::Error(e));
                    }
                }
            }
            UiEvent::Tokens {
                used,
                max,
                summarized,
            } => {
                self.tokens = (used, max);
                self.summarized = summarized;
            }
            UiEvent::ShellDone {
                command,
                output,
                ok,
            } => {
                if let Some(Block::Shell {
                    output: o, ok: k, ..
                }) = self.blocks.iter_mut().rev().find(
                    |b| matches!(b, Block::Shell { command: c, ok: None, .. } if *c == command),
                ) {
                    *o = output;
                    *k = Some(ok);
                }
            }
        }
    }

    fn append_assistant(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        match self.blocks.last_mut() {
            Some(Block::Assistant { text, done: false }) => text.push_str(s),
            _ => {
                let s = s.trim_start_matches('\n');
                if !s.is_empty() {
                    self.blocks.push(Block::Assistant {
                        text: s.to_string(),
                        done: false,
                    });
                }
            }
        }
    }

    /// Answer the open approval.
    pub fn answer(&mut self, approval: Approval) {
        if let Some(mut p) = self.approval.take() {
            let label = match (&approval, p.request.kind) {
                (Approval::Yes, ApprovalKind::Edit) => format!("applied · {}", p.request.summary),
                (Approval::Yes, ApprovalKind::Shell | ApprovalKind::External) => {
                    format!("approved · {}", p.request.summary)
                }
                (Approval::No { reason: Some(r) }, _) => {
                    format!("declined · {} · \"{r}\"", p.request.summary)
                }
                (Approval::No { reason: None }, _) => format!("declined · {}", p.request.summary),
            };
            self.blocks.push(Block::Notice(label));
            if let Some(tx) = p.reply.take() {
                let _ = tx.send(approval);
            }
        }
    }
}

fn call_summary(call: &ToolCall) -> String {
    let a = &call.args;
    let get = |k: &str| {
        a.get(k).and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
    };
    let summary = match call.tool.as_str() {
        "read_file" => {
            let mut s = get("path").unwrap_or_default();
            match (get("start"), get("end")) {
                (Some(a), Some(b)) => s.push_str(&format!(":{a}-{b}")),
                (Some(a), None) => s.push_str(&format!(":{a}-")),
                _ => {}
            }
            s
        }
        "grep" => {
            let mut s = format!("\"{}\"", get("pattern").unwrap_or_default());
            if let Some(p) = get("path") {
                s.push_str(&format!(" in {p}"));
            }
            if let Some(g) = get("glob") {
                s.push_str(&format!(" ({g})"));
            }
            s
        }
        "glob" => get("pattern").unwrap_or_default(),
        "list_dir" => get("path").unwrap_or_else(|| ".".into()),
        "run_shell" => get("command")
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or("")
            .to_string(),
        "edit_file" | "write_file" => get("path").unwrap_or_default(),
        "git_diff" => {
            let mut s = get("path").unwrap_or_default();
            if a.get("staged").and_then(|v| v.as_bool()) == Some(true) {
                s.push_str(" --staged");
            }
            s
        }
        _ => {
            let mut parts = Vec::new();
            if let serde_json::Value::Object(map) = a {
                for (k, v) in map {
                    if matches!(k.as_str(), "old" | "new" | "content") {
                        continue;
                    }
                    parts.push(match v {
                        serde_json::Value::String(s) => s.lines().next().unwrap_or("").to_string(),
                        other => format!("{k}={other}"),
                    });
                }
            }
            parts.join("  ")
        }
    };
    summary.trim().chars().take(100).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::AURORA;
    use serde_json::json;

    fn state() -> AppState {
        AppState::new(
            AURORA,
            Session {
                repo: "demo".into(),
                branch: Some("main".into()),
                workdir: "/tmp/demo".into(),
                rules: None,
            },
        )
    }

    #[test]
    fn streams_text_and_hides_tool_blocks() {
        let mut s = state();
        s.apply(UiEvent::Text(
            "Let me check.\n```tool_call\n{\"tool\":\"glob\"}".into(),
        ));
        s.apply(UiEvent::Text("\n```\n".into()));
        s.apply(UiEvent::ReplyEnd);
        assert_eq!(
            s.blocks,
            vec![Block::Assistant {
                text: "Let me check.".into(),
                done: true
            }]
        );
    }

    #[test]
    fn tool_lifecycle_tracks_files() {
        let mut s = state();
        let call = ToolCall {
            tool: "edit_file".into(),
            args: json!({"path": "src/a.rs", "old": "x", "new": "y"}),
        };
        s.apply(UiEvent::ToolStart(call.clone()));
        assert!(
            matches!(&s.blocks[0], Block::Tool { summary, status: ToolStatus::Running, .. } if summary == "src/a.rs")
        );
        s.apply(UiEvent::ToolEnd {
            call,
            ok: true,
            output: "edited src/a.rs (+1 -1)".into(),
        });
        assert!(
            matches!(&s.blocks[0], Block::Tool { status: ToolStatus::Ok(o), .. } if o.starts_with("edited"))
        );
        assert!(s.files_touched.contains("src/a.rs"));
    }

    #[test]
    fn popup_filters_commands() {
        let mut s = state();
        s.composer.set("/t");
        let names: Vec<_> = s.popup_matches().iter().map(|c| c.name).collect();
        assert_eq!(names, vec!["/tokens", "/theme"]);
        s.composer.set("/theme paper");
        assert!(s.popup_matches().is_empty());
    }

    #[tokio::test]
    async fn answering_approval_replies_and_logs() {
        let mut s = state();
        let (tx, rx) = oneshot::channel();
        let req = ApprovalRequest {
            kind: ApprovalKind::Shell,
            tool: "run_shell".into(),
            summary: "cargo test".into(),
            preview: None,
            path: None,
        };
        s.apply(UiEvent::Approval(req, tx));
        s.answer(Approval::No {
            reason: Some("not now".into()),
        });
        assert_eq!(
            rx.await.unwrap(),
            Approval::No {
                reason: Some("not now".into())
            }
        );
        assert_eq!(
            s.blocks,
            vec![Block::Notice("declined · cargo test · \"not now\"".into())]
        );
    }
}
