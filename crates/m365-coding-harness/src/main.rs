//! m365-coding-harness: a terminal coding agent on top of Microsoft 365 Copilot.

mod config;
mod headless;
mod models;
mod sessions;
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
    /// Continue the last session in this repository.
    #[arg(long = "continue", short = 'c', global = true)]
    continue_last: bool,
    /// Continue a saved session by id (see `sessions`).
    #[arg(
        long,
        short = 'r',
        global = true,
        value_name = "ID",
        conflicts_with = "continue_last"
    )]
    resume: Option<String>,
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
    },
    /// Show login state and token expiry.
    Status,
    /// Remove the stored token and pairing key.
    Logout,
    /// Run one task and exit.
    ///
    /// With --json or --allow, or when stdin is not a terminal, it never asks:
    /// listed actions run, anything else is refused.
    Run {
        /// The task, e.g. "fix the failing test in parser.rs".
        #[arg(required = true, num_args = 1..)]
        prompt: Vec<String>,
        /// Print events as JSON lines instead of text.
        #[arg(long)]
        json: bool,
        /// Allow an action without asking: `run:<command prefix>`,
        /// `edit:<path glob>` or `tool:<server>.<tool>` (MCP; `<server>.*` for
        /// all). Repeatable; added to `allow` in the config.
        #[arg(long, value_name = "ENTRY")]
        allow: Vec<String>,
    },
    /// Interactive session (default).
    Chat,
    /// List saved sessions for this repository (newest first).
    Sessions {
        /// Show sessions from every repository.
        #[arg(long)]
        all: bool,
    },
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

fn describe_expiry(c: &Credentials) -> String {
    match c.seconds_left() {
        Some(s) if s > 0 => format!("expires in {} min", s / 60),
        Some(_) => "expired".into(),
        None => "expiry unknown".into(),
    }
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

async fn build_agent(
    app: &App,
    root: &Path,
    approver: Arc<dyn harness_core::Approver>,
    trace: Option<PathBuf>,
) -> Result<(Agent, Vec<String>)> {
    if app.creds.read().unwrap().is_none() {
        bail!("not logged in; run `m365-coding-harness login` first");
    }
    let backend = SubstrateBackend::new(app.creds.clone(), app.config.substrate.clone())
        .with_trace(trace)
        .with_model_patch(app.models.patch.clone())
        .with_template(app.models.template.clone());
    let mut tools = harness_tools::default_registry();
    let notices =
        harness_tools::register_mcp_servers(&app.config.mcp_servers, root, &mut tools).await;
    let ctx = ToolContext {
        root: root.to_path_buf(),
        approver,
        limits: app.config.limits(),
        journal: Default::default(),
    };

    let repo_map = harness_tools::repo_map(root, app.config.repo_map_entries);
    let max_chars = app.config.agents_md_max_chars;
    let rules = harness_tools::project_rules(root, max_chars);
    let specs = tools.specs();
    let system = system_prompt(&PromptInputs {
        tools: &specs,
        repo_map: &repo_map,
        project_instructions: rules.as_ref().map(|r| r.text.as_str()),
        instructions_source: rules.as_ref().map_or("AGENTS.md", |r| r.source.as_str()),
        max_calls_per_reply: app.config.max_calls_per_reply,
    });
    let rules_root = root.to_path_buf();
    let folder_rules: harness_core::FolderRulesHook = Arc::new(move |call| {
        harness_tools::call_path(call)
            .map(|path| harness_tools::folder_rules(&rules_root, path, max_chars))
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.source, r.text))
            .collect()
    });
    let agent = Agent::new(
        Arc::new(backend),
        tools,
        ctx,
        system,
        app.config.agent_config(),
    )
    .with_folder_rules(folder_rules);
    let max_files = app.config.relevant_files;
    if max_files == 0 {
        return Ok((agent, notices));
    }
    let hint_root = root.to_path_buf();
    let agent = agent.with_task_hints(Arc::new(move |task: &str| {
        let note = harness_tools::relevant_files_note(&hint_root, task, max_files)?;
        let names: Vec<&str> = note
            .lines()
            .filter_map(|l| l.strip_prefix("- "))
            .take(3)
            .collect();
        let more = note.lines().filter(|l| l.starts_with("- ")).count() - names.len();
        let more = if more > 0 {
            format!(" +{more}")
        } else {
            String::new()
        };
        Some((
            note.clone(),
            format!("likely files: {}{more}", names.join(", ")),
        ))
    }));
    Ok((agent, notices))
}

/// The session to continue, from `--continue` or `--resume`.
type Resume = (sessions::SessionInfo, sessions::SavedSession);

fn resume_target(app: &App, root: &Path, cli: &Cli) -> Result<Option<Resume>> {
    let query = match (&cli.resume, cli.continue_last) {
        (Some(id), _) => id.as_str(),
        (None, true) => "last",
        (None, false) => return Ok(None),
    };
    let info = sessions::find(&app.paths.sessions_dir(), root, query)?;
    let saved = sessions::load(&info.path)?;
    Ok(Some((info, saved)))
}

/// Put a saved session into the agent and the writer, and switch back to
/// its model when that model still exists.
fn apply_resume(
    app: &App,
    agent: &mut Agent,
    writer: &mut sessions::SessionWriter,
    (info, saved): &Resume,
) -> Option<String> {
    agent.restore(saved.transcript.clone());
    writer.continue_from(info, saved.created);
    if let Some(m) = &saved.model
        && *m != app.models.current()
        && app.models.select(m, false).is_ok()
    {
        return Some(m.clone());
    }
    None
}

fn print_sessions(app: &App, root: &Path, all: bool) {
    let list = sessions::list(&app.paths.sessions_dir(), (!all).then_some(root));
    if list.is_empty() {
        println!(
            "No saved sessions{}.",
            if all {
                ""
            } else {
                " for this repository (try --all)"
            }
        );
        return;
    }
    for s in list {
        let repo = if all {
            s.root
                .as_ref()
                .and_then(|r| r.file_name())
                .map(|n| format!("  [{}]", n.to_string_lossy()))
                .unwrap_or_default()
        } else {
            String::new()
        };
        println!(
            "{:<16} {:>12}  {:>3} turns  {}{repo}",
            s.id,
            sessions::ago(s.updated),
            s.turns,
            s.title
        );
    }
    println!("\nContinue one with `m365-coding-harness --resume <id>`, or the last with `-c`.");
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

fn session_writer(app: &App, root: &Path) -> sessions::SessionWriter {
    sessions::SessionWriter::new(
        app.paths.sessions_dir(),
        root.to_path_buf(),
        app.models.clone(),
    )
}

/// The last thing Copilot said in a saved session, without tool calls.
fn last_reply(saved: &sessions::SavedSession) -> Option<String> {
    saved
        .transcript
        .entries
        .iter()
        .rev()
        .filter(|e| e.role == harness_core::EntryRole::Assistant)
        .map(|e| harness_core::parse_reply(&e.content).text)
        .find(|t| !t.trim().is_empty())
}

fn resume_plain(
    app: &App,
    agent: &mut Agent,
    writer: &mut sessions::SessionWriter,
    r: &Resume,
    printer: &mut Printer,
) {
    let model = apply_resume(app, agent, writer, r);
    printer.on_notice(&format!(
        "continuing \"{}\" ({} turns, {})",
        r.1.title,
        r.1.turns(),
        sessions::ago(r.1.updated)
    ));
    if let Some(m) = model {
        printer.on_notice(&format!("model: {m}"));
    }
    if let Some(t) = last_reply(&r.1) {
        printer.line(&printer.style.dim(&t));
    }
}

async fn chat_tui(app: &App, root: &Path, cli: &Cli, resume: Option<Resume>) -> Result<()> {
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
    let (mut agent, notices) = build_agent(app, root, approver, cli.trace_frames.clone()).await?;
    for n in notices {
        let _ = chans.ui_tx.send(tui::UiEvent::Notice(n));
    }
    let mut writer = session_writer(app, root);
    let resumed = resume.map(|r| {
        apply_resume(app, &mut agent, &mut writer, &r);
        r.1
    });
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
    let opts = tui::TuiOptions {
        theme,
        session: tui::session_for(root),
        writer,
        resumed,
        sessions_dir: app.paths.sessions_dir(),
        auto_edits,
        creds: app.creds.clone(),
        root: root.to_path_buf(),
        models: app.models.clone(),
    };
    tui::run(agent, chans, opts).await
}

async fn chat(
    app: &App,
    root: &Path,
    yes_edits: bool,
    trace: Option<PathBuf>,
    resume: Option<Resume>,
) -> Result<()> {
    let approver = Arc::new(TerminalApprover::new(
        yes_edits || app.config.auto_approve_edits,
    ));
    let (mut agent, notices) = build_agent(app, root, approver, trace).await?;
    for n in notices {
        eprintln!("{n}");
    }
    let models = app.models.clone();
    app.spawn_renewal_listener(
        move |v| {
            let _ = models.set_template(&v);
        },
        |e| eprintln!("warning: {e}"),
    );
    let mut writer = session_writer(app, root);
    let mut printer = Printer::new();
    if let Some(r) = &resume {
        resume_plain(app, &mut agent, &mut writer, r, &mut printer);
    }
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
                printer.line("/reset          start a fresh conversation\n/resume [id]    list sessions, or continue one\n/undo           put back the files the last request changed\n/diff           show everything changed this session\n/tokens         show context use\n/status         show token expiry\n/model [name]   show or switch the model\n/exit           quit");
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
                writer.start_new();
                printer.on_notice("conversation cleared");
                continue;
            }
            "/undo" => {
                let msg = match agent.undo_last() {
                    None => "nothing to undo: Copilot has not changed any files yet".to_string(),
                    Some(r) => tui::undo_message(&r, agent.root()),
                };
                printer.on_notice(&msg);
                continue;
            }
            "/diff" => {
                let d = harness_tools::session_diff(agent.journal(), agent.root());
                if d.trim().is_empty() {
                    printer.on_notice("no file changes this session");
                } else {
                    printer.line(&d);
                }
                continue;
            }
            "/resume" | "/sessions" => {
                for s in sessions::list(&app.paths.sessions_dir(), Some(root))
                    .iter()
                    .take(15)
                {
                    printer.line(&format!(
                        "{:<16} {:>12}  {}",
                        s.id,
                        sessions::ago(s.updated),
                        s.title
                    ));
                }
                printer.on_notice("continue one with /resume <id>");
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
        if let Some(id) = input.strip_prefix("/resume ") {
            match sessions::find(&app.paths.sessions_dir(), root, id)
                .and_then(|info| Ok((sessions::load(&info.path)?, info)))
            {
                Ok((saved, info)) => {
                    resume_plain(app, &mut agent, &mut writer, &(info, saved), &mut printer)
                }
                Err(e) => printer.on_notice(&e.to_string()),
            }
            continue;
        }
        run_once(&mut agent, input, &mut printer).await;
        writer.save(&agent);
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
        Command::Login { listen, clipboard } => login(&app, listen, clipboard).await,
        Command::Status => status(&app),
        Command::Logout => {
            app.store.delete(KEY_CREDS).map_err(anyhow::Error::msg)?;
            app.store.delete(KEY_PAIRING).map_err(anyhow::Error::msg)?;
            println!("Removed the stored token and pairing key.");
            Ok(())
        }
        Command::Config => {
            println!("# {}", app.paths.config_file.display());
            print!("{}", toml::to_string_pretty(&app.config.redacted())?);
            Ok(())
        }
        Command::Run {
            prompt,
            json,
            allow,
        } => {
            let task = prompt.join(" ");
            let headless = json || !allow.is_empty() || !std::io::stdin().is_terminal();
            let all_edits = cli.yes_edits || app.config.auto_approve_edits;
            let out = json.then(headless::stdout);
            let approver: Arc<dyn harness_core::Approver> = if headless {
                let list = harness_tools::Allowlist::parse(app.config.allow.iter().chain(&allow))
                    .map_err(anyhow::Error::msg)?;
                Arc::new(headless::AllowlistApprover::new(
                    list,
                    all_edits,
                    out.clone(),
                ))
            } else {
                Arc::new(TerminalApprover::new(all_edits))
            };
            let resume = resume_target(&app, &root, &cli)?;
            let (mut agent, notices) =
                build_agent(&app, &root, approver, cli.trace_frames.clone()).await?;
            for n in notices {
                eprintln!("{n}");
            }
            let mut writer = session_writer(&app, &root);
            if let Some(r) = &resume {
                apply_resume(&app, &mut agent, &mut writer, r);
            }
            let printer = Printer::new();
            let ok = match out {
                Some(out) => run_json(&mut agent, &task, out).await,
                None => run_once(&mut agent, &task, &mut Printer::new()).await,
            };
            writer.save(&agent);
            eprintln!(
                "{}",
                printer.style.dim(&format!(
                    "session {} (continue with -r {})",
                    writer.id(),
                    writer.id()
                ))
            );
            if !ok {
                std::process::exit(1);
            }
            Ok(())
        }
        Command::Capture { clipboard } => capture_cmd(&app, clipboard),
        Command::Models { action } => models_cmd(&app, action.unwrap_or(ModelsAction::List)).await,
        Command::Sessions { all } => {
            print_sessions(&app, &root, all);
            Ok(())
        }
        Command::Chat => {
            let resume = resume_target(&app, &root, &cli)?;
            if !cli.plain && std::io::stdout().is_terminal() && std::io::stdin().is_terminal() {
                chat_tui(&app, &root, &cli, resume).await
            } else {
                chat(&app, &root, cli.yes_edits, cli.trace_frames.clone(), resume).await
            }
        }
    }
}

async fn run_json(agent: &mut Agent, task: &str, out: headless::Out) -> bool {
    let mut events = headless::JsonEvents::new(out);
    let result = tokio::select! {
        r = agent.run_task(task, &mut events) => Some(r),
        _ = tokio::signal::ctrl_c() => None,
    };
    match result {
        Some(Ok(answer)) => {
            events.done(&answer);
            true
        }
        Some(Err(e)) => {
            events.error(&e.to_string());
            false
        }
        None => {
            events.error("cancelled");
            false
        }
    }
}
