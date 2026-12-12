//! Disclosures & Stream Surfaces (`DESIGN.md` §2.5):
//! [`SurfaceBlock`], [`DisclosureRow`], [`MarkdownProse`].

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use crate::{
    theme::{Theme, glyph},
    ui::{DiffStat, TokenChip, clip_right, display_width, tokenize_inline_chips},
    widgets::{render_markdown_lines_themed, word_wrap},
};

/// Borderless `P2 Soft Fill` block (`N + 0` rows, `1ch` horizontal padding) for
/// sent user prompts (`DESIGN.md` §2.5 — preserves Single Vertical Ruler and
/// highlights inline `@path:line` and `/command` [`TokenChip`]s).
#[derive(Clone, Debug)]
pub struct SurfaceBlock<'a> {
    pub text: &'a str,
}

impl SurfaceBlock<'_> {
    #[must_use]
    pub fn to_lines(&self, width: u16, theme: &Theme) -> Vec<Line<'static>> {
        if width == 0 {
            return Vec::new();
        }
        let fill_bg = theme.plane.canvas;
        let inner_w = width.saturating_sub(3).max(1);
        let wrapped = word_wrap(self.text, inner_w);
        let mut lines = Vec::with_capacity(wrapped.len() + 1);
        let first_prefix = format!("{} ", glyph::LEAD);
        let cont_prefix = "  ";
        let prefix_style = Style::default()
            .fg(theme.accent.focus)
            .bg(fill_bg)
            .add_modifier(Modifier::BOLD);

        for (idx, row) in wrapped.iter().enumerate() {
            let mut spans = vec![Span::styled(
                if idx == 0 {
                    first_prefix.clone()
                } else {
                    cont_prefix.to_owned()
                },
                prefix_style,
            )];

            for chip in tokenize_inline_chips(row, idx == 0) {
                let (txt, style) = match chip {
                    TokenChip::Plain(s) => (s, theme.primary_on(fill_bg, true)),
                    TokenChip::FileMention(s) | TokenChip::SlashCommand(s) => (
                        s,
                        Style::default()
                            .fg(theme.syntax.inline_code)
                            .bg(fill_bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                };
                spans.push(Span::styled(txt.to_owned(), style));
            }
            lines.push(Line::from(spans));
        }
        lines.push(Line::from(""));
        lines
    }
}

/// 1-row foldable disclosure header (`▸`/`▾` + summary + optional `DiffStat` / hint)
/// powering both tool trajectories and borderless `ErrorDisclosure` rows (`DESIGN.md` §2.5).
#[derive(Clone, Debug)]
pub struct DisclosureRow<'a> {
    pub expanded: bool,
    pub lead_override: Option<(&'a str, Color)>,
    pub summary: &'a str,
    pub summary_color: Option<Color>,
    pub diff_stat: Option<DiffStat>,
    pub hint: Option<&'a str>,
    pub bg: Color,
}

impl DisclosureRow<'_> {
    #[must_use]
    pub fn to_line(&self, width: u16, theme: &Theme) -> Line<'static> {
        let total = usize::from(width);
        if total == 0 {
            return Line::from("");
        }
        let caret = if self.expanded {
            glyph::DISCLOSE_OPEN
        } else {
            glyph::DISCLOSE_CLOSED
        };
        let (lead_sym, lead_fg) = self.lead_override.unwrap_or((caret, theme.ink.muted));
        let lead_text = format!("{lead_sym} ");
        let lead_w = display_width(&lead_text);

        let stat_spans = self
            .diff_stat
            .map_or_else(Vec::new, |s| s.spans(theme, self.bg));
        let stat_w = self.diff_stat.map_or(0, DiffStat::width);
        let hint_text = self
            .hint
            .filter(|h| !h.is_empty())
            .map_or_else(String::new, |h| format!("{}{h}", glyph::SEP));
        let hint_w = display_width(&hint_text);

        let show_stat = stat_w > 0 && total > lead_w + stat_w + 12;
        let show_hint = hint_w > 0 && total > lead_w + hint_w + 14;
        let summary_budget = total
            .saturating_sub(
                lead_w
                    + if show_stat { 2 + stat_w } else { 0 }
                    + if show_hint { hint_w } else { 0 },
            )
            .max(1);
        let clipped_summary = clip_right(self.summary, summary_budget);
        let sum_style = self.summary_color.map_or_else(
            || theme.muted_on(self.bg),
            |fg| Style::default().fg(fg).bg(self.bg),
        );

        let mut spans = vec![
            Span::styled(lead_text, Style::default().fg(lead_fg).bg(self.bg)),
            Span::styled(clipped_summary, sum_style),
        ];
        if show_stat {
            spans.push(Span::styled("  ", Style::default().bg(self.bg)));
            spans.extend(stat_spans);
        }
        if show_hint {
            spans.push(Span::styled(hint_text, theme.faint_on(self.bg)));
        }
        Line::from(spans)
    }
}

/// Streaming-safe themed Markdown prose surface (`DESIGN.md` §2.5).
#[derive(Clone, Copy, Debug)]
pub struct MarkdownProse<'a> {
    pub text: &'a str,
}

impl MarkdownProse<'_> {
    #[must_use]
    pub fn to_lines(&self, width: u16, theme: &Theme) -> Vec<Line<'static>> {
        render_markdown_lines_themed(self.text, width, theme)
    }
}
