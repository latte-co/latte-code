//! Navigation & Switchers (`DESIGN.md` §2.2): [`TabStrip`], [`Segmented`], [`BreadcrumbBar`].

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use crate::{
    theme::{Theme, glyph},
    ui::{DiffStat, clip_path_left, display_width},
};

/// Single tab descriptor inside [`TabStrip`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TabItem<'a> {
    pub label: &'a str,
    pub count: Option<usize>,
    pub active: bool,
}

/// Mouse hitboxes emitted by [`TabStrip::render`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TabHitboxes {
    pub tabs: Vec<Rect>,
    pub trailing_actions: Vec<Rect>,
}

/// 1-row typographic tab switcher (`Changes 3   Files ··· ⇔  ↻  »`).
#[derive(Clone, Debug)]
pub struct TabStrip<'a> {
    pub items: &'a [TabItem<'a>],
    pub trailing_actions: &'a [&'a str],
    pub bg: Color,
}

impl TabStrip<'_> {
    #[must_use]
    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) -> TabHitboxes {
        let mut hit = TabHitboxes::default();
        if area.width == 0 || area.height == 0 {
            return hit;
        }
        let trail_cols: usize = self
            .trailing_actions
            .iter()
            .map(|act| display_width(act) + 2)
            .sum();
        let show_trail = trail_cols > 0 && usize::from(area.width) > trail_cols + 8;
        let usable_right = if show_trail {
            area.right()
                .saturating_sub(u16::try_from(trail_cols).unwrap_or(0))
        } else {
            area.right()
        };
        let mut spans = vec![Span::styled(" ", Style::default().bg(self.bg))];
        let mut x = area.x.saturating_add(1);

        for (idx, item) in self.items.iter().enumerate() {
            if idx > 0 {
                if x.saturating_add(2) >= usable_right {
                    break;
                }
                spans.push(Span::styled("  ", Style::default().bg(self.bg)));
                x = x.saturating_add(2);
            }
            let count_str = item
                .count
                .filter(|&c| c > 0)
                .map_or_else(String::new, |c| format!(" {c}"));
            let full_w = display_width(item.label) + display_width(&count_str);
            let w_u16 = u16::try_from(full_w).unwrap_or(u16::MAX);
            if x.saturating_add(w_u16) > usable_right {
                break;
            }
            let label_style = if item.active {
                theme.primary_on(self.bg, true)
            } else {
                theme.muted_on(self.bg)
            };
            spans.push(Span::styled(item.label.to_owned(), label_style));
            if !count_str.is_empty() {
                let count_style = if item.active {
                    Style::default()
                        .fg(theme.ink.secondary)
                        .bg(self.bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    theme.faint_on(self.bg)
                };
                spans.push(Span::styled(count_str, count_style));
            }
            hit.tabs.push(Rect::new(x, area.y, w_u16, 1));
            x = x.saturating_add(w_u16);
        }

        if show_trail {
            let pad = usize::from(usable_right.saturating_sub(x));
            spans.push(Span::styled(" ".repeat(pad), Style::default().bg(self.bg)));
            let mut tx = usable_right;
            for &act in self.trailing_actions {
                let cell = format!(" {act} ");
                let cw = u16::try_from(display_width(&cell)).unwrap_or(0);
                spans.push(Span::styled(cell, theme.muted_on(self.bg)));
                hit.trailing_actions.push(Rect::new(tx, area.y, cw, 1));
                tx = tx.saturating_add(cw);
            }
        }

        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(self.bg)),
            Rect::new(area.x, area.y, area.width, 1),
        );
        hit
    }
}

/// Mouse hitboxes for [`Segmented`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SegmentedHitboxes {
    pub items: Vec<Rect>,
}

/// 1-row mutually exclusive mode switcher (`[Diff] File`).
#[derive(Clone, Debug)]
pub struct Segmented<'a> {
    pub options: &'a [&'a str],
    pub active: usize,
    pub bg: Color,
}

impl Segmented<'_> {
    #[must_use]
    pub fn measure_width(&self) -> usize {
        self.options
            .iter()
            .map(|opt| display_width(opt) + 2)
            .sum::<usize>()
            .saturating_add(self.options.len().saturating_sub(1))
    }

    #[must_use]
    pub fn spans_with_hits(
        &self,
        x_start: u16,
        y: u16,
        theme: &Theme,
    ) -> (Vec<Span<'static>>, SegmentedHitboxes) {
        let mut spans = Vec::new();
        let mut hits = SegmentedHitboxes::default();
        let mut x = x_start;
        for (idx, &opt) in self.options.iter().enumerate() {
            if idx > 0 {
                spans.push(Span::styled(" ", Style::default().bg(self.bg)));
                x = x.saturating_add(1);
            }
            let is_active = idx == self.active;
            let text = if is_active && !theme.has_surface_fills() {
                format!("[{opt}]")
            } else {
                format!(" {opt} ")
            };
            let w = u16::try_from(display_width(&text)).unwrap_or(0);
            let style = if is_active {
                Style::default()
                    .fg(theme.accent.focus)
                    .bg(self.bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                theme.muted_on(self.bg)
            };
            spans.push(Span::styled(text, style));
            hits.items.push(Rect::new(x, y, w, 1));
            x = x.saturating_add(w);
        }
        (spans, hits)
    }

    #[cfg(test)]
    #[must_use]
    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) -> SegmentedHitboxes {
        if area.width == 0 || area.height == 0 {
            return SegmentedHitboxes::default();
        }
        let (spans, hits) = self.spans_with_hits(area.x, area.y, theme);
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(self.bg)),
            Rect::new(area.x, area.y, area.width, 1),
        );
        hits
    }
}

/// Mouse hitboxes for [`BreadcrumbBar`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BreadcrumbHitboxes {
    pub back: Option<Rect>,
    pub prev: Option<Rect>,
    pub next: Option<Rect>,
    pub segmented: SegmentedHitboxes,
    pub hide: Option<Rect>,
}

/// 1-row sticky reader header: `‹ Changes  path  +12 -3 ··· ‹ ›  [Diff] File`.
#[derive(Clone, Debug)]
pub struct BreadcrumbBar<'a> {
    pub parent: &'a str,
    pub subject: &'a str,
    pub diff_stat: Option<DiffStat>,
    pub has_stepper: bool,
    pub segmented: Option<Segmented<'a>>,
    pub bg: Color,
}

impl BreadcrumbBar<'_> {
    #[must_use]
    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) -> BreadcrumbHitboxes {
        let mut hits = BreadcrumbHitboxes::default();
        if area.width == 0 || area.height == 0 {
            return hits;
        }
        let total = usize::from(area.width);
        let back_text = format!(" {} {} ", glyph::STEP_PREV, self.parent);
        let back_w = display_width(&back_text);
        let seg_w = self.segmented.as_ref().map_or(0, Segmented::measure_width);
        let stepper_w = if self.has_stepper { 5 } else { 0 }; // " ‹ › "
        let hide_w = 3usize; // " » "
        let stat_spans = self
            .diff_stat
            .map_or_else(Vec::new, |st| st.spans(theme, self.bg));
        let stat_w: usize = stat_spans
            .iter()
            .map(|s| display_width(s.content.as_ref()))
            .sum();
        let stat_pad = usize::from(stat_w > 0);

        let show_hide = total > back_w + hide_w + 6;
        let controls_w = seg_w + stepper_w;
        let show_controls = controls_w > 0 && total > back_w + controls_w + hide_w + 8;
        let effective_right =
            (if show_controls { controls_w } else { 0 }) + if show_hide { hide_w } else { 0 };
        let show_stat = stat_w > 0 && total > back_w + effective_right + stat_w + 10;
        let subject_budget = total
            .saturating_sub(
                back_w + 1 + effective_right + if show_stat { stat_w + stat_pad } else { 0 },
            )
            .max(1);
        let clipped_subject = clip_path_left(self.subject, subject_budget);

        let mut spans = Vec::new();
        spans.push(Span::styled(
            back_text,
            Style::default()
                .fg(theme.accent.focus)
                .bg(self.bg)
                .add_modifier(Modifier::BOLD),
        ));
        let back_w_u16 = u16::try_from(back_w).unwrap_or(0).min(area.width);
        hits.back = Some(Rect::new(area.x, area.y, back_w_u16, 1));

        spans.push(Span::styled(" ", Style::default().bg(self.bg)));
        spans.push(Span::styled(
            clipped_subject.clone(),
            theme.primary_on(self.bg, true),
        ));
        let mut used = back_w + 1 + display_width(&clipped_subject);

        if show_stat {
            spans.push(Span::styled(" ", Style::default().bg(self.bg)));
            spans.extend(stat_spans);
            used += 1 + stat_w;
        }

        if effective_right > 0 {
            let gap = total.saturating_sub(used + effective_right);
            spans.push(Span::styled(" ".repeat(gap), Style::default().bg(self.bg)));
            let mut cursor_x = area
                .x
                .saturating_add(u16::try_from(used + gap).unwrap_or(0));
            if show_controls {
                if self.has_stepper {
                    spans.push(Span::styled(
                        format!(" {} ", glyph::STEP_PREV),
                        theme.secondary_on(self.bg),
                    ));
                    hits.prev = Some(Rect::new(cursor_x, area.y, 2, 1));
                    cursor_x = cursor_x.saturating_add(3);
                    spans.push(Span::styled(
                        format!("{} ", glyph::STEP_NEXT),
                        theme.secondary_on(self.bg),
                    ));
                    hits.next = Some(Rect::new(cursor_x, area.y, 2, 1));
                    cursor_x = cursor_x.saturating_add(2);
                }
                if let Some(seg) = &self.segmented {
                    let (seg_spans, seg_hits) = seg.spans_with_hits(cursor_x, area.y, theme);
                    let seg_cols = u16::try_from(seg_w).unwrap_or(0);
                    spans.extend(seg_spans);
                    hits.segmented = seg_hits;
                    cursor_x = cursor_x.saturating_add(seg_cols);
                }
            }
            if show_hide {
                spans.push(Span::styled(
                    format!(" {} ", glyph::PANE_HIDE),
                    theme.muted_on(self.bg),
                ));
                hits.hide = Some(Rect::new(cursor_x, area.y, 3, 1));
            }
        }

        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(self.bg)),
            Rect::new(area.x, area.y, area.width, 1),
        );
        hits
    }
}
