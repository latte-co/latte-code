//! Structured Lists, Trees & Steps (`DESIGN.md` §2.4):
//! [`ListRow`], [`TreeRow`], [`StepRow`], [`SectionLabel`].

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use crate::{
    theme::{Theme, glyph},
    ui::{DiffStat, clip_path_left, clip_right, display_width, terminal_prompt_spans},
    widgets::ViewerGitStatus,
};

/// Unified 1-row list item grammar shared across `Sessions`, `Models`, `Commands`,
/// `Files` mention picker, `Changes` rail, and `Checks` rail (`DESIGN.md` §2.4):
/// `[Lead 2ch] [Title] [Detail] ··· [Right Meta / DiffStat]`.
#[derive(Clone, Debug)]
pub struct ListRow<'a> {
    pub lead: &'a str,
    pub lead_color: Option<Color>,
    pub title: &'a str,
    pub title_color: Option<Color>,
    pub clip_title_left: bool,
    pub detail: Option<&'a str>,
    pub right_text: Option<(&'a str, Color)>,
    pub diff_stat: Option<DiffStat>,
    pub selected: bool,
    pub disabled: bool,
    pub rest_bg: Color,
}

impl ListRow<'_> {
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn to_line(&self, width: u16, theme: &Theme) -> Line<'static> {
        let total = usize::from(width);
        if total == 0 {
            return Line::from("");
        }
        let (row_bg, base_style) = theme.row_bg_style(self.selected, self.rest_bg);

        let stat_spans = self
            .diff_stat
            .map_or_else(Vec::new, |st| st.spans(theme, row_bg));
        let stat_w = self.diff_stat.map_or(0, DiffStat::width);
        let right_text_w = self
            .right_text
            .map_or(0usize, |(txt, _)| display_width(txt));
        let right_w = stat_w + usize::from(stat_w > 0 && right_text_w > 0) + right_text_w;
        let show_right = right_w > 0 && total > right_w + 10;
        let right_reserve = if show_right { right_w + 2 } else { 1 };

        let lead_str = if self.lead.is_empty() {
            if self.selected {
                format!("{} ", glyph::LEAD)
            } else {
                "  ".into()
            }
        } else {
            format!("{} ", clip_right(self.lead, 2).trim_end())
        };
        let lead_w = display_width(&lead_str);
        let body_budget = total.saturating_sub(1 + lead_w + right_reserve).max(1);

        let raw_title_w = display_width(self.title);
        let clipped_title = if self.clip_title_left {
            clip_path_left(self.title, body_budget)
        } else {
            clip_right(self.title, body_budget)
        };
        let title_w = display_width(&clipped_title);

        let detail_budget = body_budget.saturating_sub(title_w + 2);
        let clipped_detail = self
            .detail
            .filter(|d| !d.is_empty() && raw_title_w <= body_budget && detail_budget >= 4)
            .map(|d| clip_right(d, detail_budget));
        let detail_w = clipped_detail.as_ref().map_or(0, |d| 2 + display_width(d));

        let default_lead_fg = if self.disabled {
            theme.ink.faint
        } else if self.selected {
            theme.accent.focus
        } else {
            theme.ink.muted
        };
        let lead_fg = self.lead_color.unwrap_or(default_lead_fg);
        let title_fg = if self.disabled {
            theme.ink.muted
        } else if let Some(custom) = self.title_color {
            custom
        } else if self.selected {
            theme.ink.primary
        } else {
            theme.ink.secondary
        };

        let mut title_style = base_style.fg(title_fg);
        if self.selected && !self.disabled {
            title_style = title_style.add_modifier(Modifier::BOLD);
        }

        let margin_glyph = if self.selected && !self.lead.is_empty() {
            Span::styled(
                glyph::LEAD,
                base_style
                    .fg(theme.accent.focus)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(" ", base_style)
        };
        let mut spans = vec![
            margin_glyph,
            Span::styled(lead_str, base_style.fg(lead_fg)),
            Span::styled(clipped_title, title_style),
        ];
        if let Some(detail) = clipped_detail {
            let det_style = if self.disabled || self.diff_stat.is_some() {
                theme.faint_on(row_bg)
            } else {
                theme.muted_on(row_bg)
            };
            spans.push(Span::styled(
                format!("  {detail}"),
                base_style.patch(det_style),
            ));
        }

        let used_left = 1 + lead_w + title_w + detail_w;
        if show_right {
            let gap = total.saturating_sub(used_left + right_w + 1);
            spans.push(Span::styled(" ".repeat(gap), base_style));
            if !stat_spans.is_empty() {
                for sp in stat_spans {
                    spans.push(Span::styled(sp.content, base_style.patch(sp.style)));
                }
                if right_text_w > 0 {
                    spans.push(Span::styled(" ", base_style));
                }
            }
            if let Some((txt, fg)) = self.right_text {
                spans.push(Span::styled(txt.to_owned(), base_style.fg(fg)));
            }
            spans.push(Span::styled(" ", base_style));
        } else {
            let pad = total.saturating_sub(used_left);
            spans.push(Span::styled(" ".repeat(pad), base_style));
        }
        Line::from(spans)
    }
}

/// 1-row workspace file-tree node (`[2ch * depth] [▸/▾ or 2ch] [Name] ··· [Git Badge]`).
#[derive(Clone, Debug)]
pub struct TreeRow<'a> {
    pub depth: usize,
    pub is_dir: bool,
    pub is_expanded: bool,
    pub name: &'a str,
    pub status: Option<ViewerGitStatus>,
    pub selected: bool,
    pub rest_bg: Color,
}

impl TreeRow<'_> {
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn to_line(&self, width: u16, theme: &Theme) -> Line<'static> {
        let total = usize::from(width);
        if total == 0 {
            return Line::from("");
        }
        let (row_bg, base_style) = theme.row_bg_style(self.selected, self.rest_bg);
        let indent = "  ".repeat(self.depth.min(6));
        let caret = if self.is_dir {
            if self.is_expanded {
                format!("{} ", glyph::DISCLOSE_OPEN)
            } else {
                format!("{} ", glyph::DISCLOSE_CLOSED)
            }
        } else {
            "  ".into()
        };
        let badge_cols = usize::from(self.status.is_some()) * 2;
        let prefix_cols = 1 + indent.len() + 2;
        let name_budget = total.saturating_sub(prefix_cols + badge_cols + 1).max(1);
        let clipped_name = clip_right(self.name, name_budget);
        let used = prefix_cols + display_width(&clipped_name) + badge_cols;
        let pad = total.saturating_sub(used);

        let name_fg = if self.selected || self.is_dir {
            theme.ink.primary
        } else {
            theme.ink.secondary
        };
        let mut name_style = base_style.fg(name_fg);
        if self.selected || self.is_dir {
            name_style = name_style.add_modifier(if self.selected {
                Modifier::BOLD
            } else {
                Modifier::empty()
            });
        }

        let lead_margin = if self.selected { glyph::LEAD } else { " " };
        let mut spans = vec![
            Span::styled(
                format!("{lead_margin}{indent}{caret}"),
                base_style.fg(if self.selected {
                    theme.accent.focus
                } else {
                    theme.ink.muted
                }),
            ),
            Span::styled(clipped_name, name_style),
            Span::styled(" ".repeat(pad), base_style),
        ];
        if let Some(status) = self.status {
            spans.push(Span::styled(
                format!("{} ", status.badge()),
                base_style.fg(theme.git_status_color(status)),
            ));
        }
        let _ = row_bg;
        Line::from(spans)
    }
}

/// Lifecycle state of an inline [`StepRow`].
///
/// Per `DESIGN.md` §1.5 & §2.4, normal completed steps omit `✓` checkmark spam!
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepState {
    Completed,
    Running,
    Waiting,
    Failed,
}

/// 1-row two-column tool trajectory step (`[2ch indent] [Verb 6ch] [Target] ··· [Meta]`).
#[derive(Clone, Debug)]
pub struct StepRow<'a> {
    pub verb: &'a str,
    pub target: &'a str,
    pub state: StepState,
    pub selected: bool,
    pub anim_frame: u64,
    pub trailing_hint: Option<&'a str>,
}

impl StepRow<'_> {
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn to_line(&self, width: u16, theme: &Theme) -> Line<'static> {
        let total = usize::from(width);
        if total == 0 {
            return Line::from("");
        }
        let bg = theme.plane.canvas;
        let lead_spans: Vec<Span<'static>> = if self.selected {
            vec![Span::styled(
                format!("{} ", glyph::LEAD),
                Style::default()
                    .fg(theme.accent.focus)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            )]
        } else {
            match self.state {
                StepState::Completed => vec![Span::styled("· ", theme.faint_on(bg))],
                StepState::Running => {
                    let mut sp =
                        terminal_prompt_spans(self.anim_frame, theme.accent.positive, bg, theme);
                    sp.push(Span::styled(" ", Style::default().bg(bg)));
                    sp
                }
                StepState::Waiting => vec![Span::styled(
                    format!("{} ", glyph::GATE),
                    Style::default().fg(theme.accent.caution).bg(bg),
                )],
                StepState::Failed => vec![Span::styled(
                    format!("{} ", glyph::FAIL),
                    Style::default().fg(theme.accent.danger).bg(bg),
                )],
            }
        };
        let lead_w: usize = lead_spans
            .iter()
            .map(|s| display_width(s.content.as_ref()))
            .sum();
        let verb_trimmed = clip_right(self.verb, 18);
        let verb_w = display_width(&verb_trimmed);
        let hint_str = self
            .trailing_hint
            .filter(|h| !h.is_empty())
            .map_or_else(String::new, |h| format!("{}{h}", glyph::SEP));
        let hint_w = display_width(&hint_str);
        let show_hint = hint_w > 0 && total > lead_w + verb_w + hint_w + 10;
        let target_budget = total
            .saturating_sub(lead_w + verb_w + 1 + if show_hint { hint_w } else { 0 })
            .max(1);

        let verb_style = match self.state {
            StepState::Failed => Style::default().fg(theme.accent.danger).bg(bg),
            StepState::Running => Style::default().fg(theme.accent.positive).bg(bg),
            StepState::Waiting => Style::default().fg(theme.accent.caution).bg(bg),
            StepState::Completed => theme.muted_on(bg),
        };
        let mut spans = lead_spans;
        spans.push(Span::styled(verb_trimmed, verb_style));
        if !self.target.is_empty() {
            let clipped = clip_right(self.target, target_budget);
            let mut target_style = if self.selected || self.state == StepState::Running {
                theme.primary_on(bg, self.selected)
            } else {
                theme.secondary_on(bg)
            };
            if self.state == StepState::Failed {
                target_style = Style::default().fg(theme.accent.danger).bg(bg);
            }
            spans.push(Span::styled(format!(" {clipped}"), target_style));
        }
        if show_hint {
            spans.push(Span::styled(hint_str, theme.faint_on(bg)));
        }
        Line::from(spans)
    }
}

/// Quiet 1-row section heading (`Checks`, `anthropic`) without full-width rules.
#[derive(Clone, Copy, Debug)]
pub struct SectionLabel<'a> {
    pub title: &'a str,
    pub count: Option<usize>,
    pub bg: Color,
}

impl SectionLabel<'_> {
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn to_line(&self, width: u16, theme: &Theme) -> Line<'static> {
        let total = usize::from(width);
        let label = clip_right(self.title, total.saturating_sub(6).max(1));
        let mut spans = vec![
            Span::styled(" ", Style::default().bg(self.bg)),
            Span::styled(
                label.clone(),
                theme.muted_on(self.bg).add_modifier(Modifier::BOLD),
            ),
        ];
        if let Some(c) = self.count.filter(|&n| n > 0) {
            let count_s = c.to_string();
            let used = 1 + display_width(&label) + count_s.len() + 1;
            if total > used {
                spans.push(Span::styled(
                    " ".repeat(total - used),
                    Style::default().bg(self.bg),
                ));
                spans.push(Span::styled(count_s, theme.faint_on(self.bg)));
                spans.push(Span::styled(" ", Style::default().bg(self.bg)));
                return Line::from(spans);
            }
        }
        let used = 1 + display_width(&label);
        if total > used {
            spans.push(Span::styled(
                " ".repeat(total - used),
                Style::default().bg(self.bg),
            ));
        }
        Line::from(spans)
    }
}
