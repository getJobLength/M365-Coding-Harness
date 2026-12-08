//! Just enough markdown for chat replies: fenced code, headings, bullets,
//! `inline code` and **bold**, wrapped to the pane width.

use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

use super::theme::Theme;

pub fn render(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let width = width.max(8);
    let mut out = Vec::new();
    let mut in_code = false;
    for raw in text.lines() {
        let trimmed = raw.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            if in_code {
                out.push(Line::from(Span::styled("╰─", theme.faint())));
            } else {
                let lang = trimmed.trim_start_matches(['`', '~']).trim();
                let label = if lang.is_empty() {
                    "code".to_string()
                } else {
                    lang.to_string()
                };
                out.push(Line::from(vec![
                    Span::styled("╭─ ", theme.faint()),
                    Span::styled(label, theme.muted()),
                ]));
            }
            in_code = !in_code;
            continue;
        }
        if in_code {
            for chunk in hard_wrap(raw, width.saturating_sub(2)) {
                out.push(Line::from(vec![
                    Span::styled("│ ", theme.faint()),
                    Span::styled(chunk, theme.fg(theme.code)),
                ]));
            }
            continue;
        }
        if let Some(h) = heading(trimmed) {
            out.push(Line::from(Span::styled(
                h.to_string(),
                theme.bold(theme.accent),
            )));
            continue;
        }
        let (prefix, body) = if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            ("• ", rest)
        } else {
            ("", raw)
        };
        if body.trim().is_empty() {
            out.push(Line::default());
            continue;
        }
        let avail = width.saturating_sub(prefix.chars().count()).max(4);
        for (i, piece) in textwrap::wrap(body, avail).into_iter().enumerate() {
            let mut spans = Vec::new();
            if !prefix.is_empty() {
                let p = if i == 0 { prefix } else { "  " };
                spans.push(Span::styled(p.to_string(), theme.fg(theme.accent2)));
            }
            spans.extend(inline(&piece, theme));
            out.push(Line::from(spans));
        }
    }
    out
}

fn heading(line: &str) -> Option<&str> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) && line[hashes..].starts_with(' ') {
        Some(line[hashes..].trim())
    } else {
        None
    }
}

/// Split on `code` and **bold** markers.
pub fn inline(s: &str, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut buf = String::new();
    let mut code = false;
    let mut bold = false;
    let mut chars = s.chars().peekable();
    let flush = |buf: &mut String, spans: &mut Vec<Span<'static>>, code: bool, bold: bool| {
        if buf.is_empty() {
            return;
        }
        let style = if code {
            theme.fg(theme.code)
        } else if bold {
            theme.text().add_modifier(Modifier::BOLD)
        } else {
            theme.text()
        };
        spans.push(Span::styled(std::mem::take(buf), style));
    };
    while let Some(c) = chars.next() {
        if c == '`' {
            flush(&mut buf, &mut spans, code, bold);
            code = !code;
        } else if !code && c == '*' && chars.peek() == Some(&'*') {
            chars.next();
            flush(&mut buf, &mut spans, code, bold);
            bold = !bold;
        } else {
            buf.push(c);
        }
    }
    flush(&mut buf, &mut spans, code, bold);
    spans
}

pub fn hard_wrap(s: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    chars.chunks(width).map(|c| c.iter().collect()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::AURORA;

    fn plain(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn renders_blocks() {
        let md = "# Title\nSome `code` and **bold** text.\n- item one\n```rust\nfn main() {}\n```";
        let out = plain(&render(md, 40, &AURORA));
        assert_eq!(
            out,
            vec![
                "Title",
                "Some code and bold text.",
                "• item one",
                "╭─ rust",
                "│ fn main() {}",
                "╰─",
            ]
        );
    }

    #[test]
    fn wraps_long_lines() {
        let out = render("one two three four five six", 10, &AURORA);
        assert!(out.len() >= 3);
    }
}
