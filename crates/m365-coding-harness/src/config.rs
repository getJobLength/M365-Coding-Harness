use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use harness_core::{AgentConfig, ContextBudget, Limits};
use harness_substrate::browser::BrowserOptions;
use harness_substrate::{DEFAULT_MODEL, ManualModel, SubstrateOptions};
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
    pub agents_md_max_chars: usize,
    pub listener_port: u16,
    pub auto_approve_edits: bool,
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
    /// Keeping the token fresh with the harness's own browser profile.
    pub browser: BrowserConfig,
}

/// `[browser]`: after `login --browser`, the harness refreshes the token by
/// opening the Copilot web app in its own Edge or Chrome profile, in a window
/// placed off screen.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserConfig {
    /// Refresh automatically once `login --browser` has been run.
    pub auto_refresh: bool,
    /// Browser executable; Edge, then Chrome, is found automatically.
    pub path: Option<PathBuf>,
    /// Refresh headless instead of in a window placed off screen. Some
    /// tenants send headless browsers back to sign-in (then it retries off screen).
    pub headless: bool,
    pub start_url: String,
    /// Refresh when the token has fewer seconds than this left.
    pub refresh_before_secs: u64,
    /// Give up on one refresh after this many seconds.
    pub timeout_secs: u64,
    /// Clear the web app's cached tokens (not your sign-in) before a refresh.
    pub clear_site_storage: bool,
    pub token_url_contains: String,
    pub audience_contains: String,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        let d = BrowserOptions::new(PathBuf::new());
        Self {
            auto_refresh: true,
            path: None,
            headless: d.headless,
            start_url: d.start_url,
            refresh_before_secs: 600,
            timeout_secs: d.timeout.as_secs(),
            clear_site_storage: d.clear_site_storage,
            token_url_contains: d.token_url_contains,
            audience_contains: d.audience_contains,
        }
    }
}

impl BrowserConfig {
    pub fn options(&self, profile_dir: PathBuf) -> BrowserOptions {
        BrowserOptions {
            browser: self.path.clone(),
            profile_dir,
            start_url: self.start_url.clone(),
            headless: self.headless,
            timeout: std::time::Duration::from_secs(self.timeout_secs.max(10)),
            clear_site_storage: self.clear_site_storage,
            token_url_contains: self.token_url_contains.clone(),
            audience_contains: self.audience_contains.clone(),
        }
    }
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
            agents_md_max_chars: 4_000,
            listener_port: 51828,
            auto_approve_edits: false,
            use_keychain: false,
            read_max_lines: limits.read_max_lines,
            max_output_bytes: limits.max_output_bytes,
            shell_timeout_secs: limits.shell_timeout_secs,
            theme: "aurora".into(),
            model: DEFAULT_MODEL.into(),
            models: Vec::new(),
            substrate: SubstrateOptions::default(),
            browser: BrowserConfig::default(),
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

    /// The browser profile `login --browser` signs in to.
    pub fn browser_profile(&self) -> PathBuf {
        self.data_dir.join("browser-profile")
    }

    pub fn history_file(&self) -> PathBuf {
        self.data_dir.join("history.txt")
    }
}
