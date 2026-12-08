//! MCP client against a fake stdio server. The fake server is this test
//! binary itself, started with `FAKE_MCP_SERVER=1` so that only
//! `fake_server` runs and talks JSON-RPC on stdin/stdout.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use harness_core::{
    Approval, ApprovalKind, ApprovalRequest, Approver, Limits, ToolContext, ToolRegistry,
};
use harness_tools::{McpServerConfig, register_mcp_servers};
use serde_json::{Value, json};

#[test]
fn fake_server() {
    if std::env::var_os("FAKE_MCP_SERVER").is_none() {
        return;
    }
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    // Servers sometimes log to stdout; the client must skip this.
    writeln!(out, "fake server starting").unwrap();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = msg.get("id").cloned() else {
            continue; // notification
        };
        let result = match msg["method"].as_str().unwrap_or("") {
            "initialize" => json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake", "version": "0"}
            }),
            "tools/list" if msg["params"].get("cursor").is_none() => json!({
                "tools": [{
                    "name": "echo",
                    "description": "Echo the text back.\nMore detail.",
                    "inputSchema": {"type": "object", "properties": {"text": {}}, "required": ["text"]}
                }],
                "nextCursor": "p2"
            }),
            "tools/list" => json!({
                "tools": [
                    {"name": "fail", "description": "Always fails", "inputSchema": {"type": "object"}},
                    {"name": "hidden", "inputSchema": {"type": "object"}}
                ]
            }),
            "tools/call" => {
                let name = msg["params"]["name"].as_str().unwrap_or("");
                if name == "echo" {
                    // A server-to-client request first; the client must answer it.
                    writeln!(
                        out,
                        "{}",
                        json!({"jsonrpc": "2.0", "id": "s1", "method": "ping"})
                    )
                    .unwrap();
                    json!({"content": [{"type": "text", "text": format!("echo: {}", msg["params"]["arguments"]["text"].as_str().unwrap_or(""))}]})
                } else {
                    json!({"isError": true, "content": [{"type": "text", "text": "it broke"}]})
                }
            }
            _ => {
                writeln!(
                    out,
                    "{}",
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "nope"}})
                )
                .unwrap();
                out.flush().unwrap();
                continue;
            }
        };
        writeln!(
            out,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "result": result})
        )
        .unwrap();
        out.flush().unwrap();
    }
}

struct Recorder {
    seen: Mutex<Vec<ApprovalRequest>>,
    answer: Approval,
}

#[async_trait]
impl Approver for Recorder {
    async fn approve(&self, request: &ApprovalRequest) -> Approval {
        self.seen.lock().unwrap().push(request.clone());
        self.answer.clone()
    }
}

fn server_config(auto_approve: &[&str]) -> BTreeMap<String, McpServerConfig> {
    let exe = std::env::current_exe().unwrap();
    let mut env = BTreeMap::new();
    env.insert("FAKE_MCP_SERVER".into(), "1".into());
    let cfg = McpServerConfig {
        command: exe.to_string_lossy().into_owned(),
        args: vec![
            "fake_server".into(),
            "--exact".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ],
        env,
        tools: vec!["echo".into(), "fail".into()],
        auto_approve: auto_approve.iter().map(|s| s.to_string()).collect(),
        timeout_secs: 20,
        enabled: true,
    };
    BTreeMap::from([("fake".to_string(), cfg)])
}

fn ctx(approver: Arc<Recorder>) -> ToolContext {
    ToolContext {
        root: std::env::temp_dir(),
        approver,
        limits: Limits::default(),
        journal: Default::default(),
    }
}

#[tokio::test]
async fn lists_and_calls_server_tools_through_approval() {
    let mut registry = ToolRegistry::new();
    let report =
        register_mcp_servers(&server_config(&[]), &std::env::temp_dir(), &mut registry).await;
    assert_eq!(
        report,
        ["MCP server `fake`: 2 tools (of 3; list the ones you need under `tools`)"]
    );
    assert_eq!(registry.names(), ["fake.echo", "fake.fail"]);
    let spec = registry.get("fake.echo").unwrap().spec();
    assert_eq!(spec.args, "{text}");
    assert!(
        spec.description
            .starts_with("Echo the text back. (MCP server fake")
    );

    let approver = Arc::new(Recorder {
        seen: Mutex::default(),
        answer: Approval::Yes,
    });
    let echo = registry.get("fake.echo").unwrap();
    let out = echo
        .run(json!({"text": "hi"}), &ctx(approver.clone()))
        .await
        .unwrap();
    assert_eq!(out, "echo: hi");
    let seen = approver.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].kind, ApprovalKind::External);
    assert_eq!(seen[0].summary, "fake.echo");
    assert!(seen[0].preview.as_deref().unwrap().contains("\"hi\""));

    let err = registry
        .get("fake.fail")
        .unwrap()
        .run(json!({}), &ctx(approver.clone()))
        .await
        .unwrap_err();
    assert_eq!(err, "it broke");

    let declined = Arc::new(Recorder {
        seen: Mutex::default(),
        answer: Approval::No { reason: None },
    });
    let err = echo
        .run(json!({"text": "x"}), &ctx(declined))
        .await
        .unwrap_err();
    assert!(err.contains("declined"), "{err}");
}

#[tokio::test]
async fn trusted_tools_skip_approval() {
    let mut registry = ToolRegistry::new();
    register_mcp_servers(&server_config(&["*"]), &std::env::temp_dir(), &mut registry).await;
    let approver = Arc::new(Recorder {
        seen: Mutex::default(),
        answer: Approval::No { reason: None },
    });
    let out = registry
        .get("fake.echo")
        .unwrap()
        .run(json!({"text": "yo"}), &ctx(approver.clone()))
        .await
        .unwrap();
    assert_eq!(out, "echo: yo");
    assert!(approver.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_missing_server_is_reported_not_fatal() {
    let mut cfg = server_config(&[]);
    cfg.get_mut("fake").unwrap().command = "definitely-not-a-real-program-xyz".into();
    let mut registry = ToolRegistry::new();
    let report = register_mcp_servers(&cfg, &std::env::temp_dir(), &mut registry).await;
    assert!(
        report[0].starts_with("MCP server `fake` not started: cannot start"),
        "{report:?}"
    );
    assert!(registry.names().is_empty());
}
