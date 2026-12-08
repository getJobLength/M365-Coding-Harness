//! ChatBackend over the Substrate ChatHub WebSocket.
//!
//! Each turn opens a fresh socket, sends the whole (budgeted) conversation as
//! one flattened message, and streams the bot's text back. The invocation
//! format follows what public reverse-engineering of the Copilot/Sydney chat
//! hub describes; it is unverified for your tenant until the spike captures
//! real frames (`--trace-frames`). Everything tenant-specific is overridable
//! in config.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use harness_core::backend::DeltaSink;
use harness_core::{BackendError, ChatBackend, ChatRequest, ChatRole};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::AsyncWriteExt;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::creds::Credentials;
use crate::signalr::{self, kind};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SubstrateOptions {
    pub source: String,
    pub locale: String,
    pub origin: String,
    pub options_sets: Vec<String>,
    /// Merged into the invocation's first argument; use to match captured frames.
    pub extra_arguments: Map<String, Value>,
    pub connect_timeout_secs: u64,
    /// Max silence between frames before giving up.
    pub idle_timeout_secs: u64,
}

impl Default for SubstrateOptions {
    fn default() -> Self {
        Self {
            source: "officeweb".into(),
            locale: "en-us".into(),
            origin: "https://m365.cloud.microsoft".into(),
            options_sets: Vec::new(),
            extra_arguments: Map::new(),
            connect_timeout_secs: 20,
            idle_timeout_secs: 120,
        }
    }
}

pub type SharedCreds = Arc<RwLock<Option<Credentials>>>;

/// Fields merged into every chat invocation to pick a model; empty = Copilot's default.
pub type SharedModelPatch = Arc<RwLock<Map<String, Value>>>;
/// A captured web-app request whose fields the harness reuses.
pub type SharedTemplate = Arc<RwLock<Option<Map<String, Value>>>>;

pub struct SubstrateBackend {
    creds: SharedCreds,
    options: SubstrateOptions,
    trace_path: Option<PathBuf>,
    model_patch: SharedModelPatch,
    template: SharedTemplate,
}

/// rustls needs a process-wide crypto provider before the first TLS
/// connection; without one it panics on the first wss:// connect.
pub fn install_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

impl SubstrateBackend {
    pub fn new(creds: SharedCreds, options: SubstrateOptions) -> Self {
        install_crypto_provider();
        Self {
            creds,
            options,
            trace_path: None,
            model_patch: Arc::default(),
            template: Arc::default(),
        }
    }

    /// Share a model patch that the UI can switch between turns.
    pub fn with_model_patch(mut self, patch: SharedModelPatch) -> Self {
        self.model_patch = patch;
        self
    }

    /// Base requests on a captured web-app request.
    pub fn with_template(mut self, template: SharedTemplate) -> Self {
        self.template = template;
        self
    }

    /// Append every frame (never the URL or token) to this file.
    pub fn with_trace(mut self, path: Option<PathBuf>) -> Self {
        self.trace_path = path;
        self
    }

    fn invocation(&self, text: &str, conversation_id: &str) -> Value {
        let request_id = uuid::Uuid::new_v4().to_string();
        if let Some(template) = self.template.read().unwrap().clone() {
            let mut map = template;
            map.insert("isStartOfSession".into(), json!(true));
            map.insert("requestId".into(), json!(request_id));
            map.insert("traceId".into(), json!(request_id.replace('-', "")));
            map.insert("conversationId".into(), json!(conversation_id));
            let mut message = match map.remove("message") {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            };
            message.insert("author".into(), json!("user"));
            message.insert("requestId".into(), json!(request_id));
            message.insert("text".into(), json!(text));
            message
                .entry("messageType")
                .or_insert_with(|| json!("Chat"));
            message
                .entry("locale")
                .or_insert_with(|| json!(self.options.locale));
            message.insert(
                "timestamp".into(),
                json!(utc_timestamp(crate::creds::now_secs())),
            );
            map.insert("message".into(), Value::Object(message));
            for (k, v) in &self.options.extra_arguments {
                map.insert(k.clone(), v.clone());
            }
            crate::models::deep_merge(&mut map, &self.model_patch.read().unwrap());
            return json!({"arguments": [Value::Object(map)], "invocationId": "0", "target": "chat", "type": 4});
        }
        let mut arg = json!({
            "source": self.options.source,
            "optionsSets": self.options.options_sets,
            "allowedMessageTypes": ["Chat"],
            "isStartOfSession": true,
            "requestId": request_id,
            "traceId": request_id.replace('-', ""),
            "conversationId": conversation_id,
            "message": {
                "author": "user",
                "inputMethod": "Keyboard",
                "messageType": "Chat",
                "locale": self.options.locale,
                "requestId": request_id,
                "text": text,
            },
        });
        if let Value::Object(map) = &mut arg {
            for (k, v) in &self.options.extra_arguments {
                map.insert(k.clone(), v.clone());
            }
            crate::models::deep_merge(map, &self.model_patch.read().unwrap());
        }
        json!({"arguments": [arg], "invocationId": "0", "target": "chat", "type": 4})
    }

    async fn trace(&self, dir: &str, frame: &str) {
        let Some(path) = &self.trace_path else { return };
        if let Ok(mut f) = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await
        {
            let line = format!("{} {dir} {frame}\n", crate::creds::now_secs());
            let _ = f.write_all(line.as_bytes()).await;
        }
    }
}

/// Flatten a request into one message, as the web chat only takes one.
pub fn flatten_request(req: &ChatRequest) -> String {
    let mut s = String::new();
    s.push_str(req.system.trim_end());
    s.push_str("\n\n");
    let (last, history) = match req.messages.split_last() {
        Some((last, history)) => (Some(last), history),
        None => (None, &[][..]),
    };
    if !history.is_empty() {
        s.push_str("### Conversation so far\n");
        for m in history {
            let who = match m.role {
                ChatRole::User => "[user]",
                ChatRole::Assistant => "[assistant]",
            };
            s.push_str(who);
            s.push('\n');
            s.push_str(m.content.trim_end());
            s.push_str("\n\n");
        }
    }
    if let Some(last) = last {
        s.push_str("### Current message\n");
        s.push_str(last.content.trim_end());
        s.push('\n');
    }
    s
}

/// Latest bot chat text in a `messages` array.
fn bot_text(messages: &Value) -> Option<String> {
    let arr = messages.as_array()?;
    arr.iter()
        .rev()
        .filter(|m| m.get("author").and_then(Value::as_str) == Some("bot"))
        .filter(|m| {
            m.get("messageType")
                .and_then(Value::as_str)
                .is_none_or(|t| t == "Chat")
        })
        .find_map(|m| {
            if let Some(t) = m.get("text").and_then(Value::as_str)
                && !t.is_empty()
            {
                return Some(t.to_string());
            }
            // Fallback: text blocks of the first adaptive card.
            let body = m.pointer("/adaptiveCards/0/body")?.as_array()?;
            let joined: Vec<&str> = body
                .iter()
                .filter_map(|b| b.get("text")?.as_str())
                .collect();
            (!joined.is_empty()).then(|| joined.join("\n"))
        })
}

fn shorten_json(v: &Value, max: usize) -> String {
    let s = v.to_string();
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// RFC 3339 UTC time, e.g. 2026-12-08T15:42:38Z.
fn utc_timestamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Days to civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn map_result_error(result: &Value) -> Option<BackendError> {
    let value = result.get("value").and_then(Value::as_str)?;
    if value.eq_ignore_ascii_case("Success") {
        return None;
    }
    let msg = match result.get("message").and_then(Value::as_str) {
        Some(m) if !m.trim().is_empty() => m.to_string(),
        // Say what came back rather than nothing.
        _ => shorten_json(result, 400),
    };
    let lower = value.to_ascii_lowercase();
    Some(if lower.contains("throttl") || lower.contains("limit") {
        BackendError::RateLimited(msg)
    } else if lower.contains("unauthor") || lower.contains("forbidden") || lower.contains("token") {
        BackendError::Auth(msg)
    } else if lower.contains("toolong") || lower.contains("too long") || lower.contains("length") {
        BackendError::TooLarge(msg)
    } else {
        BackendError::Protocol(format!("{value}: {msg}"))
    })
}

fn map_connect_error(e: WsError) -> BackendError {
    match e {
        WsError::Http(resp) => {
            let status = resp.status().as_u16();
            match status {
                401 | 403 => BackendError::Auth(format!(
                    "Substrate refused the token (HTTP {status}); capture a fresh one"
                )),
                429 => BackendError::RateLimited("HTTP 429".into()),
                _ => BackendError::Transport(format!("HTTP {status} on connect")),
            }
        }
        other => BackendError::Transport(other.to_string()),
    }
}

#[async_trait]
impl ChatBackend for SubstrateBackend {
    fn name(&self) -> &str {
        "m365-substrate"
    }

    async fn complete(
        &self,
        request: &ChatRequest,
        on_delta: DeltaSink<'_>,
    ) -> Result<String, BackendError> {
        let creds = self.creds.read().unwrap().clone().ok_or_else(|| {
            BackendError::Auth("not logged in; run `m365-coding-harness login`".into())
        })?;
        if creds.is_expired() {
            return Err(BackendError::Auth(
                "the Copilot token has expired; run `m365-coding-harness login --browser` once so the harness can refresh it itself, or run `m365-coding-harness login` again".into(),
            ));
        }

        // Each turn is a new conversation; the URL and the invocation must
        // name the same one.
        let conversation_id = uuid::Uuid::new_v4().to_string();
        let url = creds
            .connection_url(&conversation_id)
            .map_err(|e| BackendError::Protocol(e.to_string()))?;
        let mut ws_request = url
            .as_str()
            .into_client_request()
            .map_err(|e| BackendError::Protocol(e.to_string()))?;
        if let Ok(origin) = HeaderValue::from_str(&self.options.origin) {
            ws_request.headers_mut().insert("Origin", origin);
        }

        install_crypto_provider();
        let connect = tokio_tungstenite::connect_async(ws_request);
        let (mut ws, _resp) = tokio::time::timeout(
            Duration::from_secs(self.options.connect_timeout_secs),
            connect,
        )
        .await
        .map_err(|_| BackendError::Transport("connect timed out".into()))?
        .map_err(map_connect_error)?;

        let send = |s: String| Message::text(s);
        ws.send(send(signalr::handshake()))
            .await
            .map_err(|e| BackendError::Transport(e.to_string()))?;
        let invocation =
            signalr::frame(&self.invocation(&flatten_request(request), &conversation_id));
        self.trace(">>", invocation.trim_end_matches(signalr::RS))
            .await;
        ws.send(send(invocation))
            .await
            .map_err(|e| BackendError::Transport(e.to_string()))?;

        let idle = Duration::from_secs(self.options.idle_timeout_secs);
        let mut buf = String::new();
        let mut emitted = String::new();
        let mut final_text: Option<String> = None;

        'outer: loop {
            let msg = match tokio::time::timeout(idle, ws.next()).await {
                Err(_) => {
                    return Err(BackendError::Transport(
                        "no data from Substrate (idle timeout)".into(),
                    ));
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => return Err(BackendError::Transport(e.to_string())),
                Ok(Some(Ok(m))) => m,
            };
            match msg {
                Message::Text(t) => buf.push_str(t.as_str()),
                Message::Binary(b) => buf.push_str(&String::from_utf8_lossy(&b)),
                Message::Close(_) => break,
                _ => continue,
            }
            for raw in signalr::take_frames(&mut buf) {
                self.trace("<<", &raw).await;
                let Ok(v) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                match v.get("type").and_then(Value::as_u64) {
                    Some(kind::INVOCATION) => {
                        if v.get("target").and_then(Value::as_str) != Some("update") {
                            continue;
                        }
                        let Some(text) = v.pointer("/arguments/0/messages").and_then(bot_text)
                        else {
                            continue;
                        };
                        if let Some(rest) = text.strip_prefix(emitted.as_str())
                            && !rest.is_empty()
                        {
                            on_delta(rest);
                            emitted = text;
                        }
                    }
                    Some(kind::STREAM_ITEM) => {
                        let item = v.get("item").cloned().unwrap_or(Value::Null);
                        if let Some(err) = item.get("result").and_then(map_result_error) {
                            return Err(err);
                        }
                        if let Some(text) = item.get("messages").and_then(bot_text) {
                            final_text = Some(text);
                        }
                    }
                    Some(kind::COMPLETION) => {
                        if let Some(err) = v.get("error").and_then(Value::as_str) {
                            return Err(BackendError::Protocol(err.to_string()));
                        }
                        break 'outer;
                    }
                    Some(kind::PING) => {
                        let _ = ws.send(send(signalr::frame(&json!({"type": 6})))).await;
                    }
                    Some(kind::CLOSE) => {
                        if let Some(err) = v.get("error").and_then(Value::as_str) {
                            return Err(BackendError::Protocol(err.to_string()));
                        }
                        break 'outer;
                    }
                    _ => {}
                }
            }
        }
        let _ = ws.close(None).await;

        let text = final_text.unwrap_or_else(|| emitted.clone());
        if text.trim().is_empty() {
            return Err(BackendError::Protocol(
                "Substrate returned no text; run with --trace-frames to inspect".into(),
            ));
        }
        if let Some(rest) = text.strip_prefix(emitted.as_str())
            && !rest.is_empty()
        {
            on_delta(rest);
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwt::fake_token;
    use harness_core::ChatMessage;
    use tokio::net::TcpListener;

    fn req() -> ChatRequest {
        ChatRequest {
            system: "SYS".into(),
            messages: vec![
                ChatMessage {
                    role: ChatRole::User,
                    content: "hi".into(),
                },
                ChatMessage {
                    role: ChatRole::Assistant,
                    content: "hello".into(),
                },
                ChatMessage {
                    role: ChatRole::User,
                    content: "fix bug".into(),
                },
            ],
        }
    }

    #[test]
    fn flattens_history_and_current_message() {
        let s = flatten_request(&req());
        assert!(s.starts_with("SYS\n\n### Conversation so far\n[user]\nhi\n\n[assistant]\nhello"));
        assert!(s.ends_with("### Current message\nfix bug\n"));
    }

    #[test]
    fn picks_last_bot_chat_message() {
        let msgs = json!([
            {"author": "user", "text": "q"},
            {"author": "bot", "messageType": "InternalSearchQuery", "text": "searching"},
            {"author": "bot", "text": "answer"}
        ]);
        assert_eq!(bot_text(&msgs).as_deref(), Some("answer"));
    }

    /// Fake ChatHub: checks the handshake and invocation, streams two
    /// updates, a final item and a completion.
    async fn fake_hub(listener: TcpListener, final_value: &'static str) -> Value {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut buf = String::new();
        let mut frames = Vec::new();
        while frames.len() < 2 {
            let m = ws.next().await.unwrap().unwrap();
            buf.push_str(m.to_text().unwrap());
            frames.extend(signalr::take_frames(&mut buf));
        }
        assert_eq!(frames[0], r#"{"protocol":"json","version":1}"#);
        let invocation: Value = serde_json::from_str(&frames[1]).unwrap();
        let rs = signalr::RS;
        let send = |s: String| Message::text(s);
        ws.send(send(format!("{{}}{rs}"))).await.unwrap();
        for text in ["Hel", "Hello wor"] {
            let upd = json!({"type": 1, "target": "update", "arguments": [{"messages": [{"author": "bot", "text": text}]}]});
            ws.send(send(signalr::frame(&upd))).await.unwrap();
        }
        let item = json!({"type": 2, "invocationId": "0", "item": {
            "messages": [{"author": "user", "text": "x"}, {"author": "bot", "text": "Hello world"}],
            "result": {"value": final_value, "message": "slow down"}
        }});
        ws.send(send(signalr::frame(&item))).await.unwrap();
        ws.send(send(signalr::frame(
            &json!({"type": 3, "invocationId": "0"}),
        )))
        .await
        .unwrap();
        invocation
    }

    async fn backend_for(listener: &TcpListener) -> SubstrateBackend {
        let port = listener.local_addr().unwrap().port();
        let token = fake_token("o", "t", crate::creds::now_secs() + 3600);
        let creds = Credentials::from_input(&format!(
            "ws://127.0.0.1:{port}/m365Copilot/Chathub/o@t?access_token={token}"
        ))
        .unwrap();
        SubstrateBackend::new(
            Arc::new(RwLock::new(Some(creds))),
            SubstrateOptions::default(),
        )
    }

    #[tokio::test]
    async fn streams_reply_from_fake_hub() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = backend_for(&listener).await;
        let hub = tokio::spawn(fake_hub(listener, "Success"));
        let mut deltas = Vec::new();
        let mut sink = |d: &str| deltas.push(d.to_string());
        let out = backend.complete(&req(), &mut sink).await.unwrap();
        assert_eq!(out, "Hello world");
        assert_eq!(deltas, vec!["Hel", "lo wor", "ld"]);
        let invocation = hub.await.unwrap();
        assert_eq!(invocation["target"], "chat");
        assert!(
            invocation["arguments"][0]["message"]["text"]
                .as_str()
                .unwrap()
                .contains("fix bug")
        );
    }

    #[tokio::test]
    async fn applies_model_patch() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let patch: SharedModelPatch = Arc::default();
        let backend = backend_for(&listener).await.with_model_patch(patch.clone());
        patch
            .write()
            .unwrap()
            .insert("gptId".into(), json!("think-deeper"));
        let hub = tokio::spawn(fake_hub(listener, "Success"));
        let mut sink = |_: &str| {};
        backend.complete(&req(), &mut sink).await.unwrap();
        let invocation = hub.await.unwrap();
        assert_eq!(invocation["arguments"][0]["gptId"], "think-deeper");
        assert_eq!(invocation["arguments"][0]["source"], "officeweb");
    }

    #[test]
    fn timestamp_format() {
        assert_eq!(utc_timestamp(1_796_744_558), "2026-12-08T15:42:38Z");
        assert_eq!(utc_timestamp(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn empty_error_message_shows_the_result() {
        let e = map_result_error(
            &json!({"value": "InvalidRequest", "message": "", "serviceVersion": "1.0"}),
        )
        .unwrap();
        assert!(e.to_string().contains("serviceVersion"), "{e}");
    }

    #[tokio::test]
    async fn template_is_the_base_of_each_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let template: SharedTemplate = Arc::new(RwLock::new(Some(
            serde_json::from_value(json!({
                "source": "officeweb", "scenario": "OfficeWebIncludedCopilot",
                "optionsSets": ["enterprise_flux"],
                "message": {"messageType": "Chat", "inputMethod": "Keyboard", "locale": "nl-nl"}
            }))
            .unwrap(),
        )));
        let patch: SharedModelPatch = Arc::default();
        patch.write().unwrap().insert("gptId".into(), json!("deep"));
        let backend = backend_for(&listener)
            .await
            .with_template(template)
            .with_model_patch(patch);
        let inv = backend.invocation("hello", "conv-1");
        let a = &inv["arguments"][0];
        assert_eq!(a["scenario"], "OfficeWebIncludedCopilot");
        assert_eq!(a["optionsSets"], json!(["enterprise_flux"]));
        assert_eq!(a["gptId"], "deep");
        assert_eq!(a["message"]["text"], "hello");
        assert_eq!(a["message"]["locale"], "nl-nl");
        assert_eq!(a["message"]["author"], "user");
        assert_eq!(a["isStartOfSession"], true);
        assert_eq!(a["conversationId"], "conv-1");
    }

    #[tokio::test]
    async fn maps_throttling() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = backend_for(&listener).await;
        let _hub = tokio::spawn(fake_hub(listener, "Throttled"));
        let mut sink = |_: &str| {};
        let err = backend.complete(&req(), &mut sink).await.unwrap_err();
        assert!(matches!(err, BackendError::RateLimited(_)), "{err}");
    }

    /// A wss:// connect must reach the TLS handshake without rustls panicking
    /// for lack of a crypto provider.
    #[tokio::test]
    async fn tls_connect_fails_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                drop(sock);
            }
        });
        let token = fake_token("o", "t", crate::creds::now_secs() + 3600);
        let creds = Credentials::from_input(&format!(
            "wss://localhost:{port}/m365Copilot/Chathub/o@t?access_token={token}"
        ))
        .unwrap();
        let backend = SubstrateBackend::new(
            Arc::new(RwLock::new(Some(creds))),
            SubstrateOptions::default(),
        );
        let mut sink = |_: &str| {};
        let err = backend.complete(&req(), &mut sink).await.unwrap_err();
        assert!(matches!(err, BackendError::Transport(_)), "{err}");
    }

    #[tokio::test]
    async fn expired_token_is_auth_error() {
        let token = fake_token("o", "t", 1);
        let creds = Credentials::from_input(&token).unwrap();
        let backend = SubstrateBackend::new(
            Arc::new(RwLock::new(Some(creds))),
            SubstrateOptions::default(),
        );
        let mut sink = |_: &str| {};
        let err = backend.complete(&req(), &mut sink).await.unwrap_err();
        assert!(matches!(err, BackendError::Auth(_)));
    }
}
