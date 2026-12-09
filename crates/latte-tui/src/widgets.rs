//! Stateless presentation primitives shared across Latte Code's terminal UI.
//!
//! All types in this module are pure presentation projections and Ratatui
//! rendering helpers aligned with `latte-design/TUI-DESIGN.md` and
//! `latte-lens::theme::LATTE_DARK`. No filesystem, Git, or process I/O lives
//! here.

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Semantic syntax highlight category projected from `latte-lens`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewerHighlightKind {
    #[default]
    Plain,
    Keyword,
    String,
    Comment,
    Number,
    Function,
    Type,
    Operator,
    Heading,
    Accent,
}

/// Byte-range highlight span within one preview source line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewerHighlightSpan {
    pub start: usize,
    pub end: usize,
    pub kind: ViewerHighlightKind,
}

/// Read-only Git file status projected from `latte-lens`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerGitStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Untracked,
    Conflicted,
}

impl ViewerGitStatus {
    /// Single-character badge rendered alongside file entries.
    #[must_use]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Added => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Untracked => "?",
            Self::Conflicted => "!",
        }
    }
}

/// One node in the bounded workspace file tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewerTreeEntry {
    pub path: String,
    pub name: String,
    pub depth: usize,
    pub is_dir: bool,
    pub is_expanded: bool,
    pub status: Option<ViewerGitStatus>,
}

/// Read-only syntax-highlighted preview for a single relative workspace file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ViewerFilePreview {
    pub path: String,
    pub lines: Vec<String>,
    pub highlights: Vec<Vec<ViewerHighlightSpan>>,
    pub truncated: bool,
    pub show_line_numbers: bool,
    pub unsupported_reason: Option<String>,
    /// Exact raw UTF-8 file text when `!truncated && unsupported_reason.is_none()`,
    /// used to distinguish byte-identical overwrites from trailing-newline or CRLF changes.
    pub raw_text: Option<String>,
    /// Exact lowercase hexadecimal SHA-256 digest of `raw_text` bytes from the same
    /// bounded regular-file read when `!truncated && unsupported_reason.is_none()`.
    pub raw_sha256: Option<String>,
}

/// Line-count statistics projected from `latte-lens` (`git diff --numstat`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewerDiffStat {
    pub added: usize,
    pub deleted: usize,
    pub binary: bool,
}

impl ViewerDiffStat {
    /// Formats a compact right-aligned badge (` bin`, ` +a -d`, or empty).
    #[cfg(test)]
    #[must_use]
    pub fn format_badge(self) -> String {
        if self.binary {
            " bin".into()
        } else if self.added > 0 || self.deleted > 0 {
            format!(" +{} -{}", self.added, self.deleted)
        } else {
            String::new()
        }
    }
}

/// Read-only summary of one uncommitted Git change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewerGitChange {
    pub path: String,
    pub original_path: Option<String>,
    pub status: ViewerGitStatus,
    /// Optional line-count statistics; `None` when stats were not requested or
    /// unavailable (for example oversized untracked files).
    pub diff_stat: Option<ViewerDiffStat>,
}

/// Semantic kind for one annotated unified diff line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerDiffLineKind {
    Metadata,
    Hunk,
    Context,
    Added,
    Removed,
}

/// One annotated unified diff line with optional old/new line numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewerDiffLine {
    pub text: String,
    pub kind: ViewerDiffLineKind,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
}

/// Annotated unified diff snapshot for a single relative workspace path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewerFileDiff {
    pub path: String,
    pub status: Option<ViewerGitStatus>,
    pub lines: Vec<ViewerDiffLine>,
    pub added: usize,
    pub deleted: usize,
}

/// Scoped request identifier carried by [`WorkspaceViewerUpdate::Error`] so
/// stale failures from superseded requests are ignored and active errors render
/// in the exact pane well that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerErrorScope {
    Refresh { request_id: u64 },
    ExpandDir { refresh_gen: u64 },
    Preview { request_id: u64 },
    Diff { request_id: u64 },
}

/// Asynchronous updates pushed from the background `latte-lens` worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceViewerUpdate {
    Snapshot {
        request_id: u64,
        tree: Vec<ViewerTreeEntry>,
        tree_truncated: bool,
        is_git_repo: bool,
        branch: Option<String>,
        git_changes: Vec<ViewerGitChange>,
        git_error: Option<String>,
    },
    DirectoryExpanded {
        refresh_gen: u64,
        dir_path: String,
        children: Vec<ViewerTreeEntry>,
        truncated: bool,
    },
    FilePreview {
        request_id: u64,
        preview: ViewerFilePreview,
    },
    FileDiff {
        request_id: u64,
        diff: ViewerFileDiff,
    },
    Error {
        scope: ViewerErrorScope,
        message: String,
    },
}

/// Pure UI projection of workspace files, previews, and Git diffs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceViewerProjection {
    pub initialized: bool,
    pub is_git_repo: bool,
    pub branch: Option<String>,
    pub tree: Vec<ViewerTreeEntry>,
    pub tree_truncated: bool,
    pub git_changes: Vec<ViewerGitChange>,
    pub active_preview: Option<ViewerFilePreview>,
    pub active_diff: Option<ViewerFileDiff>,
    pub error: Option<String>,
    pub preview_error: Option<String>,
    pub diff_error: Option<String>,
    /// Monotonic generation for tree/Git refreshes; stale snapshots and
    /// expansions from earlier generations are discarded.
    pub last_refresh_gen: u64,
    /// Monotonic request ID for file previews; older completions are discarded.
    pub last_preview_request_id: u64,
    /// Monotonic request ID for file diffs; older completions are discarded.
    pub last_diff_request_id: u64,
}

impl WorkspaceViewerProjection {
    /// Advances and returns the next refresh generation.
    pub fn begin_refresh(&mut self) -> u64 {
        self.last_refresh_gen = self.last_refresh_gen.saturating_add(1);
        self.error = None;
        self.last_refresh_gen
    }

    /// Returns the active refresh generation used to tag lazy directory
    /// expansions.
    #[must_use]
    pub const fn refresh_gen(&self) -> u64 {
        self.last_refresh_gen
    }

    /// Advances and returns the next file-preview request ID, clearing any
    /// previous preview payload or error.
    pub fn begin_preview(&mut self) -> u64 {
        self.last_preview_request_id = self.last_preview_request_id.saturating_add(1);
        self.active_preview = None;
        self.preview_error = None;
        self.last_preview_request_id
    }

    /// Advances and returns the next file-diff request ID, clearing any
    /// previous diff payload or error.
    pub fn begin_diff(&mut self) -> u64 {
        self.last_diff_request_id = self.last_diff_request_id.saturating_add(1);
        self.active_diff = None;
        self.diff_error = None;
        self.last_diff_request_id
    }

    /// Applies an asynchronous workspace update from the background worker.
    ///
    /// Returns `false` and ignores the payload when its generation/request ID
    /// is older than a newer in-flight or applied request.
    pub fn apply(&mut self, update: WorkspaceViewerUpdate) -> bool {
        match update {
            WorkspaceViewerUpdate::Snapshot {
                request_id,
                tree,
                tree_truncated,
                is_git_repo,
                branch,
                git_changes,
                git_error,
            } => {
                if request_id < self.last_refresh_gen {
                    return false;
                }
                self.last_refresh_gen = request_id;
                self.initialized = true;
                self.tree = tree;
                self.tree_truncated = tree_truncated;
                self.is_git_repo = is_git_repo;
                self.branch = branch;
                self.git_changes = git_changes;
                self.active_preview = None;
                self.active_diff = None;
                self.preview_error = None;
                self.diff_error = None;
                self.error = git_error;
                true
            }
            WorkspaceViewerUpdate::DirectoryExpanded {
                refresh_gen,
                dir_path,
                children,
                truncated,
            } => {
                if refresh_gen < self.last_refresh_gen {
                    return false;
                }
                if let Some(pos) = self
                    .tree
                    .iter()
                    .position(|entry| entry.is_dir && entry.path == dir_path)
                {
                    let parent_depth = self.tree[pos].depth;
                    self.tree[pos].is_expanded = true;
                    let mut remove_end = pos + 1;
                    while remove_end < self.tree.len() && self.tree[remove_end].depth > parent_depth
                    {
                        remove_end += 1;
                    }
                    self.tree.splice((pos + 1)..remove_end, children);
                }
                self.tree_truncated |= truncated;
                self.error = None;
                true
            }
            WorkspaceViewerUpdate::FilePreview {
                request_id,
                preview,
            } => {
                if request_id < self.last_preview_request_id {
                    return false;
                }
                self.last_preview_request_id = request_id;
                self.active_preview = Some(preview);
                self.preview_error = None;
                true
            }
            WorkspaceViewerUpdate::FileDiff { request_id, diff } => {
                if request_id < self.last_diff_request_id {
                    return false;
                }
                self.last_diff_request_id = request_id;
                self.active_diff = Some(diff);
                self.diff_error = None;
                true
            }
            WorkspaceViewerUpdate::Error { scope, message } => self.apply_error(scope, message),
        }
    }

    fn apply_error(&mut self, scope: ViewerErrorScope, message: String) -> bool {
        match scope {
            ViewerErrorScope::Refresh { request_id } => {
                if request_id < self.last_refresh_gen {
                    return false;
                }
                self.last_refresh_gen = request_id;
                self.error = Some(message);
                true
            }
            ViewerErrorScope::ExpandDir { refresh_gen } => {
                if refresh_gen < self.last_refresh_gen {
                    return false;
                }
                self.error = Some(message);
                true
            }
            ViewerErrorScope::Preview { request_id } => {
                if request_id < self.last_preview_request_id {
                    return false;
                }
                self.last_preview_request_id = request_id;
                self.active_preview = None;
                self.preview_error = Some(message);
                true
            }
            ViewerErrorScope::Diff { request_id } => {
                if request_id < self.last_diff_request_id {
                    return false;
                }
                self.last_diff_request_id = request_id;
                self.active_diff = None;
                self.diff_error = Some(message);
                true
            }
        }
    }

    /// Collapses an already-expanded directory in-place without an I/O trip.
    pub fn collapse_directory(&mut self, dir_path: &str) -> bool {
        let Some(pos) = self
            .tree
            .iter()
            .position(|entry| entry.is_dir && entry.path == dir_path)
        else {
            return false;
        };
        if !self.tree[pos].is_expanded {
            return false;
        }
        let parent_depth = self.tree[pos].depth;
        self.tree[pos].is_expanded = false;
        let mut remove_end = pos + 1;
        while remove_end < self.tree.len() && self.tree[remove_end].depth > parent_depth {
            remove_end += 1;
        }
        self.tree.drain((pos + 1)..remove_end);
        true
    }
}

/// Wraps prose on word boundaries while handling CJK graphemes and oversized
/// tokens gracefully. Preserves explicit line breaks and empty lines.
#[must_use]
pub fn word_wrap(text: &str, width: u16) -> Vec<String> {
    let max_cols = usize::from(width.max(1));
    if text.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let expanded_tab;
        let line = if raw_line.contains('\t') {
            expanded_tab = raw_line.replace('\t', "    ");
            expanded_tab.as_str()
        } else {
            raw_line
        };
        let mut current = String::new();
        let mut current_width = 0usize;
        for token in split_wrap_tokens(line) {
            let token_width = UnicodeWidthStr::width(token);
            let is_space = token.chars().all(char::is_whitespace);
            if current_width == 0 && is_space {
                continue;
            }
            if current_width + token_width <= max_cols {
                current.push_str(token);
                current_width += token_width;
                continue;
            }
            if is_space {
                out.push(current.trim_end().to_string());
                current.clear();
                current_width = 0;
                continue;
            }
            if current_width > 0 {
                out.push(current.trim_end().to_string());
                current.clear();
                current_width = 0;
            }
            if token_width <= max_cols {
                current.push_str(token);
                current_width = token_width;
            } else {
                for grapheme in token.graphemes(true) {
                    let g_width = UnicodeWidthStr::width(grapheme);
                    if current_width > 0 && current_width + g_width > max_cols {
                        out.push(current);
                        current = String::new();
                        current_width = 0;
                    }
                    current.push_str(grapheme);
                    current_width += g_width;
                }
            }
        }
        out.push(current.trim_end().to_string());
    }
    out
}

fn split_wrap_tokens(line: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut chars = line.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        if ch.is_whitespace() {
            let mut end = start + ch.len_utf8();
            while let Some(&(idx, next_ch)) = chars.peek() {
                if !next_ch.is_whitespace() {
                    break;
                }
                end = idx + next_ch.len_utf8();
                chars.next();
            }
            tokens.push(&line[start..end]);
        } else if UnicodeWidthStr::width(ch.encode_utf8(&mut [0u8; 4]) as &str) > 1 {
            // Wide CJK / fullwidth characters can break individually without spaces.
            let end = start + ch.len_utf8();
            tokens.push(&line[start..end]);
        } else {
            let mut end = start + ch.len_utf8();
            while let Some(&(idx, next_ch)) = chars.peek() {
                if next_ch.is_whitespace()
                    || UnicodeWidthStr::width(next_ch.encode_utf8(&mut [0u8; 4]) as &str) > 1
                {
                    break;
                }
                end = idx + next_ch.len_utf8();
                chars.next();
            }
            tokens.push(&line[start..end]);
        }
    }
    tokens
}

/// Returns a display-column window `[h_scroll, h_scroll + width)` from `line`
/// without splitting multi-byte UTF-8 sequences or double-width graphemes.
#[must_use]
pub fn horizontal_slice(line: &str, h_scroll: usize, width: usize) -> String {
    if width == 0 || line.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let mut col = 0usize;
    let end_col = h_scroll.saturating_add(width);
    for grapheme in line.graphemes(true) {
        let expanded = if grapheme == "\t" { "    " } else { grapheme };
        let g_width = UnicodeWidthStr::width(expanded).max(usize::from(expanded == " "));
        let next_col = col.saturating_add(g_width);
        if next_col <= h_scroll {
            col = next_col;
            continue;
        }
        if col >= end_col {
            break;
        }
        if col < h_scroll {
            // Partially clipped wide character at left edge -> pad with spaces.
            let pad = next_col.saturating_sub(h_scroll).min(end_col - h_scroll);
            out.push_str(&" ".repeat(pad));
        } else if next_col <= end_col {
            out.push_str(expanded);
        } else {
            break;
        }
        col = next_col;
    }
    out
}

fn strip_ascii_prefix<'a>(text: &'a str, prefixes: &[&str]) -> &'a str {
    for &prefix in prefixes {
        if let Some(head) = text.get(..prefix.len())
            && head.eq_ignore_ascii_case(prefix)
            && let Some(rest) = text.get(prefix.len()..)
        {
            return rest.trim();
        }
    }
    text
}

/// Cleans raw internal tool names and verbose invocation summaries into calm,
/// single-line human-readable labels for collapsed transcript rows.
#[must_use]
pub fn clean_tool_label_and_summary(name: &str, summary: &str) -> (String, String) {
    let normalized = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    match name {
        "process" | "Bash" | "bash" => {
            let trimmed = strip_ascii_prefix(
                &normalized,
                &["Run shell command:", "Run command:", "Run argv:", "Bash "],
            );
            let trimmed = trimmed
                .strip_suffix("(cwd: .)")
                .map_or(trimmed, str::trim_end);
            ("Bash".into(), trimmed.to_owned())
        }
        "read_file" | "Read" => {
            let trimmed = strip_ascii_prefix(&normalized, &["Read file ", "Read "]);
            ("Read".into(), trimmed.to_owned())
        }
        "read_project_manifest" => {
            let clean = if normalized.is_empty()
                || normalized.contains("read_project_manifest")
                || normalized.ends_with("invocation")
            {
                String::new()
            } else {
                normalized
            };
            ("Read manifest".into(), clean)
        }
        "edit_file" | "Edit" => {
            let trimmed = strip_ascii_prefix(&normalized, &["Edit file ", "Edit "]);
            ("Edit".into(), trimmed.to_owned())
        }
        "write_file" | "Write" => {
            let trimmed = strip_ascii_prefix(&normalized, &["Write file ", "Write "]);
            ("Write".into(), trimmed.to_owned())
        }
        "list_directory" | "List" => {
            let trimmed = strip_ascii_prefix(&normalized, &["List directory ", "List "]);
            ("List".into(), trimmed.to_owned())
        }
        "search" | "search_files" | "grep" | "Grep" | "Glob" | "glob" => {
            let trimmed = strip_ascii_prefix(
                &normalized,
                &[
                    "Search workspace:",
                    "Search workspace ",
                    "Search files ",
                    "Search ",
                    "Grep ",
                    "Glob ",
                ],
            );
            let label = if name.eq_ignore_ascii_case("glob") {
                "Glob"
            } else {
                "Search"
            };
            (label.into(), trimmed.to_owned())
        }
        "git_diff" => {
            let clean = if normalized.is_empty()
                || normalized == "git_diff"
                || normalized.ends_with("invocation")
            {
                "working tree".into()
            } else {
                strip_ascii_prefix(&normalized, &["Run git_diff ", "git_diff "]).to_owned()
            };
            ("Git diff".into(), clean)
        }
        other => {
            let trimmed = if !other.is_empty()
                && let Some(head) = normalized.get(..other.len())
                && head.eq_ignore_ascii_case(other)
                && let Some(rest) = normalized.get(other.len()..)
                && (rest.starts_with(' ') || rest.starts_with(':'))
            {
                rest.trim_start_matches([' ', ':']).trim()
            } else {
                normalized.as_str()
            };
            (other.to_owned(), trimmed.to_owned())
        }
    }
}

/// Summarizes a contiguous cluster of completed tool calls into a single calm
/// phase-summary phrase (for example `"Ran 4 commands · read 2 files"`).
#[must_use]
pub fn summarize_tool_cluster(names: &[&str]) -> String {
    let mut commands = 0usize;
    let mut reads = 0usize;
    let mut edits = 0usize;
    let mut searches = 0usize;
    let mut other = 0usize;
    for name in names {
        match *name {
            "process" | "Bash" | "bash" => commands += 1,
            "read_file" | "Read" | "read_project_manifest" | "list_directory" | "List" => {
                reads += 1;
            }
            "edit_file" | "Edit" | "write_file" | "Write" => edits += 1,
            "search_files" | "search" | "grep" | "Grep" | "Glob" => searches += 1,
            _ => other += 1,
        }
    }
    let mut parts = Vec::new();
    if edits > 0 {
        parts.push(if edits == 1 {
            "edited 1 file".to_owned()
        } else {
            format!("edited {edits} files")
        });
    }
    if commands > 0 {
        parts.push(if commands == 1 {
            "ran 1 command".to_owned()
        } else {
            format!("ran {commands} commands")
        });
    }
    if reads > 0 {
        parts.push(if reads == 1 {
            "read 1 file".to_owned()
        } else {
            format!("read {reads} files")
        });
    }
    if searches > 0 {
        parts.push(if searches == 1 {
            "searched workspace".to_owned()
        } else {
            format!("{searches} searches")
        });
    }
    if other > 0 {
        parts.push(if other == 1 {
            "1 tool step".to_owned()
        } else {
            format!("{other} tool steps")
        });
    }
    if parts.is_empty() {
        return "Worked".into();
    }
    let joined = parts.join(" · ");
    let mut chars = joined.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => joined,
    }
}

/// Renders assistant Markdown prose into calm, desktop-aligned Ratatui lines:
/// recessed `#121212` fenced code cards with language headers, bold headings,
/// hanging-indent `•` / numbered lists, subtle inline code pills, and
/// word-boundary wrapping.
///
/// Streaming-safe: unclosed code fences or incomplete inline markers degrade
/// gracefully without dropping content.
#[cfg(test)]
#[must_use]
fn render_markdown_lines(text: &str, width: u16) -> Vec<Line<'static>> {
    render_markdown_lines_themed(text, width, &crate::theme::Theme::default())
}

/// Theme-aware assistant Markdown prose renderer (`DESIGN.md` §2.5).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn render_markdown_lines_themed(
    text: &str,
    width: u16,
    theme: &crate::theme::Theme,
) -> Vec<Line<'static>> {
    let total_width = usize::from(width.max(4));
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut in_code_block = false;
    let mut code_lines: Vec<String> = Vec::new();
    let mut code_lang = String::new();

    let raw_lines: Vec<&str> = text.lines().collect();
    let mut idx = 0usize;
    while idx < raw_lines.len() {
        let raw_line = raw_lines[idx];
        let trimmed = raw_line.trim();
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            if in_code_block {
                flush_code_card(&mut out, &code_lang, &code_lines, total_width, theme);
                code_lines.clear();
                code_lang.clear();
                in_code_block = false;
            } else {
                in_code_block = true;
                fence_rest.trim().clone_into(&mut code_lang);
                code_lines.clear();
            }
            idx += 1;
            continue;
        }
        if in_code_block {
            code_lines.push(raw_line.to_owned());
            idx += 1;
            continue;
        }
        if trimmed.is_empty() {
            if !out.is_empty() && !line_is_blank(out.last()) {
                out.push(Line::from(""));
            }
            idx += 1;
            continue;
        }
        if let Some((table_rows, consumed)) = parse_markdown_table(&raw_lines[idx..]) {
            flush_markdown_table(&mut out, &table_rows, total_width, theme);
            idx += consumed;
            continue;
        }
        if is_markdown_rule(trimmed) {
            if !out.is_empty() && !line_is_blank(out.last()) {
                out.push(Line::from(""));
            }
            out.push(Line::from(Span::styled(
                "─".repeat(total_width.saturating_sub(1).max(4)),
                theme.faint_on(theme.plane.canvas),
            )));
            out.push(Line::from(""));
            idx += 1;
            continue;
        }
        if let Some((level, heading)) = parse_markdown_heading(trimmed) {
            if !out.is_empty() && !line_is_blank(out.last()) {
                out.push(Line::from(""));
            }
            let base = if level == 1 {
                Style::default()
                    .fg(theme.syntax.heading)
                    .bg(theme.plane.canvas)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            } else {
                Style::default()
                    .fg(theme.syntax.heading)
                    .bg(theme.plane.canvas)
                    .add_modifier(Modifier::BOLD)
            };
            push_wrapped_inline(
                &mut out,
                heading,
                "",
                "",
                Style::default().bg(theme.plane.canvas),
                base,
                total_width.saturating_sub(1).max(4),
                theme,
            );
            idx += 1;
            continue;
        }
        if let Some(quote) = trimmed
            .strip_prefix("> ")
            .or_else(|| trimmed.strip_prefix('>'))
        {
            let base = theme
                .secondary_on(theme.plane.canvas)
                .add_modifier(Modifier::ITALIC);
            push_wrapped_inline(
                &mut out,
                quote.trim_start(),
                "  ",
                "  ",
                Style::default().bg(theme.plane.canvas),
                base,
                total_width.saturating_sub(1).max(4),
                theme,
            );
            idx += 1;
            continue;
        }
        if let Some((indent, marker, body)) = parse_list_item(raw_line) {
            let first_prefix = format!("{indent}{marker} ");
            let cont_prefix = " ".repeat(UnicodeWidthStr::width(first_prefix.as_str()));
            push_wrapped_inline(
                &mut out,
                body,
                &first_prefix,
                &cont_prefix,
                theme.muted_on(theme.plane.canvas),
                theme.primary_on(theme.plane.canvas, false),
                total_width.saturating_sub(1).max(4),
                theme,
            );
            idx += 1;
            continue;
        }
        push_wrapped_inline(
            &mut out,
            raw_line,
            "",
            "",
            Style::default().bg(theme.plane.canvas),
            theme.primary_on(theme.plane.canvas, false),
            total_width.saturating_sub(1).max(4),
            theme,
        );
        idx += 1;
    }

    if in_code_block {
        flush_code_card(&mut out, &code_lang, &code_lines, total_width, theme);
    }
    while line_is_blank(out.last()) {
        out.pop();
    }
    out
}

fn line_is_blank(line: Option<&Line<'_>>) -> bool {
    line.is_some_and(|l| l.spans.iter().all(|s| s.content.trim().is_empty()))
}

fn is_markdown_rule(trimmed: &str) -> bool {
    trimmed.len() >= 3
        && (trimmed.chars().all(|c| c == '-' || c == ' ') && trimmed.contains("---")
            || trimmed.chars().all(|c| c == '*' || c == ' ') && trimmed.contains("***")
            || trimmed.chars().all(|c| c == '_' || c == ' ') && trimmed.contains("___"))
}

fn parse_markdown_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=4).contains(&hashes) {
        let rest = trimmed[hashes..].strip_prefix(' ')?.trim();
        if !rest.is_empty() {
            return Some((hashes, rest));
        }
    }
    None
}

fn parse_list_item(raw: &str) -> Option<(String, String, &str)> {
    let spaces = raw.bytes().take_while(|&b| b == b' ').count();
    let trimmed = &raw[spaces..];
    let indent = " ".repeat(spaces.min(6));
    if let Some(rest) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("• "))
    {
        return Some((indent, "•".into(), rest));
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=3).contains(&digits)
        && let Some(rest) = trimmed[digits..].strip_prefix(". ")
    {
        return Some((indent, format!("{}.", &trimmed[..digits]), rest));
    }
    None
}

fn flush_code_card(
    out: &mut Vec<Line<'static>>,
    lang: &str,
    code_lines: &[String],
    total_width: usize,
    theme: &crate::theme::Theme,
) {
    if !out.is_empty() && !line_is_blank(out.last()) {
        out.push(Line::from(""));
    }
    let card_w = total_width.saturating_sub(1).max(6);
    let inner = card_w.saturating_sub(4).max(2);
    let well_bg = theme.plane.recessed;
    let border_style = Style::default().fg(theme.ink.border).bg(well_bg);
    let label = if lang.is_empty() { "code" } else { lang };
    let clipped_label = horizontal_slice(label, 0, inner.saturating_sub(2).max(1));
    let lbl_w = UnicodeWidthStr::width(clipped_label.as_str());
    if card_w >= lbl_w + 6 {
        let trail_rules = "─".repeat(card_w - lbl_w - 5);
        out.push(Line::from(vec![
            Span::styled("╭─ ", border_style),
            Span::styled(clipped_label, theme.muted_on(well_bg)),
            Span::styled(format!(" {trail_rules}╮"), border_style),
        ]));
    } else {
        out.push(Line::from(Span::styled(
            format!("╭{}╮", "─".repeat(card_w.saturating_sub(2))),
            border_style,
        )));
    }

    if code_lines.is_empty() {
        out.push(Line::from(vec![
            Span::styled("│ ", border_style),
            Span::styled(" ".repeat(inner), Style::default().bg(well_bg)),
            Span::styled(" │", border_style),
        ]));
    } else {
        let wrap_w = u16::try_from(inner).unwrap_or(u16::MAX);
        for raw in code_lines {
            let expanded = raw.replace('\t', "    ");
            let trimmed = expanded.trim_start();
            let row_style = if trimmed.starts_with('#') || trimmed.starts_with("//") {
                theme.muted_on(well_bg)
            } else {
                theme.primary_on(well_bg, false)
            };
            let indent_len = expanded.len().saturating_sub(trimmed.len());
            let indent = &expanded[..indent_len];
            let indent_w = UnicodeWidthStr::width(indent);
            let rows = if trimmed.is_empty() {
                vec![String::new()]
            } else if UnicodeWidthStr::width(expanded.as_str()) <= inner {
                vec![expanded]
            } else if indent_w.saturating_add(4) < inner {
                let body_w = u16::try_from(inner.saturating_sub(indent_w)).unwrap_or(u16::MAX);
                word_wrap(trimmed, body_w)
                    .into_iter()
                    .map(|row| format!("{indent}{row}"))
                    .collect()
            } else {
                word_wrap(&expanded, wrap_w)
            };
            for row in rows {
                let clipped = horizontal_slice(&row, 0, inner);
                let pad =
                    " ".repeat(inner.saturating_sub(UnicodeWidthStr::width(clipped.as_str())));
                out.push(Line::from(vec![
                    Span::styled("│ ", border_style),
                    Span::styled(clipped, row_style),
                    Span::styled(pad, Style::default().bg(well_bg)),
                    Span::styled(" │", border_style),
                ]));
            }
        }
    }
    out.push(Line::from(Span::styled(
        format!("╰{}╯", "─".repeat(card_w.saturating_sub(2))),
        border_style,
    )));
    out.push(Line::from(""));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InlineKind {
    Plain,
    Bold,
    Italic,
    Code,
}

fn parse_inline_segments(text: &str) -> Vec<(String, InlineKind)> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut plain = String::new();
    let flush_plain = |buf: &mut String, dest: &mut Vec<(String, InlineKind)>| {
        if !buf.is_empty() {
            dest.push((std::mem::take(buf), InlineKind::Plain));
        }
    };
    while i < bytes.len() {
        if bytes[i] == b'`'
            && let Some(end_rel) = text[i + 1..].find('`')
            && end_rel > 0
        {
            flush_plain(&mut plain, &mut out);
            let inner = &text[i + 1..i + 1 + end_rel];
            out.push((inner.to_owned(), InlineKind::Code));
            i += 1 + end_rel + 1;
            continue;
        }
        if bytes[i..].starts_with(b"**")
            && let Some(end_rel) = text[i + 2..].find("**")
            && end_rel > 0
        {
            flush_plain(&mut plain, &mut out);
            let inner = &text[i + 2..i + 2 + end_rel];
            out.push((inner.to_owned(), InlineKind::Bold));
            i += 2 + end_rel + 2;
            continue;
        }
        if bytes[i] == b'*'
            && !bytes[i..].starts_with(b"**")
            && let Some(end_rel) = text[i + 1..].find('*')
            && end_rel > 0
            && !text[i + 1..i + 1 + end_rel].starts_with(' ')
            && !text[i + 1..i + 1 + end_rel].ends_with(' ')
        {
            flush_plain(&mut plain, &mut out);
            let inner = &text[i + 1..i + 1 + end_rel];
            out.push((inner.to_owned(), InlineKind::Italic));
            i += 1 + end_rel + 1;
            continue;
        }
        if let Some(ch) = text[i..].chars().next() {
            plain.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    flush_plain(&mut plain, &mut out);
    out
}

fn inline_style(kind: InlineKind, base: Style, theme: &crate::theme::Theme) -> Style {
    match kind {
        InlineKind::Plain => base,
        InlineKind::Bold => base.fg(theme.ink.primary).add_modifier(Modifier::BOLD),
        InlineKind::Italic => base.fg(theme.ink.secondary).add_modifier(Modifier::ITALIC),
        InlineKind::Code => {
            let mut style = base.fg(theme.syntax.inline_code);
            if theme.color_mode == crate::theme::ColorMode::None {
                style = style.add_modifier(Modifier::BOLD);
            }
            style
        }
    }
}

fn split_table_row(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim();
    if !trimmed.contains('|') {
        return None;
    }
    let inner = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed)
        .strip_suffix('|')
        .unwrap_or_else(|| trimmed.strip_prefix('|').unwrap_or(trimmed));
    let cells: Vec<String> = inner
        .split('|')
        .map(|cell| cell.trim().to_owned())
        .collect();
    (cells.len() >= 2).then_some(cells)
}

fn is_table_separator(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells.iter().all(|cell| {
            let stripped = cell.trim_matches(':').trim();
            !stripped.is_empty() && stripped.chars().all(|c| c == '-')
        })
}

fn parse_markdown_table(lines: &[&str]) -> Option<(Vec<Vec<String>>, usize)> {
    if lines.len() < 2 {
        return None;
    }
    let header = split_table_row(lines[0])?;
    let sep = split_table_row(lines[1])?;
    if !is_table_separator(&sep) {
        return None;
    }
    let col_count = header.len();
    let mut rows = vec![header];
    let mut consumed = 2usize;
    while consumed < lines.len() {
        let trimmed = lines[consumed].trim();
        if trimmed.is_empty() {
            break;
        }
        let Some(mut row) = split_table_row(trimmed) else {
            break;
        };
        row.resize(col_count, String::new());
        rows.push(row);
        consumed += 1;
    }
    Some((rows, consumed))
}

fn plain_inline_width(cell: &str) -> usize {
    parse_inline_segments(cell)
        .iter()
        .map(|(text, _)| UnicodeWidthStr::width(text.as_str()))
        .sum()
}

fn clip_styled_spans_with_ellipsis(
    spans: &[Span<'static>],
    col_width: usize,
    base: Style,
    theme: &crate::theme::Theme,
) -> Vec<Span<'static>> {
    let limit = col_width.saturating_sub(1);
    let mut out = Vec::new();
    let mut used = 0usize;
    for sp in spans {
        if used >= limit {
            break;
        }
        let avail = limit - used;
        let clipped = horizontal_slice(sp.content.as_ref(), 0, avail);
        let w = UnicodeWidthStr::width(clipped.as_str());
        if w > 0 {
            out.push(Span::styled(clipped, sp.style));
            used += w;
        }
    }
    if col_width >= 1 {
        out.push(Span::styled("…", theme.muted_on(theme.plane.canvas)));
        used += 1;
    }
    if col_width > used {
        out.push(Span::styled(" ".repeat(col_width - used), base));
    }
    out
}

fn wrap_inline_cell_lines(
    cell: &str,
    col_width: usize,
    base: Style,
    center: bool,
    max_lines: usize,
    theme: &crate::theme::Theme,
) -> Vec<Vec<Span<'static>>> {
    let col_width = col_width.max(1);
    let max_lines = max_lines.max(1);
    let mut wrapped: Vec<Line<'static>> = Vec::new();
    if !cell.is_empty() {
        push_wrapped_inline(
            &mut wrapped,
            cell,
            "",
            "",
            Style::default().bg(theme.plane.canvas),
            base,
            col_width,
            theme,
        );
    }
    if wrapped.is_empty() {
        return vec![vec![Span::styled(" ".repeat(col_width), base)]];
    }
    let overflowed = wrapped.len() > max_lines;
    wrapped.truncate(max_lines);
    let last_idx = wrapped.len() - 1;
    wrapped
        .into_iter()
        .enumerate()
        .map(|(idx, line)| {
            if overflowed && idx == last_idx && col_width >= 2 {
                return clip_styled_spans_with_ellipsis(&line.spans, col_width, base, theme);
            }
            let used: usize = line
                .spans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            let pad = col_width.saturating_sub(used);
            if center && pad > 0 {
                let left_pad = pad / 2;
                let right_pad = pad - left_pad;
                let mut centered = Vec::with_capacity(line.spans.len() + 2);
                if left_pad > 0 {
                    centered.push(Span::styled(" ".repeat(left_pad), base));
                }
                centered.extend(line.spans);
                if right_pad > 0 {
                    centered.push(Span::styled(" ".repeat(right_pad), base));
                }
                centered
            } else {
                let mut row_spans = line.spans;
                if pad > 0 {
                    row_spans.push(Span::styled(" ".repeat(pad), base));
                }
                row_spans
            }
        })
        .collect()
}

fn table_border_line(
    widths: &[usize],
    left: &str,
    mid: &str,
    right: &str,
    border_style: Style,
) -> Line<'static> {
    let mut s = String::from(left);
    for (i, &w) in widths.iter().enumerate() {
        if i > 0 {
            s.push_str(mid);
        }
        s.push_str(&"─".repeat(w + 2));
    }
    s.push_str(right);
    Line::from(Span::styled(s, border_style))
}

fn flush_markdown_table(
    out: &mut Vec<Line<'static>>,
    rows: &[Vec<String>],
    total_width: usize,
    theme: &crate::theme::Theme,
) {
    if rows.is_empty() {
        return;
    }
    if !out.is_empty() && !line_is_blank(out.last()) {
        out.push(Line::from(""));
    }
    let cols = rows[0].len();
    let mut widths = vec![1usize; cols];
    for row in rows {
        for (idx, cell) in row.iter().enumerate().take(cols) {
            widths[idx] = widths[idx].max(plain_inline_width(cell));
        }
    }
    // Total rendered width = sum(w + 2) + cols + 1 = sum(w) + 3*cols + 1.
    let chrome = cols.saturating_mul(3).saturating_add(1);
    let max_content = total_width.saturating_sub(chrome + 1).max(cols * 3);
    while widths.iter().sum::<usize>() > max_content {
        let Some((widest_idx, _)) = widths.iter().enumerate().max_by_key(|&(_, w)| *w) else {
            break;
        };
        if widths[widest_idx] <= 3 {
            break;
        }
        widths[widest_idx] -= 1;
    }

    let border_style = Style::default().fg(theme.ink.border).bg(theme.plane.canvas);
    out.push(table_border_line(&widths, "╭", "┬", "╮", border_style));
    for (row_idx, row) in rows.iter().enumerate() {
        let is_header = row_idx == 0;
        let base = if is_header {
            theme.primary_on(theme.plane.canvas, true)
        } else {
            theme.primary_on(theme.plane.canvas, false)
        };
        let max_cell_lines = if is_header { 1 } else { 3 };
        let cell_blocks: Vec<Vec<Vec<Span<'static>>>> = widths
            .iter()
            .enumerate()
            .map(|(col_idx, &w)| {
                let cell = row.get(col_idx).map_or("", String::as_str);
                wrap_inline_cell_lines(cell, w, base, is_header, max_cell_lines, theme)
            })
            .collect();
        let row_height = cell_blocks.iter().map(Vec::len).max().unwrap_or(1);

        for sub_idx in 0..row_height {
            let mut spans = vec![Span::styled("│", border_style)];
            for (col_idx, &w) in widths.iter().enumerate() {
                spans.push(Span::styled(" ", base));
                if let Some(sub_spans) = cell_blocks[col_idx].get(sub_idx) {
                    spans.extend(sub_spans.iter().cloned());
                } else {
                    spans.push(Span::styled(" ".repeat(w), base));
                }
                spans.push(Span::styled(" ", base));
                spans.push(Span::styled("│", border_style));
            }
            out.push(Line::from(spans));
        }
        if is_header && rows.len() > 1 {
            out.push(table_border_line(&widths, "├", "┼", "┤", border_style));
        }
    }
    out.push(table_border_line(&widths, "╰", "┴", "╯", border_style));
    out.push(Line::from(""));
}

#[allow(clippy::too_many_arguments)]
fn push_wrapped_inline(
    out: &mut Vec<Line<'static>>,
    text: &str,
    first_prefix: &str,
    cont_prefix: &str,
    prefix_style: Style,
    base_style: Style,
    max_width: usize,
    theme: &crate::theme::Theme,
) {
    let segments = parse_inline_segments(text);
    let mut current_spans: Vec<Span<'static>> = Vec::new();
    let mut current_width = 0usize;
    let mut is_first_line = true;

    let start_line = |spans: &mut Vec<Span<'static>>, width: &mut usize, first: bool| {
        let pfx = if first { first_prefix } else { cont_prefix };
        if pfx.is_empty() {
            *width = 0;
        } else {
            spans.push(Span::styled(pfx.to_owned(), prefix_style));
            *width = UnicodeWidthStr::width(pfx);
        }
    };
    start_line(&mut current_spans, &mut current_width, true);

    for (seg_text, kind) in segments {
        let style = inline_style(kind, base_style, theme);
        for token in split_wrap_tokens(&seg_text) {
            let token_width = UnicodeWidthStr::width(token);
            let is_space = token.chars().all(char::is_whitespace);
            let prefix_len = UnicodeWidthStr::width(if is_first_line {
                first_prefix
            } else {
                cont_prefix
            });
            if current_width > prefix_len && current_width.saturating_add(token_width) > max_width {
                out.push(Line::from(std::mem::take(&mut current_spans)));
                is_first_line = false;
                start_line(&mut current_spans, &mut current_width, false);
                if is_space {
                    continue;
                }
            }
            let avail = max_width
                .saturating_sub(UnicodeWidthStr::width(cont_prefix))
                .max(1);
            if token_width > avail {
                for g in token.graphemes(true) {
                    let gw = UnicodeWidthStr::width(g);
                    if current_width > UnicodeWidthStr::width(cont_prefix)
                        && current_width.saturating_add(gw) > max_width
                    {
                        out.push(Line::from(std::mem::take(&mut current_spans)));
                        is_first_line = false;
                        start_line(&mut current_spans, &mut current_width, false);
                    }
                    push_styled_span(&mut current_spans, g, style);
                    current_width = current_width.saturating_add(gw);
                }
            } else {
                push_styled_span(&mut current_spans, token, style);
                current_width = current_width.saturating_add(token_width);
            }
        }
    }
    if !current_spans.is_empty() {
        out.push(Line::from(current_spans));
    }
}

fn push_styled_span(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
        return;
    }
    spans.push(Span::styled(text.to_owned(), style));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_wrap_preserves_word_boundaries_and_handles_cjk_and_long_tokens() {
        let wrapped = word_wrap("The quick brown fox jumps over", 12);
        assert_eq!(wrapped, vec!["The quick", "brown fox", "jumps over"]);

        let long = word_wrap("abcdefghijklmnop", 6);
        assert_eq!(long, vec!["abcdef", "ghijkl", "mnop"]);

        let cjk = word_wrap("中文测试换行", 6);
        assert_eq!(cjk, vec!["中文测", "试换行"]);

        assert_eq!(word_wrap("", 10), vec![""]);
        assert_eq!(word_wrap("a\n\nb", 10), vec!["a", "", "b"]);
    }

    #[test]
    fn horizontal_slice_handles_tabs_scroll_and_cjk() {
        assert_eq!(horizontal_slice("abcdef", 2, 3), "cde");
        assert_eq!(horizontal_slice("\tx", 2, 4), "  x");
        assert_eq!(horizontal_slice("中a", 1, 2), " a");
        assert_eq!(horizontal_slice("abc", 0, 0), "");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn viewer_projection_applies_snapshots_expansion_collapse_and_rejects_stale() {
        let mut proj = WorkspaceViewerProjection::default();
        let gen1 = proj.begin_refresh();
        assert!(proj.apply(WorkspaceViewerUpdate::Snapshot {
            request_id: gen1,
            tree: vec![
                ViewerTreeEntry {
                    path: "src".into(),
                    name: "src".into(),
                    depth: 0,
                    is_dir: true,
                    is_expanded: false,
                    status: Some(ViewerGitStatus::Modified),
                },
                ViewerTreeEntry {
                    path: "README.md".into(),
                    name: "README.md".into(),
                    depth: 0,
                    is_dir: false,
                    is_expanded: false,
                    status: None,
                },
            ],
            tree_truncated: false,
            is_git_repo: true,
            branch: Some("main".into()),
            git_changes: vec![ViewerGitChange {
                path: "src/lib.rs".into(),
                original_path: None,
                status: ViewerGitStatus::Modified,
                diff_stat: Some(ViewerDiffStat {
                    added: 4,
                    deleted: 1,
                    binary: false,
                }),
            }],
            git_error: None,
        }));
        assert!(proj.initialized);
        assert_eq!(proj.branch.as_deref(), Some("main"));

        assert!(proj.apply(WorkspaceViewerUpdate::DirectoryExpanded {
            refresh_gen: proj.refresh_gen(),
            dir_path: "src".into(),
            children: vec![ViewerTreeEntry {
                path: "src/lib.rs".into(),
                name: "lib.rs".into(),
                depth: 1,
                is_dir: false,
                is_expanded: false,
                status: Some(ViewerGitStatus::Modified),
            }],
            truncated: false,
        }));
        assert_eq!(proj.tree.len(), 3);
        assert!(proj.tree[0].is_expanded);
        assert_eq!(proj.tree[1].path, "src/lib.rs");

        assert!(proj.collapse_directory("src"));
        assert_eq!(proj.tree.len(), 2);
        assert!(!proj.tree[0].is_expanded);
        assert!(!proj.collapse_directory("src"));
        assert!(!proj.collapse_directory("missing"));
        let cur_gen = proj.refresh_gen();
        assert!(proj.apply(WorkspaceViewerUpdate::Error {
            scope: ViewerErrorScope::Refresh {
                request_id: cur_gen,
            },
            message: "boom".into(),
        }));
        assert_eq!(proj.error.as_deref(), Some("boom"));
        // Stale refresh/expand/preview/diff errors are ignored; current ones populate scoped fields.
        assert!(!proj.apply(WorkspaceViewerUpdate::Error {
            scope: ViewerErrorScope::Refresh { request_id: 0 },
            message: "stale refresh".into(),
        }));
        let p_id = proj.begin_preview();
        assert!(!proj.apply(WorkspaceViewerUpdate::Error {
            scope: ViewerErrorScope::Preview {
                request_id: p_id - 1,
            },
            message: "stale preview".into(),
        }));
        assert!(proj.apply(WorkspaceViewerUpdate::Error {
            scope: ViewerErrorScope::Preview { request_id: p_id },
            message: "preview failed".into(),
        }));
        assert_eq!(proj.preview_error.as_deref(), Some("preview failed"));
        let d_id = proj.begin_diff();
        assert!(!proj.apply(WorkspaceViewerUpdate::Error {
            scope: ViewerErrorScope::Diff {
                request_id: d_id - 1,
            },
            message: "stale diff".into(),
        }));
        assert!(proj.apply(WorkspaceViewerUpdate::Error {
            scope: ViewerErrorScope::Diff { request_id: d_id },
            message: "diff failed".into(),
        }));
        assert_eq!(proj.diff_error.as_deref(), Some("diff failed"));
        assert!(!proj.apply(WorkspaceViewerUpdate::Error {
            scope: ViewerErrorScope::ExpandDir {
                refresh_gen: cur_gen.saturating_sub(1),
            },
            message: "stale expand".into(),
        }));
        assert!(proj.apply(WorkspaceViewerUpdate::Error {
            scope: ViewerErrorScope::ExpandDir {
                refresh_gen: cur_gen,
            },
            message: "expand failed".into(),
        }));
        assert_eq!(proj.error.as_deref(), Some("expand failed"));
    }

    #[test]
    fn viewer_projection_rejects_stale_generations_and_formats_diff_stats() {
        let mut proj = WorkspaceViewerProjection::default();
        let gen1 = proj.begin_refresh();
        let p1 = proj.begin_preview();
        let p2 = proj.begin_preview();
        assert!(!proj.apply(WorkspaceViewerUpdate::FilePreview {
            request_id: p1,
            preview: ViewerFilePreview {
                path: "stale.rs".into(),
                lines: vec!["old".into()],
                highlights: vec![Vec::new()],
                truncated: false,
                show_line_numbers: true,
                unsupported_reason: None,
                raw_text: None,
                raw_sha256: None,
            },
        }));
        assert!(proj.active_preview.is_none());
        assert!(proj.apply(WorkspaceViewerUpdate::FilePreview {
            request_id: p2,
            preview: ViewerFilePreview {
                path: "fresh.rs".into(),
                lines: vec!["new".into()],
                highlights: vec![Vec::new()],
                truncated: false,
                show_line_numbers: true,
                unsupported_reason: None,
                raw_text: None,
                raw_sha256: None,
            },
        }));
        assert_eq!(
            proj.active_preview.as_ref().map(|p| p.path.as_str()),
            Some("fresh.rs")
        );

        let d1 = proj.begin_diff();
        let d2 = proj.begin_diff();
        assert!(!proj.apply(WorkspaceViewerUpdate::FileDiff {
            request_id: d1,
            diff: ViewerFileDiff {
                path: "stale.rs".into(),
                status: None,
                lines: Vec::new(),
                added: 0,
                deleted: 0,
            },
        }));
        assert!(proj.apply(WorkspaceViewerUpdate::FileDiff {
            request_id: d2,
            diff: ViewerFileDiff {
                path: "fresh.rs".into(),
                status: Some(ViewerGitStatus::Modified),
                lines: Vec::new(),
                added: 1,
                deleted: 0,
            },
        }));
        assert_eq!(
            proj.active_diff.as_ref().map(|d| d.path.as_str()),
            Some("fresh.rs")
        );

        let _gen2 = proj.begin_refresh();
        assert!(!proj.apply(WorkspaceViewerUpdate::Snapshot {
            request_id: gen1,
            tree: Vec::new(),
            tree_truncated: false,
            is_git_repo: false,
            branch: None,
            git_changes: Vec::new(),
            git_error: None,
        }));
        assert!(!proj.apply(WorkspaceViewerUpdate::DirectoryExpanded {
            refresh_gen: gen1,
            dir_path: "src".into(),
            children: Vec::new(),
            truncated: false,
        }));

        assert_eq!(
            ViewerDiffStat {
                added: 0,
                deleted: 0,
                binary: true,
            }
            .format_badge(),
            " bin"
        );
        assert_eq!(
            ViewerDiffStat {
                added: 3,
                deleted: 1,
                binary: false,
            }
            .format_badge(),
            " +3 -1"
        );
        assert_eq!(ViewerDiffStat::default().format_badge(), "");
    }

    #[test]
    fn tool_cleaning_and_cluster_summaries_produce_calm_labels() {
        assert_eq!(
            clean_tool_label_and_summary(
                "process",
                "Run shell command: find crates -name \"Cargo.toml\" (cwd: .)"
            ),
            ("Bash".into(), "find crates -name \"Cargo.toml\"".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("process", "Run argv: /bin/cat .live_gate.fifo"),
            ("Bash".into(), "/bin/cat .live_gate.fifo".into())
        );
        assert_eq!(
            clean_tool_label_and_summary(
                "read_project_manifest",
                "Run read_project_manifest invocation"
            ),
            ("Read manifest".into(), String::new())
        );
        assert_eq!(
            clean_tool_label_and_summary("read_file", "Read docs/README.md"),
            ("Read".into(), "docs/README.md".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("edit_file", "Edit src/lib.rs"),
            ("Edit".into(), "src/lib.rs".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("write_file", "Write a.rs"),
            ("Write".into(), "a.rs".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("list_directory", "List ."),
            ("List".into(), ".".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("list_directory", "src"),
            ("List".into(), "src".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("search", "Search needle"),
            ("Search".into(), "needle".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("Glob", "Glob **/*.rs"),
            ("Glob".into(), "**/*.rs".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("git_diff", "Run git_diff invocation"),
            ("Git diff".into(), "working tree".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("git_diff", "git_diff crates/latte-tui"),
            ("Git diff".into(), "crates/latte-tui".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("custom_tool", "custom_tool: target"),
            ("custom_tool".into(), "target".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("custom_tool", "hi\nthere"),
            ("custom_tool".into(), "hi there".into())
        );

        assert_eq!(
            summarize_tool_cluster(&[
                "edit_file",
                "process",
                "process",
                "read_file",
                "search_files",
                "other"
            ]),
            "Edited 1 file · ran 2 commands · read 1 file · searched workspace · 1 tool step"
        );
        assert_eq!(
            summarize_tool_cluster(&[
                "edit_file",
                "write_file",
                "process",
                "read_file",
                "list_directory",
                "grep",
                "Glob",
                "x",
                "y"
            ]),
            "Edited 2 files · ran 1 command · read 2 files · 2 searches · 2 tool steps"
        );
        assert_eq!(summarize_tool_cluster(&[]), "Worked");
    }

    #[test]
    fn markdown_renderer_styles_headings_lists_inline_code_and_fenced_cards() {
        let md = "\
# Overview\n\
\n\
Use `cargo test` with **strict** *care*.\n\
\n\
- First item with `latte-core`\n\
1. Ordered step\n\
\n\
> Quiet note\n\
\n\
---\n\
\n\
```bash\n\
# comment\n\
cargo run -p latte-code -- tui\n\
```";
        let lines = render_markdown_lines(md, 48);
        let text: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Overview"));
        assert!(!text.contains("# Overview"));
        assert!(text.contains("cargo test"));
        assert!(!text.contains("`cargo test`"));
        assert!(text.contains("• First item"));
        assert!(text.contains("1. Ordered step"));
        assert!(text.contains("Quiet note"));
        assert!(!text.contains('▎'));
        assert!(text.contains("bash"));
        assert!(text.contains("cargo run -p latte-code -- tui"));

        // Streaming unclosed fence does not lose content.
        let streaming = render_markdown_lines("```rust\nfn main() {}", 40);
        let streaming_text: String = streaming
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(streaming_text.contains("rust"));
        assert!(streaming_text.contains("fn main() {}"));

        // GFM tables render aligned box-drawn rows with rounded corners.
        let table_md = "\
| Crate | Size | Notes |\n\
| --- | --- | --- |\n\
| `latte-core` | 12K | Pure state |\n\
| `latte-tui` | 48K | Ratatui UI |";
        let table_lines = render_markdown_lines(table_md, 60);
        let table_text: String = table_lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(table_text.contains('╭'));
        assert!(table_text.contains('├'));
        assert!(table_text.contains('╰'));
        assert!(!table_text.contains('┌'));
        assert!(table_text.contains("latte-core"));
        assert!(table_text.contains("Ratatui UI"));
    }

    #[test]
    fn git_status_badges_cover_all_variants() {
        for status in [
            ViewerGitStatus::Added,
            ViewerGitStatus::Modified,
            ViewerGitStatus::Deleted,
            ViewerGitStatus::Renamed,
            ViewerGitStatus::Untracked,
            ViewerGitStatus::Conflicted,
        ] {
            assert_eq!(status.badge().len(), 1);
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn markdown_wells_and_tool_helpers_cover_boundary_paths() {
        // Zero-width and empty/streaming/narrow-table/long-token Markdown edge cases.
        assert!(!render_markdown_lines("hello", 0).is_empty());
        assert!(render_markdown_lines("   \n\n  ", 40).is_empty());
        let tricky = concat!(
            "#### Deep Heading\n\n",
            "***\n___\n\n",
            "* Star item with `unclosed code and **unclosed bold and *unclosed italic\n",
            "+ Plus item with superlongunbreakableidentifierwithoutspaces1234567890\n",
            "12) Paren numbered item\n\n",
            "| ColA | ColB | ColC |\n",
            "| --- | --- | --- |\n",
            "| `very_long_cell_one` | **very_long_cell_two** | 中英文很长单元格 |\n",
            "| ragged |\n\n",
            "| not a table |\n",
            "| missing separator |\n\n",
            "```rust\n",
            "```\n\n",
            "```rust\n",
            "// comment line\n",
            "\tlet long_indented_value = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\";\n",
            "        deeply_indented_when_width_is_very_small_token_here\n",
            "```",
            "\n\n```sh\n# streaming unclosed fence\necho hi"
        );
        let narrow_lines = render_markdown_lines(tricky, 26);
        let narrow_text = narrow_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(narrow_text.contains("Deep Heading"));
        assert!(narrow_text.contains("• Star item"));
        assert!(narrow_text.contains("12) Paren numbered"));
        assert!(narrow_text.contains('╭'));
        assert!(narrow_text.contains('…'));
        assert!(narrow_text.contains("not a table"));
        assert!(narrow_text.contains("// comment line"));
        assert!(narrow_text.contains("echo hi"));

        // Tool label cleaning & cluster summary singular/plural branches.
        assert_eq!(
            clean_tool_label_and_summary("process", "Run shell command: ls -la (cwd: .)"),
            ("Bash".into(), "ls -la".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("read_file", "Read src/lib.rs"),
            ("Read".into(), "src/lib.rs".into())
        );
        assert_eq!(
            clean_tool_label_and_summary(
                "read_project_manifest",
                "Run read_project_manifest invocation"
            ),
            ("Read manifest".into(), String::new())
        );
        assert_eq!(
            clean_tool_label_and_summary("edit_file", "src/lib.rs"),
            ("Edit".into(), "src/lib.rs".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("write_file", "new.txt"),
            ("Write".into(), "new.txt".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("list_directory", "crates"),
            ("List".into(), "crates".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("search", "needle"),
            ("Search".into(), "needle".into())
        );
        assert_eq!(
            clean_tool_label_and_summary("custom_tool", "  "),
            ("custom_tool".into(), String::new())
        );
        assert_eq!(summarize_tool_cluster(&[]), "Worked");
        assert_eq!(
            summarize_tool_cluster(&["process", "read_file", "edit_file", "search", "git_diff"]),
            "Edited 1 file · ran 1 command · read 1 file · searched workspace · 1 tool step"
        );
        assert_eq!(
            summarize_tool_cluster(&[
                "process",
                "process",
                "read_file",
                "read_project_manifest",
                "write_file",
                "edit_file",
                "list_directory",
                "search",
                "search",
                "git_diff",
                "git_status"
            ]),
            "Edited 2 files · ran 2 commands · read 3 files · 2 searches · 2 tool steps"
        );
    }
}
