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
    sync::Arc,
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
    ViewerDiffLine, ViewerDiffLineKind, ViewerDiffStat, ViewerFileDiff, ViewerFilePreview,
    ViewerGitChange, ViewerGitStatus, ViewerHighlightKind, ViewerHighlightSpan, ViewerTreeEntry,
    WorkspaceViewerUpdate,
};

/// Cloneable handle to one workspace's read-only `latte-lens` engine.
#[derive(Clone, Debug)]
pub struct LensWorker {
    workspace: Arc<HeadlessWorkspace>,
}

impl LensWorker {
    /// Creates a worker anchored at `root`.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self {
            workspace: Arc::new(HeadlessWorkspace::new(root)),
        }
    }

    /// Loads the bounded workspace tree and read-only Git change summary.
    #[must_use]
    pub fn refresh(&self, request_id: u64) -> WorkspaceViewerUpdate {
        let tree_snap = match self.workspace.list_tree() {
            Ok(snap) => snap,
            Err(error) => return WorkspaceViewerUpdate::Error(error.to_string()),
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
            Err(error) => WorkspaceViewerUpdate::Error(error.to_string()),
        }
    }

    /// Loads a bounded, syntax-highlighted preview for one relative file path.
    #[must_use]
    pub fn load_preview(&self, request_id: u64, path: &str) -> WorkspaceViewerUpdate {
        match self.workspace.load_preview(Path::new(path)) {
            Ok(snap) => WorkspaceViewerUpdate::FilePreview {
                request_id,
                preview: map_preview(snap),
            },
            Err(error) => WorkspaceViewerUpdate::Error(error.to_string()),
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
            Err(error) => WorkspaceViewerUpdate::Error(error.to_string()),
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

fn map_preview(snap: FilePreviewSnapshot) -> ViewerFilePreview {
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
    }
}

fn map_diff(snap: FileDiffSnapshot) -> ViewerFileDiff {
    let lines = snap
        .lines
        .into_iter()
        .zip(snap.annotations)
        .map(|(text, ann)| ViewerDiffLine {
            text,
            kind: map_diff_line_kind(ann.kind),
            old_line: ann.old_line,
            new_line: ann.new_line,
        })
        .collect();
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
        assert!(matches!(traversal, WorkspaceViewerUpdate::Error(_)));
        let traversal_dir = worker.expand_directory(1, "../outside");
        assert!(matches!(traversal_dir, WorkspaceViewerUpdate::Error(_)));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn lens_worker_reads_git_status_and_annotated_diff() {
        let dir = TempDir::new().unwrap();
        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(dir.path())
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
}
