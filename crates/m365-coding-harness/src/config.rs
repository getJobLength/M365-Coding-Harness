use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use harness_core::{AgentConfig, ContextBudget, Limits};
use harness_substrate::{DEFAULT_MODEL, ManualModel, SubstrateOptions};
use harness_tools::McpServerConfig;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Budget for system prompt plus conversation, in estimated tokens.
    /// Lower it if Copilot starts truncating or rejecting long messages.
    pub max_input_tokens: usize,
    pub keep_recent_steps: usize,
    pub max_steps: usize,
    pub max_calls_per_reply: usize,
    pub repo_map_entries: usize,
    /// Files suggested to Copilot with each request (found by searching the
    /// repo for the request's words); 0 turns this off.
    pub relevant_files: usize,
    pub agents_md_max_chars: usize,
    pub listener_port: u16,
    pub auto_approve_edits: bool,
    /// Headless `run` only: actions that may go ahead without asking, as
    /// `run:<command prefix>`, `edit:<path glob>` or `tool:<server>.<tool>`.
    /// Merged with `--allow`.
    pub allow: Vec<String>,
    /// Keep the token in the macOS Keychain instead of an owner-only file.
    /// macOS asks for the Keychain password after every reinstall.
    pub use_keychain: bool,
    pub read_max_lines: usize,
    pub max_output_bytes: usize,
    pub shell_timeout_secs: u64,
    /// Full-screen UI theme: "aurora" (dark) or "paper" (light).
    pub theme: String,
    /// Model used when none was picked yet ("default" = whatever Copilot picks).
    pub model: String,
    /// Hand-written models: a name plus fields merged into each request.
    pub models: Vec<ManualModel>,
    pub substrate: SubstrateOptions,
    /// MCP servers started over stdio; their tools are offered to Copilot.
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
}

impl Default for Config {
    fn default() -> Self {
        let limits = Limits::default();
        let budget = ContextBudget::default();
        Self {
            max_input_tokens: budget.max_input_tokens,
            keep_recent_steps: budget.keep_recent_steps,
            max_steps: 25,
            max_calls_per_reply: 6,
            repo_map_entries: 200,
            relevant_files: 6,
            agents_md_max_chars: 4_000,
            listener_port: 51828,
            auto_approve_edits: false,
            allow: Vec::new(),
            use_keychain: false,
            read_max_lines: limits.read_max_lines,
            max_output_bytes: limits.max_output_bytes,
            shell_timeout_secs: limits.shell_timeout_secs,
            theme: "aurora".into(),
            model: DEFAULT_MODEL.into(),
            models: Vec::new(),
            substrate: SubstrateOptions::default(),
            mcp_servers: BTreeMap::new(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text)
                .with_context(|| format!("invalid config at {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    /// A copy safe to print: MCP server environment values are hidden.
    pub fn redacted(&self) -> Self {
        let mut c = self.clone();
        for server in c.mcp_servers.values_mut() {
            for v in server.env.values_mut() {
                *v = "<hidden>".into();
            }
        }
        c
    }

    pub fn agent_config(&self) -> AgentConfig {
        AgentConfig {
            max_steps: self.max_steps,
            max_calls_per_reply: self.max_calls_per_reply,
            budget: ContextBudget {
                max_input_tokens: self.max_input_tokens,
                keep_recent_steps: self.keep_recent_steps,
                ..ContextBudget::default()
            },
            ..AgentConfig::default()
        }
    }

    pub fn limits(&self) -> Limits {
        Limits {
            read_max_lines: self.read_max_lines,
            max_output_bytes: self.max_output_bytes,
            shell_timeout_secs: self.shell_timeout_secs,
            ..Limits::default()
        }
    }
}

pub struct Paths {
    pub config_file: PathBuf,
    pub data_dir: PathBuf,
}

impl Paths {
    pub fn discover() -> Result<Self> {
        let dirs = directories::ProjectDirs::from("", "", "m365-coding-harness")
            .context("cannot determine a home directory")?;
        Ok(Self {
            config_file: dirs.config_dir().join("config.toml"),
            data_dir: dirs.data_dir().to_path_buf(),
        })
    }

    /// Learned models and the last model picked.
    pub fn models_file(&self) -> PathBuf {
        self.config_file.with_file_name("models.json")
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.data_dir.join("sessions")
    }

    pub fn history_file(&self) -> PathBuf {
        self.data_dir.join("history.txt")
    }
}
