//! Drawing. Layout: wordmark header, conversation (+ sidebar), composer,
//! status bar. Approvals open as a modal card over the conversation.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block as Frame_, BorderType, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};

use super::markdown;
use super::state::{AppState, Block, ToolStatus};
use super::theme::{Theme, gradient, rgb};
use harness_core::ApprovalKind;

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SIDEBAR_WIDTH: u16 = 34;
const GUTTER: &str = "▍ ";

pub fn draw(f: &mut Frame, s: &mut AppState) {
    let area = f.area();
    let composer_width = area.width.saturating_sub(4) as usize;
    let (rows, _) = s.composer.layout(composer_width);
    let composer_h = (rows.len().clamp(1, 8) + 2) as u16;

    let [header, body, composer, status] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(composer_h),
        Constraint::Length(1),
    ])
    .areas(area);

    draw_header(f, header, s);
    let show_sidebar = s.sidebar && area.width >= 96;
    let (chat, side) = if show_sidebar {
        let [c, sb] = Layout::horizontal([Constraint::Min(40), Constraint::Length(SIDEBAR_WIDTH)])
            .areas(body);
        (c, Some(sb))
    } else {
        (body, None)
    };
    draw_conversation(f, chat, s);
    if let Some(sb) = side {
        draw_sidebar(f, sb, s);
    }
    draw_composer(f, composer, s);
    draw_status(f, status, s);
    draw_popup(f, composer, s);
    if s.session_picker.is_some() {
        draw_session_picker(f, chat, s);
    }
    if s.model_picker.is_some() {
        draw_model_picker(f, chat, s);
    }
    if s.approval.is_some() {
        draw_approval(f, chat, s);
    }
}

fn draw_header(f: &mut Frame, area: Rect, s: &AppState) {
    let t = &s.theme;
    let mut left = vec![Span::raw(" ")];
    left.extend(gradient("◈ m365", t.accent, t.accent2, true));
    left.push(Span::styled(" harness", t.bold(t.text)));
    let mut right = vec![Span::styled(s.session.repo.clone(), t.text())];
    if let Some(b) = &s.session.branch {
        right.push(Span::styled(format!("  ⎇ {b}"), t.muted()));
    }
    right.push(Span::raw(" "));
    f.render_widget(Paragraph::new(Line::from(left)), area);
    f.render_widget(Paragraph::new(Line::from(right)).right_aligned(), area);
}

const LOGO: [&str; 3] = [
    "┏━┳━┓ ╺━┓ ┏━╸ ┏━╸",
    "┃ ┃ ┃ ╺━┫ ┣━┓ ┗━┓",
    "╹ ╹ ╹ ╺━┛ ┗━┛ ╺━┛",
];

fn splash(t: &Theme, height: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let top_pad = height.saturating_sub(11) / 2;
    for _ in 0..top_pad {
        lines.push(Line::default());
    }
    for (i, row) in LOGO.iter().enumerate() {
        let mut spans = gradient(row, t.accent, t.user, true);
        if i == 1 {
            spans.push(Span::styled("  harness", t.bold(t.text)));
        } else {
            spans.push(Span::raw("         "));
        }
        lines.push(Line::from(spans).centered());
    }
    lines.push(Line::default());
    lines.push(
        Line::from(Span::styled(
            "Copilot-powered coding, right in your terminal.",
            t.muted(),
        ))
        .centered(),
    );
    lines.push(Line::default());
    let tip = |k: &str, d: &str| {
        Line::from(vec![
            Span::styled(format!("{k:>8}  "), t.bold(t.accent2)),
            Span::styled(format!("{d:<28}"), t.muted()),
        ])
        .centered()
    };
    lines.push(tip("/", "commands"));
    lines.push(tip("!", "run a shell command yourself"));
    lines.push(tip("esc", "stop copilot"));
    lines.push(tip("ctrl+b", "toggle the sidebar"));
    lines
}

pub fn conversation_lines(s: &AppState, width: usize) -> Vec<Line<'static>> {
    let t = &s.theme;
    let inner = width.saturating_sub(GUTTER.chars().count() + 1).max(10);
    let mut out: Vec<Line<'static>> = Vec::new();
    let spin = SPINNER[(s.tick as usize) % SPINNER.len()];

    for (i, block) in s.blocks.iter().enumerate() {
        let next_is_tool = matches!(s.blocks.get(i + 1), Some(Block::Tool { .. }));
        match block {
            Block::User(text) => {
                out.push(Line::from(vec![
                    Span::styled(GUTTER, t.fg(t.user)),
                    Span::styled("you", t.bold(t.user)),
                ]));
                for raw in text.lines() {
                    for piece in textwrap::wrap(raw, inner) {
                        out.push(Line::from(vec![
                            Span::styled(GUTTER, t.fg(t.user)),
                            Span::styled(piece.into_owned(), t.text()),
                        ]));
                    }
                }
                out.push(Line::default());
            }
            Block::Assistant { text, done } => {
                let mut head = vec![
                    Span::styled(GUTTER, t.fg(t.accent)),
                    Span::styled("copilot", t.bold(t.accent)),
                ];
                if !done && s.busy() {
                    head.push(Span::styled(format!("  {spin}"), t.fg(t.active)));
                }
                out.push(Line::from(head));
                let mut body = markdown::render(text, inner, t);
                if !done
                    && s.busy()
                    && (s.tick / 4).is_multiple_of(2)
                    && let Some(last) = body.last_mut()
                {
                    last.spans.push(Span::styled("▌", t.fg(t.active)));
                }
                for line in body {
                    let mut spans = vec![Span::styled(GUTTER, t.fg(t.accent))];
                    spans.extend(line.spans);
                    out.push(Line::from(spans));
                }
                out.push(Line::default());
            }
            Block::Tool {
                name,
                summary,
                status,
            } => {
                let (icon, icon_style) = match status {
                    ToolStatus::Running => (spin.to_string(), t.fg(t.active)),
                    ToolStatus::Ok(_) => ("✓".into(), t.fg(t.ok)),
                    ToolStatus::Err(_) => ("✗".into(), t.fg(t.err)),
                };
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(icon, icon_style),
                    Span::raw(" "),
                    Span::styled(name.clone(), t.bold(t.accent2)),
                    Span::raw("  "),
                    Span::styled(
                        clip(summary, inner.saturating_sub(name.len() + 4)),
                        t.muted(),
                    ),
                ]));
                match status {
                    ToolStatus::Ok(o) if !o.is_empty() => out.push(Line::from(vec![
                        Span::styled("    ╰ ", t.faint()),
                        Span::styled(clip(o, inner.saturating_sub(4)), t.faint()),
                    ])),
                    ToolStatus::Err(e) => out.push(Line::from(vec![
                        Span::styled("    ╰ ", t.faint()),
                        Span::styled(clip(e, inner.saturating_sub(4)), t.fg(t.err)),
                    ])),
                    _ => {}
                }
                if !next_is_tool {
                    out.push(Line::default());
                }
            }
            Block::Notice(n) => {
                out.push(Line::from(Span::styled(
                    format!("  · {n}"),
                    t.faint().add_modifier(Modifier::ITALIC),
                )));
                out.push(Line::default());
            }
            Block::Error(e) => {
                for (j, piece) in textwrap::wrap(e, inner).into_iter().enumerate() {
                    let p = if j == 0 { "  ✗ " } else { "    " };
                    out.push(Line::from(Span::styled(format!("{p}{piece}"), t.fg(t.err))));
                }
                out.push(Line::default());
            }
            Block::Diff(diff) => {
                for l in diff.lines() {
                    let style = if l.starts_with("+++") || l.starts_with("---") {
                        t.bold(t.text)
                    } else if l.starts_with('+') {
                        t.fg(t.ok)
                    } else if l.starts_with('-') {
                        t.fg(t.err)
                    } else if l.starts_with("@@") {
                        t.fg(t.accent2)
                    } else {
                        t.muted()
                    };
                    for piece in markdown::hard_wrap(l, inner.saturating_sub(2)) {
                        out.push(Line::from(Span::styled(format!("  {piece}"), style)));
                    }
                }
                out.push(Line::default());
            }
            Block::Shell {
                command,
                output,
                ok,
            } => {
                let icon = match ok {
                    None => Span::styled(spin.to_string(), t.fg(t.active)),
                    Some(true) => Span::styled("$", t.bold(t.active)),
                    Some(false) => Span::styled("$", t.bold(t.err)),
                };
                out.push(Line::from(vec![
                    Span::raw("  "),
                    icon,
                    Span::raw(" "),
                    Span::styled(command.clone(), t.bold(t.text)),
                ]));
                let lines: Vec<&str> = output.lines().collect();
                let shown = lines.len().min(40);
                for l in &lines[..shown] {
                    for piece in markdown::hard_wrap(l, inner.saturating_sub(2)) {
                        out.push(Line::from(Span::styled(format!("    {piece}"), t.muted())));
                    }
                }
                if lines.len() > shown {
                    out.push(Line::from(Span::styled(
                        format!("    … {} more lines", lines.len() - shown),
                        t.faint(),
                    )));
                }
                out.push(Line::default());
            }
        }
    }
    out
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

fn draw_conversation(f: &mut Frame, area: Rect, s: &mut AppState) {
    let t = s.theme;
    let area = area.inner(Margin {
        horizontal: 1,
        vertical: 0,
    });
    if s.blocks.is_empty() {
        f.render_widget(Paragraph::new(splash(&t, area.height)), area);
        return;
    }
    let lines = conversation_lines(s, area.width as usize);
    let total = lines.len();
    let view = area.height as usize;
    let max_scroll = total.saturating_sub(view);
    s.scroll_from_bottom = s.scroll_from_bottom.min(max_scroll);
    let top = max_scroll - s.scroll_from_bottom;
    f.render_widget(Paragraph::new(lines).scroll((top as u16, 0)), area);
    if total > view {
        let mut sb = ScrollbarState::new(max_scroll).position(top);
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(Some(" "))
                .thumb_style(t.faint()),
            area,
            &mut sb,
        );
    }
    if s.scroll_from_bottom > 0 {
        let hint = Line::from(Span::styled(
            " ↓ new output below · end to follow ",
            t.chip(t.accent2),
        ));
        let w = 36.min(area.width);
        let r = Rect {
            x: area.x + area.width.saturating_sub(w) / 2,
            y: area.y + area.height.saturating_sub(1),
            width: w,
            height: 1,
        };
        f.render_widget(Paragraph::new(hint).centered(), r);
    }
}

fn section(t: &Theme, title: &str) -> Line<'static> {
    Line::from(Span::styled(
        title.to_string(),
        t.faint().add_modifier(Modifier::BOLD),
    ))
}

fn meter(t: &Theme, used: usize, max: usize, width: usize) -> Line<'static> {
    let ratio = if max == 0 {
        0.0
    } else {
        (used as f64 / max as f64).min(1.0)
    };
    let filled = (ratio * width as f64).round() as usize;
    let color = if ratio < 0.6 {
        t.ok
    } else if ratio < 0.85 {
        t.warn
    } else {
        t.err
    };
    Line::from(vec![
        Span::styled("━".repeat(filled), t.fg(color)),
        Span::styled("━".repeat(width.saturating_sub(filled)), t.fg(t.border)),
    ])
}

fn human(n: usize) -> String {
    if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

fn draw_sidebar(f: &mut Frame, area: Rect, s: &AppState) {
    let t = &s.theme;
    let block = Frame_::default()
        .borders(ratatui::widgets::Borders::LEFT)
        .border_style(t.fg(t.border))
        .padding(ratatui::widgets::Padding::new(2, 1, 0, 0));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let w = inner.width as usize;

    let mut lines = vec![
        section(t, "SESSION"),
        Line::from(Span::styled(clip(&s.session.repo, w), t.bold(t.text))),
    ];
    if let Some(b) = &s.session.branch {
        lines.push(Line::from(Span::styled(
            clip(&format!("⎇ {b}"), w),
            t.muted(),
        )));
    }
    lines.push(Line::from(Span::styled(
        clip(&s.session.workdir, w),
        t.faint(),
    )));
    if let Some(r) = &s.session.rules {
        lines.push(Line::from(Span::styled(
            clip(&format!("rules: {r}"), w),
            t.faint(),
        )));
    }
    lines.push(Line::default());

    let (used, max) = s.tokens;
    let pct = (used * 100).checked_div(max).unwrap_or(0);
    lines.push(section(t, "CONTEXT"));
    lines.push(meter(t, used, max, w));
    lines.push(Line::from(vec![
        Span::styled(
            format!("{} / {} tokens", human(used), human(max)),
            t.muted(),
        ),
        Span::styled(format!("  {pct}%"), t.faint()),
    ]));
    if s.summarized > 0 {
        lines.push(Line::from(Span::styled(
            format!("{} older steps summarised", s.summarized),
            t.faint(),
        )));
    }
    lines.push(Line::default());

    lines.push(section(t, "COPILOT"));
    lines.push(Line::from(vec![
        Span::styled("◆ ", t.fg(t.accent2)),
        Span::styled(clip(&s.model, w.saturating_sub(2)), t.bold(t.text)),
    ]));
    if let Some(l) = &s.learning {
        lines.push(Line::from(Span::styled(
            clip(&format!("learning {l}…"), w),
            t.fg(t.active),
        )));
    }
    if let Some(u) = &s.logged_in_as {
        lines.push(Line::from(Span::styled(clip(u, w), t.text())));
    }
    lines.push(match s.token_secs_left {
        Some(secs) if secs > 600 => Line::from(vec![
            Span::styled("● ", t.fg(t.ok)),
            Span::styled(format!("token {} min left", secs / 60), t.muted()),
        ]),
        Some(secs) if secs > 0 => Line::from(vec![
            Span::styled("● ", t.fg(t.warn)),
            Span::styled(format!("token {} min left", secs / 60), t.fg(t.warn)),
        ]),
        Some(_) => Line::from(vec![
            Span::styled("● ", t.fg(t.err)),
            Span::styled("token expired", t.fg(t.err)),
        ]),
        None => Line::from(vec![
            Span::styled("● ", t.fg(t.muted)),
            Span::styled("expiry unknown", t.muted()),
        ]),
    });
    lines.push(Line::default());

    lines.push(section(t, "FILES CHANGED"));
    if s.files_touched.is_empty() {
        lines.push(Line::from(Span::styled("none yet", t.faint())));
    } else {
        for p in s.files_touched.iter().take(10) {
            lines.push(Line::from(vec![
                Span::styled("± ", t.fg(t.warn)),
                Span::styled(clip(p, w.saturating_sub(2)), t.text()),
            ]));
        }
        if s.files_touched.len() > 10 {
            lines.push(Line::from(Span::styled(
                format!("+{} more", s.files_touched.len() - 10),
                t.faint(),
            )));
        }
    }
    f.render_widget(Paragraph::new(lines), inner);

    let keys = Line::from(vec![
        Span::styled("theme ", t.faint()),
        Span::styled(t.name, t.muted()),
    ]);
    let bottom = Rect {
        y: inner.y + inner.height.saturating_sub(1),
        height: 1,
        ..inner
    };
    f.render_widget(Paragraph::new(keys), bottom);
}

fn draw_composer(f: &mut Frame, area: Rect, s: &AppState) {
    let t = &s.theme;
    let (border, title) = if s.approval.is_some() {
        (
            t.warn,
            Line::from(Span::styled(
                " waiting for your answer above ",
                t.fg(t.warn),
            )),
        )
    } else if let Some(since) = s.busy_since {
        let secs = since.elapsed().as_secs();
        let spin = SPINNER[(s.tick as usize) % SPINNER.len()];
        (
            t.active,
            Line::from(vec![
                Span::styled(format!(" {spin} copilot is working "), t.fg(t.active)),
                Span::styled(format!("{secs}s · esc to stop "), t.faint()),
            ]),
        )
    } else {
        (
            t.accent,
            Line::from(Span::styled(" message ", t.fg(t.accent))),
        )
    };
    let block = Frame_::bordered()
        .border_type(BorderType::Rounded)
        .border_style(t.fg(border))
        .title(title)
        .padding(ratatui::widgets::Padding::horizontal(1));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if s.composer.is_empty() {
        let placeholder = if s.busy() {
            "type ahead; it sends when copilot is done"
        } else {
            "Ask copilot to build, fix or explain something…   / commands   ! shell"
        };
        f.render_widget(Paragraph::new(Span::styled(placeholder, t.faint())), inner);
        if s.approval.is_none() {
            f.set_cursor_position((inner.x, inner.y));
        }
        return;
    }
    let (rows, (crow, ccol)) = s.composer.layout(inner.width as usize);
    let view = inner.height as usize;
    let first = crow.saturating_sub(view.saturating_sub(1));
    let lines: Vec<Line> = rows
        .iter()
        .skip(first)
        .take(view)
        .map(|r| {
            if r.starts_with('/') || r.starts_with('!') {
                Line::from(Span::styled(r.clone(), t.bold(t.accent2)))
            } else {
                Line::from(Span::styled(r.clone(), t.text()))
            }
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
    if s.approval.is_none() {
        f.set_cursor_position((inner.x + ccol as u16, inner.y + (crow - first) as u16));
    }
}

fn draw_status(f: &mut Frame, area: Rect, s: &AppState) {
    let t = &s.theme;
    let chip = if s.approval.is_some() {
        Span::styled(" APPROVE ", t.chip(t.warn))
    } else if s.busy() {
        Span::styled(" WORKING ", t.chip(t.active))
    } else {
        Span::styled(" READY ", t.chip(t.accent))
    };
    let (used, max) = s.tokens;
    let pct = (used * 100).checked_div(max).unwrap_or(0);
    let token = match s.token_secs_left {
        Some(x) if x > 0 => format!("token {}m", x / 60),
        Some(_) => "token expired".into(),
        None => "token ?".into(),
    };
    let left = Line::from(vec![
        chip,
        Span::styled(format!(" ◆ {}", s.model), t.fg(t.accent2)),
        Span::styled("  ·  ", t.faint()),
        Span::styled(format!("ctx {pct}%"), t.muted()),
        Span::styled("  ·  ", t.faint()),
        Span::styled(
            token,
            if s.token_secs_left.is_some_and(|x| x < 600) {
                t.fg(t.warn)
            } else {
                t.muted()
            },
        ),
    ]);
    let key = |k: &str, d: &str| {
        vec![
            Span::styled(k.to_string(), t.fg(t.text)),
            Span::styled(format!(" {d}  "), t.faint()),
        ]
    };
    // Most important last, so the front is dropped first when space is short.
    let mut hints: Vec<(&str, &str)> = vec![("shift+enter", "newline"), ("f2", "model")];
    hints.push(if s.busy() {
        ("esc", "stop")
    } else {
        ("enter", "send")
    });
    hints.extend([("ctrl+p", "commands"), ("ctrl+c", "quit")]);
    let room = (area.width as usize).saturating_sub(left.width() + 2);
    let width = |h: &[(&str, &str)]| h.iter().map(|(k, d)| k.len() + d.len() + 3).sum::<usize>();
    while !hints.is_empty() && width(&hints) > room {
        hints.remove(0);
    }
    if s.busy() {
        hints.retain(|(k, _)| *k != "shift+enter");
    }
    let mut right = Vec::new();
    for (k, d) in hints {
        right.extend(key(k, d));
    }
    f.render_widget(Paragraph::new(left), area);
    f.render_widget(Paragraph::new(Line::from(right)).right_aligned(), area);
}

fn draw_popup(f: &mut Frame, composer: Rect, s: &mut AppState) {
    let matches = s.popup_matches();
    if matches.is_empty() {
        return;
    }
    let t = s.theme;
    s.popup_index = s.popup_index.min(matches.len() - 1);
    let h = matches.len() as u16 + 2;
    let w = 52.min(composer.width);
    let area = Rect {
        x: composer.x + 1,
        y: composer.y.saturating_sub(h),
        width: w,
        height: h,
    };
    let lines: Vec<Line> = matches
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let sel = i == s.popup_index;
            let style = if sel {
                Style::default().bg(rgb(t.border))
            } else {
                Style::default()
            };
            Line::from(vec![
                Span::styled(
                    format!(" {:<10}", c.name),
                    t.bold(if sel { t.accent2 } else { t.text }).patch(style),
                ),
                Span::styled(format!("{:<38}", c.help), t.muted().patch(style)),
            ])
        })
        .collect();
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(lines).block(
            Frame_::bordered()
                .border_type(BorderType::Rounded)
                .border_style(t.fg(t.accent2))
                .title(Span::styled(" commands · tab to complete ", t.faint())),
        ),
        area,
    );
}

fn draw_model_picker(f: &mut Frame, over: Rect, s: &mut AppState) {
    let t = s.theme;
    let current = s.model.clone();
    let Some(p) = s.model_picker.as_mut() else {
        return;
    };
    p.index = p.index.min(p.rows.len().saturating_sub(1));
    let w = 64.min(over.width.saturating_sub(2));
    let name_w = 18usize;
    let desc_w = (w as usize).saturating_sub(name_w + 6);
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::default());
    for (i, r) in p.rows.iter().enumerate() {
        let sel = i == p.index;
        let bg = if sel {
            Style::default().bg(rgb(t.border))
        } else {
            Style::default()
        };
        let mark = if r.name == current { "● " } else { "  " };
        lines.push(Line::from(vec![
            Span::styled(format!(" {mark}"), t.fg(t.ok).patch(bg)),
            Span::styled(
                format!("{:<name_w$}", clip(&r.name, name_w)),
                t.bold(if sel { t.accent2 } else { t.text }).patch(bg),
            ),
            Span::styled(
                format!("{:<desc_w$}", clip(&r.description, desc_w)),
                t.muted().patch(bg),
            ),
        ]));
    }
    if p.rows.len() < 3 {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "  Learn the models your tenant offers: press l, name it,",
            t.faint(),
        )));
        lines.push(Line::from(Span::styled(
            "  then pick it in the Copilot web app and send a message.",
            t.faint(),
        )));
    }
    let h = (lines.len() as u16 + 3).min(over.height);
    let area = Rect {
        x: over.x + (over.width.saturating_sub(w)) / 2,
        y: over.y + (over.height.saturating_sub(h)) / 3,
        width: w,
        height: h,
    };
    let key = |k: &str, d: &str| {
        vec![
            Span::styled(format!(" {k} "), t.chip(t.accent2)),
            Span::styled(format!(" {d}  "), t.muted()),
        ]
    };
    let mut footer = vec![Span::raw(" ")];
    footer.extend(key("↑↓", "move"));
    footer.extend(key("enter", "use"));
    footer.extend(key("l", "learn new"));
    footer.extend(key("esc", "close"));
    let block = Frame_::bordered()
        .border_type(BorderType::Rounded)
        .border_style(t.fg(t.accent2))
        .title(Span::styled(" ◆ copilot model ", t.bold(t.accent2)))
        .title_bottom(Line::from(footer));
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_session_picker(f: &mut Frame, over: Rect, s: &mut AppState) {
    let t = s.theme;
    let Some(p) = s.session_picker.as_mut() else {
        return;
    };
    p.index = p.index.min(p.rows.len().saturating_sub(1));
    let w = 76.min(over.width.saturating_sub(2));
    let when_w = 13usize;
    let title_w = (w as usize).saturating_sub(when_w + 6);
    // Keep the selection in view.
    let visible = (over.height as usize).saturating_sub(5).max(1);
    let first = p.index.saturating_sub(visible.saturating_sub(1));
    let mut lines: Vec<Line> = vec![Line::default()];
    for (i, r) in p.rows.iter().enumerate().skip(first).take(visible) {
        let sel = i == p.index;
        let bg = if sel {
            Style::default().bg(rgb(t.border))
        } else {
            Style::default()
        };
        let title = if r.title.is_empty() {
            "(untitled)"
        } else {
            &r.title
        };
        lines.push(Line::from(vec![
            Span::styled("  ", bg),
            Span::styled(
                format!("{:<title_w$}", clip(title, title_w)),
                t.bold(if sel { t.accent2 } else { t.text }).patch(bg),
            ),
            Span::styled(
                format!("{:>when_w$}  ", crate::sessions::ago(r.updated)),
                t.muted().patch(bg),
            ),
        ]));
    }
    let h = (lines.len() as u16 + 3).min(over.height);
    let area = Rect {
        x: over.x + (over.width.saturating_sub(w)) / 2,
        y: over.y + (over.height.saturating_sub(h)) / 3,
        width: w,
        height: h,
    };
    let key = |k: &str, d: &str| {
        vec![
            Span::styled(format!(" {k} "), t.chip(t.accent2)),
            Span::styled(format!(" {d}  "), t.muted()),
        ]
    };
    let mut footer = vec![Span::raw(" ")];
    footer.extend(key("↑↓", "move"));
    footer.extend(key("enter", "continue"));
    footer.extend(key("esc", "close"));
    let block = Frame_::bordered()
        .border_type(BorderType::Rounded)
        .border_style(t.fg(t.accent2))
        .title(Span::styled(" ◆ resume a session ", t.bold(t.accent2)))
        .title_bottom(Line::from(footer));
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_approval(f: &mut Frame, over: Rect, s: &mut AppState) {
    let t = s.theme;
    let Some(p) = s.approval.as_mut() else { return };
    let mut body: Vec<Line> = Vec::new();
    match p.request.kind {
        ApprovalKind::Shell => {
            body.push(Line::default());
            body.push(Line::from(vec![
                Span::styled("  $ ", t.bold(t.active)),
                Span::styled(p.request.summary.clone(), t.bold(t.text)),
            ]));
            body.push(Line::default());
            body.push(Line::from(Span::styled(
                "  Runs in the repository root. Output goes back to Copilot.",
                t.muted(),
            )));
        }
        ApprovalKind::External => {
            body.push(Line::default());
            body.push(Line::from(vec![
                Span::styled("  ⚙ ", t.bold(t.active)),
                Span::styled(p.request.summary.clone(), t.bold(t.text)),
            ]));
            for l in p.request.preview.as_deref().unwrap_or("").lines() {
                body.push(Line::from(Span::styled(format!("    {l}"), t.muted())));
            }
            body.push(Line::default());
            body.push(Line::from(Span::styled(
                "  Calls an MCP server tool. Its result goes back to Copilot.",
                t.muted(),
            )));
        }
        ApprovalKind::Edit => {
            for l in p.request.preview.as_deref().unwrap_or("").lines() {
                let style = if l.starts_with("+++") || l.starts_with("---") {
                    t.bold(t.muted)
                } else if l.starts_with('+') {
                    t.fg(t.ok)
                } else if l.starts_with('-') {
                    t.fg(t.err)
                } else if l.starts_with("@@") {
                    t.fg(t.accent2)
                } else {
                    t.muted()
                };
                body.push(Line::from(Span::styled(format!(" {l}"), style)));
            }
        }
    }
    let w = (over.width as f32 * 0.9) as u16;
    let max_h = (over.height as f32 * 0.85) as u16;
    let h = (body.len() as u16 + 4).clamp(8, max_h.max(8));
    let area = Rect {
        x: over.x + (over.width.saturating_sub(w)) / 2,
        y: over.y + (over.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    };
    let title = match p.request.kind {
        ApprovalKind::Edit => format!(" ✎ {} ", p.request.summary),
        ApprovalKind::Shell => " ▶ run this command? ".to_string(),
        ApprovalKind::External => " ⚙ call this tool? ".to_string(),
    };
    let footer = if let Some(reason) = &p.reason {
        Line::from(vec![
            Span::styled(" why not: ", t.fg(t.warn)),
            Span::styled(reason.clone(), t.text()),
            Span::styled("▌", t.fg(t.warn)),
            Span::styled("   enter send · esc back ", t.faint()),
        ])
    } else {
        let key = |k: &str, d: &str, c: (u8, u8, u8)| {
            vec![
                Span::styled(format!(" {k} "), t.chip(c)),
                Span::styled(format!(" {d}  "), t.muted()),
            ]
        };
        let mut v = vec![Span::raw(" ")];
        v.extend(key(
            "y",
            if p.request.kind == ApprovalKind::Edit {
                "apply"
            } else {
                "run"
            },
            t.ok,
        ));
        v.extend(key("n", "decline", t.err));
        if p.request.kind == ApprovalKind::Edit {
            v.extend(key("a", "apply all edits", t.accent));
        }
        v.extend(key("r", "decline with reason", t.warn));
        Line::from(v)
    };
    let block = Frame_::bordered()
        .border_type(BorderType::Rounded)
        .border_style(t.fg(t.warn))
        .title(Span::styled(title, t.bold(t.warn)))
        .title_bottom(footer);
    let inner = block.inner(area);
    let max_scroll = (body.len() as u16).saturating_sub(inner.height);
    p.scroll = p.scroll.min(max_scroll);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(body).scroll((p.scroll, 0)).block(block),
        area,
    );
}
