//! Offline stand-in for the Copilot ChatHub, for trying the harness without
//! a token: `cargo run -p harness-substrate --example fake_hub`, then paste
//! the printed URL into `m365-coding-harness login`.
//!
//! It answers the first turn with a `list_dir` tool call and any turn that
//! carries tool results with a short final answer.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::{SinkExt, StreamExt};
use harness_substrate::signalr;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

#[tokio::main]
async fn main() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let exp = harness_substrate::creds::now_secs() + 12 * 3600;
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
    let body = URL_SAFE_NO_PAD.encode(
        json!({"oid": "fake", "tid": "fake", "upn": "fake@example.com", "exp": exp}).to_string(),
    );
    println!("Fake hub listening. Log in with:");
    println!(
        "  echo 'ws://127.0.0.1:{port}/m365Copilot/Chathub/fake@fake?access_token={header}.{body}.x' | m365-coding-harness login"
    );
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        tokio::spawn(async move {
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            let mut buf = String::new();
            let mut frames = Vec::new();
            while frames.len() < 2 {
                let Some(Ok(m)) = ws.next().await else { return };
                buf.push_str(m.to_text().unwrap_or(""));
                frames.extend(signalr::take_frames(&mut buf));
            }
            let inv: Value = serde_json::from_str(&frames[1]).unwrap_or(Value::Null);
            let text = inv
                .pointer("/arguments/0/message/text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let current = text.rsplit("### Current message").next().unwrap_or("");
            let reply = if current.contains("<tool_result") {
                "Looked at the top level of the repo. This is the fake hub, so that's all for now."
                    .to_string()
            } else {
                "Let me look around.\n```tool_call\n{\"tool\": \"list_dir\", \"args\": {\"depth\": 1}}\n```".to_string()
            };
            let send = |s: String| Message::text(s);
            let _ = ws.send(send(format!("{{}}{}", signalr::RS))).await;
            let mut sofar = String::new();
            for word in reply.split_inclusive(' ') {
                sofar.push_str(word);
                let upd = json!({"type": 1, "target": "update", "arguments": [{"messages": [{"author": "bot", "text": sofar}]}]});
                let _ = ws.send(send(signalr::frame(&upd))).await;
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
            let item = json!({"type": 2, "invocationId": "0", "item": {"messages": [{"author": "bot", "text": reply}], "result": {"value": "Success"}}});
            let _ = ws.send(send(signalr::frame(&item))).await;
            let _ = ws
                .send(send(signalr::frame(
                    &json!({"type": 3, "invocationId": "0"}),
                )))
                .await;
        });
    }
}
