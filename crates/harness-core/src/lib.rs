//! Backend-agnostic core of the M365 coding harness.
//!
//! The core never knows which model it talks to: it builds prompts, keeps the
//! transcript inside a token budget, parses prompt-level tool calls out of the
//! model's text, and runs the tools through a registry with an approval gate.

pub mod agent;
pub mod backend;
pub mod context;
pub mod journal;
pub mod mock;
pub mod prompt;
pub mod protocol;
pub mod tool;

pub use agent::{Agent, AgentConfig, AgentError, AgentEvents, FolderRulesHook, TaskHints};
pub use backend::{BackendError, ChatBackend, ChatMessage, ChatRequest, ChatRole};
pub use context::{ContextBudget, Entry, EntryRole, Transcript, estimate_tokens};
pub use journal::{FileJournal, UndoReport};
pub use protocol::{ParsedReply, ToolCall, parse_reply};
pub use tool::{
    Approval, ApprovalKind, ApprovalRequest, Approver, Limits, Tool, ToolContext, ToolRegistry,
    ToolSpec,
};
