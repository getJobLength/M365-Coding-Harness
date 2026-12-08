//! m365-coding-harness: a terminal coding agent on top of Microsoft 365 Copilot.

mod config;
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
use harness_substrate::{
    Credentials, ListenerConfig, SecretStore, SubstrateBackend, serve_token_listener,
};
use rustyline::error::ReadlineError;

use crate::config::{Config, Paths};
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
}

#[derive(Subcommand)]
enum Command {
    /// Store a Copilot session token: paste a chathub URL, or --listen for the userscript.
    Login {
        /// Wait for the browser userscript to send the token to 127.0.0.1.
        #[arg(long)]
        listen: bool,
    },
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
}

struct App {
    paths: Paths,
    config: Config,
    store: Arc<SecretStore>,
    creds: Arc<RwLock<Option<Credentials>>>,
}

impl App {
    fn load() -> Result<Self> {
        let paths = Paths::discover()?;
        let config = Config::load(&paths.config_file)?;
        let store = Arc::new(SecretStore::new(SERVICE, paths.data_dir.join("secrets")));
        let creds = match store.load(KEY_CREDS) {
            Ok(Some(json)) => serde_json::from_str(&json).ok(),
            Ok(None) => None,
            Err(e) => {
                eprintln!("warning: cannot read stored credentials: {e}");
                None
            }
        };
        Ok(Self {
            paths,
            config,
            store,
            creds: Arc::new(RwLock::new(creds)),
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

    /// Background listener that keeps the token fresh while the userscript runs.
    fn spawn_renewal_listener(&self) {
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
                move |c| {
                    let _ = App::save_creds(&store, &c);
                    *creds.write().unwrap() = Some(c);
                },
                std::future::pending(),
            )
            .await;
            if let Err(e) = result {
                eprintln!("note: token renewal listener not started on port {port}: {e}");
            }
        });
    }
}

fn describe_expiry(c: &Credentials) -> String {
    match c.seconds_left() {
        Some(s) if s > 0 => format!("expires in {} min", s / 60),
        Some(_) => "expired".into(),
        None => "expiry unknown".into(),
    }
}

async fn login(app: &App, listen: bool) -> Result<()> {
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
            move |c| {
                let _ = tx.send(c);
            },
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

    println!(
        "Paste the chathub request URL from your browser's DevTools (or an access token), then press Enter."
    );
    println!(
        "How: open https://m365.cloud.microsoft/chat → DevTools → Network → filter \"chathub\" → send a message → copy the request URL."
    );
    let mut input = String::new();
    if std::io::stdin().is_terminal() {
        std::io::stdin().read_line(&mut input)?;
    } else {
        std::io::stdin().read_to_string(&mut input)?;
    }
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
        None => println!("Not logged in. Run `m365-coding-harness login` or `login --listen`."),
    }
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
    let backend =
        SubstrateBackend::new(app.creds.clone(), app.config.substrate.clone()).with_trace(trace);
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
    app.spawn_renewal_listener();
    let opts = tui::TuiOptions {
        theme,
        session: tui::session_for(root),
        session_file: new_session_file(app),
        auto_edits,
        creds: app.creds.clone(),
        root: root.to_path_buf(),
    };
    tui::run(agent, chans, opts).await
}

async fn chat(app: &App, root: &Path, yes_edits: bool, trace: Option<PathBuf>) -> Result<()> {
    let approver = Arc::new(TerminalApprover::new(
        yes_edits || app.config.auto_approve_edits,
    ));
    let mut agent = build_agent(app, root, approver, trace)?;
    app.spawn_renewal_listener();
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
                printer.line("/reset   start a fresh conversation\n/tokens  show context use\n/status  show token expiry\n/exit    quit");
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
        run_once(&mut agent, input, &mut printer).await;
        save_session(&session_file, &agent);
    }
    if let Some(dir) = history.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = rl.save_history(&history);
    Ok(())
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
    }
    .canonicalize()
    .context("cannot open the working directory")?;

    let command = cli.command.take().unwrap_or(Command::Chat);
    match command {
        Command::Login { listen } => login(&app, listen).await,
        Command::Status => status(&app),
        Command::Logout => {
            app.store.delete(KEY_CREDS).map_err(anyhow::Error::msg)?;
            app.store.delete(KEY_PAIRING).map_err(anyhow::Error::msg)?;
            println!("Removed the stored token and pairing key.");
            Ok(())
        }
        Command::Config => {
            println!("# {}", app.paths.config_file.display());
            print!("{}", toml::to_string_pretty(&app.config)?);
            Ok(())
        }
        Command::Run { prompt } => {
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
        Command::Chat => {
            if !cli.plain && std::io::stdout().is_terminal() && std::io::stdin().is_terminal() {
                chat_tui(&app, &root, &cli).await
            } else {
                chat(&app, &root, cli.yes_edits, cli.trace_frames.clone()).await
            }
        }
    }
}
