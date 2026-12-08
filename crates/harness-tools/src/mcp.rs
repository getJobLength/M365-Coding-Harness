//! MCP (Model Context Protocol) servers over stdio. Each server's tools are
//! registered next to the built-in ones as `<server>.<tool>`, and every call
//! goes through the approver unless the config trusts that tool.
//!
//! The wire format is newline-delimited JSON-RPC 2.0 on the server's
//! stdin/stdout. Lines that are not JSON (servers that log to stdout) are
//! skipped.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use harness_core::{ApprovalKind, ApprovalRequest, Tool, ToolContext, ToolRegistry, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::oneshot;

use crate::text::cap_bytes;

const PROTOCOL_VERSION: &str = "2025-06-18";
/// Most tools listed from one server, to keep the system prompt small.
const MAX_TOOLS_PER_SERVER: usize = 40;

/// One `[mcp_servers.<name>]` entry in the config.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct McpServerConfig {
    /// Program to start, e.g. `npx` or a full path.
    pub command: String,
    pub args: Vec<String>,
    /// Extra environment variables, e.g. an API token for the server.
    pub env: BTreeMap<String, String>,
    /// Only list these tools to Copilot (empty: all of them).
    pub tools: Vec<String>,
    /// Tools that run without asking; `"*"` trusts every tool of this server.
    pub auto_approve: Vec<String>,
    /// Seconds to wait for startup and for each call.
    pub timeout_secs: u64,
    /// Set to false to keep the entry but not start the server.
    pub enabled: bool,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            tools: Vec::new(),
            auto_approve: Vec::new(),
            timeout_secs: 60,
            enabled: true,
        }
    }
}

impl std::fmt::Debug for McpServerConfig {
    /// Leaves out `env` values: they are often tokens.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServerConfig")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("tools", &self.tools)
            .field("auto_approve", &self.auto_approve)
            .field("timeout_secs", &self.timeout_secs)
            .field("enabled", &self.enabled)
            .finish()
    }
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// A running MCP server.
pub struct McpClient {
    name: String,
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    pending: Pending,
    next_id: AtomicU64,
    timeout: Duration,
    /// Killed when the client is dropped.
    _child: Child,
}

impl McpClient {
    /// Start the server and run the `initialize` handshake.
    pub async fn start(name: &str, cfg: &McpServerConfig, root: &Path) -> Result<Self, String> {
        if cfg.command.trim().is_empty() {
            return Err("no `command` set".into());
        }
        let mut cmd = Command::new(resolve_program(&cfg.command));
        cmd.args(&cfg.args)
            .envs(&cfg.env)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start `{}`: {e}", cfg.command))?;
        let stdin = Arc::new(tokio::sync::Mutex::new(
            child.stdin.take().ok_or("no stdin")?,
        ));
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let pending: Pending = Arc::default();
        tokio::spawn(read_loop(stdout, pending.clone(), stdin.clone()));

        let client = Self {
            name: name.to_string(),
            stdin,
            pending,
            next_id: AtomicU64::new(1),
            timeout: Duration::from_secs(cfg.timeout_secs.max(1)),
            _child: child,
        };
        client
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "m365-coding-harness", "version": env!("CARGO_PKG_VERSION")},
                }),
            )
            .await?;
        client
            .notify("notifications/initialized", json!({}))
            .await?;
        Ok(client)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    async fn send(&self, msg: &Value) -> Result<(), String> {
        let mut line = msg.to_string();
        line.push('\n');
        let mut w = self.stdin.lock().await;
        w.write_all(line.as_bytes())
            .await
            .map_err(|e| format!("MCP server `{}` closed its input: {e}", self.name))?;
        w.flush().await.map_err(|e| e.to_string())
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(e) = self.send(&msg).await {
            self.pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(format!("MCP server `{}` stopped", self.name)),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(format!(
                    "MCP server `{}` did not answer `{method}` within {}s",
                    self.name,
                    self.timeout.as_secs()
                ))
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await
    }

    /// All tools the server offers (following pagination).
    pub async fn list_tools(&self) -> Result<Vec<RemoteTool>, String> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let page = self.request("tools/list", params).await?;
            if let Some(tools) = page.get("tools").and_then(Value::as_array) {
                out.extend(tools.iter().filter_map(RemoteTool::from_json));
            }
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// Call a tool. `Err` when the call failed or the tool reported an error.
    pub async fn call_tool(&self, tool: &str, args: Value) -> Result<String, String> {
        let args = if args.is_object() { args } else { json!({}) };
        let result = self
            .request("tools/call", json!({"name": tool, "arguments": args}))
            .await?;
        let text = render_content(&result);
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            Err(text)
        } else {
            Ok(text)
        }
    }
}

async fn read_loop(
    stdout: tokio::process::ChildStdout,
    pending: Pending,
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let id = msg.get("id").cloned();
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            // A request from the server (notifications have no id).
            if let Some(id) = id {
                let reply = if method == "ping" {
                    json!({"jsonrpc": "2.0", "id": id, "result": {}})
                } else {
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not supported by this client"}})
                };
                let mut w = stdin.lock().await;
                let _ = w.write_all(format!("{reply}\n").as_bytes()).await;
                let _ = w.flush().await;
            }
            continue;
        }
        let Some(id) = id.and_then(|v| v.as_u64()) else {
            continue;
        };
        let Some(tx) = pending.lock().unwrap().remove(&id) else {
            continue;
        };
        let result = match msg.get("error") {
            Some(err) => Err(err
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| err.to_string())),
            None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
        };
        let _ = tx.send(result);
    }
    // The server is gone: fail whatever is still waiting.
    for (_, tx) in pending.lock().unwrap().drain() {
        let _ = tx.send(Err("MCP server exited".into()));
    }
}

/// Text of a `tools/call` result.
fn render_content(result: &Value) -> String {
    let mut parts = Vec::new();
    for item in result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        let part = match kind {
            "text" => item
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            "resource" => {
                let r = item.get("resource").cloned().unwrap_or(Value::Null);
                match r.get("text").and_then(Value::as_str) {
                    Some(t) => t.to_string(),
                    None => format!(
                        "[resource {}]",
                        r.get("uri").and_then(Value::as_str).unwrap_or("?")
                    ),
                }
            }
            "resource_link" => format!(
                "[resource {}]",
                item.get("uri").and_then(Value::as_str).unwrap_or("?")
            ),
            other => format!(
                "[{} content omitted{}]",
                if other.is_empty() { "unknown" } else { other },
                item.get("mimeType")
                    .and_then(Value::as_str)
                    .map(|m| format!(": {m}"))
                    .unwrap_or_default()
            ),
        };
        parts.push(part);
    }
    if parts.is_empty()
        && let Some(s) = result.get("structuredContent")
    {
        return s.to_string();
    }
    if parts.is_empty() {
        "(no output)".into()
    } else {
        parts.join("\n")
    }
}

/// A tool as the server describes it.
#[derive(Debug, Clone)]
pub struct RemoteTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only: bool,
}

impl RemoteTool {
    fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            name: v.get("name")?.as_str()?.to_string(),
            description: v
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            input_schema: v.get("inputSchema").cloned().unwrap_or(Value::Null),
            read_only: v
                .pointer("/annotations/readOnlyHint")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    /// Compact argument signature like `{owner, repo, title, body?}`.
    pub fn signature(&self) -> String {
        let Some(props) = self
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
        else {
            return "{}".into();
        };
        let required: Vec<&str> = self
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut names: Vec<String> = props
            .keys()
            .map(|k| {
                if required.contains(&k.as_str()) {
                    k.clone()
                } else {
                    format!("{k}?")
                }
            })
            .collect();
        // Required arguments first.
        names.sort_by_key(|n| n.ends_with('?'));
        if names.len() > 12 {
            names.truncate(12);
            names.push("…".into());
        }
        format!("{{{}}}", names.join(", "))
    }
}

/// A server tool registered in the harness.
pub struct McpTool {
    client: Arc<McpClient>,
    remote: String,
    spec: ToolSpec,
    auto_approve: bool,
}

/// Tool specs hold `&'static str`; MCP tools are loaded once per run, so
/// their few strings are leaked on purpose.
fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn one_line(s: &str, max_chars: usize) -> String {
    let line = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut out: String = line.chars().take(max_chars).collect();
    if line.chars().count() > max_chars {
        out.push('…');
    }
    out
}

impl McpTool {
    pub fn new(client: Arc<McpClient>, tool: &RemoteTool, auto_approve: bool) -> Self {
        let name = format!("{}.{}", client.name(), tool.name);
        let desc = one_line(&tool.description, 160);
        let description = format!(
            "{}{}(MCP server {}{})",
            desc,
            if desc.is_empty() { "" } else { " " },
            client.name(),
            if auto_approve {
                ""
            } else {
                "; user approves first"
            }
        );
        Self {
            spec: ToolSpec {
                name: leak(name),
                args: leak(tool.signature()),
                description: leak(description),
                mutating: !tool.read_only,
            },
            remote: tool.name.clone(),
            client,
            auto_approve,
        }
    }
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        self.spec
    }

    async fn run(&self, args: Value, ctx: &ToolContext) -> Result<String, String> {
        if !self.auto_approve {
            let pretty = serde_json::to_string_pretty(&args).unwrap_or_else(|_| args.to_string());
            ctx.approve(ApprovalRequest {
                kind: ApprovalKind::External,
                tool: self.spec.name.to_string(),
                summary: self.spec.name.to_string(),
                preview: Some(cap_bytes(pretty, 2_000)),
                path: None,
            })
            .await?;
        }
        let out = self.client.call_tool(&self.remote, args).await;
        let cap = |s: String| cap_bytes(s, ctx.limits.max_output_bytes);
        out.map(cap).map_err(cap)
    }
}

/// Start every enabled server and register its tools. Returns one line per
/// server saying what was loaded or why it failed.
pub async fn register_mcp_servers(
    servers: &BTreeMap<String, McpServerConfig>,
    root: &Path,
    registry: &mut ToolRegistry,
) -> Vec<String> {
    let mut report = Vec::new();
    for (name, cfg) in servers {
        if !cfg.enabled {
            continue;
        }
        if !valid_server_name(name) {
            report.push(format!(
                "MCP server `{name}` skipped: use letters, digits, `-` or `_` in its name"
            ));
            continue;
        }
        let started = async {
            let client = McpClient::start(name, cfg, root).await?;
            let tools = client.list_tools().await?;
            Ok::<_, String>((Arc::new(client), tools))
        }
        .await;
        let (client, tools) = match started {
            Ok(x) => x,
            Err(e) => {
                report.push(format!("MCP server `{name}` not started: {e}"));
                continue;
            }
        };
        let total = tools.len();
        let mut added = 0;
        for tool in tools {
            if !cfg.tools.is_empty() && !cfg.tools.contains(&tool.name) {
                continue;
            }
            if added >= MAX_TOOLS_PER_SERVER {
                break;
            }
            let trusted = cfg.auto_approve.iter().any(|t| t == "*" || *t == tool.name);
            let t = McpTool::new(client.clone(), &tool, trusted);
            if registry.get(t.spec.name).is_some() {
                continue;
            }
            registry.register(Arc::new(t));
            added += 1;
        }
        let note = if added < total {
            format!(" (of {total}; list the ones you need under `tools`)")
        } else {
            String::new()
        };
        report.push(format!("MCP server `{name}`: {added} tools{note}"));
    }
    report
}

fn valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// On Windows `npx` and friends are `.cmd` files, which a plain spawn does
/// not find; look the name up on PATH with the usual extensions.
fn resolve_program(command: &str) -> PathBuf {
    let p = PathBuf::from(command);
    if !cfg!(windows) || p.extension().is_some() || p.components().count() > 1 {
        return p;
    }
    let Some(path) = std::env::var_os("PATH") else {
        return p;
    };
    for dir in std::env::split_paths(&path) {
        for ext in ["exe", "cmd", "bat", "com"] {
            let candidate = dir.join(command).with_extension(ext);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_lists_required_first() {
        let t = RemoteTool::from_json(&json!({
            "name": "create_issue",
            "inputSchema": {
                "type": "object",
                "properties": {"body": {}, "title": {}, "repo": {}},
                "required": ["repo", "title"]
            }
        }))
        .unwrap();
        assert_eq!(t.signature(), "{repo, title, body?}");
    }

    #[test]
    fn content_is_rendered_as_text() {
        let r = json!({"content": [
            {"type": "text", "text": "hello"},
            {"type": "image", "mimeType": "image/png", "data": "xx"},
            {"type": "resource", "resource": {"uri": "file:///a", "text": "body"}}
        ]});
        assert_eq!(
            render_content(&r),
            "hello\n[image content omitted: image/png]\nbody"
        );
        assert_eq!(render_content(&json!({})), "(no output)");
    }

    #[test]
    fn debug_hides_env_values() {
        let mut cfg = McpServerConfig::default();
        cfg.env.insert("TOKEN".into(), "secret-value".into());
        let s = format!("{cfg:?}");
        assert!(s.contains("TOKEN") && !s.contains("secret-value"), "{s}");
    }

    #[test]
    fn server_names_are_checked() {
        assert!(valid_server_name("git-hub_2"));
        assert!(!valid_server_name("a.b"));
        assert!(!valid_server_name(""));
    }
}
