//! Runs the agent off the UI thread and bridges its events and approvals
//! into channel messages.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use harness_core::{
    Agent, AgentEvents, Approval, ApprovalKind, ApprovalRequest, Approver, ToolCall,
};
use tokio::sync::{Notify, mpsc, oneshot};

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
    },
    ShellDone {
        command: String,
        output: String,
        ok: bool,
    },
    /// A chat request copied by the userscript (for learning a model).
    Captured(serde_json::Value),
}

#[derive(Debug)]
pub enum WorkerCmd {
    Run(String),
    Reset,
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
    session_file: PathBuf,
) {
    tokio::spawn(async move {
        let _ = tx.send(UiEvent::Tokens {
            used: agent.estimated_tokens(),
            max: agent.max_input_tokens(),
        });
        while let Some(cmd) = commands.recv().await {
            match cmd {
                WorkerCmd::Run(text) => {
                    let mut events = ChannelEvents(tx.clone());
                    let result = tokio::select! {
                        r = agent.run_task(&text, &mut events) => r.map(|_| ()).map_err(|e| e.to_string()),
                        _ = cancel.notified() => Err("interrupted".to_string()),
                    };
                    crate::save_session(&session_file, &agent);
                    let _ = tx.send(UiEvent::Tokens {
                        used: agent.estimated_tokens(),
                        max: agent.max_input_tokens(),
                    });
                    let _ = tx.send(UiEvent::TaskDone(result));
                }
                WorkerCmd::Reset => {
                    agent.reset();
                    let _ = tx.send(UiEvent::Tokens {
                        used: agent.estimated_tokens(),
                        max: agent.max_input_tokens(),
                    });
                }
            }
        }
    });
}
