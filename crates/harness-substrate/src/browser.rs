//! Keep the Copilot token fresh with a browser the harness drives itself.
//!
//! `login --browser` starts Edge or Chrome with a profile of its own and lets
//! you sign in once. Later refreshes start the same profile in a window placed
//! off screen (or headless, where the tenant allows it), open the
//! Copilot web app and read the access token from the web app's own sign-in
//! traffic over the Chrome DevTools Protocol (CDP): the response of the
//! `/oauth2/v2.0/token` request whose token is meant for Substrate, or the
//! chathub WebSocket URL if the page opens one. Microsoft's sign-in cookies in
//! that profile ("Stay signed in") are what make the silent refresh work.
//!
//! Nothing here logs a token. The browser is closed (and killed if needed)
//! when a refresh ends.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use url::Url;

use crate::creds::{CredError, Credentials};
use crate::jwt::decode_claims;

pub const DEFAULT_START_URL: &str = "https://m365.cloud.microsoft/chat";

#[derive(Debug, Clone)]
pub struct BrowserOptions {
    /// Edge or Chrome executable; found automatically when `None`.
    pub browser: Option<PathBuf>,
    /// The harness's own browser profile (`--user-data-dir`).
    pub profile_dir: PathBuf,
    pub start_url: String,
    /// Refresh with a headless browser instead of a window placed off screen.
    /// Some tenants send headless browsers back to sign-in; a failed headless
    /// refresh is retried off screen. Interactive sign-in always shows a window.
    pub headless: bool,
    /// How long to wait for a token.
    pub timeout: Duration,
    /// Clear the start page's local and session storage first, so the web app
    /// asks for a new token instead of reusing its cached one. Sign-in cookies
    /// are kept.
    pub clear_site_storage: bool,
    /// A token response is taken from a URL containing this.
    pub token_url_contains: String,
    /// ...when its token's audience (or the response's scope) contains this.
    pub audience_contains: String,
}

impl BrowserOptions {
    pub fn new(profile_dir: PathBuf) -> Self {
        Self {
            browser: None,
            profile_dir,
            start_url: DEFAULT_START_URL.into(),
            headless: false,
            timeout: Duration::from_secs(90),
            clear_site_storage: true,
            token_url_contains: "/oauth2/v2.0/token".into(),
            audience_contains: "substrate.office.com/sydney".into(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BrowserError {
    #[error(
        "no Edge or Chrome found; set `browser.path` in the config to your browser's executable"
    )]
    NoBrowser,
    #[error("cannot start the browser: {0}")]
    Launch(String),
    #[error("browser control failed: {0}")]
    Cdp(String),
    #[error("Microsoft wants you to sign in again; run `m365-coding-harness login --browser`")]
    SignInNeeded,
    #[error("no Copilot token arrived within {0} s")]
    Timeout(u64),
}

/// What the browser gave us.
#[derive(Clone, PartialEq)]
pub enum Captured {
    /// A full chathub WebSocket URL, token included.
    ChathubUrl(String),
    /// A bare access token for Substrate.
    AccessToken(String),
}

impl std::fmt::Debug for Captured {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Captured::ChathubUrl(_) => "ChathubUrl(<redacted>)",
            Captured::AccessToken(_) => "AccessToken(<redacted>)",
        })
    }
}

impl Captured {
    /// Credentials from the capture. A bare token keeps the endpoint of the
    /// previous login (same user and tenant), so query settings the web app
    /// put in its chathub URL survive a refresh.
    pub fn into_credentials(
        self,
        previous: Option<&Credentials>,
    ) -> Result<Credentials, CredError> {
        match self {
            Captured::ChathubUrl(url) => Credentials::from_input(&url),
            Captured::AccessToken(token) => {
                let fresh = Credentials::from_input(&token)?;
                Ok(match previous {
                    Some(p) if p.oid == fresh.oid && p.tid == fresh.tid => Credentials {
                        endpoint: p.endpoint.clone(),
                        ..fresh
                    },
                    _ => fresh,
                })
            }
        }
    }
}

/// Edge first (every Windows PC has it), then Chrome, then Chromium.
pub fn find_browser(configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = configured {
        return Some(p.to_path_buf());
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        for var in ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"] {
            if let Some(base) = std::env::var_os(var) {
                let base = PathBuf::from(base);
                candidates.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
                candidates.push(base.join(r"Google\Chrome\Application\chrome.exe"));
            }
        }
    } else if cfg!(target_os = "macos") {
        for app in [
            "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "Google Chrome.app/Contents/MacOS/Google Chrome",
            "Chromium.app/Contents/MacOS/Chromium",
        ] {
            candidates.push(Path::new("/Applications").join(app));
            if let Some(home) = std::env::var_os("HOME") {
                candidates.push(PathBuf::from(home).join("Applications").join(app));
            }
        }
    } else {
        let path = std::env::var_os("PATH").unwrap_or_default();
        for name in [
            "microsoft-edge",
            "microsoft-edge-stable",
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
        ] {
            for dir in std::env::split_paths(&path) {
                candidates.push(dir.join(name));
            }
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Whether `login --browser` has been run (the profile exists).
pub fn profile_exists(profile_dir: &Path) -> bool {
    profile_dir.join("Local State").is_file() || profile_dir.join("Default").is_dir()
}

/// Start the browser, open the Copilot web app and wait for a token.
/// `interactive` shows a window and waits for you to sign in.
pub async fn fetch_token(
    opts: &BrowserOptions,
    interactive: bool,
) -> Result<Captured, BrowserError> {
    let exe = find_browser(opts.browser.as_deref()).ok_or(BrowserError::NoBrowser)?;
    let mode = if interactive {
        Mode::Visible
    } else if opts.headless {
        Mode::Headless
    } else {
        Mode::OffScreen
    };
    let result = attempt(&exe, opts, mode, interactive).await;
    if mode == Mode::Headless && matches!(result, Err(BrowserError::SignInNeeded)) {
        tracing::info!("headless refresh was sent to sign-in; retrying off screen");
        return attempt(&exe, opts, Mode::OffScreen, false).await;
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Visible,
    /// A normal window, placed where you cannot see it.
    OffScreen,
    Headless,
}

async fn attempt(
    exe: &Path,
    opts: &BrowserOptions,
    mode: Mode,
    interactive: bool,
) -> Result<Captured, BrowserError> {
    let mut browser = launch(exe, &opts.profile_dir, mode).await?;
    let result = drive(&mut browser.cdp, opts, mode == Mode::Headless, interactive).await;
    browser.close().await;
    result
}

struct Browser {
    child: Child,
    cdp: Cdp,
}

impl Browser {
    async fn close(mut self) {
        let _ = self.cdp.call("Browser.close", json!({}), None).await;
        if tokio::time::timeout(Duration::from_secs(5), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }
}

async fn launch(exe: &Path, profile: &Path, mode: Mode) -> Result<Browser, BrowserError> {
    std::fs::create_dir_all(profile)
        .map_err(|e| BrowserError::Launch(format!("{}: {e}", profile.display())))?;
    let port_file = profile.join("DevToolsActivePort");
    let _ = std::fs::remove_file(&port_file);

    let mut cmd = Command::new(exe);
    cmd.arg(format!("--user-data-dir={}", profile.display()))
        .arg("--remote-debugging-port=0")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-features=Translate,msEdgeSidebarV2")
        .arg("--window-size=1200,900");
    match mode {
        Mode::Headless => {
            cmd.arg("--headless=new");
        }
        Mode::OffScreen => {
            // Not minimised: a minimised window may throttle the page.
            cmd.arg("--window-position=-32000,-32000")
                .arg("--disable-background-timer-throttling")
                .arg("--disable-renderer-backgrounding")
                .arg("--disable-backgrounding-occluded-windows");
        }
        Mode::Visible => {
            // Edge remembers the last window position, which may be the
            // off-screen one from a refresh.
            cmd.arg("--window-position=80,60");
        }
    }
    if std::env::var_os("M365_HARNESS_BROWSER_NO_SANDBOX").is_some() {
        // For containers that run as root; never needed on a desktop.
        cmd.arg("--no-sandbox");
    }
    cmd.arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| BrowserError::Launch(format!("{}: {e}", exe.display())))?;

    // The browser writes its port and browser target path once it listens.
    let deadline = Instant::now() + Duration::from_secs(20);
    let ws_url = loop {
        if let Ok(text) = std::fs::read_to_string(&port_file) {
            let mut lines = text.lines();
            if let (Some(port), Some(path)) = (lines.next(), lines.next()) {
                break format!("ws://127.0.0.1:{}{}", port.trim(), path.trim());
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(BrowserError::Launch(format!(
                "the browser exited ({status}). Is the harness browser window already open? Close it and try again."
            )));
        }
        if Instant::now() > deadline {
            let _ = child.kill().await;
            return Err(BrowserError::Launch(
                "the browser did not open its DevTools port within 20 s".into(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let (ws, _) = tokio_tungstenite::connect_async(ws_url.as_str())
        .await
        .map_err(|e| BrowserError::Cdp(e.to_string()))?;
    Ok(Browser {
        child,
        cdp: Cdp {
            ws,
            next_id: 0,
            events: VecDeque::new(),
        },
    })
}

async fn drive(
    cdp: &mut Cdp,
    opts: &BrowserOptions,
    headless: bool,
    interactive: bool,
) -> Result<Captured, BrowserError> {
    let targets = cdp.call("Target.getTargets", json!({}), None).await?;
    let page = targets["targetInfos"]
        .as_array()
        .and_then(|t| t.iter().find(|t| t["type"] == "page"))
        .and_then(|t| t["targetId"].as_str())
        .map(str::to_string);
    let target_id = match page {
        Some(id) => id,
        None => cdp
            .call("Target.createTarget", json!({"url": "about:blank"}), None)
            .await?["targetId"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    };
    let attached = cdp
        .call(
            "Target.attachToTarget",
            json!({"targetId": target_id, "flatten": true}),
            None,
        )
        .await?;
    let session = attached["sessionId"]
        .as_str()
        .ok_or_else(|| BrowserError::Cdp("no page session".into()))?
        .to_string();
    let s = Some(session.as_str());

    cdp.call("Network.enable", json!({}), s).await?;
    cdp.call("Page.enable", json!({}), s).await?;
    // Sign-in may run in an iframe or a worker; watch those too.
    cdp.call(
        "Target.setAutoAttach",
        json!({"autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true}),
        s,
    )
    .await?;
    if headless {
        // Some sign-in pages turn away a browser that calls itself headless.
        let version = cdp.call("Browser.getVersion", json!({}), None).await?;
        if let Some(ua) = version["userAgent"].as_str() {
            let ua = ua.replace("HeadlessChrome", "Chrome");
            cdp.call("Network.setUserAgentOverride", json!({"userAgent": ua}), s)
                .await?;
        }
    }
    if opts.clear_site_storage
        && let Ok(u) = Url::parse(&opts.start_url)
    {
        let origin = u.origin().ascii_serialization();
        // sessionStorage starts empty in a new browser process anyway.
        if let Err(e) = cdp
            .call(
                "Storage.clearDataForOrigin",
                json!({"origin": origin, "storageTypes": "local_storage"}),
                s,
            )
            .await
        {
            tracing::warn!("could not clear the web app's cached tokens: {e}");
        }
    }
    cdp.call("Page.navigate", json!({"url": opts.start_url}), s)
        .await?;

    let timeout = if interactive {
        Duration::from_secs(600)
    } else {
        opts.timeout
    };
    let deadline = Instant::now() + timeout;
    // requestId -> session of token responses waiting for their body.
    let mut pending: HashMap<String, Option<String>> = HashMap::new();
    let mut last_url = String::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let host = Url::parse(&last_url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_default();
            if is_sign_in_host(&host) {
                return Err(BrowserError::SignInNeeded);
            }
            return Err(BrowserError::Timeout(timeout.as_secs()));
        }
        let Ok(event) = tokio::time::timeout(remaining, cdp.next_event()).await else {
            continue;
        };
        let event = event?;
        let method = event["method"].as_str().unwrap_or_default();
        let params = &event["params"];
        let from = event["sessionId"].as_str().map(str::to_string);
        match method {
            "Target.attachedToTarget" => {
                if let Some(child) = params["sessionId"].as_str() {
                    // Best effort: not every target type has a network domain.
                    let _ = cdp.send("Network.enable", json!({}), Some(child)).await;
                }
            }
            "Page.frameNavigated" if params["frame"]["parentId"].is_null() => {
                if let Some(u) = params["frame"]["url"].as_str() {
                    last_url = u.to_string();
                }
            }
            "Network.webSocketCreated" => {
                let url = params["url"].as_str().unwrap_or_default();
                if is_chathub_url(url) {
                    return Ok(Captured::ChathubUrl(url.to_string()));
                }
            }
            "Network.responseReceived" => {
                let url = params["response"]["url"].as_str().unwrap_or_default();
                let status = params["response"]["status"].as_u64().unwrap_or(0);
                if status == 200
                    && url.contains(&opts.token_url_contains)
                    && let Some(id) = params["requestId"].as_str()
                {
                    pending.insert(id.to_string(), from);
                }
            }
            "Network.loadingFinished" => {
                let Some(id) = params["requestId"].as_str() else {
                    continue;
                };
                let Some(sess) = pending.remove(id) else {
                    continue;
                };
                let Ok(body) = cdp
                    .call(
                        "Network.getResponseBody",
                        json!({"requestId": id}),
                        sess.as_deref(),
                    )
                    .await
                else {
                    continue;
                };
                let text = body["body"].as_str().unwrap_or_default();
                let text = if body["base64Encoded"].as_bool() == Some(true) {
                    use base64::Engine;
                    base64::engine::general_purpose::STANDARD
                        .decode(text)
                        .ok()
                        .and_then(|b| String::from_utf8(b).ok())
                        .unwrap_or_default()
                } else {
                    text.to_string()
                };
                if let Some(token) = substrate_token(&text, &opts.audience_contains) {
                    return Ok(Captured::AccessToken(token));
                }
            }
            _ => {}
        }
    }
}

fn is_sign_in_host(host: &str) -> bool {
    host.starts_with("login.")
        && (host.ends_with("microsoftonline.com")
            || host.ends_with("live.com")
            || host.ends_with("microsoft.com"))
}

fn is_chathub_url(url: &str) -> bool {
    url.to_ascii_lowercase().contains("/m365copilot/chathub/") && url.contains("access_token=")
}

/// The access token from an OAuth token response, if it is meant for
/// Substrate (by its `aud` claim, or by the response's `scope`).
pub fn substrate_token(body: &str, audience_contains: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let token = v["access_token"].as_str()?;
    let needle = audience_contains.to_ascii_lowercase();
    let aud_matches = decode_claims(token)
        .and_then(|c| c.aud)
        .map(|aud| aud.to_string().to_ascii_lowercase().contains(&needle))
        .unwrap_or(false);
    let scope_matches = v["scope"]
        .as_str()
        .is_some_and(|s| s.to_ascii_lowercase().contains(&needle));
    (aud_matches || scope_matches).then(|| token.to_string())
}

/// A tiny CDP client: one WebSocket to the browser target, flat sessions.
struct Cdp {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
    events: VecDeque<Value>,
}

impl Cdp {
    async fn send(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> Result<u64, BrowserError> {
        self.next_id += 1;
        let mut msg = json!({"id": self.next_id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.ws
            .send(Message::text(msg.to_string()))
            .await
            .map_err(|e| BrowserError::Cdp(e.to_string()))?;
        Ok(self.next_id)
    }

    /// Send a command and wait for its result; events that arrive meanwhile
    /// are kept for `next_event`.
    async fn call(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> Result<Value, BrowserError> {
        let id = self.send(method, params, session).await?;
        let wait = async {
            loop {
                let v = self.read().await?;
                if v["id"].as_u64() == Some(id) {
                    if let Some(err) = v.get("error") {
                        return Err(BrowserError::Cdp(format!("{method}: {err}")));
                    }
                    return Ok(v["result"].clone());
                }
                if v.get("method").is_some() {
                    self.events.push_back(v);
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(30), wait)
            .await
            .map_err(|_| BrowserError::Cdp(format!("{method}: no answer")))?
    }

    async fn next_event(&mut self) -> Result<Value, BrowserError> {
        if let Some(v) = self.events.pop_front() {
            return Ok(v);
        }
        loop {
            let v = self.read().await?;
            if v.get("method").is_some() {
                return Ok(v);
            }
        }
    }

    async fn read(&mut self) -> Result<Value, BrowserError> {
        loop {
            match self.ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    return serde_json::from_str(t.as_str())
                        .map_err(|e| BrowserError::Cdp(e.to_string()));
                }
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(BrowserError::Cdp(e.to_string())),
                None => return Err(BrowserError::Cdp("the browser closed".into())),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::creds::now_secs;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    fn token_with_aud(aud: &str) -> String {
        let h = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let b = URL_SAFE_NO_PAD.encode(
            json!({"oid": "o", "tid": "t", "exp": now_secs() + 3600, "aud": aud}).to_string(),
        );
        format!("{h}.{b}.sig")
    }

    #[test]
    fn picks_only_substrate_tokens() {
        let good = token_with_aud("https://substrate.office.com/sydney");
        let body = json!({"token_type": "Bearer", "access_token": good}).to_string();
        assert_eq!(
            substrate_token(&body, "substrate.office.com").as_deref(),
            Some(good.as_str())
        );
        let graph = token_with_aud("https://graph.microsoft.com");
        let body = json!({"access_token": graph, "scope": "User.Read"}).to_string();
        assert!(substrate_token(&body, "substrate.office.com").is_none());
        // Opaque token, but the scope says Substrate.
        let body = json!({"access_token": "opaque", "scope": "https://substrate.office.com/sydney/.default"}).to_string();
        assert_eq!(
            substrate_token(&body, "substrate.office.com").as_deref(),
            Some("opaque")
        );
        assert!(substrate_token("not json", "x").is_none());
    }

    #[test]
    fn bare_token_keeps_previous_endpoint() {
        let old = token_with_aud("https://substrate.office.com/sydney");
        let prev = Credentials::from_input(&format!(
            "wss://substrate.office.com/m365Copilot/Chathub/o@t?source=%22officeweb%22&access_token={old}"
        ))
        .unwrap();
        let new = token_with_aud("https://substrate.office.com/sydney2");
        let c = Captured::AccessToken(new.clone())
            .into_credentials(Some(&prev))
            .unwrap();
        assert_eq!(c.endpoint, prev.endpoint);
        assert_eq!(c.access_token, new);
        assert!(!format!("{:?}", Captured::AccessToken(new.clone())).contains(&new));
    }

    #[test]
    fn recognises_hosts_and_urls() {
        assert!(is_sign_in_host("login.microsoftonline.com"));
        assert!(!is_sign_in_host("m365.cloud.microsoft"));
        assert!(is_chathub_url(
            "wss://substrate.office.com/m365Copilot/Chathub/o@t?access_token=x"
        ));
        assert!(!is_chathub_url(
            "wss://substrate.office.com/other?access_token=x"
        ));
    }
}
