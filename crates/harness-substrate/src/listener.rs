//! Localhost receiver for tokens pushed by the browser userscript.
//!
//! Bound to 127.0.0.1 only, and every request must carry the pairing key
//! shown by `m365-coding-harness login --listen`.

use std::future::Future;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::creds::Credentials;

pub const PAIRING_HEADER: &str = "x-harness-key";

const ALLOWED_ORIGIN_SUFFIXES: &[&str] = &[".cloud.microsoft", ".office.com", ".microsoft365.com"];

#[derive(Clone)]
pub struct ListenerConfig {
    pub port: u16,
    pub pairing_key: String,
}

#[derive(Deserialize)]
struct TokenPost {
    url: Option<String>,
    token: Option<String>,
}

type OnCreds = Arc<dyn Fn(Credentials) + Send + Sync>;
type OnCapture = Arc<dyn Fn(Value) + Send + Sync>;

/// What to do with what the userscript sends.
#[derive(Clone)]
pub struct ListenerHooks {
    pub on_creds: OnCreds,
    /// A captured chat invocation (user text already removed by the script).
    pub on_capture: OnCapture,
}

impl ListenerHooks {
    pub fn new(
        on_creds: impl Fn(Credentials) + Send + Sync + 'static,
        on_capture: impl Fn(Value) + Send + Sync + 'static,
    ) -> Self {
        Self {
            on_creds: Arc::new(on_creds),
            on_capture: Arc::new(on_capture),
        }
    }

    pub fn creds_only(on_creds: impl Fn(Credentials) + Send + Sync + 'static) -> Self {
        Self::new(on_creds, |_| {})
    }
}

#[derive(Clone)]
struct AppState {
    key: Arc<String>,
    hooks: ListenerHooks,
}

#[derive(Deserialize)]
struct CapturePost {
    invocation: Value,
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) else {
        // Userscript managers send no Origin.
        return true;
    };
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str().is_some_and(|h| {
            ALLOWED_ORIGIN_SUFFIXES
                .iter()
                .any(|s| h.ends_with(s) || h == &s[1..])
        })
}

fn check(state: &AppState, headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    let key = headers
        .get(PAIRING_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !constant_time_eq(key.as_bytes(), state.key.as_bytes()) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"ok": false, "error": "bad pairing key"})),
        ));
    }
    if !origin_allowed(headers) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "origin not allowed"})),
        ));
    }
    Ok(())
}

async fn post_capture(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CapturePost>,
) -> (StatusCode, Json<Value>) {
    if let Err(e) = check(&state, &headers) {
        return e;
    }
    (state.hooks.on_capture)(body.invocation);
    (StatusCode::OK, Json(json!({"ok": true})))
}

async fn post_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TokenPost>,
) -> (StatusCode, Json<Value>) {
    if let Err(e) = check(&state, &headers) {
        return e;
    }
    let Some(input) = body.url.or(body.token) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "send url or token"})),
        );
    };
    match Credentials::from_input(&input) {
        Ok(creds) => {
            let left = creds.seconds_left();
            (state.hooks.on_creds)(creds);
            (
                StatusCode::OK,
                Json(json!({"ok": true, "expires_in": left})),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

pub fn router(pairing_key: String, hooks: ListenerHooks) -> Router {
    Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"ok": true, "app": "m365-coding-harness"})) }),
        )
        .route("/token", post(post_token))
        .route("/capture", post(post_capture))
        .with_state(AppState {
            key: Arc::new(pairing_key),
            hooks,
        })
}

/// Serve until `shutdown` resolves. Fails fast if the port is taken.
pub async fn serve_token_listener<F>(
    config: ListenerConfig,
    hooks: ListenerHooks,
    shutdown: F,
) -> std::io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", config.port)).await?;
    axum::serve(listener, router(config.pairing_key, hooks))
        .with_graceful_shutdown(shutdown)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwt::fake_token;
    use std::sync::Mutex;

    async fn post(port: u16, key: &str, origin: Option<&str>, body: Value) -> (u16, Value) {
        post_to(port, "/token", key, origin, body).await
    }

    async fn post_to(
        port: u16,
        path: &str,
        key: &str,
        origin: Option<&str>,
        body: Value,
    ) -> (u16, Value) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let body = body.to_string();
        let mut req = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n{PAIRING_HEADER}: {key}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        if let Some(o) = origin {
            req.push_str(&format!("Origin: {o}\r\n"));
        }
        req.push_str("\r\n");
        req.push_str(&body);
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        let status: u16 = resp[9..12].parse().unwrap();
        let json = resp.split("\r\n\r\n").nth(1).unwrap_or("{}");
        (status, serde_json::from_str(json).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn accepts_only_paired_and_allowed_origins() {
        let got: Arc<Mutex<Vec<Credentials>>> = Arc::default();
        let sink = got.clone();
        let captured: Arc<Mutex<Vec<Value>>> = Arc::default();
        let cap_sink = captured.clone();
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve_token_listener(
            ListenerConfig {
                port,
                pairing_key: "k1".into(),
            },
            ListenerHooks::new(
                move |c| sink.lock().unwrap().push(c),
                move |v| cap_sink.lock().unwrap().push(v),
            ),
            async move {
                let _ = rx.await;
            },
        ));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let token = fake_token("o", "t", crate::creds::now_secs() + 600);
        let url =
            format!("wss://substrate.office.com/m365Copilot/Chathub/o@t?access_token={token}");

        let (s, _) = post(port, "wrong", None, json!({"url": url})).await;
        assert_eq!(s, 401);
        let (s, _) = post(
            port,
            "k1",
            Some("https://evil.example"),
            json!({"url": url}),
        )
        .await;
        assert_eq!(s, 403);
        let (s, body) = post(
            port,
            "k1",
            Some("https://m365.cloud.microsoft"),
            json!({"url": url}),
        )
        .await;
        assert_eq!(s, 200, "{body}");
        assert_eq!(got.lock().unwrap().len(), 1);

        let inv = json!({"type": 4, "target": "chat", "arguments": [{"source": "officeweb"}]});
        let (s, _) = post_to(port, "/capture", "wrong", None, json!({"invocation": inv})).await;
        assert_eq!(s, 401);
        let (s, _) = post_to(port, "/capture", "k1", None, json!({"invocation": inv})).await;
        assert_eq!(s, 200);
        assert_eq!(captured.lock().unwrap().len(), 1);

        let _ = tx.send(());
        server.await.unwrap().unwrap();
    }
}
