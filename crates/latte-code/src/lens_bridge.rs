//! Thin, read-only bridge from `latte_lens::headless::HeadlessWorkspace` to
//! `latte_tui::widgets::WorkspaceViewerUpdate`.
//!
//! All workspace file-tree traversal, content-safe previewing, syntax
//! highlighting, and read-only Git diff parsing live in `latte-lens`; this
//! module only translates snapshots into pure UI projections on a background
//! blocking worker so the terminal UI loop never performs filesystem or Git
//! I/O on the render thread.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use latte_lens::{
    diff::DiffLineKind,
    git::FileStatus,
    headless::{
        FileDiffSnapshot, FilePreviewSnapshot, GitChangesSnapshot, HeadlessWorkspace,
        WorkspaceTreeSnapshot,
    },
    preview::HighlightKind,
    tree::FileEntry,
};
use latte_tui::widgets::{
    ViewerDiffLine, ViewerDiffLineKind, ViewerDiffStat, ViewerErrorScope, ViewerFileDiff,
    ViewerFilePreview, ViewerGitChange, ViewerGitStatus, ViewerHighlightKind, ViewerHighlightSpan,
    ViewerTreeEntry, WorkspaceViewerUpdate,
};

/// Upper bound on annotated unified diff lines transferred to the TUI per file.
const MAX_VIEWER_DIFF_LINES: usize = 2_000;
/// Upper bound for any single background workspace viewer request.
const VIEWER_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Cloneable handle to one workspace's read-only `latte-lens` engine with
/// per-channel latest-request coalescing.
#[derive(Clone, Debug)]
pub struct LensWorker {
    root: PathBuf,
    workspace: Arc<HeadlessWorkspace>,
    latest_refresh: Arc<AtomicU64>,
    latest_preview: Arc<AtomicU64>,
    latest_diff: Arc<AtomicU64>,
}

impl LensWorker {
    /// Creates a worker anchored at `root`.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self {
            workspace: Arc::new(HeadlessWorkspace::new(root.clone())),
            root,
            latest_refresh: Arc::new(AtomicU64::new(0)),
            latest_preview: Arc::new(AtomicU64::new(0)),
            latest_diff: Arc::new(AtomicU64::new(0)),
        }
    }

    fn dispatch_bounded<W, F>(
        latest: Arc<AtomicU64>,
        guard_id: u64,
        scope: ViewerErrorScope,
        work: W,
        deliver: F,
    ) where
        W: FnOnce() -> WorkspaceViewerUpdate + Send + 'static,
        F: FnOnce(WorkspaceViewerUpdate) + Send + 'static,
    {
        tokio::spawn(async move {
            if latest.load(Ordering::Acquire) > guard_id {
                return;
            }
            let latest_inner = Arc::clone(&latest);
            let result = tokio::time::timeout(
                VIEWER_REQUEST_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    if latest_inner.load(Ordering::Acquire) > guard_id {
                        return None;
                    }
                    Some(work())
                }),
            )
            .await;
            match result {
                Ok(Ok(Some(update))) => deliver(update),
                Ok(Ok(None)) => {}
                Ok(Err(error)) => deliver(WorkspaceViewerUpdate::Error {
                    scope,
                    message: format!("Workspace viewer task failed: {error}"),
                }),
                Err(_) => deliver(WorkspaceViewerUpdate::Error {
                    scope,
                    message: "Workspace viewer request timed out".into(),
                }),
            }
        });
    }

    /// Dispatches a coalesced, timeout-bounded workspace refresh onto the
    /// blocking pool and forwards the resulting update via `deliver`.
    pub fn dispatch_refresh<F>(&self, request_id: u64, deliver: F)
    where
        F: FnOnce(WorkspaceViewerUpdate) + Send + 'static,
    {
        self.latest_refresh.fetch_max(request_id, Ordering::AcqRel);
        let worker = self.clone();
        Self::dispatch_bounded(
            Arc::clone(&self.latest_refresh),
            request_id,
            ViewerErrorScope::Refresh { request_id },
            move || worker.refresh(request_id),
            deliver,
        );
    }

    /// Dispatches a generation-checked, timeout-bounded lazy directory expansion.
    pub fn dispatch_expand_dir<F>(&self, refresh_gen: u64, dir_path: String, deliver: F)
    where
        F: FnOnce(WorkspaceViewerUpdate) + Send + 'static,
    {
        let worker = self.clone();
        Self::dispatch_bounded(
            Arc::clone(&self.latest_refresh),
            refresh_gen,
            ViewerErrorScope::ExpandDir { refresh_gen },
            move || worker.expand_directory(refresh_gen, &dir_path),
            deliver,
        );
    }

    /// Dispatches a coalesced, timeout-bounded file preview request.
    pub fn dispatch_preview<F>(&self, request_id: u64, path: String, deliver: F)
    where
        F: FnOnce(WorkspaceViewerUpdate) + Send + 'static,
    {
        self.latest_preview.fetch_max(request_id, Ordering::AcqRel);
        let worker = self.clone();
        Self::dispatch_bounded(
            Arc::clone(&self.latest_preview),
            request_id,
            ViewerErrorScope::Preview { request_id },
            move || worker.load_preview(request_id, &path),
            deliver,
        );
    }

    /// Dispatches a coalesced, timeout-bounded file diff request.
    pub fn dispatch_diff<F>(&self, request_id: u64, path: String, deliver: F)
    where
        F: FnOnce(WorkspaceViewerUpdate) + Send + 'static,
    {
        self.latest_diff.fetch_max(request_id, Ordering::AcqRel);
        let worker = self.clone();
        Self::dispatch_bounded(
            Arc::clone(&self.latest_diff),
            request_id,
            ViewerErrorScope::Diff { request_id },
            move || worker.load_diff(request_id, &path),
            deliver,
        );
    }

    /// Loads the bounded workspace tree and read-only Git change summary.
    #[must_use]
    pub fn refresh(&self, request_id: u64) -> WorkspaceViewerUpdate {
        let tree_snap = match self.workspace.list_tree() {
            Ok(snap) => snap,
            Err(error) => {
                return WorkspaceViewerUpdate::Error {
                    scope: ViewerErrorScope::Refresh { request_id },
                    message: error.to_string(),
                };
            }
        };
        let (git_snap, git_error) = match self.workspace.load_git_changes() {
            Ok(snap) => (snap, None),
            Err(error) => (GitChangesSnapshot::default(), Some(error.to_string())),
        };
        snapshot_to_update(request_id, tree_snap, git_snap, git_error)
    }

    /// Lazily expands one relative directory below the workspace root.
    #[must_use]
    pub fn expand_directory(&self, refresh_gen: u64, dir_path: &str) -> WorkspaceViewerUpdate {
        match self.workspace.expand_directory(Path::new(dir_path)) {
            Ok(snap) => {
                let children = snap
                    .entries
                    .into_iter()
                    .map(|entry| map_tree_entry(&entry, &snap.unloaded_directories))
                    .collect();
                WorkspaceViewerUpdate::DirectoryExpanded {
                    refresh_gen,
                    dir_path: dir_path.to_owned(),
                    children,
                    truncated: snap.truncated,
                }
            }
            Err(error) => WorkspaceViewerUpdate::Error {
                scope: ViewerErrorScope::ExpandDir { refresh_gen },
                message: error.to_string(),
            },
        }
    }

    /// Loads a bounded, syntax-highlighted preview for one relative file path.
    #[must_use]
    pub fn load_preview(&self, request_id: u64, path: &str) -> WorkspaceViewerUpdate {
        match self.workspace.load_preview(Path::new(path)) {
            Ok(snap) => {
                let raw_text = (!snap.truncated && snap.unsupported_reason.is_none())
                    .then(|| {
                        let target = self.root.join(&snap.path);
                        std::fs::symlink_metadata(&target)
                            .ok()
                            .filter(|meta| {
                                meta.file_type().is_file() && meta.len() <= 2 * 1024 * 1024
                            })
                            .and_then(|_| std::fs::read_to_string(&target).ok())
                    })
                    .flatten();
                WorkspaceViewerUpdate::FilePreview {
                    request_id,
                    preview: map_preview(snap, raw_text),
                }
            }
            Err(error) => WorkspaceViewerUpdate::Error {
                scope: ViewerErrorScope::Preview { request_id },
                message: error.to_string(),
            },
        }
    }

    /// Loads an annotated unified diff for one relative file path.
    #[must_use]
    pub fn load_diff(&self, request_id: u64, path: &str) -> WorkspaceViewerUpdate {
        match self.workspace.load_file_diff(Path::new(path)) {
            Ok(snap) => WorkspaceViewerUpdate::FileDiff {
                request_id,
                diff: map_diff(snap),
            },
            Err(error) => WorkspaceViewerUpdate::Error {
                scope: ViewerErrorScope::Diff { request_id },
                message: error.to_string(),
            },
        }
    }
}

fn snapshot_to_update(
    request_id: u64,
    tree_snap: WorkspaceTreeSnapshot,
    git_snap: GitChangesSnapshot,
    git_error: Option<String>,
) -> WorkspaceViewerUpdate {
    let unloaded = tree_snap.unloaded_directories;
    let tree = tree_snap
        .entries
        .into_iter()
        .map(|entry| map_tree_entry(&entry, &unloaded))
        .collect();
    let git_changes = git_snap
        .changes
        .into_iter()
        .map(|change| ViewerGitChange {
            path: display_rel_path(&change.path),
            original_path: change.original_path.as_deref().map(display_rel_path),
            status: map_git_status(change.status),
            diff_stat: change.diff_stat.map(|stat| ViewerDiffStat {
                added: stat.added,
                deleted: stat.deleted,
                binary: stat.binary,
            }),
        })
        .collect();
    WorkspaceViewerUpdate::Snapshot {
        request_id,
        tree,
        tree_truncated: tree_snap.truncated,
        is_git_repo: git_snap.is_git_repo,
        branch: git_snap.branch,
        git_changes,
        git_error,
    }
}

fn map_tree_entry(
    entry: &FileEntry,
    unloaded: &std::collections::HashSet<PathBuf>,
) -> ViewerTreeEntry {
    let path = display_rel_path(&entry.relative);
    let name = entry
        .relative
        .file_name()
        .map_or_else(|| path.clone(), |n| n.to_string_lossy().into_owned());
    let is_expanded = entry.is_dir && !unloaded.contains(&entry.relative) && entry.depth == 0;
    let status = entry
        .status
        .map(map_git_status)
        .or_else(|| entry.contains_changes.then_some(ViewerGitStatus::Modified));
    ViewerTreeEntry {
        path,
        name,
        depth: entry.depth,
        is_dir: entry.is_dir,
        is_expanded,
        status,
    }
}

fn map_preview(snap: FilePreviewSnapshot, raw_text: Option<String>) -> ViewerFilePreview {
    let highlights = snap
        .highlights
        .into_iter()
        .map(|line_spans| {
            line_spans
                .into_iter()
                .map(|span| ViewerHighlightSpan {
                    start: span.range.start,
                    end: span.range.end,
                    kind: map_highlight_kind(span.kind),
                })
                .collect()
        })
        .collect();
    ViewerFilePreview {
        path: display_rel_path(&snap.path),
        lines: snap.lines,
        highlights,
        truncated: snap.truncated,
        show_line_numbers: snap.show_line_numbers,
        unsupported_reason: snap.unsupported_reason,
        raw_text,
    }
}

fn is_noisy_git_diff_header(
    text: &str,
    kind: ViewerDiffLineKind,
    has_staged_section: bool,
) -> bool {
    if kind != ViewerDiffLineKind::Metadata {
        return false;
    }
    let trimmed = text.trim();
    if !has_staged_section && trimmed == "── WORKTREE ──" {
        return true;
    }
    trimmed.starts_with("diff --git ")
        || trimmed.starts_with("index ")
        || trimmed.starts_with("--- ")
        || trimmed.starts_with("+++ ")
        || trimmed == "new file mode 100644"
        || trimmed == "deleted file mode 100644"
        || trimmed.starts_with("similarity index ")
}

fn map_diff(snap: FileDiffSnapshot) -> ViewerFileDiff {
    let total_lines = snap.lines.len();
    let has_staged_section = snap.lines.iter().any(|l| l.trim() == "── STAGED ──");
    let mut lines: Vec<ViewerDiffLine> = snap
        .lines
        .into_iter()
        .zip(snap.annotations)
        .take(MAX_VIEWER_DIFF_LINES)
        .filter_map(|(text, ann)| {
            let kind = map_diff_line_kind(ann.kind);
            (!is_noisy_git_diff_header(&text, kind, has_staged_section)).then_some(ViewerDiffLine {
                text,
                kind,
                old_line: ann.old_line,
                new_line: ann.new_line,
            })
        })
        .collect();
    if total_lines > MAX_VIEWER_DIFF_LINES {
        lines.push(ViewerDiffLine {
            text: format!("… diff truncated at {MAX_VIEWER_DIFF_LINES} of {total_lines} lines"),
            kind: ViewerDiffLineKind::Metadata,
            old_line: None,
            new_line: None,
        });
    }
    ViewerFileDiff {
        path: display_rel_path(&snap.path),
        status: snap.status.map(map_git_status),
        lines,
        added: snap.added,
        deleted: snap.deleted,
    }
}

const fn map_git_status(status: FileStatus) -> ViewerGitStatus {
    if status.is_untracked() {
        return ViewerGitStatus::Untracked;
    }
    match (status.index, status.worktree) {
        ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D') => ViewerGitStatus::Conflicted,
        ('R', _) | (_, 'R') => ViewerGitStatus::Renamed,
        ('D', _) | (_, 'D') => ViewerGitStatus::Deleted,
        ('A', _) | (_, 'A') => ViewerGitStatus::Added,
        _ => ViewerGitStatus::Modified,
    }
}

const fn map_highlight_kind(kind: HighlightKind) -> ViewerHighlightKind {
    match kind {
        HighlightKind::Comment | HighlightKind::MdQuote | HighlightKind::MdRule => {
            ViewerHighlightKind::Comment
        }
        HighlightKind::String | HighlightKind::MdCode | HighlightKind::MdCodeBlock => {
            ViewerHighlightKind::String
        }
        HighlightKind::Keyword | HighlightKind::Attribute | HighlightKind::MdListMarker => {
            ViewerHighlightKind::Keyword
        }
        HighlightKind::Function | HighlightKind::MdLink => ViewerHighlightKind::Function,
        HighlightKind::Type => ViewerHighlightKind::Type,
        HighlightKind::Number | HighlightKind::Constant => ViewerHighlightKind::Number,
        HighlightKind::MdHeading | HighlightKind::MdStrong => ViewerHighlightKind::Heading,
        HighlightKind::SearchMatch
        | HighlightKind::Search
        | HighlightKind::NavigationTarget
        | HighlightKind::NavigationHover => ViewerHighlightKind::Accent,
        HighlightKind::MdEmphasis
        | HighlightKind::MdStrikethrough
        | HighlightKind::MdRaw
        | HighlightKind::ImagePixel { .. } => ViewerHighlightKind::Plain,
    }
}

const fn map_diff_line_kind(kind: DiffLineKind) -> ViewerDiffLineKind {
    match kind {
        DiffLineKind::Metadata | DiffLineKind::NoNewline => ViewerDiffLineKind::Metadata,
        DiffLineKind::Hunk => ViewerDiffLineKind::Hunk,
        DiffLineKind::Context => ViewerDiffLineKind::Context,
        DiffLineKind::Addition => ViewerDiffLineKind::Added,
        DiffLineKind::Deletion => ViewerDiffLineKind::Removed,
    }
}

fn display_rel_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};
    use tempfile::TempDir;

    #[test]
    fn lens_worker_lists_previews_expands_and_rejects_traversal() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src/nested")).unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            "pub fn greet() -> &'static str {\n    \"hello\"\n}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/nested/mod.rs"),
            "pub const X: u8 = 1;\n",
        )
        .unwrap();

        let worker = LensWorker::new(dir.path().to_path_buf());
        let WorkspaceViewerUpdate::Snapshot {
            request_id,
            tree,
            is_git_repo,
            git_changes,
            git_error,
            ..
        } = worker.refresh(1)
        else {
            panic!("expected Snapshot");
        };
        assert_eq!(request_id, 1);
        assert!(!is_git_repo);
        assert!(git_error.is_none());
        assert!(git_changes.is_empty());
        assert!(tree.iter().any(|e| e.path == "src" && e.is_dir));
        assert!(tree.iter().any(|e| e.path == "src/lib.rs" && !e.is_dir));

        let WorkspaceViewerUpdate::DirectoryExpanded {
            refresh_gen,
            dir_path,
            children,
            ..
        } = worker.expand_directory(1, "src/nested")
        else {
            panic!("expected DirectoryExpanded");
        };
        assert_eq!(refresh_gen, 1);
        assert_eq!(dir_path, "src/nested");
        assert!(children.iter().any(|e| e.path == "src/nested/mod.rs"));

        let WorkspaceViewerUpdate::FilePreview {
            request_id,
            preview,
        } = worker.load_preview(2, "src/lib.rs")
        else {
            panic!("expected FilePreview");
        };
        assert_eq!(request_id, 2);
        assert_eq!(preview.path, "src/lib.rs");
        assert!(preview.lines[0].contains("pub fn greet"));
        assert!(!preview.highlights.is_empty());

        let traversal = worker.load_preview(3, "../etc/passwd");
        assert!(matches!(
            traversal,
            WorkspaceViewerUpdate::Error {
                scope: ViewerErrorScope::Preview { request_id: 3 },
                ..
            }
        ));
        let traversal_dir = worker.expand_directory(1, "../outside");
        assert!(matches!(
            traversal_dir,
            WorkspaceViewerUpdate::Error {
                scope: ViewerErrorScope::ExpandDir { refresh_gen: 1 },
                ..
            }
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn lens_worker_reads_git_status_and_annotated_diff() {
        let dir = TempDir::new().unwrap();
        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env("HOME", dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q", "-b", "main"]);
        fs::write(
            dir.path().join("app.rs"),
            "fn main() {\n    println!(\"v1\");\n}\n",
        )
        .unwrap();
        run_git(&["add", "app.rs"]);
        run_git(&["commit", "-q", "-m", "initial"]);

        fs::write(
            dir.path().join("app.rs"),
            "fn main() {\n    println!(\"v2\");\n}\n",
        )
        .unwrap();
        fs::write(dir.path().join("blob.bin"), b"\x00\x01\x02\x03").unwrap();
        fs::create_dir_all(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/inside.rs"), "pub const A: u8 = 1;\n").unwrap();

        let worker = LensWorker::new(dir.path().to_path_buf());
        let WorkspaceViewerUpdate::Snapshot {
            request_id,
            is_git_repo,
            branch,
            git_changes,
            git_error,
            ..
        } = worker.refresh(1)
        else {
            panic!("expected Snapshot");
        };
        assert_eq!(request_id, 1);
        assert!(is_git_repo);
        assert!(git_error.is_none());
        assert_eq!(branch.as_deref(), Some("main"));
        let app_change = git_changes
            .iter()
            .find(|c| c.path == "app.rs")
            .expect("app.rs change");
        assert_eq!(app_change.status, ViewerGitStatus::Modified);
        assert_eq!(
            app_change.diff_stat,
            Some(ViewerDiffStat {
                added: 1,
                deleted: 1,
                binary: false,
            })
        );
        let bin_change = git_changes
            .iter()
            .find(|c| c.path == "blob.bin")
            .expect("blob.bin change");
        assert_eq!(
            bin_change.diff_stat,
            Some(ViewerDiffStat {
                added: 0,
                deleted: 0,
                binary: true,
            })
        );

        let WorkspaceViewerUpdate::FileDiff { request_id, diff } = worker.load_diff(4, "app.rs")
        else {
            panic!("expected FileDiff");
        };
        assert_eq!(request_id, 4);
        assert_eq!(diff.path, "app.rs");

        // Subdirectory workspace only surfaces workspace-relative changes inside `sub/`.
        let sub_worker = LensWorker::new(dir.path().join("sub"));
        let WorkspaceViewerUpdate::Snapshot {
            tree: sub_tree,
            git_changes: sub_changes,
            ..
        } = sub_worker.refresh(1)
        else {
            panic!("expected sub Snapshot");
        };
        assert!(sub_tree.iter().all(|e| e.path != "app.rs"));
        assert_eq!(sub_changes.len(), 1);
        assert_eq!(sub_changes[0].path, "inside.rs");
        let WorkspaceViewerUpdate::FileDiff { diff: sub_diff, .. } =
            sub_worker.load_diff(1, &sub_changes[0].path)
        else {
            panic!("expected sub FileDiff");
        };
        assert_eq!(sub_diff.path, "inside.rs");
        assert!(sub_diff.status.is_some());
        assert!(
            diff.lines
                .iter()
                .any(|l| l.kind == ViewerDiffLineKind::Added)
        );
        assert!(
            diff.lines
                .iter()
                .any(|l| l.kind == ViewerDiffLineKind::Removed)
        );

        // Cover status/highlight/diff-kind mappings exhaustively.
        assert_eq!(
            map_git_status(FileStatus {
                index: '?',
                worktree: '?'
            }),
            ViewerGitStatus::Untracked
        );
        assert_eq!(
            map_git_status(FileStatus {
                index: 'A',
                worktree: ' '
            }),
            ViewerGitStatus::Added
        );
        assert_eq!(
            map_git_status(FileStatus {
                index: 'D',
                worktree: ' '
            }),
            ViewerGitStatus::Deleted
        );
        assert_eq!(
            map_git_status(FileStatus {
                index: 'R',
                worktree: ' '
            }),
            ViewerGitStatus::Renamed
        );
        assert_eq!(
            map_git_status(FileStatus {
                index: 'U',
                worktree: 'U'
            }),
            ViewerGitStatus::Conflicted
        );
        assert_eq!(
            map_highlight_kind(HighlightKind::Comment),
            ViewerHighlightKind::Comment
        );
        assert_eq!(
            map_highlight_kind(HighlightKind::String),
            ViewerHighlightKind::String
        );
        assert_eq!(
            map_highlight_kind(HighlightKind::Keyword),
            ViewerHighlightKind::Keyword
        );
        assert_eq!(
            map_highlight_kind(HighlightKind::Function),
            ViewerHighlightKind::Function
        );
        assert_eq!(
            map_highlight_kind(HighlightKind::Type),
            ViewerHighlightKind::Type
        );
        assert_eq!(
            map_highlight_kind(HighlightKind::Number),
            ViewerHighlightKind::Number
        );
        assert_eq!(
            map_highlight_kind(HighlightKind::MdHeading),
            ViewerHighlightKind::Heading
        );
        assert_eq!(
            map_highlight_kind(HighlightKind::SearchMatch),
            ViewerHighlightKind::Accent
        );
        assert_eq!(
            map_highlight_kind(HighlightKind::MdEmphasis),
            ViewerHighlightKind::Plain
        );
        assert_eq!(
            map_diff_line_kind(DiffLineKind::Metadata),
            ViewerDiffLineKind::Metadata
        );
        assert_eq!(
            map_diff_line_kind(DiffLineKind::Hunk),
            ViewerDiffLineKind::Hunk
        );
        assert_eq!(
            map_diff_line_kind(DiffLineKind::Context),
            ViewerDiffLineKind::Context
        );
    }

    #[tokio::test]
    async fn lens_worker_dispatch_coalesces_requests_and_truncates_large_diffs() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src/deep")).unwrap();
        fs::write(
            dir.path().join("src/deep/file.rs"),
            "pub const N: u8 = 1;\n",
        )
        .unwrap();
        let worker = LensWorker::new(dir.path().to_path_buf());

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // Dispatch refresh, expand_dir, preview, and diff through the bounded async path.
        let tx1 = tx.clone();
        worker.dispatch_refresh(1, move |u| {
            let _ = tx1.send(u);
        });
        assert!(matches!(
            rx.recv().await,
            Some(WorkspaceViewerUpdate::Snapshot { request_id: 1, .. })
        ));

        let tx2 = tx.clone();
        worker.dispatch_expand_dir(1, "src/deep".into(), move |u| {
            let _ = tx2.send(u);
        });
        assert!(matches!(
            rx.recv().await,
            Some(WorkspaceViewerUpdate::DirectoryExpanded { refresh_gen: 1, .. })
        ));

        let tx3 = tx.clone();
        worker.dispatch_preview(1, "src/deep/file.rs".into(), move |u| {
            let _ = tx3.send(u);
        });
        assert!(matches!(
            rx.recv().await,
            Some(WorkspaceViewerUpdate::FilePreview { request_id: 1, .. })
        ));

        let tx4 = tx.clone();
        worker.dispatch_diff(1, "src/deep/file.rs".into(), move |u| {
            let _ = tx4.send(u);
        });
        assert!(matches!(
            rx.recv().await,
            Some(WorkspaceViewerUpdate::FileDiff { request_id: 1, .. })
        ));

        // Coalescing: mark latest_preview ahead of an older request_id so it short-circuits.
        worker.latest_preview.store(10, Ordering::Release);
        let tx_stale = tx.clone();
        worker.dispatch_preview(5, "src/deep/file.rs".into(), move |u| {
            let _ = tx_stale.send(u);
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            rx.try_recv().is_err(),
            "stale coalesced request must not deliver"
        );

        // Large diff truncation at MAX_VIEWER_DIFF_LINES.
        let total = MAX_VIEWER_DIFF_LINES + 50;
        let snap = FileDiffSnapshot {
            path: PathBuf::from("big.txt"),
            status: Some(FileStatus {
                index: ' ',
                worktree: 'M',
            }),
            lines: (0..total).map(|i| format!("+line {i}")).collect(),
            annotations: (0..total)
                .map(|i| latte_lens::diff::DiffLineAnnotation {
                    kind: DiffLineKind::Addition,
                    old_line: None,
                    new_line: Some(i + 1),
                })
                .collect(),
            added: total,
            deleted: 0,
        };
        let mapped = map_diff(snap);
        assert_eq!(mapped.lines.len(), MAX_VIEWER_DIFF_LINES + 1);
        assert_eq!(
            mapped.lines.last().unwrap().kind,
            ViewerDiffLineKind::Metadata
        );
        assert!(mapped.lines.last().unwrap().text.contains("truncated"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn map_diff_strips_noisy_plumbing_headers_while_preserving_dual_sections() {
        // Plumbing headers (`diff --git`, `index`, `---`, `+++`, solitary `── WORKTREE ──`) are stripped,
        // while dual `── STAGED ──` + `── WORKTREE ──` section headers remain intact.
        let mixed_snap = FileDiffSnapshot {
            path: PathBuf::from("src/lib.rs"),
            status: Some(FileStatus {
                index: 'M',
                worktree: 'M',
            }),
            lines: vec![
                "── STAGED ──".into(),
                "diff --git a/src/lib.rs b/src/lib.rs".into(),
                "index 111..222 100644".into(),
                "--- a/src/lib.rs".into(),
                "+++ b/src/lib.rs".into(),
                "@@ -1 +1 @@".into(),
                "+staged".into(),
                "── WORKTREE ──".into(),
                "old mode 100644".into(),
                "new mode 100755".into(),
                "new file mode 100644".into(),
                "deleted file mode 100644".into(),
                "similarity index 98%".into(),
                "rename from a.rs".into(),
                "rename to b.rs".into(),
                "@@ -2 +2 @@".into(),
                "+worktree".into(),
            ],
            annotations: vec![
                latte_lens::diff::DiffLineAnnotation {
                    kind: DiffLineKind::Metadata,
                    old_line: None,
                    new_line: None,
                };
                5
            ]
            .into_iter()
            .chain([
                latte_lens::diff::DiffLineAnnotation {
                    kind: DiffLineKind::Hunk,
                    old_line: None,
                    new_line: None,
                },
                latte_lens::diff::DiffLineAnnotation {
                    kind: DiffLineKind::Addition,
                    old_line: None,
                    new_line: Some(1),
                },
            ])
            .chain(vec![
                latte_lens::diff::DiffLineAnnotation {
                    kind: DiffLineKind::Metadata,
                    old_line: None,
                    new_line: None,
                };
                8
            ])
            .chain([
                latte_lens::diff::DiffLineAnnotation {
                    kind: DiffLineKind::Hunk,
                    old_line: None,
                    new_line: None,
                },
                latte_lens::diff::DiffLineAnnotation {
                    kind: DiffLineKind::Addition,
                    old_line: None,
                    new_line: Some(2),
                },
            ])
            .collect(),
            added: 2,
            deleted: 0,
        };
        let mixed = map_diff(mixed_snap);
        let texts: Vec<&str> = mixed.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "── STAGED ──",
                "@@ -1 +1 @@",
                "+staged",
                "── WORKTREE ──",
                "old mode 100644",
                "new mode 100755",
                "rename from a.rs",
                "rename to b.rs",
                "@@ -2 +2 @@",
                "+worktree",
            ]
        );

        // Mode-only change (`chmod +x` with zero content hunks) preserves `old mode` / `new mode`.
        let mode_only = map_diff(FileDiffSnapshot {
            path: PathBuf::from("scripts/run.sh"),
            status: Some(FileStatus {
                index: ' ',
                worktree: 'M',
            }),
            lines: vec![
                "── WORKTREE ──".into(),
                "diff --git a/scripts/run.sh b/scripts/run.sh".into(),
                "old mode 100644".into(),
                "new mode 100755".into(),
            ],
            annotations: vec![
                latte_lens::diff::DiffLineAnnotation {
                    kind: DiffLineKind::Metadata,
                    old_line: None,
                    new_line: None,
                };
                4
            ],
            added: 0,
            deleted: 0,
        });
        let mode_texts: Vec<&str> = mode_only.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(mode_texts, vec!["old mode 100644", "new mode 100755"]);
    }
}
