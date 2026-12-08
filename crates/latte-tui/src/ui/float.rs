//! Unified Above-Composer Trays & Empty States (`DESIGN.md` §2.8 — Zero Full-Screen Modals):
//! [`FloatTray`], [`SafetyTray`], [`SafetyKind`], [`EmptyState`].

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};

use crate::{
    theme::{Theme, glyph},
    ui::{FilterInput, KeyAction, clip_right, display_width},
};

/// Anchored floating tray rendered `0` rows directly above the Left `Composer`
/// (`width = composer.width`, zero screen-dimming backdrop, `<= 10` rows total).
///
/// Hosts `/` slash suggestions, `Ctrl+P` commands, `@` file mentions,
/// `Ctrl+S` sessions, `Ctrl+K` models, and `/help` shortcuts (`DESIGN.md` §2.8).
#[derive(Clone, Debug)]
pub struct FloatTray<'a> {
    pub title: &'a str,
    pub filter: Option<FilterInput<'a>>,
    pub rows: Vec<Line<'static>>,
    pub footer: Option<&'a str>,
}

impl FloatTray<'_> {
    /// Computes the anchored rectangle directly above `composer_box` inside
    /// `stage_top..composer_box.y` and renders the `P3` rounded tray.
    /// Returns the rendered tray [`Rect`] (or `None` if insufficient vertical space).
    #[must_use]
    pub fn render_above(
        &self,
        frame: &mut Frame<'_>,
        composer_box: Rect,
        stage_top: u16,
        max_total_rows: u16,
        theme: &Theme,
    ) -> Option<Rect> {
        let avail_h = composer_box.y.saturating_sub(stage_top);
        if avail_h < 3 || composer_box.width < 12 {
            return None;
        }
        let has_filter = u16::from(self.filter.is_some());
        let has_footer = u16::from(self.footer.is_some() && avail_h >= 5);
        let body_count = u16::try_from(self.rows.len().max(1)).unwrap_or(max_total_rows);
        let desired_h = (2 + has_filter + body_count + has_footer)
            .min(max_total_rows.max(4))
            .min(avail_h);
        let tray_rect = Rect::new(
            composer_box.x,
            composer_box.y.saturating_sub(desired_h),
            composer_box.width,
            desired_h,
        );

        let bg = theme.plane.elevated;
        let inner_w = tray_rect.width.saturating_sub(2);
        let inner_h = usize::from(tray_rect.height.saturating_sub(2));
        let mut content = Vec::with_capacity(inner_h);

        if let Some(mut filter) = self.filter
            && inner_h >= 2
        {
            filter.bg = bg;
            content.push(filter.to_line(inner_w, theme));
        }

        let reserve_footer = usize::from(has_footer > 0 && inner_h > content.len() + 1);
        let max_body = inner_h.saturating_sub(content.len() + reserve_footer);
        for row in self.rows.iter().take(max_body) {
            content.push(row.clone());
        }
        if reserve_footer > 0
            && let Some(foot) = self.footer
        {
            while content.len() + 1 < inner_h {
                content.push(Line::from(Span::styled(
                    " ".repeat(usize::from(inner_w)),
                    Style::default().bg(bg),
                )));
            }
            let clipped = clip_right(foot, usize::from(inner_w.saturating_sub(2)));
            let pad = usize::from(inner_w).saturating_sub(1 + display_width(&clipped));
            content.push(Line::from(vec![
                Span::styled(" ", Style::default().bg(bg)),
                Span::styled(clipped, theme.muted_on(bg)),
                Span::styled(" ".repeat(pad), Style::default().bg(bg)),
            ]));
        }

        frame.render_widget(Clear, tray_rect);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(
                Style::default()
                    .fg(theme.focus_border())
                    .bg(theme.plane.canvas),
            )
            .title(Span::styled(
                format!(" {} ", self.title),
                Style::default()
                    .fg(theme.ink.primary)
                    .bg(theme.plane.canvas)
                    .add_modifier(Modifier::BOLD),
            ))
            .style(Style::default().bg(bg));
        frame.render_widget(
            Paragraph::new(content)
                .style(Style::default().bg(bg))
                .block(block),
            tray_rect,
        );
        Some(tray_rect)
    }
}

/// Kind of blocking human safety gate rendered in [`SafetyTray`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SafetyKind {
    Approval,
    Question,
    Reconcile,
}

impl SafetyKind {
    #[must_use]
    pub const fn sigil_and_title(self) -> (&'static str, &'static str) {
        match self {
            Self::Approval => (glyph::GATE, "Permission required"),
            Self::Question => (glyph::GATE, "Input required"),
            Self::Reconcile => (glyph::UNKNOWN, "Reconciliation required"),
        }
    }
}

/// High-trust blocking safety tray anchored directly above `Composer` with
/// `accent.caution` Amber perimeter (`DESIGN.md` §2.8 — preempts `FloatTray`,
/// `Enter` strictly inert on `Approval` and `Reconcile`).
#[derive(Clone, Debug)]
pub struct SafetyTray<'a> {
    pub kind: SafetyKind,
    pub body_lines: Vec<Line<'static>>,
    pub actions: &'a [KeyAction<'a>],
    pub trailing_note: Option<&'a str>,
}

/// Computed screen bounds and clickable action chip hitboxes for [`SafetyTray`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafetyTrayLayout {
    pub rect: Rect,
    pub action_hitboxes: Vec<Rect>,
}

impl SafetyTray<'_> {
    /// Computes the exact outer `Rect` and per-action mouse hitboxes for this
    /// [`SafetyTray`] using the same `KeyAction::spans` width measurement as
    /// [`Self::render_above`], eliminating hitbox drift across themes.
    #[must_use]
    pub fn layout(
        &self,
        composer_box: Rect,
        stage_top: u16,
        theme: &Theme,
    ) -> Option<SafetyTrayLayout> {
        let avail_h = composer_box.y.saturating_sub(stage_top);
        if avail_h == 0 || composer_box.width < 10 {
            return None;
        }
        let bg = theme.plane.elevated;
        if avail_h < 4 {
            let compact_h = avail_h.min(3);
            let rect = Rect::new(
                composer_box.x,
                composer_box.y.saturating_sub(compact_h),
                composer_box.width,
                compact_h,
            );
            let action_hitboxes = if compact_h >= 3 && !self.actions.is_empty() {
                self.compute_action_hitboxes(
                    rect.x.saturating_add(1),
                    rect.y.saturating_add(2),
                    1,
                    usize::from(rect.width),
                    bg,
                    theme,
                )
            } else {
                Vec::new()
            };
            return Some(SafetyTrayLayout {
                rect,
                action_hitboxes,
            });
        }

        let has_actions = u16::from(!self.actions.is_empty() || self.trailing_note.is_some());
        let body_want = u16::try_from(self.body_lines.len()).unwrap_or(6);
        let total_h = (2 + body_want + has_actions).min(avail_h).min(11);
        let rect = Rect::new(
            composer_box.x,
            composer_box.y.saturating_sub(total_h),
            composer_box.width,
            total_h,
        );
        let inner_w = usize::from(composer_box.width.saturating_sub(2)).max(1);
        let action_hitboxes = if !self.actions.is_empty() && total_h >= 3 {
            // Cover both the action row (`rect.bottom() - 2`) and the bottom border
            // row (`rect.bottom() - 1`) directly beneath each chip for forgiving clicks.
            self.compute_action_hitboxes(
                rect.x.saturating_add(2),
                rect.bottom().saturating_sub(2),
                2,
                inner_w,
                bg,
                theme,
            )
        } else {
            Vec::new()
        };
        Some(SafetyTrayLayout {
            rect,
            action_hitboxes,
        })
    }

    fn compute_action_hitboxes(
        &self,
        first_chip_x: u16,
        action_y: u16,
        hit_h: u16,
        line_width: usize,
        bg: Color,
        theme: &Theme,
    ) -> Vec<Rect> {
        let mut out = Vec::with_capacity(self.actions.len());
        let mut used = 1usize;
        let mut cur_x = first_chip_x;
        for (idx, action) in self.actions.iter().enumerate() {
            let act_w: usize = action
                .spans(theme, bg)
                .iter()
                .map(|s| display_width(s.content.as_ref()))
                .sum();
            let sep_w = if idx > 0 { 2 } else { 0 };
            if used + sep_w + act_w > line_width {
                break;
            }
            if idx > 0 {
                cur_x = cur_x.saturating_add(2);
                used += 2;
            }
            let chip_w = u16::try_from(act_w).unwrap_or(0);
            // Extend 1 column left and 1 column right into the surrounding 1..2ch
            // padding so clicks on the immediate chip margin never fall into a dead gap.
            let pad_left = u16::from(cur_x > 0);
            out.push(Rect::new(
                cur_x.saturating_sub(pad_left),
                action_y,
                chip_w.saturating_add(pad_left + 1),
                hit_h,
            ));
            cur_x = cur_x.saturating_add(chip_w);
            used += act_w;
        }
        out
    }

    #[must_use]
    pub fn render_above(
        &self,
        frame: &mut Frame<'_>,
        composer_box: Rect,
        stage_top: u16,
        theme: &Theme,
    ) -> Option<Rect> {
        let geo = self.layout(composer_box, stage_top, theme)?;
        let rect = geo.rect;
        let avail_h = composer_box.y.saturating_sub(stage_top);
        let bg = theme.plane.elevated;
        let inner_w = usize::from(composer_box.width.saturating_sub(2)).max(1);
        let (sigil, title) = self.kind.sigil_and_title();

        // Ultra-compact fallback when vertical height above Composer is < 4 rows.
        if avail_h < 4 {
            let compact_h = rect.height;
            let mut lines = vec![Line::from(Span::styled(
                clip_right(&format!("{sigil} {title}"), usize::from(rect.width)),
                Style::default()
                    .fg(theme.accent.caution)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            ))];
            if compact_h >= 2
                && let Some(first) = self.body_lines.first()
            {
                lines.push(first.clone());
            }
            if compact_h >= 3 {
                lines.push(self.render_action_line(usize::from(rect.width), bg, theme));
            }
            frame.render_widget(Clear, rect);
            frame.render_widget(Paragraph::new(lines).style(Style::default().bg(bg)), rect);
            return Some(rect);
        }

        let has_actions = u16::from(!self.actions.is_empty() || self.trailing_note.is_some());
        let total_h = rect.height;
        let inner_rows = usize::from(total_h.saturating_sub(2));
        let body_cap = inner_rows.saturating_sub(usize::from(has_actions));
        let mut content = Vec::with_capacity(inner_rows);
        for line in self.body_lines.iter().take(body_cap) {
            content.push(line.clone());
        }
        if has_actions > 0 && content.len() < inner_rows {
            content.push(self.render_action_line(inner_w, bg, theme));
        }

        frame.render_widget(Clear, rect);
        let border_fg = if self.kind == SafetyKind::Question {
            theme.accent.focus
        } else {
            theme.accent.caution
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_fg).bg(theme.plane.canvas))
            .title(Span::styled(
                format!(" {sigil} {title} "),
                Style::default()
                    .fg(border_fg)
                    .bg(theme.plane.canvas)
                    .add_modifier(Modifier::BOLD),
            ))
            .style(Style::default().bg(bg));
        frame.render_widget(
            Paragraph::new(content)
                .style(Style::default().bg(bg))
                .block(block),
            rect,
        );
        Some(rect)
    }

    fn render_action_line(&self, width: usize, bg: Color, theme: &Theme) -> Line<'static> {
        let mut spans = vec![Span::styled(" ", Style::default().bg(bg))];
        let mut used = 1usize;
        for (idx, action) in self.actions.iter().enumerate() {
            let act_spans = action.spans(theme, bg);
            let act_w: usize = act_spans
                .iter()
                .map(|s| display_width(s.content.as_ref()))
                .sum();
            let sep_w = if idx > 0 { 2 } else { 0 };
            if used + sep_w + act_w > width {
                break;
            }
            if idx > 0 {
                spans.push(Span::styled("  ", Style::default().bg(bg)));
                used += 2;
            }
            spans.extend(act_spans);
            used += act_w;
        }
        if let Some(note) = self.trailing_note {
            let note_str = if used > 1 {
                format!("{}{note}", glyph::SEP)
            } else {
                note.to_owned()
            };
            let note_w = display_width(&note_str);
            if used + note_w <= width {
                spans.push(Span::styled(note_str, theme.muted_on(bg)));
                used += note_w;
            }
        }
        if width > used {
            spans.push(Span::styled(
                " ".repeat(width - used),
                Style::default().bg(bg),
            ));
        }
        Line::from(spans)
    }
}

/// Calm borderless zero-data state (`DESIGN.md` §2.8) used for both the blank
/// new-session stage and a clean `Changes` workspace rail.
#[derive(Clone, Debug)]
pub struct EmptyState<'a> {
    pub mark: &'a [&'a str],
    pub title: &'a str,
    pub subtitle: Option<&'a str>,
    pub hint: &'a str,
    pub meta_line: Option<&'a str>,
    pub shortcuts: &'a [(&'a str, &'a str)],
    pub bg: Color,
}

impl EmptyState<'_> {
    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let max_w = usize::from(area.width);
        let mut lines: Vec<Line<'static>> = Vec::new();

        if !self.mark.is_empty() && area.height >= 10 && area.width >= 36 {
            for row in self.mark {
                lines.push(Line::from(Span::styled(
                    clip_right(row, max_w),
                    Style::default().fg(theme.ink.muted).bg(self.bg),
                )));
            }
            lines.push(Line::from(""));
        }

        let mut title_spans = vec![Span::styled(
            clip_right(self.title, max_w),
            theme.primary_on(self.bg, true),
        )];
        if let Some(sub) = self.subtitle {
            let used = display_width(self.title);
            if max_w > used + display_width(sub) + 2 {
                title_spans.push(Span::styled(format!("  {sub}"), theme.muted_on(self.bg)));
            }
        }
        lines.push(Line::from(title_spans));

        if !self.hint.is_empty() && area.height >= 2 {
            for wrapped in crate::widgets::word_wrap(self.hint, area.width.max(1))
                .into_iter()
                .take(2)
            {
                lines.push(Line::from(Span::styled(
                    wrapped,
                    theme.secondary_on(self.bg),
                )));
            }
        }

        if let Some(meta) = self.meta_line
            && !meta.is_empty()
            && area.height >= 4
        {
            lines.push(Line::from(Span::styled(
                clip_right(meta, max_w),
                theme.muted_on(self.bg),
            )));
        }

        if !self.shortcuts.is_empty() && area.height >= 6 {
            lines.push(Line::from(""));
            let mut kbd_spans = Vec::new();
            let mut used = 0usize;
            for (idx, &(chord, label)) in self.shortcuts.iter().enumerate() {
                let item_w = display_width(chord) + 1 + display_width(label);
                let sep_w = if idx > 0 { 3 } else { 0 };
                if used + sep_w + item_w > max_w {
                    break;
                }
                if idx > 0 {
                    kbd_spans.push(Span::styled(glyph::SEP, theme.faint_on(self.bg)));
                    used += 3;
                }
                kbd_spans.push(Span::styled(
                    chord.to_owned(),
                    Style::default()
                        .fg(theme.ink.primary)
                        .bg(self.bg)
                        .add_modifier(Modifier::BOLD),
                ));
                kbd_spans.push(Span::styled(format!(" {label}"), theme.muted_on(self.bg)));
                used += item_w;
            }
            if !kbd_spans.is_empty() {
                lines.push(Line::from(kbd_spans));
            }
        }

        let content_h = u16::try_from(lines.len())
            .unwrap_or(area.height)
            .min(area.height);
        let top_pad = area.height.saturating_sub(content_h) / 3;
        let target = Rect::new(
            area.x,
            area.y.saturating_add(top_pad),
            area.width,
            content_h,
        );
        frame.render_widget(
            Paragraph::new(lines).style(Style::default().bg(self.bg)),
            target,
        );
    }
}
