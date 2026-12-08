//! Code, Diff & Log Readers (`DESIGN.md` §2.6):
//! [`CodeReader`], [`DiffReader`], [`LogReader`], [`LineSelection`].

use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

use crate::{
    theme::{Theme, glyph},
    ui::{clip_right, sanitize_terminal_text},
    widgets::{
        ViewerDiffLine, ViewerDiffLineKind, ViewerFileDiff, ViewerFilePreview, ViewerHighlightSpan,
        horizontal_slice,
    },
};

/// 0-indexed row selection inside [`CodeReader`] or [`DiffReader`] for
/// bi-directional `@path:start-end` citations into `Composer` (`DESIGN.md` §2.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineSelection {
    pub anchor: usize,
    pub active: usize,
}

impl LineSelection {
    #[must_use]
    pub const fn single(row: usize) -> Self {
        Self {
            anchor: row,
            active: row,
        }
    }

    #[must_use]
    pub fn range(self) -> (usize, usize) {
        (self.anchor.min(self.active), self.anchor.max(self.active))
    }

    #[must_use]
    pub fn contains(self, row: usize) -> bool {
        let (start, end) = self.range();
        row >= start && row <= end
    }

    /// Resolves 1-indexed file line numbers `(start_line, end_line)` for a
    /// [`ViewerFilePreview`].
    #[must_use]
    pub fn preview_line_range(self, total_lines: usize) -> Option<(usize, usize)> {
        if total_lines == 0 {
            return None;
        }
        let (start, end) = self.range();
        let max_idx = total_lines - 1;
        Some((start.min(max_idx) + 1, end.min(max_idx) + 1))
    }

    /// Resolves 1-indexed file line numbers `(start_line, end_line)` across the
    /// selected [`ViewerDiffLine`]s (preferring `new_line`, falling back to `old_line`).
    #[must_use]
    pub fn diff_line_range(self, lines: &[ViewerDiffLine]) -> Option<(usize, usize)> {
        if lines.is_empty() {
            return None;
        }
        let (start, end) = self.range();
        let end = end.min(lines.len() - 1);
        if start > end {
            return None;
        }
        let mut min_line: Option<usize> = None;
        let mut max_line: Option<usize> = None;
        for item in &lines[start..=end] {
            if let Some(line_no) = item.new_line.or(item.old_line) {
                min_line = Some(min_line.map_or(line_no, |cur| cur.min(line_no)));
                max_line = Some(max_line.map_or(line_no, |cur| cur.max(line_no)));
            }
        }
        min_line.zip(max_line)
    }
}

/// Full-bleed `P1` syntax-highlighted source reader with `4ch` line numbers and
/// `▎` citation rail (`DESIGN.md` §2.6).
#[derive(Clone, Debug)]
pub struct CodeReader<'a> {
    pub preview: &'a ViewerFilePreview,
    pub v_scroll: u16,
    pub h_scroll: u16,
    pub selection: Option<LineSelection>,
}

impl CodeReader<'_> {
    #[must_use]
    pub fn gutter_cols(preview: &ViewerFilePreview, width: u16) -> u16 {
        let total_lines = preview.lines.len();
        let digits = total_lines.max(1).ilog10() as usize + 1;
        let num_cols = digits.max(3);
        let show_nums = preview.show_line_numbers && usize::from(width) > num_cols + 6;
        u16::try_from(if show_nums { 1 + num_cols + 1 } else { 2 }).unwrap_or(2)
    }

    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let bg = theme.plane.recessed;
        if let Some(reason) = self.preview.unsupported_reason.as_deref() {
            let line = Line::from(vec![
                Span::styled("  ", Style::default().bg(bg)),
                Span::styled(
                    clip_right(reason, usize::from(area.width.saturating_sub(3))),
                    theme.muted_on(bg),
                ),
            ]);
            frame.render_widget(Paragraph::new(line).style(Style::default().bg(bg)), area);
            return;
        }
        if self.preview.lines.is_empty() {
            let line = Line::from(vec![
                Span::styled("  ", Style::default().bg(bg)),
                Span::styled("(empty file)", theme.faint_on(bg)),
            ]);
            frame.render_widget(Paragraph::new(line).style(Style::default().bg(bg)), area);
            return;
        }

        let total_lines = self.preview.lines.len();
        let gutter_cols = usize::from(Self::gutter_cols(self.preview, area.width));
        let show_nums = gutter_cols > 2;
        let num_cols = gutter_cols.saturating_sub(2);
        let body_cols = usize::from(area.width).saturating_sub(gutter_cols).max(1);

        let max_scroll = total_lines.saturating_sub(usize::from(area.height));
        let start = usize::from(self.v_scroll).min(max_scroll);
        let reserve_trunc = usize::from(self.preview.truncated && area.height >= 3);
        let row_budget = usize::from(area.height).saturating_sub(reserve_trunc);

        let mut rows = Vec::with_capacity(usize::from(area.height));
        for (idx, line_text) in self
            .preview
            .lines
            .iter()
            .enumerate()
            .skip(start)
            .take(row_budget)
        {
            let cited = self.selection.is_some_and(|sel| sel.contains(idx));
            let row_bg = if cited { theme.plane.cite } else { bg };
            let rail = if cited {
                Span::styled(
                    glyph::RAIL,
                    Style::default().fg(theme.accent.focus).bg(row_bg),
                )
            } else {
                Span::styled(" ", Style::default().bg(row_bg))
            };
            let mut row_spans = vec![rail];
            if show_nums {
                let num_style = if cited {
                    Style::default()
                        .fg(theme.accent.focus)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    theme.faint_on(row_bg)
                };
                row_spans.push(Span::styled(
                    format!("{:>width$} ", idx + 1, width = num_cols),
                    num_style,
                ));
            } else {
                row_spans.push(Span::styled(" ", Style::default().bg(row_bg)));
            }
            let spans_for_line = self
                .preview
                .highlights
                .get(idx)
                .map_or(&[][..], Vec::as_slice);
            row_spans.extend(themed_highlighted_spans(
                line_text,
                spans_for_line,
                usize::from(self.h_scroll),
                body_cols,
                row_bg,
                theme,
            ));
            rows.push(Line::from(row_spans));
        }

        if reserve_trunc > 0 {
            rows.push(Line::from(Span::styled(
                format!("  … preview truncated at {total_lines} lines"),
                theme.muted_on(bg),
            )));
        }
        frame.render_widget(Paragraph::new(rows).style(Style::default().bg(bg)), area);
    }
}

/// Full-bleed `P1` annotated unified diff reader with `▎` polarity/citation bars,
/// subtle line washes, and faint dual line numbers (`DESIGN.md` §2.6).
#[derive(Clone, Debug)]
pub struct DiffReader<'a> {
    pub diff: &'a ViewerFileDiff,
    pub v_scroll: u16,
    pub h_scroll: u16,
    pub selection: Option<LineSelection>,
}

impl DiffReader<'_> {
    #[must_use]
    pub fn gutter_cols(diff: &ViewerFileDiff, width: u16) -> u16 {
        let max_line_no = diff
            .lines
            .iter()
            .filter_map(|l| l.old_line.max(l.new_line))
            .max()
            .unwrap_or(1);
        let digits = (max_line_no.max(1).ilog10() as usize + 1).max(2);
        let show_nums = usize::from(width) > digits * 2 + 10;
        u16::try_from(if show_nums { 1 + digits * 2 + 3 } else { 2 }).unwrap_or(2)
    }

    #[allow(clippy::too_many_lines)]
    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let bg = theme.plane.recessed;
        if self.diff.lines.is_empty() {
            let line = Line::from(vec![
                Span::styled("  ", Style::default().bg(bg)),
                Span::styled("No uncommitted line changes", theme.faint_on(bg)),
            ]);
            frame.render_widget(Paragraph::new(line).style(Style::default().bg(bg)), area);
            return;
        }

        let gutter_cols = usize::from(Self::gutter_cols(self.diff, area.width));
        let show_nums = gutter_cols > 2;
        let digits = (gutter_cols.saturating_sub(4)) / 2;
        let body_cols = usize::from(area.width).saturating_sub(gutter_cols).max(1);

        let max_scroll = self
            .diff
            .lines
            .len()
            .saturating_sub(usize::from(area.height));
        let start = usize::from(self.v_scroll).min(max_scroll);

        let mut rows = Vec::with_capacity(usize::from(area.height));
        for (idx, line) in self
            .diff
            .lines
            .iter()
            .enumerate()
            .skip(start)
            .take(usize::from(area.height))
        {
            let cited = self.selection.is_some_and(|sel| sel.contains(idx));
            let (base_rail, base_rail_fg, text_fg, line_bg) = match line.kind {
                ViewerDiffLineKind::Added => (
                    glyph::RAIL,
                    theme.accent.positive,
                    theme.accent.positive,
                    theme.plane.diff_add,
                ),
                ViewerDiffLineKind::Removed => (
                    glyph::RAIL,
                    theme.accent.danger,
                    theme.accent.danger,
                    theme.plane.diff_del,
                ),
                ViewerDiffLineKind::Hunk | ViewerDiffLineKind::Metadata => {
                    (" ", bg, theme.ink.muted, bg)
                }
                ViewerDiffLineKind::Context => (" ", bg, theme.ink.secondary, bg),
            };
            let row_bg = if cited { theme.plane.cite } else { line_bg };
            let (rail_sym, rail_fg) = if cited {
                (glyph::RAIL, theme.accent.focus)
            } else {
                (base_rail, base_rail_fg)
            };

            let mut spans = vec![Span::styled(
                rail_sym,
                Style::default().fg(rail_fg).bg(row_bg),
            )];
            if show_nums {
                let old_s = line
                    .old_line
                    .map_or_else(|| " ".repeat(digits), |n| format!("{n:>digits$}"));
                let new_s = line
                    .new_line
                    .map_or_else(|| " ".repeat(digits), |n| format!("{n:>digits$}"));
                let num_style = if cited {
                    Style::default()
                        .fg(theme.accent.focus)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    theme.faint_on(row_bg)
                };
                spans.push(Span::styled(format!(" {old_s} {new_s} "), num_style));
            } else {
                spans.push(Span::styled(" ", Style::default().bg(row_bg)));
            }

            let sliced = horizontal_slice(&line.text, usize::from(self.h_scroll), body_cols);
            let pad = " ".repeat(body_cols.saturating_sub(UnicodeWidthStr::width(sliced.as_str())));
            spans.push(Span::styled(
                format!("{sliced}{pad}"),
                Style::default().fg(text_fg).bg(row_bg),
            ));
            rows.push(Line::from(spans));
        }
        frame.render_widget(Paragraph::new(rows).style(Style::default().bg(bg)), area);
    }
}

/// Full-bleed `P1` command / verification log reader with SGR escape sanitization
/// (`DESIGN.md` §2.6).
#[derive(Clone, Debug)]
pub struct LogReader<'a> {
    pub command: Option<&'a str>,
    pub output: &'a str,
    pub failed: bool,
    pub v_scroll: u16,
    pub h_scroll: u16,
}

impl LogReader<'_> {
    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let bg = theme.plane.recessed;
        let body_cols = usize::from(area.width.saturating_sub(3)).max(1);
        let mut all_lines: Vec<(String, Style)> = Vec::new();
        if let Some(cmd) = self.command.filter(|c| !c.trim().is_empty()) {
            let clean_cmd = sanitize_terminal_text(cmd);
            all_lines.push((
                format!("$ {}", clean_cmd.lines().next().unwrap_or("")),
                Style::default()
                    .fg(theme.accent.focus)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        let clean_out = sanitize_terminal_text(self.output);
        if clean_out.trim().is_empty() {
            all_lines.push(("(no output)".into(), theme.faint_on(bg)));
        } else {
            let out_style = if self.failed {
                Style::default().fg(theme.accent.danger).bg(bg)
            } else {
                theme.secondary_on(bg)
            };
            for line in clean_out.lines() {
                all_lines.push((line.to_owned(), out_style));
            }
        }

        let max_scroll = all_lines.len().saturating_sub(usize::from(area.height));
        let start = usize::from(self.v_scroll).min(max_scroll);
        let rows: Vec<Line<'static>> = all_lines
            .into_iter()
            .skip(start)
            .take(usize::from(area.height))
            .map(|(text, style)| {
                let sliced = horizontal_slice(&text, usize::from(self.h_scroll), body_cols);
                let pad =
                    " ".repeat(body_cols.saturating_sub(UnicodeWidthStr::width(sliced.as_str())));
                Line::from(vec![
                    Span::styled("  ", Style::default().bg(bg)),
                    Span::styled(format!("{sliced}{pad}"), style),
                ])
            })
            .collect();
        frame.render_widget(Paragraph::new(rows).style(Style::default().bg(bg)), area);
    }
}

fn themed_highlighted_spans(
    line: &str,
    spans: &[ViewerHighlightSpan],
    h_scroll: usize,
    max_width: usize,
    bg: ratatui::style::Color,
    theme: &Theme,
) -> Vec<Span<'static>> {
    if max_width == 0 {
        return Vec::new();
    }
    if spans.is_empty() {
        let sliced = horizontal_slice(line, h_scroll, max_width);
        let pad = " ".repeat(max_width.saturating_sub(UnicodeWidthStr::width(sliced.as_str())));
        return vec![Span::styled(
            format!("{sliced}{pad}"),
            theme.primary_on(bg, false),
        )];
    }

    let mut segments: Vec<(usize, usize, ratatui::style::Color)> = Vec::new();
    let mut cursor = 0usize;
    for sp in spans {
        let start = sp.start.min(line.len());
        let end = sp.end.min(line.len());
        if start > cursor {
            segments.push((cursor, start, theme.ink.primary));
        }
        if end > start {
            segments.push((start, end, theme.highlight_color(sp.kind)));
            cursor = cursor.max(end);
        }
    }
    if cursor < line.len() {
        segments.push((cursor, line.len(), theme.ink.primary));
    }

    let mut out = Vec::new();
    let mut col = 0usize;
    let mut emitted = 0usize;
    let end_col = h_scroll.saturating_add(max_width);
    for (start, end, fg) in segments {
        let Some(slice) = line.get(start..end) else {
            continue;
        };
        let mut buf = String::new();
        for g in unicode_segmentation::UnicodeSegmentation::graphemes(slice, true) {
            if g == "\n" || g == "\r" {
                continue;
            }
            let (expanded, gw) = if g == "\t" {
                let n = 4 - (col % 4);
                ("    ", n)
            } else {
                (g, UnicodeWidthStr::width(g))
            };
            let next_col = col + gw;
            if next_col <= h_scroll {
                col = next_col;
                continue;
            }
            if col >= end_col {
                break;
            }
            if col < h_scroll {
                let overlap = (next_col - h_scroll).min(max_width - emitted);
                buf.push_str(&" ".repeat(overlap));
                emitted += overlap;
            } else if next_col > end_col {
                let fit = end_col - col;
                buf.push_str(&" ".repeat(fit));
                emitted += fit;
            } else {
                if g == "\t" {
                    buf.push_str(&expanded[..gw]);
                } else {
                    buf.push_str(g);
                }
                emitted += gw;
            }
            col = next_col;
        }
        if !buf.is_empty() {
            out.push(Span::styled(buf, Style::default().fg(fg).bg(bg)));
        }
        if emitted >= max_width {
            break;
        }
    }
    if emitted < max_width {
        out.push(Span::styled(
            " ".repeat(max_width - emitted),
            Style::default().bg(bg),
        ));
    }
    out
}
