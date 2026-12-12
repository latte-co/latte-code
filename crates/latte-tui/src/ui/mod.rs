//! Unified stateless TUI control catalog (`DESIGN.md` §2).
//!
//! Every view in Latte Code is assembled strictly from these 8 orthogonal
//! control modules and [`crate::theme::Theme`] tokens. Controls perform pure
//! rendering on `(&mut Frame, Rect, &Theme)` and return typed hitboxes without
//! executing I/O.

pub mod action;
pub mod float;
pub mod input;
pub mod list;
pub mod nav;
pub mod reader;
pub mod shell;
pub mod surface;

pub use action::{
    ActionState, ActionVariant, DiffStat, Kbd, KeyAction, StatusSignal, TokenChip,
    pulse_wave_spans, terminal_prompt_spans, tokenize_inline_chips,
};
pub use float::{EmptyState, FloatTray, SafetyKind, SafetyTray, SafetyTrayLayout};
pub use input::{Composer, ComposerState, FilterInput, QueueBar};
pub use list::{ListRow, SectionLabel, StepRow, StepState, TreeRow};
pub use nav::{
    BreadcrumbBar, BreadcrumbHitboxes, Segmented, SegmentedHitboxes, TabHitboxes, TabItem, TabStrip,
};
pub use reader::{CodeReader, DiffReader, LineSelection, LogReader};
pub use shell::{HeaderBar, SplitGeometry, SplitMode, SplitShell, WhisperBar};
pub use surface::{DisclosureRow, MarkdownProse, SurfaceBlock};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Measures terminal cell display width with 4-space tab stops.
#[must_use]
pub fn display_width(text: &str) -> usize {
    let mut col = 0usize;
    for g in text.graphemes(true) {
        if g == "\n" {
            col = 0;
        } else {
            col = col.saturating_add(grapheme_width_at(g, col));
        }
    }
    col
}

/// Width of one grapheme cluster at `column`.
#[must_use]
pub fn grapheme_width_at(grapheme: &str, column: usize) -> usize {
    if grapheme == "\t" {
        4 - (column % 4)
    } else {
        UnicodeWidthStr::width(grapheme)
    }
}

/// Clips `text` on its right edge to at most `max_width` terminal columns
/// (appending `…` when truncated and `max_width >= 2`).
#[must_use]
pub fn clip_right(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let first_line = text.split('\n').next().unwrap_or("");
    if display_width(first_line) <= max_width {
        return first_line.replace('\t', "    ");
    }
    if max_width == 1 {
        return "…".into();
    }
    let budget = max_width - 1;
    let mut out = String::new();
    let mut col = 0usize;
    for g in first_line.graphemes(true) {
        let gw = grapheme_width_at(g, col);
        if col.saturating_add(gw) > budget {
            break;
        }
        if g == "\t" {
            out.push_str(&" ".repeat(gw));
        } else {
            out.push_str(g);
        }
        col = col.saturating_add(gw);
    }
    out.push('…');
    out
}

/// Clips a filesystem path from its left edge (`…/src/session.rs`) so the
/// trailing filename remains legible within `max_width` columns.
#[must_use]
pub fn clip_path_left(path: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(path) <= max_width {
        return path.to_owned();
    }
    if max_width == 1 {
        return "…".into();
    }
    let budget = max_width - 1;
    let mut kept = Vec::new();
    let mut used = 0usize;
    for g in path.graphemes(true).rev() {
        if g == "\n" {
            break;
        }
        let w = UnicodeWidthStr::width(g);
        if used.saturating_add(w) > budget {
            break;
        }
        kept.push(g);
        used = used.saturating_add(w);
    }
    kept.reverse();
    let mut out = String::with_capacity(used + 4);
    out.push('…');
    for g in kept {
        out.push_str(g);
    }
    out
}

/// Strips all ANSI/OSC/CSI terminal control sequences and control bytes from
/// untrusted process or verification output so embedded escape codes cannot
/// corrupt the Ratatui screen buffer.
#[must_use]
pub fn sanitize_terminal_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\u{07}' {
                            break;
                        }
                        if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    let _ = chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch == '\n' {
            out.push('\n');
        } else if ch == '\t' {
            out.push_str("    ");
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;

    #[test]
    fn width_clipping_and_escape_sanitization_are_grapheme_and_ansi_safe() {
        assert_eq!(display_width("abc"), 3);
        assert_eq!(display_width("你好"), 4);
        assert_eq!(display_width("\tx"), 5);
        assert_eq!(display_width("a\nbc"), 2);

        assert_eq!(clip_right("hello", 0), "");
        assert_eq!(clip_right("hello", 1), "…");
        assert_eq!(clip_right("hello world", 6), "hello…");
        assert_eq!(clip_right("a\tb", 10), "a    b");

        assert_eq!(clip_path_left("a/b/c.rs", 0), "");
        assert_eq!(clip_path_left("a/b/c.rs", 1), "…");
        assert_eq!(clip_path_left("src/lib.rs", 20), "src/lib.rs");
        assert_eq!(
            clip_path_left("crates/latte-tui/src/session.rs", 12),
            "…/session.rs"
        );

        let dirty = "\x1b[31mERROR\x1b[0m \x1b]0;evil-title\x07\x1b]8;;https://x\x1b\\link\x1b]8;;\x1b\\\tok\r\nline2\x1bM";
        assert_eq!(sanitize_terminal_text(dirty), "ERROR link    ok\nline2");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn action_chip_stat_and_signal_primitives_cover_all_variants_and_color_modes() {
        let themes = [
            Theme::dark_truecolor(),
            Theme::light_truecolor(),
            Theme::new(
                crate::theme::Polarity::Dark,
                crate::theme::ColorMode::Ansi256,
            ),
            Theme::new(
                crate::theme::Polarity::Light,
                crate::theme::ColorMode::Ansi16,
            ),
            Theme::new(crate::theme::Polarity::Dark, crate::theme::ColorMode::None),
        ];
        for theme in &themes {
            let bg = theme.plane.elevated;
            for variant in [
                ActionVariant::Primary,
                ActionVariant::Subtle,
                ActionVariant::Ghost,
                ActionVariant::Danger,
            ] {
                for state in [
                    ActionState::Rest,
                    ActionState::Focused,
                    ActionState::Busy,
                    ActionState::Disabled,
                ] {
                    let spans = KeyAction {
                        key: "y",
                        label: "Allow",
                        variant,
                        state,
                    }
                    .spans(theme, bg);
                    let plain: String = spans.iter().map(|s| s.content.as_ref()).collect();
                    assert!(plain.contains("Allow"));
                }
            }
            let kbd: String = Kbd {
                chord: "^S",
                label: "sessions",
            }
            .spans(theme, bg)
            .into_iter()
            .map(|s| s.content.into_owned())
            .collect();
            assert_eq!(kbd, "^S sessions");

            let stat = DiffStat {
                added: 12,
                deleted: 3,
                binary: false,
            };
            assert_eq!(stat.width(), 6);
            let stat_str: String = stat
                .spans(theme, bg)
                .into_iter()
                .map(|s| s.content.into_owned())
                .collect();
            assert_eq!(stat_str, "+12 -3");

            let bin_stat = DiffStat {
                added: 0,
                deleted: 0,
                binary: true,
            };
            assert_eq!(bin_stat.width(), 3);
            assert_eq!(bin_stat.spans(theme, bg)[0].content, "bin");
            assert_eq!(DiffStat::default().width(), 0);

            assert!(StatusSignal::Idle.spans(theme, bg).is_empty());
            for signal in [
                StatusSignal::Running(""),
                StatusSignal::Running("Working"),
                StatusSignal::Compacting,
                StatusSignal::Waiting("Approval"),
                StatusSignal::Unknown("Reconcile"),
                StatusSignal::Failed("Failed"),
                StatusSignal::Passed("Checks passed"),
            ] {
                assert!(!signal.spans(theme, bg).is_empty());
                for frame_idx in 0..4 {
                    assert!(!signal.spans_animated(frame_idx, theme, bg).is_empty());
                }
            }
            for frame_idx in 0..4 {
                assert_eq!(
                    pulse_wave_spans(frame_idx, theme.accent.focus, bg, theme).len(),
                    3
                );
                assert_eq!(
                    terminal_prompt_spans(frame_idx, theme.accent.positive, bg, theme).len(),
                    2
                );
            }
        }

        assert!(tokenize_inline_chips("", true).is_empty());
        assert_eq!(
            tokenize_inline_chips("/compact now @src/lib.rs:10-20 email a@b.c", true),
            vec![
                TokenChip::SlashCommand("/compact"),
                TokenChip::Plain(" now "),
                TokenChip::FileMention("@src/lib.rs:10-20"),
                TokenChip::Plain(" email a@b.c"),
            ]
        );
        assert_eq!(
            tokenize_inline_chips("/not_first_line @Cargo.toml", false),
            vec![
                TokenChip::Plain("/not_first_line "),
                TokenChip::FileMention("@Cargo.toml"),
            ]
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn shell_nav_list_surface_reader_input_and_float_widgets_render_across_modes() {
        use crate::widgets::{
            ViewerDiffLine, ViewerDiffLineKind, ViewerFileDiff, ViewerFilePreview, ViewerGitStatus,
            ViewerHighlightKind, ViewerHighlightSpan,
        };
        use ratatui::{Terminal, backend::TestBackend, layout::Rect};

        for theme in [
            Theme::dark_truecolor(),
            Theme::light_truecolor(),
            Theme::new(crate::theme::Polarity::Dark, crate::theme::ColorMode::None),
        ] {
            let backend = TestBackend::new(120, 36);
            let mut terminal = Terminal::new(backend).unwrap();

            // Elastic rail (30%), Elastic reader (54%), Pinned (50%), and <104 auto-collapse.
            let rail_geo = (SplitShell {
                right_open: true,
                mode: SplitMode::Elastic { in_reader: false },
                custom_right_width: None,
                right_focused: false,
            })
            .layout(Rect::new(0, 0, 120, 36));
            let reader_geo = (SplitShell {
                right_open: true,
                mode: SplitMode::Elastic { in_reader: true },
                custom_right_width: None,
                right_focused: true,
            })
            .layout(Rect::new(0, 0, 120, 36));
            let pinned_geo = (SplitShell {
                right_open: true,
                mode: SplitMode::Pinned,
                custom_right_width: None,
                right_focused: true,
            })
            .layout(Rect::new(0, 0, 120, 36));
            let collapsed_geo = (SplitShell {
                right_open: true,
                mode: SplitMode::Pinned,
                custom_right_width: None,
                right_focused: false,
            })
            .layout(Rect::new(0, 0, 96, 24));
            assert!(reader_geo.right.width > rail_geo.right.width);
            assert_eq!(pinned_geo.right.width, 59);
            assert_eq!(collapsed_geo.right.width, 0);

            // SurfaceBlock & DisclosureRow (including NO_COLOR lead fallback & stat/hint).
            assert!(SurfaceBlock { text: "x" }.to_lines(0, &theme).is_empty());
            let surf = SurfaceBlock {
                text: "/review inspect @src/main.rs:12 please",
            }
            .to_lines(48, &theme);
            assert!(surf.len() >= 2);

            let disc = DisclosureRow {
                expanded: true,
                lead_override: Some(("✕", theme.accent.danger)),
                summary: "Ran 2 commands · 1 failed",
                summary_color: Some(theme.accent.danger),
                diff_stat: Some(DiffStat {
                    added: 4,
                    deleted: 1,
                    binary: false,
                }),
                hint: Some("^O details"),
                bg: theme.plane.canvas,
            }
            .to_line(60, &theme);
            let disc_text: String = disc.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(disc_text.contains("Ran 2 commands"));
            assert!(disc_text.contains("+4 -1"));

            // LineSelection range math on preview & diff.
            let sel = LineSelection {
                anchor: 3,
                active: 1,
            };
            assert_eq!(sel.range(), (1, 3));
            assert!(sel.contains(2));
            assert_eq!(sel.preview_line_range(0), None);
            assert_eq!(sel.preview_line_range(10), Some((2, 4)));

            let diff_lines = vec![
                ViewerDiffLine {
                    text: "--- a/src/lib.rs".into(),
                    kind: ViewerDiffLineKind::Metadata,
                    old_line: None,
                    new_line: None,
                },
                ViewerDiffLine {
                    text: "@@ -1,2 +1,2 @@".into(),
                    kind: ViewerDiffLineKind::Hunk,
                    old_line: None,
                    new_line: None,
                },
                ViewerDiffLine {
                    text: "-let old = 1;".into(),
                    kind: ViewerDiffLineKind::Removed,
                    old_line: Some(10),
                    new_line: None,
                },
                ViewerDiffLine {
                    text: "+let new = 2;".into(),
                    kind: ViewerDiffLineKind::Added,
                    old_line: None,
                    new_line: Some(10),
                },
                ViewerDiffLine {
                    text: " let keep = 3;".into(),
                    kind: ViewerDiffLineKind::Context,
                    old_line: Some(11),
                    new_line: Some(11),
                },
            ];
            assert_eq!(LineSelection::single(0).diff_line_range(&diff_lines), None);
            assert_eq!(
                (LineSelection {
                    anchor: 2,
                    active: 4,
                })
                .diff_line_range(&diff_lines),
                Some((10, 11))
            );

            let preview = ViewerFilePreview {
                path: "src/lib.rs".into(),
                lines: vec![
                    "pub fn demo() -> usize {".into(),
                    "    42 // answer".into(),
                    "}".into(),
                ],
                highlights: vec![
                    vec![
                        ViewerHighlightSpan {
                            start: 0,
                            end: 6,
                            kind: ViewerHighlightKind::Keyword,
                        },
                        ViewerHighlightSpan {
                            start: 7,
                            end: 11,
                            kind: ViewerHighlightKind::Function,
                        },
                    ],
                    vec![
                        ViewerHighlightSpan {
                            start: 4,
                            end: 6,
                            kind: ViewerHighlightKind::Number,
                        },
                        ViewerHighlightSpan {
                            start: 7,
                            end: 16,
                            kind: ViewerHighlightKind::Comment,
                        },
                    ],
                ],
                truncated: true,
                show_line_numbers: true,
                unsupported_reason: None,
                raw_text: None,
                raw_sha256: None,
            };
            let empty_preview = ViewerFilePreview {
                path: "empty.rs".into(),
                lines: Vec::new(),
                highlights: Vec::new(),
                truncated: false,
                show_line_numbers: true,
                unsupported_reason: None,
                raw_text: None,
                raw_sha256: None,
            };
            let unsupported_preview = ViewerFilePreview {
                path: "bin.dat".into(),
                lines: Vec::new(),
                highlights: Vec::new(),
                truncated: false,
                show_line_numbers: false,
                unsupported_reason: Some("Binary file cannot be previewed".into()),
                raw_text: None,
                raw_sha256: None,
            };
            let diff = ViewerFileDiff {
                path: "src/lib.rs".into(),
                status: Some(ViewerGitStatus::Modified),
                lines: diff_lines,
                added: 1,
                deleted: 1,
            };
            let empty_diff = ViewerFileDiff {
                path: "clean.rs".into(),
                status: None,
                lines: Vec::new(),
                added: 0,
                deleted: 0,
            };

            terminal
                .draw(|frame| {
                    // Zero-area guards
                    let zero = Rect::new(0, 0, 0, 0);
                    let _ = TabStrip {
                        items: &[],
                        trailing_actions: &[],
                        bg: theme.plane.recessed,
                    }
                    .render(frame, zero, &theme);
                    let _ = Segmented {
                        options: &["Diff", "File"],
                        active: 0,
                        bg: theme.plane.recessed,
                    }
                    .render(frame, zero, &theme);
                    let _ = BreadcrumbBar {
                        parent: "Changes",
                        subject: "src/lib.rs",
                        diff_stat: None,
                        has_stepper: true,
                        segmented: None,
                        bg: theme.plane.recessed,
                    }
                    .render(frame, zero, &theme);
                    CodeReader {
                        preview: &preview,
                        v_scroll: 0,
                        h_scroll: 0,
                        selection: Some(sel),
                    }
                    .render(frame, zero, &theme);
                    DiffReader {
                        diff: &diff,
                        v_scroll: 0,
                        h_scroll: 0,
                        selection: Some(sel),
                    }
                    .render(frame, zero, &theme);
                    LogReader {
                        command: Some("cargo test"),
                        output: "",
                        failed: false,
                        v_scroll: 0,
                        h_scroll: 0,
                    }
                    .render(frame, zero, &theme);

                    // Non-zero full render of nav + readers + queue bar
                    let seg_hits = Segmented {
                        options: &["Diff", "File"],
                        active: 0,
                        bg: theme.plane.recessed,
                    }
                    .render(frame, Rect::new(0, 0, 20, 1), &theme);
                    assert_eq!(seg_hits.items.len(), 2);

                    let bc_hits = BreadcrumbBar {
                        parent: "Changes",
                        subject: "crates/latte-tui/src/session.rs",
                        diff_stat: Some(DiffStat {
                            added: 5,
                            deleted: 2,
                            binary: false,
                        }),
                        has_stepper: true,
                        segmented: Some(Segmented {
                            options: &["Diff", "File"],
                            active: 1,
                            bg: theme.plane.recessed,
                        }),
                        bg: theme.plane.recessed,
                    }
                    .render(frame, Rect::new(0, 1, 80, 1), &theme);
                    assert!(bc_hits.back.is_some());
                    assert!(bc_hits.prev.is_some());
                    assert!(bc_hits.next.is_some());
                    assert!(bc_hits.hide.is_some());
                    assert_eq!(bc_hits.segmented.items.len(), 2);

                    CodeReader {
                        preview: &preview,
                        v_scroll: 0,
                        h_scroll: 0,
                        selection: Some(LineSelection {
                            anchor: 0,
                            active: 1,
                        }),
                    }
                    .render(frame, Rect::new(0, 2, 60, 6), &theme);
                    CodeReader {
                        preview: &empty_preview,
                        v_scroll: 0,
                        h_scroll: 0,
                        selection: None,
                    }
                    .render(frame, Rect::new(60, 2, 30, 2), &theme);
                    CodeReader {
                        preview: &unsupported_preview,
                        v_scroll: 0,
                        h_scroll: 0,
                        selection: None,
                    }
                    .render(frame, Rect::new(60, 4, 40, 2), &theme);

                    DiffReader {
                        diff: &diff,
                        v_scroll: 0,
                        h_scroll: 0,
                        selection: Some(LineSelection {
                            anchor: 2,
                            active: 3,
                        }),
                    }
                    .render(frame, Rect::new(0, 9, 60, 7), &theme);
                    DiffReader {
                        diff: &empty_diff,
                        v_scroll: 0,
                        h_scroll: 0,
                        selection: None,
                    }
                    .render(frame, Rect::new(60, 9, 40, 2), &theme);

                    LogReader {
                        command: Some("cargo test\x1b[31m"),
                        output: "\x1b[31mtest failed\x1b[0m\nline 2",
                        failed: true,
                        v_scroll: 0,
                        h_scroll: 0,
                    }
                    .render(frame, Rect::new(0, 17, 60, 5), &theme);
                    LogReader {
                        command: None,
                        output: "   ",
                        failed: false,
                        v_scroll: 0,
                        h_scroll: 0,
                    }
                    .render(frame, Rect::new(60, 17, 40, 3), &theme);

                    QueueBar {
                        prompt_preview: "Run cargo test next",
                        hint: "Queued",
                    }
                    .render(frame, Rect::new(0, 23, 60, 1), &theme);
                })
                .unwrap();

            let screen: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect();
            assert!(screen.contains("preview truncated"));
            assert!(screen.contains("(empty file)"));
            assert!(screen.contains("Binary file cannot be previewed"));
            assert!(screen.contains("No uncommitted line changes"));
            assert!(screen.contains("$ cargo test"));
            assert!(screen.contains("test failed"));
            assert!(screen.contains("(no output)"));
            assert!(screen.contains("Queued"));
            assert!(!screen.contains('\x1b'));
        }
    }
}
