//! m365-coding-harness: a terminal coding agent on top of Microsoft 365 Copilot.

mod config;
mod models;
mod tui;
mod ui;

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use harness_core::prompt::{PromptInputs, system_prompt};
use harness_core::{Agent, AgentEvents, ToolContext};
use harness_substrate::browser::{self, BrowserOptions};
use harness_substrate::{
    Credentials, ListenerConfig, ListenerHooks, ModelStore, SecretStore, SubstrateBackend,
    serve_token_listener,
};
use rustyline::error::ReadlineError;

use crate::config::{Config, Paths};
use crate::models::ModelControl;
use crate::ui::{Printer, TerminalApprover};

const SERVICE: &str = "m365-coding-harness";
const KEY_CREDS: &str = "credentials";
const KEY_PAIRING: &str = "pairing-key";

#[derive(Parser)]
#[command(
    name = "m365-coding-harness",
    version,
    about = "Terminal coding agent that uses your Microsoft 365 Copilot licence"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Repository to work in (default: current directory).
    #[arg(long, global = true)]
    cwd: Option<PathBuf>,
    /// Apply file edits without asking (shell commands still ask).
    #[arg(long, global = true)]
    yes_edits: bool,
    /// Append raw ChatHub frames to this file (for protocol debugging).
    #[arg(long, global = true)]
    trace_frames: Option<PathBuf>,
    /// Use the simple line-based prompt instead of the full-screen UI.
    #[arg(long, global = true)]
    plain: bool,
    /// Colour theme for the full-screen UI (aurora, paper).
    #[arg(long, global = true)]
    theme: Option<String>,
    /// Model to use (see `models`); remembered for next time.
    #[arg(long, short = 'm', global = true)]
    model: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Store a Copilot session token: paste a chathub URL, or --listen for the userscript.
    Login {
        /// Wait for the browser userscript to send the token to 127.0.0.1.
        #[arg(long)]
        listen: bool,
        /// Read the chathub URL from the clipboard (`pbpaste` on macOS, `Get-Clipboard` on Windows).
        #[arg(long, conflicts_with = "listen")]
        clipboard: bool,
        /// Sign in once in a browser window the harness keeps, so it can refresh the token itself.
        #[arg(long, conflicts_with_all = ["listen", "clipboard"])]
        browser: bool,
    },
    /// Get a fresh token now with the browser from `login --browser`.
    Refresh,
    /// Show login state and token expiry.
    Status,
    /// Remove the stored token and pairing key.
    Logout,
    /// Run one task and exit.
    Run {
        /// The task, e.g. "fix the failing test in parser.rs".
        #[arg(required = true, num_args = 1..)]
        prompt: Vec<String>,
    },
    /// Interactive session (default).
    Chat,
    /// Print the config file path and effective settings.
    Config,
    /// Copy the Copilot web app's request format from a pasted WebSocket frame.
    Capture {
        /// Read the frame from the clipboard (`pbpaste` on macOS, `Get-Clipboard` on Windows).
        #[arg(long)]
        clipboard: bool,
    },
    /// List, learn, pick or forget Copilot models.
    Models {
        #[command(subcommand)]
        action: Option<ModelsAction>,
    },
}

#[derive(Subcommand)]
enum ModelsAction {
    /// List the models you can pick (default).
    List,
    /// Learn a model: pick it in the Copilot web app and send a message.
    Learn {
        /// Name to save it under, e.g. "gpt-6" or "think-deeper".
        name: String,
    },
    /// Use this model from now on.
    Use { name: String },
    /// Remove a learned model.
    Forget { name: String },
}

struct App {
    paths: Paths,
    config: Config,
    store: Arc<SecretStore>,
    creds: Arc<RwLock<Option<Credentials>>>,
    models: ModelControl,
    /// One browser refresh at a time.
    refreshing: Arc<tokio::sync::Mutex<()>>,
}

impl App {
    fn load() -> Result<Self> {
        let paths = Paths::discover()?;
        let config = Config::load(&paths.config_file)?;
        let store = Arc::new(
            SecretStore::new(SERVICE, paths.data_dir.join("secrets"))
                .with_keychain(config.use_keychain),
        );
        let creds = match store.load(KEY_CREDS) {
            Ok(Some(json)) => serde_json::from_str(&json).ok(),
            Ok(None) => None,
            Err(e) => {
                eprintln!("warning: cannot read stored credentials: {e}");
                None
            }
        };
        let models = ModelControl::new(
            ModelStore::load(&paths.models_file()),
            config.models.clone(),
        );
        Ok(Self {
            paths,
            config,
            store,
            creds: Arc::new(RwLock::new(creds)),
            models,
            refreshing: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    fn save_creds(store: &SecretStore, creds: &Credentials) -> Result<()> {
        store
            .save(KEY_CREDS, &serde_json::to_string(creds)?)
            .map_err(|e| anyhow::anyhow!("cannot store credentials: {e}"))
    }

    fn pairing_key(&self, create: bool) -> Result<Option<String>> {
        match self.store.load(KEY_PAIRING).map_err(anyhow::Error::msg)? {
            Some(k) => Ok(Some(k)),
            None if create => {
                let k = uuid::Uuid::new_v4().simple().to_string();
                self.store
                    .save(KEY_PAIRING, &k)
                    .map_err(anyhow::Error::msg)?;
                Ok(Some(k))
            }
            None => Ok(None),
        }
    }

    fn browser_options(&self) -> BrowserOptions {
        self.config.browser.options(self.paths.browser_profile())
    }

    /// `login --browser` has been run and refreshing is on.
    fn browser_refresh_ready(&self) -> bool {
        self.config.browser.auto_refresh && browser::profile_exists(&self.paths.browser_profile())
    }

    /// Get a token from the harness's browser and store it.
    async fn refresh_with_browser(&self, interactive: bool) -> Result<Credentials> {
        refresh_with_browser(
            &self.browser_options(),
            &self.store,
            &self.creds,
            &self.refreshing,
            interactive,
        )
        .await
    }

    /// Before a session: if the token is missing or about to expire and the
    /// browser is set up, refresh it now (headless, up to `timeout_secs`).
    async fn ensure_fresh(&self) {
        if !self.browser_refresh_ready() {
            return;
        }
        let left = self
            .creds
            .read()
            .unwrap()
            .as_ref()
            .map(|c| c.seconds_left().unwrap_or(i64::MAX));
        if left.is_some_and(|s| s > 120) {
            return;
        }
        eprintln!("Refreshing your Copilot token in the background browser…");
        match self.refresh_with_browser(false).await {
            Ok(c) => eprintln!("Token refreshed ({}).", describe_expiry(&c)),
            Err(e) => eprintln!("warning: token refresh failed: {e}"),
        }
    }

    /// Keeps the token fresh for the rest of the session with the browser
    /// from `login --browser`. Reports only problems and recoveries.
    fn spawn_browser_refresher(&self, notice: impl Fn(String) + Send + Sync + 'static) {
        if !self.browser_refresh_ready() {
            return;
        }
        let opts = self.browser_options();
        let store = self.store.clone();
        let creds = self.creds.clone();
        let lock = self.refreshing.clone();
        let before = self.config.browser.refresh_before_secs as i64;
        tokio::spawn(async move {
            let mut failures: u32 = 0;
            loop {
                let left = creds
                    .read()
                    .unwrap()
                    .as_ref()
                    .map(|c| c.seconds_left().unwrap_or(i64::MAX))
                    .unwrap_or(0);
                if left > before {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    continue;
                }
                match refresh_with_browser(&opts, &store, &creds, &lock, false).await {
                    Ok(c) => {
                        if failures > 0 {
                            notice(format!("Copilot token refreshed ({})", describe_expiry(&c)));
                        }
                        failures = 0;
                    }
                    Err(e) => {
                        let sign_in = matches!(
                            e.downcast_ref::<browser::BrowserError>(),
                            Some(
                                browser::BrowserError::SignInNeeded
                                    | browser::BrowserError::NoBrowser
                            )
                        );
                        if failures == 0 || sign_in {
                            notice(format!("token refresh failed: {e}"));
                        }
                        if sign_in {
                            return;
                        }
                        failures += 1;
                        let wait = (60u64 << failures.min(4)).min(900);
                        tokio::time::sleep(Duration::from_secs(wait)).await;
                    }
                }
            }
        });
    }

    /// Background listener that keeps the token fresh while the userscript
    /// runs, and forwards captured requests (for learning models).
    fn spawn_renewal_listener(
        &self,
        on_capture: impl Fn(serde_json::Value) + Send + Sync + 'static,
        on_error: impl FnOnce(String) + Send + 'static,
    ) {
        let Ok(Some(key)) = self.pairing_key(false) else {
            return;
        };
        let creds = self.creds.clone();
        let store = self.store.clone();
        let port = self.config.listener_port;
        tokio::spawn(async move {
            let result = serve_token_listener(
                ListenerConfig {
                    port,
                    pairing_key: key,
                },
                ListenerHooks::new(
                    move |c| {
                        let _ = App::save_creds(&store, &c);
                        *creds.write().unwrap() = Some(c);
                    },
                    on_capture,
                ),
                std::future::pending(),
            )
            .await;
            if let Err(e) = result {
                on_error(format!(
                    "token renewal listener not started on port {port}: {e}"
                ));
            }
        });
    }
}

async fn refresh_with_browser(
    opts: &BrowserOptions,
    store: &SecretStore,
    creds: &RwLock<Option<Credentials>>,
    lock: &tokio::sync::Mutex<()>,
    interactive: bool,
) -> Result<Credentials> {
    let _guard = lock.lock().await;
    let captured = browser::fetch_token(opts, interactive).await?;
    let previous = creds.read().unwrap().clone();
    let fresh = captured.into_credentials(previous.as_ref())?;
    App::save_creds(store, &fresh)?;
    *creds.write().unwrap() = Some(fresh.clone());
    Ok(fresh)
}

fn describe_expiry(c: &Credentials) -> String {
    match c.seconds_left() {
        Some(s) if s > 0 => format!("expires in {} min", s / 60),
        Some(_) => "expired".into(),
        None => "expiry unknown".into(),
    }
}

async fn login_browser(app: &App) -> Result<()> {
    let opts = app.browser_options();
    let exe = browser::find_browser(opts.browser.as_deref()).context(
        "no Edge or Chrome found; set `path` under [browser] in the config to your browser's executable",
    )?;
    println!("Opening {} with the harness's own profile.", exe.display());
    println!("Sign in to Microsoft 365 there and answer \"Yes\" to \"Stay signed in?\".");
    println!("The window closes by itself once Copilot has loaded (you have 10 minutes).");
    let creds = app.refresh_with_browser(true).await?;
    println!(
        "Logged in{} ({}). Stored in {}.",
        creds
            .user
            .as_ref()
            .map(|u| format!(" as {u}"))
            .unwrap_or_default(),
        describe_expiry(&creds),
        app.store.backend_name()
    );
    println!("Checking that a refresh works without a window…");
    match app.refresh_with_browser(false).await {
        Ok(_) => {
            println!("It does. The harness now refreshes the token by itself before it runs out.")
        }
        Err(e) => {
            println!("The background refresh did not work: {e}");
            println!(
                "Try `headless = false` under [browser] in {} (a window then flashes up for each refresh), and run `m365-coding-harness refresh` to test.",
                app.paths.config_file.display()
            );
        }
    }
    if !app.config.browser.auto_refresh {
        println!("Note: auto_refresh is off under [browser] in the config.");
    }
    Ok(())
}

async fn login(app: &App, listen: bool, clipboard: bool) -> Result<()> {
    if listen {
        let key = app.pairing_key(true)?.expect("created");
        let port = app.config.listener_port;
        println!("Waiting for the browser userscript on http://127.0.0.1:{port} …");
        println!("Pairing key (paste it into the userscript once): {key}");
        println!("Then open https://m365.cloud.microsoft/chat and send any message.");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve_token_listener(
            ListenerConfig {
                port,
                pairing_key: key,
            },
            ListenerHooks::creds_only(move |c| {
                let _ = tx.send(c);
            }),
            async move {
                let _ = stop_rx.await;
            },
        ));
        let got = tokio::time::timeout(Duration::from_secs(600), rx.recv()).await;
        let _ = stop_tx.send(());
        server.await??;
        let creds = got
            .context("timed out after 10 minutes without a token")?
            .context("listener stopped")?;
        App::save_creds(&app.store, &creds)?;
        println!(
            "Logged in{} ({}). Stored in {}.",
            creds
                .user
                .as_ref()
                .map(|u| format!(" as {u}"))
                .unwrap_or_default(),
            describe_expiry(&creds),
            app.store.backend_name()
        );
        return Ok(());
    }

    let input = if clipboard {
        read_clipboard()?
    } else if std::io::stdin().is_terminal() {
        println!(
            "Paste the chathub request URL from your browser's DevTools (or an access token), then press Enter."
        );
        println!(
            "How: open https://m365.cloud.microsoft/chat → DevTools → Network → filter \"chathub\" → send a message → copy the request URL."
        );
        println!(
            "Tip: `m365-coding-harness login --clipboard` reads it straight from the clipboard."
        );
        read_long_line()?
    } else {
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input)?;
        input
    };
    let creds = Credentials::from_input(&input)?;
    App::save_creds(&app.store, &creds)?;
    println!(
        "Logged in{} ({}). Stored in {}.",
        creds
            .user
            .as_ref()
            .map(|u| format!(" as {u}"))
            .unwrap_or_default(),
        describe_expiry(&creds),
        app.store.backend_name()
    );
    Ok(())
}

/// Read one pasted line in raw mode. A normal terminal read is cooked, and
/// macOS cuts a cooked line off at 1024 bytes, shorter than a chathub URL.
fn read_long_line() -> Result<String> {
    let mut rl = rustyline::DefaultEditor::new()?;
    match rl.readline("› ") {
        Ok(line) => Ok(line),
        Err(ReadlineError::Interrupted | ReadlineError::Eof) => bail!("cancelled"),
        Err(e) => Err(e.into()),
    }
}

fn status(app: &App) -> Result<()> {
    match app.creds.read().unwrap().as_ref() {
        Some(c) => {
            let host = url::Url::parse(&c.endpoint)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_default();
            println!(
                "Logged in{} via {host}; token {}.",
                c.user
                    .as_ref()
                    .map(|u| format!(" as {u}"))
                    .unwrap_or_default(),
                describe_expiry(c)
            );
        }
        None => println!(
            "Not logged in. Run `m365-coding-harness login --browser` (recommended), `login` or `login --listen`."
        ),
    }
    let profile = app.paths.browser_profile();
    println!(
        "Browser refresh: {}",
        if !browser::profile_exists(&profile) {
            "not set up (`m365-coding-harness login --browser`)".to_string()
        } else if app.config.browser.auto_refresh {
            format!(
                "on ({} min before expiry)",
                app.config.browser.refresh_before_secs / 60
            )
        } else {
            "set up, but auto_refresh is off".to_string()
        }
    );
    println!("Secrets: {}", app.store.backend_name());
    println!(
        "Userscript pairing: {}",
        if app.pairing_key(false)?.is_some() {
            "configured"
        } else {
            "not set up"
        }
    );
    println!("Config: {}", app.paths.config_file.display());
    Ok(())
}

fn build_agent(
    app: &App,
    root: &Path,
    approver: Arc<dyn harness_core::Approver>,
    trace: Option<PathBuf>,
) -> Result<Agent> {
    if app.creds.read().unwrap().is_none() {
        bail!("not logged in; run `m365-coding-harness login` first");
    }
    let backend = SubstrateBackend::new(app.creds.clone(), app.config.substrate.clone())
        .with_trace(trace)
        .with_model_patch(app.models.patch.clone())
        .with_template(app.models.template.clone());
    let tools = harness_tools::default_registry();
    let ctx = ToolContext {
        root: root.to_path_buf(),
        approver,
        limits: app.config.limits(),
    };

    let repo_map = harness_tools::repo_map(root, app.config.repo_map_entries);
    let agents_md = std::fs::read_to_string(root.join("AGENTS.md"))
        .ok()
        .map(|s| {
            s.chars()
                .take(app.config.agents_md_max_chars)
                .collect::<String>()
        });
    let specs = tools.specs();
    let system = system_prompt(&PromptInputs {
        tools: &specs,
        repo_map: &repo_map,
        project_instructions: agents_md.as_deref(),
        max_calls_per_reply: app.config.max_calls_per_reply,
    });
    Ok(Agent::new(
        Arc::new(backend),
        tools,
        ctx,
        system,
        app.config.agent_config(),
    ))
}

pub(crate) fn save_session(path: &Path, agent: &Agent) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let lines: Vec<String> = agent
        .transcript()
        .entries
        .iter()
        .filter_map(|e| serde_json::to_string(e).ok())
        .collect();
    let _ = std::fs::write(path, lines.join("\n") + "\n");
}

async fn run_once(agent: &mut Agent, task: &str, printer: &mut Printer) -> bool {
    let result = tokio::select! {
        r = agent.run_task(task, printer) => Some(r),
        _ = tokio::signal::ctrl_c() => None,
    };
    match result {
        Some(Ok(_)) => true,
        Some(Err(e)) => {
            let s = printer.style.red(&format!("error: {e}"));
            printer.line(&s);
            false
        }
        None => {
            printer.on_notice("cancelled");
            false
        }
    }
}

fn new_session_file(app: &App) -> PathBuf {
    app.paths
        .sessions_dir()
        .join(format!("{}.jsonl", harness_substrate::creds::now_secs()))
}

async fn chat_tui(app: &App, root: &Path, cli: &Cli) -> Result<()> {
    let theme_name = cli
        .theme
        .clone()
        .unwrap_or_else(|| app.config.theme.clone());
    let theme = tui::theme::by_name(&theme_name).unwrap_or(tui::theme::AURORA);
    let chans = tui::channels();
    let approver = Arc::new(tui::ChannelApprover::new(
        chans.ui_tx.clone(),
        cli.yes_edits || app.config.auto_approve_edits,
    ));
    let auto_edits = approver.auto_edits.clone();
    let agent = build_agent(app, root, approver, cli.trace_frames.clone())?;
    let capture_tx = chans.ui_tx.clone();
    let error_tx = chans.ui_tx.clone();
    app.spawn_renewal_listener(
        move |v| {
            let _ = capture_tx.send(tui::UiEvent::Captured(v));
        },
        move |e| {
            let _ = error_tx.send(tui::UiEvent::Notice(e));
        },
    );
    let notice_tx = chans.ui_tx.clone();
    app.spawn_browser_refresher(move |m| {
        let _ = notice_tx.send(tui::UiEvent::Notice(m));
    });
    let opts = tui::TuiOptions {
        theme,
        session: tui::session_for(root),
        session_file: new_session_file(app),
        auto_edits,
        creds: app.creds.clone(),
        root: root.to_path_buf(),
        models: app.models.clone(),
    };
    tui::run(agent, chans, opts).await
}

async fn chat(app: &App, root: &Path, yes_edits: bool, trace: Option<PathBuf>) -> Result<()> {
    let approver = Arc::new(TerminalApprover::new(
        yes_edits || app.config.auto_approve_edits,
    ));
    let mut agent = build_agent(app, root, approver, trace)?;
    let models = app.models.clone();
    app.spawn_renewal_listener(
        move |v| {
            let _ = models.set_template(&v);
        },
        |e| eprintln!("warning: {e}"),
    );
    app.spawn_browser_refresher(|m| eprintln!("\n{m}"));
    let session_file = new_session_file(app);
    let mut printer = Printer::new();
    let mut rl = rustyline::DefaultEditor::new()?;
    let history = app.paths.history_file();
    let _ = rl.load_history(&history);

    printer.line(&printer.style.dim(&format!(
        "M365 coding harness in {}. /help for commands, Ctrl-D to quit.",
        root.display()
    )));
    loop {
        let line = match rl.readline("› ") {
            Ok(l) => l,
            Err(ReadlineError::Interrupted) => continue,
            Err(ReadlineError::Eof) => break,
            Err(e) => return Err(e.into()),
        };
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        let _ = rl.add_history_entry(input);
        match input {
            "/exit" | "/quit" => break,
            "/help" => {
                printer.line("/reset          start a fresh conversation\n/tokens         show context use\n/status         show token expiry\n/model [name]   show or switch the model\n/exit           quit");
                continue;
            }
            "/model" | "/models" => {
                let cur = app.models.current();
                for c in app.models.choices() {
                    let mark = if c.name == cur { "●" } else { " " };
                    printer.line(&format!("{mark} {:<16} {}", c.name, c.description));
                }
                continue;
            }
            "/reset" => {
                agent.reset();
                printer.on_notice("conversation cleared");
                continue;
            }
            "/tokens" => {
                printer.on_notice(&format!(
                    "~{} of {} tokens in context",
                    agent.estimated_tokens(),
                    agent.max_input_tokens()
                ));
                continue;
            }
            "/status" => {
                let msg = match app.creds.read().unwrap().as_ref() {
                    Some(c) => format!("token {}", describe_expiry(c)),
                    None => "not logged in".into(),
                };
                printer.on_notice(&msg);
                continue;
            }
            _ => {}
        }
        if let Some(name) = input
            .strip_prefix("/model ")
            .or_else(|| input.strip_prefix("/models use "))
        {
            match app.models.select(name, true) {
                Ok(c) => printer.on_notice(&format!("model: {}", c.name)),
                Err(e) => printer.on_notice(&e),
            }
            continue;
        }
        run_once(&mut agent, input, &mut printer).await;
        save_session(&session_file, &agent);
    }
    if let Some(dir) = history.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = rl.save_history(&history);
    Ok(())
}

#[cfg(not(windows))]
fn read_clipboard() -> Result<String> {
    let out = std::process::Command::new("pbpaste")
        .output()
        .context("cannot run pbpaste to read the clipboard")?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(windows)]
fn read_clipboard() -> Result<String> {
    // Force UTF-8 so non-ASCII text in a pasted frame survives.
    let out = std::process::Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Get-Clipboard -Raw",
        ])
        .output()
        .context("cannot run PowerShell Get-Clipboard to read the clipboard")?;
    if !out.status.success() {
        anyhow::bail!(
            "Get-Clipboard failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn capture_cmd(app: &App, clipboard: bool) -> Result<()> {
    let text = if clipboard {
        read_clipboard()?
    } else if std::io::stdin().is_terminal() {
        println!("Paste the chat frame the Copilot web app sent, then press Enter.");
        println!(
            "How: DevTools → Network → chathub → Messages → click the long green (sent) message that contains \"target\":\"chat\" → right-click → Copy message."
        );
        read_long_line()?
    } else {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        s
    };
    let value = harness_substrate::models::parse_pasted(&text)
        .context("that is not a chathub frame or JSON; copy the sent message that contains \"target\":\"chat\"")?;
    let n = app
        .models
        .set_template(&value)
        .map_err(anyhow::Error::msg)?;
    println!(
        "Saved the web app's request format ({n} fields, without your message text or ids). Requests now use it."
    );
    Ok(())
}

async fn models_cmd(app: &App, action: ModelsAction) -> Result<()> {
    match action {
        ModelsAction::List => {
            let cur = app
                .models
                .init(None, &app.config.model)
                .map_err(anyhow::Error::msg)?;
            for c in app.models.choices() {
                let mark = if c.name == cur { "●" } else { " " };
                println!("{mark} {:<18} {}", c.name, c.description);
            }
            let learned = app.models.choices().iter().filter(|c| c.learned).count();
            if learned < 2 {
                println!(
                    "\nLearn models with `m365-coding-harness models learn <name>`; learn at least two so they can be told apart."
                );
            }
            Ok(())
        }
        ModelsAction::Use { name } => {
            let c = app.models.select(&name, true).map_err(anyhow::Error::msg)?;
            println!("Using {} from now on ({}).", c.name, c.description);
            Ok(())
        }
        ModelsAction::Forget { name } => {
            app.models.forget(&name).map_err(anyhow::Error::msg)?;
            println!("Forgot {name}.");
            Ok(())
        }
        ModelsAction::Learn { name } => {
            harness_substrate::models::normalize_name(&name).map_err(anyhow::Error::msg)?;
            let key = app.pairing_key(true)?.expect("created");
            let port = app.config.listener_port;
            println!("Learning `{name}`. In the Copilot web app (with the userscript running):");
            println!("  1. pick that model in the model picker");
            println!("  2. send any message");
            println!("Only the request settings are kept, never your message text.");
            println!("Waiting on http://127.0.0.1:{port} … (pairing key {key})");
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
            let creds = app.creds.clone();
            let store = app.store.clone();
            let server = tokio::spawn(serve_token_listener(
                ListenerConfig {
                    port,
                    pairing_key: key,
                },
                ListenerHooks::new(
                    move |c| {
                        let _ = App::save_creds(&store, &c);
                        *creds.write().unwrap() = Some(c);
                    },
                    move |v| {
                        let _ = tx.send(v);
                    },
                ),
                async move {
                    let _ = stop_rx.await;
                },
            ));
            let got = tokio::time::timeout(Duration::from_secs(600), rx.recv()).await;
            let _ = stop_tx.send(());
            server.await??;
            let captured = got
                .context("timed out after 10 minutes without a captured request")?
                .context("listener stopped")?;
            let (saved, n) = app
                .models
                .learn(&name, &captured)
                .map_err(anyhow::Error::msg)?;
            println!("Learned `{saved}` ({n} models learned).");
            if n < 2 {
                println!(
                    "Learn one more model so the harness can see which fields pick the model."
                );
            } else if let Some(c) = app.models.choices().into_iter().find(|c| c.name == saved) {
                println!("{}", c.description);
            }
            Ok(())
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var_os("RUST_LOG").is_some() {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_writer(std::io::stderr)
            .init();
    }
    let mut cli = Cli::parse();
    let app = App::load()?;
    let root = match &cli.cwd {
        Some(p) => p.clone(),
        None => std::env::current_dir()?,
    };
    let root = harness_tools::canonicalize(&root).context("cannot open the working directory")?;

    let command = cli.command.take().unwrap_or(Command::Chat);
    if !matches!(command, Command::Models { .. }) {
        app.models
            .init(cli.model.as_deref(), &app.config.model)
            .map_err(anyhow::Error::msg)?;
    }
    match command {
        Command::Login { browser: true, .. } => login_browser(&app).await,
        Command::Login {
            listen, clipboard, ..
        } => login(&app, listen, clipboard).await,
        Command::Refresh => {
            if !browser::profile_exists(&app.paths.browser_profile()) {
                bail!("run `m365-coding-harness login --browser` first");
            }
            let c = app.refresh_with_browser(false).await?;
            println!("Token refreshed ({}).", describe_expiry(&c));
            Ok(())
        }
        Command::Status => status(&app),
        Command::Logout => {
            app.store.delete(KEY_CREDS).map_err(anyhow::Error::msg)?;
            app.store.delete(KEY_PAIRING).map_err(anyhow::Error::msg)?;
            let profile = app.paths.browser_profile();
            if profile.exists() {
                std::fs::remove_dir_all(&profile).with_context(|| {
                    format!(
                        "cannot remove the browser profile at {} (is its window still open?)",
                        profile.display()
                    )
                })?;
            }
            println!("Removed the stored token, pairing key and browser sign-in.");
            Ok(())
        }
        Command::Config => {
            println!("# {}", app.paths.config_file.display());
            print!("{}", toml::to_string_pretty(&app.config)?);
            Ok(())
        }
        Command::Run { prompt } => {
            app.ensure_fresh().await;
            let approver = Arc::new(TerminalApprover::new(
                cli.yes_edits || app.config.auto_approve_edits,
            ));
            let mut agent = build_agent(&app, &root, approver, cli.trace_frames.clone())?;
            let mut printer = Printer::new();
            let ok = run_once(&mut agent, &prompt.join(" "), &mut printer).await;
            let file = app
                .paths
                .sessions_dir()
                .join(format!("{}.jsonl", harness_substrate::creds::now_secs()));
            save_session(&file, &agent);
            if !ok {
                std::process::exit(1);
            }
            Ok(())
        }
        Command::Capture { clipboard } => capture_cmd(&app, clipboard),
        Command::Models { action } => models_cmd(&app, action.unwrap_or(ModelsAction::List)).await,
        Command::Chat => {
            app.ensure_fresh().await;
            if !cli.plain && std::io::stdout().is_terminal() && std::io::stdin().is_terminal() {
                chat_tui(&app, &root, &cli).await
            } else {
                chat(&app, &root, cli.yes_edits, cli.trace_frames.clone()).await
            }
        }
    }
}
