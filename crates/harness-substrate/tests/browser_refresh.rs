//! Drives a real Edge/Chrome/Chromium against a fake Copilot web app.
//! Opt-in: set M365_HARNESS_TEST_BROWSER to a browser executable (or to
//! `auto` to find Edge or Chrome). In a container running as root, also set
//! M365_HARNESS_BROWSER_NO_SANDBOX=1.

use std::path::PathBuf;
use std::time::Duration;

use axum::Router;
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use harness_substrate::browser::{BrowserOptions, Captured, fetch_token, find_browser};

fn token(aud: &str) -> String {
    let h = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
    let b = URL_SAFE_NO_PAD.encode(
        serde_json::json!({"oid": "o", "tid": "t", "exp": 4_000_000_000u64, "aud": aud})
            .to_string(),
    );
    format!("{h}.{b}.sig")
}

// Like the web app: asks for a Graph token, then a Substrate token, and
// caches the latter in localStorage so a reload asks for nothing.
const PAGE: &str = r#"<!doctype html><title>fake copilot</title><script>
(async () => {
  if (localStorage.getItem("cached")) return;
  await fetch("/common/oauth2/v2.0/token?for=graph", {method: "POST"});
  await fetch("/common/oauth2/v2.0/token?for=substrate", {method: "POST"});
  localStorage.setItem("cached", "1");
})();
</script>"#;

async fn token_endpoint(
    q: axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let aud = if q.get("for").map(String::as_str) == Some("substrate") {
        "https://substrate.office.com/sydney"
    } else {
        "https://graph.microsoft.com"
    };
    axum::Json(
        serde_json::json!({"token_type": "Bearer", "access_token": token(aud), "expires_in": 3600}),
    )
}

#[tokio::test]
async fn captures_substrate_token_from_real_browser() {
    let Some(setting) = std::env::var_os("M365_HARNESS_TEST_BROWSER") else {
        eprintln!("M365_HARNESS_TEST_BROWSER not set; skipping");
        return;
    };
    let configured = (setting != "auto").then(|| PathBuf::from(setting));
    let exe = find_browser(configured.as_deref()).expect("no Edge or Chrome found");
    let app = Router::new()
        .route("/chat", get(|| async { Html(PAGE) }))
        .route("/common/oauth2/v2.0/token", post(token_endpoint));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let profile = tempfile::tempdir().unwrap();
    let mut opts = BrowserOptions::new(profile.path().join("p"));
    opts.browser = Some(exe);
    // No display in CI or containers.
    opts.headless = true;
    opts.start_url = format!("http://{addr}/chat");
    opts.timeout = Duration::from_secs(20);

    let want = token("https://substrate.office.com/sydney");
    // First run, then again with the cached token: clearing storage makes
    // the page ask again.
    for _ in 0..2 {
        let got = fetch_token(&opts, false).await.expect("token");
        assert_eq!(got, Captured::AccessToken(want.clone()));
    }
    // Without clearing, the page reuses its cache and nothing arrives.
    opts.clear_site_storage = false;
    opts.timeout = Duration::from_secs(5);
    let err = fetch_token(&opts, false).await.unwrap_err();
    assert!(err.to_string().contains("no Copilot token"), "{err}");
}
