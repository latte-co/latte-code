//! Input Cockpit & Filter (`DESIGN.md` §2.7):
//! [`Composer`], [`ComposerState`], [`FilterInput`], [`QueueBar`].

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use crate::{
    theme::{Theme, glyph},
    ui::{TokenChip, clip_right, display_width, tokenize_inline_chips},
};

/// Visual posture of the bottom [`Composer`] (`DESIGN.md` §2.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerState {
    /// Focused normal prompt authoring (`accent.focus` Glacier Slate Blue border).
    Focused,
    /// Unfocused (e.g. Right Pane or transcript navigation holds focus; `ink.border` border).
    Unfocused,
    /// High-autonomy `Full-auto` or active `SafetyTray` (`accent.caution` Amber border).
    Caution,
    /// Answering a structured `WaitingInput` question (`accent.focus` border + `[Answer ›]` lead).
    AnsweringQuestion,
    /// Locked while submitting or blocked on a safety gate.
    Locked,
}

/// Sole permanent `╭─╮` `P3` frame on screen (`DESIGN.md` §1.1 & §2.7 — zero inner
/// horizontal divider rule; inline `@path` / `/cmd` [`TokenChip`] coloring).
#[derive(Clone, Debug)]
pub struct Composer<'a> {
    pub rows: &'a [String],
    pub placeholder: Option<&'a str>,
    pub state: ComposerState,
    pub caret: Option<(usize, usize)>,
}

impl Composer<'_> {
    /// Renders the `Composer` box into `area` (`height >= 3` draws rounded `╭─╮`;
    /// ultra-small viewports degrade gracefully without panicking) and returns the
    /// visible hardware cursor `(x, y)` when `caret` is `Some`.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) -> Option<(u16, u16)> {
        if area.width == 0 || area.height == 0 {
            return None;
        }
        let framed = area.height >= 3 && area.width >= 12;
        let bg = theme.plane.canvas;
        let border_fg = match self.state {
            ComposerState::Focused | ComposerState::AnsweringQuestion => theme.focus_border(),
            ComposerState::Caution => theme.accent.caution,
            ComposerState::Unfocused | ComposerState::Locked => theme.ink.border,
        };
        let lead_fg = match self.state {
            ComposerState::Focused | ComposerState::AnsweringQuestion => theme.accent.focus,
            ComposerState::Caution => theme.accent.caution,
            ComposerState::Unfocused | ComposerState::Locked => theme.ink.muted,
        };

        let prompt_height = if framed {
            area.height.saturating_sub(2).max(1)
        } else {
            area.height.max(1)
        };
        let lead_first = if framed { " › " } else { "› " };
        let lead_w = display_width(lead_first);
        let lead_cont = " ".repeat(lead_w);
        let inner_cols = if framed {
            usize::from(area.width.saturating_sub(2))
        } else {
            usize::from(area.width)
        };
        let content_cols = inner_cols
            .saturating_sub(lead_w + usize::from(framed))
            .max(1);

        let is_placeholder = self.placeholder.is_some();
        let placeholder_rows;
        let display_rows: &[String] = if let Some(ph) = self.placeholder {
            placeholder_rows = vec![clip_right(ph, content_cols)];
            &placeholder_rows
        } else {
            self.rows
        };
        let visible_start = display_rows
            .len()
            .saturating_sub(usize::from(prompt_height));

        if framed {
            let rule = "─".repeat(usize::from(area.width.saturating_sub(2)));
            let border_style = Style::default().fg(border_fg).bg(theme.plane.canvas);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(format!("╭{rule}╮"), border_style))),
                Rect::new(area.x, area.y, area.width, 1),
            );

            let mut body_lines = Vec::with_capacity(usize::from(prompt_height));
            for row_offset in 0..usize::from(prompt_height) {
                let src_idx = visible_start + row_offset;
                let row_text = display_rows.get(src_idx).map_or("", String::as_str);
                let pfx = if src_idx == 0 {
                    lead_first
                } else {
                    lead_cont.as_str()
                };
                let mut spans = vec![
                    Span::styled("│", Style::default().fg(border_fg).bg(bg)),
                    Span::styled(
                        pfx.to_owned(),
                        Style::default()
                            .fg(lead_fg)
                            .bg(bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                ];
                let used = render_editor_row_spans(
                    &mut spans,
                    row_text,
                    content_cols,
                    is_placeholder,
                    self.caret.is_some(),
                    src_idx == 0,
                    bg,
                    theme,
                );
                let pad = inner_cols.saturating_sub(lead_w + used);
                spans.push(Span::styled(" ".repeat(pad), Style::default().bg(bg)));
                spans.push(Span::styled("│", Style::default().fg(border_fg).bg(bg)));
                body_lines.push(Line::from(spans));
            }
            frame.render_widget(
                Paragraph::new(body_lines).style(Style::default().bg(bg)),
                Rect::new(area.x, area.y + 1, area.width, prompt_height),
            );
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(format!("╰{rule}╯"), border_style))),
                Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1),
            );
        } else {
            let mut body_lines = Vec::with_capacity(usize::from(prompt_height));
            for row_offset in 0..usize::from(prompt_height) {
                let src_idx = visible_start + row_offset;
                let row_text = display_rows.get(src_idx).map_or("", String::as_str);
                let pfx = if src_idx == 0 {
                    lead_first
                } else {
                    lead_cont.as_str()
                };
                let mut spans = vec![Span::styled(
                    pfx.to_owned(),
                    Style::default().fg(lead_fg).bg(bg),
                )];
                let _ = render_editor_row_spans(
                    &mut spans,
                    row_text,
                    content_cols,
                    is_placeholder,
                    self.caret.is_some(),
                    src_idx == 0,
                    bg,
                    theme,
                );
                body_lines.push(Line::from(spans));
            }
            frame.render_widget(
                Paragraph::new(body_lines).style(Style::default().bg(bg)),
                area,
            );
        }

        self.caret.map(|(caret_row, caret_col)| {
            let row_start = self.rows.len().saturating_sub(usize::from(prompt_height));
            let rel_row = u16::try_from(caret_row.saturating_sub(row_start)).unwrap_or(0);
            let rel_col = u16::try_from(caret_col).unwrap_or(0);
            let left_offset = u16::try_from(usize::from(framed) + lead_w).unwrap_or(2);
            let right_guard: u16 = if framed { 2 } else { 1 };
            let cx = area
                .x
                .saturating_add(left_offset)
                .saturating_add(rel_col)
                .min(area.right().saturating_sub(right_guard));
            let prompt_y = if framed { area.y + 1 } else { area.y };
            let cy = prompt_y
                .saturating_add(rel_row)
                .min(prompt_y.saturating_add(prompt_height).saturating_sub(1));
            (cx, cy)
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn render_editor_row_spans(
    spans: &mut Vec<Span<'static>>,
    row_text: &str,
    content_cols: usize,
    is_placeholder: bool,
    has_visible_caret: bool,
    is_first_line: bool,
    bg: Color,
    theme: &Theme,
) -> usize {
    if is_placeholder {
        let pad_caret = usize::from(has_visible_caret && is_first_line && content_cols >= 4);
        let clipped = clip_right(row_text, content_cols.saturating_sub(pad_caret));
        let rendered = if pad_caret == 1 {
            format!(" {clipped}")
        } else {
            clipped
        };
        let w = display_width(&rendered);
        spans.push(Span::styled(rendered, theme.muted_on(bg)));
        return w;
    }
    let clipped = clip_right(row_text, content_cols);
    let mut used = 0usize;
    for chip in tokenize_inline_chips(&clipped, is_first_line) {
        let (txt, style) = match chip {
            TokenChip::Plain(s) => (s, theme.primary_on(bg, false)),
            TokenChip::FileMention(s) | TokenChip::SlashCommand(s) => (
                s,
                Style::default()
                    .fg(theme.syntax.inline_code)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ),
        };
        spans.push(Span::styled(txt.to_owned(), style));
        used += display_width(txt);
    }
    used
}

/// 1-row search/filter header inside [`crate::ui::FloatTray`] (`› Filter… ··· count · Esc`).
#[derive(Clone, Copy, Debug)]
pub struct FilterInput<'a> {
    pub query: &'a str,
    pub placeholder: &'a str,
    pub count_label: Option<&'a str>,
    pub bg: Color,
}

impl FilterInput<'_> {
    #[must_use]
    pub fn to_line(&self, width: u16, theme: &Theme) -> Line<'static> {
        let total = usize::from(width);
        if total == 0 {
            return Line::from("");
        }
        let trail = self
            .count_label
            .map_or_else(|| "Esc".to_owned(), |cnt| format!("{cnt}{}Esc", glyph::SEP));
        let trail_w = display_width(&trail);
        let show_trail = total > trail_w + 10;
        let query_budget = total
            .saturating_sub(3 + if show_trail { trail_w + 2 } else { 1 })
            .max(1);
        let (display_q, q_style) = if self.query.is_empty() {
            (
                clip_right(self.placeholder, query_budget),
                theme.muted_on(self.bg),
            )
        } else {
            (
                clip_right(self.query, query_budget),
                theme.primary_on(self.bg, false),
            )
        };
        let q_w = display_width(&display_q);
        let mut spans = vec![
            Span::styled(
                format!(" {} ", glyph::LEAD),
                Style::default()
                    .fg(theme.accent.focus)
                    .bg(self.bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(display_q, q_style),
        ];
        if show_trail {
            let gap = total.saturating_sub(3 + q_w + trail_w + 1);
            spans.push(Span::styled(" ".repeat(gap), Style::default().bg(self.bg)));
            spans.push(Span::styled(trail, theme.faint_on(self.bg)));
            spans.push(Span::styled(" ", Style::default().bg(self.bg)));
        } else {
            let gap = total.saturating_sub(3 + q_w);
            spans.push(Span::styled(" ".repeat(gap), Style::default().bg(self.bg)));
        }
        Line::from(spans)
    }
}

/// 1-row queued follow-up strip rendered directly above `Composer` when non-empty
/// (`DESIGN.md` §2.7 — collapses to `0` rows when idle).
#[derive(Clone, Copy, Debug)]
pub struct QueueBar<'a> {
    pub prompt_preview: &'a str,
    pub hint: &'a str,
}

impl QueueBar<'_> {
    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let bg = theme.plane.canvas;
        let total = usize::from(area.width);
        let prefix = " ↳ Follow-up queued: ";
        let pfx_w = display_width(prefix);
        let hint_w = display_width(self.hint);
        let show_hint = hint_w > 0 && total > pfx_w + hint_w + 10;
        let preview_budget = total
            .saturating_sub(pfx_w + if show_hint { hint_w + 2 } else { 1 })
            .max(1);
        let clipped = clip_right(self.prompt_preview, preview_budget);
        let used = pfx_w + display_width(&clipped);
        let mut spans = vec![
            Span::styled(prefix, Style::default().fg(theme.accent.focus).bg(bg)),
            Span::styled(clipped, theme.secondary_on(bg)),
        ];
        if show_hint {
            let gap = total.saturating_sub(used + hint_w);
            spans.push(Span::styled(" ".repeat(gap), Style::default().bg(bg)));
            spans.push(Span::styled(self.hint.to_owned(), theme.muted_on(bg)));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(bg)),
            Rect::new(area.x, area.y, area.width, 1),
        );
    }
}
