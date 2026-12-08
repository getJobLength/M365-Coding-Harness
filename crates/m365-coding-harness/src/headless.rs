//! Headless runs for scripts and CI: JSON-lines events on stdout and an
//! allowlist approver that never asks.

use std::io::Write;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use harness_core::{AgentEvents, Approval, ApprovalKind, ApprovalRequest, Approver, ToolCall};
use harness_tools::Allowlist;
use serde_json::{Value, json};

use crate::ui::StreamFilter;

/// Where JSON lines go. Shared by the events sink and the approver so their
/// lines never interleave.
pub type Out = Arc<Mutex<Box<dyn Write + Send>>>;

pub fn stdout() -> Out {
    Arc::new(Mutex::new(Box::new(std::io::stdout())))
}

fn emit(out: &Out, value: Value) {
    let mut w = out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = writeln!(w, "{value}");
    let _ = w.flush();
}

/// Writes one JSON object per line:
/// `text`, `tool_start`, `tool_end`, `notice`, `approval`, then `done` or `error`.
pub struct JsonEvents {
    out: Out,
    filter: StreamFilter,
}

impl JsonEvents {
    pub fn new(out: Out) -> Self {
        Self {
            out,
            filter: StreamFilter::default(),
        }
    }

    fn text(&mut self, s: String) {
        if !s.is_empty() {
            emit(&self.out, json!({"type": "text", "text": s}));
        }
    }

    pub fn done(&self, answer: &str) {
        emit(
            &self.out,
            json!({"type": "done", "ok": true, "answer": answer}),
        );
    }

    pub fn error(&self, message: &str) {
        emit(
            &self.out,
            json!({"type": "error", "ok": false, "message": message}),
        );
    }
}

impl AgentEvents for JsonEvents {
    fn on_text(&mut self, delta: &str) {
        let s = self.filter.push(delta);
        self.text(s);
    }

    fn on_reply_end(&mut self) {
        let s = self.filter.finish();
        self.text(s);
    }

    fn on_tool_start(&mut self, call: &ToolCall) {
        emit(
            &self.out,
            json!({"type": "tool_start", "tool": call.tool, "args": call.args}),
        );
    }

    fn on_tool_end(&mut self, call: &ToolCall, ok: bool, output: &str) {
        emit(
            &self.out,
            json!({"type": "tool_end", "tool": call.tool, "ok": ok, "output": output}),
        );
    }

    fn on_notice(&mut self, message: &str) {
        emit(&self.out, json!({"type": "notice", "message": message}));
    }
}

/// Approves what the allowlist covers and refuses everything else, without
/// ever asking. With `json`, each decision is reported as an `approval` line;
/// otherwise refusals are printed to stderr.
pub struct AllowlistApprover {
    allow: Allowlist,
    all_edits: bool,
    out: Option<Out>,
}

impl AllowlistApprover {
    pub fn new(allow: Allowlist, all_edits: bool, out: Option<Out>) -> Self {
        Self {
            allow,
            all_edits,
            out,
        }
    }

    pub fn decide(&self, request: &ApprovalRequest) -> Result<(), String> {
        let allowed = match request.kind {
            ApprovalKind::Edit => {
                self.all_edits
                    || request
                        .path
                        .as_deref()
                        .is_some_and(|p| self.allow.allows_edit(p))
            }
            ApprovalKind::Shell => self.allow.allows_command(&request.summary),
            ApprovalKind::External => self.allow.allows_tool(&request.tool),
        };
        if allowed {
            return Ok(());
        }
        let what = match request.kind {
            ApprovalKind::Edit => format!(
                "edit:{}",
                request.path.as_deref().unwrap_or(&request.summary)
            ),
            ApprovalKind::Shell => format!("run:{}", request.summary),
            ApprovalKind::External => format!("tool:{}", request.tool),
        };
        Err(format!(
            "not allowed in headless mode ({what} is not on the --allow list: {}); do not retry it, finish without it or explain what is needed",
            self.allow.describe()
        ))
    }
}

#[async_trait]
impl Approver for AllowlistApprover {
    async fn approve(&self, request: &ApprovalRequest) -> Approval {
        let decision = self.decide(request);
        match &self.out {
            Some(out) => emit(
                out,
                json!({
                    "type": "approval",
                    "tool": request.tool,
                    "summary": request.summary,
                    "allowed": decision.is_ok(),
                }),
            ),
            None => {
                if decision.is_err() {
                    eprintln!("refused: {} (not on the --allow list)", request.summary);
                }
            }
        }
        match decision {
            Ok(()) => Approval::Yes,
            Err(reason) => Approval::No {
                reason: Some(reason),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn lines(buf: &Buf) -> Vec<Value> {
        String::from_utf8(buf.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn req(kind: ApprovalKind, summary: &str, path: Option<&str>) -> ApprovalRequest {
        ApprovalRequest {
            kind,
            tool: if kind == ApprovalKind::Shell {
                "run_shell"
            } else {
                "edit_file"
            }
            .into(),
            summary: summary.into(),
            preview: None,
            path: path.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn approver_follows_the_list_and_reports() {
        let buf = Buf::default();
        let out: Out = Arc::new(Mutex::new(Box::new(buf.clone())));
        let allow = Allowlist::parse(["run:cargo test", "edit:src/**"]).unwrap();
        let a = AllowlistApprover::new(allow, false, Some(out));
        assert_eq!(
            a.approve(&req(ApprovalKind::Shell, "cargo test -q", None))
                .await,
            Approval::Yes
        );
        assert_eq!(
            a.approve(&req(ApprovalKind::Edit, "edit src/a.rs", Some("src/a.rs")))
                .await,
            Approval::Yes
        );
        let no = a
            .approve(&req(
                ApprovalKind::Edit,
                "edit Cargo.toml",
                Some("Cargo.toml"),
            ))
            .await;
        let Approval::No { reason: Some(r) } = no else {
            panic!("{no:?}")
        };
        assert!(r.contains("edit:Cargo.toml"), "{r}");
        assert!(matches!(
            a.approve(&req(ApprovalKind::Shell, "rm -rf /", None)).await,
            Approval::No { .. }
        ));
        let l = lines(&buf);
        assert_eq!(l.len(), 4);
        assert_eq!(l[0]["type"], "approval");
        assert_eq!(l[0]["allowed"], true);
        assert_eq!(l[3]["allowed"], false);
    }

    #[test]
    fn all_edits_flag_allows_any_edit_but_not_commands() {
        let a = AllowlistApprover::new(Allowlist::default(), true, None);
        assert!(a.decide(&req(ApprovalKind::Edit, "x", Some("x"))).is_ok());
        assert!(a.decide(&req(ApprovalKind::Shell, "ls", None)).is_err());
    }

    #[test]
    fn events_are_json_lines_without_tool_blocks() {
        let buf = Buf::default();
        let mut ev = JsonEvents::new(Arc::new(Mutex::new(Box::new(buf.clone()))));
        ev.on_text("Checking.\n```tool_call\n{\"tool\":\"glob\"}\n```\n");
        ev.on_reply_end();
        let call = ToolCall {
            tool: "glob".into(),
            args: json!({"pattern": "*.rs"}),
        };
        ev.on_tool_start(&call);
        ev.on_tool_end(&call, true, "a.rs");
        ev.on_notice("hi");
        ev.done("all good");
        let l = lines(&buf);
        let types: Vec<&str> = l.iter().map(|v| v["type"].as_str().unwrap()).collect();
        assert_eq!(
            types,
            ["text", "tool_start", "tool_end", "notice", "done"],
            "{l:?}"
        );
        assert_eq!(l[0]["text"], "Checking.\n");
        assert_eq!(l[1]["args"]["pattern"], "*.rs");
        assert_eq!(l[4]["answer"], "all good");
    }
}
