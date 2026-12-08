//! Local tools. Every path is resolved inside the workspace root, every output
//! is capped, and anything that writes or runs asks the approver first.

mod allow;
mod edit;
mod fs;
mod git;
mod mcp;
mod paths;
mod relevant;
mod rules;
mod search;
mod shell;
mod text;

use std::sync::Arc;

use harness_core::ToolRegistry;

pub use allow::Allowlist;
pub use edit::session_diff;
pub use mcp::{McpClient, McpServerConfig, McpTool, RemoteTool, register_mcp_servers};
pub use paths::{canonicalize, resolve};
pub use relevant::{RelevantFile, keywords, relevant_files, relevant_files_note};
pub use rules::{
    FOLDER_RULE_FILES, ROOT_RULE_FILES, Rules, call_path, folder_rules, project_rules,
};
pub use search::repo_map;
pub use shell::{SHELL_NAME, shell_command};

/// All built-in tools.
pub fn default_registry() -> ToolRegistry {
    let mut r = ToolRegistry::new();
    r.register(Arc::new(fs::ReadFile));
    r.register(Arc::new(fs::ListDir));
    r.register(Arc::new(search::Glob));
    r.register(Arc::new(search::Grep));
    r.register(Arc::new(edit::EditFile));
    r.register(Arc::new(edit::WriteFile));
    r.register(Arc::new(shell::RunShell));
    r.register(Arc::new(git::GitStatus));
    r.register(Arc::new(git::GitDiff));
    r
}

/// Shared argument helpers.
pub(crate) mod args {
    use serde_json::Value;

    pub fn str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
        args.get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("missing string argument `{key}`"))
    }

    pub fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
        args.get(key).and_then(Value::as_str)
    }

    pub fn opt_usize(args: &Value, key: &str) -> Option<usize> {
        args.get(key).and_then(|v| {
            v.as_u64()
                .map(|n| n as usize)
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
    }

    pub fn opt_bool(args: &Value, key: &str) -> Option<bool> {
        args.get(key).and_then(|v| {
            v.as_bool()
                .or_else(|| v.as_str().map(|s| s.eq_ignore_ascii_case("true")))
        })
    }
}
