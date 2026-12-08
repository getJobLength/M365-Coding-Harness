//! Full-screen terminal UI.

mod composer;
mod markdown;
mod render;
mod state;
pub mod theme;
mod worker;

use std::collections::VecDeque;
use std::io::stdout;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
    MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use futures_util::StreamExt;
use harness_core::{Agent, Approval, ApprovalKind};
use harness_substrate::Credentials;
use tokio::sync::{Notify, mpsc};

use crate::models::ModelControl;
pub use state::{AppState, Block, ModelPicker, ModelRow, Session, SessionPicker};
pub use worker::{ChannelApprover, UiEvent, UiTx, WorkerCmd, undo_message};

pub struct Channels {
    pub ui_tx: UiTx,
    pub ui_rx: mpsc::UnboundedReceiver<UiEvent>,
}

pub fn channels() -> Channels {
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    Channels { ui_tx, ui_rx }
}

pub struct TuiOptions {
    pub theme: theme::Theme,
    pub session: Session,
    pub writer: crate::sessions::SessionWriter,
    /// A session continued with `--continue` or `--resume`, already in the agent.
    pub resumed: Option<crate::sessions::SavedSession>,
    pub sessions_dir: PathBuf,
    pub auto_edits: Arc<AtomicBool>,
    pub creds: Arc<RwLock<Option<Credentials>>>,
    pub root: PathBuf,
    pub models: ModelControl,
}

/// Controller: owns the state and the links to the worker.
pub struct Controller {
    pub state: AppState,
    cmd_tx: mpsc::UnboundedSender<WorkerCmd>,
    ui_tx: UiTx,
    cancel: Arc<Notify>,
    auto_edits: Arc<AtomicBool>,
    root: PathBuf,
    models: ModelControl,
    sessions_dir: PathBuf,
}

impl Controller {
    /// Events from the worker and the listener.
    pub fn on_event(&mut self, ev: UiEvent) {
        match ev {
            UiEvent::Captured(v) => {
                let first = !self.models.has_template();
                match self.models.set_template(&v) {
                    Ok(n) if first => self.state.push(Block::Notice(format!(
                        "copied the request format from the Copilot web app ({n} fields); requests now use it"
                    ))),
                    _ => {}
                }
                let Some(name) = self.state.learning.take() else {
                    return;
                };
                match self.models.learn(&name, &v) {
                    Ok((saved, n)) => {
                        let hint = if n < 2 {
                            " Learn one more model so they can be told apart.".to_string()
                        } else {
                            let d = self
                                .models
                                .choices()
                                .into_iter()
                                .find(|c| c.name == saved)
                                .map(|c| c.description)
                                .unwrap_or_default();
                            format!(" {d}.")
                        };
                        self.state
                            .push(Block::Notice(format!("learned model `{saved}`.{hint}")));
                    }
                    Err(e) => {
                        self.state
                            .push(Block::Error(format!("cannot learn `{name}`: {e}")));
                    }
                }
            }
            other => self.state.apply(other),
        }
    }

    fn model_rows(&self) -> Vec<ModelRow> {
        self.models
            .choices()
            .into_iter()
            .map(|c| ModelRow {
                name: c.name,
                description: c.description,
            })
            .collect()
    }

    fn open_model_picker(&mut self) {
        let rows = self.model_rows();
        let index = rows
            .iter()
            .position(|r| r.name == self.state.model)
            .unwrap_or(0);
        self.state.model_picker = Some(ModelPicker { rows, index });
    }

    fn use_model(&mut self, name: &str) {
        match self.models.select(name, true) {
            Ok(c) => {
                self.state.model = c.name.clone();
                self.state.push(Block::Notice(format!(
                    "model: {} · {}",
                    c.name, c.description
                )));
            }
            Err(e) => self.state.push(Block::Error(e)),
        }
    }

    /// F2: next model in the list.
    fn cycle_model(&mut self) {
        let rows = self.model_rows();
        if rows.len() < 2 {
            self.state.push(Block::Notice(
                "only the default model so far; learn more with /models learn <name>".into(),
            ));
            return;
        }
        let i = rows
            .iter()
            .position(|r| r.name == self.state.model)
            .map_or(0, |i| (i + 1) % rows.len());
        let name = rows[i].name.clone();
        self.use_model(&name);
    }

    fn models_command(&mut self, arg: &str) {
        let (sub, rest) = arg
            .split_once(' ')
            .map(|(a, b)| (a, b.trim()))
            .unwrap_or((arg, ""));
        match sub {
            "" => self.open_model_picker(),
            "learn" if !rest.is_empty() => {
                if let Err(e) = harness_substrate::models::normalize_name(rest) {
                    self.state.push(Block::Error(e));
                    return;
                }
                self.state.learning = Some(rest.to_string());
                self.state.push(Block::Notice(format!(
                    "learning `{rest}`: pick that model in the Copilot web app and send any message there (the userscript must be running). Only the request settings are kept, not your message."
                )));
            }
            "learn" => self
                .state
                .push(Block::Error("usage: /models learn <name>".into())),
            "cancel" => {
                self.state.learning = None;
                self.state.push(Block::Notice("stopped learning".into()));
            }
            "forget" if !rest.is_empty() => match self.models.forget(rest) {
                Ok(()) => {
                    self.state.model = self.models.current();
                    self.state
                        .push(Block::Notice(format!("forgot model `{rest}`")));
                }
                Err(e) => self.state.push(Block::Error(e)),
            },
            "use" if !rest.is_empty() => self.use_model(rest),
            name => self.use_model(name),
        }
    }

    fn open_session_picker(&mut self) {
        let rows: Vec<_> = crate::sessions::list(&self.sessions_dir, Some(&self.root))
            .into_iter()
            .take(50)
            .collect();
        if rows.is_empty() {
            self.state.push(Block::Notice(
                "no saved sessions for this repository yet".into(),
            ));
            return;
        }
        self.state.session_picker = Some(SessionPicker { rows, index: 0 });
    }

    fn resume_command(&mut self, arg: &str) {
        if arg.is_empty() {
            self.open_session_picker();
            return;
        }
        match crate::sessions::find(&self.sessions_dir, &self.root, arg) {
            Ok(info) => self.resume(info),
            Err(e) => self.state.push(Block::Error(e.to_string())),
        }
    }

    /// Load a saved session into the worker and show it.
    fn resume(&mut self, info: crate::sessions::SessionInfo) {
        if self.state.busy() {
            self.state.push(Block::Error(
                "Copilot is still working; stop it (esc) before switching sessions".into(),
            ));
            return;
        }
        let saved = match crate::sessions::load(&info.path) {
            Ok(s) => s,
            Err(e) => {
                self.state.push(Block::Error(e.to_string()));
                return;
            }
        };
        self.state.blocks.clear();
        self.state.files_touched.clear();
        self.show_resumed(&saved);
        if let Some(m) = saved.model.clone()
            && m != self.state.model
            && self.models.find(&m).is_some()
        {
            self.use_model(&m);
        }
        let _ = self.cmd_tx.send(WorkerCmd::Resume(Box::new((info, saved))));
    }

    /// Replay a saved conversation as blocks.
    fn show_resumed(&mut self, saved: &crate::sessions::SavedSession) {
        self.state.replay(&saved.transcript);
        self.state.push(Block::Notice(format!(
            "continuing \"{}\" · {} turns · {}",
            saved.title,
            saved.turns(),
            crate::sessions::ago(saved.updated)
        )));
        self.state.scroll_from_bottom = 0;
    }

    fn on_session_picker_key(&mut self, key: KeyEvent) {
        let Some(p) = self.state.session_picker.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Up => p.index = p.index.saturating_sub(1),
            KeyCode::Down => p.index = (p.index + 1).min(p.rows.len().saturating_sub(1)),
            KeyCode::Enter => {
                let row = p.rows.get(p.index).cloned();
                self.state.session_picker = None;
                if let Some(r) = row {
                    self.resume(r);
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => self.state.session_picker = None,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.session_picker = None
            }
            _ => {}
        }
    }

    fn on_picker_key(&mut self, key: KeyEvent) {
        let Some(p) = self.state.model_picker.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Up => p.index = p.index.saturating_sub(1),
            KeyCode::Down => p.index = (p.index + 1).min(p.rows.len().saturating_sub(1)),
            KeyCode::Enter => {
                let name = p.rows.get(p.index).map(|r| r.name.clone());
                self.state.model_picker = None;
                if let Some(n) = name {
                    self.use_model(&n);
                }
            }
            KeyCode::Char('l') => {
                self.state.model_picker = None;
                self.state.composer.set("/models learn ");
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::F(2) => self.state.model_picker = None,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.model_picker = None
            }
            _ => {}
        }
    }

    fn submit(&mut self) {
        let text = self.state.composer.text().trim().to_string();
        if text.is_empty() {
            return;
        }
        if let Some(cmd) = text.strip_prefix('/') {
            self.state.composer.take();
            self.slash(cmd.trim());
            return;
        }
        if let Some(cmd) = text.strip_prefix('!') {
            let cmd = cmd.trim().to_string();
            self.state.composer.take();
            if !cmd.is_empty() {
                self.state.history.push(text.clone());
                self.run_shell(cmd);
            }
            return;
        }
        if self.state.busy() {
            // Keep the text; it can be sent when copilot is done.
            return;
        }
        self.state.composer.take();
        self.state.history.push(text.clone());
        self.state.history_pos = None;
        self.state.scroll_from_bottom = 0;
        self.state.push(Block::User(text.clone()));
        self.state.busy_since = Some(Instant::now());
        let _ = self.cmd_tx.send(WorkerCmd::Run(text));
    }

    fn slash(&mut self, cmd: &str) {
        let (name, arg) = cmd
            .split_once(' ')
            .map(|(a, b)| (a, b.trim()))
            .unwrap_or((cmd, ""));
        let s = &mut self.state;
        match name {
            "new" | "reset" => {
                if s.busy() {
                    self.cancel.notify_waiters();
                }
                s.blocks.clear();
                s.files_touched.clear();
                let _ = self.cmd_tx.send(WorkerCmd::Reset);
                s.push(Block::Notice("new conversation".into()));
            }
            "clear" => s.blocks.clear(),
            "undo" => {
                if s.busy() {
                    s.push(Block::Error("Copilot is still working; stop it (esc) first".into()));
                } else {
                    let _ = self.cmd_tx.send(WorkerCmd::Undo);
                }
            }
            "diff" => {
                let _ = self.cmd_tx.send(WorkerCmd::Diff);
            }
            "tokens" => {
                let (u, m) = s.tokens;
                s.push(Block::Notice(format!("~{u} of {m} tokens in context")));
            }
            "status" => {
                let msg = match s.token_secs_left {
                    Some(x) if x > 0 => format!("token valid for {} more minutes", x / 60),
                    Some(_) => "token expired: open Copilot in the browser or run `m365-coding-harness login`".into(),
                    None => "token expiry unknown".into(),
                };
                s.push(Block::Notice(msg));
            }
            "models" => self.models_command(arg),
            "resume" | "sessions" => self.resume_command(arg),
            "model" if arg.is_empty() => self.open_model_picker(),
            "model" => self.use_model(arg),
            "sidebar" => s.sidebar = !s.sidebar,
            "theme" => {
                s.theme = if arg.is_empty() { s.theme.next() } else { theme::by_name(arg).unwrap_or(s.theme) };
                s.push(Block::Notice(format!("theme: {}", s.theme.name)));
            }
            "help" => s.push(Block::Notice(
                "f2 next model · /models pick or learn a model · /undo last change · /diff session changes · enter send · shift+enter / ctrl+j newline · esc stop · ctrl+c quit · pgup/pgdn or wheel scroll · end follow · ctrl+b sidebar · ctrl+p commands · ctrl+u clear line · ↑↓ history · !cmd runs a shell command yourself".into(),
            )),
            "exit" | "quit" | "q" => s.should_quit = true,
            other => s.push(Block::Error(format!("unknown command /{other}; try /help"))),
        }
    }

    fn run_shell(&mut self, command: String) {
        self.state.push(Block::Shell {
            command: command.clone(),
            output: String::new(),
            ok: None,
        });
        self.state.scroll_from_bottom = 0;
        let tx = self.ui_tx.clone();
        let root = self.root.clone();
        tokio::spawn(async move {
            let out = harness_tools::shell_command(&command)
                .current_dir(&root)
                .stdin(Stdio::null())
                .output()
                .await;
            let (output, ok) = match out {
                Ok(o) => {
                    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
                    s.push_str(&String::from_utf8_lossy(&o.stderr));
                    (s, o.status.success())
                }
                Err(e) => (e.to_string(), false),
            };
            let _ = tx.send(UiEvent::ShellDone {
                command,
                output,
                ok,
            });
        });
    }

    /// A plain Enter that would send the composer's text.
    fn is_composer_enter(&self, key: &KeyEvent) -> bool {
        key.kind == KeyEventKind::Press
            && key.code == KeyCode::Enter
            && key.modifiers.is_empty()
            && self.state.approval.is_none()
            && self.state.model_picker.is_none()
            && self.state.session_picker.is_none()
            && self.state.popup_matches().is_empty()
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        if self.state.approval.is_some() {
            self.on_approval_key(key);
            return;
        }
        if self.state.model_picker.is_some() {
            self.on_picker_key(key);
            return;
        }
        if self.state.session_picker.is_some() {
            self.on_session_picker_key(key);
            return;
        }

        let popup = self.state.popup_matches().len();
        match key.code {
            KeyCode::Char('c') if ctrl => {
                if self.state.busy() {
                    self.cancel.notify_waiters();
                } else if !self.state.composer.is_empty() {
                    self.state.composer.take();
                } else {
                    self.state.should_quit = true;
                }
            }
            KeyCode::Char('d') if ctrl && self.state.composer.is_empty() => {
                self.state.should_quit = true
            }
            KeyCode::Esc => {
                if popup > 0 {
                    self.state.composer.take();
                } else if self.state.busy() {
                    self.cancel.notify_waiters();
                }
            }
            KeyCode::Char('b') if ctrl => self.state.sidebar = !self.state.sidebar,
            KeyCode::F(2) => self.cycle_model(),
            KeyCode::Char('p') if ctrl => {
                self.state.composer.set("/");
                self.state.popup_index = 0;
            }
            KeyCode::Char('u') if ctrl => self.state.composer.kill_to_start(),
            KeyCode::Char('j') if ctrl => self.state.composer.insert_char('\n'),
            KeyCode::Enter if shift || alt => self.state.composer.insert_char('\n'),
            KeyCode::Enter | KeyCode::Tab if popup > 0 => {
                let matches = self.state.popup_matches();
                let name = matches[self.state.popup_index.min(popup - 1)].name;
                if key.code == KeyCode::Tab || name == "/theme" {
                    self.state.composer.set(format!("{name} "));
                } else {
                    self.state.composer.set(name);
                    self.submit();
                }
            }
            KeyCode::Enter => self.submit(),
            KeyCode::Up if popup > 0 => {
                self.state.popup_index = self.state.popup_index.saturating_sub(1)
            }
            KeyCode::Down if popup > 0 => {
                self.state.popup_index = (self.state.popup_index + 1).min(popup - 1)
            }
            KeyCode::Up => {
                if !self.state.composer.up() {
                    self.history(-1);
                }
            }
            KeyCode::Down => {
                if !self.state.composer.down() {
                    self.history(1);
                }
            }
            KeyCode::PageUp => self.scroll(10),
            KeyCode::PageDown => self.scroll(-10),
            KeyCode::End if ctrl || self.state.composer.is_empty() => {
                self.state.scroll_from_bottom = 0
            }
            KeyCode::Left => self.state.composer.left(),
            KeyCode::Right => self.state.composer.right(),
            KeyCode::Home => self.state.composer.home(),
            KeyCode::End => self.state.composer.end(),
            KeyCode::Backspace => self.state.composer.backspace(),
            KeyCode::Delete => self.state.composer.delete(),
            KeyCode::Char(c) if !ctrl => {
                self.state.composer.insert_char(c);
                self.state.popup_index = 0;
            }
            _ => {}
        }
    }

    fn on_approval_key(&mut self, key: KeyEvent) {
        let s = &mut self.state;
        let Some(p) = s.approval.as_mut() else { return };
        if let Some(reason) = p.reason.as_mut() {
            match key.code {
                KeyCode::Enter => {
                    let r = reason.trim().to_string();
                    s.answer(Approval::No {
                        reason: (!r.is_empty()).then_some(r),
                    });
                }
                KeyCode::Esc => p.reason = None,
                KeyCode::Backspace => {
                    reason.pop();
                }
                KeyCode::Char(c) => reason.push(c),
                _ => {}
            }
            return;
        }
        let is_edit = p.request.kind == ApprovalKind::Edit;
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => s.answer(Approval::Yes),
            KeyCode::Char('a') | KeyCode::Char('A') if is_edit => {
                self.auto_edits.store(true, Ordering::Relaxed);
                s.answer(Approval::Yes);
                s.push(Block::Notice(
                    "edits will be applied without asking for the rest of this session".into(),
                ));
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                s.answer(Approval::No { reason: None })
            }
            KeyCode::Char('r') | KeyCode::Char('R') => p.reason = Some(String::new()),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                s.answer(Approval::No { reason: None });
                self.cancel.notify_waiters();
            }
            KeyCode::Up => p.scroll = p.scroll.saturating_sub(1),
            KeyCode::Down => p.scroll = p.scroll.saturating_add(1),
            KeyCode::PageUp => p.scroll = p.scroll.saturating_sub(10),
            KeyCode::PageDown => p.scroll = p.scroll.saturating_add(10),
            _ => {}
        }
    }

    fn scroll(&mut self, lines: isize) {
        let cur = self.state.scroll_from_bottom as isize;
        self.state.scroll_from_bottom = (cur + lines).max(0) as usize;
    }

    fn history(&mut self, dir: isize) {
        let h = &self.state.history;
        if h.is_empty() {
            return;
        }
        let next = match (self.state.history_pos, dir) {
            (None, -1) => Some(h.len() - 1),
            (None, _) => None,
            (Some(0), -1) => Some(0),
            (Some(i), -1) => Some(i - 1),
            (Some(i), _) if i + 1 < h.len() => Some(i + 1),
            (Some(_), _) => None,
        };
        self.state.history_pos = next;
        match next {
            Some(i) => {
                let t = h[i].clone();
                self.state.composer.set(t);
            }
            None => {
                self.state.composer.take();
            }
        }
    }
}

fn git_branch(root: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(root)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn session_for(root: &Path) -> Session {
    let repo = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "repo".into());
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    let mut workdir = root.display().to_string();
    if !home.is_empty() && workdir.starts_with(&home) {
        workdir = format!("~{}", &workdir[home.len()..]);
    }
    Session {
        repo,
        branch: git_branch(root),
        workdir,
        rules: harness_tools::project_rules(root, 1).map(|r| r.source),
    }
}

/// Run the TUI until the user quits.
pub async fn run(agent: Agent, chans: Channels, opts: TuiOptions) -> Result<()> {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let cancel = Arc::new(Notify::new());
    worker::spawn(
        agent,
        chans.ui_tx.clone(),
        cmd_rx,
        cancel.clone(),
        opts.writer,
    );
    let mut ui_rx = chans.ui_rx;

    let mut state = AppState::new(opts.theme, opts.session);
    state.model = opts.models.current();
    let mut ctl = Controller {
        state,
        cmd_tx,
        ui_tx: chans.ui_tx,
        cancel,
        auto_edits: opts.auto_edits,
        root: opts.root,
        models: opts.models,
        sessions_dir: opts.sessions_dir,
    };
    if let Some(saved) = &opts.resumed {
        ctl.show_resumed(saved);
    }

    let mut terminal = ratatui::init();
    install_panic_hook();
    let mut out = stdout();
    let _ = execute!(out, EnableMouseCapture, EnableBracketedPaste);
    let enhanced = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
    if enhanced {
        let _ = execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }

    let mut events = EventStream::new();
    let mut pending: VecDeque<Event> = VecDeque::new();
    let mut tick = tokio::time::interval(Duration::from_millis(90));
    let mut dirty = true;
    let result: Result<()> = async {
        loop {
            {
                let creds = opts.creds.read().unwrap();
                ctl.state.token_secs_left = creds.as_ref().and_then(|c| c.seconds_left());
                ctl.state.logged_in_as = creds.as_ref().and_then(|c| c.user.clone());
            }
            if dirty {
                terminal.draw(|f| render::draw(f, &mut ctl.state))?;
                dirty = false;
            }
            if let Some(ev) = pending.pop_front() {
                dirty |= handle_terminal_event(&mut ctl, ev, &mut events, &mut pending);
                if ctl.state.should_quit {
                    break;
                }
                continue;
            }
            tokio::select! {
                ev = events.next() => {
                    match ev {
                        Some(Ok(ev)) => dirty |= handle_terminal_event(&mut ctl, ev, &mut events, &mut pending),
                        Some(Err(e)) => return Err(e.into()),
                        None => break,
                    }
                }
                Some(ev) = ui_rx.recv() => {
                    ctl.on_event(ev);
                    dirty = true;
                }
                _ = tick.tick() => {
                    ctl.state.tick = ctl.state.tick.wrapping_add(1);
                    let animating = ctl.state.busy() || ctl.state.blocks.iter().any(|b| matches!(b, Block::Shell { ok: None, .. }));
                    if animating || ctl.state.tick.is_multiple_of(11) {
                        dirty = true;
                    }
                }
            }
            if ctl.state.should_quit {
                break;
            }
        }
        Ok(())
    }
    .await;

    if enhanced {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(out, DisableMouseCapture, DisableBracketedPaste);
    ratatui::restore();
    let _ = std::panic::take_hook();
    result
}

/// Apply one terminal event; returns whether the screen needs a redraw.
fn handle_terminal_event(
    ctl: &mut Controller,
    ev: Event,
    events: &mut EventStream,
    pending: &mut VecDeque<Event>,
) -> bool {
    match ev {
        Event::Key(k) if ctl.is_composer_enter(&k) && pasted_enter(events, pending) => {
            ctl.state.composer.insert_char('\n')
        }
        Event::Key(k) => ctl.on_key(k),
        Event::Paste(p) => {
            if let Some(a) = ctl.state.approval.as_mut().and_then(|a| a.reason.as_mut()) {
                a.push_str(&p);
            } else {
                ctl.state.composer.insert_str(&p);
            }
        }
        Event::Mouse(m) => match m.kind {
            MouseEventKind::ScrollUp => ctl.scroll(3),
            MouseEventKind::ScrollDown => ctl.scroll(-3),
            _ => return false,
        },
        _ => {}
    }
    true
}

/// Windows consoles have no bracketed paste: a paste arrives as keystrokes.
/// An Enter with more keys already queued behind it is a pasted newline, not
/// "send". Typing is never that fast, so a typed Enter still sends.
#[cfg(windows)]
fn pasted_enter(events: &mut EventStream, pending: &mut VecDeque<Event>) -> bool {
    use futures_util::FutureExt;
    while let Some(Some(Ok(ev))) = events.next().now_or_never() {
        pending.push_back(ev);
    }
    pending
        .iter()
        .any(|e| matches!(e, Event::Key(k) if k.kind != KeyEventKind::Release))
}

#[cfg(not(windows))]
fn pasted_enter(_: &mut EventStream, _: &mut VecDeque<Event>) -> bool {
    false
}

static PANIC_MESSAGE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// The message of the last panic caught by the UI's hook.
pub(crate) fn take_panic_message() -> Option<String> {
    PANIC_MESSAGE.lock().ok()?.take()
}

/// A panic in a background task is caught and shown in the conversation, so
/// it must not restore the terminal underneath the running UI (which is what
/// ratatui's own hook does). A panic on the UI thread restores the terminal,
/// mouse included, before printing.
fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".into());
        let msg = match info.location() {
            Some(l) => format!("{msg} ({}:{})", l.file(), l.line()),
            None => msg,
        };
        if let Ok(mut m) = PANIC_MESSAGE.lock() {
            *m = Some(msg);
        }
        if std::thread::current().name() == Some("main") {
            let _ = execute!(
                stdout(),
                PopKeyboardEnhancementFlags,
                DisableMouseCapture,
                DisableBracketedPaste
            );
            ratatui::restore();
            previous(info);
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::{ApprovalRequest, ToolCall};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;

    fn controller() -> (Controller, mpsc::UnboundedReceiver<WorkerCmd>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let state = AppState::new(
            theme::AURORA,
            Session {
                repo: "demo-app".into(),
                branch: Some("main".into()),
                workdir: "~/code/demo-app".into(),
                rules: Some("AGENTS.md".into()),
            },
        );
        let ctl = Controller {
            state,
            cmd_tx,
            ui_tx,
            cancel: Arc::new(Notify::new()),
            auto_edits: Arc::new(AtomicBool::new(false)),
            root: std::env::temp_dir(),
            models: super::tests_support::test_models(),
            sessions_dir: std::env::temp_dir(),
        };
        (ctl, cmd_rx)
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn type_text(ctl: &mut Controller, s: &str) {
        for c in s.chars() {
            ctl.on_key(key(KeyCode::Char(c)));
        }
    }

    pub(crate) fn screen(state: &mut AppState, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render::draw(f, state)).unwrap();
        let buf = term.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..h {
            for x in 0..w {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[tokio::test]
    async fn enter_sends_to_worker_and_marks_busy() {
        let (mut ctl, mut rx) = controller();
        type_text(&mut ctl, "fix the bug");
        ctl.on_key(key(KeyCode::Enter));
        assert!(ctl.state.busy());
        assert!(matches!(rx.try_recv().unwrap(), WorkerCmd::Run(t) if t == "fix the bug"));
        assert_eq!(ctl.state.blocks, vec![Block::User("fix the bug".into())]);
    }

    #[tokio::test]
    async fn slash_popup_completes_and_runs() {
        let (mut ctl, _rx) = controller();
        type_text(&mut ctl, "/sid");
        ctl.on_key(key(KeyCode::Enter));
        assert!(!ctl.state.sidebar);
        assert!(ctl.state.composer.is_empty());
    }

    #[tokio::test]
    async fn approval_keys() {
        let (mut ctl, _rx) = controller();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let req = ApprovalRequest {
            kind: ApprovalKind::Edit,
            tool: "edit_file".into(),
            summary: "edit src/a.rs".into(),
            preview: Some("--- a\n+++ b\n-x\n+y".into()),
            path: None,
        };
        ctl.state.apply(UiEvent::Approval(req, tx));
        ctl.on_key(key(KeyCode::Char('a')));
        assert_eq!(rx.await.unwrap(), Approval::Yes);
        assert!(ctl.auto_edits.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn renders_splash_then_conversation() {
        let (mut ctl, _rx) = controller();
        let s = screen(&mut ctl.state, 110, 30);
        assert!(s.contains("Copilot-powered coding"), "{s}");
        assert!(s.contains("SESSION") && s.contains("demo-app"));
        assert!(s.contains("rules: AGENTS.md"), "{s}");

        ctl.state.push(Block::User("add a --verbose flag".into()));
        ctl.state.busy_since = Some(Instant::now());
        ctl.state
            .apply(UiEvent::Text("I'll look at the CLI first.\n".into()));
        ctl.state.apply(UiEvent::ReplyEnd);
        let call = ToolCall {
            tool: "grep".into(),
            args: json!({"pattern": "fn main"}),
        };
        ctl.state.apply(UiEvent::ToolStart(call.clone()));
        ctl.state.apply(UiEvent::ToolEnd {
            call,
            ok: true,
            output: "src/main.rs:12: fn main() {".into(),
        });
        let s = screen(&mut ctl.state, 110, 30);
        for want in [
            "you",
            "add a --verbose flag",
            "copilot",
            "I'll look at the CLI first.",
            "grep",
            "fn main",
            "WORKING",
        ] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }
    }

    #[tokio::test]
    async fn renders_approval_modal() {
        let (mut ctl, _rx) = controller();
        ctl.state.push(Block::User("rename x".into()));
        let (tx, _rx2) = tokio::sync::oneshot::channel();
        let req = ApprovalRequest {
            kind: ApprovalKind::Edit,
            tool: "edit_file".into(),
            summary: "edit src/main.rs".into(),
            preview: Some(
                "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n-let x = 1;\n+let count = 1;"
                    .into(),
            ),
            path: None,
        };
        ctl.state.apply(UiEvent::Approval(req, tx));
        let s = screen(&mut ctl.state, 110, 30);
        for want in [
            "edit src/main.rs",
            "+let count = 1;",
            "apply all edits",
            "APPROVE",
        ] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }
    }

    fn learn(ctl: &mut Controller, name: &str, gpt: &str) {
        ctl.slash(&format!("models learn {name}"));
        assert_eq!(ctl.state.learning.as_deref(), Some(name));
        ctl.on_event(UiEvent::Captured(
            json!({"type": 4, "target": "chat", "arguments": [{
                "source": "officeweb", "gptId": gpt, "message": {"author": "user", "text": "hi"}
            }]}),
        ));
        assert!(ctl.state.learning.is_none());
    }

    #[tokio::test]
    async fn resume_picks_a_session_and_replays_it() {
        let (mut ctl, mut rx) = controller();
        let dir = tempfile::tempdir().unwrap();
        ctl.sessions_dir = dir.path().to_path_buf();
        ctl.root = dir.path().to_path_buf();

        type_text(&mut ctl, "/resume");
        ctl.on_key(key(KeyCode::Enter));
        assert!(ctl.state.session_picker.is_none());
        assert!(
            matches!(ctl.state.blocks.last(), Some(Block::Notice(n)) if n.contains("no saved"))
        );

        // Save a session the way the worker does.
        let models = ctl.models.clone();
        let mut agent = Agent::new(
            Arc::new(NoBackend),
            harness_tools::default_registry(),
            harness_core::ToolContext {
                root: dir.path().to_path_buf(),
                approver: Arc::new(ChannelApprover::new(ctl.ui_tx.clone(), false)),
                limits: harness_core::Limits::default(),
                journal: Default::default(),
            },
            "sys".into(),
            harness_core::AgentConfig::default(),
        );
        let mut t = harness_core::Transcript::default();
        t.next_step();
        t.push(harness_core::EntryRole::User, "fix the parser", None);
        t.push(
            harness_core::EntryRole::Assistant,
            "Looking.\n```tool_call\n{\"tool\": \"edit_file\", \"args\": {\"path\": \"src/p.rs\"}}\n```",
            None,
        );
        agent.restore(t);
        crate::sessions::SessionWriter::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            models,
        )
        .save(&agent);

        type_text(&mut ctl, "/resume");
        ctl.on_key(key(KeyCode::Enter));
        assert_eq!(ctl.state.session_picker.as_ref().unwrap().rows.len(), 1);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        term.draw(|f| render::draw(f, &mut ctl.state)).unwrap();
        let screen: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("resume a session") && screen.contains("fix the parser"));
        ctl.on_key(key(KeyCode::Enter));
        assert!(ctl.state.session_picker.is_none());
        assert!(matches!(&ctl.state.blocks[0], Block::User(u) if u == "fix the parser"));
        assert!(
            matches!(&ctl.state.blocks[1], Block::Assistant { text, .. } if text == "Looking.")
        );
        assert!(matches!(&ctl.state.blocks[2], Block::Tool { name, .. } if name == "edit_file"));
        assert!(ctl.state.files_touched.contains("src/p.rs"));
        let cmd = rx.try_recv().unwrap();
        assert!(matches!(cmd, WorkerCmd::Resume(r) if r.1.title == "fix the parser"));
    }

    struct NoBackend;

    #[async_trait::async_trait]
    impl harness_core::ChatBackend for NoBackend {
        fn name(&self) -> &str {
            "none"
        }
        async fn complete(
            &self,
            _request: &harness_core::ChatRequest,
            _on_delta: harness_core::backend::DeltaSink<'_>,
        ) -> Result<String, harness_core::BackendError> {
            Ok(String::new())
        }
    }

    #[tokio::test]
    async fn learn_pick_and_cycle_models() {
        let (mut ctl, _rx) = controller();
        // Captures are ignored unless learning.
        ctl.on_event(UiEvent::Captured(json!({})));
        assert!(ctl.models.choices().len() == 1);

        learn(&mut ctl, "quick", "q");
        learn(&mut ctl, "gpt-6", "g6");
        assert_eq!(ctl.models.choices().len(), 3);

        type_text(&mut ctl, "/models");
        ctl.on_key(key(KeyCode::Enter));
        assert!(ctl.state.model_picker.is_some());
        let s = screen(&mut ctl.state, 120, 30);
        assert!(s.contains("copilot model"), "{s}");
        assert!(s.contains("gpt-6"), "{s}");
        ctl.on_key(key(KeyCode::Down));
        ctl.on_key(key(KeyCode::Enter));
        assert!(ctl.state.model_picker.is_none());
        assert_eq!(ctl.state.model, "gpt-6");
        assert_eq!(ctl.models.patch.read().unwrap()["gptId"], "g6");
        let s = screen(&mut ctl.state, 120, 30);
        assert!(s.contains("◆ gpt-6"), "{s}");

        ctl.on_key(key(KeyCode::F(2)));
        assert_eq!(ctl.state.model, "quick");
        ctl.on_key(key(KeyCode::F(2)));
        assert_eq!(ctl.state.model, "default");
        assert!(ctl.models.patch.read().unwrap().is_empty());

        ctl.slash("model nope");
        assert!(matches!(ctl.state.blocks.last(), Some(Block::Error(_))));
        ctl.slash("models forget quick");
        assert_eq!(ctl.models.choices().len(), 2);
    }
}

/// Renders sample scenes to HTML for screenshots:
/// `SHOTS_DIR=/tmp/shots cargo test -p m365-coding-harness shots -- --ignored`
#[cfg(test)]
mod shots {
    use super::tests_support::*;
    use super::*;
    use harness_core::{ApprovalRequest, ToolCall};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::{Color, Modifier};
    use serde_json::json;

    fn html(state: &mut AppState, w: u16, h: u16, bg: &str, fg: &str) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render::draw(f, state)).unwrap();
        let buf = term.backend().buffer().clone();
        let color = |c: Color, default: &str| match c {
            Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
            _ => default.to_string(),
        };
        let mut out = format!(
            "<html><body style='margin:0;background:{bg}'><pre style='margin:0;padding:14px 16px;font:15px/1.3 \"DejaVu Sans Mono\",monospace;color:{fg};background:{bg}'>"
        );
        for y in 0..h {
            for x in 0..w {
                let cell = &buf[(x, y)];
                let mut style = format!("color:{};", color(cell.fg, fg));
                if cell.bg != Color::Reset {
                    style.push_str(&format!("background:{};", color(cell.bg, bg)));
                }
                if cell.modifier.contains(Modifier::BOLD) {
                    style.push_str("font-weight:bold;");
                }
                if cell.modifier.contains(Modifier::ITALIC) {
                    style.push_str("font-style:italic;");
                }
                let sym = cell
                    .symbol()
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                out.push_str(&format!("<span style='{style}'>{sym}</span>"));
            }
            out.push('\n');
        }
        out.push_str("</pre></body></html>");
        out
    }

    fn conversation(ctl: &mut Controller) {
        ctl.state.push(Block::User(
            "add a --verbose flag that prints each request".into(),
        ));
        ctl.state.busy_since = Some(Instant::now());
        ctl.state.apply(UiEvent::Text(
            "I'll find where the CLI flags are defined first.\n".into(),
        ));
        ctl.state.apply(UiEvent::ReplyEnd);
        for (tool, args, out) in [
            (
                "grep",
                json!({"pattern": "struct Cli", "path": "src"}),
                "src/main.rs:24: struct Cli {",
            ),
            (
                "read_file",
                json!({"path": "src/main.rs", "start": 20, "end": 60}),
                "20| use clap::Parser;",
            ),
        ] {
            let call = ToolCall {
                tool: tool.into(),
                args,
            };
            ctl.state.apply(UiEvent::ToolStart(call.clone()));
            ctl.state.apply(UiEvent::ToolEnd {
                call,
                ok: true,
                output: out.into(),
            });
        }
        let call = ToolCall {
            tool: "edit_file".into(),
            args: json!({"path": "src/main.rs", "old": "x", "new": "y"}),
        };
        ctl.state.apply(UiEvent::ToolStart(call.clone()));
        ctl.state.apply(UiEvent::ToolEnd {
            call,
            ok: true,
            output: "edited src/main.rs (+4 -0)".into(),
        });
        ctl.state.apply(UiEvent::Text("Added the flag. It's wired into `Client::send`, which now logs:\n\n```rust\nif self.verbose {\n    eprintln!(\"→ {} {}\", req.method, req.url);\n}\n```\n\nRun **cargo test** to check".into()));
        ctl.state.tokens = (9_840, 24_000);
        ctl.state.token_secs_left = Some(47 * 60);
        ctl.state.logged_in_as = Some("job@contoso.com".into());
        ctl.state.tick = 3;
    }

    #[tokio::test]
    #[ignore]
    async fn shots() {
        let dir =
            std::path::PathBuf::from(std::env::var("SHOTS_DIR").unwrap_or("/tmp/shots".into()));
        std::fs::create_dir_all(&dir).unwrap();
        let (w, h) = (120, 34);
        let dark = ("#0b0e16", "#e2e6f0");

        let (mut ctl, _rx) = controller();
        ctl.state.tokens = (1_210, 24_000);
        ctl.state.token_secs_left = Some(58 * 60);
        ctl.state.logged_in_as = Some("job@contoso.com".into());
        std::fs::write(
            dir.join("1-home.html"),
            html(&mut ctl.state, w, h, dark.0, dark.1),
        )
        .unwrap();

        let (mut ctl, _rx) = controller();
        conversation(&mut ctl);
        std::fs::write(
            dir.join("2-working.html"),
            html(&mut ctl.state, w, h, dark.0, dark.1),
        )
        .unwrap();

        let (tx, _keep) = tokio::sync::oneshot::channel();
        ctl.state.apply(UiEvent::Approval(
            ApprovalRequest {
                kind: ApprovalKind::Edit,
                tool: "edit_file".into(),
                summary: "edit src/client.rs".into(),
                preview: Some("--- a/src/client.rs\n+++ b/src/client.rs\n@@ -41,6 +41,9 @@ impl Client {\n     pub async fn send(&self, req: Request) -> Result<Response> {\n+        if self.verbose {\n+            eprintln!(\"→ {} {}\", req.method, req.url);\n+        }\n         let resp = self.http.execute(req.into()).await?;\n         Ok(resp.into())\n     }".into()),
                path: None,
            },
            tx,
        ));
        std::fs::write(
            dir.join("3-approve.html"),
            html(&mut ctl.state, w, h, dark.0, dark.1),
        )
        .unwrap();

        let (mut ctl, _rx) = controller();
        ctl.state.tokens = (1_210, 24_000);
        ctl.state.token_secs_left = Some(41 * 60);
        ctl.state.logged_in_as = Some("job@contoso.com".into());
        for (name, gpt) in [("quick", "q"), ("think-deeper", "td"), ("gpt-6", "g6")] {
            ctl.state.learning = Some(name.into());
            ctl.on_event(UiEvent::Captured(
                serde_json::json!({"type": 4, "target": "chat", "arguments": [{
                    "source": "officeweb", "gptId": gpt, "message": {"author": "user", "text": "hi"}
                }]}),
            ));
        }
        ctl.state.blocks.clear();
        ctl.slash("model think-deeper");
        ctl.slash("models");
        std::fs::write(
            dir.join("5-models.html"),
            html(&mut ctl.state, w, h, dark.0, dark.1),
        )
        .unwrap();

        let (mut ctl, _rx) = controller();
        conversation(&mut ctl);
        ctl.state.busy_since = None;
        ctl.state.apply(UiEvent::ReplyEnd);
        ctl.state.theme = theme::PAPER;
        ctl.state.composer.set("/t");
        std::fs::write(
            dir.join("4-paper.html"),
            html(&mut ctl.state, w, h, "#fbfbfd", "#1e222c"),
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests_support {
    use super::*;

    pub fn controller() -> (Controller, mpsc::UnboundedReceiver<WorkerCmd>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let state = AppState::new(
            theme::AURORA,
            Session {
                repo: "demo-app".into(),
                branch: Some("main".into()),
                workdir: "~/code/demo-app".into(),
                rules: Some("AGENTS.md".into()),
            },
        );
        let ctl = Controller {
            state,
            cmd_tx,
            ui_tx,
            cancel: Arc::new(Notify::new()),
            auto_edits: Arc::new(AtomicBool::new(false)),
            root: std::env::temp_dir(),
            models: test_models(),
            sessions_dir: std::env::temp_dir(),
        };
        (ctl, cmd_rx)
    }

    pub fn test_models() -> ModelControl {
        ModelControl::new(
            harness_substrate::ModelStore::load(
                &std::env::temp_dir()
                    .join(format!("m365-tui-{}", uuid::Uuid::new_v4()))
                    .join("models.json"),
            ),
            vec![],
        )
    }
}
