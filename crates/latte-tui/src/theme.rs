//! Semantic theme tokens, optical surface planes, ink scale, surgical accents,
//! and terminal color-capability degradation for Latte Code (`DESIGN.md` §1).
//!
//! All feature reducers and `ui` controls style cells exclusively through
//! [`Theme`] and [`glyph`] rather than hardcoding `Color::Rgb` literals.

use ratatui::style::{Color, Modifier, Style};

use crate::widgets::{ViewerGitStatus, ViewerHighlightKind};

/// Closed canonical glyph vocabulary (`DESIGN.md` §1.5 — zero Nerd Fonts).
pub mod glyph {
    /// Leading sigil inside [`crate::ui::Composer`] and [`crate::ui::FilterInput`].
    pub const LEAD: &str = "›";
    /// Collapsed disclosure / directory caret.
    pub const DISCLOSE_CLOSED: &str = "▸";
    /// Expanded disclosure / directory caret.
    pub const DISCLOSE_OPEN: &str = "▾";
    /// Breadcrumb return / previous-file stepper.
    pub const STEP_PREV: &str = "‹";
    /// Next-file stepper.
    pub const STEP_NEXT: &str = "›";
    /// Three-dot active pulse (`Idle` renders empty string).
    pub const PULSE: &str = "•••";
    /// Two-cell breathing terminal prompt for active tool execution (`Continue`-aligned).
    pub const TERM_PROMPT: &str = ">_";
    /// Human approval / question gate sigil.
    pub const GATE: &str = "⏸";
    /// Unknown effect / disconnected sigil (never infer `✓`).
    pub const UNKNOWN: &str = "?";
    /// Verification check passed (omitted on normal completed tool steps).
    pub const CHECK: &str = "✓";
    /// Failed step, turn, or verification check.
    pub const FAIL: &str = "✕";
    /// Currently bound session or model indicator.
    pub const ACTIVE_DOT: &str = "●";
    /// Leftmost 1-cell polarity / citation bar in code and diff readers.
    pub const RAIL: &str = "▎";
    /// Hide right workspace pane quick-button (`latte-lens`-aligned top-right corner).
    pub const PANE_HIDE: &str = "»";
    /// Show right workspace pane quick-button (`latte-lens`-aligned top-right corner).
    pub const PANE_SHOW: &str = "«";
    /// Toggle Elastic (`30%` / `54%`) vs Pinned (`50%`) split ratio quick-button.
    pub const PANE_PIN: &str = "⇔";
    /// Refresh workspace Git/tree snapshot quick-button.
    pub const PANE_REFRESH: &str = "↻";
    /// Inline metadata separator.
    pub const SEP: &str = " · ";
}

/// Light vs. dark terminal polarity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Polarity {
    #[default]
    Dark,
    Light,
}

/// Terminal color capability tier (`NO_COLOR` -> [`Self::None`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorMode {
    #[default]
    TrueColor,
    Ansi256,
    Ansi16,
    None,
}

/// Four host-adaptive optical surface planes (`P0`–`P3`) plus subtle row washes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfacePlanes {
    /// `P0` Host Canvas (`Color::Reset` so native terminal background/blur shines through).
    pub canvas: Color,
    /// `P1` Recessed surface for the right workspace pane and inline code/log wells.
    pub recessed: Color,
    /// `P2` Soft tactile fill for sent user prompts and active segmented thumbs.
    pub soft: Color,
    /// `P3` Framed focal surface for the bottom `Composer` and anchored `FloatTray`.
    pub elevated: Color,
    /// Selected row highlight fill inside lists, trees, and floating trays.
    pub row_active: Color,
    /// Subtle background wash for added diff lines.
    pub diff_add: Color,
    /// Subtle background wash for deleted diff lines.
    pub diff_del: Color,
    /// Subtle background wash for cited/selected lines in code & diff readers.
    pub cite: Color,
}

/// Four-rung perceptual ink scale replacing GUI font-size hierarchies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InkScale {
    /// Rung 1: Assistant prose, user input, active tab, selected row title.
    pub primary: Color,
    /// Rung 2: File paths, code context, command strings, unfocused labels.
    pub secondary: Color,
    /// Rung 3: Folded summaries, step verbs, inactive tabs, placeholders, `WhisperBar`.
    pub muted: Color,
    /// Rung 4: Line numbers, `│` / `─` hairlines, ` · ` separators, disabled reasons.
    pub faint: Color,
    /// Resting perimeter stroke for `P3` frames.
    pub border: Color,
}

/// Four surgical semantic accents (`Focus` decoupled from `Caution`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SemanticAccents {
    /// Glacier Slate Blue: active focus ring, focused split divider, `@path` & `/cmd` chips.
    pub focus: Color,
    /// Emerald: running pulse, passed check `✓`, diff addition `+` & `▎`.
    pub positive: Color,
    /// Warm Amber: `SafetyTray` perimeter (`⏸` / `?`), `Full-auto` posture, Git modified `M`.
    pub caution: Color,
    /// Soft Coral: failed step/turn `✕`, diff deletion `-` & `▎`, destructive actions.
    pub danger: Color,
}

/// Syntax highlight palette harmonized with `latte-lens`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntaxTokens {
    pub keyword: Color,
    pub function: Color,
    pub type_name: Color,
    pub string: Color,
    pub number: Color,
    pub comment: Color,
    pub heading: Color,
    pub inline_code: Color,
}

/// Complete resolved theme token set for one terminal environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub polarity: Polarity,
    pub color_mode: ColorMode,
    pub plane: SurfacePlanes,
    pub ink: InkScale,
    pub accent: SemanticAccents,
    pub syntax: SyntaxTokens,
}

impl Default for Theme {
    fn default() -> Self {
        Self::dark_truecolor()
    }
}

impl Theme {
    /// Detects terminal polarity and color mode from standard environment variables:
    /// `NO_COLOR`, `LATTE_TUI_THEME` (`dark`|`light`|`ansi256`|`ansi16`|`none`),
    /// `COLORTERM`, `TERM`, and `COLORFGBG`.
    #[must_use]
    pub fn detect() -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let tui_theme = std::env::var("LATTE_TUI_THEME").ok();
        let colorterm = std::env::var("COLORTERM").ok();
        let term = std::env::var("TERM").ok();
        let colorfgbg = std::env::var("COLORFGBG").ok();
        Self::from_env_vars(
            no_color,
            tui_theme.as_deref(),
            colorterm.as_deref(),
            term.as_deref(),
            colorfgbg.as_deref(),
        )
    }

    /// Pure deterministic constructor used by [`Self::detect`] and unit tests.
    #[must_use]
    pub fn from_env_vars(
        no_color: bool,
        tui_theme: Option<&str>,
        colorterm: Option<&str>,
        term: Option<&str>,
        colorfgbg: Option<&str>,
    ) -> Self {
        let spec = tui_theme.unwrap_or("").trim().to_ascii_lowercase();
        let polarity = if spec.contains("light") {
            Polarity::Light
        } else if spec.contains("dark") {
            Polarity::Dark
        } else if colorfgbg_is_light(colorfgbg) {
            Polarity::Light
        } else {
            Polarity::Dark
        };

        let color_mode = if no_color || spec == "none" || spec == "mono" {
            ColorMode::None
        } else if spec.contains("16")
            || term
                .is_some_and(|t| t.eq_ignore_ascii_case("linux") || t.eq_ignore_ascii_case("vt100"))
        {
            ColorMode::Ansi16
        } else if spec.contains("256") {
            ColorMode::Ansi256
        } else {
            ColorMode::TrueColor
        };
        let _ = colorterm;

        Self::new(polarity, color_mode)
    }

    /// Canonical Dark `TrueColor` theme (`DESIGN.md` §1.1–1.3).
    #[must_use]
    pub const fn dark_truecolor() -> Self {
        Self::new(Polarity::Dark, ColorMode::TrueColor)
    }

    /// Canonical Light `TrueColor` theme (`DESIGN.md` §1.1–1.3).
    #[cfg(test)]
    #[must_use]
    pub const fn light_truecolor() -> Self {
        Self::new(Polarity::Light, ColorMode::TrueColor)
    }

    /// Builds a resolved [`Theme`] for `(polarity, color_mode)`.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub const fn new(polarity: Polarity, color_mode: ColorMode) -> Self {
        match (polarity, color_mode) {
            (Polarity::Dark, ColorMode::TrueColor) => Self {
                polarity,
                color_mode,
                plane: SurfacePlanes {
                    canvas: Color::Reset,
                    recessed: Color::Reset,
                    soft: Color::Reset,
                    elevated: Color::Reset,
                    row_active: Color::Reset,
                    diff_add: Color::Reset,
                    diff_del: Color::Reset,
                    cite: Color::Reset,
                },
                ink: InkScale {
                    primary: Color::Rgb(0xE4, 0xE4, 0xE7),
                    secondary: Color::Rgb(0xA8, 0xA8, 0xB0),
                    muted: Color::Rgb(0x74, 0x74, 0x7C),
                    faint: Color::Rgb(0x52, 0x52, 0x5A),
                    border: Color::Rgb(0x30, 0x30, 0x36),
                },
                accent: SemanticAccents {
                    focus: Color::Rgb(0x7C, 0xA6, 0xF2),
                    positive: Color::Rgb(0x6B, 0xC4, 0x8D),
                    caution: Color::Rgb(0xE5, 0xB5, 0x67),
                    danger: Color::Rgb(0xE5, 0x73, 0x73),
                },
                syntax: SyntaxTokens {
                    keyword: Color::Rgb(0xC5, 0x9A, 0xE6),
                    function: Color::Rgb(0x7F, 0xB7, 0xD7),
                    type_name: Color::Rgb(0xD7, 0xBA, 0x7D),
                    string: Color::Rgb(0x86, 0xB8, 0x6F),
                    number: Color::Rgb(0xD0, 0x9A, 0x69),
                    comment: Color::Rgb(0x6C, 0x6C, 0x74),
                    heading: Color::Rgb(0xF4, 0xF4, 0xF6),
                    inline_code: Color::Rgb(0x8A, 0xB8, 0xE6),
                },
            },
            (Polarity::Light, ColorMode::TrueColor) => Self {
                polarity,
                color_mode,
                plane: SurfacePlanes {
                    canvas: Color::Reset,
                    recessed: Color::Reset,
                    soft: Color::Reset,
                    elevated: Color::Reset,
                    row_active: Color::Reset,
                    diff_add: Color::Reset,
                    diff_del: Color::Reset,
                    cite: Color::Reset,
                },
                ink: InkScale {
                    primary: Color::Rgb(0x18, 0x18, 0x1B),
                    secondary: Color::Rgb(0x4A, 0x4A, 0x52),
                    muted: Color::Rgb(0x6E, 0x6E, 0x77),
                    faint: Color::Rgb(0x9A, 0x9A, 0xA3),
                    border: Color::Rgb(0xD4, 0xD4, 0xDC),
                },
                accent: SemanticAccents {
                    focus: Color::Rgb(0x2B, 0x5C, 0xD9),
                    positive: Color::Rgb(0x1E, 0x7E, 0x48),
                    caution: Color::Rgb(0xB5, 0x76, 0x14),
                    danger: Color::Rgb(0xC9, 0x3B, 0x3B),
                },
                syntax: SyntaxTokens {
                    keyword: Color::Rgb(0x7C, 0x3A, 0xED),
                    function: Color::Rgb(0x2B, 0x5C, 0xD9),
                    type_name: Color::Rgb(0xB5, 0x76, 0x14),
                    string: Color::Rgb(0x1E, 0x7E, 0x48),
                    number: Color::Rgb(0xB4, 0x53, 0x09),
                    comment: Color::Rgb(0x6E, 0x6E, 0x77),
                    heading: Color::Rgb(0x0F, 0x0F, 0x12),
                    inline_code: Color::Rgb(0x1D, 0x5A, 0xB8),
                },
            },
            (Polarity::Dark, ColorMode::Ansi256) => Self {
                polarity,
                color_mode,
                plane: SurfacePlanes {
                    canvas: Color::Reset,
                    recessed: Color::Reset,
                    soft: Color::Reset,
                    elevated: Color::Reset,
                    row_active: Color::Reset,
                    diff_add: Color::Reset,
                    diff_del: Color::Reset,
                    cite: Color::Reset,
                },
                ink: InkScale {
                    primary: Color::Indexed(255),
                    secondary: Color::Indexed(249),
                    muted: Color::Indexed(244),
                    faint: Color::Indexed(241),
                    border: Color::Indexed(239),
                },
                accent: SemanticAccents {
                    focus: Color::Indexed(110),
                    positive: Color::Indexed(108),
                    caution: Color::Indexed(179),
                    danger: Color::Indexed(174),
                },
                syntax: SyntaxTokens {
                    keyword: Color::Indexed(176),
                    function: Color::Indexed(110),
                    type_name: Color::Indexed(179),
                    string: Color::Indexed(108),
                    number: Color::Indexed(173),
                    comment: Color::Indexed(244),
                    heading: Color::Indexed(255),
                    inline_code: Color::Indexed(110),
                },
            },
            (Polarity::Light, ColorMode::Ansi256) => Self {
                polarity,
                color_mode,
                plane: SurfacePlanes {
                    canvas: Color::Reset,
                    recessed: Color::Reset,
                    soft: Color::Reset,
                    elevated: Color::Reset,
                    row_active: Color::Reset,
                    diff_add: Color::Reset,
                    diff_del: Color::Reset,
                    cite: Color::Reset,
                },
                ink: InkScale {
                    primary: Color::Indexed(234),
                    secondary: Color::Indexed(240),
                    muted: Color::Indexed(243),
                    faint: Color::Indexed(247),
                    border: Color::Indexed(250),
                },
                accent: SemanticAccents {
                    focus: Color::Indexed(26),
                    positive: Color::Indexed(29),
                    caution: Color::Indexed(136),
                    danger: Color::Indexed(160),
                },
                syntax: SyntaxTokens {
                    keyword: Color::Indexed(92),
                    function: Color::Indexed(26),
                    type_name: Color::Indexed(136),
                    string: Color::Indexed(29),
                    number: Color::Indexed(130),
                    comment: Color::Indexed(243),
                    heading: Color::Indexed(233),
                    inline_code: Color::Indexed(25),
                },
            },
            (_, ColorMode::Ansi16) => Self {
                polarity,
                color_mode,
                plane: SurfacePlanes {
                    canvas: Color::Reset,
                    recessed: Color::Reset,
                    soft: Color::Reset,
                    elevated: Color::Reset,
                    row_active: Color::Reset,
                    diff_add: Color::Reset,
                    diff_del: Color::Reset,
                    cite: Color::Reset,
                },
                ink: InkScale {
                    primary: Color::Reset,
                    secondary: Color::Reset,
                    muted: Color::DarkGray,
                    faint: Color::DarkGray,
                    border: Color::DarkGray,
                },
                accent: SemanticAccents {
                    focus: Color::Blue,
                    positive: Color::Green,
                    caution: Color::Yellow,
                    danger: Color::Red,
                },
                syntax: SyntaxTokens {
                    keyword: Color::Magenta,
                    function: Color::Blue,
                    type_name: Color::Yellow,
                    string: Color::Green,
                    number: Color::Cyan,
                    comment: Color::DarkGray,
                    heading: Color::Reset,
                    inline_code: Color::Cyan,
                },
            },
            (_, ColorMode::None) => Self {
                polarity,
                color_mode,
                plane: SurfacePlanes {
                    canvas: Color::Reset,
                    recessed: Color::Reset,
                    soft: Color::Reset,
                    elevated: Color::Reset,
                    row_active: Color::Reset,
                    diff_add: Color::Reset,
                    diff_del: Color::Reset,
                    cite: Color::Reset,
                },
                ink: InkScale {
                    primary: Color::Reset,
                    secondary: Color::Reset,
                    muted: Color::Reset,
                    faint: Color::Reset,
                    border: Color::Reset,
                },
                accent: SemanticAccents {
                    focus: Color::Reset,
                    positive: Color::Reset,
                    caution: Color::Reset,
                    danger: Color::Reset,
                },
                syntax: SyntaxTokens {
                    keyword: Color::Reset,
                    function: Color::Reset,
                    type_name: Color::Reset,
                    string: Color::Reset,
                    number: Color::Reset,
                    comment: Color::Reset,
                    heading: Color::Reset,
                    inline_code: Color::Reset,
                },
            },
        }
    }

    /// Returns `true` when opaque surface fills are used instead of transparent
    /// host-terminal inheritance (`Color::Reset`).
    ///
    /// Aligned with `latte-lens`'s foreground-only terminal architecture, all
    /// built-in themes inherit `Color::Reset` so panels, inputs, and trays never
    /// clash with custom terminal palettes or background blur.
    #[must_use]
    pub const fn has_surface_fills(&self) -> bool {
        !matches!(self.plane.recessed, Color::Reset)
    }

    /// Pure neutral zinc hairline color for focused perimeters (`Composer`, `FloatTray`,
    /// and focused split divider) so wide structural frames never paint loud blue or warm brown.
    #[must_use]
    pub const fn focus_border(&self) -> Color {
        match (self.polarity, self.color_mode) {
            (Polarity::Dark, ColorMode::TrueColor) => Color::Rgb(0x56, 0x56, 0x60),
            (Polarity::Light, ColorMode::TrueColor) => Color::Rgb(0x8E, 0x8E, 0x98),
            (Polarity::Dark, ColorMode::Ansi256) => Color::Indexed(243),
            (Polarity::Light, ColorMode::Ansi256) => Color::Indexed(245),
            (_, ColorMode::Ansi16) => Color::DarkGray,
            (_, ColorMode::None) => Color::Reset,
        }
    }

    /// Base background fill style for `P0` Host Canvas (`fg` left unset so
    /// blank cells stay `Color::Reset` and Ratatui's diff emits styled prose spaces).
    #[must_use]
    pub fn canvas_style(&self) -> Style {
        Style::default().bg(self.plane.canvas)
    }

    /// Base background fill style for `P1` Recessed right workspace pane.
    #[must_use]
    pub fn recessed_style(&self) -> Style {
        Style::default().bg(self.plane.recessed)
    }

    /// Primary ink style on `bg`, optionally bolded.
    #[must_use]
    pub fn primary_on(&self, bg: Color, bold: bool) -> Style {
        let mut style = Style::default().fg(self.ink.primary).bg(bg);
        if bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        style
    }

    /// Secondary ink style on `bg`.
    #[must_use]
    pub fn secondary_on(&self, bg: Color) -> Style {
        Style::default().fg(self.ink.secondary).bg(bg)
    }

    /// Muted ink style on `bg` (automatically applies `DIM` in `NO_COLOR`).
    #[must_use]
    pub fn muted_on(&self, bg: Color) -> Style {
        let mut style = Style::default().fg(self.ink.muted).bg(bg);
        if self.color_mode == ColorMode::None {
            style = style.add_modifier(Modifier::DIM);
        }
        style
    }

    /// Faint ink style on `bg` (automatically applies `DIM` in `Ansi16`/`NO_COLOR`).
    #[must_use]
    pub fn faint_on(&self, bg: Color) -> Style {
        let mut style = Style::default().fg(self.ink.faint).bg(bg);
        if matches!(self.color_mode, ColorMode::Ansi16 | ColorMode::None) {
            style = style.add_modifier(Modifier::DIM);
        }
        style
    }

    /// Row background and selection modifier for unified [`crate::ui::ListRow`] / [`crate::ui::TreeRow`].
    #[must_use]
    pub fn row_bg_style(&self, selected: bool, rest_bg: Color) -> (Color, Style) {
        if selected && self.color_mode == ColorMode::None {
            (
                rest_bg,
                Style::default()
                    .bg(rest_bg)
                    .add_modifier(Modifier::REVERSED),
            )
        } else {
            (rest_bg, Style::default().bg(rest_bg))
        }
    }

    /// Maps a [`ViewerGitStatus`] to its themed accent color.
    #[must_use]
    pub const fn git_status_color(&self, status: ViewerGitStatus) -> Color {
        match status {
            ViewerGitStatus::Added | ViewerGitStatus::Untracked => self.accent.positive,
            ViewerGitStatus::Modified | ViewerGitStatus::Renamed => self.accent.caution,
            ViewerGitStatus::Deleted | ViewerGitStatus::Conflicted => self.accent.danger,
        }
    }

    /// Maps a [`ViewerHighlightKind`] to its themed syntax token color.
    #[must_use]
    pub const fn highlight_color(&self, kind: ViewerHighlightKind) -> Color {
        match kind {
            ViewerHighlightKind::Plain => self.ink.primary,
            ViewerHighlightKind::Keyword => self.syntax.keyword,
            ViewerHighlightKind::String => self.syntax.string,
            ViewerHighlightKind::Comment => self.syntax.comment,
            ViewerHighlightKind::Number => self.syntax.number,
            ViewerHighlightKind::Function => self.syntax.function,
            ViewerHighlightKind::Type => self.syntax.type_name,
            ViewerHighlightKind::Operator => self.ink.secondary,
            ViewerHighlightKind::Heading => self.syntax.heading,
            ViewerHighlightKind::Accent => self.accent.focus,
        }
    }
}

fn colorfgbg_is_light(colorfgbg: Option<&str>) -> bool {
    let Some(raw) = colorfgbg else {
        return false;
    };
    raw.rsplit(';')
        .next()
        .and_then(|bg| bg.trim().parse::<u8>().ok())
        .is_some_and(|bg| matches!(bg, 7 | 15))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_detection_honors_no_color_polarity_and_capability_tiers() {
        let no_color = Theme::from_env_vars(true, Some("dark"), Some("truecolor"), None, None);
        assert_eq!(no_color.color_mode, ColorMode::None);
        assert!(!no_color.has_surface_fills());
        assert!(
            no_color
                .muted_on(Color::Reset)
                .add_modifier
                .contains(Modifier::DIM)
        );
        let (_, rev) = no_color.row_bg_style(true, Color::Reset);
        assert!(rev.add_modifier.contains(Modifier::REVERSED));

        let light = Theme::from_env_vars(false, Some("light"), Some("24bit"), None, None);
        assert_eq!(light.polarity, Polarity::Light);
        assert_eq!(light.color_mode, ColorMode::TrueColor);
        assert_eq!(light.plane.canvas, Color::Reset);
        assert_eq!(light.accent.focus, Color::Rgb(0x2B, 0x5C, 0xD9));

        let light_256 =
            Theme::from_env_vars(false, Some("light-256"), None, Some("xterm-256color"), None);
        assert_eq!(light_256.polarity, Polarity::Light);
        assert_eq!(light_256.color_mode, ColorMode::Ansi256);
        assert!(!light_256.has_surface_fills());
        assert_eq!(light_256.plane.recessed, Color::Reset);
        assert_eq!(light_256.plane.elevated, Color::Reset);

        // Standard `xterm-256color` / `xterm` terminals default to crisp 24-bit TrueColor
        // (matching Ratatui & Latte Lens), while `TERM=linux`/`vt100` or explicit
        // `LATTE_TUI_THEME` / `NO_COLOR` select reduced palettes deterministically.
        let xterm_default = Theme::from_env_vars(false, None, None, Some("xterm-256color"), None);
        assert_eq!(xterm_default.polarity, Polarity::Dark);
        assert_eq!(xterm_default.color_mode, ColorMode::TrueColor);

        let light_fgbg = Theme::from_env_vars(false, None, None, Some("xterm"), Some("0;15"));
        assert_eq!(light_fgbg.polarity, Polarity::Light);
        assert_eq!(light_fgbg.color_mode, ColorMode::TrueColor);

        let linux_console = Theme::from_env_vars(false, None, None, Some("linux"), None);
        assert_eq!(linux_console.color_mode, ColorMode::Ansi16);
        assert!(!linux_console.has_surface_fills());

        let explicit_16 = Theme::from_env_vars(false, Some("ansi16"), None, None, None);
        assert_eq!(explicit_16.color_mode, ColorMode::Ansi16);

        let explicit_mono = Theme::from_env_vars(false, Some("mono"), None, None, None);
        assert_eq!(explicit_mono.color_mode, ColorMode::None);

        let fallback = Theme::from_env_vars(false, None, None, None, Some("15;0"));
        assert_eq!(fallback.polarity, Polarity::Dark);
        assert_eq!(fallback.color_mode, ColorMode::TrueColor);

        let detected = Theme::detect();
        assert_eq!(detected.plane.canvas, Color::Reset);
    }

    #[test]
    fn theme_maps_all_git_statuses_and_syntax_highlights_with_decoupled_focus() {
        let dark = Theme::default();
        let light = Theme::light_truecolor();
        assert_ne!(
            dark.accent.focus, dark.accent.caution,
            "focus must stay decoupled from caution amber"
        );
        assert_ne!(light.accent.focus, light.accent.caution);
        assert_eq!(dark.canvas_style().bg, Some(Color::Reset));
        assert_eq!(dark.recessed_style().bg, Some(dark.plane.recessed));
        assert!(
            dark.primary_on(Color::Reset, true)
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(dark.secondary_on(Color::Reset).fg, Some(dark.ink.secondary));
        assert_eq!(dark.faint_on(Color::Reset).fg, Some(dark.ink.faint));
        let (active_bg, _) = dark.row_bg_style(true, dark.plane.recessed);
        assert_eq!(active_bg, dark.plane.row_active);
        let (rest_bg, _) = dark.row_bg_style(false, dark.plane.recessed);
        assert_eq!(rest_bg, dark.plane.recessed);

        for status in [
            ViewerGitStatus::Added,
            ViewerGitStatus::Modified,
            ViewerGitStatus::Deleted,
            ViewerGitStatus::Renamed,
            ViewerGitStatus::Untracked,
            ViewerGitStatus::Conflicted,
        ] {
            let _ = dark.git_status_color(status);
            let _ = light.git_status_color(status);
        }
        for kind in [
            ViewerHighlightKind::Plain,
            ViewerHighlightKind::Keyword,
            ViewerHighlightKind::String,
            ViewerHighlightKind::Comment,
            ViewerHighlightKind::Number,
            ViewerHighlightKind::Function,
            ViewerHighlightKind::Type,
            ViewerHighlightKind::Operator,
            ViewerHighlightKind::Heading,
            ViewerHighlightKind::Accent,
        ] {
            let _ = dark.highlight_color(kind);
            let _ = light.highlight_color(kind);
        }
    }
}
