//! Colour themes. "aurora" is the default: deep-night base, a blue→violet
//! accent sweep, teal for activity.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    pub name: &'static str,
    pub accent: (u8, u8, u8),
    pub accent2: (u8, u8, u8),
    pub user: (u8, u8, u8),
    pub active: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub muted: (u8, u8, u8),
    pub faint: (u8, u8, u8),
    pub border: (u8, u8, u8),
    pub ok: (u8, u8, u8),
    pub warn: (u8, u8, u8),
    pub err: (u8, u8, u8),
    pub code: (u8, u8, u8),
    pub on_accent: (u8, u8, u8),
}

pub const AURORA: Theme = Theme {
    name: "aurora",
    accent: (79, 139, 255),
    accent2: (155, 123, 255),
    user: (255, 143, 177),
    active: (46, 196, 182),
    text: (226, 230, 240),
    muted: (138, 146, 166),
    faint: (74, 80, 96),
    border: (58, 63, 80),
    ok: (74, 222, 128),
    warn: (255, 184, 77),
    err: (255, 92, 122),
    code: (190, 210, 255),
    on_accent: (12, 14, 22),
};

pub const PAPER: Theme = Theme {
    name: "paper",
    accent: (36, 99, 235),
    accent2: (124, 58, 237),
    user: (190, 24, 93),
    active: (13, 148, 136),
    text: (30, 34, 44),
    muted: (100, 108, 124),
    faint: (170, 176, 188),
    border: (200, 204, 214),
    ok: (22, 140, 70),
    warn: (180, 110, 0),
    err: (200, 30, 60),
    code: (40, 60, 140),
    on_accent: (255, 255, 255),
};

pub const ALL: [Theme; 2] = [AURORA, PAPER];

pub fn by_name(name: &str) -> Option<Theme> {
    ALL.iter()
        .copied()
        .find(|t| t.name.eq_ignore_ascii_case(name))
}

pub fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

impl Theme {
    pub fn fg(&self, c: (u8, u8, u8)) -> Style {
        Style::default().fg(rgb(c))
    }
    pub fn text(&self) -> Style {
        self.fg(self.text)
    }
    pub fn muted(&self) -> Style {
        self.fg(self.muted)
    }
    pub fn faint(&self) -> Style {
        self.fg(self.faint)
    }
    pub fn bold(&self, c: (u8, u8, u8)) -> Style {
        self.fg(c).add_modifier(Modifier::BOLD)
    }
    pub fn chip(&self, bg: (u8, u8, u8)) -> Style {
        Style::default()
            .fg(rgb(self.on_accent))
            .bg(rgb(bg))
            .add_modifier(Modifier::BOLD)
    }
    pub fn next(&self) -> Theme {
        let i = ALL.iter().position(|t| t.name == self.name).unwrap_or(0);
        ALL[(i + 1) % ALL.len()]
    }
}

fn lerp(a: u8, b: u8, t: f32) -> u8 {
    (a as f32 + (b as f32 - a as f32) * t).round() as u8
}

/// Colour each character along a gradient: our wordmark flair.
pub fn gradient(
    text: &str,
    from: (u8, u8, u8),
    to: (u8, u8, u8),
    bold: bool,
) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len().max(2) - 1;
    chars
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let t = i as f32 / n as f32;
            let mut style = Style::default().fg(Color::Rgb(
                lerp(from.0, to.0, t),
                lerp(from.1, to.1, t),
                lerp(from.2, to.2, t),
            ));
            if bold {
                style = style.add_modifier(Modifier::BOLD);
            }
            Span::styled(c.to_string(), style)
        })
        .collect()
}
