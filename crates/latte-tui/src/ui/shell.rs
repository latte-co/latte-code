//! Shell & Spatial Bars (`DESIGN.md` §2.1): [`SplitShell`], [`HeaderBar`], [`WhisperBar`].

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};

use crate::{
    theme::{Theme, glyph},
    ui::{StatusSignal, clip_right, display_width},
};

/// Minimum viewport width required to render the dual-pane split (`DESIGN.md` §2.1).
pub const DUAL_PANE_MIN_WIDTH: u16 = 104;
/// Minimum viewport height required to render the dual-pane split.
pub const DUAL_PANE_MIN_HEIGHT: u16 = 12;
/// Minimum width preserved for the left conversation stage when split is open.
pub const LEFT_STAGE_MIN_WIDTH: u16 = 46;
/// Minimum width for the right workspace rail/reader when split is open.
pub const RIGHT_PANE_MIN_WIDTH: u16 = 26;

/// Dual-pane sizing posture (`DESIGN.md` §2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitMode {
    /// Default asymmetric split: `~30%` Index Rail at rest, `~54%` full-height
    /// Reader when drilling into a file diff, source preview, or check log.
    Elastic { in_reader: bool },
    /// Constant `50% / 50%` split toggled via `Ctrl+\` or `z`.
    Pinned,
}

impl Default for SplitMode {
    fn default() -> Self {
        Self::Elastic { in_reader: false }
    }
}

/// Computed cell rectangles for [`SplitShell`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SplitGeometry {
    pub left: Rect,
    pub divider_x: Option<u16>,
    pub right: Rect,
}

/// Asymmetric dual-pane shell (`Left P0 Stage` + `1ch │` + `Right P1 Recessed Pane`).
#[derive(Clone, Copy, Debug)]
pub struct SplitShell {
    pub right_open: bool,
    pub mode: SplitMode,
    pub custom_right_width: Option<u16>,
    pub right_focused: bool,
}

impl SplitShell {
    /// Computes deterministic `(left, divider_x, right)` geometry for `area`.
    #[must_use]
    pub fn layout(self, area: Rect) -> SplitGeometry {
        let show_right = self.right_open
            && area.width >= DUAL_PANE_MIN_WIDTH
            && area.height >= DUAL_PANE_MIN_HEIGHT;
        if !show_right {
            return SplitGeometry {
                left: area,
                divider_x: None,
                right: Rect::default(),
            };
        }
        let default_right = match self.mode {
            SplitMode::Elastic { in_reader: false } => area
                .width
                .saturating_mul(30)
                .saturating_div(100)
                .clamp(28, 42),
            SplitMode::Elastic { in_reader: true } => area
                .width
                .saturating_mul(54)
                .saturating_div(100)
                .clamp(42, 108),
            SplitMode::Pinned => area.width.saturating_sub(1) / 2,
        };
        let max_right = area
            .width
            .saturating_sub(LEFT_STAGE_MIN_WIDTH.saturating_add(1))
            .max(RIGHT_PANE_MIN_WIDTH);
        let right_w = self
            .custom_right_width
            .unwrap_or(default_right)
            .clamp(RIGHT_PANE_MIN_WIDTH, max_right);
        let left_w = area.width.saturating_sub(right_w.saturating_add(1));
        let div_x = area.x.saturating_add(left_w);
        SplitGeometry {
            left: Rect::new(area.x, area.y, left_w, area.height),
            divider_x: Some(div_x),
            right: Rect::new(div_x.saturating_add(1), area.y, right_w, area.height),
        }
    }

    /// Paints the `P0` canvas, `1ch` vertical hairline (`accent.focus` when
    /// `right_focused`), and `P1` recessed right pane background.
    #[must_use]
    pub fn render(self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) -> SplitGeometry {
        frame.render_widget(Block::default().style(theme.canvas_style()), area);
        let geo = self.layout(area);
        if let Some(div_x) = geo.divider_x {
            let div_style = if self.right_focused {
                Style::default()
                    .fg(theme.focus_border())
                    .bg(theme.plane.canvas)
            } else {
                Style::default().fg(theme.ink.border).bg(theme.plane.canvas)
            };
            let rows: Vec<Line<'static>> = (0..area.height)
                .map(|_| Line::from(Span::styled("│", div_style)))
                .collect();
            frame.render_widget(
                Paragraph::new(rows),
                Rect::new(div_x, area.y, 1, area.height),
            );
        }
        if geo.right.width > 0 && geo.right.height > 0 {
            frame.render_widget(Block::default().style(theme.recessed_style()), geo.right);
        }
        geo
    }
}

/// 1-row borderless top bar (`DESIGN.md` §2.1 — zero horizontal underline).
#[derive(Clone, Debug)]
pub struct HeaderBar<'a> {
    pub title: &'a str,
    pub signal: StatusSignal<'a>,
    pub anim_frame: u64,
    pub trailing: Option<(&'a str, Color)>,
    pub bg: Color,
}

impl HeaderBar<'_> {
    /// Renders the borderless 1-row header and returns the optional trailing hitbox.
    #[must_use]
    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) -> Option<Rect> {
        if area.width == 0 || area.height == 0 {
            return None;
        }
        let row = Rect::new(area.x, area.y, area.width, 1);
        let trailing_cols = self
            .trailing
            .map_or(0usize, |(label, _)| display_width(label));
        let reserve_right = if trailing_cols > 0 && usize::from(row.width) > trailing_cols + 10 {
            trailing_cols + 2
        } else {
            0
        };
        let left_budget = usize::from(row.width).saturating_sub(reserve_right);
        let sig_spans = self.signal.spans_animated(self.anim_frame, theme, self.bg);
        let sig_width: usize = sig_spans
            .iter()
            .map(|s| display_width(s.content.as_ref()))
            .sum();
        let sep_width = if sig_width > 0 {
            display_width(glyph::SEP)
        } else {
            0
        };
        let clipped_title = clip_right(self.title, left_budget.max(1));
        let mut spans = vec![Span::styled(
            clipped_title.clone(),
            theme.primary_on(self.bg, true),
        )];
        let mut used = display_width(&clipped_title);
        if sig_width > 0 && used + sep_width + sig_width <= left_budget {
            spans.push(Span::styled(glyph::SEP, theme.faint_on(self.bg)));
            spans.extend(sig_spans);
            used += sep_width + sig_width;
        }
        let mut trailing_hit = None;
        if let Some((trail, trail_fg)) = self.trailing
            && reserve_right > 0
        {
            let gap = usize::from(row.width).saturating_sub(used + trailing_cols);
            spans.push(Span::styled(" ".repeat(gap), Style::default().bg(self.bg)));
            spans.push(Span::styled(
                trail.to_owned(),
                Style::default().fg(trail_fg).bg(self.bg),
            ));
            let hit_w = u16::try_from(trailing_cols).unwrap_or(0);
            trailing_hit = Some(Rect::new(
                row.right().saturating_sub(hit_w),
                row.y,
                hit_w,
                1,
            ));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(self.bg)),
            row,
        );
        trailing_hit
    }
}

/// 1-row borderless metadata and shortcut whisper bar directly beneath `Composer`
/// or at the foot of the Right Workspace Pane (`DESIGN.md` §2.1).
#[derive(Clone, Debug)]
pub struct WhisperBar<'a> {
    pub left: Vec<Span<'a>>,
    pub right: &'a str,
    pub bg: Color,
}

impl WhisperBar<'_> {
    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let row = Rect::new(area.x, area.y, area.width, 1);
        let total = usize::from(row.width);
        let left_plain: String = self.left.iter().map(|s| s.content.as_ref()).collect();
        let left_w = display_width(&left_plain);
        let right_w = display_width(self.right);

        if right_w > 0 && left_w + 2 + right_w <= total {
            let mut spans: Vec<Span<'static>> = self
                .left
                .iter()
                .map(|s| Span::styled(s.content.clone().into_owned(), s.style.bg(self.bg)))
                .collect();
            let gap = total.saturating_sub(left_w + right_w);
            spans.push(Span::styled(" ".repeat(gap), Style::default().bg(self.bg)));
            spans.push(Span::styled(self.right.to_owned(), theme.muted_on(self.bg)));
            frame.render_widget(
                Paragraph::new(Line::from(spans)).style(Style::default().bg(self.bg)),
                row,
            );
        } else if right_w > 0 && left_w > 0 && total >= right_w + 14 {
            let left_budget = total.saturating_sub(right_w + 2);
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut used = 0usize;
            for s in &self.left {
                if used >= left_budget {
                    break;
                }
                let rem = left_budget - used;
                let clipped = clip_right(s.content.as_ref(), rem);
                let w = display_width(&clipped);
                if w > 0 {
                    spans.push(Span::styled(clipped, s.style.bg(self.bg)));
                    used += w;
                }
            }
            let gap = total.saturating_sub(used + right_w);
            spans.push(Span::styled(" ".repeat(gap), Style::default().bg(self.bg)));
            spans.push(Span::styled(self.right.to_owned(), theme.muted_on(self.bg)));
            frame.render_widget(
                Paragraph::new(Line::from(spans)).style(Style::default().bg(self.bg)),
                row,
            );
        } else if left_w > 0 {
            let first_style = self
                .left
                .first()
                .map_or_else(|| theme.muted_on(self.bg), |s| s.style.bg(self.bg));
            if area.height >= 2 && left_w > total {
                let rows: Vec<Line<'static>> = crate::widgets::word_wrap(&left_plain, area.width)
                    .into_iter()
                    .take(usize::from(area.height))
                    .map(|line| Line::from(Span::styled(clip_right(&line, total), first_style)))
                    .collect();
                frame.render_widget(
                    Paragraph::new(rows).style(Style::default().bg(self.bg)),
                    area,
                );
            } else {
                let clipped = clip_right(&left_plain, total);
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(clipped, first_style)))
                        .style(Style::default().bg(self.bg)),
                    row,
                );
            }
        } else {
            let clipped = clip_right(self.right, total);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(clipped, theme.muted_on(self.bg))))
                    .style(Style::default().bg(self.bg)),
                row,
            );
        }
    }
}
