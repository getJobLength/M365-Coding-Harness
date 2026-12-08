//! Tool trait, registry and the approval gate.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: &'static str,
    /// Compact argument signature shown to the model, e.g. `{path, start?, end?}`.
    pub args: &'static str,
    pub description: &'static str,
    /// Writes files or runs commands.
    pub mutating: bool,
}

/// Output caps. Every tool trims its output to these so one call can never
/// flood the context.
#[derive(Debug, Clone)]
pub struct Limits {
    pub read_max_lines: usize,
    pub max_output_bytes: usize,
    pub max_line_chars: usize,
    pub grep_max_per_file: usize,
    pub grep_max_total: usize,
    pub list_max_entries: usize,
    pub shell_head_lines: usize,
    pub shell_tail_lines: usize,
    pub shell_timeout_secs: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            read_max_lines: 300,
            max_output_bytes: 24_000,
            max_line_chars: 300,
            grep_max_per_file: 15,
            grep_max_total: 120,
            list_max_entries: 300,
            shell_head_lines: 60,
            shell_tail_lines: 100,
            shell_timeout_secs: 120,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalKind {
    Edit,
    Shell,
    /// A call to an external tool, such as one from an MCP server. The
    /// preview holds its arguments.
    External,
}

#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub kind: ApprovalKind,
    pub tool: String,
    /// One line, e.g. "edit src/main.rs" or the shell command.
    pub summary: String,
    /// A diff or other detail to show before asking.
    pub preview: Option<String>,
    /// For edits: the file, relative to the root with `/` separators.
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    Yes,
    No { reason: Option<String> },
}

#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, request: &ApprovalRequest) -> Approval;
}

/// Approves everything. Only for tests.
pub struct AlwaysApprove;

#[async_trait]
impl Approver for AlwaysApprove {
    async fn approve(&self, _request: &ApprovalRequest) -> Approval {
        Approval::Yes
    }
}

#[derive(Clone)]
pub struct ToolContext {
    /// Canonical workspace root. Tools never touch paths outside it.
    pub root: PathBuf,
    pub approver: Arc<dyn Approver>,
    pub limits: Limits,
    /// Records file contents before edits, for `/undo` and `/diff`.
    pub journal: Arc<crate::journal::FileJournal>,
}

impl ToolContext {
    pub async fn approve(&self, request: ApprovalRequest) -> Result<(), String> {
        match self.approver.approve(&request).await {
            Approval::Yes => Ok(()),
            Approval::No { reason } => Err(match reason {
                Some(r) if !r.trim().is_empty() => {
                    format!("the user declined this {}: {}", request.tool, r.trim())
                }
                _ => format!("the user declined this {}", request.tool),
            }),
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    /// Run the tool. `Err` text is shown to the model as a failed result.
    async fn run(&self, args: Value, ctx: &ToolContext) -> Result<String, String>;
}

#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<&'static str, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.spec().name, tool);
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|t| t.spec()).collect()
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.tools.keys().copied().collect()
    }
}
