//! Tactile Inline Actions, Chips & Signals (`DESIGN.md` §2.3):
//! [`KeyAction`], [`Kbd`], [`TokenChip`], [`DiffStat`], [`StatusSignal`].

use ratatui::{
    style::{Color, Modifier, Style},
    text::Span,
};

use crate::theme::{Theme, glyph};

/// Semantic hierarchy of an inline 1-row [`KeyAction`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActionVariant {
    Primary,
    #[default]
    Subtle,
    Ghost,
    Danger,
}

/// Interactive state of an inline [`KeyAction`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActionState {
    #[default]
    Rest,
    Focused,
    Busy,
    Disabled,
}

/// 1-row terminal button primitive: `[key] Label` (`DESIGN.md` §2.3 — never a 3-row box).
#[derive(Clone, Copy, Debug)]
pub struct KeyAction<'a> {
    pub key: &'a str,
    pub label: &'a str,
    pub variant: ActionVariant,
    pub state: ActionState,
}

impl KeyAction<'_> {
    #[must_use]
    pub fn spans(&self, theme: &Theme, rest_bg: Color) -> Vec<Span<'static>> {
        let focused = self.state == ActionState::Focused;
        let chip_bg = if focused && theme.has_surface_fills() {
            theme.plane.soft
        } else {
            rest_bg
        };

        if self.state == ActionState::Disabled {
            return vec![Span::styled(
                format!("[{}] {}", self.key, self.label),
                theme.faint_on(rest_bg),
            )];
        }
        if self.state == ActionState::Busy {
            return vec![Span::styled(
                format!("{} {}", glyph::PULSE, self.label),
                Style::default().fg(theme.accent.focus).bg(chip_bg),
            )];
        }

        let key_fg = match self.variant {
            ActionVariant::Primary => theme.accent.focus,
            ActionVariant::Subtle => theme.ink.primary,
            ActionVariant::Ghost => theme.ink.muted,
            ActionVariant::Danger => theme.accent.danger,
        };
        // At rest, never give `Primary` a fake selection pill or bright selected
        // label so an unselected option cannot masquerade as pre-selected.
        let label_fg = if focused {
            if theme.has_surface_fills() {
                theme.ink.primary
            } else {
                key_fg
            }
        } else {
            match self.variant {
                ActionVariant::Danger => theme.accent.danger,
                ActionVariant::Primary | ActionVariant::Subtle => theme.ink.secondary,
                ActionVariant::Ghost => theme.ink.muted,
            }
        };
        let pad = if focused { " " } else { "" };
        let mut key_style = Style::default()
            .fg(key_fg)
            .bg(chip_bg)
            .add_modifier(Modifier::BOLD);
        let mut label_style = Style::default().fg(label_fg).bg(chip_bg);
        if focused {
            if theme.has_surface_fills() {
                label_style = label_style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
            } else {
                key_style = key_style.add_modifier(Modifier::REVERSED);
                label_style = label_style.add_modifier(Modifier::BOLD | Modifier::REVERSED);
            }
        }
        vec![
            Span::styled(format!("{pad}[{}]", self.key), key_style),
            Span::styled(format!(" {}{pad}", self.label), label_style),
        ]
    }
}

/// Compact inline keyboard shortcut hint (`^S`, `Esc`, `Shift+Tab`).
#[derive(Clone, Copy, Debug)]
pub struct Kbd<'a> {
    pub chord: &'a str,
    pub label: &'a str,
}

impl Kbd<'_> {
    #[cfg(test)]
    #[must_use]
    pub fn spans(&self, theme: &Theme, bg: Color) -> Vec<Span<'static>> {
        vec![
            Span::styled(self.chord.to_owned(), theme.secondary_on(bg)),
            Span::styled(format!(" {}", self.label), theme.muted_on(bg)),
        ]
    }
}

/// Atomic highlighted token inside `Composer` or `SurfaceBlock` (`@path:line`, `/cmd`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenChip<'a> {
    Plain(&'a str),
    FileMention(&'a str),
    SlashCommand(&'a str),
}

/// Splits one line of prompt/composer text into [`TokenChip`] spans so `@path(:line)`
/// and leading `/command` tokens render in `accent.focus`.
#[must_use]
pub fn tokenize_inline_chips(line: &str, is_first_line: bool) -> Vec<TokenChip<'_>> {
    if line.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = 0usize;

    if is_first_line && line.starts_with('/') {
        let end = line
            .char_indices()
            .skip(1)
            .find_map(|(i, c)| c.is_whitespace().then_some(i))
            .unwrap_or(line.len());
        if end > 1 {
            out.push(TokenChip::SlashCommand(&line[..end]));
            cursor = end;
        }
    }

    let bytes = line.as_bytes();
    let mut plain_start = cursor;
    while cursor < bytes.len() {
        let at_boundary = cursor == 0 || line[..cursor].ends_with(char::is_whitespace);
        if bytes[cursor] == b'@' && at_boundary {
            let end = line[cursor + 1..]
                .char_indices()
                .find_map(|(rel, c)| c.is_whitespace().then_some(cursor + 1 + rel))
                .unwrap_or(line.len());
            if end > cursor + 1 {
                if plain_start < cursor {
                    out.push(TokenChip::Plain(&line[plain_start..cursor]));
                }
                out.push(TokenChip::FileMention(&line[cursor..end]));
                cursor = end;
                plain_start = cursor;
                continue;
            }
        }
        let ch_len = line[cursor..].chars().next().map_or(1, char::len_utf8);
        cursor += ch_len;
    }
    if plain_start < line.len() {
        out.push(TokenChip::Plain(&line[plain_start..]));
    }
    out
}

/// Tabular `+add` / `-del` line-change badge (`DESIGN.md` §2.3 — omits `+0`/`-0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffStat {
    pub added: usize,
    pub deleted: usize,
    pub binary: bool,
}

impl DiffStat {
    #[must_use]
    pub const fn from_viewer(stat: crate::widgets::ViewerDiffStat) -> Self {
        Self {
            added: stat.added,
            deleted: stat.deleted,
            binary: stat.binary,
        }
    }

    #[must_use]
    pub fn spans(self, theme: &Theme, bg: Color) -> Vec<Span<'static>> {
        if self.binary {
            return vec![Span::styled("bin", theme.muted_on(bg))];
        }
        let mut out = Vec::new();
        if self.added > 0 {
            out.push(Span::styled(
                format!("+{}", self.added),
                Style::default().fg(theme.accent.positive).bg(bg),
            ));
        }
        if self.deleted > 0 {
            if !out.is_empty() {
                out.push(Span::styled(" ", Style::default().bg(bg)));
            }
            out.push(Span::styled(
                format!("-{}", self.deleted),
                Style::default().fg(theme.accent.danger).bg(bg),
            ));
        }
        out
    }

    #[must_use]
    pub fn width(self) -> usize {
        if self.binary {
            3
        } else {
            let add_w = if self.added > 0 {
                1 + self.added.to_string().len()
            } else {
                0
            };
            let del_w = if self.deleted > 0 {
                1 + self.deleted.to_string().len()
            } else {
                0
            };
            add_w + usize::from(add_w > 0 && del_w > 0) + del_w
        }
    }
}

/// Traveling 3-dot wave (`•••`) aligned with Continue's `.ui-signal-dots`.
///
/// Plain cell text remains `"•••"` on every animation frame while a bright highlight
/// wave glides left-to-right across the three dots (`BOLD` / `DIM` survives `NO_COLOR`).
#[must_use]
pub fn pulse_wave_spans(
    anim_frame: u64,
    accent_fg: Color,
    bg: Color,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let active = usize::try_from(anim_frame % 3).unwrap_or(0);
    let trail = (active + 2) % 3;
    (0..3)
        .map(|idx| {
            let style = if idx == active {
                Style::default()
                    .fg(accent_fg)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD)
            } else if idx == trail {
                theme.muted_on(bg)
            } else {
                theme.faint_on(bg)
            };
            Span::styled("•", style)
        })
        .collect()
}

/// Two-cell breathing terminal prompt (`>_`) aligned with Continue's `.ui-terminal-prompt`.
#[must_use]
pub fn terminal_prompt_spans(
    anim_frame: u64,
    accent_fg: Color,
    bg: Color,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let bright = Style::default()
        .fg(accent_fg)
        .bg(bg)
        .add_modifier(Modifier::BOLD);
    let muted = theme.muted_on(bg);
    let faint = theme.faint_on(bg);
    let (chev_style, cur_style) = match anim_frame % 4 {
        0 => (bright, muted),
        1 => (bright, bright),
        2 => (muted, bright),
        _ => (faint, muted),
    };
    vec![Span::styled(">", chev_style), Span::styled("_", cur_style)]
}

/// Semantic lifecycle signal (`Idle` renders visually silent empty spans!).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatusSignal<'a> {
    #[default]
    Idle,
    Running(&'a str),
    Compacting,
    Waiting(&'a str),
    Unknown(&'a str),
    Failed(&'a str),
    Passed(&'a str),
}

impl StatusSignal<'_> {
    #[cfg(test)]
    #[must_use]
    pub fn spans(&self, theme: &Theme, bg: Color) -> Vec<Span<'static>> {
        self.spans_animated(0, theme, bg)
    }

    #[must_use]
    pub fn spans_animated(&self, anim_frame: u64, theme: &Theme, bg: Color) -> Vec<Span<'static>> {
        match *self {
            Self::Idle => Vec::new(),
            Self::Running(label) => {
                let mut out = pulse_wave_spans(anim_frame, theme.accent.focus, bg, theme);
                if !label.is_empty() {
                    out.push(Span::styled(format!(" {label}"), theme.secondary_on(bg)));
                }
                out
            }
            Self::Compacting => {
                let mut out = pulse_wave_spans(anim_frame, theme.accent.focus, bg, theme);
                out.push(Span::styled(
                    " Compacting",
                    Style::default().fg(theme.accent.focus).bg(bg),
                ));
                out
            }
            Self::Waiting(label) => vec![Span::styled(
                format!("{} {label}", glyph::GATE),
                Style::default().fg(theme.accent.caution).bg(bg),
            )],
            Self::Unknown(label) => vec![Span::styled(
                format!("{} {label}", glyph::UNKNOWN),
                Style::default().fg(theme.accent.caution).bg(bg),
            )],
            Self::Failed(label) => vec![Span::styled(
                format!("{} {label}", glyph::FAIL),
                Style::default().fg(theme.accent.danger).bg(bg),
            )],
            Self::Passed(label) => vec![Span::styled(
                format!("{} {label}", glyph::CHECK),
                Style::default().fg(theme.accent.positive).bg(bg),
            )],
        }
    }
}
