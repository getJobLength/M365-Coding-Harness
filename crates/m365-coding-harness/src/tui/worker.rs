//! Runs the agent off the UI thread and bridges its events and approvals
//! into channel messages.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use futures_util::FutureExt;
use harness_core::{
    Agent, AgentEvents, Approval, ApprovalKind, ApprovalRequest, Approver, ToolCall,
};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::sessions::{SavedSession, SessionInfo, SessionWriter};

#[derive(Debug)]
pub enum UiEvent {
    Text(String),
    ReplyEnd,
    ToolStart(ToolCall),
    ToolEnd {
        call: ToolCall,
        ok: bool,
        output: String,
    },
    Notice(String),
    Approval(ApprovalRequest, oneshot::Sender<Approval>),
    TaskDone(Result<(), String>),
    Tokens {
        used: usize,
        max: usize,
        /// Older steps folded into notes.
        summarized: usize,
    },
    ShellDone {
        command: String,
        output: String,
        ok: bool,
    },
    /// The session's changes as one diff (empty: none).
    Diff(String),
    /// Files put back by /undo.
    Undone(Vec<String>),
    /// A chat request copied by the userscript (for learning a model).
    Captured(serde_json::Value),
}

#[derive(Debug)]
pub enum WorkerCmd {
    Run(String),
    Reset,
    Undo,
    Diff,
    /// Continue a saved session.
    Resume(Box<(SessionInfo, SavedSession)>),
}

pub type UiTx = mpsc::UnboundedSender<UiEvent>;

struct ChannelEvents(UiTx);

impl AgentEvents for ChannelEvents {
    fn on_text(&mut self, delta: &str) {
        let _ = self.0.send(UiEvent::Text(delta.to_string()));
    }
    fn on_reply_end(&mut self) {
        let _ = self.0.send(UiEvent::ReplyEnd);
    }
    fn on_tool_start(&mut self, call: &ToolCall) {
        let _ = self.0.send(UiEvent::ToolStart(call.clone()));
    }
    fn on_tool_end(&mut self, call: &ToolCall, ok: bool, output: &str) {
        let _ = self.0.send(UiEvent::ToolEnd {
            call: call.clone(),
            ok,
            output: output.to_string(),
        });
    }
    fn on_notice(&mut self, message: &str) {
        let _ = self.0.send(UiEvent::Notice(message.to_string()));
    }
}

/// What /undo did, in one line.
pub fn undo_message(r: &harness_core::UndoReport, root: &std::path::Path) -> String {
    let name = |p: &std::path::PathBuf| {
        p.strip_prefix(root)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/")
    };
    let mut msg = if r.restored.is_empty() {
        "undo: nothing restored".to_string()
    } else {
        format!(
            "undid \"{}\": restored {}",
            harness_core::context::shorten(&r.label, 50),
            r.restored.iter().map(name).collect::<Vec<_>>().join(", ")
        )
    };
    if !r.skipped.is_empty() {
        msg.push_str(&format!(
            "; left {} as is (changed since Copilot wrote it)",
            r.skipped.iter().map(name).collect::<Vec<_>>().join(", ")
        ));
    }
    msg.push_str(". Changes made by shell commands are not undone.");
    msg
}

/// Files that still differ from the start of the session.
fn files_now_changed(agent: &Agent) -> Vec<String> {
    let root = agent.root();
    agent
        .journal()
        .session_changes()
        .into_iter()
        .map(|(p, _)| {
            p.strip_prefix(root)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect()
}

/// Approver that asks the UI and waits for its answer.
pub struct ChannelApprover {
    tx: UiTx,
    pub auto_edits: Arc<AtomicBool>,
}

impl ChannelApprover {
    pub fn new(tx: UiTx, auto_edits: bool) -> Self {
        Self {
            tx,
            auto_edits: Arc::new(AtomicBool::new(auto_edits)),
        }
    }
}

#[async_trait]
impl Approver for ChannelApprover {
    async fn approve(&self, request: &ApprovalRequest) -> Approval {
        if request.kind == ApprovalKind::Edit && self.auto_edits.load(Ordering::Relaxed) {
            return Approval::Yes;
        }
        let (tx, rx) = oneshot::channel();
        if self
            .tx
            .send(UiEvent::Approval(request.clone(), tx))
            .is_err()
        {
            return Approval::No { reason: None };
        }
        rx.await.unwrap_or(Approval::No { reason: None })
    }
}

/// Owns the agent. `cancel.notify_waiters()` interrupts the running task.
pub fn spawn(
    mut agent: Agent,
    tx: UiTx,
    mut commands: mpsc::UnboundedReceiver<WorkerCmd>,
    cancel: Arc<Notify>,
    mut writer: SessionWriter,
) {
    tokio::spawn(async move {
        let _ = tx.send(UiEvent::Tokens {
            used: agent.estimated_tokens(),
            max: agent.max_input_tokens(),
            summarized: agent.summarized(),
        });
        while let Some(cmd) = commands.recv().await {
            match cmd {
                WorkerCmd::Run(text) => {
                    let mut events = ChannelEvents(tx.clone());
                    // A panic inside the agent must not take the UI down with it.
                    let run = std::panic::AssertUnwindSafe(agent.run_task(&text, &mut events))
                        .catch_unwind();
                    let result = tokio::select! {
                        r = run => match r {
                            Ok(r) => r.map(|_| ()).map_err(|e| e.to_string()),
                            Err(_) => Err(format!(
                                "internal error: {}",
                                super::take_panic_message().unwrap_or_else(|| "unknown panic".into())
                            )),
                        },
                        _ = cancel.notified() => Err("interrupted".to_string()),
                    };
                    writer.save(&agent);
                    let _ = tx.send(UiEvent::Tokens {
                        used: agent.estimated_tokens(),
                        max: agent.max_input_tokens(),
                        summarized: agent.summarized(),
                    });
                    let _ = tx.send(UiEvent::TaskDone(result));
                }
                WorkerCmd::Undo => {
                    let msg = match agent.undo_last() {
                        None => {
                            "nothing to undo: Copilot has not changed any files yet".to_string()
                        }
                        Some(r) => undo_message(&r, agent.root()),
                    };
                    let _ = tx.send(UiEvent::Notice(msg));
                    let _ = tx.send(UiEvent::Undone(files_now_changed(&agent)));
                }
                WorkerCmd::Diff => {
                    let _ = tx.send(UiEvent::Diff(harness_tools::session_diff(
                        agent.journal(),
                        agent.root(),
                    )));
                }
                WorkerCmd::Reset => {
                    agent.reset();
                    writer.start_new();
                    let _ = tx.send(UiEvent::Tokens {
                        used: agent.estimated_tokens(),
                        max: agent.max_input_tokens(),
                        summarized: agent.summarized(),
                    });
                }
                WorkerCmd::Resume(r) => {
                    let (info, saved) = *r;
                    agent.restore(saved.transcript);
                    writer.continue_from(&info, saved.created);
                    let _ = tx.send(UiEvent::Tokens {
                        used: agent.estimated_tokens(),
                        max: agent.max_input_tokens(),
                        summarized: agent.summarized(),
                    });
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::{
        AgentConfig, BackendError, ChatBackend, ChatRequest, Limits, ToolContext,
        backend::DeltaSink,
    };

    struct Panics;

    #[async_trait]
    impl ChatBackend for Panics {
        fn name(&self) -> &str {
            "panics"
        }
        async fn complete(
            &self,
            _request: &ChatRequest,
            _on_delta: DeltaSink<'_>,
        ) -> Result<String, BackendError> {
            panic!("no crypto provider");
        }
    }

    #[tokio::test]
    async fn a_panicking_backend_ends_the_task_with_an_error() {
        super::super::install_panic_hook();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let approver = Arc::new(ChannelApprover::new(tx.clone(), false));
        let agent = Agent::new(
            Arc::new(Panics),
            harness_tools::default_registry(),
            ToolContext {
                root: std::env::temp_dir(),
                approver,
                limits: Limits::default(),
                journal: Default::default(),
            },
            "sys".into(),
            AgentConfig::default(),
        );
        let dir = std::env::temp_dir().join(format!("m365-w-{}", uuid::Uuid::new_v4()));
        let writer = SessionWriter::new(
            dir,
            std::env::temp_dir(),
            super::super::tests_support::test_models(),
        );
        spawn(agent, tx, cmd_rx, Arc::new(Notify::new()), writer);
        cmd_tx.send(WorkerCmd::Run("hi".into())).unwrap();
        loop {
            if let UiEvent::TaskDone(r) = rx.recv().await.unwrap() {
                let e = r.unwrap_err();
                assert!(e.contains("no crypto provider"), "{e}");
                break;
            }
        }
        let _ = std::panic::take_hook();
    }
}
