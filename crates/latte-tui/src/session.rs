//! Transcript-first Session v2 presentation.
//!
//! This reducer owns only local text, focus, scroll, and a single safe
//! follow-up queue. It has no provider, repository, or effect authority.

use crate::{
    ConnectionState, TuiError,
    command::{
        ArgumentPolicy, BUILTINS, BuiltinCommand, CommandAvailability, CommandContext,
        CommandDescriptor, SlashResolution, command_availability, resolve_slash, slash_suggestions,
    },
    widgets::{
        TabBarHitboxes, TabItem, ViewerGitStatus, WorkspaceViewerProjection, WorkspaceViewerUpdate,
        clean_tool_label_and_summary, palette, render_code_well, render_diff_well,
        render_markdown_lines, render_tab_bar, summarize_tool_cluster, word_wrap,
    },
};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use latte_core::{
    ContextUsage, EffectId, FailureCode, IdSource, QueuedFollowUpStatus, SessionId,
    SessionLifecycle, SessionPendingRequest, SessionSnapshot, SessionSummary,
    SessionTransientProgress, SessionTurnStatus, SessionTurnSummary, SystemIdSource,
    TranscriptEntry, TranscriptKind, TurnId, redact_session_text,
};
#[cfg(test)]
use latte_core::{SessionEvent, SessionEventEnvelope};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    buffer::CellWidth,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use std::{
    collections::{BTreeSet, VecDeque},
    io::{self, IsTerminal},
    sync::mpsc::Receiver,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const CTRL_C_EXIT_WINDOW: Duration = Duration::from_secs(2);
const CTRL_C_DUPLICATE_WINDOW: Duration = Duration::from_millis(120);
const PROVIDER_SETUP_GUIDANCE: &str = "Provider setup required: configure default_model and providers in ~/.latte/latte-code.jsonc, then restart Latte Code";
const MODEL_NOT_CONFIGURED: &str = "Not configured";

/// Session-only projection boundary; snapshots are authoritative after any
/// event gap and transient progress must be discarded.
pub trait SessionProjectionClient {
    fn snapshots(&mut self) -> Result<Vec<SessionSnapshot>, String>;
    fn session_catalog(&mut self) -> Result<Vec<SessionSummary>, String>;
    fn session(&mut self, session_id: SessionId) -> Result<SessionSnapshot, String>;
    fn exact_session_catalog(&mut self, query: &str) -> Result<Vec<SessionSummary>, String>;
    fn exact_session(&mut self, query: &str) -> Result<Option<SessionSnapshot>, String> {
        let matches = self.exact_session_catalog(query)?;
        let [session] = matches.as_slice() else {
            return Ok(None);
        };
        self.session(session.session_id).map(Some)
    }
    fn search_session_catalog(&mut self, query: &str) -> Result<Vec<SessionSummary>, String>;
    fn poll(&mut self) -> SessionProjectionPoll;

    /// Read-only next-request context usage for one session (exact bytes,
    /// estimated tokens, discard count, proactive-compaction flag).
    fn context_usage(&mut self, session_id: SessionId) -> Result<ContextUsage, String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionProjectionPoll {
    Event,
    Empty,
    Lagged(u64),
    Closed,
    Error(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum SessionUiInput {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
    Resize(u16, u16),
    /// Confirms that the current model state reached a terminal frame. This
    /// arms only the exact permission request visible in that frame.
    FrameRendered,
    Snapshot(Vec<SessionSnapshot>),
    SessionCatalog(Vec<SessionSummary>),
    SessionCatalogReady {
        sessions: Vec<SessionSummary>,
        query: Option<String>,
    },
    SessionOpened(Box<SessionSnapshot>),
    #[cfg(test)]
    Event(SessionEventEnvelope),
    Progress(SessionTransientProgress),
    Lagged,
    Connected,
    Disconnected,
    CommandError(String),
    CommandCompleted(String),
    CompactionError(String),
    CompactionCompleted(String),
    SubmissionAssigned {
        submission_id: u64,
        session_id: SessionId,
    },
    SubmissionError {
        submission_id: u64,
    },
    QueueSubmissionUncertain {
        submission_id: u64,
    },
    SubmissionCompleted {
        submission_id: u64,
    },
    QueueAccepted {
        submission_id: u64,
        queue_id: Option<String>,
    },
    QueueStatus {
        session_id: SessionId,
        queue_id: String,
        status: QueuedFollowUpStatus,
    },
    InputSubmissionError {
        submission_id: u64,
    },
    InputSubmissionCompleted {
        submission_id: u64,
    },
    ModelSwitchError {
        switch_id: u64,
        error: String,
    },
    ModelSwitchCompleted {
        switch_id: u64,
    },
    PermissionModeError {
        change_id: u64,
        session_id: SessionId,
        error: String,
    },
    PermissionModeCompleted {
        change_id: u64,
        session_id: SessionId,
        mode: latte_core::PermissionMode,
        permission_mode_version: u64,
    },
    Tick,
    /// Read-only next-request context usage refreshed alongside a snapshot
    /// reload. Carries the session id so a stale fetch for a since-deselected
    /// session can never paint the wrong meter.
    ContextUsage {
        session_id: SessionId,
        usage: Box<ContextUsage>,
    },
    /// Read-only workspace file tree, syntax-highlighted preview, or Git diff
    /// pushed asynchronously from the background `latte-lens` worker.
    ViewerUpdate(Box<WorkspaceViewerUpdate>),
}

/// Runtime completion delivered back to the terminal adapter. Submission
/// feedback carries the reducer-issued identity so an old async failure can
/// never restore a newer prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionUiFeedback {
    SubmissionAssigned {
        submission_id: u64,
        session_id: SessionId,
    },
    SubmissionResult {
        submission_id: u64,
        result: Result<String, String>,
    },
    QueueAccepted {
        submission_id: u64,
        queue_id: Option<String>,
    },
    QueueUncertain {
        submission_id: u64,
        error: String,
    },
    QueueStatus {
        session_id: SessionId,
        queue_id: String,
        status: QueuedFollowUpStatus,
    },
    InputSubmissionResult {
        submission_id: u64,
        result: Result<String, String>,
    },
    ModelSwitchResult {
        switch_id: u64,
        result: Result<String, String>,
    },
    PermissionModeResult {
        change_id: u64,
        session_id: SessionId,
        mode: latte_core::PermissionMode,
        result: Result<u64, String>,
    },
    Command(Result<String, String>),
    Compaction(Result<String, String>),
    SessionManagement(Result<SessionManagementOutcome, String>),
    ViewerUpdate(Box<WorkspaceViewerUpdate>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionManagementOutcome {
    Updated(String),
    Forked(SessionId),
}

impl SessionUiFeedback {
    #[must_use]
    pub const fn assigned(submission_id: u64, session_id: SessionId) -> Self {
        Self::SubmissionAssigned {
            submission_id,
            session_id,
        }
    }

    #[must_use]
    pub fn submission(submission_id: u64, result: Result<String, String>) -> Self {
        Self::SubmissionResult {
            submission_id,
            result,
        }
    }

    #[must_use]
    pub fn queue_accepted(submission_id: u64, queue_id: Option<String>) -> Self {
        Self::QueueAccepted {
            submission_id,
            queue_id,
        }
    }

    #[must_use]
    pub fn queue_uncertain(submission_id: u64, error: String) -> Self {
        Self::QueueUncertain {
            submission_id,
            error,
        }
    }

    #[must_use]
    pub fn queue_status(
        session_id: SessionId,
        queue_id: String,
        status: QueuedFollowUpStatus,
    ) -> Self {
        Self::QueueStatus {
            session_id,
            queue_id,
            status,
        }
    }

    #[must_use]
    pub fn input_submission(submission_id: u64, result: Result<String, String>) -> Self {
        Self::InputSubmissionResult {
            submission_id,
            result,
        }
    }

    #[must_use]
    pub fn command(result: Result<String, String>) -> Self {
        Self::Command(result)
    }

    #[must_use]
    pub fn compaction(result: Result<String, String>) -> Self {
        Self::Compaction(result)
    }

    #[must_use]
    pub fn session_management(result: Result<SessionManagementOutcome, String>) -> Self {
        Self::SessionManagement(result)
    }

    #[must_use]
    pub fn model_switch(switch_id: u64, result: Result<String, String>) -> Self {
        Self::ModelSwitchResult { switch_id, result }
    }

    #[must_use]
    pub fn permission_mode(
        change_id: u64,
        session_id: SessionId,
        mode: latte_core::PermissionMode,
        result: Result<u64, String>,
    ) -> Self {
        Self::PermissionModeResult {
            change_id,
            session_id,
            mode,
            result,
        }
    }

    #[must_use]
    pub fn viewer_update(update: WorkspaceViewerUpdate) -> Self {
        Self::ViewerUpdate(Box::new(update))
    }
}

/// UI commands are session-level requests. The caller maps them to the
/// headless service; the reducer never executes effects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionUiAction {
    Start {
        submission_id: u64,
        prompt: String,
    },
    StartWithModel {
        submission_id: u64,
        prompt: String,
        provider_name: String,
        model: String,
    },
    FollowUp {
        submission_id: u64,
        session_id: SessionId,
        expected_session_revision: u64,
        expected_permission_mode: Option<latte_core::PermissionMode>,
        uncertain_queue_id: Option<String>,
        prompt: String,
    },
    QueueFollowUp {
        submission_id: u64,
        queue_id: String,
        session_id: SessionId,
        expected_permission_mode: Option<latte_core::PermissionMode>,
        prompt: String,
    },
    CheckQueuedFollowUp {
        session_id: SessionId,
        queue_id: String,
        include_queued: bool,
    },
    Cancel {
        session_id: SessionId,
    },
    ResolvePermission {
        session_id: SessionId,
        request_id: String,
        allow: bool,
    },
    ProvideInput {
        submission_id: u64,
        session_id: SessionId,
        request_id: String,
        value: String,
    },
    /// Explicit terminal acknowledgement that an already-started external
    /// effect has an unknown outcome. This is deliberately separate from
    /// normal permission approval and requires its own confirmation chord.
    ReconcileUnknown {
        session_id: SessionId,
        effect_id: EffectId,
    },
    CompactSession {
        session_id: SessionId,
    },
    ShowSessions {
        query: Option<String>,
    },
    SearchSessions {
        query: String,
    },
    RenameSession {
        session_id: SessionId,
        title: String,
    },
    ForkSession {
        session_id: SessionId,
        title: Option<String>,
    },
    OpenSession {
        session_id: SessionId,
    },
    SwitchModel {
        switch_id: u64,
        session_id: SessionId,
        expected_session_revision: u64,
        provider_name: String,
        model: String,
    },
    SetPermissionMode {
        change_id: u64,
        session_id: Option<SessionId>,
        expected_permission_mode_version: Option<u64>,
        mode: latte_core::PermissionMode,
    },
    RefreshSnapshots,
    /// Request a bounded background refresh of the workspace tree and Git
    /// changes via `latte-lens`.
    ViewerRefresh {
        request_id: u64,
    },
    /// Request lazy expansion of one relative directory in the right pane's
    /// `Files` tree via `latte-lens`.
    ViewerExpandDir {
        refresh_gen: u64,
        path: String,
    },
    /// Request a content-safe, syntax-highlighted file preview via
    /// `latte-lens`.
    ViewerLoadPreview {
        request_id: u64,
        path: String,
    },
    /// Request an annotated unified diff for one relative path via
    /// `latte-lens`.
    ViewerLoadDiff {
        request_id: u64,
        path: String,
    },
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingPermissionMode {
    change_id: u64,
    session_id: SessionId,
    target: latte_core::PermissionMode,
    rollback: latte_core::PermissionMode,
    rollback_version: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum QueuedSubmissionTracker {
    AwaitingReceipt {
        queue_id: String,
    },
    ReconcilingPriorQueue {
        queue_id: String,
    },
    Tracked {
        queue_id: String,
        dispatched_turn_id: Option<TurnId>,
    },
    LegacyUntracked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct UncertainQueueRetry {
    session_id: SessionId,
    prompt: String,
    queue_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSubmission {
    pub submission_id: u64,
    pub prompt: String,
    pub session_id: Option<SessionId>,
    pub after_sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingInputSubmission {
    pub submission_id: u64,
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub request_id: String,
    pub value: String,
    pub after_sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingModelSwitch {
    pub switch_id: u64,
    pub session_id: SessionId,
    pub provider_name: String,
    pub model: String,
}

/// Secret-free startup information used only to present the environment that
/// the CLI has already resolved. Provider credentials and configuration
/// fingerprints deliberately have no representation here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionStartupPresentation {
    pub default_provider: String,
    pub default_model: String,
    pub model_catalog: Vec<SessionModelOption>,
    pub workspace_display: String,
    pub permission_mode: SessionPermissionMode,
}

/// Secret-free provider/model row displayed by `/model`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionModelOption {
    pub provider_name: String,
    pub model: String,
    pub name: Option<String>,
    pub is_default: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelPickerState {
    query: String,
    index: usize,
}

/// Alias for [`latte_core::PermissionMode`] kept on the TUI session surface.
pub type SessionPermissionMode = latte_core::PermissionMode;

/// Active tab inside the right-hand workspace pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RightPaneTab {
    #[default]
    Overview,
    Files,
    Diff,
}

impl RightPaneTab {
    const ALL: [Self; 3] = [Self::Overview, Self::Files, Self::Diff];

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Overview => Self::Files,
            Self::Files => Self::Diff,
            Self::Diff => Self::Overview,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Files => "Files",
            Self::Diff => "Diff",
        }
    }
}

/// The composer is the default and owns every printable character. Transcript
/// shortcuts are reachable only after an explicit mode switch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionFocus {
    #[default]
    Composer,
    Navigation,
}

/// Explicit session target. A new draft has no durable Session identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveSession {
    SessionDraft,
    Existing(SessionId),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SlashPopupState {
    #[default]
    Eligible,
    Dismissed,
}

#[derive(Clone, Debug, Default)]
struct SubmissionRefreshState {
    composer: bool,
    queue_uncertain: bool,
    input: bool,
}

#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct SessionUiModel {
    /// Environment metadata resolved by the startup composition root. This is
    /// display-only and intentionally excludes every credential-bearing
    /// provider field.
    pub startup: Option<SessionStartupPresentation>,
    /// Projection order is authoritative. The TUI keeps the focused session by
    /// identity across refreshes but never compares per-session sequence values.
    pub sessions: Vec<SessionSnapshot>,
    pub session_catalog: Vec<SessionSummary>,
    pub active_session: Option<ActiveSession>,
    pub selected: usize,
    pub composer: String,
    pub input: String,
    /// Byte offset from the end of `composer` (`0` = caret at the end).
    composer_tail_offset: usize,
    /// Byte offset from the end of `input` (`0` = caret at the end).
    input_tail_offset: usize,
    /// Submitted prompts in chronological order for Up/Down history recall.
    pub history: Vec<String>,
    history_index: Option<usize>,
    history_saved_draft: String,
    /// Active session permission mode (`Ask`, `AutoEdit`, `FullAuto`).
    pub permission_mode: latte_core::PermissionMode,
    draft_permission_mode: latte_core::PermissionMode,
    pending_permission_mode: Option<PendingPermissionMode>,
    last_settled_permission_mode_id: u64,
    /// Most recent redacted runtime submission error reason, if any.
    last_submission_error: Option<String>,
    last_input_submission_error: Option<String>,
    /// Wrapped display rows above the current transcript tail. Zero follows
    /// new durable cards; `u16::MAX` represents the oldest available row.
    pub scroll: u16,
    pub connection: ConnectionState,
    pub progress: Vec<SessionTransientProgress>,
    pub status: String,
    /// Transient user-visible notice from slash validation, disabled command
    /// invocation, or manual compaction feedback.
    pub command_notice: Option<String>,
    pub help: bool,
    /// Explicit command palette opened by Ctrl+P. Keeping this as local UI
    /// state means no palette command can bypass the typed runtime boundary.
    pub command_palette: bool,
    pub command_index: usize,
    slash_index: usize,
    slash_popup_state: SlashPopupState,
    pub session_picker: bool,
    pub session_index: usize,
    model_picker: Option<ModelPickerState>,
    pub pending_model_selection: Option<(String, String)>,
    pub focus: SessionFocus,
    pub navigation_index: usize,
    pub expanded_actions: BTreeSet<String>,
    pub size: (u16, u16),
    /// At most one local queued composer submission, dispatched only after a
    /// freshly loaded completed/ready snapshot.
    #[cfg(test)]
    pub queued_follow_up: Option<String>,
    /// Locally projected user message retained until a matching durable user
    /// transcript entry arrives. While present the composer is intentionally
    /// locked, preventing duplicate Enter dispatches.
    pub pending_submission: Option<PendingSubmission>,
    /// Prompt held locally until an in-flight permission-mode change for the
    /// same session is durably confirmed by the server. If the mode update
    /// fails, the prompt is restored to the composer without ever being sent.
    gated_permission_submission: Option<(SessionId, String)>,
    /// Identity bound to an in-flight `QueueFollowUp`.
    queued_submission: Option<(u64, QueuedSubmissionTracker)>,
    /// Preserves the client-minted `queue_id` after an ambiguous queue transport
    /// failure so a user retry deduplicates idempotently on the server.
    uncertain_queue_retry: Option<UncertainQueueRetry>,
    /// A next-message text displaced while an earlier submission is restored
    /// after a persistence failure. It returns to the composer after the
    /// restored submission is durably accepted, so eager typing is never lost.
    deferred_composer_text: Option<String>,
    /// A request-scoped input value retained until its exact durable input
    /// card is observed. It is independent from the composer submission so a
    /// provider/configuration failure cannot consume or restore the wrong
    /// editor.
    pub pending_input_submission: Option<PendingInputSubmission>,
    /// The composer remains locked until the authoritative snapshot contains
    /// the selected binding, preventing a follow-up from racing the switch.
    pub pending_model_switch: Option<PendingModelSwitch>,
    /// Session currently running an explicit idle `/compact` command.
    pub pending_compaction: Option<SessionId>,
    /// Permission decisions are accepted only after the exact request has
    /// reached a rendered frame. Projection updates are processed before
    /// terminal input, so this barrier prevents an already-buffered `d` or
    /// Ctrl+A from resolving a request the user has never seen.
    rendered_permission_request: Option<(SessionId, String)>,
    input_target: Option<(SessionId, String)>,
    submission_refresh: SubmissionRefreshState,
    /// Secret-safe presentation copy for a correlated failure before the
    /// submission became durable. Provider/runtime failures are transcript
    /// cards and never take this prompt-restoration path.
    pub submission_error: Option<String>,
    pub next_submission_id: u64,
    pub next_model_switch_id: u64,
    pub next_permission_mode_id: u64,
    /// A reconciliation acknowledgement is high-impact: it records the
    /// unknown effect as failed and terminalizes the linked child. Opening
    /// this state is not itself an action; only Ctrl+A can dispatch it.
    pub reconciliation_confirmation: Option<(SessionId, EffectId)>,
    /// Event-only hint retained until the next authoritative snapshot. Normal
    /// projection snapshots derive the same identifier from their durable
    /// failure card, so this is never an authority source.
    pub reconciliation_hint: Option<(SessionId, EffectId)>,
    /// A first Ctrl+C interrupts active work and arms a short, explicit exit
    /// confirmation. Only a second Ctrl+C inside the window exits the TUI.
    pub ctrl_c_exit_armed_until: Option<Instant>,
    /// Some PTY hosts surface one physical Ctrl+C as both a key event and a
    /// SIGINT. Debounce those duplicate delivery paths without weakening the
    /// two-press confirmation.
    pub ctrl_c_last_observed_at: Option<Instant>,
    /// Read-only context-usage projection for the session the meter was last
    /// fetched for. The status bar renders it only when that session is the
    /// selected one; refreshes piggyback on authoritative snapshot reloads, so
    /// it is display-only and never an authority source.
    pub context_usage: Option<(SessionId, ContextUsage)>,
    /// Whether the right tabbed workspace pane (`Overview` / `Files` / `Diff`)
    /// is visible on wide viewports (`width >= 104 && height >= 12`).
    pub right_pane_open: bool,
    /// Active tab inside the right workspace pane.
    pub right_pane_tab: RightPaneTab,
    /// Optional user-resized width for the right workspace pane (`Ctrl+Left` /
    /// `Ctrl+Right` or dragging the vertical divider). When `None`, the pane
    /// auto-sizes to its active tab (compact for `Overview`, wider for code
    /// preview and `Diff`).
    pub right_pane_width: Option<u16>,
    /// Whether inline tool metadata and result wells are expanded in the
    /// transcript (`Ctrl+O`).
    pub tools_expanded: bool,
    /// Pure read-only workspace projection fed asynchronously by `latte-lens`.
    pub viewer: WorkspaceViewerProjection,
    /// Currently selected relative file path for preview or diff inspection.
    pub viewer_selected_file: Option<String>,
    /// Selected row index inside the `Files` tree list.
    pub viewer_tree_index: usize,
    /// When `true`, the `Files` tab displays the syntax-highlighted code
    /// preview well instead of the file tree.
    pub viewer_files_in_preview: bool,
    /// Selected index inside the `Diff` changed-files list.
    pub viewer_diff_index: usize,
    /// Vertical scroll offset inside the right workspace pane (`Files` / `Diff`).
    pub viewer_v_scroll: u16,
    /// Horizontal pan offset inside code preview and diff wells.
    pub viewer_h_scroll: u16,
    /// Active mouse drag state for the 1px vertical pane divider.
    dragging_split: bool,
}

impl Default for SessionUiModel {
    fn default() -> Self {
        Self {
            startup: None,
            sessions: Vec::new(),
            session_catalog: Vec::new(),
            active_session: None,
            selected: 0,
            composer: String::new(),
            input: String::new(),
            composer_tail_offset: 0,
            input_tail_offset: 0,
            history: Vec::new(),
            history_index: None,
            history_saved_draft: String::new(),
            permission_mode: latte_core::PermissionMode::Ask,
            draft_permission_mode: latte_core::PermissionMode::Ask,
            pending_permission_mode: None,
            last_settled_permission_mode_id: 0,
            last_submission_error: None,
            last_input_submission_error: None,
            scroll: 0,
            connection: ConnectionState::Connected,
            progress: Vec::new(),
            status: "Ready".into(),
            command_notice: None,
            help: false,
            command_palette: false,
            command_index: 0,
            slash_index: 0,
            slash_popup_state: SlashPopupState::Eligible,
            session_picker: false,
            session_index: 0,
            model_picker: None,
            pending_model_selection: None,
            focus: SessionFocus::Composer,
            navigation_index: 0,
            expanded_actions: BTreeSet::new(),
            size: (80, 24),
            #[cfg(test)]
            queued_follow_up: None,
            pending_submission: None,
            gated_permission_submission: None,
            queued_submission: None,
            uncertain_queue_retry: None,
            deferred_composer_text: None,
            pending_input_submission: None,
            pending_model_switch: None,
            pending_compaction: None,
            rendered_permission_request: None,
            input_target: None,
            submission_refresh: SubmissionRefreshState::default(),
            submission_error: None,
            next_submission_id: 1,
            next_model_switch_id: 1,
            next_permission_mode_id: 1,
            reconciliation_confirmation: None,
            reconciliation_hint: None,
            ctrl_c_exit_armed_until: None,
            ctrl_c_last_observed_at: None,
            context_usage: None,
            right_pane_open: true,
            right_pane_tab: RightPaneTab::Overview,
            right_pane_width: None,
            tools_expanded: false,
            viewer: WorkspaceViewerProjection::default(),
            viewer_selected_file: None,
            viewer_tree_index: 0,
            viewer_files_in_preview: false,
            viewer_diff_index: 0,
            viewer_v_scroll: 0,
            viewer_h_scroll: 0,
            dragging_split: false,
        }
    }
}

impl SessionUiModel {
    #[must_use]
    pub fn with_startup(startup: SessionStartupPresentation) -> Self {
        let pending_model_selection = (!startup.default_provider.is_empty()
            && !startup.default_model.is_empty())
        .then(|| {
            (
                startup.default_provider.clone(),
                startup.default_model.clone(),
            )
        });
        let status = if pending_model_selection.is_some() {
            "Ready".into()
        } else {
            PROVIDER_SETUP_GUIDANCE.into()
        };
        let permission_mode = startup.permission_mode;
        Self {
            startup: Some(startup),
            pending_model_selection,
            permission_mode,
            draft_permission_mode: permission_mode,
            status,
            active_session: Some(ActiveSession::SessionDraft),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn selected_session(&self) -> Option<&SessionSnapshot> {
        match self.active_session {
            Some(ActiveSession::SessionDraft) => None,
            Some(ActiveSession::Existing(session_id)) => self
                .sessions
                .iter()
                .find(|session| session.session_id == session_id),
            None => self.sessions.get(self.selected),
        }
    }
    #[must_use]
    pub fn authority_enabled(&self) -> bool {
        self.connection == ConnectionState::Connected
    }

    fn mark_selected_permission_rendered(&mut self) {
        self.rendered_permission_request = self.selected_session().and_then(|session| {
            let SessionPendingRequest::Permission { request_id, .. } = session.pending.as_ref()?
            else {
                return None;
            };
            Some((session.session_id, request_id.clone()))
        });
    }

    fn permission_was_rendered(&self, session_id: SessionId, request_id: &str) -> bool {
        self.rendered_permission_request.as_ref().is_some_and(
            |(rendered_session_id, rendered_request_id)| {
                *rendered_session_id == session_id && rendered_request_id == request_id
            },
        )
    }
}

#[allow(clippy::too_many_lines)]
pub fn reduce(model: &mut SessionUiModel, input: SessionUiInput) -> Vec<SessionUiAction> {
    match input {
        SessionUiInput::Resize(width, height) => model.size = (width, height),
        SessionUiInput::FrameRendered => model.mark_selected_permission_rendered(),
        SessionUiInput::Connected => {
            model.connection = ConnectionState::Connected;
            model.progress.clear();
            model.status = "Connected".into();
        }
        SessionUiInput::Disconnected => {
            model.connection = ConnectionState::Disconnected;
            model.pending_compaction = None;
            model.status = "Disconnected: actions disabled".into();
        }
        SessionUiInput::Lagged => {
            model.connection = ConnectionState::SnapshotRequired;
            model.progress.clear();
            model.status = "Event gap: reloading transcript snapshot".into();
            return vec![SessionUiAction::RefreshSnapshots];
        }
        SessionUiInput::Snapshot(sessions) => {
            let selected_id = model.selected_session().map(|session| session.session_id);
            model.sessions = sessions;
            if model.active_session == Some(ActiveSession::SessionDraft)
                && let Some(pending) = model.pending_submission.as_ref()
                && let Some(session_id) = pending.session_id
                && model
                    .sessions
                    .iter()
                    .any(|session| session.session_id == session_id)
            {
                model.active_session = Some(ActiveSession::Existing(session_id));
            }
            model.selected = selected_id
                .or(match model.active_session {
                    Some(ActiveSession::Existing(session_id)) => Some(session_id),
                    Some(ActiveSession::SessionDraft) | None => None,
                })
                .and_then(|id| {
                    model
                        .sessions
                        .iter()
                        .position(|session| session.session_id == id)
                })
                .unwrap_or(0)
                .min(model.sessions.len().saturating_sub(1));
            model.navigation_index = model.navigation_index.min(
                action_keys(model.selected_session())
                    .len()
                    .saturating_sub(1),
            );
            model.connection = ConnectionState::Connected;
            model.progress.clear();
            model.status = "Transcript synchronized".into();
            if model
                .selected_session()
                .is_some_and(session_blocks_overlays)
            {
                close_overlays_for_blocking_session(model);
            }
            if model
                .selected_session()
                .is_some_and(|session| session.active_turn_id.is_none())
                && model.command_notice.as_deref() == Some("Cancelling active turn…")
            {
                model.command_notice = None;
            }
            model.reconciliation_hint = model.selected_session().and_then(|session| {
                reconciliation_effect_from_snapshot(session)
                    .map(|effect_id| (session.session_id, effect_id))
            });
            reconcile_pending_submission(model);
            reconcile_pending_input_submission(model);
            reconcile_pending_model_switch(model);
            finalize_failed_submissions_after_snapshot(model);
            restore_stranded_legacy_queued_submission(model);
            #[cfg(test)]
            restore_stranded_follow_up(model);
            synchronize_input_target(model);
            sync_selected_permission_mode(model);
            if model
                .reconciliation_confirmation
                .as_ref()
                .is_some_and(|(session_id, effect_id)| {
                    model.selected_session().is_none_or(|session| {
                        session.session_id != *session_id
                            || session.lifecycle != SessionLifecycle::ReconciliationRequired
                            || reconciliation_effect_id(model, session).as_ref() != Some(effect_id)
                    })
                })
            {
                model.reconciliation_confirmation = None;
            }
            #[cfg(test)]
            if model.queued_follow_up.is_some()
                && let Some((session_id, expected_session_revision, expected_permission_mode)) =
                    model
                        .selected_session()
                        .filter(|session| {
                            session.lifecycle == SessionLifecycle::Ready
                                && model
                                    .pending_permission_mode
                                    .is_none_or(|pending| pending.session_id != session.session_id)
                        })
                        .map(|session| {
                            (
                                session.session_id,
                                session.session_revision,
                                session.permission_mode,
                            )
                        })
                && let Some(submission_id) = model
                    .pending_submission
                    .as_ref()
                    .map(|submission| submission.submission_id)
            {
                let prompt = model.queued_follow_up.take().unwrap_or_default();
                return vec![SessionUiAction::FollowUp {
                    submission_id,
                    session_id,
                    expected_session_revision,
                    expected_permission_mode: Some(expected_permission_mode),
                    uncertain_queue_id: None,
                    prompt,
                }];
            }
            let check_actions = pending_queued_follow_up_check_actions(model);
            if !check_actions.is_empty() {
                return check_actions;
            }
        }
        SessionUiInput::SessionCatalog(sessions) => {
            model.session_catalog = sessions;
            model.session_index = model
                .session_index
                .min(model.session_catalog.len().saturating_sub(1));
        }
        SessionUiInput::SessionCatalogReady { sessions, query } => {
            model.session_catalog = sessions;
            model.session_index = 0;
            let Some(query) = query.filter(|query| !query.is_empty()) else {
                model.session_picker = true;
                model.status = if model.session_catalog.is_empty() {
                    "No saved sessions".into()
                } else {
                    "Select a session to resume".into()
                };
                return Vec::new();
            };
            let matches = model
                .session_catalog
                .iter()
                .filter(|session| session.session_id.to_string() == query || session.title == query)
                .map(|session| session.session_id)
                .collect::<Vec<_>>();
            if matches.len() == 1 {
                return vec![SessionUiAction::OpenSession {
                    session_id: matches[0],
                }];
            }
            model.session_picker = true;
            model.status = if model.session_catalog.is_empty() {
                format!("No exact session match for {query}")
            } else if matches.is_empty() {
                format!(
                    "{} sessions match {query}; choose one",
                    model.session_catalog.len()
                )
            } else {
                format!("Multiple sessions match {query}; choose one")
            };
        }
        SessionUiInput::SessionOpened(snapshot) => {
            let snapshot = *snapshot;
            let session_id = snapshot.session_id;
            let same_session = model
                .selected_session()
                .is_some_and(|current| current.session_id == session_id);
            if !same_session {
                model.command_notice = None;
                model.command_palette = false;
                model.help = false;
                model.uncertain_queue_retry = None;
            }
            model.sessions = vec![snapshot];
            model.selected = 0;
            model.active_session = Some(ActiveSession::Existing(session_id));
            model.session_picker = false;
            if model
                .selected_session()
                .is_some_and(session_blocks_overlays)
            {
                close_overlays_for_blocking_session(model);
            }
            if model
                .selected_session()
                .is_some_and(|session| session.active_turn_id.is_none())
                && model.command_notice.as_deref() == Some("Cancelling active turn…")
            {
                model.command_notice = None;
            }
            model.progress.clear();
            model.scroll = 0;
            model.status = format!("Resumed session {session_id}");
            model.reconciliation_hint = model.selected_session().and_then(|session| {
                reconciliation_effect_from_snapshot(session)
                    .map(|effect_id| (session.session_id, effect_id))
            });
            reconcile_pending_submission(model);
            reconcile_pending_input_submission(model);
            reconcile_pending_model_switch(model);
            finalize_failed_submissions_after_snapshot(model);
            restore_stranded_legacy_queued_submission(model);
            #[cfg(test)]
            restore_stranded_follow_up(model);
            synchronize_input_target(model);
            sync_selected_permission_mode(model);
            let check_actions = pending_queued_follow_up_check_actions(model);
            if !check_actions.is_empty() {
                return check_actions;
            }
        }
        SessionUiInput::ContextUsage { session_id, usage } => {
            model.context_usage = Some((session_id, *usage));
        }
        #[cfg(test)]
        SessionUiInput::Event(event) => {
            let Some(session) = model
                .sessions
                .iter_mut()
                .find(|session| session.session_id == event.session_id)
            else {
                return vec![SessionUiAction::RefreshSnapshots];
            };
            if event.session_revision != session.session_revision.saturating_add(1) {
                model.connection = ConnectionState::SnapshotRequired;
                model.progress.clear();
                return vec![SessionUiAction::RefreshSnapshots];
            }
            session.session_revision = event.session_revision;
            session.sequence = event.sequence;
            match event.event {
                SessionEvent::LifecycleChanged { lifecycle, .. } => session.lifecycle = lifecycle,
                SessionEvent::TranscriptAppended { entry } => {
                    session.transcript.entries.push(entry);
                }
                SessionEvent::TurnLinked { turn } => {
                    session.latest_turn_id = Some(turn.turn_id);
                    session.active_turn_id = Some(turn.turn_id);
                    session.turns.push(turn);
                    session.lifecycle = SessionLifecycle::Running;
                }
                SessionEvent::BindingChanged { .. } => {
                    model.connection = ConnectionState::SnapshotRequired;
                    return vec![SessionUiAction::RefreshSnapshots];
                }
                SessionEvent::ReconciliationRequired { effect_id, .. } => {
                    session.lifecycle = SessionLifecycle::ReconciliationRequired;
                    model.reconciliation_hint = Some((session.session_id, effect_id));
                }
            }
            if model
                .selected_session()
                .is_some_and(session_blocks_overlays)
            {
                close_overlays_for_blocking_session(model);
            }
            reconcile_pending_submission(model);
            reconcile_pending_input_submission(model);
            synchronize_input_target(model);
        }
        SessionUiInput::Progress(progress) => record_progress(model, progress),
        SessionUiInput::CommandError(error) => {
            let notice = format!("Command rejected: {error}");
            model.status.clone_from(&notice);
            model.command_notice = Some(notice);
        }
        SessionUiInput::CommandCompleted(message) => model.status = message,
        SessionUiInput::CompactionError(error) => {
            model.pending_compaction = None;
            let notice = format!("Compaction failed: {error}");
            model.status.clone_from(&notice);
            model.command_notice = Some(notice);
            return vec![SessionUiAction::RefreshSnapshots];
        }
        SessionUiInput::CompactionCompleted(message) => {
            model.pending_compaction = None;
            model.status.clone_from(&message);
            model.command_notice = Some(message);
            return vec![SessionUiAction::RefreshSnapshots];
        }
        SessionUiInput::ModelSwitchError { switch_id, error } => {
            if model
                .pending_model_switch
                .as_ref()
                .is_some_and(|pending| pending.switch_id == switch_id)
            {
                model.pending_model_switch = None;
                let notice = format!("Model switch rejected: {error}");
                model.status.clone_from(&notice);
                model.command_notice = Some(notice);
            }
        }
        SessionUiInput::ModelSwitchCompleted { switch_id } => {
            if model
                .pending_model_switch
                .as_ref()
                .is_some_and(|pending| pending.switch_id == switch_id)
            {
                model.status = "Model switch accepted; synchronizing session".into();
                return vec![SessionUiAction::RefreshSnapshots];
            }
        }
        SessionUiInput::PermissionModeCompleted {
            change_id,
            session_id,
            mode,
            permission_mode_version,
        } => {
            if change_id <= model.last_settled_permission_mode_id {
                return vec![SessionUiAction::RefreshSnapshots];
            }
            if let Some(pending) = model.pending_permission_mode.as_mut()
                && pending.session_id == session_id
                && change_id < pending.change_id
            {
                model.last_settled_permission_mode_id = change_id;
                let (rb_mode, rb_ver) = model
                    .sessions
                    .iter_mut()
                    .find(|session| session.session_id == session_id)
                    .map_or((mode, permission_mode_version), |session| {
                        apply_session_permission_mode(session, mode, permission_mode_version)
                    });
                pending.rollback = rb_mode;
                pending.rollback_version = rb_ver;
                return Vec::new();
            }
            if model
                .pending_permission_mode
                .as_ref()
                .is_some_and(|pending| {
                    pending.session_id == session_id && pending.change_id == change_id
                })
            {
                model.pending_permission_mode = None;
            }
            model.last_settled_permission_mode_id = change_id;
            let (effective_mode, effective_ver) = model
                .sessions
                .iter_mut()
                .find(|session| session.session_id == session_id)
                .map_or((mode, permission_mode_version), |session| {
                    apply_session_permission_mode(session, mode, permission_mode_version)
                });
            sync_selected_permission_mode(model);
            let superseded = effective_ver > permission_mode_version;
            if model
                .selected_session()
                .is_some_and(|session| session.session_id == session_id)
            {
                if superseded {
                    model.command_notice = None;
                    model.status = format!(
                        "Permission mode synchronized ({})",
                        effective_mode.card_label()
                    );
                } else {
                    set_notice(
                        model,
                        format!("Permission mode set to {}", mode.card_label()),
                    );
                }
            }
            if model
                .gated_permission_submission
                .as_ref()
                .is_some_and(|(gated_session, _)| *gated_session == session_id)
                && let Some((_, prompt)) = model.gated_permission_submission.take()
            {
                if effective_mode == mode {
                    return dispatch_confirmed_session_submission(model, session_id, prompt);
                }
                restore_prompt_to_composer(model, prompt);
                set_notice(
                    model,
                    format!(
                        "Permission mode changed to {}; prompt restored for confirmation",
                        effective_mode.card_label()
                    ),
                );
                return Vec::new();
            }
            #[cfg(test)]
            if model.queued_follow_up.is_some()
                && let Some((ready_id, expected_session_revision, expected_permission_mode)) = model
                    .selected_session()
                    .filter(|session| {
                        session.session_id == session_id
                            && session.lifecycle == SessionLifecycle::Ready
                    })
                    .map(|session| {
                        (
                            session.session_id,
                            session.session_revision,
                            session.permission_mode,
                        )
                    })
                && let Some(submission_id) = model
                    .pending_submission
                    .as_ref()
                    .map(|submission| submission.submission_id)
            {
                let prompt = model.queued_follow_up.take().unwrap_or_default();
                return vec![SessionUiAction::FollowUp {
                    submission_id,
                    session_id: ready_id,
                    expected_session_revision,
                    expected_permission_mode: Some(expected_permission_mode),
                    uncertain_queue_id: None,
                    prompt,
                }];
            }
        }
        SessionUiInput::PermissionModeError {
            change_id,
            session_id,
            error,
        } => {
            let Some(pending) = model.pending_permission_mode else {
                return Vec::new();
            };
            if pending.change_id != change_id || pending.session_id != session_id {
                return Vec::new();
            }
            model.pending_permission_mode = None;
            if let Some(session) = model
                .sessions
                .iter_mut()
                .find(|session| session.session_id == session_id)
                && pending.rollback_version >= session.permission_mode_version
            {
                session.permission_mode = pending.rollback;
            }
            sync_selected_permission_mode(model);
            let notice = if model
                .gated_permission_submission
                .as_ref()
                .is_some_and(|(gated_session, _)| *gated_session == session_id)
                && let Some((_, prompt)) = model.gated_permission_submission.take()
            {
                restore_prompt_to_composer(model, prompt);
                format!("Permission mode rejected: {error}; prompt not sent")
            } else {
                format!("Permission mode rejected: {error}")
            };
            model.status.clone_from(&notice);
            model.command_notice = Some(notice);
            return vec![SessionUiAction::RefreshSnapshots];
        }
        SessionUiInput::SubmissionAssigned {
            submission_id,
            session_id,
        } => {
            let assigned = if let Some(pending) = model
                .pending_submission
                .as_mut()
                .filter(|pending| pending.submission_id == submission_id)
            {
                pending.session_id = Some(session_id);
                true
            } else {
                false
            };
            if assigned {
                if model.active_session == Some(ActiveSession::SessionDraft)
                    && let Some(index) = model
                        .sessions
                        .iter()
                        .position(|session| session.session_id == session_id)
                {
                    model.active_session = Some(ActiveSession::Existing(session_id));
                    model.selected = index;
                }
                reconcile_pending_submission(model);
                sync_selected_permission_mode(model);
            }
        }
        SessionUiInput::SubmissionError { submission_id } => {
            if model
                .pending_submission
                .as_ref()
                .is_some_and(|pending| pending.submission_id == submission_id)
            {
                if matches!(
                    model.queued_submission,
                    Some((id, QueuedSubmissionTracker::ReconcilingPriorQueue { .. }))
                        if id == submission_id
                ) {
                    model.queued_submission = None;
                }
                model.submission_refresh.composer = true;
                model.status = "Submission result uncertain; checking durable transcript".into();
                return vec![SessionUiAction::RefreshSnapshots];
            }
        }
        SessionUiInput::QueueSubmissionUncertain { submission_id } => {
            if model
                .pending_submission
                .as_ref()
                .is_some_and(|pending| pending.submission_id == submission_id)
            {
                model.submission_refresh.queue_uncertain = true;
                model.status = "Queue delivery uncertain; checking session state".into();
                return vec![SessionUiAction::RefreshSnapshots];
            }
        }
        SessionUiInput::SubmissionCompleted { submission_id } => {
            if model
                .pending_submission
                .as_ref()
                .is_some_and(|pending| pending.submission_id == submission_id)
            {
                if matches!(
                    model.queued_submission,
                    Some((id, QueuedSubmissionTracker::ReconcilingPriorQueue { .. }))
                        if id == submission_id
                ) {
                    model.queued_submission = None;
                    reconcile_pending_submission(model);
                }
                if model.pending_submission.is_some() {
                    model.status = "Submission accepted; synchronizing transcript".into();
                }
            }
        }
        SessionUiInput::QueueAccepted {
            submission_id,
            queue_id,
        } => {
            let matches_pending = model
                .queued_submission
                .as_ref()
                .is_some_and(|(id, _)| *id == submission_id)
                || (model.queued_submission.is_none()
                    && queue_id.is_some()
                    && model
                        .pending_submission
                        .as_ref()
                        .is_some_and(|p| p.submission_id == submission_id));
            if matches_pending {
                model.submission_refresh.queue_uncertain = false;
                if let Some(queue_id) = queue_id {
                    let existing_turn_id = match model.queued_submission.as_ref() {
                        Some((
                            _,
                            QueuedSubmissionTracker::Tracked {
                                queue_id: existing_id,
                                dispatched_turn_id,
                            },
                        )) if *existing_id == queue_id => *dispatched_turn_id,
                        _ => None,
                    };
                    model.queued_submission = Some((
                        submission_id,
                        QueuedSubmissionTracker::Tracked {
                            queue_id,
                            dispatched_turn_id: existing_turn_id,
                        },
                    ));
                    if existing_turn_id.is_some() {
                        reconcile_pending_submission(model);
                        return Vec::new();
                    }
                    return pending_queued_follow_up_check_actions(model);
                }
                model.queued_submission =
                    Some((submission_id, QueuedSubmissionTracker::LegacyUntracked));
                reconcile_pending_submission(model);
                restore_stranded_legacy_queued_submission(model);
            }
        }
        SessionUiInput::QueueStatus {
            session_id,
            queue_id,
            status,
        } => {
            if let Some(pending) = model.pending_submission.as_ref()
                && pending.session_id == Some(session_id)
                && let Some((
                    tracked_id,
                    QueuedSubmissionTracker::AwaitingReceipt { queue_id: stored }
                    | QueuedSubmissionTracker::ReconcilingPriorQueue { queue_id: stored }
                    | QueuedSubmissionTracker::Tracked {
                        queue_id: stored, ..
                    },
                )) = model.queued_submission.as_ref()
                && *tracked_id == pending.submission_id
                && stored == &queue_id
            {
                model.submission_refresh.queue_uncertain = false;
                match status {
                    QueuedFollowUpStatus::Queued => {
                        model.queued_submission = Some((
                            pending.submission_id,
                            QueuedSubmissionTracker::Tracked {
                                queue_id,
                                dispatched_turn_id: None,
                            },
                        ));
                        model.status = "Submission accepted; synchronizing transcript".into();
                    }
                    QueuedFollowUpStatus::Dispatched { turn_id } => {
                        model.queued_submission = Some((
                            pending.submission_id,
                            QueuedSubmissionTracker::Tracked {
                                queue_id,
                                dispatched_turn_id: Some(turn_id),
                            },
                        ));
                        reconcile_pending_submission(model);
                        if model.pending_submission.is_some() {
                            return vec![SessionUiAction::RefreshSnapshots];
                        }
                    }
                    QueuedFollowUpStatus::Rejected {
                        actual_permission_mode,
                        ..
                    } => restore_queued_submission_with_notice(
                        model,
                        format!(
                            "Permission mode changed to {}; queued prompt restored for confirmation",
                            actual_permission_mode.card_label()
                        ),
                    ),
                    QueuedFollowUpStatus::Discarded => restore_queued_submission_with_notice(
                        model,
                        "Active turn ended before queued follow-up could run; prompt restored",
                    ),
                    QueuedFollowUpStatus::Expired => restore_queued_submission_with_notice(
                        model,
                        "Queued follow-up status expired; prompt restored for confirmation",
                    ),
                }
            } else if model.pending_submission.is_none()
                && model.uncertain_queue_retry.as_ref().is_some_and(|retry| {
                    retry.session_id == session_id && retry.queue_id == queue_id
                })
            {
                return reconcile_uncertain_queue_retry_status(model, status);
            }
        }
        SessionUiInput::InputSubmissionError { submission_id } => {
            if model
                .pending_input_submission
                .as_ref()
                .is_some_and(|pending| pending.submission_id == submission_id)
            {
                model.submission_refresh.input = true;
                model.status = "Input result uncertain; checking durable transcript".into();
                return vec![SessionUiAction::RefreshSnapshots];
            }
        }
        SessionUiInput::InputSubmissionCompleted { submission_id } => {
            if model
                .pending_input_submission
                .as_ref()
                .is_some_and(|pending| pending.submission_id == submission_id)
            {
                model.status = "Input accepted; synchronizing transcript".into();
            }
        }
        SessionUiInput::Key(key) => return reduce_key(model, key),
        SessionUiInput::Mouse(mouse) => return reduce_mouse(model, mouse),
        SessionUiInput::Paste(value) => reduce_paste(model, &value),
        SessionUiInput::ViewerUpdate(update) => {
            let is_snapshot = matches!(*update, WorkspaceViewerUpdate::Snapshot { .. });
            if !model.viewer.apply(*update) {
                return Vec::new();
            }
            if model.viewer.tree.is_empty() {
                model.viewer_tree_index = 0;
            } else {
                model.viewer_tree_index = model
                    .viewer_tree_index
                    .min(model.viewer.tree.len().saturating_sub(1));
            }
            let diff_paths = merged_changed_files(model);
            if diff_paths.is_empty() {
                model.viewer_diff_index = 0;
            } else {
                model.viewer_diff_index = model
                    .viewer_diff_index
                    .min(diff_paths.len().saturating_sub(1));
            }
            if is_snapshot {
                if model.right_pane_tab == RightPaneTab::Diff
                    && model.viewer.active_diff.is_none()
                    && model.viewer.diff_error.is_none()
                    && let Some((target, _, _)) = diff_paths.get(model.viewer_diff_index)
                {
                    let target = target.clone();
                    model.viewer_selected_file = Some(target.clone());
                    let request_id = model.viewer.begin_diff();
                    return vec![SessionUiAction::ViewerLoadDiff {
                        request_id,
                        path: target,
                    }];
                }
                if model.right_pane_tab == RightPaneTab::Files
                    && model.viewer_files_in_preview
                    && model.viewer.active_preview.is_none()
                    && model.viewer.preview_error.is_none()
                    && let Some(target) = model.viewer_selected_file.clone()
                {
                    let request_id = model.viewer.begin_preview();
                    return vec![SessionUiAction::ViewerLoadPreview {
                        request_id,
                        path: target,
                    }];
                }
            }
        }
        SessionUiInput::Tick => {}
    }
    Vec::new()
}

#[allow(clippy::too_many_lines)]
fn reduce_key(model: &mut SessionUiModel, key: KeyEvent) -> Vec<SessionUiAction> {
    reduce_key_at(model, key, Instant::now())
}

fn switch_right_pane_tab(model: &mut SessionUiModel, tab: RightPaneTab) -> Vec<SessionUiAction> {
    model.right_pane_open = true;
    model.right_pane_tab = tab;
    model.viewer_v_scroll = 0;
    model.viewer_h_scroll = 0;
    let mut actions = Vec::new();
    if !model.viewer.initialized {
        let request_id = model.viewer.begin_refresh();
        actions.push(SessionUiAction::ViewerRefresh { request_id });
    }
    if tab == RightPaneTab::Diff {
        let changed = merged_changed_files(model);
        if let Some((path, _, _)) = changed
            .get(model.viewer_diff_index)
            .or_else(|| changed.first())
        {
            let needs_load = model
                .viewer
                .active_diff
                .as_ref()
                .is_none_or(|diff| diff.path != *path);
            model.viewer_selected_file = Some(path.clone());
            if needs_load {
                let request_id = model.viewer.begin_diff();
                actions.push(SessionUiAction::ViewerLoadDiff {
                    request_id,
                    path: path.clone(),
                });
            }
        }
    }
    actions
}

fn open_file_in_preview(model: &mut SessionUiModel, path: String) -> Vec<SessionUiAction> {
    model.right_pane_open = true;
    model.right_pane_tab = RightPaneTab::Files;
    model.viewer_files_in_preview = true;
    model.viewer_selected_file = Some(path.clone());
    model.viewer_v_scroll = 0;
    model.viewer_h_scroll = 0;
    let request_id = model.viewer.begin_preview();
    vec![SessionUiAction::ViewerLoadPreview { request_id, path }]
}

fn open_file_in_diff(model: &mut SessionUiModel, path: String) -> Vec<SessionUiAction> {
    model.right_pane_open = true;
    model.right_pane_tab = RightPaneTab::Diff;
    model.viewer_selected_file = Some(path.clone());
    model.viewer_v_scroll = 0;
    model.viewer_h_scroll = 0;
    let changed = merged_changed_files(model);
    if let Some(idx) = changed.iter().position(|(p, _, _)| p == &path) {
        model.viewer_diff_index = idx;
    }
    let request_id = model.viewer.begin_diff();
    vec![SessionUiAction::ViewerLoadDiff { request_id, path }]
}

fn right_pane_visible(model: &SessionUiModel) -> bool {
    let area = app_rect(Rect::new(0, 0, model.size.0, model.size.1));
    model.right_pane_open && area.width >= 104 && area.height >= 12
}

fn diff_selector_window_start(selected: usize, total: usize, window: usize) -> usize {
    if total <= window || window == 0 {
        0
    } else if selected >= window {
        selected
            .saturating_sub(window.saturating_sub(1))
            .min(total.saturating_sub(window))
    } else {
        0
    }
}

fn adjust_right_pane_width(model: &mut SessionUiModel, delta: i16) {
    let area = app_rect(Rect::new(0, 0, model.size.0, model.size.1));
    if area.width < 104 {
        return;
    }
    let state = visual_state(model);
    let current = viewport_layout(area, state, model).right_pane.width;
    let base = if current > 0 { current } else { 28 };
    let max_right = area.width.saturating_sub(47).max(24);
    let next = if delta >= 0 {
        base.saturating_add(delta.unsigned_abs()).min(max_right)
    } else {
        base.saturating_sub(delta.unsigned_abs()).max(24)
    };
    model.right_pane_open = true;
    model.right_pane_width = Some(next);
}

#[allow(clippy::too_many_lines)]
fn reduce_mouse(model: &mut SessionUiModel, mouse: MouseEvent) -> Vec<SessionUiAction> {
    let area = app_rect(Rect::new(0, 0, model.size.0, model.size.1));
    let state = visual_state(model);
    let layout = viewport_layout(area, state, model);
    let in_right_pane = layout.right_pane.width > 0
        && mouse.column >= layout.right_pane.x
        && mouse.column < layout.right_pane.right()
        && mouse.row >= layout.right_pane.y
        && mouse.row < layout.right_pane.bottom();

    match mouse.kind {
        MouseEventKind::ScrollUp => {
            if in_right_pane {
                if mouse.modifiers.contains(KeyModifiers::SHIFT) {
                    model.viewer_h_scroll = model.viewer_h_scroll.saturating_sub(4);
                } else {
                    model.viewer_v_scroll = model.viewer_v_scroll.saturating_sub(3);
                }
            } else {
                model.scroll = model.scroll.saturating_add(3);
            }
        }
        MouseEventKind::ScrollDown => {
            if in_right_pane {
                if mouse.modifiers.contains(KeyModifiers::SHIFT) {
                    model.viewer_h_scroll = model.viewer_h_scroll.saturating_add(4);
                } else {
                    model.viewer_v_scroll = model.viewer_v_scroll.saturating_add(3);
                }
            } else {
                model.scroll = model.scroll.saturating_sub(3);
            }
        }
        MouseEventKind::ScrollLeft if in_right_pane => {
            model.viewer_h_scroll = model.viewer_h_scroll.saturating_sub(4);
        }
        MouseEventKind::ScrollRight if in_right_pane => {
            model.viewer_h_scroll = model.viewer_h_scroll.saturating_add(4);
        }
        MouseEventKind::Down(MouseButton::Left) => {
            // Start dragging the 1px vertical split divider (with +/-1 col forgiveness).
            if let Some(div_x) = layout.divider_x
                && mouse.column.abs_diff(div_x) <= 1
                && mouse.row >= area.y
                && mouse.row < area.bottom()
            {
                model.dragging_split = true;
                return Vec::new();
            }
            if !in_right_pane {
                return Vec::new();
            }
            // Row 0 of right pane: TabBar (`Overview` | `Files` | `Diff` | `×`).
            if mouse.row == layout.right_pane.y {
                let hitboxes = right_pane_tab_hitboxes(model, layout.right_pane);
                if let Some(close_rect) = hitboxes.close_button
                    && mouse.column >= close_rect.x
                    && mouse.column < close_rect.right()
                {
                    model.right_pane_open = false;
                    return Vec::new();
                }
                for (idx, rect) in hitboxes.tabs.iter().enumerate() {
                    if mouse.column >= rect.x
                        && mouse.column < rect.right()
                        && let Some(&tab) = RightPaneTab::ALL.get(idx)
                    {
                        return switch_right_pane_tab(model, tab);
                    }
                }
                return Vec::new();
            }
            // Body clicks inside `Files` or `Diff` or `Overview`.
            let body_top = layout.right_pane.y.saturating_add(2);
            if mouse.row < body_top {
                return Vec::new();
            }
            let rel_row = usize::from(mouse.row - body_top);
            match model.right_pane_tab {
                RightPaneTab::Files => {
                    if model.viewer_files_in_preview {
                        if rel_row == 0 {
                            // Clicking header row toggles back to tree (left side) or jumps to Diff (right side).
                            let mid =
                                layout.right_pane.x + layout.right_pane.width.saturating_sub(8);
                            if mouse.column >= mid
                                && let Some(path) = model.viewer_selected_file.clone()
                            {
                                return open_file_in_diff(model, path);
                            }
                            model.viewer_files_in_preview = false;
                            model.viewer_v_scroll = 0;
                            model.viewer_h_scroll = 0;
                        }
                    } else {
                        let idx = usize::from(model.viewer_v_scroll).saturating_add(rel_row);
                        if let Some(entry) = model.viewer.tree.get(idx).cloned() {
                            model.viewer_tree_index = idx;
                            if entry.is_dir {
                                if entry.is_expanded {
                                    model.viewer.collapse_directory(&entry.path);
                                } else {
                                    return vec![SessionUiAction::ViewerExpandDir {
                                        refresh_gen: model.viewer.refresh_gen(),
                                        path: entry.path,
                                    }];
                                }
                            } else {
                                return open_file_in_preview(model, entry.path);
                            }
                        }
                    }
                }
                RightPaneTab::Diff => {
                    let changed = merged_changed_files(model);
                    let selector_rows = changed.len().min(4);
                    let selected = model.viewer_diff_index.min(changed.len().saturating_sub(1));
                    let start = diff_selector_window_start(selected, changed.len(), selector_rows);
                    if rel_row < selector_rows
                        && let Some((path, _, _)) = changed.get(start + rel_row)
                    {
                        return open_file_in_diff(model, path.clone());
                    }
                }
                RightPaneTab::Overview => {
                    // Clicking any changed file listed in Overview jumps directly to Diff.
                    let changed = merged_changed_files(model);
                    let list_start = overview_changed_files_row_offset(model);
                    if rel_row >= list_start {
                        let file_idx = rel_row - list_start;
                        if let Some((path, _, _)) = changed.get(file_idx) {
                            return open_file_in_diff(model, path.clone());
                        }
                    }
                }
            }
        }
        MouseEventKind::Drag(MouseButton::Left) if model.dragging_split => {
            if area.width >= 104 {
                let desired_right = area.right().saturating_sub(mouse.column.saturating_add(1));
                let max_right = area.width.saturating_sub(47).max(24);
                model.right_pane_width = Some(desired_right.clamp(24, max_right));
            }
        }
        MouseEventKind::Up(_) => {
            model.dragging_split = false;
        }
        _ => {}
    }
    Vec::new()
}

#[allow(clippy::too_many_lines)]
fn reduce_key_at(model: &mut SessionUiModel, key: KeyEvent, now: Instant) -> Vec<SessionUiAction> {
    if key.kind == KeyEventKind::Release {
        return Vec::new();
    }
    if key.code == KeyCode::F(10) {
        return vec![SessionUiAction::Quit];
    }
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        if model.ctrl_c_last_observed_at.is_some_and(|observed_at| {
            now.saturating_duration_since(observed_at) <= CTRL_C_DUPLICATE_WINDOW
        }) {
            return Vec::new();
        }
        model.ctrl_c_last_observed_at = Some(now);
        if model
            .ctrl_c_exit_armed_until
            .is_some_and(|deadline| now <= deadline)
        {
            model.ctrl_c_exit_armed_until = None;
            model.ctrl_c_last_observed_at = None;
            return vec![SessionUiAction::Quit];
        }
        model.ctrl_c_exit_armed_until = Some(now + CTRL_C_EXIT_WINDOW);
        if let Some(session) = model.selected_session().filter(|session| {
            model.authority_enabled()
                && matches!(
                    session.lifecycle,
                    SessionLifecycle::Running
                        | SessionLifecycle::WaitingPermission
                        | SessionLifecycle::WaitingInput
                )
        }) {
            return vec![SessionUiAction::Cancel {
                session_id: session.session_id,
            }];
        }
        return Vec::new();
    }
    model.ctrl_c_exit_armed_until = None;
    model.ctrl_c_last_observed_at = None;
    if key.code == KeyCode::Char('r')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && model.connection != ConnectionState::Connected
    {
        return vec![SessionUiAction::RefreshSnapshots];
    }
    if let Some((session_id, effect_id)) = model.reconciliation_confirmation.clone() {
        // Enter is deliberately inert while the confirmation card is open:
        // it must never be able to acknowledge a potentially executed effect.
        if key.code == KeyCode::Enter {
            return Vec::new();
        }
        if model.authority_enabled()
            && key.code == KeyCode::Char('a')
            && key.modifiers == KeyModifiers::CONTROL
        {
            model.reconciliation_confirmation = None;
            return vec![SessionUiAction::ReconcileUnknown {
                session_id,
                effect_id,
            }];
        }
        if key.code == KeyCode::Esc || (key.code == KeyCode::Char('d') && key.modifiers.is_empty())
        {
            model.reconciliation_confirmation = None;
            model.status = "Reconciliation acknowledgement cancelled".into();
        }
        return Vec::new();
    }
    if let Some(session) = model.selected_session().cloned() {
        if session.lifecycle == SessionLifecycle::ReconciliationRequired {
            if model.authority_enabled()
                && key.code == KeyCode::Char('r')
                && key.modifiers.contains(KeyModifiers::CONTROL)
                && let Some(effect_id) = reconciliation_effect_id(model, &session)
            {
                model.reconciliation_confirmation = Some((session.session_id, effect_id));
                model.status =
                    "Reconciliation acknowledgement open: Ctrl+A confirms; Enter does nothing"
                        .into();
            }
            // Reconciliation owns the entire event. In particular, printable
            // keys and Enter cannot leak into either text buffer.
            return Vec::new();
        }
        if let Some(SessionPendingRequest::Permission { request_id, .. }) = session.pending.as_ref()
        {
            if model.authority_enabled()
                && model.permission_was_rendered(session.session_id, request_id)
            {
                if matches!(key.code, KeyCode::Char('d' | 'n')) && key.modifiers.is_empty() {
                    return vec![SessionUiAction::ResolvePermission {
                        session_id: session.session_id,
                        request_id: request_id.clone(),
                        allow: false,
                    }];
                }
                if (key.code == KeyCode::Char('a') && key.modifiers == KeyModifiers::CONTROL)
                    || (key.code == KeyCode::Char('y') && key.modifiers.is_empty())
                {
                    return vec![SessionUiAction::ResolvePermission {
                        session_id: session.session_id,
                        request_id: request_id.clone(),
                        allow: true,
                    }];
                }
                if key.code == KeyCode::Char('a') && key.modifiers.is_empty() {
                    let is_process = pending_permission_tool_name(&session, request_id).as_deref()
                        == Some("process");
                    let next_mode = if is_process {
                        latte_core::PermissionMode::FullAuto
                    } else {
                        latte_core::PermissionMode::AutoEdit
                    };
                    let (change_id, expected_permission_mode_version) =
                        set_model_permission_mode(model, next_mode);
                    return vec![
                        SessionUiAction::SetPermissionMode {
                            change_id,
                            session_id: Some(session.session_id),
                            expected_permission_mode_version,
                            mode: next_mode,
                        },
                        SessionUiAction::ResolvePermission {
                            session_id: session.session_id,
                            request_id: request_id.clone(),
                            allow: true,
                        },
                    ];
                }
            }
            // Permission owns the entire event. Enter, printable characters,
            // and navigation keys cannot mutate any pending input/composer.
            return Vec::new();
        }
        if let Some(SessionPendingRequest::Input {
            turn_id,
            request_id,
            ..
        }) = session.pending.as_ref()
        {
            if model.pending_input_submission.is_some() {
                return Vec::new();
            }
            if model.authority_enabled() && is_submit(key) && !model.input.trim().is_empty() {
                let value = std::mem::take(&mut model.input);
                model.input_tail_offset = 0;
                let submission_id = model.next_submission_id;
                model.next_submission_id = model.next_submission_id.saturating_add(1);
                model.pending_input_submission = Some(PendingInputSubmission {
                    submission_id,
                    session_id: session.session_id,
                    turn_id: *turn_id,
                    request_id: request_id.clone(),
                    value: value.clone(),
                    after_sequence: session.sequence,
                });
                model.submission_refresh.input = false;
                return vec![SessionUiAction::ProvideInput {
                    submission_id,
                    session_id: session.session_id,
                    request_id: request_id.clone(),
                    value,
                }];
            }
            let _ = apply_editor_key(
                &mut model.input,
                &mut model.input_tail_offset,
                key,
                16 * 1024,
            );
            // Waiting-input also owns the event; unhandled keys never fall
            // through into the follow-up composer.
            return Vec::new();
        }
    }
    if model.model_picker.is_some() {
        return reduce_model_picker_key(model, key);
    }
    if model.session_picker {
        return reduce_session_picker_key(model, key);
    }
    if model.command_palette {
        return reduce_palette_key(model, key);
    }
    if let Some(actions) = reduce_slash_popup_key(model, key) {
        return actions;
    }
    if key.code == KeyCode::Char('p') && key.modifiers == KeyModifiers::CONTROL {
        model.command_palette = true;
        model.command_index = 0;
        model.help = false;
        return Vec::new();
    }
    if key.code == KeyCode::F(3)
        || (key.code == KeyCode::Char('i') && key.modifiers == KeyModifiers::CONTROL)
        || (key.code == KeyCode::Char('b') && key.modifiers == KeyModifiers::CONTROL)
    {
        model.right_pane_open = !model.right_pane_open;
        if model.right_pane_open && !model.viewer.initialized {
            let request_id = model.viewer.begin_refresh();
            return vec![SessionUiAction::ViewerRefresh { request_id }];
        }
        return Vec::new();
    }
    if key.code == KeyCode::Char('o') && key.modifiers == KeyModifiers::CONTROL {
        model.tools_expanded = !model.tools_expanded;
        return Vec::new();
    }
    if key.code == KeyCode::F(6) {
        let next_tab = model.right_pane_tab.next();
        return switch_right_pane_tab(model, next_tab);
    }
    if key.modifiers == KeyModifiers::CONTROL && right_pane_visible(model) {
        match key.code {
            KeyCode::Left => {
                adjust_right_pane_width(model, 4);
                return Vec::new();
            }
            KeyCode::Right => {
                adjust_right_pane_width(model, -4);
                return Vec::new();
            }
            _ => {}
        }
    }
    if key.modifiers == KeyModifiers::ALT {
        match key.code {
            KeyCode::Char('1') => return switch_right_pane_tab(model, RightPaneTab::Overview),
            KeyCode::Char('2') => return switch_right_pane_tab(model, RightPaneTab::Files),
            KeyCode::Char('3') => return switch_right_pane_tab(model, RightPaneTab::Diff),
            KeyCode::Up if right_pane_visible(model) => {
                match model.right_pane_tab {
                    RightPaneTab::Files if model.viewer_files_in_preview => {
                        model.viewer_v_scroll = model.viewer_v_scroll.saturating_sub(3);
                    }
                    RightPaneTab::Files => {
                        model.viewer_tree_index = model.viewer_tree_index.saturating_sub(1);
                    }
                    RightPaneTab::Diff => {
                        let changed = merged_changed_files(model);
                        if !changed.is_empty() {
                            model.viewer_diff_index = model.viewer_diff_index.saturating_sub(1);
                            if let Some((path, _, _)) = changed.get(model.viewer_diff_index) {
                                return open_file_in_diff(model, path.clone());
                            }
                        }
                    }
                    RightPaneTab::Overview => {}
                }
                return Vec::new();
            }
            KeyCode::Down if right_pane_visible(model) => {
                match model.right_pane_tab {
                    RightPaneTab::Files if model.viewer_files_in_preview => {
                        model.viewer_v_scroll = model.viewer_v_scroll.saturating_add(3);
                    }
                    RightPaneTab::Files if !model.viewer.tree.is_empty() => {
                        model.viewer_tree_index = (model.viewer_tree_index + 1)
                            .min(model.viewer.tree.len().saturating_sub(1));
                    }
                    RightPaneTab::Diff => {
                        let changed = merged_changed_files(model);
                        if !changed.is_empty() {
                            model.viewer_diff_index =
                                (model.viewer_diff_index + 1).min(changed.len().saturating_sub(1));
                            if let Some((path, _, _)) = changed.get(model.viewer_diff_index) {
                                return open_file_in_diff(model, path.clone());
                            }
                        }
                    }
                    RightPaneTab::Files | RightPaneTab::Overview => {}
                }
                return Vec::new();
            }
            KeyCode::Left if right_pane_visible(model) => {
                if model.viewer_h_scroll > 0 {
                    model.viewer_h_scroll = model.viewer_h_scroll.saturating_sub(6);
                } else if model.right_pane_tab == RightPaneTab::Files
                    && model.viewer_files_in_preview
                {
                    model.viewer_files_in_preview = false;
                    model.viewer_v_scroll = 0;
                }
                return Vec::new();
            }
            KeyCode::Right if right_pane_visible(model) => {
                model.viewer_h_scroll = model.viewer_h_scroll.saturating_add(6);
                return Vec::new();
            }
            KeyCode::Enter
                if right_pane_visible(model) && model.right_pane_tab == RightPaneTab::Files =>
            {
                if let Some(entry) = model.viewer.tree.get(model.viewer_tree_index).cloned() {
                    if entry.is_dir {
                        if entry.is_expanded {
                            model.viewer.collapse_directory(&entry.path);
                            return Vec::new();
                        }
                        return vec![SessionUiAction::ViewerExpandDir {
                            refresh_gen: model.viewer.refresh_gen(),
                            path: entry.path,
                        }];
                    }
                    return open_file_in_preview(model, entry.path);
                }
            }
            _ => {}
        }
    }
    match model.focus {
        SessionFocus::Composer => reduce_composer_key(model, key),
        SessionFocus::Navigation => reduce_navigation_key(model, key),
    }
}

fn session_blocks_overlays(session: &SessionSnapshot) -> bool {
    matches!(
        session.lifecycle,
        SessionLifecycle::WaitingPermission
            | SessionLifecycle::WaitingInput
            | SessionLifecycle::ReconciliationRequired
    ) || session.pending.is_some()
}

fn close_overlays_for_blocking_session(model: &mut SessionUiModel) {
    model.command_palette = false;
    model.help = false;
    model.session_picker = false;
    model.model_picker = None;
}

fn command_context(model: &SessionUiModel) -> CommandContext {
    let session = model.selected_session();
    CommandContext {
        connected: model.authority_enabled(),
        has_open_session: session.is_some(),
        lifecycle: session.map(|value| value.lifecycle),
        has_active_turn: session.is_some_and(|value| value.active_turn_id.is_some()),
        has_pending_request: session.is_some_and(|value| value.pending.is_some()),
        has_pending_submission: model.pending_submission.is_some()
            || model.gated_permission_submission.is_some(),
        has_pending_model_switch: model.pending_model_switch.is_some(),
        has_pending_compaction: model.pending_compaction.is_some(),
        #[cfg(test)]
        has_queued_follow_up: model.queued_follow_up.is_some(),
        #[cfg(not(test))]
        has_queued_follow_up: false,
    }
}

fn set_notice(model: &mut SessionUiModel, message: impl Into<String>) {
    let message = message.into();
    model.status.clone_from(&message);
    model.command_notice = Some(message);
}

fn slash_popup_suggestions(model: &SessionUiModel) -> Vec<&'static CommandDescriptor> {
    if model.focus != SessionFocus::Composer
        || model.pending_submission.is_some()
        || model.slash_popup_state == SlashPopupState::Dismissed
        || model.help
        || model.command_palette
        || model.session_picker
        || model.model_picker.is_some()
        || model
            .selected_session()
            .is_some_and(session_blocks_overlays)
    {
        return Vec::new();
    }
    slash_suggestions(&model.composer)
}

fn reduce_slash_popup_key(
    model: &mut SessionUiModel,
    key: KeyEvent,
) -> Option<Vec<SessionUiAction>> {
    let suggestions = slash_popup_suggestions(model);
    if suggestions.is_empty() {
        return None;
    }
    match key.code {
        KeyCode::Esc => {
            model.slash_popup_state = SlashPopupState::Dismissed;
            Some(Vec::new())
        }
        KeyCode::Up if key.modifiers.is_empty() => {
            model.slash_index = model.slash_index.saturating_sub(1);
            Some(Vec::new())
        }
        KeyCode::Down if key.modifiers.is_empty() => {
            model.slash_index = (model.slash_index + 1).min(suggestions.len().saturating_sub(1));
            Some(Vec::new())
        }
        KeyCode::Tab if key.modifiers.is_empty() => {
            let command = suggestions[model.slash_index.min(suggestions.len().saturating_sub(1))];
            model.composer = if command.arguments == ArgumentPolicy::None {
                format!("/{}", command.name)
            } else {
                format!("/{} ", command.name)
            };
            model.slash_index = 0;
            model.slash_popup_state = SlashPopupState::Eligible;
            model.command_notice = None;
            Some(Vec::new())
        }
        KeyCode::Enter if key.modifiers.is_empty() || key.modifiers == KeyModifiers::CONTROL => {
            let command = suggestions[model.slash_index.min(suggestions.len().saturating_sub(1))];
            if let CommandAvailability::Disabled { reason } =
                command_availability(command.id, &command_context(model))
            {
                set_notice(model, reason);
                return Some(Vec::new());
            }
            if command.arguments == ArgumentPolicy::Required {
                model.composer = format!("/{} ", command.name);
                model.slash_index = 0;
                model.slash_popup_state = SlashPopupState::Eligible;
                set_notice(model, format!("/{} requires an argument", command.name));
                return Some(Vec::new());
            }
            model.composer.clear();
            model.slash_index = 0;
            model.slash_popup_state = SlashPopupState::Eligible;
            Some(dispatch_builtin(model, command.id, String::new()))
        }
        _ => None,
    }
}

fn reduce_palette_key(model: &mut SessionUiModel, key: KeyEvent) -> Vec<SessionUiAction> {
    match key.code {
        KeyCode::Esc => {
            model.command_palette = false;
        }
        KeyCode::Char('p') if key.modifiers == KeyModifiers::CONTROL => {
            model.command_palette = false;
        }
        KeyCode::Up | KeyCode::Char('k') if key.modifiers.is_empty() => {
            model.command_index = model.command_index.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') if key.modifiers.is_empty() => {
            model.command_index = (model.command_index + 1).min(BUILTINS.len() - 1);
        }
        KeyCode::Enter => {
            let command = &BUILTINS[model.command_index.min(BUILTINS.len().saturating_sub(1))];
            model.command_palette = false;
            if let CommandAvailability::Disabled { reason } =
                command_availability(command.id, &command_context(model))
            {
                set_notice(model, reason);
                return Vec::new();
            }
            if command.arguments == ArgumentPolicy::Required {
                model.focus = SessionFocus::Composer;
                model.composer = format!("/{} ", command.name);
                model.slash_index = 0;
                model.slash_popup_state = SlashPopupState::Eligible;
                set_notice(model, format!("/{} requires an argument", command.name));
                return Vec::new();
            }
            return dispatch_builtin(model, command.id, String::new());
        }
        _ => {}
    }
    Vec::new()
}

fn reduce_session_picker_key(model: &mut SessionUiModel, key: KeyEvent) -> Vec<SessionUiAction> {
    match key.code {
        KeyCode::Esc => model.session_picker = false,
        KeyCode::Up | KeyCode::Char('k') if key.modifiers.is_empty() => {
            model.session_index = model.session_index.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') if key.modifiers.is_empty() => {
            model.session_index =
                (model.session_index + 1).min(model.session_catalog.len().saturating_sub(1));
        }
        KeyCode::Enter => {
            if let Some(session) = model.session_catalog.get(model.session_index) {
                return vec![SessionUiAction::OpenSession {
                    session_id: session.session_id,
                }];
            }
        }
        _ => {}
    }
    Vec::new()
}

fn filtered_model_options(model: &SessionUiModel) -> Vec<SessionModelOption> {
    let Some(startup) = model.startup.as_ref() else {
        return Vec::new();
    };
    let query = model
        .model_picker
        .as_ref()
        .map_or("", |picker| picker.query.trim());
    let query = query.to_ascii_lowercase();
    startup
        .model_catalog
        .iter()
        .filter(|option| {
            query.is_empty()
                || option.provider_name.to_ascii_lowercase().contains(&query)
                || option.model.to_ascii_lowercase().contains(&query)
                || option
                    .name
                    .as_ref()
                    .is_some_and(|name| name.to_ascii_lowercase().contains(&query))
                || format!("{}/{}", option.provider_name, option.model)
                    .to_ascii_lowercase()
                    .contains(&query)
        })
        .cloned()
        .collect()
}

fn selected_provider_model(model: &SessionUiModel) -> Option<(String, String)> {
    model.selected_session().map_or_else(
        || model.pending_model_selection.clone(),
        |session| {
            Some((
                session.binding.provider_name.clone(),
                session.binding.model.clone(),
            ))
        },
    )
}

fn open_model_picker(model: &mut SessionUiModel) {
    let options = model
        .startup
        .as_ref()
        .map_or(&[][..], |startup| startup.model_catalog.as_slice());
    if options.is_empty() {
        model.status = PROVIDER_SETUP_GUIDANCE.into();
        return;
    }
    let selected = selected_provider_model(model);
    let index = selected
        .and_then(|(provider, selected_model)| {
            options.iter().position(|option| {
                option.provider_name == provider && option.model == selected_model
            })
        })
        .unwrap_or(0);
    model.model_picker = Some(ModelPickerState {
        query: String::new(),
        index,
    });
    model.help = false;
    model.command_palette = false;
    model.session_picker = false;
}

fn reduce_model_picker_key(model: &mut SessionUiModel, key: KeyEvent) -> Vec<SessionUiAction> {
    let options = filtered_model_options(model);
    let Some(picker) = model.model_picker.as_mut() else {
        return Vec::new();
    };
    match key.code {
        KeyCode::Esc => model.model_picker = None,
        KeyCode::Up if key.modifiers.is_empty() => {
            picker.index = picker.index.saturating_sub(1);
        }
        KeyCode::Down if key.modifiers.is_empty() => {
            picker.index = (picker.index + 1).min(options.len().saturating_sub(1));
        }
        KeyCode::Backspace if key.modifiers.is_empty() => {
            pop_grapheme(&mut picker.query);
            picker.index = 0;
        }
        KeyCode::Char(value) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            if picker.query.len() < 256 && !value.is_control() {
                picker.query.push(value);
                picker.index = 0;
            }
        }
        KeyCode::Enter if key.modifiers.is_empty() => {
            let Some(option) = options.get(picker.index).cloned() else {
                return Vec::new();
            };
            model.model_picker = None;
            if let Some(session) = model.selected_session() {
                if !session.lifecycle.accepts_follow_up()
                    || session.active_turn_id.is_some()
                    || session.pending.is_some()
                {
                    model.status =
                        "Model switching is disabled while work or a request is active".into();
                    return Vec::new();
                }
                if session.binding.provider_name == option.provider_name
                    && session.binding.model == option.model
                {
                    model.status = format!(
                        "Model already selected: {}/{}",
                        option.provider_name, option.model
                    );
                    return Vec::new();
                }
                let session_id = session.session_id;
                let expected_session_revision = session.session_revision;
                let switch_id = model.next_model_switch_id;
                model.next_model_switch_id = model.next_model_switch_id.saturating_add(1);
                model.pending_model_switch = Some(PendingModelSwitch {
                    switch_id,
                    session_id,
                    provider_name: option.provider_name.clone(),
                    model: option.model.clone(),
                });
                model.status = format!(
                    "Switching model to {}/{}",
                    option.provider_name, option.model
                );
                return vec![SessionUiAction::SwitchModel {
                    switch_id,
                    session_id,
                    expected_session_revision,
                    provider_name: option.provider_name,
                    model: option.model,
                }];
            }
            model.pending_model_selection =
                Some((option.provider_name.clone(), option.model.clone()));
            model.status = format!(
                "New sessions will use {}/{}",
                option.provider_name, option.model
            );
        }
        _ => {}
    }
    Vec::new()
}

#[allow(clippy::too_many_lines)]
fn dispatch_builtin(
    model: &mut SessionUiModel,
    command: BuiltinCommand,
    argument: String,
) -> Vec<SessionUiAction> {
    if let CommandAvailability::Disabled { reason } =
        command_availability(command, &command_context(model))
    {
        set_notice(model, reason);
        return Vec::new();
    }
    match command {
        BuiltinCommand::New => {
            model.sessions.clear();
            model.selected = 0;
            model.active_session = Some(ActiveSession::SessionDraft);
            model.pending_permission_mode = None;
            model.uncertain_queue_retry = None;
            sync_selected_permission_mode(model);
            model.session_picker = false;
            model.model_picker = None;
            model.pending_model_selection = model.startup.as_ref().and_then(|startup| {
                (!startup.default_provider.is_empty() && !startup.default_model.is_empty()).then(
                    || {
                        (
                            startup.default_provider.clone(),
                            startup.default_model.clone(),
                        )
                    },
                )
            });
            model.help = false;
            model.command_notice = None;
            model.submission_error = None;
            model.progress.clear();
            model.scroll = 0;
            model.status = "New session draft".into();
            Vec::new()
        }
        BuiltinCommand::Sessions => {
            model.command_notice = None;
            dispatch_session_search(model, &argument)
        }
        BuiltinCommand::Rename => {
            model.command_notice = None;
            selected_session_action(model, |session_id| SessionUiAction::RenameSession {
                session_id,
                title: argument,
            })
        }
        BuiltinCommand::Fork => {
            model.command_notice = None;
            selected_session_action(model, |session_id| SessionUiAction::ForkSession {
                session_id,
                title: (!argument.is_empty()).then_some(argument),
            })
        }
        BuiltinCommand::Model => {
            model.command_notice = None;
            open_model_picker(model);
            Vec::new()
        }
        BuiltinCommand::Help => {
            model.command_notice = None;
            model.help = true;
            Vec::new()
        }
        BuiltinCommand::Navigation => {
            model.command_notice = None;
            model.focus = SessionFocus::Navigation;
            model.help = false;
            Vec::new()
        }
        BuiltinCommand::Refresh => {
            model.command_notice = None;
            vec![SessionUiAction::RefreshSnapshots]
        }
        BuiltinCommand::Quit => vec![SessionUiAction::Quit],
        BuiltinCommand::Compact => {
            let Some(session_id) = model.selected_session().map(|session| session.session_id)
            else {
                set_notice(model, "This command requires an open saved session");
                return Vec::new();
            };
            model.pending_compaction = Some(session_id);
            set_notice(model, "Compacting conversation history…");
            vec![SessionUiAction::CompactSession { session_id }]
        }
        BuiltinCommand::Cancel => {
            let Some(session_id) = model.selected_session().map(|session| session.session_id)
            else {
                set_notice(model, "No active turn to cancel");
                return Vec::new();
            };
            // Deliberately do NOT arm `ctrl_c_exit_armed_until`: `/cancel`
            // interrupts the active turn without starting the Ctrl+C exit timer.
            set_notice(model, "Cancelling active turn…");
            vec![SessionUiAction::Cancel { session_id }]
        }
        BuiltinCommand::Mode => {
            let next_mode = if argument.trim().is_empty() {
                model.permission_mode.next()
            } else {
                let Ok(parsed) = latte_core::PermissionMode::parse_mode(&argument) else {
                    set_notice(
                        model,
                        "Unknown permission mode; expected ask, auto-edit, or full-auto",
                    );
                    return Vec::new();
                };
                parsed
            };
            let (change_id, expected_permission_mode_version) =
                set_model_permission_mode(model, next_mode);
            let session_id = model.selected_session().map(|session| session.session_id);
            if session_id.is_some() {
                set_notice(
                    model,
                    format!("Updating permission mode to {}…", next_mode.card_label()),
                );
            } else {
                set_notice(
                    model,
                    format!("Permission mode set to {}", next_mode.card_label()),
                );
            }
            vec![SessionUiAction::SetPermissionMode {
                change_id,
                session_id,
                expected_permission_mode_version,
                mode: next_mode,
            }]
        }
    }
}

fn sync_selected_permission_mode(model: &mut SessionUiModel) {
    if let Some(session) = model.selected_session() {
        let session_id = session.session_id;
        let authoritative = session.permission_mode;
        if let Some(pending) = model.pending_permission_mode
            && pending.session_id == session_id
        {
            model.permission_mode = pending.target;
            return;
        }
        model.permission_mode = authoritative;
        let matching_notice = format!("Permission mode set to {}", authoritative.card_label());
        if model.command_notice.as_deref().is_some_and(|notice| {
            notice.starts_with("Permission mode set to ") && notice != matching_notice
        }) {
            model.command_notice = None;
        }
    } else {
        model.permission_mode = model.draft_permission_mode;
    }
}

fn set_model_permission_mode(
    model: &mut SessionUiModel,
    mode: latte_core::PermissionMode,
) -> (u64, Option<u64>) {
    let change_id = model.next_permission_mode_id;
    model.next_permission_mode_id = model.next_permission_mode_id.saturating_add(1);
    if let Some((session_id, authoritative_mode, authoritative_version)) =
        model.selected_session().map(|session| {
            (
                session.session_id,
                session.permission_mode,
                session.permission_mode_version,
            )
        })
    {
        let (rollback, rollback_version) = match model.pending_permission_mode {
            Some(pending) if pending.session_id == session_id => {
                (pending.rollback, pending.rollback_version)
            }
            _ => (authoritative_mode, authoritative_version),
        };
        model.pending_permission_mode = Some(PendingPermissionMode {
            change_id,
            session_id,
            target: mode,
            rollback,
            rollback_version,
        });
        model.permission_mode = mode;
        (change_id, Some(authoritative_version))
    } else {
        model.draft_permission_mode = mode;
        model.permission_mode = mode;
        if let Some(startup) = model.startup.as_mut() {
            startup.permission_mode = mode;
        }
        (change_id, None)
    }
}

fn selected_session_action(
    model: &mut SessionUiModel,
    action: impl FnOnce(SessionId) -> SessionUiAction,
) -> Vec<SessionUiAction> {
    let Some(session_id) = model.selected_session().map(|session| session.session_id) else {
        set_notice(model, "This command requires an open saved session");
        return Vec::new();
    };
    vec![action(session_id)]
}

fn parse_session_id_argument(value: &str) -> Option<SessionId> {
    serde_json::from_value(serde_json::Value::String(value.into())).ok()
}

fn dispatch_session_search(model: &mut SessionUiModel, argument: &str) -> Vec<SessionUiAction> {
    if argument.is_empty() {
        return vec![SessionUiAction::ShowSessions { query: None }];
    }
    if parse_session_id_argument(argument).is_some() {
        return vec![SessionUiAction::ShowSessions {
            query: Some(argument.into()),
        }];
    }
    if argument
        .split_whitespace()
        .any(|part| part.starts_with("--"))
    {
        set_notice(
            model,
            "The /sessions command accepts only a current-workspace query",
        );
        return Vec::new();
    }
    vec![SessionUiAction::SearchSessions {
        query: argument.into(),
    }]
}

fn reduce_composer_key(model: &mut SessionUiModel, key: KeyEvent) -> Vec<SessionUiAction> {
    match key.code {
        KeyCode::Esc => {
            model.focus = SessionFocus::Navigation;
            model.help = false;
            return Vec::new();
        }
        KeyCode::BackTab => {
            let next_mode = model.permission_mode.next();
            let (change_id, expected_permission_mode_version) =
                set_model_permission_mode(model, next_mode);
            let session_id = model.selected_session().map(|session| session.session_id);
            if session_id.is_some() {
                set_notice(
                    model,
                    format!("Updating permission mode to {}…", next_mode.card_label()),
                );
            } else {
                set_notice(
                    model,
                    format!("Permission mode: {}", next_mode.card_label()),
                );
            }
            return vec![SessionUiAction::SetPermissionMode {
                change_id,
                session_id,
                expected_permission_mode_version,
                mode: next_mode,
            }];
        }
        KeyCode::PageUp => {
            model.scroll = model.scroll.saturating_add(8);
            return Vec::new();
        }
        KeyCode::PageDown => {
            model.scroll = model.scroll.saturating_sub(8);
            return Vec::new();
        }
        KeyCode::F(5) | KeyCode::Enter
            if is_submit(key)
                && model.authority_enabled()
                && ((model.pending_submission.is_none()
                    && model.gated_permission_submission.is_none())
                    || model.composer.trim_start().starts_with('/')) =>
        {
            return submit_composer(model);
        }
        KeyCode::Up if key.modifiers.is_empty() => {
            if move_cursor_vertical(&model.composer, &mut model.composer_tail_offset, -1) {
                return Vec::new();
            }
            if !model.history.is_empty() {
                let next_idx = match model.history_index {
                    None => {
                        model.history_saved_draft = model.composer.clone();
                        model.history.len() - 1
                    }
                    Some(idx) => idx.saturating_sub(1),
                };
                model.history_index = Some(next_idx);
                model.composer = model.history[next_idx].clone();
                model.composer_tail_offset = 0;
                model.slash_index = 0;
                model.slash_popup_state = SlashPopupState::Eligible;
            }
            return Vec::new();
        }
        KeyCode::Down if key.modifiers.is_empty() => {
            if move_cursor_vertical(&model.composer, &mut model.composer_tail_offset, 1) {
                return Vec::new();
            }
            if let Some(idx) = model.history_index {
                if idx + 1 < model.history.len() {
                    model.history_index = Some(idx + 1);
                    model.composer = model.history[idx + 1].clone();
                } else {
                    model.history_index = None;
                    model.composer = std::mem::take(&mut model.history_saved_draft);
                }
                model.composer_tail_offset = 0;
                model.slash_index = 0;
                model.slash_popup_state = SlashPopupState::Eligible;
            }
            return Vec::new();
        }
        _ => {}
    }
    if apply_editor_key(
        &mut model.composer,
        &mut model.composer_tail_offset,
        key,
        16 * 1024,
    ) {
        model.history_index = None;
        model.slash_index = 0;
        model.slash_popup_state = SlashPopupState::Eligible;
        model.command_notice = None;
    }
    Vec::new()
}

fn reduce_navigation_key(model: &mut SessionUiModel, key: KeyEvent) -> Vec<SessionUiAction> {
    let keys = action_keys(model.selected_session());
    match key.code {
        KeyCode::Esc | KeyCode::Char('i') => {
            model.focus = SessionFocus::Composer;
            model.help = false;
        }
        KeyCode::Char('q') if key.modifiers.is_empty() => return vec![SessionUiAction::Quit],
        KeyCode::Char('?') if key.modifiers.is_empty() => model.help = !model.help,
        KeyCode::Up | KeyCode::Char('k') => {
            model.navigation_index = model.navigation_index.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            model.navigation_index = (model.navigation_index + 1).min(keys.len().saturating_sub(1));
        }
        KeyCode::PageUp => model.scroll = model.scroll.saturating_add(8),
        KeyCode::PageDown => model.scroll = model.scroll.saturating_sub(8),
        KeyCode::Home => model.scroll = u16::MAX,
        KeyCode::Enter | KeyCode::Char(' ') => {
            if let Some(key) = keys.get(model.navigation_index)
                && !model.expanded_actions.remove(key)
            {
                model.expanded_actions.insert(key.clone());
            }
        }
        KeyCode::Left => {
            if let Some(key) = keys.get(model.navigation_index) {
                model.expanded_actions.remove(key);
            }
        }
        KeyCode::Right => {
            if let Some(key) = keys.get(model.navigation_index) {
                model.expanded_actions.insert(key.clone());
            }
        }
        _ => {}
    }
    Vec::new()
}

fn reduce_paste(model: &mut SessionUiModel, value: &str) {
    model.ctrl_c_exit_armed_until = None;
    model.ctrl_c_last_observed_at = None;
    let blocked = model.pending_input_submission.is_some()
        || model.reconciliation_confirmation.is_some()
        || model.selected_session().is_some_and(|session| {
            session.lifecycle == SessionLifecycle::ReconciliationRequired
                || matches!(
                    session.pending,
                    Some(SessionPendingRequest::Permission { .. })
                )
        });
    if blocked {
        return;
    }
    if model
        .selected_session()
        .is_some_and(|session| matches!(session.pending, Some(SessionPendingRequest::Input { .. })))
    {
        insert_editor_text_at_cursor(
            &mut model.input,
            &mut model.input_tail_offset,
            value,
            16 * 1024,
        );
    } else if model.focus == SessionFocus::Composer {
        insert_editor_text_at_cursor(
            &mut model.composer,
            &mut model.composer_tail_offset,
            value,
            16 * 1024,
        );
        model.history_index = None;
        model.slash_index = 0;
        model.slash_popup_state = SlashPopupState::Eligible;
        model.command_notice = None;
    }
}

fn record_progress(model: &mut SessionUiModel, progress: SessionTransientProgress) {
    if model.connection != ConnectionState::Connected {
        return;
    }
    match progress {
        SessionTransientProgress::AssistantDelta { turn_id, text } => {
            if let Some(SessionTransientProgress::AssistantDelta {
                turn_id: current_turn,
                text: current,
            }) = model.progress.last_mut()
                && *current_turn == turn_id
            {
                append_bounded(current, &text, latte_core::SESSION_TEXT_CAP_BYTES);
                return;
            }
            if model.progress.len() >= 64 {
                model.progress.remove(0);
            }
            model
                .progress
                .push(SessionTransientProgress::AssistantDelta { turn_id, text });
        }
        SessionTransientProgress::ProviderAttempt { turn_id, number } => {
            if let Some(SessionTransientProgress::ProviderAttempt {
                turn_id: current_turn,
                number: current,
            }) = model.progress.iter_mut().rev().find(|item| {
                matches!(item, SessionTransientProgress::ProviderAttempt { turn_id: candidate, .. } if *candidate == turn_id)
            }) {
                *current_turn = turn_id;
                *current = number;
            } else {
                if model.progress.len() >= 64 {
                    model.progress.remove(0);
                }
                model
                    .progress
                    .push(SessionTransientProgress::ProviderAttempt { turn_id, number });
            }
        }
        SessionTransientProgress::ToolProgress {
            turn_id,
            name,
            detail,
        } => {
            if let Some(SessionTransientProgress::ToolProgress {
                detail: current, ..
            }) = model.progress.iter_mut().rev().find(|item| {
                matches!(item, SessionTransientProgress::ToolProgress { turn_id: candidate, name: candidate_name, .. } if *candidate == turn_id && candidate_name == &name)
            }) {
                *current = detail;
            } else {
                if model.progress.len() >= 64 {
                    model.progress.remove(0);
                }
                model.progress.push(SessionTransientProgress::ToolProgress {
                    turn_id,
                    name,
                    detail,
                });
            }
        }
    }
}

fn append_bounded(target: &mut String, value: &str, cap: usize) {
    for ch in value.chars() {
        if target.len() + ch.len_utf8() > cap {
            break;
        }
        target.push(ch);
    }
}

fn cursor_byte_pos(text: &str, tail_offset: usize) -> usize {
    let raw = text.len().saturating_sub(tail_offset);
    if raw >= text.len() {
        return text.len();
    }
    let mut boundary = 0;
    for (idx, _) in text.grapheme_indices(true) {
        if idx <= raw {
            boundary = idx;
        } else {
            break;
        }
    }
    boundary
}

fn move_cursor_left(text: &str, tail_offset: &mut usize) {
    let pos = cursor_byte_pos(text, *tail_offset);
    if let Some((prev_idx, _)) = text[..pos].grapheme_indices(true).next_back() {
        *tail_offset = text.len().saturating_sub(prev_idx);
    }
}

fn move_cursor_right(text: &str, tail_offset: &mut usize) {
    let pos = cursor_byte_pos(text, *tail_offset);
    if let Some((_, g)) = text[pos..].grapheme_indices(true).next() {
        let next_pos = pos + g.len();
        *tail_offset = text.len().saturating_sub(next_pos);
    }
}

fn move_cursor_line_start(text: &str, tail_offset: &mut usize) {
    let pos = cursor_byte_pos(text, *tail_offset);
    let start = text[..pos].rfind('\n').map_or(0, |nl| nl + 1);
    *tail_offset = text.len().saturating_sub(start);
}

fn move_cursor_line_end(text: &str, tail_offset: &mut usize) {
    let pos = cursor_byte_pos(text, *tail_offset);
    let end = text[pos..].find('\n').map_or(text.len(), |rel| pos + rel);
    *tail_offset = text.len().saturating_sub(end);
}

fn move_cursor_vertical(text: &str, tail_offset: &mut usize, delta_line: isize) -> bool {
    if !text.contains('\n') {
        return false;
    }
    let pos = cursor_byte_pos(text, *tail_offset);
    let line_start = text[..pos].rfind('\n').map_or(0, |nl| nl + 1);
    let col_width = display_width(&text[line_start..pos]);
    if delta_line < 0 {
        if line_start == 0 {
            return false;
        }
        let prev_end = line_start - 1;
        let prev_start = text[..prev_end].rfind('\n').map_or(0, |nl| nl + 1);
        let mut target = prev_start;
        let mut acc = 0_usize;
        for (rel, g) in text[prev_start..prev_end].grapheme_indices(true) {
            let w = grapheme_width_at(g, acc);
            if acc + w > col_width {
                break;
            }
            acc += w;
            target = prev_start + rel + g.len();
        }
        *tail_offset = text.len().saturating_sub(target);
        true
    } else {
        let Some(rel_nl) = text[pos..].find('\n') else {
            return false;
        };
        let next_start = pos + rel_nl + 1;
        let next_end = text[next_start..]
            .find('\n')
            .map_or(text.len(), |r| next_start + r);
        let mut target = next_start;
        let mut acc = 0_usize;
        for (rel, g) in text[next_start..next_end].grapheme_indices(true) {
            let w = grapheme_width_at(g, acc);
            if acc + w > col_width {
                break;
            }
            acc += w;
            target = next_start + rel + g.len();
        }
        *tail_offset = text.len().saturating_sub(target);
        true
    }
}

fn backspace_at_cursor(text: &mut String, tail_offset: &mut usize) -> bool {
    let pos = cursor_byte_pos(text, *tail_offset);
    let Some((prev_idx, _)) = text[..pos].grapheme_indices(true).next_back() else {
        return false;
    };
    text.replace_range(prev_idx..pos, "");
    *tail_offset = text.len().saturating_sub(prev_idx);
    true
}

fn delete_at_cursor(text: &mut String, tail_offset: &mut usize) -> bool {
    let pos = cursor_byte_pos(text, *tail_offset);
    let Some((_, g)) = text[pos..].grapheme_indices(true).next() else {
        return false;
    };
    let end = pos + g.len();
    text.replace_range(pos..end, "");
    *tail_offset = text.len().saturating_sub(pos);
    true
}

fn delete_prev_word(text: &mut String, tail_offset: &mut usize) -> bool {
    let pos = cursor_byte_pos(text, *tail_offset);
    if pos == 0 {
        return false;
    }
    let prefix = &text[..pos];
    let trimmed = prefix.trim_end_matches(|c: char| c.is_whitespace() && c != '\n');
    let start = if trimmed.len() < prefix.len() && trimmed.ends_with('\n') {
        trimmed.len()
    } else {
        trimmed.rfind(char::is_whitespace).map_or(0, |ws| ws + 1)
    };
    text.replace_range(start..pos, "");
    *tail_offset = text.len().saturating_sub(start);
    true
}

fn delete_to_line_start(text: &mut String, tail_offset: &mut usize) -> bool {
    let pos = cursor_byte_pos(text, *tail_offset);
    let start = text[..pos].rfind('\n').map_or(0, |nl| nl + 1);
    if start == pos {
        return false;
    }
    text.replace_range(start..pos, "");
    *tail_offset = text.len().saturating_sub(start);
    true
}

fn insert_char_at_cursor(text: &mut String, tail_offset: &mut usize, ch: char, cap: usize) -> bool {
    if text.len() + ch.len_utf8() > cap {
        return false;
    }
    let pos = cursor_byte_pos(text, *tail_offset);
    text.insert(pos, ch);
    *tail_offset = text.len().saturating_sub(pos + ch.len_utf8());
    true
}

#[cfg(test)]
fn append_editor_text(target: &mut String, value: &str, cap: usize) {
    let mut tail = 0;
    insert_editor_text_at_cursor(target, &mut tail, value, cap);
}

fn insert_editor_text_at_cursor(
    target: &mut String,
    tail_offset: &mut usize,
    value: &str,
    cap: usize,
) {
    let mut sanitized = String::new();
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if matches!(chars.peek(), Some('[')) {
                let _ = chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        if ch.is_control() && ch != '\n' && ch != '\t' {
            continue;
        }
        if target.len() + sanitized.len() + ch.len_utf8() > cap {
            break;
        }
        sanitized.push(ch);
    }
    if sanitized.is_empty() {
        return;
    }
    let pos = cursor_byte_pos(target, *tail_offset);
    target.insert_str(pos, &sanitized);
    *tail_offset = target.len().saturating_sub(pos + sanitized.len());
}

fn apply_editor_key(text: &mut String, tail_offset: &mut usize, key: KeyEvent, cap: usize) -> bool {
    if is_newline(key) {
        return insert_char_at_cursor(text, tail_offset, '\n', cap);
    }
    match key.code {
        KeyCode::Left => {
            move_cursor_left(text, tail_offset);
            false
        }
        KeyCode::Right => {
            move_cursor_right(text, tail_offset);
            false
        }
        KeyCode::Home => {
            move_cursor_line_start(text, tail_offset);
            false
        }
        KeyCode::End => {
            move_cursor_line_end(text, tail_offset);
            false
        }
        KeyCode::Up if key.modifiers.is_empty() => {
            let _ = move_cursor_vertical(text, tail_offset, -1);
            false
        }
        KeyCode::Down if key.modifiers.is_empty() => {
            let _ = move_cursor_vertical(text, tail_offset, 1);
            false
        }
        KeyCode::Backspace => backspace_at_cursor(text, tail_offset),
        KeyCode::Delete => delete_at_cursor(text, tail_offset),
        KeyCode::Char('a') if key.modifiers == KeyModifiers::CONTROL => {
            move_cursor_line_start(text, tail_offset);
            false
        }
        KeyCode::Char('e') if key.modifiers == KeyModifiers::CONTROL => {
            move_cursor_line_end(text, tail_offset);
            false
        }
        KeyCode::Char('d') if key.modifiers == KeyModifiers::CONTROL => {
            delete_at_cursor(text, tail_offset)
        }
        KeyCode::Char('w') if key.modifiers == KeyModifiers::CONTROL => {
            delete_prev_word(text, tail_offset)
        }
        KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
            delete_to_line_start(text, tail_offset)
        }
        KeyCode::Char(value) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            insert_char_at_cursor(text, tail_offset, value, cap)
        }
        _ => false,
    }
}

fn is_submit(key: KeyEvent) -> bool {
    key.code == KeyCode::F(5)
        || (key.code == KeyCode::Enter
            && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::CONTROL))
}

fn is_newline(key: KeyEvent) -> bool {
    (key.code == KeyCode::Enter
        && (key.modifiers == KeyModifiers::SHIFT || key.modifiers == KeyModifiers::ALT))
        || (key.code == KeyCode::Char('j') && key.modifiers == KeyModifiers::CONTROL)
}

fn submit_slash_candidate(model: &mut SessionUiModel) -> Option<Vec<SessionUiAction>> {
    match resolve_slash(&model.composer) {
        SlashResolution::ValidationError(error) => {
            set_notice(model, error);
            Some(Vec::new())
        }
        SlashResolution::Command {
            descriptor,
            argument,
        } => {
            if let CommandAvailability::Disabled { reason } =
                command_availability(descriptor.id, &command_context(model))
            {
                set_notice(model, reason);
                return Some(Vec::new());
            }
            model.composer.clear();
            model.composer_tail_offset = 0;
            model.history_index = None;
            Some(dispatch_builtin(model, descriptor.id, argument))
        }
        SlashResolution::Prompt => None,
    }
}

#[allow(clippy::too_many_lines)]
fn submit_composer(model: &mut SessionUiModel) -> Vec<SessionUiAction> {
    if model.composer.trim().is_empty() {
        return Vec::new();
    }
    if model.pending_model_switch.is_some() {
        model.status = "Wait for the model switch to finish before submitting".into();
        return Vec::new();
    }
    if model.pending_compaction.is_some() {
        set_notice(model, "Wait for compaction to finish before submitting");
        return Vec::new();
    }
    // Allow exact slash commands (such as `/cancel` while a follow-up is queued
    // and `pending_submission` is held) to resolve before `pending_submission`
    // locking checks.
    if let Some(actions) = submit_slash_candidate(model) {
        return actions;
    }
    if model.pending_submission.is_some() || model.gated_permission_submission.is_some() {
        return Vec::new();
    }
    model.command_notice = None;
    if model.selected_session().is_none()
        && model.startup.is_some()
        && selected_provider_model(model).is_none()
    {
        model.status = PROVIDER_SETUP_GUIDANCE.into();
        return Vec::new();
    }
    if let Some(session) = model.selected_session()
        && session.lifecycle != SessionLifecycle::Ready
        && !(session.lifecycle == SessionLifecycle::Running
            && session.active_turn_id.is_some()
            && session.pending.is_none())
    {
        model.status =
            "This session has no runnable child; use /new or /sessions before submitting".into();
        return Vec::new();
    }
    let prompt = std::mem::take(&mut model.composer);
    model.composer_tail_offset = 0;
    model.history_index = None;
    model.history_saved_draft.clear();
    if model.history.last() != Some(&prompt) {
        if model.history.len() >= 128 {
            model.history.remove(0);
        }
        model.history.push(prompt.clone());
    }
    if let Some(session_id) = model.selected_session().map(|session| session.session_id)
        && let Some(pending_mode) = model.pending_permission_mode
        && pending_mode.session_id == session_id
    {
        model.gated_permission_submission = Some((session_id, prompt));
        model.submission_error = None;
        set_notice(
            model,
            format!(
                "Waiting for {} confirmation before sending…",
                pending_mode.target.card_label()
            ),
        );
        return Vec::new();
    }
    dispatch_prompt_submission_now(model, prompt)
}

fn dispatch_confirmed_session_submission(
    model: &mut SessionUiModel,
    session_id: SessionId,
    prompt: String,
) -> Vec<SessionUiAction> {
    let runnable = model.selected_session().is_some_and(|session| {
        #[cfg(test)]
        let queue_free = model.queued_follow_up.is_none();
        #[cfg(not(test))]
        let queue_free = true;
        session.session_id == session_id
            && (session.lifecycle == SessionLifecycle::Ready
                || (session.lifecycle == SessionLifecycle::Running
                    && session.active_turn_id.is_some()
                    && session.pending.is_none()
                    && queue_free))
    });
    if !runnable || model.pending_submission.is_some() {
        restore_prompt_to_composer(model, prompt);
        set_notice(
            model,
            "Session state changed while updating permission mode; prompt restored",
        );
        return Vec::new();
    }
    model.command_notice = None;
    dispatch_prompt_submission_now(model, prompt)
}

fn dispatch_prompt_submission_now(
    model: &mut SessionUiModel,
    prompt: String,
) -> Vec<SessionUiAction> {
    let submission_id = model.next_submission_id;
    model.next_submission_id = model.next_submission_id.saturating_add(1);
    let (session_id, after_sequence) = model.selected_session().map_or((None, 0), |session| {
        (
            Some(session.session_id),
            session
                .transcript
                .entries
                .iter()
                .map(|entry| entry.sequence)
                .max()
                .unwrap_or(0),
        )
    });
    model.pending_submission = Some(PendingSubmission {
        submission_id,
        prompt: prompt.clone(),
        session_id,
        after_sequence,
    });
    model.queued_submission = None;
    model.submission_error = None;
    let prior_uncertain = model.uncertain_queue_retry.take();
    let matching_uncertain_qid =
        matching_uncertain_queue_id(prior_uncertain.as_ref(), session_id, &prompt);
    match model.selected_session() {
        None => dispatch_draft_submission(model, submission_id, prompt),
        Some(session) if session.lifecycle == SessionLifecycle::Ready => {
            let session_id = session.session_id;
            let expected_session_revision = session.session_revision;
            let expected_permission_mode = Some(session.permission_mode);
            if let Some(ref queue_id) = matching_uncertain_qid {
                model.queued_submission = Some((
                    submission_id,
                    QueuedSubmissionTracker::ReconcilingPriorQueue {
                        queue_id: queue_id.clone(),
                    },
                ));
            }
            vec![SessionUiAction::FollowUp {
                submission_id,
                session_id,
                expected_session_revision,
                expected_permission_mode,
                uncertain_queue_id: matching_uncertain_qid,
                prompt,
            }]
        }
        Some(session)
            if session.lifecycle == SessionLifecycle::Running
                && session.active_turn_id.is_some()
                && session.pending.is_none()
                && {
                    #[cfg(test)]
                    {
                        model.queued_follow_up.is_none()
                    }
                    #[cfg(not(test))]
                    {
                        true
                    }
                } =>
        {
            let session_id = session.session_id;
            let expected_permission_mode = Some(session.permission_mode);
            let queue_id =
                matching_uncertain_qid.unwrap_or_else(|| fresh_client_queue_id(submission_id));
            model.queued_submission = Some((
                submission_id,
                QueuedSubmissionTracker::AwaitingReceipt {
                    queue_id: queue_id.clone(),
                },
            ));
            model.status = "Follow-up queued behind the active turn".into();
            vec![SessionUiAction::QueueFollowUp {
                submission_id,
                queue_id,
                session_id,
                expected_permission_mode,
                prompt,
            }]
        }
        Some(_) => {
            model.status = "A follow-up is already queued".into();
            model.pending_submission = None;
            model.queued_submission = None;
            model.uncertain_queue_retry = prior_uncertain;
            model.composer = prompt;
            Vec::new()
        }
    }
}

fn dispatch_draft_submission(
    model: &SessionUiModel,
    submission_id: u64,
    prompt: String,
) -> Vec<SessionUiAction> {
    match selected_provider_model(model) {
        Some((provider_name, selected_model))
            if model.startup.as_ref().is_some_and(|startup| {
                startup.default_provider != provider_name || startup.default_model != selected_model
            }) =>
        {
            vec![SessionUiAction::StartWithModel {
                submission_id,
                prompt,
                provider_name,
                model: selected_model,
            }]
        }
        _ => vec![SessionUiAction::Start {
            submission_id,
            prompt,
        }],
    }
}

fn matching_uncertain_queue_id(
    prior_uncertain: Option<&UncertainQueueRetry>,
    session_id: Option<SessionId>,
    prompt: &str,
) -> Option<String> {
    let sid = session_id?;
    prior_uncertain
        .filter(|retry| retry.session_id == sid && retry.prompt == prompt)
        .map(|retry| retry.queue_id.clone())
}

fn fresh_client_queue_id(submission_id: u64) -> String {
    format!(
        "tui-q-{}-{submission_id}",
        SystemIdSource::default().next_uuid_v7()
    )
}

fn reconcile_pending_submission(model: &mut SessionUiModel) {
    let Some(pending) = model.pending_submission.as_ref() else {
        return;
    };
    let Some(session_id) = pending.session_id else {
        return;
    };
    let tracked_queue = model
        .queued_submission
        .as_ref()
        .and_then(|(tracked_id, tracker)| {
            (*tracked_id == pending.submission_id).then_some(tracker)
        });
    let durable = match tracked_queue {
        Some(
            QueuedSubmissionTracker::AwaitingReceipt { .. }
            | QueuedSubmissionTracker::ReconcilingPriorQueue { .. }
            | QueuedSubmissionTracker::Tracked {
                dispatched_turn_id: None,
                ..
            },
        ) => false,
        Some(QueuedSubmissionTracker::Tracked {
            dispatched_turn_id: Some(turn_id),
            ..
        }) => model.sessions.iter().any(|session| {
            session.session_id == session_id
                && (session.turns.iter().any(|turn| turn.turn_id == *turn_id)
                    || session.transcript.entries.iter().any(|entry| {
                        entry.turn_id == Some(*turn_id)
                            && entry.kind == TranscriptKind::User
                            && is_submission_user_card(entry)
                    }))
        }),
        None | Some(QueuedSubmissionTracker::LegacyUntracked) => {
            model.sessions.iter().any(|session| {
                session.session_id == session_id
                    && session.transcript.entries.iter().any(|entry| {
                        entry.kind == TranscriptKind::User
                            && entry.sequence > pending.after_sequence
                            && is_submission_user_card(entry)
                            && entry.text == redact_session_text(&pending.prompt)
                    })
            })
        }
    };
    if durable {
        model.pending_submission = None;
        model.queued_submission = None;
        #[cfg(test)]
        {
            model.queued_follow_up = None;
        }
        model.submission_error = None;
        model.submission_refresh.composer = false;
        model.submission_refresh.queue_uncertain = false;
        if model.composer.is_empty()
            && let Some(draft) = model.deferred_composer_text.take()
        {
            model.composer = draft;
        }
    }
}

fn is_submission_user_card(entry: &TranscriptEntry) -> bool {
    entry.source_key == "session:create:user"
        || (entry.source_key.starts_with("follow-up:") && entry.source_key.ends_with(":user"))
}

fn restore_pending_submission(model: &mut SessionUiModel) {
    restore_composer_submission(model, false);
}

fn restore_composer_submission(model: &mut SessionUiModel, uncertain_queue: bool) {
    let Some(pending) = model.pending_submission.take() else {
        return;
    };
    let tracked_qid = model
        .queued_submission
        .take()
        .and_then(|(_, tracker)| match tracker {
            QueuedSubmissionTracker::AwaitingReceipt { queue_id }
            | QueuedSubmissionTracker::ReconcilingPriorQueue { queue_id }
            | QueuedSubmissionTracker::Tracked { queue_id, .. } => Some(queue_id),
            QueuedSubmissionTracker::LegacyUntracked => None,
        });
    #[cfg(test)]
    {
        model.queued_follow_up = None;
    }
    if uncertain_queue {
        model.uncertain_queue_retry =
            pending
                .session_id
                .zip(tracked_qid)
                .map(|(session_id, queue_id)| UncertainQueueRetry {
                    session_id,
                    prompt: pending.prompt.clone(),
                    queue_id,
                });
    }
    restore_prompt_to_composer(model, pending.prompt);
    let detail = model
        .last_submission_error
        .take()
        .map(|err| presentation_text(err.trim(), 200))
        .filter(|err| !err.is_empty());
    let message = match (uncertain_queue, detail) {
        (true, Some(d)) => {
            format!("Queue delivery uncertain ({d}); verify transcript before resending.")
        }
        (true, None) => "Queue delivery uncertain; verify transcript before resending.".into(),
        (false, Some(d)) => {
            format!("Unable to persist submission ({d}). Prompt restored for retry.")
        }
        (false, None) => "Unable to persist submission. Prompt restored for retry.".into(),
    };
    model.status.clone_from(&message);
    if uncertain_queue {
        model.command_notice = Some(message.clone());
    }
    model.submission_error = Some(message);
    model.submission_refresh.composer = false;
    model.submission_refresh.queue_uncertain = false;
}

fn promote_uncertain_retry_to_tracked(
    model: &mut SessionUiModel,
    retry: UncertainQueueRetry,
    dispatched_turn_id: Option<TurnId>,
) {
    if model.composer == retry.prompt {
        model.composer.clear();
        model.composer_tail_offset = 0;
        if let Some(draft) = model.deferred_composer_text.take() {
            model.composer = draft;
        }
    }
    let submission_id = model.next_submission_id;
    model.next_submission_id = model.next_submission_id.saturating_add(1);
    let after_sequence = model
        .sessions
        .iter()
        .find(|session| session.session_id == retry.session_id)
        .and_then(|session| {
            session
                .transcript
                .entries
                .iter()
                .map(|entry| entry.sequence)
                .max()
        })
        .unwrap_or(0);
    model.pending_submission = Some(PendingSubmission {
        submission_id,
        prompt: retry.prompt,
        session_id: Some(retry.session_id),
        after_sequence,
    });
    model.queued_submission = Some((
        submission_id,
        QueuedSubmissionTracker::Tracked {
            queue_id: retry.queue_id,
            dispatched_turn_id,
        },
    ));
    model.command_notice = None;
    model.submission_error = None;
}

fn reconcile_uncertain_queue_retry_status(
    model: &mut SessionUiModel,
    status: QueuedFollowUpStatus,
) -> Vec<SessionUiAction> {
    match status {
        QueuedFollowUpStatus::Queued => {
            if let Some(retry) = model.uncertain_queue_retry.take() {
                promote_uncertain_retry_to_tracked(model, retry, None);
            }
            model.status = "Follow-up queued behind the active turn".into();
            vec![SessionUiAction::RefreshSnapshots]
        }
        QueuedFollowUpStatus::Dispatched { turn_id } => {
            if let Some(retry) = model.uncertain_queue_retry.take() {
                promote_uncertain_retry_to_tracked(model, retry, Some(turn_id));
                reconcile_pending_submission(model);
            }
            model.status = "Queued follow-up accepted; synchronizing transcript".into();
            vec![SessionUiAction::RefreshSnapshots]
        }
        QueuedFollowUpStatus::Rejected {
            actual_permission_mode,
            ..
        } => {
            if let Some(retry) = model.uncertain_queue_retry.take()
                && model.composer != retry.prompt
            {
                restore_prompt_to_composer(model, retry.prompt);
            }
            model.submission_error = None;
            set_notice(
                model,
                format!(
                    "Permission mode changed to {}; queued prompt restored for confirmation",
                    actual_permission_mode.card_label()
                ),
            );
            Vec::new()
        }
        QueuedFollowUpStatus::Discarded => {
            if let Some(retry) = model.uncertain_queue_retry.take()
                && model.composer != retry.prompt
            {
                restore_prompt_to_composer(model, retry.prompt);
            }
            model.submission_error = None;
            set_notice(
                model,
                "Active turn ended before queued follow-up could run; prompt restored",
            );
            Vec::new()
        }
        QueuedFollowUpStatus::Expired => Vec::new(),
    }
}

fn reconcile_pending_input_submission(model: &mut SessionUiModel) {
    let Some(pending) = model.pending_input_submission.as_ref() else {
        return;
    };
    let source_key = format!("{}:input:{}:card", pending.turn_id, pending.request_id);
    let Some(session) = model
        .sessions
        .iter()
        .find(|session| session.session_id == pending.session_id)
    else {
        return;
    };
    let durable = session.transcript.entries.iter().any(|entry| {
        entry.kind == TranscriptKind::User
            && entry.sequence > pending.after_sequence
            && entry.source_key == source_key
            && entry.text == redact_session_text(&pending.value)
    });
    if durable {
        model.pending_input_submission = None;
        model.submission_refresh.input = false;
        model.last_input_submission_error = None;
        model.input.clear();
        return;
    }
    let closed_without_commit = (!session.transcript.has_more)
        .then(|| {
            session
                .turns
                .iter()
                .find(|turn| turn.turn_id == pending.turn_id)
                .filter(|turn| {
                    matches!(
                        turn.status,
                        SessionTurnStatus::Completed
                            | SessionTurnStatus::Failed
                            | SessionTurnStatus::Interrupted
                    )
                })
        })
        .flatten();
    if let Some(turn) = closed_without_commit {
        let cancelled = turn.failure_code == Some(latte_core::FailureCode::Cancelled)
            || turn.status == SessionTurnStatus::Interrupted;
        model.pending_input_submission = None;
        model.submission_refresh.input = false;
        let detail = model
            .last_input_submission_error
            .take()
            .map(|err| presentation_text(err.trim(), 160))
            .filter(|err| !err.is_empty());
        let notice = match detail {
            Some(detail) => format!("Input was not submitted ({detail})."),
            None if cancelled => {
                "Input was not submitted: turn cancelled before answer was committed.".into()
            }
            None => "Input was not submitted because the input request ended.".into(),
        };
        set_notice(model, notice);
    }
}

fn reconcile_pending_model_switch(model: &mut SessionUiModel) {
    let Some(pending) = model.pending_model_switch.as_ref() else {
        return;
    };
    let durable = model.sessions.iter().any(|session| {
        session.session_id == pending.session_id
            && session.binding.provider_name == pending.provider_name
            && session.binding.model == pending.model
    });
    if durable {
        let provider_name = pending.provider_name.clone();
        let selected_model = pending.model.clone();
        model.pending_model_switch = None;
        model.status = format!("Model switched to {provider_name}/{selected_model}");
    }
}

fn finalize_failed_submissions_after_snapshot(model: &mut SessionUiModel) {
    if model.submission_refresh.queue_uncertain && model.pending_submission.is_some() {
        restore_composer_submission(model, true);
    } else if model.submission_refresh.composer && model.pending_submission.is_some() {
        restore_composer_submission(model, false);
    }
    if model.submission_refresh.input
        && let Some(pending) = model.pending_input_submission.take()
    {
        let still_waiting_same_request = model.sessions.iter().any(|session| {
            session.session_id == pending.session_id
                && matches!(
                    session.pending.as_ref(),
                    Some(SessionPendingRequest::Input {
                        turn_id,
                        request_id,
                        ..
                    }) if *turn_id == pending.turn_id && request_id == &pending.request_id
                )
        });
        model.submission_refresh.input = false;
        let detail = model
            .last_input_submission_error
            .take()
            .map(|err| presentation_text(err.trim(), 160))
            .filter(|err| !err.is_empty());
        if still_waiting_same_request {
            model.input = pending.value;
            model.input_tail_offset = 0;
            model.input_target = Some((pending.session_id, pending.request_id));
            model.status = match detail {
                Some(detail) => {
                    format!("Unable to persist input ({detail}). Input restored for retry.")
                }
                None => "Unable to persist input. Input restored for retry.".into(),
            };
        } else {
            let notice = match detail {
                Some(detail) => format!("Input was not submitted ({detail})."),
                None => "Input was not submitted because the input request ended.".into(),
            };
            set_notice(model, notice);
        }
    }
}

fn pending_queued_follow_up_check_actions(model: &SessionUiModel) -> Vec<SessionUiAction> {
    if let Some(pending) = model.pending_submission.as_ref() {
        let Some(session_id) = pending.session_id else {
            return Vec::new();
        };
        let Some((
            tracked_submission_id,
            QueuedSubmissionTracker::Tracked {
                queue_id,
                dispatched_turn_id: None,
            },
        )) = model.queued_submission.as_ref()
        else {
            return Vec::new();
        };
        if *tracked_submission_id != pending.submission_id {
            return Vec::new();
        }
        return vec![SessionUiAction::CheckQueuedFollowUp {
            session_id,
            queue_id: queue_id.clone(),
            include_queued: false,
        }];
    }
    if let Some(retry) = model.uncertain_queue_retry.as_ref()
        && model
            .selected_session()
            .is_some_and(|session| session.session_id == retry.session_id)
    {
        return vec![SessionUiAction::CheckQueuedFollowUp {
            session_id: retry.session_id,
            queue_id: retry.queue_id.clone(),
            include_queued: true,
        }];
    }
    Vec::new()
}

fn apply_session_permission_mode(
    session: &mut SessionSnapshot,
    mode: latte_core::PermissionMode,
    version: u64,
) -> (latte_core::PermissionMode, u64) {
    if version >= session.permission_mode_version {
        session.permission_mode = mode;
        session.permission_mode_version = version;
    }
    (session.permission_mode, session.permission_mode_version)
}

fn restore_prompt_to_composer(model: &mut SessionUiModel, prompt: String) {
    if !model.composer.is_empty() {
        model.deferred_composer_text = Some(std::mem::take(&mut model.composer));
    }
    model.composer = prompt;
    model.composer_tail_offset = 0;
}

fn restore_queued_submission_with_notice(model: &mut SessionUiModel, notice: impl Into<String>) {
    restore_pending_submission(model);
    model.submission_error = None;
    set_notice(model, notice);
}

fn restore_stranded_legacy_queued_submission(model: &mut SessionUiModel) {
    let Some(pending) = model.pending_submission.as_ref() else {
        return;
    };
    let Some(sid) = pending.session_id else {
        return;
    };
    let Some((id, QueuedSubmissionTracker::LegacyUntracked)) = model.queued_submission.as_ref()
    else {
        return;
    };
    if *id == pending.submission_id
        && model.sessions.iter().any(|s| {
            s.session_id == sid
                && s.active_turn_id.is_none()
                && s.pending.is_none()
                && s.lifecycle != SessionLifecycle::Ready
        })
    {
        restore_queued_submission_with_notice(
            model,
            "Active turn ended before queued follow-up could run; prompt restored",
        );
    }
}

#[cfg(test)]
fn restore_stranded_follow_up(model: &mut SessionUiModel) {
    let stranded = model.queued_follow_up.is_some()
        && model.pending_submission.is_some()
        && model.selected_session().is_some_and(|session| {
            session.active_turn_id.is_none()
                && session.pending.is_none()
                && session.lifecycle != SessionLifecycle::Ready
        });
    if stranded {
        restore_pending_submission(model);
        model.status =
            "Queued follow-up was not submitted because the active child ended; prompt restored"
                .into();
    }
}

fn synchronize_input_target(model: &mut SessionUiModel) {
    if model.pending_input_submission.is_some() {
        return;
    }
    let target = model
        .selected_session()
        .and_then(|session| match session.pending.as_ref() {
            Some(SessionPendingRequest::Input { request_id, .. }) => {
                Some((session.session_id, request_id.clone()))
            }
            Some(SessionPendingRequest::Permission { .. }) | None => None,
        });
    if model.input_target != target {
        model.input.clear();
        model.input_target = target;
    }
}

fn pop_grapheme(value: &mut String) {
    if let Some((index, _)) = value.grapheme_indices(true).next_back() {
        value.truncate(index);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActivityState {
    Recorded,
    Running,
    Waiting,
    Succeeded,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VisualState {
    Idle,
    Active,
    Permission,
    Reconciliation,
    Complete,
}

pub const TERMINAL: Color = palette::CANVAS;
pub const TERMINAL_DEEP: Color = palette::PANE;
pub const SURFACE: Color = palette::COMPOSER;
pub const SURFACE_STRONG: Color = palette::USER_CARD;
pub const LINE: Color = palette::BORDER;
pub const LINE_SOFT: Color = palette::HAIRLINE;
pub const TEXT: Color = palette::TEXT;
pub const TEXT_SOFT: Color = palette::TEXT_SOFT;
pub const MUTED: Color = palette::MUTED;
pub const FAINT: Color = palette::FAINT;
pub const LATTE: Color = palette::LATTE;
pub const LATTE_BRIGHT: Color = palette::LATTE_BRIGHT;
pub const GREEN: Color = palette::SUCCESS;
pub const CYAN: Color = palette::INFO;
pub const RED: Color = palette::DANGER;
pub const AMBER: Color = palette::WARNING;
pub const DIFF_ADD: Color = palette::SUCCESS;
pub const DIFF_REMOVE: Color = palette::DANGER;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewportTier {
    Wide,
    Medium,
    Narrow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdleComposition {
    Expanded,
    Wide,
    Stacked,
    Compact,
}

impl IdleComposition {
    const fn for_area(area: Rect, tier: ViewportTier) -> Self {
        match (tier, area.height) {
            (ViewportTier::Wide, 52..) => Self::Expanded,
            (ViewportTier::Wide, _) => Self::Wide,
            (ViewportTier::Medium, _) => Self::Stacked,
            (ViewportTier::Narrow, _) => Self::Compact,
        }
    }

    const fn header_height(self) -> u16 {
        match self {
            Self::Expanded => 20,
            Self::Wide | Self::Compact => 12,
            Self::Stacked => 15,
        }
    }
}

impl ViewportTier {
    const fn for_width(width: u16) -> Self {
        if width >= 110 {
            Self::Wide
        } else if width >= 78 {
            Self::Medium
        } else {
            Self::Narrow
        }
    }

    const fn compact_inset(self) -> u16 {
        match self {
            Self::Wide | Self::Medium => 3,
            Self::Narrow => 2,
        }
    }

    const fn idle_inset(self) -> u16 {
        match self {
            Self::Wide => 7,
            Self::Medium => 4,
            Self::Narrow => 2,
        }
    }

    const fn idle_composer_inset(self) -> u16 {
        match self {
            Self::Wide => 6,
            Self::Medium => 4,
            Self::Narrow => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ViewportLayout {
    app: Rect,
    tier: ViewportTier,
    divider_x: Option<u16>,
    right_pane: Rect,
    center: Rect,
    header: Rect,
    transcript: Rect,
    composer: Rect,
    transcript_inset: u16,
    composer_inset: u16,
    idle_composition: IdleComposition,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActionResult {
    text: String,
    failed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PermissionDiffLine {
    text: String,
    color: Color,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PermissionPresentation {
    operation: String,
    target: String,
    scope: String,
    diff_lines: Vec<PermissionDiffLine>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PresentationItem {
    Message {
        kind: TranscriptKind,
        text: String,
        failure_code: Option<FailureCode>,
    },
    Completion {
        text: String,
        handoff: Option<latte_core::Handoff>,
    },
    Action {
        key: String,
        tool_call_id: Option<String>,
        effect_id: Option<String>,
        name: String,
        summary: String,
        metadata: Vec<(String, String)>,
        state: ActivityState,
        result: Option<ActionResult>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TurnPresentation {
    turn_id: Option<TurnId>,
    heading: String,
    items: Vec<PresentationItem>,
}

/// Pure, display-only projection. It consumes only the public redacted
/// transcript and turn summaries, groups cards by turn, and pairs tool calls and
/// results by their public `tool_call_id` when that identifier is present.
#[allow(clippy::too_many_lines)]
fn project_transcript(session: &SessionSnapshot) -> Vec<TurnPresentation> {
    let mut groups: Vec<(Option<TurnId>, Vec<&TranscriptEntry>)> = Vec::new();
    for entry in &session.transcript.entries {
        if let Some((_, entries)) = groups
            .iter_mut()
            .find(|(turn_id, _)| *turn_id == entry.turn_id)
        {
            entries.push(entry);
        } else {
            groups.push((entry.turn_id, vec![entry]));
        }
    }
    groups
        .into_iter()
        .map(|(turn_id, entries)| {
            let turn_failure_code = turn_id
                .and_then(|id| session.turns.iter().find(|turn| turn.turn_id == id))
                .and_then(|turn| turn.failure_code);
            let heading = turn_heading(session, turn_id);
            let mut items = Vec::new();
            for entry in entries {
                match entry.kind {
                    TranscriptKind::ToolCall => {
                        let tool_call_id = payload_string(entry, &["descriptor", "tool_call_id"])
                            .or_else(|| payload_string(entry, &["tool_call_id"]));
                        let effect_id = payload_string(entry, &["descriptor", "effect_id"])
                            .or_else(|| payload_string(entry, &["effect_id"]));
                        let name = payload_string(entry, &["descriptor", "name"])
                            .or_else(|| payload_string(entry, &["name"]))
                            .unwrap_or_else(|| "Tool action".into());
                        let state = if turn_id == session.active_turn_id {
                            match session.lifecycle {
                                SessionLifecycle::WaitingPermission => ActivityState::Waiting,
                                SessionLifecycle::Running | SessionLifecycle::WaitingInput => {
                                    ActivityState::Running
                                }
                                _ => ActivityState::Recorded,
                            }
                        } else {
                            ActivityState::Recorded
                        };
                        items.push(PresentationItem::Action {
                            key: format!("action:{}", entry.entry_id),
                            tool_call_id,
                            effect_id,
                            name: presentation_text(&name, 80),
                            summary: presentation_text(&entry.text, 360),
                            metadata: tool_metadata(entry),
                            state,
                            result: None,
                        });
                    }
                    TranscriptKind::ToolResult => {
                        let tool_call_id = payload_string(entry, &["tool_call_id"])
                            .or_else(|| payload_string(entry, &["descriptor", "tool_call_id"]));
                        let failed = entry
                            .payload
                            .as_ref()
                            .is_some_and(|payload| payload.get("error").is_some());
                        let result = ActionResult {
                            text: presentation_text(&entry.text, 640),
                            failed,
                        };
                        let paired = tool_call_id.as_ref().and_then(|candidate| {
                            items.iter_mut().rev().find_map(|item| match item {
                                PresentationItem::Action {
                                    tool_call_id,
                                    state,
                                    result: slot,
                                    ..
                                } if tool_call_id.as_ref() == Some(candidate) && slot.is_none() => {
                                    *state = if failed {
                                        ActivityState::Failed
                                    } else {
                                        ActivityState::Succeeded
                                    };
                                    *slot = Some(result.clone());
                                    Some(())
                                }
                                _ => None,
                            })
                        });
                        if paired.is_none() {
                            let name = payload_string(entry, &["name"])
                                .unwrap_or_else(|| "Tool result".into());
                            items.push(PresentationItem::Action {
                                key: format!("result:{}", entry.entry_id),
                                tool_call_id,
                                effect_id: None,
                                name: presentation_text(&name, 80),
                                summary: result.text.clone(),
                                metadata: Vec::new(),
                                state: if failed {
                                    ActivityState::Failed
                                } else {
                                    ActivityState::Succeeded
                                },
                                result: None,
                            });
                        }
                    }
                    TranscriptKind::System
                        if payload_string(entry, &["status"]).as_deref() == Some("started") =>
                    {
                        let effect_id = payload_string(entry, &["effect_id"]);
                        let folded = effect_id.as_ref().and_then(|candidate| {
                            items.iter_mut().rev().find(|item| {
                                matches!(item, PresentationItem::Action { effect_id, .. } if effect_id.as_ref() == Some(candidate))
                            })
                        });
                        if let Some(PresentationItem::Action { state, .. }) = folded {
                            *state = ActivityState::Running;
                        } else {
                            items.push(PresentationItem::Message {
                                kind: TranscriptKind::System,
                                text: presentation_text(
                                    &entry.text,
                                    latte_core::SESSION_TEXT_CAP_BYTES,
                                ),
                                failure_code: None,
                            });
                        }
                    }
                    TranscriptKind::Completion => {
                        let text = presentation_text(
                            &entry.text,
                            latte_core::SESSION_TEXT_CAP_BYTES,
                        );
                        let normalized = text.trim();
                        if !normalized.is_empty() {
                            items.retain(|item| {
                                !matches!(
                                    item,
                                    PresentationItem::Message {
                                        kind: TranscriptKind::Assistant,
                                        text: prior,
                                        ..
                                    } if prior.trim() == normalized
                                )
                            });
                        }
                        items.push(PresentationItem::Completion {
                            text,
                            handoff: completion_handoff(entry),
                        });
                    }
                    kind => {
                        let text =
                            presentation_text(&entry.text, latte_core::SESSION_TEXT_CAP_BYTES);
                        if !text.is_empty() {
                            let failure_code = (kind == TranscriptKind::Failure)
                                .then(|| entry_failure_code(entry).or(turn_failure_code))
                                .flatten();
                            items.push(PresentationItem::Message {
                                kind,
                                text,
                                failure_code,
                            });
                        }
                    }
                }
            }
            TurnPresentation {
                turn_id,
                heading,
                items,
            }
        })
        .collect()
}

fn payload_string(entry: &TranscriptEntry, path: &[&str]) -> Option<String> {
    let mut value = entry.payload.as_ref()?;
    for part in path {
        value = value.get(*part)?;
    }
    let value = value.as_str()?;
    if value.is_empty() || value.len() > 512 || value.chars().any(char::is_control) {
        return None;
    }
    Some(latte_core::redact_session_text(value))
}

fn completion_handoff(entry: &TranscriptEntry) -> Option<latte_core::Handoff> {
    let payload = entry.payload.as_ref()?;
    let value = payload.get("handoff").unwrap_or(payload).clone();
    serde_json::from_value::<latte_core::Handoff>(value)
        .ok()
        .map(|handoff| latte_core::Handoff {
            summary: presentation_text(&handoff.summary, latte_core::SESSION_TEXT_CAP_BYTES),
            files_changed: handoff
                .files_changed
                .into_iter()
                .take(128)
                .map(|path| presentation_text(&path, 512))
                .filter(|path| !path.is_empty())
                .collect(),
            evidence: handoff
                .evidence
                .into_iter()
                .take(128)
                .map(|evidence| latte_core::Evidence {
                    name: presentation_text(&evidence.name, 256),
                    status: evidence.status,
                    summary: presentation_text(&evidence.summary, 1024),
                })
                .collect(),
        })
}

fn tool_metadata(entry: &TranscriptEntry) -> Vec<(String, String)> {
    let Some(descriptor) = entry
        .payload
        .as_ref()
        .and_then(|payload| payload.get("descriptor"))
    else {
        return Vec::new();
    };
    let Some(input) = descriptor.get("input") else {
        return Vec::new();
    };
    let mut metadata = Vec::new();
    for (label, key) in [("Target", "path"), ("Query", "query"), ("Directory", "cwd")] {
        if let Some(value) = input.get(key).and_then(serde_json::Value::as_str) {
            let value = presentation_text(value, 360);
            if !value.is_empty() {
                metadata.push((label.into(), value));
            }
        }
    }
    if let Some(argv) = input.get("argv").and_then(serde_json::Value::as_array) {
        let command = argv
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(|part| presentation_text(part, 160))
            .collect::<Vec<_>>()
            .join(" ");
        if !command.is_empty() {
            metadata.push(("Command".into(), presentation_text(&command, 512)));
        }
    } else if let Some(shell) = input.get("shell").and_then(serde_json::Value::as_str) {
        let command = presentation_text(shell, 512);
        if !command.is_empty() {
            metadata.push(("Shell".into(), command));
        }
    }
    metadata
}

fn presentation_text(value: &str, cap: usize) -> String {
    let redacted = latte_core::redact_session_text(value);
    let mut output = String::with_capacity(redacted.len().min(cap));
    for ch in redacted.chars() {
        if ch.is_control() && ch != '\n' && ch != '\t' {
            continue;
        }
        if output.len() + ch.len_utf8() > cap {
            output.push('…');
            break;
        }
        output.push(ch);
    }
    output
}

fn entry_failure_code(entry: &TranscriptEntry) -> Option<FailureCode> {
    let payload = entry.payload.as_ref()?;
    if let Some(code) = payload
        .get("code")
        .cloned()
        .and_then(|value| serde_json::from_value::<FailureCode>(value).ok())
    {
        return Some(code);
    }
    match payload.get("status").and_then(serde_json::Value::as_str) {
        Some("denied") => Some(FailureCode::PermissionDenied),
        Some("cancelled") => Some(FailureCode::Cancelled),
        _ => None,
    }
}

fn turn_heading(session: &SessionSnapshot, turn_id: Option<TurnId>) -> String {
    let Some(turn_id) = turn_id else {
        return "Session".into();
    };
    session
        .turns
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .map_or_else(
            || "Turn activity".into(),
            |turn| format!("Turn {} · {}", turn.turn_ordinal, turn_outcome_label(turn)),
        )
}

const fn turn_outcome_label(turn: &SessionTurnSummary) -> &'static str {
    match (turn.status, turn.failure_code) {
        (SessionTurnStatus::Failed, Some(FailureCode::PermissionDenied)) => "Permission denied",
        (SessionTurnStatus::Failed, Some(FailureCode::Cancelled)) => "Cancelled",
        (status, _) => turn_status_label(status),
    }
}

const fn turn_outcome_color(turn: &SessionTurnSummary) -> Color {
    match (turn.status, turn.failure_code) {
        (
            SessionTurnStatus::Failed,
            Some(FailureCode::PermissionDenied | FailureCode::Cancelled),
        ) => AMBER,
        (status, _) => turn_status_color(status),
    }
}

fn session_status_presentation(session: &SessionSnapshot) -> (&'static str, Color) {
    let latest_turn = session
        .latest_turn_id
        .and_then(|id| session.turns.iter().find(|turn| turn.turn_id == id))
        .or_else(|| session.turns.iter().max_by_key(|turn| turn.turn_ordinal));
    match (
        session.lifecycle,
        latest_turn.map(|turn| (turn.status, turn.failure_code)),
    ) {
        (
            SessionLifecycle::Ready,
            Some((SessionTurnStatus::Failed, Some(FailureCode::PermissionDenied))),
        ) => ("Permission denied · ready", AMBER),
        (SessionLifecycle::Ready, Some((SessionTurnStatus::Failed, _))) => {
            ("Last turn failed · ready", AMBER)
        }
        (
            SessionLifecycle::Failed,
            Some((SessionTurnStatus::Failed, Some(FailureCode::Cancelled))),
        ) => ("Cancelled", AMBER),
        (lifecycle, _) => (lifecycle_label(lifecycle), lifecycle_color(lifecycle)),
    }
}

const fn turn_status_label(status: SessionTurnStatus) -> &'static str {
    match status {
        SessionTurnStatus::Queued => "Queued",
        SessionTurnStatus::Running => "Running",
        SessionTurnStatus::Cancelling => "Cancelling",
        SessionTurnStatus::WaitingPermission => "Waiting permission",
        SessionTurnStatus::WaitingInput => "Waiting input",
        SessionTurnStatus::Interrupted => "Interrupted",
        SessionTurnStatus::Failed => "Failed",
        SessionTurnStatus::Completed => "Completed",
    }
}

fn action_keys(session: Option<&SessionSnapshot>) -> Vec<String> {
    session.map_or_else(Vec::new, |session| {
        project_transcript(session)
            .into_iter()
            .flat_map(|group| group.items)
            .filter_map(|item| match item {
                PresentationItem::Action { key, .. } => Some(key),
                PresentationItem::Message { .. } | PresentationItem::Completion { .. } => None,
            })
            .collect()
    })
}

/// Renders one focused Editorial Stage transcript, rounded composer, and
/// optional right-hand tabbed workspace pane (`Overview` | `Files` | `Diff`).
pub fn render(frame: &mut Frame<'_>, model: &SessionUiModel) {
    let area = app_rect(frame.area());
    let visual_state = visual_state(model);
    frame.render_widget(
        Block::default().style(Style::default().bg(TERMINAL)),
        frame.area(),
    );
    if area.width == 0 || area.height == 0 {
        return;
    }
    let layout = viewport_layout(area, visual_state, model);
    if let Some(div_x) = layout.divider_x {
        let div_lines = (0..area.height)
            .map(|_| {
                Line::from(Span::styled(
                    "│",
                    Style::default().fg(LINE_SOFT).bg(TERMINAL),
                ))
            })
            .collect::<Vec<_>>();
        frame.render_widget(
            Paragraph::new(div_lines),
            Rect::new(div_x, area.y, 1, area.height),
        );
    }
    if layout.right_pane.width > 0 {
        render_right_pane(frame, model, visual_state, layout);
    }
    render_header(frame, model, visual_state, layout);
    let blocking = matches!(
        visual_state,
        VisualState::Permission | VisualState::Reconciliation
    ) || model
        .selected_session()
        .is_some_and(session_blocks_overlays);
    if visual_state == VisualState::Idle {
        render_welcome(frame, model, layout);
    } else {
        render_transcript(frame, model, visual_state, layout);
    }
    render_composer(frame, model, visual_state, layout);
    if !blocking {
        render_slash_suggestions(frame, model, layout);
    }
    if model.help && !blocking {
        let overlay = centered(area, 78, 65);
        frame.render_widget(Clear, overlay);
        frame.render_widget(
            Paragraph::new("Single-session transcript\nComposer owns every printable character. Enter sends; Shift+Enter inserts a newline.\nWorkspace Pane: Ctrl+I / F3 toggles the right pane; F6 or Alt+1..3 switches Overview / Files / Diff; Ctrl+Left/Right resizes split; Alt+Up/Down selects files; Alt+Enter opens; Alt+Left/Right pans code horizontally.\nTool Details: Ctrl+O expands or collapses inline tool output without leaving Composer.\nThe mouse wheel or PgUp/PgDn scrolls history. Esc enters Navigation; j/k selects actions, and Enter/Space expands. Esc or i returns to Composer; q quits only from Navigation; F10 quits from either mode.\nCtrl+C interrupts active work; press it again within 2 seconds to exit. Permission: y/Ctrl+A allows, a auto, n/d denies, and Enter does nothing.\nReconciliation: Ctrl+R opens acknowledgement, Ctrl+A confirms, and Enter does nothing.\nEvent gaps clear transient progress and reload an authoritative snapshot.")
                .style(Style::default().fg(TEXT_SOFT).bg(TERMINAL_DEEP))
                .wrap(Wrap { trim: true })
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(LINE))
                        .title(" Help "),
                ),
            overlay,
        );
    }
    if model.command_palette && !blocking {
        render_command_palette(frame, model, area);
    }
    if model.session_picker && !blocking {
        render_session_picker(frame, model, area);
    }
    if model.model_picker.is_some() && !blocking {
        render_model_picker(frame, model, area);
    }
}

fn render_slash_suggestions(frame: &mut Frame<'_>, model: &SessionUiModel, layout: ViewportLayout) {
    let suggestions = slash_popup_suggestions(model);
    let available_height = layout.composer.y.saturating_sub(layout.center.y);
    let inset = bounded_inset(layout.composer.width, layout.composer_inset);
    let width = layout
        .composer
        .width
        .saturating_sub(inset.saturating_mul(2));
    if suggestions.is_empty() || available_height < 4 || width < 12 {
        return;
    }
    let height = u16::try_from(suggestions.len().saturating_add(3))
        .unwrap_or(available_height)
        .min(available_height);
    let visible = usize::from(height.saturating_sub(3));
    if visible == 0 {
        return;
    }
    let ctx = command_context(model);
    let selected = model.slash_index.min(suggestions.len().saturating_sub(1));
    let start = selected
        .saturating_add(1)
        .saturating_sub(visible)
        .min(suggestions.len().saturating_sub(visible));
    let mut lines = suggestions
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .map(|(index, command)| {
            let selected = index == selected;
            let availability = command_availability(command.id, &ctx);
            let argument = command
                .argument_hint
                .map_or_else(String::new, |hint| format!(" {hint}"));
            let mut spans = vec![
                Span::styled(
                    if selected { "› " } else { "  " },
                    Style::default().fg(LATTE_BRIGHT),
                ),
                Span::styled(
                    format!("/{}{}  {}", command.name, argument, command.description),
                    Style::default()
                        .fg(match (selected, availability) {
                            (_, CommandAvailability::Disabled { .. }) => MUTED,
                            (true, CommandAvailability::Enabled) => TEXT,
                            (false, CommandAvailability::Enabled) => TEXT_SOFT,
                        })
                        .add_modifier(if selected && availability.is_enabled() {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
            ];
            if let CommandAvailability::Disabled { reason } = availability {
                spans.push(Span::styled(
                    format!("  ({reason})"),
                    Style::default().fg(FAINT),
                ));
            }
            Line::from(spans)
        })
        .collect::<Vec<_>>();
    lines.push(Line::from(Span::styled(
        "↑/↓ select · Enter run · Esc close",
        Style::default().fg(MUTED),
    )));
    let overlay = Rect::new(
        layout.composer.x.saturating_add(inset),
        layout.composer.y.saturating_sub(height),
        width,
        height,
    );
    frame.render_widget(Clear, overlay);
    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().bg(TERMINAL_DEEP))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(LINE))
                    .title(" Suggestions "),
            ),
        overlay,
    );
}

fn render_command_palette(frame: &mut Frame<'_>, model: &SessionUiModel, area: Rect) {
    let overlay = centered(area, 86, 52);
    frame.render_widget(Clear, overlay);
    let ctx = command_context(model);
    let visible = usize::from(overlay.height.saturating_sub(4)).max(1);
    let selected_index = model.command_index.min(BUILTINS.len().saturating_sub(1));
    let start = selected_index
        .saturating_add(1)
        .saturating_sub(visible)
        .min(BUILTINS.len().saturating_sub(visible));
    let lines = BUILTINS
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .map(|(index, command)| {
            let selected = index == selected_index;
            let availability = command_availability(command.id, &ctx);
            let mut spans = vec![
                Span::styled(
                    if selected { "› " } else { "  " },
                    Style::default().fg(LATTE_BRIGHT),
                ),
                Span::styled(
                    format!("/{:<12} {}", command.name, command.description),
                    Style::default()
                        .fg(match (selected, availability) {
                            (_, CommandAvailability::Disabled { .. }) => MUTED,
                            (true, CommandAvailability::Enabled) => TEXT,
                            (false, CommandAvailability::Enabled) => TEXT_SOFT,
                        })
                        .add_modifier(if selected && availability.is_enabled() {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
            ];
            if let CommandAvailability::Disabled { reason } = availability {
                spans.push(Span::styled(
                    format!("  ({reason})"),
                    Style::default().fg(FAINT),
                ));
            }
            Line::from(spans)
        })
        .chain(std::iter::once(Line::from("")))
        .chain(std::iter::once(Line::from(Span::styled(
            "↑/↓ select · Enter run · Esc close",
            Style::default().fg(MUTED),
        ))))
        .collect::<Vec<_>>();
    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().bg(TERMINAL_DEEP))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(LINE))
                    .title(" Commands "),
            ),
        overlay,
    );
}

fn render_session_picker(frame: &mut Frame<'_>, model: &SessionUiModel, area: Rect) {
    let overlay = centered(area, 76, 54);
    frame.render_widget(Clear, overlay);
    let mut lines = model
        .session_catalog
        .iter()
        .take(50)
        .enumerate()
        .flat_map(|(index, session)| {
            let selected = index == model.session_index;
            let marker = if selected { "› " } else { "  " };
            let title = presentation_text(&session.title, 120);
            let workspace = presentation_text(&session.workspace_root, 180);
            [
                Line::from(vec![
                    Span::styled(marker, Style::default().fg(LATTE_BRIGHT)),
                    Span::styled(
                        title,
                        Style::default()
                            .fg(if selected { TEXT } else { TEXT_SOFT })
                            .add_modifier(if selected {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                    ),
                    Span::styled(
                        format!("  {} · {:?}", session.model, session.lifecycle),
                        Style::default().fg(MUTED),
                    ),
                ]),
                Line::from(Span::styled(
                    format!("    {workspace}  ·  {}", session.session_id),
                    Style::default().fg(FAINT),
                )),
            ]
        })
        .collect::<Vec<_>>();
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No saved sessions",
            Style::default().fg(MUTED),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "↑/↓ select · Enter resume · Esc close",
        Style::default().fg(MUTED),
    )));
    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().bg(TERMINAL_DEEP))
            .wrap(Wrap { trim: true })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(LINE))
                    .title(" Sessions "),
            ),
        overlay,
    );
}

fn render_model_picker(frame: &mut Frame<'_>, model: &SessionUiModel, area: Rect) {
    let overlay = centered(area, 72, 68);
    frame.render_widget(Clear, overlay);
    let options = filtered_model_options(model);
    let selected_index = model.model_picker.as_ref().map_or(0, |picker| {
        picker.index.min(options.len().saturating_sub(1))
    });
    let current = selected_provider_model(model);
    let visible_rows = usize::from(overlay.height.saturating_sub(7)).max(1);
    let start = selected_index
        .saturating_add(1)
        .saturating_sub(visible_rows)
        .min(options.len().saturating_sub(visible_rows));
    let mut previous_provider: Option<&str> = None;
    let mut lines = Vec::new();
    for (index, option) in options.iter().enumerate().skip(start).take(visible_rows) {
        if previous_provider != Some(option.provider_name.as_str()) {
            lines.push(Line::from(Span::styled(
                format!(" {}", option.provider_name),
                Style::default()
                    .fg(LATTE_BRIGHT)
                    .add_modifier(Modifier::BOLD),
            )));
            previous_provider = Some(&option.provider_name);
        }
        let selected = index == selected_index;
        let is_current = current.as_ref().is_some_and(|(provider, selected_model)| {
            provider == &option.provider_name && selected_model == &option.model
        });
        lines.push(Line::from(vec![
            Span::styled(
                if selected { "› " } else { "  " },
                Style::default().fg(LATTE_BRIGHT),
            ),
            Span::styled(
                if is_current { "● " } else { "  " },
                Style::default().fg(LATTE_BRIGHT),
            ),
            Span::styled(
                option.name.clone().unwrap_or_else(|| option.model.clone()),
                Style::default()
                    .fg(if selected { TEXT } else { TEXT_SOFT })
                    .add_modifier(if selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(
                option
                    .name
                    .as_ref()
                    .map_or_else(String::new, |_| format!("  {}", option.model)),
                Style::default().fg(MUTED),
            ),
            Span::styled(
                if option.is_default { "  default" } else { "" },
                Style::default().fg(MUTED),
            ),
        ]));
    }
    if options.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No matching provider models",
            Style::default().fg(MUTED),
        )));
    }
    let query = model
        .model_picker
        .as_ref()
        .map_or("", |picker| picker.query.as_str());
    lines.insert(
        0,
        Line::from(vec![
            Span::styled(" Search: ", Style::default().fg(MUTED)),
            Span::styled(query, Style::default().fg(TEXT)),
        ]),
    );
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Type to filter · ↑/↓ select · Enter switch · Esc close",
        Style::default().fg(MUTED),
    )));
    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().bg(TERMINAL_DEEP))
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(LINE))
                    .title(" Select provider / model "),
            ),
        overlay,
    );
}

fn app_rect(area: Rect) -> Rect {
    let width = area.width.min(200);
    Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y,
        width,
        area.height,
    )
}

fn bounded_inset(width: u16, desired: u16) -> u16 {
    desired.min(width.saturating_sub(1) / 2)
}

#[allow(clippy::too_many_lines)]
fn viewport_layout(area: Rect, state: VisualState, model: &SessionUiModel) -> ViewportLayout {
    let tier = ViewportTier::for_width(area.width);
    let show_right_pane = area.width >= 104 && area.height >= 12 && model.right_pane_open;
    let (divider_x, right_pane, center) = if show_right_pane {
        let wide_viewer_tab = model.right_pane_tab == RightPaneTab::Diff
            || (model.right_pane_tab == RightPaneTab::Files && model.viewer_files_in_preview);
        let default_right = if wide_viewer_tab {
            area.width
                .saturating_mul(42)
                .saturating_div(100)
                .clamp(38, 72)
        } else if area.width >= 140 {
            34
        } else {
            32
        };
        let max_right = area.width.saturating_sub(47).max(24);
        let right_width = model
            .right_pane_width
            .unwrap_or(default_right)
            .clamp(24, max_right);
        let left_width = area.width.saturating_sub(right_width.saturating_add(1));
        let div_x = area.x + left_width;
        let center = Rect::new(area.x, area.y, left_width, area.height);
        let right_pane = Rect::new(div_x + 1, area.y, right_width, area.height);
        (Some(div_x), right_pane, center)
    } else {
        (None, Rect::default(), area)
    };
    let center_tier = ViewportTier::for_width(center.width);
    let idle_composition = IdleComposition::for_area(center, center_tier);
    let desired_header_height = match state {
        VisualState::Idle => idle_composition.header_height(),
        VisualState::Active
        | VisualState::Permission
        | VisualState::Reconciliation
        | VisualState::Complete => {
            let has_context_meter = model.selected_session().is_some_and(|session| {
                model
                    .context_usage
                    .as_ref()
                    .is_some_and(|(meter_session, _)| *meter_session == session.session_id)
            });
            if has_context_meter && center_tier != ViewportTier::Narrow && center.height >= 10 {
                3
            } else {
                2
            }
        }
    };
    // Unified rounded composer cockpit: 2+ prompt rows plus integrated inner
    // action bar on standard viewports; compact fallback on tiny screens.
    let mut base_composer_height: u16 = match (state, center_tier) {
        (VisualState::Permission | VisualState::Reconciliation, _) if center.height < 18 => 3,
        (VisualState::Permission | VisualState::Reconciliation, _) => 4,
        (_, ViewportTier::Narrow) => 6,
        _ if center.height >= 16 => 6,
        _ => 5,
    };
    // Single Vertical Ruler: header, transcript, and composer share one inset on active sessions.
    let stage_inset = if state == VisualState::Idle {
        bounded_inset(center.width, center_tier.idle_composer_inset())
    } else {
        bounded_inset(center.width, center_tier.compact_inset())
    };
    let composer_inset = stage_inset;
    let inner_composer_width = center
        .width
        .saturating_sub(composer_inset.saturating_mul(2));
    if composer_notice_active(model, state)
        && inner_composer_width > 0
        && display_width(&composer_meta(model, state).0) > usize::from(inner_composer_width)
    {
        base_composer_height = base_composer_height.saturating_add(1);
    }
    let editor = editor_text(model);
    let editor_width = inner_composer_width.saturating_sub(6).max(1);
    let editor_lines = composer_text_layout(editor.as_str(), editor_width)
        .rows
        .len();
    // Min 2 inner rows are already reserved inside base_composer_height (5); grow beyond 2 up to 5.
    let extra = u16::try_from(editor_lines.saturating_sub(2).min(3)).unwrap_or(3);
    let desired_composer_height = base_composer_height + extra;
    let compact_idle_header = state == VisualState::Idle
        && (center.width < 40
            || center.height
                < desired_header_height
                    .saturating_add(desired_composer_height)
                    .saturating_add(1));
    let desired_header_height = if compact_idle_header {
        match center.height {
            0..=2 => 0,
            3..=5 => 1,
            6..=9 => 2,
            _ => 5,
        }
    } else {
        desired_header_height
    };
    let minimum_composer_height = center.height.min(2);
    let header_height =
        desired_header_height.min(center.height.saturating_sub(minimum_composer_height));
    let reserve_transcript = u16::from(
        center.height
            >= header_height
                .saturating_add(minimum_composer_height)
                .saturating_add(1),
    );
    let composer_height = desired_composer_height.min(
        center
            .height
            .saturating_sub(header_height)
            .saturating_sub(reserve_transcript),
    );
    let transcript_height = center
        .height
        .saturating_sub(header_height)
        .saturating_sub(composer_height);
    let transcript_inset = stage_inset;
    ViewportLayout {
        app: area,
        tier,
        divider_x,
        right_pane,
        center,
        header: Rect::new(center.x, center.y, center.width, header_height),
        transcript: Rect::new(
            center.x,
            center.y + header_height,
            center.width,
            transcript_height,
        ),
        composer: Rect::new(
            center.x,
            center.bottom().saturating_sub(composer_height),
            center.width,
            composer_height,
        ),
        transcript_inset,
        composer_inset,
        idle_composition,
    }
}

fn editor_text(model: &SessionUiModel) -> String {
    editor_text_and_tail(model).0.to_owned()
}

fn editor_text_and_tail(model: &SessionUiModel) -> (&str, usize) {
    if model
        .selected_session()
        .is_some_and(|session| matches!(session.pending, Some(SessionPendingRequest::Input { .. })))
    {
        (&model.input, model.input_tail_offset)
    } else {
        (&model.composer, model.composer_tail_offset)
    }
}

fn wrapped_line_count(text: &str, width: u16) -> usize {
    wrap_text(text, width).len().max(1)
}

fn visual_state(model: &SessionUiModel) -> VisualState {
    let Some(session) = model.selected_session() else {
        return if model.pending_submission.is_some() {
            VisualState::Active
        } else {
            VisualState::Idle
        };
    };
    if session.lifecycle == SessionLifecycle::ReconciliationRequired {
        return VisualState::Reconciliation;
    }
    if session.lifecycle == SessionLifecycle::WaitingPermission
        || matches!(
            session.pending,
            Some(SessionPendingRequest::Permission { .. })
        )
    {
        return VisualState::Permission;
    }
    let latest_turn_completed = session.latest_turn_id.is_some_and(|latest_turn_id| {
        session
            .turns
            .iter()
            .find(|turn| turn.turn_id == latest_turn_id)
            .is_some_and(|turn| turn.status == SessionTurnStatus::Completed)
    });
    let latest_transcript_card_is_completion = session
        .transcript
        .entries
        .iter()
        .rev()
        .find(|entry| entry.kind != TranscriptKind::System)
        .is_some_and(|entry| entry.kind == TranscriptKind::Completion);
    if session.lifecycle == SessionLifecycle::Ready
        && (latest_turn_completed || latest_transcript_card_is_completion)
    {
        return VisualState::Complete;
    }
    VisualState::Active
}

fn active_model_label(model: &SessionUiModel) -> String {
    if let Some(session) = model.selected_session() {
        return presentation_text(&session.binding.model, 64);
    }
    selected_provider_model(model).map_or_else(
        || {
            model.startup.as_ref().map_or_else(
                || MODEL_NOT_CONFIGURED.into(),
                |startup| {
                    if startup.default_model.is_empty() {
                        MODEL_NOT_CONFIGURED.into()
                    } else {
                        presentation_text(&startup.default_model, 64)
                    }
                },
            )
        },
        |(_, selected_model)| presentation_text(&selected_model, 64),
    )
}

fn active_workspace_display(model: &SessionUiModel) -> Option<String> {
    model
        .startup
        .as_ref()
        .map(|startup| presentation_text(&startup.workspace_display, 240))
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let active_id = model.selected_session()?.session_id;
            model
                .session_catalog
                .iter()
                .find(|entry| entry.session_id == active_id)
                .map(|entry| presentation_text(&entry.workspace_root, 240))
                .filter(|value| !value.is_empty())
        })
}

fn status_badge(model: &SessionUiModel, visual_state: VisualState) -> (&'static str, Color) {
    match visual_state {
        VisualState::Idle => ("Ready", LATTE),
        VisualState::Reconciliation => ("Reconciliation required", AMBER),
        VisualState::Permission => ("Waiting for approval", AMBER),
        VisualState::Complete => ("Ready", GREEN),
        VisualState::Active => model
            .selected_session()
            .map_or(("Starting", CYAN), session_status_presentation),
    }
}

fn session_handoff_summary(session: &SessionSnapshot) -> (Vec<String>, Vec<latte_core::Evidence>) {
    let mut files = Vec::new();
    let mut evidence = Vec::new();
    for entry in &session.transcript.entries {
        if entry.kind != TranscriptKind::Completion {
            continue;
        }
        let Some(handoff) = completion_handoff(entry) else {
            continue;
        };
        for path in handoff.files_changed {
            if !files.contains(&path) {
                files.push(path);
            }
        }
        evidence.extend(handoff.evidence);
    }
    (files, evidence)
}

/// Returns the deduplicated list of changed files combining live `latte-lens`
/// Git status with durable session handoff file changes:
/// `(path, status, optional_diff_stat)`.
fn merged_changed_files(
    model: &SessionUiModel,
) -> Vec<(
    String,
    ViewerGitStatus,
    Option<crate::widgets::ViewerDiffStat>,
)> {
    let mut out = Vec::new();
    for change in &model.viewer.git_changes {
        out.push((change.path.clone(), change.status, change.diff_stat));
    }
    if let Some(session) = model.selected_session() {
        let (handoff_files, _) = session_handoff_summary(session);
        for path in handoff_files {
            if !out.iter().any(|(existing, _, _)| existing == &path) {
                out.push((path, ViewerGitStatus::Modified, None));
            }
        }
    }
    out
}

fn right_pane_tabs(model: &SessionUiModel) -> [TabItem<'static>; 3] {
    let diff_count = merged_changed_files(model).len();
    [
        TabItem {
            label: RightPaneTab::Overview.label(),
            badge: None,
            active: model.right_pane_tab == RightPaneTab::Overview,
        },
        TabItem {
            label: RightPaneTab::Files.label(),
            badge: None,
            active: model.right_pane_tab == RightPaneTab::Files,
        },
        TabItem {
            label: RightPaneTab::Diff.label(),
            badge: (diff_count > 0).then_some(diff_count),
            active: model.right_pane_tab == RightPaneTab::Diff,
        },
    ]
}

fn right_pane_tab_hitboxes(model: &SessionUiModel, pane: Rect) -> TabBarHitboxes {
    let mut hitboxes = TabBarHitboxes::default();
    if pane.width == 0 || pane.height == 0 {
        return hitboxes;
    }
    let close_cols: u16 = if pane.width >= 6 { 3 } else { 0 };
    let usable_right = pane.right().saturating_sub(close_cols);
    let tabs = right_pane_tabs(model);
    let total_wide: usize = tabs
        .iter()
        .map(|tab| {
            let badge_w = tab
                .badge
                .filter(|&c| c > 0)
                .map_or(0, |c| 1 + c.to_string().len());
            display_width(tab.label) + badge_w + 3
        })
        .sum();
    let compact = total_wide + 1 > usize::from(usable_right.saturating_sub(pane.x));
    let mut x = pane.x.saturating_add(1);
    for tab in tabs {
        let label = match (tab.badge, compact) {
            (Some(count), true) if count > 0 => format!(" {}{count}", tab.label),
            (Some(count), false) if count > 0 => format!(" {} {count} ", tab.label),
            (_, true | false) => format!(" {} ", tab.label),
        };
        let label_cols = u16::try_from(display_width(&label)).unwrap_or(u16::MAX);
        if x.saturating_add(label_cols) > usable_right {
            break;
        }
        hitboxes.tabs.push(Rect::new(x, pane.y, label_cols, 1));
        x = x.saturating_add(label_cols);
        if !compact {
            x = x.saturating_add(1);
        }
    }
    if close_cols > 0 {
        hitboxes.close_button = Some(Rect::new(usable_right, pane.y, close_cols, 1));
    }
    hitboxes
}

fn overview_changed_files_row_offset(model: &SessionUiModel) -> usize {
    // Keep synchronized with `render_overview_tab`:
    // CONTEXT header + bar + tokens (+ optional compaction/discarded) + rule
    // + WORKSPACE header (+ workspace path) (+ git ref) + model + mode + rule
    // + CHANGES header.
    let active_usage = model.selected_session().and_then(|session| {
        model
            .context_usage
            .as_ref()
            .filter(|(meter_session, _)| *meter_session == session.session_id)
            .map(|(_, usage)| usage)
    });
    let mut rows = 3; // CONTEXT + bar + tokens/idle
    if let Some(usage) = active_usage
        && (usage.proactive_compaction_due || usage.discarded_segments > 0)
    {
        rows += 1;
    }
    rows += 2; // rule + WORKSPACE header
    if active_workspace_display(model).is_some() {
        rows += 1;
    }
    if model.viewer.branch.is_some() {
        rows += 1;
    }
    rows += 4; // model + mode + rule + CHANGES header
    rows
}

#[allow(clippy::too_many_lines)]
fn render_right_pane(
    frame: &mut Frame<'_>,
    model: &SessionUiModel,
    _visual_state: VisualState,
    layout: ViewportLayout,
) {
    let area = layout.right_pane;
    if area.width < 8 || area.height < 4 {
        return;
    }
    frame.render_widget(
        Block::default().style(Style::default().bg(TERMINAL_DEEP)),
        area,
    );
    let tabs = right_pane_tabs(model);
    let _ = render_tab_bar(
        frame,
        Rect::new(area.x, area.y, area.width, 1),
        &tabs,
        true,
        TERMINAL_DEEP,
    );
    frame.render_widget(
        Paragraph::new("─".repeat(usize::from(area.width)))
            .style(Style::default().fg(LINE_SOFT).bg(TERMINAL_DEEP)),
        Rect::new(area.x, area.y + 1, area.width, 1),
    );
    let body = Rect::new(
        area.x,
        area.y + 2,
        area.width,
        area.height.saturating_sub(2),
    );
    match model.right_pane_tab {
        RightPaneTab::Overview => render_overview_tab(frame, model, body),
        RightPaneTab::Files => render_files_tab(frame, model, body),
        RightPaneTab::Diff => render_diff_tab(frame, model, body),
    }
}

#[allow(clippy::too_many_lines)]
fn render_overview_tab(frame: &mut Frame<'_>, model: &SessionUiModel, area: Rect) {
    if area.width < 4 || area.height == 0 {
        return;
    }
    let inner = usize::from(area.width.saturating_sub(2));
    let active_usage = model.selected_session().and_then(|session| {
        model
            .context_usage
            .as_ref()
            .filter(|(meter_session, _)| *meter_session == session.session_id)
            .map(|(_, usage)| usage)
    });
    let changed_files = merged_changed_files(model);
    let evidence_list = model
        .selected_session()
        .map_or_else(Vec::new, |session| session_handoff_summary(session).1);

    let mut lines = Vec::new();
    lines.push(Line::from(Span::styled(
        " CONTEXT",
        Style::default()
            .fg(MUTED)
            .bg(TERMINAL_DEEP)
            .add_modifier(Modifier::BOLD),
    )));
    let bar_width = inner.saturating_sub(6).max(6);
    if let Some(usage) = active_usage {
        let budget = usage.request_budget_bytes.max(1);
        let percent = usage.used_bytes.saturating_mul(100).min(100 * budget) / budget;
        let filled = (percent.saturating_mul(bar_width) / 100).min(bar_width);
        let fill_color = if usage.proactive_compaction_due || percent >= 80 {
            AMBER
        } else {
            LATTE
        };
        lines.push(Line::from(vec![
            Span::styled(" ", Style::default().bg(TERMINAL_DEEP)),
            Span::styled(
                "█".repeat(filled),
                Style::default().fg(fill_color).bg(TERMINAL_DEEP),
            ),
            Span::styled(
                "░".repeat(bar_width.saturating_sub(filled)),
                Style::default().fg(LINE_SOFT).bg(TERMINAL_DEEP),
            ),
            Span::styled(
                format!(" {percent:>3}%"),
                Style::default()
                    .fg(TEXT)
                    .bg(TERMINAL_DEEP)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        lines.push(Line::from(Span::styled(
            format!(
                " {}",
                clip_to_width(
                    &format!(
                        "~{}/{} tokens",
                        usage.estimated_used_tokens, usage.estimated_budget_tokens
                    ),
                    inner,
                )
            ),
            Style::default().fg(MUTED).bg(TERMINAL_DEEP),
        )));
        if usage.proactive_compaction_due {
            lines.push(Line::from(Span::styled(
                " ! compaction due",
                Style::default()
                    .fg(AMBER)
                    .bg(TERMINAL_DEEP)
                    .add_modifier(Modifier::BOLD),
            )));
        } else if usage.discarded_segments > 0 {
            lines.push(Line::from(Span::styled(
                format!(" · {} older omitted", usage.discarded_segments),
                Style::default().fg(AMBER).bg(TERMINAL_DEEP),
            )));
        }
    } else {
        lines.push(Line::from(vec![
            Span::styled(" ", Style::default().bg(TERMINAL_DEEP)),
            Span::styled(
                "░".repeat(bar_width),
                Style::default().fg(LINE_SOFT).bg(TERMINAL_DEEP),
            ),
            Span::styled("  --%", Style::default().fg(FAINT).bg(TERMINAL_DEEP)),
        ]));
        lines.push(Line::from(Span::styled(
            " Idle · no active usage",
            Style::default().fg(FAINT).bg(TERMINAL_DEEP),
        )));
    }

    lines.push(Line::from(Span::styled(
        format!(" {}", "─".repeat(inner)),
        Style::default().fg(LINE_SOFT).bg(TERMINAL_DEEP),
    )));
    lines.push(Line::from(Span::styled(
        " WORKSPACE",
        Style::default()
            .fg(MUTED)
            .bg(TERMINAL_DEEP)
            .add_modifier(Modifier::BOLD),
    )));
    if let Some(workspace) = active_workspace_display(model) {
        lines.push(Line::from(Span::styled(
            format!(" {}", clip_path_left(&workspace, inner)),
            Style::default().fg(CYAN).bg(TERMINAL_DEEP),
        )));
    }
    if let Some(head_ref) = model.viewer.branch.as_deref() {
        lines.push(Line::from(Span::styled(
            format!(
                " git:   {}",
                clip_to_width(head_ref, inner.saturating_sub(7))
            ),
            Style::default().fg(LATTE_BRIGHT).bg(TERMINAL_DEEP),
        )));
    }
    lines.push(Line::from(Span::styled(
        format!(
            " model: {}",
            clip_to_width(&active_model_label(model), inner.saturating_sub(7))
        ),
        Style::default().fg(TEXT_SOFT).bg(TERMINAL_DEEP),
    )));
    lines.push(Line::from(Span::styled(
        format!(" mode:  {}", model.permission_mode.label()),
        Style::default().fg(AMBER).bg(TERMINAL_DEEP),
    )));

    lines.push(Line::from(Span::styled(
        format!(" {}", "─".repeat(inner)),
        Style::default().fg(LINE_SOFT).bg(TERMINAL_DEEP),
    )));
    let changes_count = changed_files.len().to_string();
    let chg_pad = " ".repeat(inner.saturating_sub(7 + changes_count.len()));
    lines.push(Line::from(vec![
        Span::styled(
            " CHANGES",
            Style::default()
                .fg(MUTED)
                .bg(TERMINAL_DEEP)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(chg_pad, Style::default().bg(TERMINAL_DEEP)),
        Span::styled(
            changes_count,
            Style::default()
                .fg(if changed_files.is_empty() {
                    FAINT
                } else {
                    GREEN
                })
                .bg(TERMINAL_DEEP),
        ),
    ]));

    let reserve_footer = usize::from(area.height >= 10);
    let max_body_rows = usize::from(area.height).saturating_sub(reserve_footer);
    if changed_files.is_empty() && evidence_list.is_empty() {
        lines.push(Line::from(Span::styled(
            " Clean working tree",
            Style::default().fg(FAINT).bg(TERMINAL_DEEP),
        )));
    } else {
        for (path, status, diff_stat) in &changed_files {
            if lines.len() >= max_body_rows {
                break;
            }
            let stat = diff_stat
                .map(crate::widgets::ViewerDiffStat::format_badge)
                .unwrap_or_default();
            let path_budget = inner.saturating_sub(3 + stat.len());
            let mut row_spans = vec![
                Span::styled(
                    format!(" {} ", status.badge()),
                    Style::default().fg(status.color()).bg(TERMINAL_DEEP),
                ),
                Span::styled(
                    clip_path_left(path, path_budget),
                    Style::default().fg(TEXT_SOFT).bg(TERMINAL_DEEP),
                ),
            ];
            if !stat.is_empty() {
                row_spans.push(Span::styled(
                    stat,
                    Style::default().fg(MUTED).bg(TERMINAL_DEEP),
                ));
            }
            lines.push(Line::from(row_spans));
        }
        for ev in &evidence_list {
            if lines.len() >= max_body_rows {
                break;
            }
            let (sym, color) = match ev.status {
                latte_core::VerificationStatus::Passed => ("✓", GREEN),
                latte_core::VerificationStatus::Failed => ("×", RED),
                latte_core::VerificationStatus::NotRun => ("·", AMBER),
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!(" {sym} "),
                    Style::default().fg(color).bg(TERMINAL_DEEP),
                ),
                Span::styled(
                    clip_to_width(&format_verification_evidence(ev), inner.saturating_sub(2)),
                    Style::default().fg(MUTED).bg(TERMINAL_DEEP),
                ),
            ]));
        }
    }

    if reserve_footer > 0 {
        while lines.len() < max_body_rows {
            lines.push(Line::from(Span::styled(
                "",
                Style::default().bg(TERMINAL_DEEP),
            )));
        }
        lines.push(Line::from(Span::styled(
            format!(" {}", clip_to_width("F6 tabs · Ctrl+←/→ · F3 hide", inner)),
            Style::default().fg(FAINT).bg(TERMINAL_DEEP),
        )));
    }
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(TERMINAL_DEEP)),
        area,
    );
}

#[allow(clippy::too_many_lines)]
fn render_files_tab(frame: &mut Frame<'_>, model: &SessionUiModel, area: Rect) {
    if area.width < 4 || area.height == 0 {
        return;
    }
    let inner = usize::from(area.width.saturating_sub(2));
    if model.viewer_files_in_preview {
        let selected_label = model
            .viewer
            .active_preview
            .as_ref()
            .map(|p| p.path.as_str())
            .or(model.viewer_selected_file.as_deref())
            .unwrap_or("preview");
        let back_chip = " ← Files ";
        let diff_chip = " Diff ";
        let path_budget =
            inner.saturating_sub(display_width(back_chip) + display_width(diff_chip) + 2);
        let clipped_path = clip_path_left(selected_label, path_budget);
        let pad = " ".repeat(path_budget.saturating_sub(display_width(&clipped_path)));
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    back_chip,
                    Style::default().fg(LATTE_BRIGHT).bg(TERMINAL_DEEP),
                ),
                Span::styled(" ", Style::default().bg(TERMINAL_DEEP)),
                Span::styled(
                    clipped_path,
                    Style::default()
                        .fg(TEXT)
                        .bg(TERMINAL_DEEP)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(pad, Style::default().bg(TERMINAL_DEEP)),
                Span::styled(diff_chip, Style::default().fg(MUTED).bg(SURFACE)),
            ]))
            .style(Style::default().bg(TERMINAL_DEEP)),
            Rect::new(area.x, area.y, area.width, 1),
        );
        if area.height <= 1 {
            return;
        }
        let reserve_footer = u16::from(area.height >= 4);
        let well_area = Rect::new(
            area.x,
            area.y + 1,
            area.width,
            area.height.saturating_sub(1 + reserve_footer),
        );
        if let Some(preview) = model.viewer.active_preview.as_ref() {
            render_code_well(
                frame,
                well_area,
                preview,
                model.viewer_v_scroll,
                model.viewer_h_scroll,
            );
        } else if let Some(error) = model.viewer.preview_error.as_deref() {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    format!(" ! {}", clip_to_width(error, inner.saturating_sub(2))),
                    Style::default().fg(RED).bg(palette::WELL),
                )))
                .style(Style::default().bg(palette::WELL)),
                well_area,
            );
        } else {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    " Loading preview…",
                    Style::default().fg(MUTED).bg(palette::WELL),
                )))
                .style(Style::default().bg(palette::WELL)),
                well_area,
            );
        }
        if reserve_footer > 0 {
            let pan_hint = if model.viewer_h_scroll > 0 {
                format!(
                    "col +{} · Alt+←/→ pan · Alt+↑/↓ scroll",
                    model.viewer_h_scroll
                )
            } else {
                "Alt+← back · Alt+→ pan · Alt+↑/↓ scroll".into()
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    format!(" {}", clip_to_width(&pan_hint, inner)),
                    Style::default().fg(FAINT).bg(TERMINAL_DEEP),
                ))),
                Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1),
            );
        }
        return;
    }

    let reserve_footer = usize::from(area.height >= 6);
    let body_rows = usize::from(area.height).saturating_sub(reserve_footer);
    let mut lines = Vec::new();
    if let Some(error) = model.viewer.error.as_deref() {
        lines.push(Line::from(Span::styled(
            format!(" ! {}", clip_to_width(error, inner.saturating_sub(2))),
            Style::default().fg(RED).bg(TERMINAL_DEEP),
        )));
    } else if model.viewer.tree.is_empty() {
        let msg = if model.viewer.initialized {
            " Workspace is empty"
        } else {
            " Loading workspace files…"
        };
        lines.push(Line::from(Span::styled(
            msg,
            Style::default().fg(FAINT).bg(TERMINAL_DEEP),
        )));
    } else {
        let total = model.viewer.tree.len();
        let selected = model.viewer_tree_index.min(total.saturating_sub(1));
        let start = if selected >= usize::from(model.viewer_v_scroll) + body_rows {
            selected.saturating_sub(body_rows.saturating_sub(1))
        } else {
            usize::from(model.viewer_v_scroll).min(selected)
        };
        for (idx, entry) in model
            .viewer
            .tree
            .iter()
            .enumerate()
            .skip(start)
            .take(body_rows)
        {
            let is_selected = idx == selected;
            let row_bg = if is_selected {
                palette::HOVER
            } else {
                TERMINAL_DEEP
            };
            let indent = "  ".repeat(entry.depth.min(6));
            let icon = if entry.is_dir {
                if entry.is_expanded { "▾ " } else { "▸ " }
            } else {
                "  "
            };
            let badge_cols = usize::from(entry.status.is_some()) * 2;
            let name_budget = inner.saturating_sub(indent.len() + 2 + badge_cols).max(4);
            let name = clip_to_width(&entry.name, name_budget);
            let used = indent.len() + 2 + display_width(&name) + badge_cols;
            let pad = " ".repeat(inner.saturating_sub(used));
            let mut spans = vec![
                Span::styled(
                    format!(" {indent}{icon}"),
                    Style::default().fg(MUTED).bg(row_bg),
                ),
                Span::styled(
                    name,
                    Style::default()
                        .fg(if is_selected {
                            TEXT
                        } else if entry.is_dir {
                            LATTE_BRIGHT
                        } else {
                            TEXT_SOFT
                        })
                        .bg(row_bg),
                ),
                Span::styled(pad, Style::default().bg(row_bg)),
            ];
            if let Some(status) = entry.status {
                spans.push(Span::styled(
                    format!("{} ", status.badge()),
                    Style::default().fg(status.color()).bg(row_bg),
                ));
            }
            lines.push(Line::from(spans));
        }
    }
    if reserve_footer > 0 {
        while lines.len() < body_rows {
            lines.push(Line::from(Span::styled(
                "",
                Style::default().bg(TERMINAL_DEEP),
            )));
        }
        lines.push(Line::from(Span::styled(
            format!(
                " {}",
                clip_to_width("Alt+↑/↓ select · Alt+Enter open", inner)
            ),
            Style::default().fg(FAINT).bg(TERMINAL_DEEP),
        )));
    }
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(TERMINAL_DEEP)),
        area,
    );
}

#[allow(clippy::too_many_lines)]
fn render_diff_tab(frame: &mut Frame<'_>, model: &SessionUiModel, area: Rect) {
    if area.width < 4 || area.height == 0 {
        return;
    }
    let inner = usize::from(area.width.saturating_sub(2));
    let changed = merged_changed_files(model);
    if changed.is_empty() && model.viewer.active_diff.is_none() {
        let msg = if model.viewer.initialized && !model.viewer.is_git_repo {
            " Not a Git repository · no recorded changes"
        } else {
            " Working tree clean · no diffs to inspect"
        };
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled("", Style::default().bg(TERMINAL_DEEP))),
                Line::from(Span::styled(
                    clip_to_width(msg, inner + 1),
                    Style::default().fg(FAINT).bg(TERMINAL_DEEP),
                )),
            ])
            .style(Style::default().bg(TERMINAL_DEEP)),
            area,
        );
        return;
    }

    let selector_rows = u16::try_from(changed.len().min(4)).unwrap_or(4);
    let show_selector = selector_rows > 0 && area.height >= selector_rows + 3;
    let selected = model.viewer_diff_index.min(changed.len().saturating_sub(1));
    let mut y = area.y;
    if show_selector {
        let mut selector_lines = Vec::new();
        let window_start =
            diff_selector_window_start(selected, changed.len(), usize::from(selector_rows));
        for (idx, (path, status, diff_stat)) in changed
            .iter()
            .enumerate()
            .skip(window_start)
            .take(usize::from(selector_rows))
        {
            let is_selected = idx == selected;
            let row_bg = if is_selected {
                palette::HOVER
            } else {
                TERMINAL_DEEP
            };
            let stat = diff_stat
                .map(crate::widgets::ViewerDiffStat::format_badge)
                .unwrap_or_default();
            let path_budget = inner.saturating_sub(3 + stat.len());
            let clipped = clip_path_left(path, path_budget);
            let pad = " ".repeat(inner.saturating_sub(3 + display_width(&clipped) + stat.len()));
            let mut spans = vec![
                Span::styled(
                    format!(" {} ", status.badge()),
                    Style::default().fg(status.color()).bg(row_bg),
                ),
                Span::styled(
                    clipped,
                    Style::default()
                        .fg(if is_selected { TEXT } else { TEXT_SOFT })
                        .bg(row_bg),
                ),
                Span::styled(pad, Style::default().bg(row_bg)),
            ];
            if !stat.is_empty() {
                spans.push(Span::styled(stat, Style::default().fg(MUTED).bg(row_bg)));
            }
            selector_lines.push(Line::from(spans));
        }
        frame.render_widget(
            Paragraph::new(selector_lines).style(Style::default().bg(TERMINAL_DEEP)),
            Rect::new(area.x, y, area.width, selector_rows),
        );
        y += selector_rows;
        frame.render_widget(
            Paragraph::new("─".repeat(usize::from(area.width)))
                .style(Style::default().fg(LINE_SOFT).bg(TERMINAL_DEEP)),
            Rect::new(area.x, y, area.width, 1),
        );
        y += 1;
    }

    let remaining = area.bottom().saturating_sub(y);
    if remaining == 0 {
        return;
    }
    let reserve_footer = u16::from(remaining >= 3);
    let well_area = Rect::new(
        area.x,
        y,
        area.width,
        remaining.saturating_sub(reserve_footer),
    );
    if let Some(diff) = model.viewer.active_diff.as_ref() {
        render_diff_well(
            frame,
            well_area,
            diff,
            model.viewer_v_scroll,
            model.viewer_h_scroll,
        );
    } else if let Some(error) = model.viewer.diff_error.as_deref() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" ! {}", clip_to_width(error, inner.saturating_sub(2))),
                Style::default().fg(RED).bg(palette::WELL),
            )))
            .style(Style::default().bg(palette::WELL)),
            well_area,
        );
    } else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " Loading diff…",
                Style::default().fg(MUTED).bg(palette::WELL),
            )))
            .style(Style::default().bg(palette::WELL)),
            well_area,
        );
    }
    if reserve_footer > 0 {
        let pos_prefix = if changed.len() > usize::from(selector_rows) || !show_selector {
            let active_name = changed
                .get(selected)
                .map_or("", |(path, _, _)| path.as_str());
            format!(
                "{}/{} {} · ",
                selected + 1,
                changed.len().max(1),
                clip_path_left(active_name, 16)
            )
        } else {
            String::new()
        };
        let pan_hint = if model.viewer_h_scroll > 0 {
            format!(
                "{pos_prefix}col +{} · Alt+←/→ pan · Alt+↑/↓ file",
                model.viewer_h_scroll
            )
        } else {
            format!("{pos_prefix}Alt+↑/↓ file · Alt+←/→ pan · Ctrl+←/→ size")
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {}", clip_to_width(&pan_hint, inner)),
                Style::default().fg(FAINT).bg(TERMINAL_DEEP),
            ))),
            Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1),
        );
    }
}

#[allow(clippy::too_many_lines)]
fn render_header(
    frame: &mut Frame<'_>,
    model: &SessionUiModel,
    visual_state: VisualState,
    layout: ViewportLayout,
) {
    if layout.header.height == 0 {
        return;
    }
    if visual_state == VisualState::Idle {
        render_welcome_header(frame, model, layout);
        return;
    }
    let inset = layout.transcript_inset;
    let width = layout.center.width.saturating_sub(inset * 2);
    let x = layout.center.x + inset;
    let Some(session) = model.selected_session() else {
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("●", Style::default().fg(CYAN)),
                Span::styled(
                    "  Latte Code  ·  Starting",
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                ),
            ])),
            Rect::new(x, layout.header.y, width, 1),
        );
        if layout.header.height >= 2 {
            render_rule(
                frame,
                Rect::new(x, layout.header.bottom().saturating_sub(1), width, 1),
                LINE_SOFT,
            );
        }
        return;
    };
    let (status, color) = status_badge(model, visual_state);
    let mut header_title = format!("  Latte Code  ·  {status}");
    let mut title_width = 1 + display_width(&header_title);
    let mut right_label: Option<(String, Color)> = None;
    if !model.right_pane_open && layout.app.width >= 104 && usize::from(width) >= title_width + 16 {
        right_label = Some(("F3 Panel".into(), MUTED));
    } else if let (Some(repo), repo_w) = repository_header(model, width) {
        if usize::from(width) < title_width + usize::from(repo_w) + 1 {
            header_title = format!(" Latte Code · {status}");
            title_width = 1 + display_width(&header_title);
        }
        let max_repo = usize::from(width).saturating_sub(title_width + 1);
        if max_repo >= 8 {
            right_label = Some((
                clip_path_left(&repo, usize::from(repo_w).min(max_repo)),
                CYAN,
            ));
        } else {
            right_label = Some((clip_path_left(&repo, usize::from(repo_w)), CYAN));
        }
    }
    let right_width = right_label.as_ref().map_or(0, |(label, _)| {
        u16::try_from(display_width(label)).unwrap_or(0)
    });
    let header_width = if right_width == 0 {
        width
    } else {
        width.saturating_sub(right_width.saturating_add(1))
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("●", Style::default().fg(color)),
            Span::styled(
                header_title,
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
        ])),
        Rect::new(x, layout.header.y, header_width, 1),
    );
    if let Some((label, label_color)) = right_label {
        frame.render_widget(
            Paragraph::new(label).style(Style::default().fg(label_color)),
            Rect::new(
                x + width.saturating_sub(right_width),
                layout.header.y,
                right_width,
                1,
            ),
        );
    }
    if layout.header.height >= 3 {
        render_context_meter(
            frame,
            model,
            session.session_id,
            x,
            layout.header.y + 1,
            width,
        );
    }
    if layout.header.height >= 2 {
        render_rule(
            frame,
            Rect::new(x, layout.header.bottom().saturating_sub(1), width, 1),
            LINE_SOFT,
        );
    }
}

/// Resolves the right-aligned workspace label shown on an active-session
/// header: the display string and its measured width (zero when the header
/// is too narrow to reserve space). The label is presentation-only.
fn repository_header(model: &SessionUiModel, width: u16) -> (Option<String>, u16) {
    let Some(startup) = model.startup.as_ref() else {
        return (None, 0);
    };
    if width < 56 {
        return (None, 0);
    }
    let repository = presentation_text(
        &startup.workspace_display,
        usize::from(width).saturating_mul(4),
    );
    if repository.is_empty() {
        return (None, 0);
    }
    let repository_width = u16::try_from(display_width(&repository))
        .unwrap_or(width / 2)
        .min(width / 2);
    (Some(repository), repository_width)
}

/// Renders the read-only context-usage meter on the header's second line for
/// an open session: exact-bytes fill percentage, estimated token usage, and
/// the near-compaction / discarded-history hints. The projection is
/// display-only (never an authority), and renders nothing when no fetch has
/// landed for THIS session yet.
fn render_context_meter(
    frame: &mut Frame<'_>,
    model: &SessionUiModel,
    session_id: SessionId,
    x: u16,
    y: u16,
    width: u16,
) {
    let Some((meter_session, usage)) = model
        .context_usage
        .as_ref()
        .filter(|(meter_session, _)| *meter_session == session_id)
    else {
        return;
    };
    let _ = meter_session;
    let budget = usage.request_budget_bytes.max(1);
    let percent = usage.used_bytes.saturating_mul(100).min(100 * budget) / budget;
    let mut line = vec![Span::styled(
        format!("Context {percent}%"),
        Style::default().fg(MUTED),
    )];
    line.push(Span::styled(
        format!(
            "  ~{}/{} tokens",
            usage.estimated_used_tokens, usage.estimated_budget_tokens
        ),
        Style::default().fg(FAINT),
    ));
    if usage.discarded_segments > 0 {
        line.push(Span::styled(
            format!("  · {} older segment(s) omitted", usage.discarded_segments),
            Style::default().fg(AMBER),
        ));
    }
    if usage.proactive_compaction_due {
        line.push(Span::styled(
            "  · compaction due",
            Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
        ));
    }
    let paragraph = Paragraph::new(Line::from(line));
    frame.render_widget(paragraph, Rect::new(x, y, width, 1));
}

#[allow(clippy::too_many_lines)]
fn render_welcome_header(frame: &mut Frame<'_>, model: &SessionUiModel, layout: ViewportLayout) {
    if layout.header.height < layout.idle_composition.header_height() || layout.center.width < 40 {
        render_constrained_welcome_header(frame, model, layout);
        return;
    }
    let center_tier = ViewportTier::for_width(layout.center.width);
    let inset = bounded_inset(layout.center.width, center_tier.idle_inset());
    let x = layout.center.x + inset;
    let cup_top = match layout.idle_composition {
        IdleComposition::Expanded => layout.header.y + 5,
        IdleComposition::Wide => layout.header.y + 3,
        IdleComposition::Stacked | IdleComposition::Compact => layout.header.y + 1,
    };
    // Match the prototype's very-narrow treatment below the established
    // 72-column layout: the mark becomes slightly smaller and drops its third
    // steam line while the product and environment remain visible.
    let cup: &[&str] = if layout.center.width < 60 {
        &[" ╱ ╱", "╭───╮", "│   ├╮", "╰───╯╯"]
    } else {
        &[" ╱ ╱ ╱", "╭────╮", "│    ├╮", "╰────╯╯"]
    };
    let cup_width = cup
        .iter()
        .map(|row| display_width(row))
        .max()
        .and_then(|width| u16::try_from(width).ok())
        .unwrap_or(12);
    for (offset, row) in cup.iter().enumerate() {
        frame.render_widget(
            Paragraph::new(Span::styled(*row, Style::default().fg(LATTE))),
            Rect::new(
                x,
                cup_top + u16::try_from(offset).unwrap_or_default(),
                cup_width,
                1,
            ),
        );
    }
    let (text_x, title_y) = match layout.idle_composition {
        IdleComposition::Expanded | IdleComposition::Wide | IdleComposition::Stacked => {
            (x + cup_width + 3, cup_top + 1)
        }
        IdleComposition::Compact => (x + cup_width + 2, cup_top + 1),
    };
    let brand_right = if matches!(
        layout.idle_composition,
        IdleComposition::Expanded | IdleComposition::Wide
    ) {
        layout.center.x + layout.center.width.saturating_mul(52) / 100
    } else {
        layout.center.right().saturating_sub(inset)
    };
    let available = brand_right.saturating_sub(text_x);
    if available >= 16 {
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    "Latte Code",
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("  v{}", env!("CARGO_PKG_VERSION")),
                    Style::default().fg(MUTED),
                ),
            ])),
            Rect::new(text_x, title_y, available, 1),
        );
    }
    if let Some(startup) = model.startup.as_ref() {
        let card = match layout.idle_composition {
            IdleComposition::Expanded | IdleComposition::Wide => {
                let width = layout.center.width.saturating_mul(42) / 100;
                Rect::new(
                    layout.center.right().saturating_sub(inset + width),
                    layout.header.y
                        + if layout.idle_composition == IdleComposition::Expanded {
                            4
                        } else {
                            2
                        },
                    width,
                    7,
                )
            }
            IdleComposition::Stacked => Rect::new(
                x,
                layout.header.y + 7,
                layout.center.width.saturating_sub(inset * 2),
                7,
            ),
            IdleComposition::Compact => Rect::new(
                x,
                layout.header.y + 5,
                layout.center.width.saturating_sub(inset * 2),
                5,
            ),
        };
        render_environment_card(frame, model, startup, card);
    }
    render_rule(
        frame,
        Rect::new(
            x,
            layout.header.bottom().saturating_sub(1),
            layout.center.width.saturating_sub(inset * 2),
            1,
        ),
        LINE_SOFT,
    );
}

fn render_constrained_welcome_header(
    frame: &mut Frame<'_>,
    model: &SessionUiModel,
    layout: ViewportLayout,
) {
    if layout.header.height == 0 {
        return;
    }
    let center_tier = ViewportTier::for_width(layout.center.width);
    let inset = bounded_inset(layout.center.width, center_tier.idle_inset());
    let x = layout.center.x + inset;
    let width = layout.center.width.saturating_sub(inset * 2);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("● ", Style::default().fg(LATTE)),
            Span::styled(
                format!("Latte Code  v{}", env!("CARGO_PKG_VERSION")),
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
        ])),
        Rect::new(x, layout.header.y, width, 1),
    );
    let data_rows = layout.header.height.saturating_sub(2);
    if let Some(startup) = model.startup.as_ref() {
        let model_name = selected_provider_model(model).map_or_else(
            || {
                if startup.default_model.is_empty() {
                    MODEL_NOT_CONFIGURED.into()
                } else {
                    presentation_text(&startup.default_model, 96)
                }
            },
            |(_, selected_model)| presentation_text(&selected_model, 96),
        );
        let dir_budget = usize::from(width.saturating_sub(11));
        let workspace = clip_path_left(
            &presentation_text(&startup.workspace_display, 240),
            dir_budget,
        );
        let permission = startup.permission_mode.card_label();
        let rows = match data_rows {
            0 => Vec::new(),
            1 => vec![("directory:", workspace, CYAN)],
            2 => vec![
                ("model:", model_name, TEXT),
                ("directory:", workspace, CYAN),
            ],
            _ => vec![
                ("model:", model_name, TEXT),
                ("directory:", workspace, CYAN),
                ("permissions:", permission.into(), AMBER),
            ],
        };
        for (offset, (label, value, color)) in rows.into_iter().enumerate() {
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(format!("{label} "), Style::default().fg(MUTED)),
                    Span::styled(value, Style::default().fg(color)),
                ])),
                Rect::new(
                    x,
                    layout.header.y + 1 + u16::try_from(offset).unwrap_or_default(),
                    width,
                    1,
                ),
            );
        }
    }
    if layout.header.height >= 2 {
        render_rule(
            frame,
            Rect::new(x, layout.header.bottom().saturating_sub(1), width, 1),
            LINE_SOFT,
        );
    }
}

fn render_environment_card(
    frame: &mut Frame<'_>,
    ui: &SessionUiModel,
    startup: &SessionStartupPresentation,
    area: Rect,
) {
    let model = selected_provider_model(ui).map_or_else(
        || {
            if startup.default_model.is_empty() {
                MODEL_NOT_CONFIGURED.into()
            } else {
                presentation_text(&startup.default_model, 96)
            }
        },
        |(_, selected_model)| presentation_text(&selected_model, 96),
    );
    let value_budget = usize::from(area.width.saturating_sub(17));
    let workspace = clip_path_left(
        &presentation_text(&startup.workspace_display, 240),
        value_budget,
    );
    let pad = area.height >= 7;
    let mut lines = Vec::with_capacity(4);
    if pad {
        lines.push(Line::from(""));
    }
    for (label, value, color) in [
        ("model:", model.as_str(), TEXT),
        ("directory:", workspace.as_str(), TEXT),
        ("permissions:", startup.permission_mode.card_label(), AMBER),
    ] {
        lines.push(Line::from(vec![
            Span::styled(format!(" {label:<13}"), Style::default().fg(MUTED)),
            Span::styled(value.to_owned(), Style::default().fg(color)),
        ]));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().bg(TERMINAL_DEEP))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(LINE))
                    .style(Style::default().bg(TERMINAL_DEEP)),
            ),
        area,
    );
}

fn render_welcome(frame: &mut Frame<'_>, model: &SessionUiModel, layout: ViewportLayout) {
    if layout.transcript.height == 0 {
        return;
    }
    let center_tier = ViewportTier::for_width(layout.center.width);
    let inset = bounded_inset(layout.center.width, center_tier.idle_inset());
    let width = layout.center.width.saturating_sub(inset * 2);
    let x = layout.center.x + inset;
    let top_padding = match layout.idle_composition {
        IdleComposition::Expanded => 4,
        IdleComposition::Wide => 3,
        IdleComposition::Stacked => 2,
        IdleComposition::Compact => 1,
    };
    let mut y = layout.transcript.y + top_padding;
    if let Some(error) = model.submission_error.as_deref() {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(vec![
                    Span::styled("! ", Style::default().fg(RED).add_modifier(Modifier::BOLD)),
                    Span::styled(error.to_owned(), Style::default().fg(RED)),
                ]),
                Line::from(Span::styled(
                    "Your prompt has been restored in the composer.",
                    Style::default().fg(TEXT_SOFT),
                )),
            ]),
            Rect::new(x, y, width, 2),
        );
        y += 3;
    }
    let tip = Line::from(vec![
        Span::styled(
            "Tip: ",
            Style::default()
                .fg(LATTE_BRIGHT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "Describe an outcome. Latte Code will inspect, edit, and verify the repository.",
            Style::default().fg(TEXT_SOFT),
        ),
    ]);
    let tip_text =
        "Tip: Describe an outcome. Latte Code will inspect, edit, and verify the repository.";
    let tip_height = u16::try_from(wrapped_line_count(tip_text, width))
        .unwrap_or(2)
        .max(1);
    frame.render_widget(
        Paragraph::new(tip)
            .style(Style::default().bg(TERMINAL))
            .wrap(Wrap { trim: false }),
        Rect::new(x, y, width, tip_height),
    );
    if model.connection != ConnectionState::Connected {
        let single_line = format!(
            "{} · actions disabled until the transcript can be refreshed",
            connection_label(model.connection)
        );
        if display_width(&single_line) <= usize::from(width) {
            let status_y = layout.transcript.bottom().saturating_sub(1);
            frame.render_widget(
                Paragraph::new(single_line).style(Style::default().fg(AMBER)),
                Rect::new(x, status_y, width, 1),
            );
        } else {
            let status_height = 2_u16.min(layout.transcript.height);
            let status_y = layout.transcript.bottom().saturating_sub(status_height);
            frame.render_widget(
                Paragraph::new(vec![
                    Line::from(connection_label(model.connection)),
                    Line::from("actions disabled until the transcript can be refreshed"),
                ])
                .style(Style::default().fg(AMBER))
                .wrap(Wrap { trim: false }),
                Rect::new(x, status_y, width, status_height),
            );
        }
    }
}

#[allow(clippy::too_many_lines)]
fn render_transcript(
    frame: &mut Frame<'_>,
    model: &SessionUiModel,
    visual_state: VisualState,
    layout: ViewportLayout,
) {
    let inset = layout.transcript_inset;
    let area = Rect::new(
        layout.center.x + inset,
        layout.transcript.y,
        layout.center.width.saturating_sub(inset * 2),
        layout.transcript.height,
    );
    let mut lines = Vec::new();
    let mut action_index = 0_usize;
    if area.height >= 6 {
        lines.push(Line::from(""));
        lines.push(Line::from(""));
    }
    if let Some(pending) = model.pending_submission.as_ref() {
        render_message_lines(
            &mut lines,
            TranscriptKind::User,
            &pending.prompt,
            None,
            area.width,
        );
    }
    if let Some(session) = model.selected_session() {
        if session.transcript.has_more {
            lines.push(Line::from(Span::styled(
                "[… earlier transcript cards are omitted from this bounded current view]",
                Style::default().fg(FAINT),
            )));
            lines.push(Line::from(""));
        }
        let groups = project_transcript(session);
        let multi_turn = groups
            .iter()
            .filter(|group| group.turn_id.is_some())
            .count()
            > 1;
        for group in groups {
            let phase_color = group
                .turn_id
                .and_then(|turn_id| session.turns.iter().find(|turn| turn.turn_id == turn_id))
                .map_or(TEXT_SOFT, turn_outcome_color);
            let last_action_index = group
                .items
                .iter()
                .rposition(|item| matches!(item, PresentationItem::Action { .. }));
            let mut heading_rendered = group.turn_id.is_none();
            let fold_clusters = !model.tools_expanded && model.focus != SessionFocus::Navigation;
            let items = group.items;
            let mut item_index = 0usize;
            let mut prev_was_tool = false;
            let mut prev_was_prose = false;
            while item_index < items.len() {
                if !heading_rendered
                    && !matches!(
                        items[item_index],
                        PresentationItem::Message {
                            kind: TranscriptKind::User,
                            ..
                        }
                    )
                {
                    lines.push(Line::from(""));
                    lines.push(Line::from(vec![
                        Span::styled(" ● ", Style::default().fg(phase_color)),
                        Span::styled(
                            if visual_state == VisualState::Complete && !multi_turn {
                                "Completed".to_owned()
                            } else {
                                group.heading.clone()
                            },
                            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                        ),
                    ]));
                    lines.push(Line::from(""));
                    heading_rendered = true;
                    prev_was_tool = false;
                    prev_was_prose = false;
                }
                if fold_clusters && is_quiet_permission_noise(&items[item_index]) {
                    item_index += 1;
                    continue;
                }
                if fold_clusters
                    && is_foldable_completed_action(&items[item_index], &model.expanded_actions)
                {
                    let mut end = item_index;
                    let mut cluster_names = Vec::new();
                    while end < items.len() {
                        if is_quiet_permission_noise(&items[end]) {
                            end += 1;
                            continue;
                        }
                        if is_foldable_completed_action(&items[end], &model.expanded_actions)
                            && let PresentationItem::Action { name, .. } = &items[end]
                        {
                            cluster_names.push(name.as_str());
                            end += 1;
                            continue;
                        }
                        break;
                    }
                    if cluster_names.len() >= 2 {
                        if prev_was_prose {
                            lines.push(Line::from(""));
                        }
                        let summary_text = summarize_tool_cluster(&cluster_names);
                        let hint = "  · Ctrl+O details";
                        let budget = usize::from(area.width)
                            .saturating_sub(4 + display_width(hint))
                            .max(8);
                        lines.push(Line::from(vec![
                            Span::styled("  ▸ ", Style::default().fg(LATTE)),
                            Span::styled(
                                clip_to_width(&summary_text, budget),
                                Style::default().fg(MUTED),
                            ),
                            Span::styled(hint, Style::default().fg(FAINT)),
                        ]));
                        action_index = action_index.saturating_add(cluster_names.len());
                        item_index = end;
                        prev_was_tool = true;
                        prev_was_prose = false;
                        continue;
                    }
                }
                match &items[item_index] {
                    PresentationItem::Message {
                        kind,
                        text,
                        failure_code,
                    } => {
                        if prev_was_tool && *kind != TranscriptKind::User {
                            lines.push(Line::from(""));
                        }
                        render_message_lines(&mut lines, *kind, text, *failure_code, area.width);
                        prev_was_tool = false;
                        prev_was_prose =
                            matches!(kind, TranscriptKind::Assistant | TranscriptKind::Completion);
                    }
                    PresentationItem::Completion { text, handoff } => {
                        if prev_was_tool {
                            lines.push(Line::from(""));
                        }
                        render_completion_lines(&mut lines, text, handoff.as_ref(), area.width);
                        prev_was_tool = false;
                        prev_was_prose = true;
                    }
                    PresentationItem::Action {
                        key,
                        name,
                        summary,
                        metadata,
                        state,
                        result,
                        ..
                    } => {
                        if prev_was_prose {
                            lines.push(Line::from(""));
                        }
                        let selected = model.focus == SessionFocus::Navigation
                            && model.navigation_index == action_index;
                        let expanded = model.tools_expanded || model.expanded_actions.contains(key);
                        let (symbol, color) = activity_style(*state);
                        if !expanded && model.focus != SessionFocus::Navigation {
                            let (clean_label, clean_summary) =
                                clean_tool_label_and_summary(name, summary);
                            let show_hint = last_action_index == Some(item_index)
                                && (!metadata.is_empty() || result.is_some());
                            let hint = if show_hint { "  · Ctrl+O details" } else { "" };
                            let prefix_w = 4 + display_width(&clean_label);
                            let hint_w = display_width(hint);
                            let summary_budget =
                                usize::from(area.width).saturating_sub(prefix_w + hint_w + 2);
                            let mut row_spans = vec![
                                Span::styled("  ", Style::default()),
                                Span::styled(format!("{symbol} "), Style::default().fg(color)),
                                Span::styled(
                                    clean_label,
                                    Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
                                ),
                            ];
                            if !clean_summary.is_empty() && summary_budget > 0 {
                                row_spans.push(Span::styled(
                                    format!("  {}", clip_to_width(&clean_summary, summary_budget)),
                                    Style::default().fg(TEXT_SOFT),
                                ));
                            }
                            if show_hint {
                                row_spans.push(Span::styled(hint, Style::default().fg(FAINT)));
                            }
                            lines.push(Line::from(row_spans));
                        } else {
                            let mut row_spans = vec![
                                Span::styled(
                                    if selected { "› " } else { "  " },
                                    Style::default().fg(CYAN),
                                ),
                                Span::styled(format!("{symbol} "), Style::default().fg(color)),
                                Span::styled(
                                    name.clone(),
                                    Style::default().fg(TEXT_SOFT).add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(format!("  {summary}"), Style::default().fg(TEXT)),
                            ];
                            if !expanded
                                && last_action_index == Some(item_index)
                                && (!metadata.is_empty() || result.is_some())
                            {
                                row_spans.push(Span::styled(
                                    "  · Ctrl+O details",
                                    Style::default().fg(FAINT),
                                ));
                            }
                            lines.push(Line::from(row_spans));
                        }
                        if expanded && (!metadata.is_empty() || result.is_some()) {
                            let well_width = area.width.saturating_sub(4).max(8);
                            for (label, value) in metadata {
                                for (index, detail) in
                                    word_wrap(&format!("{label}: {value}"), well_width)
                                        .into_iter()
                                        .take(4)
                                        .enumerate()
                                {
                                    lines.push(well_line(
                                        &detail,
                                        area.width,
                                        if index == 0 { TEXT_SOFT } else { MUTED },
                                    ));
                                }
                            }
                            if let Some(result) = result.as_ref() {
                                for detail in
                                    word_wrap(&result.text, well_width).into_iter().take(6)
                                {
                                    lines.push(well_line(
                                        &detail,
                                        area.width,
                                        if result.failed { RED } else { MUTED },
                                    ));
                                }
                            }
                            lines.push(Line::from(""));
                        }
                        action_index = action_index.saturating_add(1);
                        prev_was_tool = true;
                        prev_was_prose = false;
                    }
                }
                item_index += 1;
            }
            lines.push(Line::from(""));
        }
        if let Some(SessionPendingRequest::Input { prompt, .. }) = session.pending.as_ref() {
            lines.push(Line::from(Span::styled(
                format!("? Input required · {}", presentation_text(prompt, 360)),
                Style::default().fg(AMBER),
            )));
            lines.push(Line::from(""));
        }
    }
    for progress in &model.progress {
        if model
            .selected_session()
            .is_none_or(|session| session.active_turn_id != Some(progress_turn_id(progress)))
        {
            continue;
        }
        render_progress(&mut lines, progress, area.width);
    }
    let rendered_line_count = wrapped_presentation_line_count(&lines, area.width);
    let paragraph = Paragraph::new(lines)
        .style(Style::default().fg(TEXT).bg(TERMINAL))
        .wrap(Wrap { trim: false });
    let maximum_top_offset = rendered_line_count.saturating_sub(usize::from(area.height));
    let rows_above_tail = usize::from(model.scroll).min(maximum_top_offset);
    let top_offset = maximum_top_offset.saturating_sub(rows_above_tail);
    frame.render_widget(
        paragraph.scroll((u16::try_from(top_offset).unwrap_or(u16::MAX), 0)),
        area,
    );
    render_blocking_card(frame, model, visual_state, area);
}

/// Counts the rows produced by ratatui's `Wrap { trim: false }` contract
/// without enabling its unstable rendered-line inspection feature. Styling is
/// irrelevant to wrapping, so this mirrors the word/whitespace width state
/// machine using the same styled grapheme stream and terminal cell widths.
fn wrapped_presentation_line_count(lines: &[Line<'_>], width: u16) -> usize {
    if width == 0 {
        return 0;
    }
    lines
        .iter()
        .map(|line| wrapped_presentation_line_height(line, width))
        .sum()
}

fn wrapped_presentation_line_height(line: &Line<'_>, width: u16) -> usize {
    let mut wrapped_lines = 0_usize;
    let mut line_width = 0_u16;
    let mut line_has_content = false;
    let mut word_width = 0_u16;
    let mut word_has_content = false;
    let mut whitespace_width = 0_u16;
    let mut whitespace = VecDeque::<u16>::new();
    let mut non_whitespace_previous = false;

    for grapheme in line
        .spans
        .iter()
        .flat_map(|span| span.styled_graphemes(Style::default()))
    {
        let is_whitespace = grapheme.is_whitespace();
        let symbol_width = grapheme.symbol.cell_width();
        if symbol_width > width {
            continue;
        }
        let word_found = non_whitespace_previous && is_whitespace;
        let untrimmed_overflow = !line_has_content
            && word_width
                .saturating_add(whitespace_width)
                .saturating_add(symbol_width)
                > width;
        if word_found || untrimmed_overflow {
            line_width = line_width
                .saturating_add(whitespace_width)
                .saturating_add(word_width);
            line_has_content |= !whitespace.is_empty() || word_has_content;
            whitespace.clear();
            whitespace_width = 0;
            word_width = 0;
            word_has_content = false;
        }

        let line_full = line_width >= width;
        let pending_word_overflow = symbol_width > 0
            && line_width
                .saturating_add(whitespace_width)
                .saturating_add(word_width)
                >= width;
        if line_full || pending_word_overflow {
            let mut remaining_width = width.saturating_sub(line_width);
            wrapped_lines = wrapped_lines.saturating_add(1);
            line_width = 0;
            line_has_content = false;
            while let Some(next_width) = whitespace.front().copied() {
                if next_width > remaining_width {
                    break;
                }
                whitespace.pop_front();
                whitespace_width = whitespace_width.saturating_sub(next_width);
                remaining_width = remaining_width.saturating_sub(next_width);
            }
            if is_whitespace && whitespace.is_empty() {
                continue;
            }
        }

        if is_whitespace {
            whitespace_width = whitespace_width.saturating_add(symbol_width);
            whitespace.push_back(symbol_width);
        } else {
            word_width = word_width.saturating_add(symbol_width);
            word_has_content = true;
        }
        non_whitespace_previous = !is_whitespace;
    }

    line_has_content |= !whitespace.is_empty() || word_has_content;
    if line_has_content {
        wrapped_lines = wrapped_lines.saturating_add(1);
    }
    wrapped_lines.max(1)
}

/// Permission and reconciliation are blocking UI, not transcript history.
/// Render their cards after the scrollable transcript so a pre-existing scroll
/// offset can never move the required decision out of view.
fn render_blocking_card(
    frame: &mut Frame<'_>,
    model: &SessionUiModel,
    visual_state: VisualState,
    area: Rect,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let Some(session) = model.selected_session() else {
        return;
    };
    let mut lines = Vec::new();
    let mut compact_lines = Vec::new();
    match visual_state {
        VisualState::Permission => {
            let Some(SessionPendingRequest::Permission {
                request_id,
                description,
                ..
            }) = session.pending.as_ref()
            else {
                return;
            };
            let permission = permission_presentation(session, request_id, description);
            render_permission_card(&mut lines, &permission, area.width, area.height);
            compact_lines.extend([
                Line::from(Span::styled(
                    format!("! Permission · {}", permission.operation),
                    Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(permission.target, Style::default().fg(TEXT))),
                Line::from(Span::styled(
                    "y/Ctrl+A allow · a auto · n/d deny",
                    Style::default().fg(AMBER),
                )),
            ]);
        }
        VisualState::Reconciliation => {
            let Some(effect_id) = reconciliation_effect_id(model, session) else {
                return;
            };
            render_reconciliation_card(&mut lines, model, session, effect_id.as_str(), area.width);
            compact_lines.extend([
                Line::from(Span::styled(
                    "! Reconciliation required",
                    Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    format!("Effect · {}", presentation_text(effect_id.as_str(), 160)),
                    Style::default().fg(TEXT),
                )),
                Line::from(Span::styled(
                    "Ctrl+R review · Enter does nothing",
                    Style::default().fg(AMBER),
                )),
            ]);
        }
        VisualState::Idle | VisualState::Active | VisualState::Complete => return,
    }
    let card_height = u16::try_from(lines.len()).unwrap_or(area.height);
    let compact = card_height.saturating_add(2) > area.height;
    if compact {
        lines = compact_lines;
    }
    let card_height = u16::try_from(lines.len()).unwrap_or(area.height);
    // Blocking decisions belong to the active tail of the waterfall. Pin the
    // card immediately above the composer instead of at the transcript top,
    // where a user watching the latest tool row can easily miss it.
    let bottom_inset = u16::from(area.height > card_height);
    let visible_height = card_height.min(area.height.saturating_sub(bottom_inset));
    let pinned = Rect::new(
        area.x,
        area.bottom()
            .saturating_sub(visible_height)
            .saturating_sub(bottom_inset),
        area.width,
        visible_height,
    );
    frame.render_widget(Clear, pinned);
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(TERMINAL)),
        pinned,
    );
}

fn well_line(content: &str, width: u16, fg: Color) -> Line<'static> {
    let total = usize::from(width);
    let inner = total.saturating_sub(4);
    let clipped = clip_to_width(content, inner);
    let pad = inner.saturating_sub(display_width(&clipped));
    Line::from(vec![
        Span::styled("  ", Style::default().bg(palette::WELL)),
        Span::styled(clipped, Style::default().fg(fg).bg(palette::WELL)),
        Span::styled(
            format!("{}  ", " ".repeat(pad)),
            Style::default().bg(palette::WELL),
        ),
    ])
}

fn render_message_lines(
    lines: &mut Vec<Line<'static>>,
    kind: TranscriptKind,
    text: &str,
    failure_code: Option<FailureCode>,
    width: u16,
) {
    if kind == TranscriptKind::User {
        // Full-perimeter soft #242424 user card: no orange vertical stripe, no redundant `›`.
        let wrapped = word_wrap(text, width.saturating_sub(4));
        lines.push(surface_line("", width, SURFACE_STRONG, None));
        for row in &wrapped {
            lines.push(surface_line(
                &format!(" {row}"),
                width,
                SURFACE_STRONG,
                None,
            ));
        }
        lines.push(surface_line("", width, SURFACE_STRONG, None));
        lines.push(Line::from(""));
        return;
    }
    if kind == TranscriptKind::Completion || kind == TranscriptKind::Assistant {
        lines.extend(render_markdown_lines(text, width));
        return;
    }
    if kind == TranscriptKind::Failure {
        let (prefix, color) = match failure_code {
            Some(FailureCode::PermissionDenied) => ("! Permission denied · ", AMBER),
            Some(FailureCode::Cancelled) => ("! Cancelled · ", AMBER),
            _ => ("! Failed · ", RED),
        };
        let bg = palette::DIFF_DEL_BG;
        let inner = usize::from(width.saturating_sub(4));
        let wrapped = word_wrap(&format!("{prefix}{text}"), width.saturating_sub(4));
        for (idx, row) in wrapped.into_iter().enumerate() {
            let clipped = clip_to_width(&row, inner);
            let pad = " ".repeat(inner.saturating_sub(display_width(&clipped)));
            let style = if idx == 0 {
                Style::default()
                    .fg(color)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(TEXT_SOFT).bg(bg)
            };
            lines.push(Line::from(vec![
                Span::styled("  ", Style::default().bg(bg)),
                Span::styled(clipped, style),
                Span::styled(format!("{pad}  "), Style::default().bg(bg)),
            ]));
        }
        return;
    }
    let (prefix, color, bold) = match kind {
        TranscriptKind::User
        | TranscriptKind::Completion
        | TranscriptKind::Assistant
        | TranscriptKind::Failure => unreachable!(),
        TranscriptKind::Permission => ("! Permission · ", AMBER, false),
        TranscriptKind::Input => ("? Input · ", AMBER, false),
        TranscriptKind::System => ("· ", MUTED, false),
        TranscriptKind::CompactSummary => ("◇ Compacted · ", MUTED, false),
        TranscriptKind::ToolResultElision => ("◇ Elided tool results · ", MUTED, false),
        TranscriptKind::ToolCall | TranscriptKind::ToolResult => ("· ", TEXT_SOFT, false),
    };
    let mut style = Style::default().fg(color);
    if bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    let prefix_width = u16::try_from(display_width(prefix)).unwrap_or(width);
    for (index, row) in word_wrap(text, width.saturating_sub(prefix_width))
        .into_iter()
        .enumerate()
    {
        lines.push(Line::from(Span::styled(
            format!("{}{row}", if index == 0 { prefix } else { "  " }),
            style,
        )));
    }
}

fn render_completion_lines(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    handoff: Option<&latte_core::Handoff>,
    width: u16,
) {
    lines.extend(render_markdown_lines(text, width));
    let Some(handoff) = handoff else {
        return;
    };
    if handoff.files_changed.is_empty() && handoff.evidence.is_empty() {
        return;
    }
    lines.push(Line::from(""));
    let total = usize::from(width);
    let inner = total.saturating_sub(4);
    if !handoff.files_changed.is_empty() {
        let heading = "CHANGED";
        let pad = " ".repeat(inner.saturating_sub(heading.len()));
        lines.push(Line::from(vec![
            Span::styled("  ", Style::default().bg(palette::WELL)),
            Span::styled(
                heading,
                Style::default()
                    .fg(MUTED)
                    .bg(palette::WELL)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{pad}  "), Style::default().bg(palette::WELL)),
        ]));
        for path in &handoff.files_changed {
            for (index, row) in word_wrap(path, width.saturating_sub(6))
                .into_iter()
                .enumerate()
            {
                let prefix = if index == 0 { "M " } else { "  " };
                let clipped = clip_to_width(&row, inner.saturating_sub(2));
                let pad = " ".repeat(inner.saturating_sub(2 + display_width(&clipped)));
                lines.push(Line::from(vec![
                    Span::styled("  ", Style::default().bg(palette::WELL)),
                    Span::styled(prefix, Style::default().fg(GREEN).bg(palette::WELL)),
                    Span::styled(clipped, Style::default().fg(TEXT_SOFT).bg(palette::WELL)),
                    Span::styled(format!("{pad}  "), Style::default().bg(palette::WELL)),
                ]));
            }
        }
    }
    if !handoff.evidence.is_empty() {
        let heading = "VERIFIED";
        let pad = " ".repeat(inner.saturating_sub(heading.len()));
        lines.push(Line::from(vec![
            Span::styled("  ", Style::default().bg(palette::WELL)),
            Span::styled(
                heading,
                Style::default()
                    .fg(MUTED)
                    .bg(palette::WELL)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{pad}  "), Style::default().bg(palette::WELL)),
        ]));
        for evidence in &handoff.evidence {
            let (symbol, color) = match evidence.status {
                latte_core::VerificationStatus::Passed => ("✓", GREEN),
                latte_core::VerificationStatus::Failed => ("×", RED),
                latte_core::VerificationStatus::NotRun => ("·", AMBER),
            };
            let detail = format_verification_evidence(evidence);
            for (index, row) in word_wrap(&detail, width.saturating_sub(6))
                .into_iter()
                .enumerate()
            {
                let sym = if index == 0 {
                    format!("{symbol} ")
                } else {
                    "  ".into()
                };
                let clipped = clip_to_width(&row, inner.saturating_sub(2));
                let pad = " ".repeat(inner.saturating_sub(2 + display_width(&clipped)));
                lines.push(Line::from(vec![
                    Span::styled("  ", Style::default().bg(palette::WELL)),
                    Span::styled(sym, Style::default().fg(color).bg(palette::WELL)),
                    Span::styled(clipped, Style::default().fg(TEXT_SOFT).bg(palette::WELL)),
                    Span::styled(format!("{pad}  "), Style::default().bg(palette::WELL)),
                ]));
            }
        }
    }
}

fn render_permission_card(
    lines: &mut Vec<Line<'static>>,
    permission: &PermissionPresentation,
    width: u16,
    max_height: u16,
) {
    let card_width = width.saturating_sub(2).clamp(20, 76);
    card_top(lines, "Permission required", card_width);
    card_row(
        lines,
        "Latte Code needs approval before this operation.",
        card_width,
        MUTED,
    );
    card_divider(lines, card_width);
    card_row(
        lines,
        &format!("Operation  {}", permission.operation),
        card_width,
        TEXT,
    );
    card_row(
        lines,
        &format!("Target     {}", permission.target),
        card_width,
        TEXT,
    );
    card_row(
        lines,
        &format!("Scope      {}", permission.scope),
        card_width,
        TEXT_SOFT,
    );
    let diff_budget = usize::from(max_height.saturating_sub(11));
    if diff_budget > 0 && !permission.diff_lines.is_empty() {
        card_divider(lines, card_width);
        let shown = permission.diff_lines.len().min(diff_budget);
        for diff_line in permission.diff_lines.iter().take(shown) {
            card_row(lines, &diff_line.text, card_width, diff_line.color);
        }
        if permission.diff_lines.len() > shown {
            card_row(
                lines,
                &format!("… +{} more lines", permission.diff_lines.len() - shown),
                card_width,
                MUTED,
            );
        }
    }
    card_row(
        lines,
        "[n]/[d] Deny  ·  [y]/[Ctrl+A] Allow once  ·  [a] Auto  ·  Enter does nothing",
        card_width,
        AMBER,
    );
    card_bottom(lines, card_width);
}

fn render_reconciliation_card(
    lines: &mut Vec<Line<'static>>,
    model: &SessionUiModel,
    session: &SessionSnapshot,
    effect_id: &str,
    width: u16,
) {
    let card_width = width.saturating_sub(2).clamp(20, 76);
    card_top(lines, "Reconciliation required", card_width);
    card_row(
        lines,
        "The effect started, but its outcome is unknown.",
        card_width,
        MUTED,
    );
    card_divider(lines, card_width);
    card_row(
        lines,
        &format!("Effect  {}", presentation_text(effect_id, 160)),
        card_width,
        TEXT,
    );
    card_row(lines, "Outcome unknown", card_width, AMBER);
    let open = model
        .reconciliation_confirmation
        .as_ref()
        .is_some_and(|(session_id, _)| *session_id == session.session_id);
    card_row(
        lines,
        if open {
            "Ctrl+A confirm failed · d/Esc cancel · Enter does nothing"
        } else {
            "Ctrl+R review acknowledgement · Enter does nothing"
        },
        card_width,
        AMBER,
    );
    card_bottom(lines, card_width);
}

fn card_top(lines: &mut Vec<Line<'static>>, title: &str, width: u16) {
    let inner = usize::from(width.saturating_sub(2));
    let label = format!(" {title} ");
    let rule = "─".repeat(inner.saturating_sub(display_width(&label)));
    lines.push(Line::from(vec![
        Span::raw(" "),
        Span::styled(
            format!("┌{label}{rule}┐"),
            Style::default()
                .fg(AMBER)
                .bg(SURFACE)
                .add_modifier(Modifier::BOLD),
        ),
    ]));
}

fn card_row(lines: &mut Vec<Line<'static>>, text: &str, width: u16, color: Color) {
    let inner = usize::from(width.saturating_sub(4));
    let clipped = clip_to_width(text, inner);
    let padding = " ".repeat(inner.saturating_sub(display_width(&clipped)));
    lines.push(Line::from(vec![
        Span::raw(" "),
        Span::styled("│ ", Style::default().fg(AMBER).bg(SURFACE)),
        Span::styled(clipped, Style::default().fg(color).bg(SURFACE)),
        Span::styled(padding, Style::default().bg(SURFACE)),
        Span::styled(" │", Style::default().fg(AMBER).bg(SURFACE)),
    ]));
}

fn card_divider(lines: &mut Vec<Line<'static>>, width: u16) {
    lines.push(Line::from(vec![
        Span::raw(" "),
        Span::styled(
            format!("├{}┤", "─".repeat(usize::from(width.saturating_sub(2)))),
            Style::default().fg(LINE).bg(SURFACE),
        ),
    ]));
}

fn card_bottom(lines: &mut Vec<Line<'static>>, width: u16) {
    lines.push(Line::from(vec![
        Span::raw(" "),
        Span::styled(
            format!("└{}┘", "─".repeat(usize::from(width.saturating_sub(2)))),
            Style::default().fg(AMBER).bg(SURFACE),
        ),
    ]));
}

fn is_quiet_permission_noise(item: &PresentationItem) -> bool {
    matches!(
        item,
        PresentationItem::Message {
            kind: TranscriptKind::System,
            text,
            ..
        } if text.trim().eq_ignore_ascii_case("permission allowed")
    )
}

fn is_foldable_completed_action(
    item: &PresentationItem,
    expanded_actions: &BTreeSet<String>,
) -> bool {
    matches!(
        item,
        PresentationItem::Action {
            key,
            state: ActivityState::Succeeded | ActivityState::Recorded,
            ..
        } if !expanded_actions.contains(key)
    )
}

fn render_progress(
    lines: &mut Vec<Line<'static>>,
    progress: &SessionTransientProgress,
    width: u16,
) {
    match progress {
        SessionTransientProgress::AssistantDelta { text, .. } => {
            let safe = presentation_text(text, latte_core::SESSION_TEXT_CAP_BYTES);
            for mut line in render_markdown_lines(&safe, width) {
                for span in &mut line.spans {
                    if span.style.fg == Some(TEXT) {
                        span.style.fg = Some(TEXT_SOFT);
                    }
                }
                lines.push(line);
            }
        }
        _ => lines.push(Line::from(Span::styled(
            format!("  ◌ {}", progress_text(progress)),
            Style::default().fg(MUTED),
        ))),
    }
}

#[allow(clippy::too_many_lines)]
fn render_composer(
    frame: &mut Frame<'_>,
    model: &SessionUiModel,
    visual_state: VisualState,
    layout: ViewportLayout,
) {
    let (text, placeholder, color) =
        if model.pending_submission.is_some() && model.composer.is_empty() {
            ("Submitting…".into(), true, CYAN)
        } else {
            match model.selected_session() {
                Some(session) if session.lifecycle == SessionLifecycle::ReconciliationRequired => (
                    "Resolve the unknown effect outcome before continuing".into(),
                    true,
                    AMBER,
                ),
                Some(session) => match session.pending.as_ref() {
                    Some(SessionPendingRequest::Permission { .. }) => (
                        "Resolve the permission request to continue".into(),
                        true,
                        AMBER,
                    ),
                    Some(SessionPendingRequest::Input { prompt, .. }) => (
                        if model.input.is_empty() {
                            presentation_text(prompt, 160)
                        } else {
                            model.input.clone()
                        },
                        model.input.is_empty(),
                        AMBER,
                    ),
                    None => (
                        if model.composer.is_empty() {
                            if visual_state == VisualState::Complete {
                                "Ask a follow-up…".into()
                            } else {
                                "Ask Latte Code to change this repository…".into()
                            }
                        } else {
                            model.composer.clone()
                        },
                        model.composer.is_empty(),
                        if model.focus == SessionFocus::Composer {
                            LATTE
                        } else {
                            FAINT
                        },
                    ),
                },
                None => (
                    if model.composer.is_empty() {
                        "Ask Latte Code to change this repository…".into()
                    } else {
                        model.composer.clone()
                    },
                    model.composer.is_empty(),
                    LATTE,
                ),
            }
        };
    let area = layout.composer;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let inset = bounded_inset(area.width, layout.composer_inset);
    let inner = Rect::new(
        area.x + inset,
        area.y,
        area.width.saturating_sub(inset * 2),
        area.height,
    );
    let text_style = if placeholder {
        Style::default().fg(FAINT)
    } else {
        Style::default().fg(TEXT)
    };
    let composer_tier = ViewportTier::for_width(area.width);
    let (left, right) = composer_meta(model, visual_state);
    let notice_active = composer_notice_active(model, visual_state);
    let wrap_left_notice =
        notice_active && area.height >= 6 && display_width(&left) > usize::from(inner.width);
    let bar_cols = usize::from(inner.width.saturating_sub(4));
    let toolbar_fits = display_width(&left)
        .saturating_add(2)
        .saturating_add(display_width(&right))
        <= bar_cols
        || display_width(&right).saturating_add(24) <= bar_cols;
    let integrated_toolbar = area.height >= 6
        && inner.width >= 28
        && composer_tier != ViewportTier::Narrow
        && !wrap_left_notice
        && toolbar_fits;
    let footer_rows = if integrated_toolbar || area.height <= 1 {
        0
    } else if wrap_left_notice && composer_tier == ViewportTier::Narrow && area.height >= 7 {
        3
    } else if wrap_left_notice
        || ((!toolbar_fits || composer_tier == ViewportTier::Narrow) && area.height >= 5)
    {
        2
    } else {
        1
    };
    let box_height = area.height.saturating_sub(footer_rows);
    let framed = box_height >= 3 && inner.width >= 16;
    let prompt_height = if integrated_toolbar {
        box_height.saturating_sub(4).max(1)
    } else if framed {
        box_height.saturating_sub(2).max(1)
    } else {
        let top_rule = u16::from(box_height >= 2);
        box_height.saturating_sub(top_rule).max(1)
    };
    let prompt_y = if framed {
        area.y.saturating_add(1)
    } else {
        area.y.saturating_add(u16::from(box_height >= 2))
    };
    let content_width = if framed {
        inner.width.saturating_sub(6).max(1)
    } else {
        inner.width.saturating_sub(2).max(1)
    };
    let (raw_editor, tail_offset) = editor_text_and_tail(model);
    let editor_layout = composer_text_layout_with_cursor(raw_editor, tail_offset, content_width);
    let prompt_rows = if placeholder {
        vec![clip_to_width(&text, usize::from(content_width))]
    } else {
        editor_layout.rows.clone()
    };
    let visible_start = prompt_rows
        .len()
        .saturating_sub(usize::from(prompt_height.max(1)));

    if framed {
        let border_color = if matches!(
            visual_state,
            VisualState::Permission | VisualState::Reconciliation
        ) {
            AMBER
        } else if model.focus == SessionFocus::Composer {
            palette::OAT_FOCUS
        } else {
            LINE
        };
        let box_area = Rect::new(inner.x, area.y, inner.width, box_height);
        let top_rule = "─".repeat(usize::from(inner.width.saturating_sub(2)));
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("╭{top_rule}╮"),
                Style::default().fg(border_color).bg(TERMINAL),
            ))),
            Rect::new(box_area.x, box_area.y, box_area.width, 1),
        );
        let mut inner_lines = Vec::with_capacity(usize::from(prompt_height) + 2);
        let inner_cols = usize::from(inner.width.saturating_sub(2));
        for row_idx in 0..usize::from(prompt_height) {
            let source_idx = visible_start + row_idx;
            let row_text = prompt_rows.get(source_idx).map_or("", String::as_str);
            let prompt_prefix = if source_idx == 0 { " › " } else { "   " };
            let clipped = clip_to_width(row_text, usize::from(content_width));
            let pad = " ".repeat(inner_cols.saturating_sub(3 + display_width(&clipped)));
            inner_lines.push(Line::from(vec![
                Span::styled("│", Style::default().fg(border_color).bg(SURFACE)),
                Span::styled(prompt_prefix, Style::default().fg(color).bg(SURFACE)),
                Span::styled(clipped, text_style.bg(SURFACE)),
                Span::styled(pad, Style::default().bg(SURFACE)),
                Span::styled("│", Style::default().fg(border_color).bg(SURFACE)),
            ]));
        }
        if integrated_toolbar {
            let rule_inner = inner_cols.saturating_sub(2);
            inner_lines.push(Line::from(vec![
                Span::styled("│", Style::default().fg(border_color).bg(SURFACE)),
                Span::styled(
                    format!(" {} ", "─".repeat(rule_inner)),
                    Style::default().fg(LINE_SOFT).bg(SURFACE),
                ),
                Span::styled("│", Style::default().fg(border_color).bg(SURFACE)),
            ]));
            let bar_inner = inner_cols.saturating_sub(2);
            let right_w = display_width(&right);
            let left_w = display_width(&left);
            let mut bar_spans = vec![
                Span::styled("│", Style::default().fg(border_color).bg(SURFACE)),
                Span::styled(" ", Style::default().bg(SURFACE)),
            ];
            if notice_active && left_w.saturating_add(2).saturating_add(right_w) > bar_inner {
                let clipped_left = clip_to_width(&left, bar_inner);
                let pad = " ".repeat(bar_inner.saturating_sub(display_width(&clipped_left)));
                bar_spans.push(Span::styled(
                    clipped_left,
                    Style::default().fg(TEXT_SOFT).bg(SURFACE),
                ));
                bar_spans.push(Span::styled(pad, Style::default().bg(SURFACE)));
            } else {
                let show_right = right_w.saturating_add(24) <= bar_inner
                    || left_w.saturating_add(2).saturating_add(right_w) <= bar_inner;
                let clipped_right = if show_right {
                    right.clone()
                } else {
                    String::new()
                };
                let right_cols = display_width(&clipped_right);
                let left_budget = bar_inner
                    .saturating_sub(right_cols.saturating_add(usize::from(show_right) * 2));
                let clipped_left = clip_to_width(&left, left_budget);
                let left_cols = display_width(&clipped_left);
                let gap = " ".repeat(bar_inner.saturating_sub(left_cols + right_cols));
                bar_spans.push(Span::styled(
                    clipped_left,
                    Style::default().fg(TEXT_SOFT).bg(SURFACE),
                ));
                bar_spans.push(Span::styled(gap, Style::default().bg(SURFACE)));
                if show_right {
                    bar_spans.push(Span::styled(
                        clipped_right,
                        Style::default().fg(MUTED).bg(SURFACE),
                    ));
                }
            }
            bar_spans.push(Span::styled(" ", Style::default().bg(SURFACE)));
            bar_spans.push(Span::styled(
                "│",
                Style::default().fg(border_color).bg(SURFACE),
            ));
            inner_lines.push(Line::from(bar_spans));
        }
        let body_height = if integrated_toolbar {
            prompt_height.saturating_add(2)
        } else {
            prompt_height
        };
        frame.render_widget(
            Paragraph::new(inner_lines).style(Style::default().bg(SURFACE)),
            Rect::new(box_area.x, prompt_y, box_area.width, body_height),
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("╰{top_rule}╯"),
                Style::default().fg(border_color).bg(TERMINAL),
            ))),
            Rect::new(
                box_area.x,
                box_area.bottom().saturating_sub(1),
                box_area.width,
                1,
            ),
        );
    } else {
        if box_height >= 2 {
            render_rule(frame, Rect::new(inner.x, area.y, inner.width, 1), LINE);
        }
        let visible_rows = prompt_rows
            .iter()
            .enumerate()
            .skip(visible_start)
            .map(|(index, row)| {
                Line::from(vec![
                    Span::styled(
                        if index == 0 { "› " } else { "  " },
                        Style::default().fg(color),
                    ),
                    Span::styled(row.clone(), text_style),
                ])
            })
            .collect::<Vec<_>>();
        frame.render_widget(
            Paragraph::new(visible_rows).style(Style::default().bg(TERMINAL)),
            Rect::new(inner.x, prompt_y, inner.width, prompt_height),
        );
    }
    let footer_y = area.bottom().saturating_sub(footer_rows);
    if footer_rows == 3 {
        frame.render_widget(
            Paragraph::new(left)
                .style(Style::default().fg(TEXT_SOFT))
                .wrap(Wrap { trim: false }),
            Rect::new(inner.x, footer_y, inner.width, 2),
        );
        frame.render_widget(
            Paragraph::new(right).style(Style::default().fg(MUTED)),
            Rect::new(inner.x, footer_y + 2, inner.width, 1),
        );
    } else if footer_rows == 2 && wrap_left_notice {
        frame.render_widget(
            Paragraph::new(left)
                .style(Style::default().fg(TEXT_SOFT))
                .wrap(Wrap { trim: false }),
            Rect::new(inner.x, footer_y, inner.width, 2),
        );
    } else if footer_rows == 2 {
        frame.render_widget(
            Paragraph::new(left).style(Style::default().fg(TEXT_SOFT)),
            Rect::new(inner.x, footer_y, inner.width, 1),
        );
        frame.render_widget(
            Paragraph::new(right).style(Style::default().fg(MUTED)),
            Rect::new(inner.x, footer_y + 1, inner.width, 1),
        );
    } else if footer_rows == 1 && composer_tier == ViewportTier::Narrow {
        let narrow = if notice_active { left } else { right };
        frame.render_widget(
            Paragraph::new(narrow).style(Style::default().fg(MUTED)),
            Rect::new(inner.x, footer_y, inner.width, 1),
        );
    } else if footer_rows == 1 {
        if notice_active
            && display_width(&left)
                .saturating_add(2)
                .saturating_add(display_width(&right))
                > usize::from(inner.width)
        {
            frame.render_widget(
                Paragraph::new(clip_to_width(&left, usize::from(inner.width)))
                    .style(Style::default().fg(TEXT_SOFT)),
                Rect::new(inner.x, footer_y, inner.width, 1),
            );
        } else {
            let right_width = u16::try_from(display_width(&right).min(usize::from(inner.width)))
                .unwrap_or(inner.width);
            frame.render_widget(
                Paragraph::new(left).style(Style::default().fg(TEXT_SOFT)),
                Rect::new(
                    inner.x,
                    footer_y,
                    inner.width.saturating_sub(right_width),
                    1,
                ),
            );
            frame.render_widget(
                Paragraph::new(right).style(Style::default().fg(MUTED)),
                Rect::new(
                    inner.right().saturating_sub(right_width),
                    footer_y,
                    right_width,
                    1,
                ),
            );
        }
    }
    let disabled = matches!(
        visual_state,
        VisualState::Permission | VisualState::Reconciliation
    ) || model.help
        || model.command_palette
        || model.session_picker
        || model.model_picker.is_some();
    if !disabled && model.focus == SessionFocus::Composer && inner.width > 0 {
        let visible_start = editor_layout
            .rows
            .len()
            .saturating_sub(usize::from(prompt_height.max(1)));
        let cursor_row = u16::try_from(editor_layout.caret_row.saturating_sub(visible_start))
            .unwrap_or_default();
        let cursor_column = u16::try_from(editor_layout.caret_column).unwrap_or_default();
        let left_pad: u16 = if framed { 4 } else { 2 };
        let right_guard: u16 = if framed { 2 } else { 1 };
        let cursor_x = inner
            .x
            .saturating_add(left_pad)
            .saturating_add(cursor_column)
            .min(inner.right().saturating_sub(right_guard));
        let cursor_y = prompt_y
            .saturating_add(cursor_row)
            .min(prompt_y.saturating_add(prompt_height).saturating_sub(1));
        frame.set_cursor_position((cursor_x, cursor_y));
    }
}

fn composer_notice_active(model: &SessionUiModel, visual_state: VisualState) -> bool {
    model.ctrl_c_exit_armed_until.is_none()
        && model.connection == ConnectionState::Connected
        && !matches!(
            visual_state,
            VisualState::Permission | VisualState::Reconciliation
        )
        && (model.command_notice.is_some()
            || (model.selected_session().is_none()
                && !model.status.is_empty()
                && model.status != "Ready"
                && model.status != PROVIDER_SETUP_GUIDANCE))
}

#[allow(clippy::too_many_lines)]
fn composer_meta(model: &SessionUiModel, state: VisualState) -> (String, String) {
    if model.pending_submission.is_some()
        && model.command_notice.as_deref() != Some("Cancelling active turn…")
    {
        let label = if model.queued_submission.is_some()
            && model.status == "Submission accepted; synchronizing transcript"
        {
            "Follow-up queued"
        } else {
            "Submitting"
        };
        return (
            label.into(),
            "Compose next prompt · Shift+Enter newline".into(),
        );
    }
    let Some(session) = model.selected_session() else {
        if let Some(notice) = model.command_notice.as_deref() {
            return (
                presentation_text(notice, 140),
                "Ctrl+Enter send · Ctrl+P commands".into(),
            );
        }
        if selected_provider_model(model).is_none()
            && model
                .startup
                .as_ref()
                .is_some_and(|startup| startup.default_model.is_empty())
        {
            return (
                "Provider setup required".into(),
                "Configure ~/.latte/latte-code.jsonc · restart Latte Code".into(),
            );
        }
        if model.submission_error.is_some() {
            return (
                "Submission failed · prompt restored".into(),
                "Enter retry · Shift+Enter newline · Ctrl+P commands".into(),
            );
        }
        if !model.status.is_empty() && model.status != "Ready" {
            return (
                presentation_text(&model.status, 140),
                "Ctrl+Enter send · Ctrl+P commands".into(),
            );
        }
        let left = model.startup.as_ref().map_or_else(String::new, |startup| {
            let selected = selected_provider_model(model).map_or_else(
                || {
                    if startup.default_model.is_empty() {
                        MODEL_NOT_CONFIGURED.into()
                    } else {
                        startup.default_model.clone()
                    }
                },
                |(_, selected_model)| selected_model,
            );
            format!(
                "Build · {} · {}",
                presentation_text(&selected, 80),
                model.permission_mode.label()
            )
        });
        return (left, "Ctrl+Enter send · Ctrl+P commands".into());
    };
    let model_name = presentation_text(&session.binding.model, 80);
    let mode_label = model.permission_mode.label();
    let left = if !matches!(state, VisualState::Permission | VisualState::Reconciliation)
        && session.pending.is_none()
        && let Some(notice) = model.command_notice.as_deref()
    {
        presentation_text(notice, 140)
    } else {
        match state {
            VisualState::Permission => format!("Attention · {model_name}"),
            VisualState::Reconciliation => format!("Reconciliation · {model_name}"),
            VisualState::Complete => format!("Ready for follow-up · {model_name} · {mode_label}"),
            VisualState::Active => {
                format!(
                    "{} · {model_name} · {mode_label}",
                    session_status_presentation(session).0
                )
            }
            VisualState::Idle => unreachable!(),
        }
    };
    let right = if model
        .ctrl_c_exit_armed_until
        .is_some_and(|deadline| Instant::now() <= deadline)
    {
        "Ctrl+C again to exit".into()
    } else if model.connection != ConnectionState::Connected {
        "Ctrl+R refresh".into()
    } else if state == VisualState::Reconciliation {
        if model.reconciliation_confirmation.is_some() {
            "Ctrl+A confirm failed · d/Esc cancel · Enter does nothing".into()
        } else {
            "Ctrl+R review · Enter does nothing".into()
        }
    } else if state == VisualState::Permission {
        "y/Ctrl+A allow · a auto · n/d deny · Enter does nothing".into()
    } else if matches!(session.pending, Some(SessionPendingRequest::Input { .. })) {
        "Enter send · Ctrl+J/Shift+Enter newline".into()
    } else if model.focus == SessionFocus::Navigation {
        "j/k select · Enter expand · Esc composer".into()
    } else {
        "Enter send · Shift+Tab mode · Ctrl+P commands".into()
    };
    (left, right)
}

#[cfg(test)]
fn status_line(model: &SessionUiModel) -> String {
    composer_meta(model, visual_state(model)).1
}

fn render_rule(frame: &mut Frame<'_>, area: Rect, color: Color) {
    frame.render_widget(
        Paragraph::new("─".repeat(usize::from(area.width)))
            .style(Style::default().fg(color).bg(TERMINAL)),
        area,
    );
}

fn surface_line(
    content: &str,
    width: u16,
    background: Color,
    rail: Option<Color>,
) -> Line<'static> {
    let width = usize::from(width);
    let clipped = clip_to_width(content, width.saturating_sub(1));
    let padding = " ".repeat(width.saturating_sub(1 + display_width(&clipped)));
    Line::from(vec![
        Span::styled(
            if rail.is_some() { "▎" } else { " " },
            Style::default()
                .fg(rail.unwrap_or(background))
                .bg(background),
        ),
        Span::styled(
            format!("{clipped}{padding}"),
            Style::default().fg(TEXT).bg(background),
        ),
    ])
}

fn wrap_text(text: &str, width: u16) -> Vec<String> {
    let width = usize::from(width.max(1));
    let mut rows = Vec::new();
    for source in text.split('\n') {
        if source.is_empty() {
            rows.push(String::new());
            continue;
        }
        let mut row = String::new();
        let mut column = 0_usize;
        for grapheme in source.graphemes(true) {
            let grapheme_width = grapheme_width_at(grapheme, column);
            if column > 0 && column.saturating_add(grapheme_width) > width {
                rows.push(std::mem::take(&mut row));
                column = 0;
            }
            if grapheme == "\t" {
                let spaces = grapheme_width_at(grapheme, column).min(width);
                row.push_str(&" ".repeat(spaces));
                column = column.saturating_add(spaces);
            } else {
                row.push_str(grapheme);
                column = column.saturating_add(grapheme_width_at(grapheme, column));
            }
            if column >= width {
                rows.push(std::mem::take(&mut row));
                column = 0;
            }
        }
        if !row.is_empty() || column == 0 && rows.is_empty() {
            rows.push(row);
        }
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    rows
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ComposerTextLayout {
    rows: Vec<String>,
    caret_row: usize,
    caret_column: usize,
}

fn composer_text_layout(text: &str, width: u16) -> ComposerTextLayout {
    composer_text_layout_with_cursor(text, 0, width)
}

fn composer_text_layout_with_cursor(
    text: &str,
    tail_offset: usize,
    width: u16,
) -> ComposerTextLayout {
    let width = usize::from(width.max(1));
    let caret_byte = cursor_byte_pos(text, tail_offset);
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut column = 0_usize;
    let mut caret_pos: Option<(usize, usize)> = None;

    for (byte_idx, grapheme) in text.grapheme_indices(true) {
        if byte_idx == caret_byte {
            let (r, c) = if column >= width {
                (rows.len() + 1, 0)
            } else {
                (rows.len(), column)
            };
            caret_pos = Some((r, c));
        }
        if grapheme == "\n" {
            rows.push(std::mem::take(&mut row));
            column = 0;
            continue;
        }

        let grapheme_width = grapheme_width_at(grapheme, column);
        if column > 0 && column.saturating_add(grapheme_width) > width {
            rows.push(std::mem::take(&mut row));
            column = 0;
        }

        let grapheme_width = grapheme_width_at(grapheme, column);
        if grapheme == "\t" {
            row.push_str(&" ".repeat(grapheme_width.min(width)));
            column = column.saturating_add(grapheme_width.min(width));
        } else {
            row.push_str(grapheme);
            column = column.saturating_add(grapheme_width);
        }
    }

    // Keep an exact-width row pending until the next grapheme: an explicit
    // newline consumes that boundary, while end-of-input needs a new caret row.
    rows.push(row);
    if column >= width {
        rows.push(String::new());
        column = 0;
    }
    let (caret_row, caret_column) =
        caret_pos.unwrap_or_else(|| (rows.len().saturating_sub(1), column));
    ComposerTextLayout {
        rows,
        caret_row,
        caret_column,
    }
}

fn format_verification_evidence(evidence: &latte_core::Evidence) -> String {
    let name = if evidence.name.starts_with("verification:") {
        "verification"
    } else {
        evidence.name.as_str()
    };
    let raw_trimmed = evidence.summary.trim();
    let stripped = raw_trimmed
        .split("; verified_manifest_sha256=")
        .next()
        .unwrap_or(raw_trimmed)
        .split(" (verified_manifest_sha256=")
        .next()
        .unwrap_or(raw_trimmed)
        .split("(verified_manifest_sha256=")
        .next()
        .unwrap_or(raw_trimmed)
        .split(" verified_manifest_sha256=")
        .next()
        .unwrap_or(raw_trimmed)
        .trim();
    let parsed_json = raw_trimmed
        .starts_with('{')
        .then(|| serde_json::from_str::<serde_json::Value>(raw_trimmed).ok())
        .flatten()
        .or_else(|| {
            stripped
                .starts_with('{')
                .then(|| serde_json::from_str::<serde_json::Value>(stripped).ok())
                .flatten()
        });
    let summary = parsed_json
        .and_then(|value| value.as_object().cloned())
        .map_or_else(
            || stripped.to_owned(),
            |map| {
                if map.get("timed_out").and_then(serde_json::Value::as_bool) == Some(true) {
                    return "timed out".into();
                }
                if let Some(code) = map.get("exit_code").and_then(serde_json::Value::as_i64) {
                    if code == 0 {
                        return "exit 0".into();
                    }
                    let snippet = ["stderr", "error", "stdout"]
                        .into_iter()
                        .filter_map(|key| map.get(key).and_then(serde_json::Value::as_str))
                        .flat_map(str::lines)
                        .map(str::trim)
                        .find(|line| !line.is_empty());
                    return match snippet {
                        Some(line) => format!("exit {code} · {}", clip_to_width(line, 120)),
                        None => format!("exit {code}"),
                    };
                }
                stripped.to_owned()
            },
        );
    if summary.is_empty() {
        name.to_owned()
    } else {
        format!("{name} · {summary}")
    }
}

fn clip_path_left(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(text) <= max_width {
        return text.to_owned();
    }
    if max_width == 1 {
        return "…".into();
    }
    let budget = max_width.saturating_sub(1);
    let mut kept = Vec::new();
    let mut used = 0_usize;
    for grapheme in text.graphemes(true).rev() {
        if grapheme == "\n" {
            break;
        }
        let width = UnicodeWidthStr::width(grapheme);
        if used.saturating_add(width) > budget {
            break;
        }
        kept.push(grapheme);
        used = used.saturating_add(width);
    }
    kept.reverse();
    let mut output = String::with_capacity(text.len().min(max_width * 4));
    output.push('…');
    for grapheme in kept {
        output.push_str(grapheme);
    }
    output
}

fn clip_to_width(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut output = String::new();
    let mut column = 0_usize;
    for grapheme in text.graphemes(true) {
        if grapheme == "\n" {
            break;
        }
        let grapheme_width = grapheme_width_at(grapheme, column);
        if column.saturating_add(grapheme_width) > width {
            break;
        }
        if grapheme == "\t" {
            output.push_str(&" ".repeat(grapheme_width));
        } else {
            output.push_str(grapheme);
        }
        column = column.saturating_add(grapheme_width);
    }
    output
}

fn display_width(text: &str) -> usize {
    let mut column = 0_usize;
    for grapheme in text.graphemes(true) {
        if grapheme == "\n" {
            column = 0;
        } else {
            column = column.saturating_add(grapheme_width_at(grapheme, column));
        }
    }
    column
}

fn grapheme_width_at(grapheme: &str, column: usize) -> usize {
    if grapheme == "\t" {
        4 - column % 4
    } else {
        UnicodeWidthStr::width(grapheme)
    }
}

const fn lifecycle_label(lifecycle: SessionLifecycle) -> &'static str {
    match lifecycle {
        SessionLifecycle::Ready => "Ready",
        SessionLifecycle::Running => "Running",
        SessionLifecycle::WaitingPermission => "Waiting permission",
        SessionLifecycle::WaitingInput => "Waiting input",
        SessionLifecycle::Interrupted => "Interrupted",
        SessionLifecycle::Failed => "Failed",
        SessionLifecycle::ReconciliationRequired => "Reconciliation required",
    }
}

const fn lifecycle_color(lifecycle: SessionLifecycle) -> Color {
    match lifecycle {
        SessionLifecycle::Ready => GREEN,
        SessionLifecycle::Running => CYAN,
        SessionLifecycle::WaitingPermission
        | SessionLifecycle::WaitingInput
        | SessionLifecycle::ReconciliationRequired
        | SessionLifecycle::Interrupted => AMBER,
        SessionLifecycle::Failed => RED,
    }
}

const fn turn_status_color(status: SessionTurnStatus) -> Color {
    match status {
        SessionTurnStatus::Queued | SessionTurnStatus::Running | SessionTurnStatus::Cancelling => {
            CYAN
        }
        SessionTurnStatus::WaitingPermission
        | SessionTurnStatus::WaitingInput
        | SessionTurnStatus::Interrupted => AMBER,
        SessionTurnStatus::Failed => RED,
        SessionTurnStatus::Completed => GREEN,
    }
}

const fn activity_style(state: ActivityState) -> (&'static str, Color) {
    match state {
        ActivityState::Recorded => ("·", MUTED),
        ActivityState::Running => ("◌", CYAN),
        ActivityState::Waiting => ("!", AMBER),
        ActivityState::Succeeded => ("✓", GREEN),
        ActivityState::Failed => ("×", RED),
    }
}

const fn connection_label(connection: ConnectionState) -> &'static str {
    match connection {
        ConnectionState::Connected => "Connected",
        ConnectionState::Disconnected => "Disconnected",
        ConnectionState::SnapshotRequired => "Snapshot required",
    }
}

fn reconciliation_effect_from_snapshot(session: &SessionSnapshot) -> Option<EffectId> {
    if session.lifecycle != SessionLifecycle::ReconciliationRequired {
        return None;
    }
    session.transcript.entries.iter().rev().find_map(|entry| {
        if entry.kind != TranscriptKind::Failure {
            return None;
        }
        let payload = entry.payload.as_ref()?;
        if payload.get("status").and_then(|value| value.as_str()) != Some("unknown") {
            return None;
        }
        let effect_id = payload.get("effect_id").and_then(|value| value.as_str())?;
        EffectId::new(effect_id).ok()
    })
}

fn reconciliation_effect_id(model: &SessionUiModel, session: &SessionSnapshot) -> Option<EffectId> {
    model
        .reconciliation_hint
        .as_ref()
        .filter(|(session_id, _)| *session_id == session.session_id)
        .map(|(_, effect_id)| effect_id.clone())
        .or_else(|| reconciliation_effect_from_snapshot(session))
}

fn permission_context(description: &str) -> String {
    const CAP: usize = 360;
    let redacted = latte_core::redact_session_text(description);
    let mut output = String::with_capacity(redacted.len().min(CAP));
    for ch in redacted.chars() {
        if ch.is_control() {
            continue;
        }
        if output.len() + ch.len_utf8() > CAP {
            output.push('…');
            break;
        }
        output.push(ch);
    }
    if output.is_empty() {
        "[operation summary unavailable]".into()
    } else {
        output
    }
}

fn pending_permission_tool_name(session: &SessionSnapshot, request_id: &str) -> Option<String> {
    session.transcript.entries.iter().rev().find_map(|entry| {
        if entry.kind != TranscriptKind::ToolCall {
            return None;
        }
        let descriptor = entry.payload.as_ref()?.get("descriptor")?;
        if descriptor
            .get("effect_id")
            .and_then(serde_json::Value::as_str)
            != Some(request_id)
        {
            return None;
        }
        descriptor
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    })
}

fn permission_diff_preview(
    name: Option<&str>,
    input: Option<&serde_json::Value>,
) -> Vec<PermissionDiffLine> {
    let Some(input) = input else {
        return Vec::new();
    };
    let mut out = Vec::new();
    match name {
        Some("edit_file") => {
            if let Some(before) = input
                .get("before")
                .or_else(|| input.get("anchor"))
                .and_then(serde_json::Value::as_str)
            {
                for line in before.lines().take(8) {
                    out.push(PermissionDiffLine {
                        text: format!("- {}", presentation_text(line, 240)),
                        color: DIFF_REMOVE,
                    });
                }
            }
            if let Some(after) = input.get("after").and_then(serde_json::Value::as_str) {
                for line in after.lines().take(8) {
                    out.push(PermissionDiffLine {
                        text: format!("+ {}", presentation_text(line, 240)),
                        color: DIFF_ADD,
                    });
                }
            }
        }
        Some("write_file") => {
            if let Some(content) = input.get("content").and_then(serde_json::Value::as_str) {
                for line in content.lines().take(10) {
                    out.push(PermissionDiffLine {
                        text: format!("+ {}", presentation_text(line, 240)),
                        color: DIFF_ADD,
                    });
                }
            }
        }
        Some("process") => {
            if let Some(argv) = input.get("argv").and_then(serde_json::Value::as_array) {
                let cmd = argv
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(|p| presentation_text(p, 160))
                    .collect::<Vec<_>>()
                    .join(" ");
                if !cmd.is_empty() {
                    out.push(PermissionDiffLine {
                        text: format!("$ {}", presentation_text(&cmd, 240)),
                        color: CYAN,
                    });
                }
            } else if let Some(shell) = input.get("shell").and_then(serde_json::Value::as_str) {
                out.push(PermissionDiffLine {
                    text: format!("$ {}", presentation_text(shell, 240)),
                    color: CYAN,
                });
            }
        }
        _ => {}
    }
    out
}

fn permission_presentation(
    session: &SessionSnapshot,
    request_id: &str,
    description: &str,
) -> PermissionPresentation {
    let descriptor = session.transcript.entries.iter().rev().find_map(|entry| {
        if entry.kind != TranscriptKind::ToolCall {
            return None;
        }
        let descriptor = entry.payload.as_ref()?.get("descriptor")?;
        (descriptor
            .get("effect_id")
            .and_then(serde_json::Value::as_str)
            == Some(request_id))
        .then_some(descriptor)
    });
    let name = descriptor
        .and_then(|value| value.get("name"))
        .and_then(serde_json::Value::as_str)
        .map(|value| presentation_text(value, 80));
    let operation = match name.as_deref() {
        Some("write_file") => "Write file".into(),
        Some("edit_file") => "Edit file".into(),
        Some("process") => "Run process".into(),
        Some("read_file") => "Read file".into(),
        Some("list_directory") => "List directory".into(),
        Some("search") => "Search workspace".into(),
        Some(value) if !value.is_empty() => value.replace('_', " "),
        _ => "Repository operation".into(),
    };
    let input = descriptor.and_then(|value| value.get("input"));
    let target = input
        .and_then(|value| value.get("path"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            input
                .and_then(|value| value.get("cwd"))
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| {
            input
                .and_then(|value| value.get("query"))
                .and_then(serde_json::Value::as_str)
        })
        .map_or_else(
            || "Not exposed by runtime".into(),
            |value| presentation_text(value, 360),
        );
    let diff_lines = permission_diff_preview(name.as_deref(), input);
    PermissionPresentation {
        operation,
        target,
        scope: permission_context(description),
        diff_lines,
    }
}

fn progress_text(progress: &SessionTransientProgress) -> String {
    match progress {
        SessionTransientProgress::ProviderAttempt { number, .. } => {
            format!("… provider attempt {number}")
        }
        SessionTransientProgress::AssistantDelta { text, .. } => {
            format!(
                "… {}",
                presentation_text(text, latte_core::SESSION_TEXT_CAP_BYTES)
            )
        }
        SessionTransientProgress::ToolProgress { name, detail, .. } => format!(
            "… {}: {}",
            presentation_text(name, 80),
            presentation_text(detail, 360)
        ),
    }
}

const fn progress_turn_id(progress: &SessionTransientProgress) -> TurnId {
    match progress {
        SessionTransientProgress::ProviderAttempt { turn_id, .. }
        | SessionTransientProgress::AssistantDelta { turn_id, .. }
        | SessionTransientProgress::ToolProgress { turn_id, .. } => *turn_id,
    }
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let vertical = Layout::vertical([
        Constraint::Percentage((100 - height) / 2),
        Constraint::Percentage(height),
        Constraint::Percentage((100 - height) / 2),
    ])
    .split(area);
    Layout::horizontal([
        Constraint::Percentage((100 - width) / 2),
        Constraint::Percentage(width),
        Constraint::Percentage((100 - width) / 2),
    ])
    .split(vertical[1])[1]
}

/// Session terminal loop. Like the v1 loop it only dispatches actions through
/// the supplied callback and never calls an engine directly.
///
/// # Errors
///
/// Returns a typed terminal, projection, or action-dispatch failure.
/// Applies an authoritative `SessionOpened` projection and, best-effort,
/// refreshes the read-only context-usage meter for the same session. A usage
/// fetch failure is invisible (the meter simply keeps its last value): the
/// snapshot remains the authority and the status bar is display-only.
fn reduce_session_opened(
    projection: &mut dyn SessionProjectionClient,
    model: &mut SessionUiModel,
    snapshot: SessionSnapshot,
) -> Vec<SessionUiAction> {
    let session_id = snapshot.session_id;
    let actions = reduce(model, SessionUiInput::SessionOpened(Box::new(snapshot)));
    if let Ok(usage) = projection.context_usage(session_id) {
        reduce(
            model,
            SessionUiInput::ContextUsage {
                session_id,
                usage: Box::new(usage),
            },
        );
    }
    actions
}

fn apply_session_actions(
    projection: &mut dyn SessionProjectionClient,
    model: &mut SessionUiModel,
    sink: &mut impl FnMut(SessionUiAction) -> Result<(), String>,
    actions: Vec<SessionUiAction>,
) -> Result<bool, TuiError> {
    for action in actions {
        match action {
            SessionUiAction::Quit => return Ok(true),
            SessionUiAction::ShowSessions { query } => {
                if let Some(snapshot) = query
                    .as_deref()
                    .map(|query| projection.exact_session(query))
                    .transpose()
                    .map_err(TuiError::Action)?
                    .flatten()
                {
                    let next = reduce_session_opened(projection, model, snapshot);
                    if apply_session_actions(projection, model, sink, next)? {
                        return Ok(true);
                    }
                    continue;
                }
                let sessions = if let Some(query) = query.as_deref() {
                    projection
                        .exact_session_catalog(query)
                        .map_err(TuiError::Action)?
                } else {
                    projection.session_catalog().map_err(TuiError::Action)?
                };
                let next = reduce(
                    model,
                    SessionUiInput::SessionCatalogReady { sessions, query },
                );
                if apply_session_actions(projection, model, sink, next)? {
                    return Ok(true);
                }
            }
            SessionUiAction::SearchSessions { query } => {
                let sessions = projection
                    .search_session_catalog(&query)
                    .map_err(TuiError::Action)?;
                let next = reduce(
                    model,
                    SessionUiInput::SessionCatalogReady {
                        sessions,
                        query: (!query.is_empty()).then_some(query),
                    },
                );
                if apply_session_actions(projection, model, sink, next)? {
                    return Ok(true);
                }
            }
            SessionUiAction::OpenSession { session_id } => {
                let snapshot = match projection.session(session_id) {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        reduce(model, SessionUiInput::CommandError(error));
                        continue;
                    }
                };
                let next = reduce_session_opened(projection, model, snapshot);
                if apply_session_actions(projection, model, sink, next)? {
                    return Ok(true);
                }
            }
            SessionUiAction::RefreshSnapshots => {
                // A snapshot refresh is a typed projection operation, not a
                // runtime effect. Consume it in the terminal adapter so a
                // production command closure cannot accidentally ignore the
                // recovery path after a broadcast receiver reports Lagged.
                let next = match model.active_session {
                    Some(ActiveSession::Existing(session_id)) => {
                        let snapshot = projection.session(session_id).map_err(TuiError::Action)?;
                        reduce_session_opened(projection, model, snapshot)
                    }
                    Some(ActiveSession::SessionDraft) if model.pending_submission.is_none() => {
                        let sessions = projection.session_catalog().map_err(TuiError::Action)?;
                        reduce(model, SessionUiInput::SessionCatalog(sessions))
                    }
                    Some(ActiveSession::SessionDraft) | None => {
                        let snapshots = projection.snapshots().map_err(TuiError::Action)?;
                        reduce(model, SessionUiInput::Snapshot(snapshots))
                    }
                };
                if apply_session_actions(projection, model, sink, next)? {
                    return Ok(true);
                }
            }
            action => sink(action).map_err(TuiError::Action)?,
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_lines)]
fn drain_runtime_updates(
    model: &mut SessionUiModel,
    feedback: &Receiver<SessionUiFeedback>,
    progress: &Receiver<SessionTransientProgress>,
) -> (bool, Vec<SessionUiAction>) {
    let mut changed = false;
    let mut actions = Vec::new();
    while let Ok(result) = feedback.try_recv() {
        let next = match result {
            SessionUiFeedback::SubmissionAssigned {
                submission_id,
                session_id,
            } => reduce(
                model,
                SessionUiInput::SubmissionAssigned {
                    submission_id,
                    session_id,
                },
            ),
            SessionUiFeedback::SubmissionResult {
                submission_id,
                result: Ok(_),
            } => reduce(model, SessionUiInput::SubmissionCompleted { submission_id }),
            SessionUiFeedback::SubmissionResult {
                submission_id,
                result: Err(error),
            } => {
                model.last_submission_error = Some(redact_session_text(&error));
                reduce(model, SessionUiInput::SubmissionError { submission_id })
            }
            SessionUiFeedback::QueueAccepted {
                submission_id,
                queue_id,
            } => reduce(
                model,
                SessionUiInput::QueueAccepted {
                    submission_id,
                    queue_id,
                },
            ),
            SessionUiFeedback::QueueUncertain {
                submission_id,
                error,
            } => {
                model.last_submission_error = Some(redact_session_text(&error));
                reduce(
                    model,
                    SessionUiInput::QueueSubmissionUncertain { submission_id },
                )
            }
            SessionUiFeedback::QueueStatus {
                session_id,
                queue_id,
                status,
            } => reduce(
                model,
                SessionUiInput::QueueStatus {
                    session_id,
                    queue_id,
                    status,
                },
            ),
            SessionUiFeedback::InputSubmissionResult {
                submission_id,
                result: Ok(_),
            } => reduce(
                model,
                SessionUiInput::InputSubmissionCompleted { submission_id },
            ),
            SessionUiFeedback::InputSubmissionResult {
                submission_id,
                result: Err(error),
            } => {
                if model
                    .pending_input_submission
                    .as_ref()
                    .is_some_and(|pending| pending.submission_id == submission_id)
                {
                    model.last_input_submission_error = Some(redact_session_text(&error));
                }
                reduce(
                    model,
                    SessionUiInput::InputSubmissionError { submission_id },
                )
            }
            SessionUiFeedback::ModelSwitchResult {
                switch_id,
                result: Ok(_),
            } => reduce(model, SessionUiInput::ModelSwitchCompleted { switch_id }),
            SessionUiFeedback::ModelSwitchResult {
                switch_id,
                result: Err(error),
            } => reduce(model, SessionUiInput::ModelSwitchError { switch_id, error }),
            SessionUiFeedback::PermissionModeResult {
                change_id,
                session_id,
                mode,
                result: Ok(permission_mode_version),
            } => reduce(
                model,
                SessionUiInput::PermissionModeCompleted {
                    change_id,
                    session_id,
                    mode,
                    permission_mode_version,
                },
            ),
            SessionUiFeedback::PermissionModeResult {
                change_id,
                session_id,
                result: Err(error),
                ..
            } => reduce(
                model,
                SessionUiInput::PermissionModeError {
                    change_id,
                    session_id,
                    error,
                },
            ),
            SessionUiFeedback::Command(Ok(message)) => {
                reduce(model, SessionUiInput::CommandCompleted(message))
            }
            SessionUiFeedback::Command(Err(error))
            | SessionUiFeedback::SessionManagement(Err(error)) => {
                reduce(model, SessionUiInput::CommandError(error))
            }
            SessionUiFeedback::Compaction(Ok(message)) => {
                reduce(model, SessionUiInput::CompactionCompleted(message))
            }
            SessionUiFeedback::Compaction(Err(error)) => {
                reduce(model, SessionUiInput::CompactionError(error))
            }
            SessionUiFeedback::SessionManagement(Ok(SessionManagementOutcome::Updated(
                message,
            ))) => {
                let mut actions = reduce(model, SessionUiInput::CommandCompleted(message));
                actions.push(SessionUiAction::RefreshSnapshots);
                actions
            }
            SessionUiFeedback::SessionManagement(Ok(SessionManagementOutcome::Forked(
                session_id,
            ))) => {
                vec![SessionUiAction::OpenSession { session_id }]
            }
            SessionUiFeedback::ViewerUpdate(update) => {
                reduce(model, SessionUiInput::ViewerUpdate(update))
            }
        };
        actions.extend(next);
        changed = true;
    }
    while let Ok(update) = progress.try_recv() {
        reduce(model, SessionUiInput::Progress(update));
        changed = true;
    }
    (changed, actions)
}

#[allow(clippy::too_many_lines)]
pub fn run_with_feedback_and_progress(
    projection: &mut dyn SessionProjectionClient,
    startup: SessionStartupPresentation,
    mut sink: impl FnMut(SessionUiAction) -> Result<(), String>,
    feedback: &Receiver<SessionUiFeedback>,
    progress: &Receiver<SessionTransientProgress>,
) -> Result<(), TuiError> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(TuiError::NonTty);
    }
    let guard = crate::TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut model = SessionUiModel::with_startup(startup);
    if let Ok(rect) = terminal.size() {
        model.size = (rect.width, rect.height);
    }
    let sessions = projection.session_catalog().map_err(TuiError::Action)?;
    let mut initial_actions = reduce(&mut model, SessionUiInput::SessionCatalog(sessions));
    let refresh_id = model.viewer.begin_refresh();
    initial_actions.push(SessionUiAction::ViewerRefresh {
        request_id: refresh_id,
    });
    if apply_session_actions(projection, &mut model, &mut sink, initial_actions)? {
        return Ok(());
    }
    let mut redraw = true;
    loop {
        if model
            .ctrl_c_exit_armed_until
            .is_some_and(|deadline| Instant::now() > deadline)
        {
            model.ctrl_c_exit_armed_until = None;
            redraw = true;
        }
        if redraw {
            let _ = crossterm::execute!(io::stdout(), crossterm::terminal::BeginSynchronizedUpdate);
            let draw_result = terminal.draw(|frame| render(frame, &model));
            let _ = crossterm::execute!(io::stdout(), crossterm::terminal::EndSynchronizedUpdate);
            draw_result?;
            reduce(&mut model, SessionUiInput::FrameRendered);
            redraw = false;
        }
        if guard.take_interrupted() {
            let actions = reduce(
                &mut model,
                SessionUiInput::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            );
            if apply_session_actions(projection, &mut model, &mut sink, actions)? {
                return Ok(());
            }
            redraw = true;
        }
        match projection.poll() {
            SessionProjectionPoll::Event => {
                let prev_lifecycle = model.selected_session().map(|s| s.lifecycle);
                let actions = vec![SessionUiAction::RefreshSnapshots];
                if apply_session_actions(projection, &mut model, &mut sink, actions)? {
                    return Ok(());
                }
                let next_lifecycle = model.selected_session().map(|s| s.lifecycle);
                if model.right_pane_open
                    && next_lifecycle != prev_lifecycle
                    && matches!(
                        next_lifecycle,
                        Some(SessionLifecycle::Ready | SessionLifecycle::Failed)
                    )
                {
                    let refresh_id = model.viewer.begin_refresh();
                    let _ = apply_session_actions(
                        projection,
                        &mut model,
                        &mut sink,
                        vec![SessionUiAction::ViewerRefresh {
                            request_id: refresh_id,
                        }],
                    )?;
                }
                redraw = true;
            }
            SessionProjectionPoll::Lagged(_) => {
                let actions = reduce(&mut model, SessionUiInput::Lagged);
                if apply_session_actions(projection, &mut model, &mut sink, actions)? {
                    return Ok(());
                }
                redraw = true;
            }
            SessionProjectionPoll::Closed => {
                if model.connection != ConnectionState::Disconnected {
                    reduce(&mut model, SessionUiInput::Disconnected);
                    redraw = true;
                }
            }
            SessionProjectionPoll::Error(error) => {
                let next = format!("Command rejected: {error}");
                if model.status != next {
                    reduce(&mut model, SessionUiInput::CommandError(error));
                    redraw = true;
                }
            }
            SessionProjectionPoll::Empty => {}
        }
        let (updates_changed, actions) = drain_runtime_updates(&mut model, feedback, progress);
        if apply_session_actions(projection, &mut model, &mut sink, actions)? {
            return Ok(());
        }
        if updates_changed {
            redraw = true;
        }
        if event::poll(Duration::from_millis(80))? {
            match event::read()? {
                Event::Key(key) => {
                    let actions = reduce(&mut model, SessionUiInput::Key(key));
                    if apply_session_actions(projection, &mut model, &mut sink, actions)? {
                        return Ok(());
                    }
                    redraw = true;
                }
                Event::Mouse(mouse) => {
                    let actions = reduce(&mut model, SessionUiInput::Mouse(mouse));
                    if apply_session_actions(projection, &mut model, &mut sink, actions)? {
                        return Ok(());
                    }
                    redraw = true;
                }
                Event::Resize(width, height) => {
                    reduce(&mut model, SessionUiInput::Resize(width, height));
                    redraw = true;
                }
                Event::Paste(value) => {
                    reduce(&mut model, SessionUiInput::Paste(value));
                    redraw = true;
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use latte_core::{
        CompactionStrategy, ContextUsage, IdSource, SessionEvent, SessionEventEnvelope,
        SessionEventId, SessionProviderBinding, SystemIdSource, TranscriptEntry, TranscriptEntryId,
        TurnId,
    };
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};
    use std::collections::VecDeque;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> SessionUiInput {
        SessionUiInput::Key(KeyEvent::new(code, modifiers))
    }

    fn snapshot(lifecycle: SessionLifecycle) -> SessionSnapshot {
        let ids = SystemIdSource::default();
        SessionSnapshot {
            session_id: SessionId::from_uuid(ids.next_uuid_v7()),
            session_revision: 1,
            sequence: 1,
            lifecycle,
            permission_mode: latte_core::PermissionMode::Ask,
            permission_mode_version: 0,
            binding: SessionProviderBinding {
                binding_version: 1,
                provider_name: "p".into(),
                provider_type: "t".into(),
                protocol: "p".into(),
                model: "m".into(),
                config_fingerprint: "c".into(),
                tools_fingerprint: "t".into(),
                aliases: std::collections::BTreeMap::default(),
                credential_ref_id: "ref".into(),
                data_scope_id: "scope".into(),
                credential_generation: 1,
            },
            latest_turn_id: None,
            active_turn_id: None,
            pending: None,
            turns: vec![],
            transcript: latte_core::TranscriptPage {
                entries: vec![TranscriptEntry {
                    entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
                    sequence: 1,
                    turn_id: None,
                    kind: TranscriptKind::User,
                    text: "hello".into(),
                    payload: None,
                    source_key: "u".into(),
                    created_at_ms: 1,
                }],
                next_after: Some(1),
                has_more: false,
            },
            focus: None,
        }
    }

    fn running_snapshot() -> SessionSnapshot {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::Running);
        session.latest_turn_id = Some(turn_id);
        session.active_turn_id = Some(turn_id);
        session.turns.push(latte_core::SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 0,
            status: SessionTurnStatus::Running,
            turn_revision: 1,
            completed_at_ms: None,
            failure_code: None,
        });
        session
    }

    fn session_summary(
        snapshot: &SessionSnapshot,
        title: &str,
        workspace_root: &str,
    ) -> SessionSummary {
        SessionSummary {
            session_id: snapshot.session_id,
            title: title.into(),
            workspace_root: workspace_root.into(),
            project_key: None,
            parent_session_id: None,
            lifecycle: snapshot.lifecycle,
            provider_name: snapshot.binding.provider_name.clone(),
            model: snapshot.binding.model.clone(),
            created_at_ms: 1,
            updated_at_ms: 2,
        }
    }

    fn assert_terminal_session_switching_available(lifecycle: SessionLifecycle) {
        let mut sessions = SessionUiModel {
            sessions: vec![snapshot(lifecycle)],
            composer: "/sessions".into(),
            ..Default::default()
        };
        assert_eq!(
            reduce(&mut sessions, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::ShowSessions { query: None }]
        );

        let mut new = SessionUiModel {
            sessions: vec![snapshot(lifecycle)],
            composer: "/new".into(),
            ..Default::default()
        };
        assert!(reduce(&mut new, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(new.active_session, Some(ActiveSession::SessionDraft));
    }

    struct ScriptedProjection {
        snapshots: VecDeque<Vec<SessionSnapshot>>,
        poll: SessionProjectionPoll,
    }

    impl SessionProjectionClient for ScriptedProjection {
        fn snapshots(&mut self) -> Result<Vec<SessionSnapshot>, String> {
            self.snapshots
                .pop_front()
                .ok_or_else(|| "no scripted snapshot".into())
        }

        fn session_catalog(&mut self) -> Result<Vec<SessionSummary>, String> {
            self.snapshots().map(|snapshots| {
                snapshots
                    .into_iter()
                    .map(|snapshot| SessionSummary {
                        session_id: snapshot.session_id,
                        title: snapshot
                            .transcript
                            .entries
                            .iter()
                            .find(|entry| entry.kind == TranscriptKind::User)
                            .map_or_else(|| "Untitled session".into(), |entry| entry.text.clone()),
                        workspace_root: String::new(),
                        project_key: None,
                        parent_session_id: None,
                        lifecycle: snapshot.lifecycle,
                        provider_name: snapshot.binding.provider_name,
                        model: snapshot.binding.model,
                        created_at_ms: snapshot
                            .transcript
                            .entries
                            .first()
                            .map_or(0, |entry| entry.created_at_ms),
                        updated_at_ms: snapshot
                            .transcript
                            .entries
                            .last()
                            .map_or(0, |entry| entry.created_at_ms),
                    })
                    .collect()
            })
        }

        fn session(&mut self, session_id: SessionId) -> Result<SessionSnapshot, String> {
            self.snapshots()?
                .into_iter()
                .find(|snapshot| snapshot.session_id == session_id)
                .ok_or_else(|| format!("session {session_id} was not found"))
        }

        fn exact_session_catalog(&mut self, query: &str) -> Result<Vec<SessionSummary>, String> {
            self.session_catalog().map(|sessions| {
                sessions
                    .into_iter()
                    .filter(|session| {
                        session.session_id.to_string() == query || session.title == query
                    })
                    .collect()
            })
        }

        fn search_session_catalog(&mut self, query: &str) -> Result<Vec<SessionSummary>, String> {
            let query = query.trim().to_lowercase();
            self.session_catalog().map(|sessions| {
                sessions
                    .into_iter()
                    .filter(|session| {
                        query.is_empty()
                            || session.title.to_lowercase().contains(&query)
                            || session.session_id.to_string().contains(&query)
                    })
                    .collect()
            })
        }

        fn poll(&mut self) -> SessionProjectionPoll {
            self.poll.clone()
        }

        fn context_usage(&mut self, _session_id: SessionId) -> Result<ContextUsage, String> {
            Err("context usage projection unavailable".into())
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn projection_defaults_and_action_adapter_cover_exact_open_and_refresh_paths() {
        let ready = snapshot(SessionLifecycle::Ready);
        let session_id = ready.session_id;
        let mut projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![ready.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        assert_eq!(projection.session_catalog().unwrap()[0].title, "hello");

        let mut projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![ready.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        assert_eq!(
            projection.session(session_id).unwrap().session_id,
            session_id
        );

        let mut projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![ready.clone()], vec![ready.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        assert_eq!(
            projection
                .exact_session("hello")
                .unwrap()
                .unwrap()
                .session_id,
            session_id
        );

        let mut sink = |_| Ok(());
        let mut missing_model = SessionUiModel::with_startup(test_startup());
        let mut projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![ready.clone()], vec![ready.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        assert!(
            !apply_session_actions(
                &mut projection,
                &mut missing_model,
                &mut sink,
                vec![SessionUiAction::ShowSessions {
                    query: Some("missing".into())
                }]
            )
            .unwrap()
        );

        let mut model = SessionUiModel::with_startup(test_startup());
        let mut projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![ready.clone()], vec![ready.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        assert!(
            !apply_session_actions(
                &mut projection,
                &mut model,
                &mut sink,
                vec![SessionUiAction::ShowSessions {
                    query: Some("hello".into())
                }]
            )
            .unwrap()
        );
        assert_eq!(model.selected_session().unwrap().session_id, session_id);

        let mut projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![ready.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        assert!(
            !apply_session_actions(
                &mut projection,
                &mut model,
                &mut sink,
                vec![SessionUiAction::OpenSession { session_id }]
            )
            .unwrap()
        );

        let mut projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![ready.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        assert!(
            !apply_session_actions(
                &mut projection,
                &mut model,
                &mut sink,
                vec![SessionUiAction::RefreshSnapshots]
            )
            .unwrap()
        );

        model.active_session = Some(ActiveSession::SessionDraft);
        let mut projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![ready.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        assert!(
            !apply_session_actions(
                &mut projection,
                &mut model,
                &mut sink,
                vec![SessionUiAction::RefreshSnapshots]
            )
            .unwrap()
        );

        model.active_session = None;
        let mut projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![ready]]),
            poll: SessionProjectionPoll::Empty,
        };
        assert!(
            !apply_session_actions(
                &mut projection,
                &mut model,
                &mut sink,
                vec![SessionUiAction::RefreshSnapshots]
            )
            .unwrap()
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn feedback_projection_inputs_and_all_event_variants_preserve_authority() {
        assert_eq!(
            SessionUiFeedback::submission(7, Ok("accepted".into())),
            SessionUiFeedback::SubmissionResult {
                submission_id: 7,
                result: Ok("accepted".into())
            }
        );
        assert_eq!(
            SessionUiFeedback::command(Err("offline".into())),
            SessionUiFeedback::Command(Err("offline".into()))
        );
        assert_eq!(
            SessionUiFeedback::model_switch(9, Ok("accepted".into())),
            SessionUiFeedback::ModelSwitchResult {
                switch_id: 9,
                result: Ok("accepted".into())
            }
        );

        let ids = SystemIdSource::default();
        let mut session = snapshot(SessionLifecycle::Running);
        let session_id = session.session_id;
        assert_eq!(
            SessionUiFeedback::assigned(8, session_id),
            SessionUiFeedback::SubmissionAssigned {
                submission_id: 8,
                session_id
            }
        );
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut model = SessionUiModel::default();
        reduce(&mut model, SessionUiInput::Resize(99, 31));
        assert_eq!(model.size, (99, 31));
        reduce(&mut model, SessionUiInput::Disconnected);
        assert!(!model.authority_enabled());
        reduce(
            &mut model,
            SessionUiInput::Progress(SessionTransientProgress::AssistantDelta {
                turn_id,
                text: "discarded while disconnected".into(),
            }),
        );
        assert!(model.progress.is_empty());
        reduce(&mut model, SessionUiInput::Connected);
        assert!(model.authority_enabled());
        reduce(&mut model, SessionUiInput::CommandError("stale".into()));
        assert_eq!(model.status, "Command rejected: stale");
        reduce(&mut model, SessionUiInput::CommandCompleted("done".into()));
        assert_eq!(model.status, "done");
        assert!(reduce(&mut model, SessionUiInput::Tick).is_empty());

        session.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: "permission".into(),
            description: "write".into(),
            expected_turn_revision: 1,
        });
        model.command_palette = true;
        model.help = true;
        reduce(&mut model, SessionUiInput::Snapshot(vec![session.clone()]));
        assert!(!model.command_palette);
        assert!(!model.help);

        let unknown = SessionEventEnvelope {
            protocol_version: latte_core::SESSION_PROTOCOL_VERSION,
            event_id: SessionEventId::from_uuid(ids.next_uuid_v7()),
            session_id: SessionId::from_uuid(ids.next_uuid_v7()),
            session_revision: 2,
            sequence: 2,
            event: SessionEvent::LifecycleChanged {
                lifecycle: SessionLifecycle::Ready,
                turn_id: None,
            },
        };
        assert_eq!(
            reduce(&mut model, SessionUiInput::Event(unknown)),
            vec![SessionUiAction::RefreshSnapshots]
        );

        model.sessions[0].pending = None;
        let lifecycle = SessionEventEnvelope {
            protocol_version: latte_core::SESSION_PROTOCOL_VERSION,
            event_id: SessionEventId::from_uuid(ids.next_uuid_v7()),
            session_id,
            session_revision: 2,
            sequence: 2,
            event: SessionEvent::LifecycleChanged {
                lifecycle: SessionLifecycle::Ready,
                turn_id: None,
            },
        };
        assert!(reduce(&mut model, SessionUiInput::Event(lifecycle)).is_empty());
        assert_eq!(model.sessions[0].lifecycle, SessionLifecycle::Ready);

        let run = latte_core::SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            status: SessionTurnStatus::Running,
            turn_revision: 1,
            completed_at_ms: None,
            failure_code: None,
        };
        let linked = SessionEventEnvelope {
            protocol_version: latte_core::SESSION_PROTOCOL_VERSION,
            event_id: SessionEventId::from_uuid(ids.next_uuid_v7()),
            session_id,
            session_revision: 3,
            sequence: 3,
            event: SessionEvent::TurnLinked { turn: run.clone() },
        };
        assert!(reduce(&mut model, SessionUiInput::Event(linked)).is_empty());
        assert_eq!(model.sessions[0].active_turn_id, Some(turn_id));
        assert_eq!(model.sessions[0].turns, vec![run]);

        let reconciliation = SessionEventEnvelope {
            protocol_version: latte_core::SESSION_PROTOCOL_VERSION,
            event_id: SessionEventId::from_uuid(ids.next_uuid_v7()),
            session_id,
            session_revision: 4,
            sequence: 4,
            event: SessionEvent::ReconciliationRequired {
                turn_id,
                effect_id: EffectId::new("effect-1").unwrap(),
            },
        };
        assert!(reduce(&mut model, SessionUiInput::Event(reconciliation)).is_empty());
        assert_eq!(
            model.reconciliation_hint,
            Some((session_id, EffectId::new("effect-1").unwrap()))
        );
    }

    #[test]
    fn progress_editor_and_submission_boundaries_are_bounded_and_correlated() {
        let turn_id = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let mut model = SessionUiModel::default();
        for text in ["one", " two"] {
            record_progress(
                &mut model,
                SessionTransientProgress::AssistantDelta {
                    turn_id,
                    text: text.into(),
                },
            );
        }
        for number in [1, 2] {
            record_progress(
                &mut model,
                SessionTransientProgress::ProviderAttempt { turn_id, number },
            );
        }
        for detail in ["starting", "complete"] {
            record_progress(
                &mut model,
                SessionTransientProgress::ToolProgress {
                    turn_id,
                    name: "read_file".into(),
                    detail: detail.into(),
                },
            );
        }
        assert_eq!(model.progress.len(), 3);
        assert!(matches!(
            &model.progress[0],
            SessionTransientProgress::AssistantDelta { text, .. } if text == "one two"
        ));
        assert!(matches!(
            &model.progress[1],
            SessionTransientProgress::ProviderAttempt { number: 2, .. }
        ));
        assert!(matches!(
            &model.progress[2],
            SessionTransientProgress::ToolProgress { detail, .. } if detail == "complete"
        ));

        let mut editor = String::new();
        append_editor_text(&mut editor, "safe\u{1b}[31mred\u{7}\n\tend", 12);
        assert!(!editor.contains('\u{1b}'));
        assert!(!editor.contains('\u{7}'));
        assert!(editor.len() <= 12);
        let mut bounded = "ab".into();
        append_bounded(&mut bounded, "éz", 4);
        assert_eq!(bounded, "abé");

        model.composer = "first".into();
        assert!(matches!(
            submit_composer(&mut model).as_slice(),
            [SessionUiAction::Start { .. }]
        ));
        let first_id = model.pending_submission.as_ref().unwrap().submission_id;
        reduce(
            &mut model,
            SessionUiInput::SubmissionCompleted {
                submission_id: first_id,
            },
        );
        assert!(model.status.contains("synchronizing"));
        reduce(
            &mut model,
            SessionUiInput::SubmissionError {
                submission_id: first_id + 1,
            },
        );
        assert!(model.pending_submission.is_some());
        reduce(
            &mut model,
            SessionUiInput::SubmissionError {
                submission_id: first_id,
            },
        );
        reduce(&mut model, SessionUiInput::Snapshot(Vec::new()));
        assert_eq!(model.composer, "first");
        assert!(model.pending_submission.is_none());
    }

    #[test]
    fn projection_helpers_reject_private_or_malformed_payloads_and_keep_safe_metadata() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::Running);
        session.active_turn_id = Some(turn_id);
        session.transcript.entries = vec![
            transcript_entry(
                &ids,
                1,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "run",
                Some(serde_json::json!({
                    "descriptor": {
                        "effect_id": "effect-process",
                        "tool_call_id": "call-process",
                        "name": "process",
                        "input": {
                            "path": "src/lib.rs",
                            "query": "needle",
                            "cwd": ".",
                            "argv": ["cargo", "test", 7]
                        }
                    }
                })),
            ),
            transcript_entry(
                &ids,
                2,
                Some(turn_id),
                TranscriptKind::System,
                "started",
                Some(serde_json::json!({"status":"started","effect_id":"effect-process"})),
            ),
            transcript_entry(
                &ids,
                3,
                Some(turn_id),
                TranscriptKind::ToolResult,
                "orphan failed",
                Some(serde_json::json!({"tool_call_id":"other","name":"fallback","error":{}})),
            ),
            transcript_entry(
                &ids,
                4,
                Some(turn_id),
                TranscriptKind::Completion,
                "done",
                Some(serde_json::json!({"handoff":"invalid"})),
            ),
            transcript_entry(
                &ids,
                5,
                None,
                TranscriptKind::System,
                "standalone started",
                Some(serde_json::json!({"status":"started","effect_id":"unmatched"})),
            ),
        ];
        let groups = project_transcript(&session);
        assert_eq!(groups.len(), 2);
        let actions = groups
            .iter()
            .flat_map(|group| &group.items)
            .filter(|item| matches!(item, PresentationItem::Action { .. }))
            .count();
        assert_eq!(actions, 2);
        let metadata = tool_metadata(&session.transcript.entries[0]);
        assert!(
            metadata
                .iter()
                .any(|(label, value)| label == "Target" && value == "src/lib.rs")
        );
        assert!(
            metadata
                .iter()
                .any(|(label, value)| label == "Query" && value == "needle")
        );
        assert!(
            metadata
                .iter()
                .any(|(label, value)| label == "Directory" && value == ".")
        );
        assert!(
            metadata
                .iter()
                .any(|(label, value)| label == "Command" && value == "cargo test")
        );
        assert!(completion_handoff(&session.transcript.entries[3]).is_none());

        let invalid = transcript_entry(
            &ids,
            6,
            None,
            TranscriptKind::Failure,
            "invalid",
            Some(serde_json::json!({"value":"bad\nidentifier"})),
        );
        assert!(payload_string(&invalid, &["missing"]).is_none());
        assert!(payload_string(&invalid, &["value"]).is_none());
        assert_eq!(turn_heading(&session, None), "Session");
        assert_eq!(turn_heading(&session, Some(turn_id)), "Turn activity");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn adapter_helpers_cover_refresh_errors_feedback_and_safe_reconciliation_parsing() {
        let mut projection = ScriptedProjection {
            snapshots: VecDeque::new(),
            poll: SessionProjectionPoll::Empty,
        };
        let mut model = SessionUiModel::default();
        let mut sink = |_| Ok(());
        assert!(matches!(
            apply_session_actions(
                &mut projection,
                &mut model,
                &mut sink,
                vec![SessionUiAction::RefreshSnapshots]
            ),
            Err(TuiError::Action(error)) if error == "no scripted snapshot"
        ));
        assert!(
            apply_session_actions(
                &mut projection,
                &mut model,
                &mut sink,
                vec![SessionUiAction::Quit]
            )
            .unwrap()
        );
        let session_id = snapshot(SessionLifecycle::Ready).session_id;
        let mut failing_sink = |_| Err("rejected".into());
        assert!(matches!(
            apply_session_actions(
                &mut projection,
                &mut model,
                &mut failing_sink,
                vec![SessionUiAction::Cancel { session_id }]
            ),
            Err(TuiError::Action(error)) if error == "rejected"
        ));

        let (feedback_tx, feedback_rx) = std::sync::mpsc::channel();
        let (progress_tx, progress_rx) = std::sync::mpsc::channel();
        model.pending_submission = Some(PendingSubmission {
            submission_id: 7,
            prompt: "restore this prompt".into(),
            session_id: None,
            after_sequence: 0,
        });
        let ids = SystemIdSource::default();
        model.pending_input_submission = Some(PendingInputSubmission {
            submission_id: 8,
            session_id: SessionId::from_uuid(ids.next_uuid_v7()),
            turn_id: TurnId::from_uuid(ids.next_uuid_v7()),
            request_id: "input-1".into(),
            value: "restore this input".into(),
            after_sequence: 0,
        });
        let switch_session_id = SessionId::from_uuid(ids.next_uuid_v7());
        model.pending_model_switch = Some(PendingModelSwitch {
            switch_id: 9,
            session_id: switch_session_id,
            provider_name: "p".into(),
            model: "next".into(),
        });
        feedback_tx
            .send(SessionUiFeedback::assigned(7, switch_session_id))
            .unwrap();
        feedback_tx
            .send(SessionUiFeedback::submission(7, Ok("accepted".into())))
            .unwrap();
        feedback_tx
            .send(SessionUiFeedback::submission(7, Err("rejected".into())))
            .unwrap();
        feedback_tx
            .send(SessionUiFeedback::input_submission(
                8,
                Ok("accepted".into()),
            ))
            .unwrap();
        feedback_tx
            .send(SessionUiFeedback::input_submission(
                8,
                Err("rejected".into()),
            ))
            .unwrap();
        feedback_tx
            .send(SessionUiFeedback::command(Ok("command done".into())))
            .unwrap();
        feedback_tx
            .send(SessionUiFeedback::command(Err("command failed".into())))
            .unwrap();
        feedback_tx
            .send(SessionUiFeedback::model_switch(9, Ok("accepted".into())))
            .unwrap();
        feedback_tx
            .send(SessionUiFeedback::model_switch(99, Err("stale".into())))
            .unwrap();
        progress_tx
            .send(SessionTransientProgress::ProviderAttempt {
                turn_id: TurnId::from_uuid(SystemIdSource::default().next_uuid_v7()),
                number: 1,
            })
            .unwrap();
        let (changed, actions) = drain_runtime_updates(&mut model, &feedback_rx, &progress_rx);
        assert!(changed);
        assert_eq!(
            actions,
            vec![
                SessionUiAction::RefreshSnapshots,
                SessionUiAction::RefreshSnapshots,
                SessionUiAction::RefreshSnapshots
            ]
        );
        assert_eq!(model.status, "Model switch accepted; synchronizing session");
        assert!(model.pending_submission.is_some());
        reduce(&mut model, SessionUiInput::Snapshot(Vec::new()));
        assert!(model.pending_submission.is_none());
        assert_eq!(model.composer, "restore this prompt");
        assert!(model.progress.is_empty());
        assert_eq!(
            drain_runtime_updates(&mut model, &feedback_rx, &progress_rx),
            (false, Vec::new())
        );

        let mut safe = snapshot(SessionLifecycle::ReconciliationRequired);
        safe.transcript.entries.push(transcript_entry(
            &SystemIdSource::default(),
            2,
            None,
            TranscriptKind::Failure,
            "unknown",
            Some(serde_json::json!({"status":"unknown","effect_id":"safe-effect"})),
        ));
        assert_eq!(
            reconciliation_effect_from_snapshot(&safe)
                .as_ref()
                .map(EffectId::as_str),
            Some("safe-effect")
        );
        safe.transcript.entries.last_mut().unwrap().payload =
            Some(serde_json::json!({"status":"unknown","effect_id":"bad\neffect"}));
        assert!(reconciliation_effect_from_snapshot(&safe).is_none());
        safe.lifecycle = SessionLifecycle::Ready;
        assert!(reconciliation_effect_from_snapshot(&safe).is_none());
        assert_eq!(
            permission_context("\n\r"),
            "[operation summary unavailable]"
        );
        assert!(permission_context(&"x".repeat(500)).ends_with('…'));
        assert_eq!(connection_label(ConnectionState::Connected), "Connected");
        assert_eq!(
            connection_label(ConnectionState::Disconnected),
            "Disconnected"
        );
        assert_eq!(
            connection_label(ConnectionState::SnapshotRequired),
            "Snapshot required"
        );
    }

    #[test]
    fn lagged_projection_refreshes_current_snapshot_without_command_sink_help() {
        let mut stale = snapshot(SessionLifecycle::Running);
        stale.transcript.entries[0].text = "stale card".into();
        let mut current = stale.clone();
        current.session_revision = 2;
        current.sequence = 2;
        current.lifecycle = SessionLifecycle::Ready;
        current.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(SystemIdSource::default().next_uuid_v7()),
            sequence: 2,
            turn_id: None,
            kind: TranscriptKind::Completion,
            text: "current card after event gap".into(),
            payload: None,
            source_key: "current".into(),
            created_at_ms: 2,
        });
        let mut projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![current]]),
            poll: SessionProjectionPoll::Lagged(3),
        };
        let mut model = SessionUiModel::default();
        reduce(&mut model, SessionUiInput::Snapshot(vec![stale]));
        model
            .progress
            .push(SessionTransientProgress::AssistantDelta {
                turn_id: TurnId::from_uuid(SystemIdSource::default().next_uuid_v7()),
                text: "non-durable delta".into(),
            });
        let actions = match projection.poll() {
            SessionProjectionPoll::Lagged(_) => reduce(&mut model, SessionUiInput::Lagged),
            other => panic!("expected lagged projection, got {other:?}"),
        };
        let mut dispatched = Vec::new();
        assert!(
            !apply_session_actions(
                &mut projection,
                &mut model,
                &mut |action| {
                    dispatched.push(action);
                    Ok(())
                },
                actions,
            )
            .unwrap()
        );
        assert_eq!(model.connection, ConnectionState::Connected);
        assert!(model.progress.is_empty());
        assert_eq!(model.sessions[0].lifecycle, SessionLifecycle::Ready);
        assert!(
            model.sessions[0]
                .transcript
                .entries
                .iter()
                .any(|entry| entry.text == "current card after event gap")
        );
        assert!(
            dispatched.is_empty(),
            "RefreshSnapshots is consumed by the projection adapter, not ignored by production sink"
        );
    }

    #[test]
    fn snapshot_focus_uses_projection_order_and_preserves_identity() {
        let mut first = snapshot(SessionLifecycle::Ready);
        first.sequence = 1;
        let mut second = snapshot(SessionLifecycle::Running);
        second.sequence = 99;
        let first_id = first.session_id;
        let second_id = second.session_id;
        let mut model = SessionUiModel::default();

        reduce(
            &mut model,
            SessionUiInput::Snapshot(vec![first.clone(), second.clone()]),
        );
        assert_eq!(
            model.selected_session().map(|session| session.session_id),
            Some(first_id)
        );

        reduce(&mut model, SessionUiInput::Snapshot(vec![second, first]));
        assert_eq!(model.selected, 1);
        assert_eq!(
            model.selected_session().map(|session| session.session_id),
            Some(first_id)
        );
        assert_ne!(first_id, second_id);
    }

    #[test]
    fn reconciliation_requires_ctrl_r_then_ctrl_a_and_enter_is_inert() {
        let mut session = snapshot(SessionLifecycle::ReconciliationRequired);
        let effect_id = "session-effect-safe-42";
        session.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(SystemIdSource::default().next_uuid_v7()),
            sequence: 2,
            turn_id: None,
            kind: TranscriptKind::Failure,
            text: "effect outcome unknown; reconciliation required".into(),
            payload: Some(serde_json::json!({
                "effect_id": effect_id,
                "status": "unknown"
            })),
            source_key: "unknown-effect".into(),
            created_at_ms: 2,
        });
        let session_id = session.session_id;
        let mut model = SessionUiModel {
            sessions: vec![session],
            ..Default::default()
        };
        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert!(model.reconciliation_confirmation.is_none());
        assert!(reduce(&mut model, key(KeyCode::Char('r'), KeyModifiers::CONTROL)).is_empty());
        assert_eq!(
            model.reconciliation_confirmation,
            Some((session_id, EffectId::new(effect_id).unwrap()))
        );
        let composer_before = model.composer.clone();
        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(model.composer, composer_before);
        assert_eq!(
            reduce(&mut model, key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            vec![SessionUiAction::ReconcileUnknown {
                session_id,
                effect_id: EffectId::new(effect_id).unwrap(),
            }]
        );
    }

    #[test]
    fn test_backend_renders_reconciliation_as_a_scoped_attention_card() {
        let mut session = snapshot(SessionLifecycle::ReconciliationRequired);
        let effect_id = "authoritative-reconciliation-effect-43";
        session.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(SystemIdSource::default().next_uuid_v7()),
            sequence: 2,
            turn_id: None,
            kind: TranscriptKind::Failure,
            text: "effect outcome unknown; reconciliation required".into(),
            payload: Some(serde_json::json!({
                "effect_id": effect_id,
                "status": "unknown"
            })),
            source_key: "unknown-effect-render".into(),
            created_at_ms: 2,
        });
        let model = SessionUiModel {
            sessions: vec![session],
            ..Default::default()
        };

        let screen = rendered(&model, 100, 30);

        assert!(screen.contains("┌ Reconciliation required"));
        assert!(screen.contains(effect_id));
        assert!(screen.contains("Ctrl+R review acknowledgement · Enter does nothing"));
        assert!(!screen.contains("Transcript · Navigation"));
        assert!(!screen.contains("Composer ·"));
    }

    #[test]
    fn enter_sends_shift_enter_inserts_newline_and_permission_enter_is_inert() {
        let mut model = SessionUiModel {
            sessions: vec![snapshot(SessionLifecycle::Ready)],
            ..Default::default()
        };
        reduce(
            &mut model,
            SessionUiInput::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
        );
        reduce(
            &mut model,
            SessionUiInput::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
        );
        assert_eq!(model.composer, "x\n");
        assert!(matches!(
            reduce(
                &mut model,
                SessionUiInput::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            )
            .as_slice(),
            [SessionUiAction::FollowUp { prompt, .. }] if prompt == "x\n"
        ));
        assert!(model.composer.is_empty());
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        model.sessions[0].pending = Some(SessionPendingRequest::Permission {
            turn_id: run,
            request_id: "p".into(),
            description: "write".into(),
            expected_turn_revision: 2,
        });
        model.composer = "kept".into();
        model.input = "also kept".into();
        for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
            assert!(
                reduce(
                    &mut model,
                    SessionUiInput::Key(KeyEvent::new(KeyCode::Enter, modifiers))
                )
                .is_empty()
            );
        }
        assert_eq!(model.composer, "kept");
        assert_eq!(model.input, "also kept");

        let ids = SystemIdSource::default();
        let failed_turn = TurnId::from_uuid(ids.next_uuid_v7());
        let mut retryable_failure = snapshot(SessionLifecycle::Ready);
        retryable_failure.latest_turn_id = Some(failed_turn);
        retryable_failure
            .turns
            .push(latte_core::SessionTurnSummary {
                turn_id: failed_turn,
                parent_turn_id: None,
                turn_ordinal: 0,
                status: SessionTurnStatus::Failed,
                turn_revision: 2,
                completed_at_ms: Some(2),
                failure_code: None,
            });
        retryable_failure.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
            sequence: 2,
            turn_id: Some(failed_turn),
            kind: TranscriptKind::Failure,
            text: "provider configuration failed".into(),
            payload: None,
            source_key: "provider-failure".into(),
            created_at_ms: 2,
        });
        let mut after_error = SessionUiModel {
            sessions: vec![retryable_failure],
            ..Default::default()
        };
        assert!(
            reduce(
                &mut after_error,
                key(KeyCode::Char('a'), KeyModifiers::NONE)
            )
            .is_empty()
        );
        assert!(reduce(&mut after_error, key(KeyCode::Enter, KeyModifiers::SHIFT)).is_empty());
        assert!(
            reduce(
                &mut after_error,
                key(KeyCode::Char('b'), KeyModifiers::NONE)
            )
            .is_empty()
        );
        assert_eq!(after_error.composer, "a\nb");
        assert!(after_error.pending_submission.is_none());
    }

    #[test]
    fn permission_allow_requires_exact_ctrl_a() {
        let turn_id = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::WaitingPermission);
        session.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: "permission-exact-chord".into(),
            description: "write".into(),
            expected_turn_revision: 2,
        });
        let session_id = session.session_id;
        let mut model = SessionUiModel {
            sessions: vec![session],
            composer: "kept".into(),
            input: "also kept".into(),
            ..Default::default()
        };

        for modifiers in [
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ] {
            assert!(reduce(&mut model, key(KeyCode::Char('a'), modifiers)).is_empty());
        }
        assert_eq!(model.composer, "kept");
        assert_eq!(model.input, "also kept");
        assert!(
            reduce(&mut model, key(KeyCode::Char('d'), KeyModifiers::NONE)).is_empty(),
            "a buffered denial must not resolve an unseen permission request"
        );
        reduce(&mut model, SessionUiInput::FrameRendered);
        assert_eq!(
            reduce(&mut model, key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            vec![SessionUiAction::ResolvePermission {
                session_id,
                request_id: "permission-exact-chord".into(),
                allow: true,
            }]
        );
    }

    #[test]
    fn reconciliation_confirm_requires_exact_ctrl_a() {
        let mut session = snapshot(SessionLifecycle::ReconciliationRequired);
        let effect_id = "effect-exact-confirm";
        session.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(SystemIdSource::default().next_uuid_v7()),
            sequence: 2,
            turn_id: None,
            kind: TranscriptKind::Failure,
            text: "effect outcome unknown; reconciliation required".into(),
            payload: Some(serde_json::json!({
                "effect_id": effect_id,
                "status": "unknown"
            })),
            source_key: "unknown-effect-exact-confirm".into(),
            created_at_ms: 2,
        });
        let session_id = session.session_id;
        let mut model = SessionUiModel {
            sessions: vec![session],
            reconciliation_confirmation: Some((session_id, EffectId::new(effect_id).unwrap())),
            composer: "kept".into(),
            input: "also kept".into(),
            ..Default::default()
        };

        for modifiers in [
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ] {
            assert!(reduce(&mut model, key(KeyCode::Char('a'), modifiers)).is_empty());
            assert!(model.reconciliation_confirmation.is_some());
        }
        assert_eq!(model.composer, "kept");
        assert_eq!(model.input, "also kept");
        assert_eq!(
            reduce(&mut model, key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            vec![SessionUiAction::ReconcileUnknown {
                session_id,
                effect_id: EffectId::new(effect_id).unwrap(),
            }]
        );
        assert!(model.reconciliation_confirmation.is_none());
    }

    #[test]
    fn empty_enter_is_inert_and_plain_enter_dispatches_exactly_one_start() {
        let mut model = SessionUiModel::default();

        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        model.composer = "  \t".into();
        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(model.composer, "  \t");

        model.composer = "inspect this repository".into();
        assert_eq!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::Start {
                submission_id: 1,
                prompt: "inspect this repository".into(),
            }]
        );
        assert!(model.composer.is_empty());

        model.composer = "release must not submit".into();
        assert!(
            reduce(
                &mut model,
                SessionUiInput::Key(KeyEvent::new_with_kind(
                    KeyCode::Enter,
                    KeyModifiers::NONE,
                    KeyEventKind::Release,
                )),
            )
            .is_empty()
        );
        assert_eq!(model.composer, "release must not submit");

        let mut compatibility = SessionUiModel {
            composer: "submit with the advertised idle chord".into(),
            ..Default::default()
        };
        assert_eq!(
            reduce(
                &mut compatibility,
                key(KeyCode::Enter, KeyModifiers::CONTROL)
            ),
            vec![SessionUiAction::Start {
                submission_id: 1,
                prompt: "submit with the advertised idle chord".into(),
            }]
        );
    }

    #[test]
    fn submission_is_immediately_visible_and_duplicate_enter_is_inert() {
        let mut model = SessionUiModel {
            composer: "optimistic-sentinel".into(),
            ..Default::default()
        };

        assert!(matches!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).as_slice(),
            [SessionUiAction::Start {
                submission_id: 1,
                prompt
            }] if prompt == "optimistic-sentinel"
        ));
        assert!(rendered(&model, 120, 40).contains("optimistic-sentinel"));
        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert!(reduce_paste_for_test(&mut model, "duplicate").is_empty());
        assert_eq!(model.composer, "duplicate");
        assert_eq!(
            model
                .pending_submission
                .as_ref()
                .map(|pending| pending.prompt.as_str()),
            Some("optimistic-sentinel")
        );
    }

    #[test]
    fn matching_durable_user_entry_replaces_optimistic_card_exactly_once() {
        let ids = SystemIdSource::default();
        let mut model = SessionUiModel {
            composer: "durable-sentinel".into(),
            ..Default::default()
        };
        reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        let mut session = snapshot(SessionLifecycle::Running);
        reduce(
            &mut model,
            SessionUiInput::SubmissionAssigned {
                submission_id: 1,
                session_id: session.session_id,
            },
        );
        reduce(&mut model, SessionUiInput::Snapshot(vec![session.clone()]));
        assert!(model.pending_submission.is_some());
        assert!(rendered(&model, 120, 40).contains("durable-sentinel"));
        session.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
            sequence: 2,
            turn_id: None,
            kind: TranscriptKind::User,
            text: "durable-sentinel".into(),
            payload: None,
            source_key: "session:create:user".into(),
            created_at_ms: 2,
        });

        reduce(&mut model, SessionUiInput::Snapshot(vec![session]));

        assert!(model.pending_submission.is_none());
        assert_eq!(
            rendered(&model, 120, 40)
                .matches("durable-sentinel")
                .count(),
            1
        );
    }

    #[test]
    fn failed_submission_restoration_defers_and_then_restores_the_next_draft() {
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let mut model = SessionUiModel {
            composer: "next draft\nsecond line".into(),
            pending_submission: Some(PendingSubmission {
                submission_id: 1,
                prompt: "retry me".into(),
                session_id: Some(session_id),
                after_sequence: 0,
            }),
            ..Default::default()
        };

        restore_pending_submission(&mut model);
        assert_eq!(model.composer, "retry me");
        assert_eq!(
            model.deferred_composer_text.as_deref(),
            Some("next draft\nsecond line")
        );

        model.composer.clear();
        model.pending_submission = Some(PendingSubmission {
            submission_id: 2,
            prompt: "retry me".into(),
            session_id: Some(session_id),
            after_sequence: 0,
        });
        let mut session = snapshot(SessionLifecycle::Running);
        session.session_id = session_id;
        session.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
            sequence: 1,
            turn_id: session.active_turn_id,
            kind: TranscriptKind::User,
            text: "retry me".into(),
            payload: None,
            source_key: "session:create:user".into(),
            created_at_ms: 1,
        });

        reduce(&mut model, SessionUiInput::Snapshot(vec![session]));
        assert!(model.pending_submission.is_none());
        assert!(model.deferred_composer_text.is_none());
        assert_eq!(model.composer, "next draft\nsecond line");
    }

    #[test]
    fn submission_reconciliation_uses_redacted_text_and_submission_source_identity() {
        let ids = SystemIdSource::default();
        let secret_prompt = "token=provider-secret";
        let mut model = SessionUiModel {
            composer: secret_prompt.into(),
            ..Default::default()
        };
        reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        let mut session = running_snapshot();
        reduce(
            &mut model,
            SessionUiInput::SubmissionAssigned {
                submission_id: 1,
                session_id: session.session_id,
            },
        );
        session.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
            sequence: 2,
            turn_id: session.active_turn_id,
            kind: TranscriptKind::User,
            text: redact_session_text(secret_prompt),
            payload: None,
            source_key: format!(
                "{}:input:answer:card",
                session.active_turn_id.expect("running fixture")
            ),
            created_at_ms: 2,
        });
        reduce(&mut model, SessionUiInput::Snapshot(vec![session.clone()]));
        assert!(model.pending_submission.is_some());

        session.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
            sequence: 3,
            turn_id: session.active_turn_id,
            kind: TranscriptKind::User,
            text: redact_session_text(secret_prompt),
            payload: None,
            source_key: "session:create:user".into(),
            created_at_ms: 3,
        });
        reduce(&mut model, SessionUiInput::Snapshot(vec![session]));
        assert!(model.pending_submission.is_none());
    }

    #[test]
    fn terminal_session_rejects_new_prompt_and_restores_a_rejected_mailbox_submission() {
        let mut terminal = snapshot(SessionLifecycle::Failed);
        let mut model = SessionUiModel {
            sessions: vec![terminal.clone()],
            composer: "keep me".into(),
            ..Default::default()
        };
        assert!(submit_composer(&mut model).is_empty());
        assert_eq!(model.composer, "keep me");
        assert!(model.pending_submission.is_none());

        let running = running_snapshot();
        let session_id = running.session_id;
        reduce(&mut model, SessionUiInput::Snapshot(vec![running]));
        model.composer = "queued once".into();
        let actions = submit_composer(&mut model);
        assert!(matches!(
            actions.as_slice(),
            [SessionUiAction::QueueFollowUp { session_id: observed, prompt, .. }]
                if *observed == session_id && prompt == "queued once"
        ));
        let submission_id = model.pending_submission.as_ref().unwrap().submission_id;
        reduce(
            &mut model,
            SessionUiInput::SubmissionError { submission_id },
        );
        terminal.session_id = session_id;
        terminal.active_turn_id = None;
        terminal.pending = None;
        reduce(&mut model, SessionUiInput::Snapshot(vec![terminal]));
        assert_eq!(model.composer, "queued once");
        assert!(model.pending_submission.is_none());
        assert!(command_context(&model).session_switch_available());
    }

    #[test]
    fn input_submission_restores_only_after_exact_snapshot_reconciliation() {
        let ids = SystemIdSource::default();
        let mut session = running_snapshot();
        let turn_id = session.active_turn_id.expect("running fixture");
        session.lifecycle = SessionLifecycle::WaitingInput;
        session.pending = Some(SessionPendingRequest::Input {
            turn_id,
            request_id: "request-1".into(),
            prompt: "value".into(),
            expected_turn_revision: 1,
        });
        let session_id = session.session_id;
        let mut model = SessionUiModel::default();
        reduce(&mut model, SessionUiInput::Snapshot(vec![session.clone()]));
        reduce(&mut model, key(KeyCode::Char('a'), KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Enter, KeyModifiers::SHIFT));
        reduce(&mut model, key(KeyCode::Char('b'), KeyModifiers::NONE));
        assert!(matches!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).as_slice(),
            [SessionUiAction::ProvideInput { value, .. }] if value == "a\nb"
        ));
        assert!(model.input.is_empty());
        assert_eq!(
            reduce(
                &mut model,
                SessionUiInput::InputSubmissionError { submission_id: 1 }
            ),
            vec![SessionUiAction::RefreshSnapshots]
        );
        assert!(model.input.is_empty());
        reduce(&mut model, SessionUiInput::Snapshot(vec![session.clone()]));
        assert_eq!(model.input, "a\nb");

        model.input.clear();
        reduce(&mut model, key(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(matches!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).as_slice(),
            [SessionUiAction::ProvideInput { .. }]
        ));
        session.sequence = 2;
        session.lifecycle = SessionLifecycle::Running;
        session.pending = None;
        session.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
            sequence: 2,
            turn_id: Some(turn_id),
            kind: TranscriptKind::User,
            text: "x".into(),
            payload: None,
            source_key: format!("{turn_id}:input:request-1:card"),
            created_at_ms: 2,
        });
        reduce(&mut model, SessionUiInput::Snapshot(vec![session]));
        assert!(model.pending_input_submission.is_none());
        assert!(model.input.is_empty());
        assert_eq!(model.sessions[0].session_id, session_id);
    }

    #[test]
    fn correlated_failure_restores_exact_prompt_and_stale_feedback_is_ignored() {
        let exact = "retry this\nwithout losing whitespace  ";
        let mut model = SessionUiModel {
            composer: exact.into(),
            ..Default::default()
        };
        reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));

        reduce(
            &mut model,
            SessionUiInput::SubmissionError { submission_id: 99 },
        );
        assert!(model.composer.is_empty());
        assert!(model.pending_submission.is_some());

        reduce(
            &mut model,
            SessionUiInput::SubmissionError { submission_id: 1 },
        );
        reduce(&mut model, SessionUiInput::Snapshot(Vec::new()));
        assert_eq!(model.composer, exact);
        assert!(model.pending_submission.is_none());
        let screen = rendered(&model, 120, 40);
        assert!(screen.contains("Unable to persist submission"));
        assert!(screen.contains("prompt has been restored"));
        assert!(!screen.contains("OPENAI_API_KEY=super-secret"));

        let retry = reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            retry.as_slice(),
            [SessionUiAction::Start {
                submission_id: 2,
                prompt
            }] if prompt == exact
        ));
        reduce(
            &mut model,
            SessionUiInput::SubmissionError { submission_id: 1 },
        );
        assert!(model.composer.is_empty());
        assert_eq!(
            model
                .pending_submission
                .as_ref()
                .map(|pending| pending.submission_id),
            Some(2)
        );
    }

    fn reduce_paste_for_test(model: &mut SessionUiModel, value: &str) -> Vec<SessionUiAction> {
        reduce(model, SessionUiInput::Paste(value.into()))
    }

    #[test]
    fn reconciliation_consumes_plain_and_shift_enter_without_mutation() {
        let mut session = snapshot(SessionLifecycle::ReconciliationRequired);
        let ids = SystemIdSource::default();
        session.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
            sequence: 2,
            turn_id: None,
            kind: TranscriptKind::Failure,
            text: "effect outcome unknown; reconciliation required".into(),
            payload: Some(serde_json::json!({
                "effect_id": "effect-shift-enter-inert",
                "status": "unknown"
            })),
            source_key: "unknown-effect-shift-enter".into(),
            created_at_ms: 2,
        });
        let session_revision = session.session_revision;
        let pending_before = session.pending.clone();
        let mut model = SessionUiModel {
            sessions: vec![session],
            composer: "kept".into(),
            input: "also kept".into(),
            ..Default::default()
        };

        for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
            assert!(reduce(&mut model, key(KeyCode::Enter, modifiers)).is_empty());
        }
        assert_eq!(model.composer, "kept");
        assert_eq!(model.input, "also kept");
        assert_eq!(model.sessions[0].session_revision, session_revision);
        assert_eq!(model.sessions[0].pending, pending_before);
        assert!(model.reconciliation_confirmation.is_none());
    }

    #[test]
    fn permission_card_shows_redacted_bounded_operation_context_before_ctrl_a() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::WaitingPermission);
        session.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: "permission-card".into(),
            description: "Write src/generated.rs (create or replace; 43 bytes of content) api_key=live-secret-value\n\u{1b}[31m".into(),
            expected_turn_revision: 2,
        });
        let mut model = SessionUiModel {
            sessions: vec![session.clone()],
            size: (100, 20),
            ..Default::default()
        };
        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        reduce(&mut model, SessionUiInput::FrameRendered);
        assert_eq!(
            reduce(&mut model, key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            vec![SessionUiAction::ResolvePermission {
                session_id: session.session_id,
                request_id: "permission-card".into(),
                allow: true,
            }]
        );
        let backend = TestBackend::new(100, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(frame, &model)).unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        assert!(rendered.contains("Permission required"));
        assert!(rendered.contains("Write src/generated.rs"));
        assert!(rendered.contains("create or replace; 43 bytes"));
        assert!(rendered.contains("[d] Deny"));
        assert!(rendered.contains("[Ctrl+A] Allow once"));
        assert!(rendered.contains("Enter does nothing"));
        assert!(!rendered.contains("live-secret-value"));
        assert!(!rendered.contains('\u{1b}'));
    }

    #[test]
    fn process_permission_card_is_pinned_at_the_active_waterfall_tail() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let request_id = "process-permission-card";
        let mut session = snapshot(SessionLifecycle::WaitingPermission);
        session.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: request_id.into(),
            description: "Run argv: git status (cwd: .)".into(),
            expected_turn_revision: 2,
        });
        session.transcript.entries.push(transcript_entry(
            &ids,
            2,
            Some(turn_id),
            TranscriptKind::ToolCall,
            "Run argv: git status (cwd: .)",
            Some(serde_json::json!({
                "descriptor": {
                    "effect_id": request_id,
                    "name": "process",
                    "input": {
                        "argv": ["git", "status"],
                        "cwd": "."
                    }
                }
            })),
        ));
        let buffer = rendered_buffer(
            &SessionUiModel {
                sessions: vec![session],
                ..Default::default()
            },
            120,
            40,
        );
        let rendered = buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        let (_, card_y) = find_symbol(&buffer, "┌").expect("process permission card");

        assert!(card_y > 20, "permission card must stay near the composer");
        assert!(rendered.contains("Permission required"));
        assert!(rendered.contains("Operation  Run process"));
        assert!(rendered.contains("Target     ."));
        assert!(rendered.contains("Run argv: git status (cwd: .)"));
        assert!(rendered.contains("[d] Deny"));
        assert!(rendered.contains("[Ctrl+A] Allow once"));
    }

    #[test]
    fn gap_clears_progress_after_mailbox_submission() {
        let turn_id = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let mut model = SessionUiModel {
            sessions: vec![running_snapshot()],
            composer: "later".into(),
            ..Default::default()
        };
        reduce(
            &mut model,
            SessionUiInput::Progress(SessionTransientProgress::AssistantDelta {
                turn_id,
                text: "partial".into(),
            }),
        );
        reduce(
            &mut model,
            SessionUiInput::Progress(SessionTransientProgress::AssistantDelta {
                turn_id,
                text: " delta".into(),
            }),
        );
        assert!(matches!(
            model.progress.as_slice(),
            [SessionTransientProgress::AssistantDelta { text, .. }] if text == "partial delta"
        ));
        assert!(!model.progress.is_empty());
        assert!(matches!(
            reduce(
                &mut model,
                SessionUiInput::Key(KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE))
            )
            .as_slice(),
            [SessionUiAction::QueueFollowUp { prompt, .. }] if prompt == "later"
        ));
        assert_eq!(
            reduce(&mut model, SessionUiInput::Lagged),
            vec![SessionUiAction::RefreshSnapshots]
        );
        assert!(model.progress.is_empty());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn reducer_dispatches_only_typed_session_actions_for_all_active_states() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut ready = snapshot(SessionLifecycle::Ready);
        ready.latest_turn_id = Some(turn_id);
        ready.turns.push(latte_core::SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            status: latte_core::SessionTurnStatus::Completed,
            turn_revision: 3,
            completed_at_ms: Some(3),
            failure_code: None,
        });
        let mut model = SessionUiModel::default();
        assert_eq!(
            reduce(&mut model, key(KeyCode::Char('h'), KeyModifiers::NONE)),
            Vec::<SessionUiAction>::new()
        );
        assert_eq!(model.composer, "h");
        assert_eq!(
            reduce(&mut model, key(KeyCode::F(5), KeyModifiers::NONE)),
            vec![SessionUiAction::Start {
                submission_id: 1,
                prompt: "h".into()
            }]
        );

        reduce(
            &mut model,
            SessionUiInput::SubmissionError { submission_id: 1 },
        );
        reduce(&mut model, SessionUiInput::Snapshot(Vec::new()));
        model.composer.clear();

        reduce(&mut model, SessionUiInput::Snapshot(vec![ready.clone()]));
        reduce(&mut model, key(KeyCode::Char('f'), KeyModifiers::NONE));
        assert!(matches!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::CONTROL)).as_slice(),
            [SessionUiAction::FollowUp { session_id, expected_session_revision: 1, prompt, .. }]
                if *session_id == ready.session_id && prompt == "f"
        ));

        let entry = TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
            sequence: 2,
            turn_id: Some(turn_id),
            kind: TranscriptKind::User,
            text: "f".into(),
            payload: None,
            source_key: format!("follow-up:{turn_id}:user"),
            created_at_ms: 2,
        };
        assert!(
            reduce(
                &mut model,
                SessionUiInput::Event(SessionEventEnvelope {
                    protocol_version: latte_core::SESSION_PROTOCOL_VERSION,
                    event_id: SessionEventId::from_uuid(ids.next_uuid_v7()),
                    session_id: ready.session_id,
                    session_revision: 2,
                    sequence: 2,
                    event: SessionEvent::TranscriptAppended {
                        entry: entry.clone()
                    },
                }),
            )
            .is_empty()
        );
        assert_eq!(model.sessions[0].transcript.entries.last(), Some(&entry));
        assert_eq!(
            reduce(
                &mut model,
                SessionUiInput::Event(SessionEventEnvelope {
                    protocol_version: latte_core::SESSION_PROTOCOL_VERSION,
                    event_id: SessionEventId::from_uuid(ids.next_uuid_v7()),
                    session_id: ready.session_id,
                    session_revision: 4,
                    sequence: 3,
                    event: SessionEvent::LifecycleChanged {
                        lifecycle: SessionLifecycle::Ready,
                        turn_id: Some(turn_id),
                    },
                }),
            ),
            vec![SessionUiAction::RefreshSnapshots]
        );
        assert_eq!(model.connection, ConnectionState::SnapshotRequired);

        reduce(&mut model, SessionUiInput::Snapshot(vec![ready.clone()]));
        model.sessions[0].lifecycle = SessionLifecycle::WaitingPermission;
        model.sessions[0].pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: "permission-1".into(),
            description: "write file".into(),
            expected_turn_revision: 4,
        });
        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        reduce(&mut model, SessionUiInput::FrameRendered);
        assert_eq!(
            reduce(&mut model, key(KeyCode::Char('d'), KeyModifiers::NONE)),
            vec![SessionUiAction::ResolvePermission {
                session_id: ready.session_id,
                request_id: "permission-1".into(),
                allow: false,
            }]
        );
        assert_eq!(
            reduce(&mut model, key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            vec![SessionUiAction::ResolvePermission {
                session_id: ready.session_id,
                request_id: "permission-1".into(),
                allow: true,
            }]
        );
        assert_eq!(
            reduce(&mut model, key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            vec![SessionUiAction::Cancel {
                session_id: ready.session_id
            }]
        );

        model.sessions[0].lifecycle = SessionLifecycle::WaitingInput;
        model.sessions[0].pending = Some(SessionPendingRequest::Input {
            turn_id,
            request_id: "input-1".into(),
            prompt: "need value".into(),
            expected_turn_revision: 4,
        });
        assert!(reduce(&mut model, key(KeyCode::Char('é'), KeyModifiers::NONE)).is_empty());
        assert_eq!(model.input, "é");
        assert!(reduce(&mut model, key(KeyCode::Backspace, KeyModifiers::NONE)).is_empty());
        assert!(model.input.is_empty());
        reduce(&mut model, key(KeyCode::Char('v'), KeyModifiers::NONE));
        let input_submission_id = model.next_submission_id;
        assert_eq!(
            reduce(&mut model, key(KeyCode::F(5), KeyModifiers::NONE)),
            vec![SessionUiAction::ProvideInput {
                submission_id: input_submission_id,
                session_id: ready.session_id,
                request_id: "input-1".into(),
                value: "v".into(),
            }]
        );

        reduce(&mut model, SessionUiInput::Disconnected);
        assert!(reduce(&mut model, key(KeyCode::Char('x'), KeyModifiers::NONE)).is_empty());
        assert!(model.input.is_empty());
        assert_eq!(
            reduce(&mut model, key(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            vec![SessionUiAction::RefreshSnapshots]
        );
        reduce(&mut model, SessionUiInput::Connected);
        reduce(&mut model, SessionUiInput::Resize(120, 40));
        model.sessions[0].lifecycle = SessionLifecycle::Ready;
        model.sessions[0].pending = None;
        assert_eq!(model.focus, SessionFocus::Composer);
        assert!(reduce(&mut model, key(KeyCode::Esc, KeyModifiers::NONE)).is_empty());
        assert_eq!(model.focus, SessionFocus::Navigation);
        assert_eq!(
            reduce(&mut model, key(KeyCode::Char('q'), KeyModifiers::NONE)),
            vec![SessionUiAction::Quit]
        );
    }

    #[test]
    fn composer_owns_reserved_printables_until_navigation_is_explicit() {
        let mut model = SessionUiModel::default();
        for value in ['q', 's', 'j', 'k', '?'] {
            assert!(reduce(&mut model, key(KeyCode::Char(value), KeyModifiers::NONE)).is_empty());
        }
        reduce(&mut model, SessionUiInput::Paste("\n粘贴\u{1b}[31m".into()));
        assert_eq!(model.composer, "qsjk?\n粘贴");
        assert!(!model.help);

        assert!(reduce(&mut model, key(KeyCode::Esc, KeyModifiers::NONE)).is_empty());
        assert_eq!(model.focus, SessionFocus::Navigation);
        assert!(reduce(&mut model, key(KeyCode::Char('?'), KeyModifiers::NONE)).is_empty());
        assert!(model.help);
        assert_eq!(model.composer, "qsjk?\n粘贴");
        assert_eq!(
            reduce(&mut model, key(KeyCode::Char('q'), KeyModifiers::NONE)),
            vec![SessionUiAction::Quit]
        );

        model.focus = SessionFocus::Composer;
        assert_eq!(
            reduce(&mut model, key(KeyCode::F(10), KeyModifiers::NONE)),
            vec![SessionUiAction::Quit]
        );
    }

    #[test]
    fn ctrl_p_command_palette_executes_every_advertised_command() {
        let mut model = SessionUiModel::with_startup(test_startup());
        let ctrl_p = || key(KeyCode::Char('p'), KeyModifiers::CONTROL);

        assert!(reduce(&mut model, ctrl_p()).is_empty());
        assert!(model.command_palette);
        assert!(rendered(&model, 100, 30).contains("Commands"));
        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(model.active_session, Some(ActiveSession::SessionDraft));

        reduce(&mut model, ctrl_p());
        for _ in 0..BUILTINS
            .iter()
            .position(|item| item.id == BuiltinCommand::Model)
            .expect("model command")
        {
            reduce(&mut model, key(KeyCode::Down, KeyModifiers::NONE));
        }
        reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(model.model_picker.is_some());
        reduce(&mut model, key(KeyCode::Esc, KeyModifiers::NONE));

        reduce(&mut model, ctrl_p());
        for _ in 0..BUILTINS
            .iter()
            .position(|item| item.id == BuiltinCommand::Help)
            .expect("help command")
        {
            reduce(&mut model, key(KeyCode::Down, KeyModifiers::NONE));
        }
        reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(model.help);

        model.help = false;
        reduce(&mut model, ctrl_p());
        for _ in 0..BUILTINS
            .iter()
            .position(|item| item.id == BuiltinCommand::Navigation)
            .expect("navigation command")
        {
            reduce(&mut model, key(KeyCode::Down, KeyModifiers::NONE));
        }
        reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(model.focus, SessionFocus::Navigation);

        reduce(&mut model, ctrl_p());
        for _ in 0..BUILTINS
            .iter()
            .position(|item| item.id == BuiltinCommand::Refresh)
            .expect("refresh command")
        {
            reduce(&mut model, key(KeyCode::Down, KeyModifiers::NONE));
        }
        assert_eq!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::RefreshSnapshots]
        );

        reduce(&mut model, ctrl_p());
        for _ in 0..BUILTINS
            .iter()
            .position(|item| item.id == BuiltinCommand::Quit)
            .expect("quit command")
        {
            reduce(&mut model, key(KeyCode::Down, KeyModifiers::NONE));
        }
        assert_eq!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::Quit]
        );

        let mut blocked = permission_model();
        assert!(reduce(&mut blocked, ctrl_p()).is_empty());
        assert!(!blocked.command_palette);
        assert!(reduce(&mut blocked, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
    }

    #[test]
    fn model_picker_groups_filters_and_switches_draft_or_ready_session() {
        let mut draft = SessionUiModel::with_startup(test_startup());
        draft.composer = "/model".into();
        assert!(reduce(&mut draft, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        let screen = rendered(&draft, 100, 32);
        assert!(screen.contains("Select provider / model"));
        assert!(screen.contains("runtime-provider"));
        assert!(screen.contains("Runtime Stable"));
        assert!(screen.contains("Runtime Fast"));
        assert!(screen.contains("runtime-model-fast"));
        assert!(screen.contains("other-provider"));
        for value in "stable".chars() {
            reduce(&mut draft, key(KeyCode::Char(value), KeyModifiers::NONE));
        }
        assert_eq!(
            filtered_model_options(&draft)
                .iter()
                .map(|option| option.model.as_str())
                .collect::<Vec<_>>(),
            ["runtime-model"]
        );
        for _ in 0.."stable".len() {
            reduce(&mut draft, key(KeyCode::Backspace, KeyModifiers::NONE));
        }
        for value in "other".chars() {
            reduce(&mut draft, key(KeyCode::Char(value), KeyModifiers::NONE));
        }
        assert!(rendered(&draft, 100, 32).contains("other-model"));
        assert!(reduce(&mut draft, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        draft.composer = "use selected model".into();
        assert!(matches!(
            reduce(&mut draft, key(KeyCode::Enter, KeyModifiers::NONE)).as_slice(),
            [SessionUiAction::StartWithModel {
                provider_name,
                model,
                prompt,
                ..
            }] if provider_name == "other-provider"
                && model == "other-model"
                && prompt == "use selected model"
        ));

        let mut ready = snapshot(SessionLifecycle::Ready);
        ready.binding.provider_name = "runtime-provider".into();
        ready.binding.model = "runtime-model".into();
        let session_id = ready.session_id;
        let revision = ready.session_revision;
        let mut session = SessionUiModel::with_startup(test_startup());
        reduce(&mut session, SessionUiInput::SessionOpened(Box::new(ready)));
        session.composer = "/model".into();
        reduce(&mut session, key(KeyCode::Enter, KeyModifiers::NONE));
        for value in "fast".chars() {
            reduce(&mut session, key(KeyCode::Char(value), KeyModifiers::NONE));
        }
        assert_eq!(
            reduce(&mut session, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::SwitchModel {
                switch_id: 1,
                session_id,
                expected_session_revision: revision,
                provider_name: "runtime-provider".into(),
                model: "runtime-model-fast".into(),
            }]
        );
        session.composer = "must wait".into();
        assert!(reduce(&mut session, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(session.composer, "must wait");
        assert_eq!(
            session.status,
            "Wait for the model switch to finish before submitting"
        );
        assert_eq!(
            reduce(
                &mut session,
                SessionUiInput::ModelSwitchCompleted { switch_id: 1 }
            ),
            vec![SessionUiAction::RefreshSnapshots]
        );
        assert!(session.pending_model_switch.is_some());
        session.sessions[0].binding.model = "runtime-model-fast".into();
        let refreshed = session.sessions.clone();
        assert!(reduce(&mut session, SessionUiInput::Snapshot(refreshed)).is_empty());
        assert!(session.pending_model_switch.is_none());
        assert_eq!(
            session.status,
            "Model switched to runtime-provider/runtime-model-fast"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn model_picker_navigation_empty_current_active_and_failed_states_are_total() {
        let mut draft = SessionUiModel::with_startup(test_startup());
        open_model_picker(&mut draft);
        assert!(reduce(&mut draft, key(KeyCode::Down, KeyModifiers::NONE)).is_empty());
        assert!(reduce(&mut draft, key(KeyCode::Up, KeyModifiers::NONE)).is_empty());
        reduce(&mut draft, key(KeyCode::Char('z'), KeyModifiers::NONE));
        assert!(filtered_model_options(&draft).is_empty());
        assert!(rendered(&draft, 100, 32).contains("No matching provider models"));
        assert!(reduce(&mut draft, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert!(draft.model_picker.is_some());
        reduce(&mut draft, key(KeyCode::Backspace, KeyModifiers::NONE));
        assert!(!filtered_model_options(&draft).is_empty());
        reduce(&mut draft, key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(draft.model_picker.is_none());

        let mut ready = snapshot(SessionLifecycle::Ready);
        ready.binding.provider_name = "runtime-provider".into();
        ready.binding.model = "runtime-model".into();
        let mut current = SessionUiModel::with_startup(test_startup());
        reduce(&mut current, SessionUiInput::SessionOpened(Box::new(ready)));
        open_model_picker(&mut current);
        assert!(reduce(&mut current, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(
            current.status,
            "Model already selected: runtime-provider/runtime-model"
        );

        let mut active = SessionUiModel::with_startup(test_startup());
        reduce(
            &mut active,
            SessionUiInput::SessionOpened(Box::new(running_snapshot())),
        );
        open_model_picker(&mut active);
        for value in "fast".chars() {
            reduce(&mut active, key(KeyCode::Char(value), KeyModifiers::NONE));
        }
        assert!(reduce(&mut active, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(
            active.status,
            "Model switching is disabled while work or a request is active"
        );

        let session_id = current.selected_session().unwrap().session_id;
        current.pending_model_switch = Some(PendingModelSwitch {
            switch_id: 4,
            session_id,
            provider_name: "other-provider".into(),
            model: "other-model".into(),
        });
        reduce(
            &mut current,
            SessionUiInput::ModelSwitchError {
                switch_id: 3,
                error: "stale".into(),
            },
        );
        assert!(current.pending_model_switch.is_some());
        reduce(
            &mut current,
            SessionUiInput::ModelSwitchError {
                switch_id: 4,
                error: "lease lost".into(),
            },
        );
        assert!(current.pending_model_switch.is_none());
        assert_eq!(current.status, "Model switch rejected: lease lost");

        let mut empty = SessionUiModel::default();
        open_model_picker(&mut empty);
        assert_eq!(empty.status, PROVIDER_SETUP_GUIDANCE);
        assert!(filtered_model_options(&empty).is_empty());
        assert!(
            reduce_model_picker_key(&mut empty, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
                .is_empty()
        );

        let assigned = snapshot(SessionLifecycle::Ready);
        let assigned_id = assigned.session_id;
        let mut materializing = SessionUiModel::with_startup(test_startup());
        materializing.pending_submission = Some(PendingSubmission {
            submission_id: 12,
            prompt: "materialize".into(),
            session_id: Some(assigned_id),
            after_sequence: 0,
        });
        reduce(
            &mut materializing,
            SessionUiInput::Snapshot(vec![assigned.clone()]),
        );
        assert_eq!(
            materializing.active_session,
            Some(ActiveSession::Existing(assigned_id))
        );
        let event = SessionEventEnvelope {
            protocol_version: latte_core::SESSION_PROTOCOL_VERSION,
            event_id: SessionEventId::from_uuid(SystemIdSource::default().next_uuid_v7()),
            session_id: assigned_id,
            session_revision: assigned.session_revision + 1,
            sequence: assigned.sequence + 1,
            event: SessionEvent::BindingChanged {
                provider_name: "other".into(),
                model: "other-model".into(),
            },
        };
        assert_eq!(
            reduce(&mut materializing, SessionUiInput::Event(event)),
            vec![SessionUiAction::RefreshSnapshots]
        );

        let mut blocked = SessionUiModel::with_startup(test_startup());
        blocked.pending_model_switch = Some(PendingModelSwitch {
            switch_id: 1,
            session_id: assigned_id,
            provider_name: "other".into(),
            model: "other-model".into(),
        });
        blocked.composer = "/new".into();
        assert!(submit_composer(&mut blocked).is_empty());
        assert_eq!(blocked.composer, "/new");
        assert_eq!(
            blocked.status,
            "Wait for the model switch to finish before submitting"
        );
        restore_pending_submission(&mut blocked);
        let mut editor = String::new();
        append_editor_text(&mut editor, "a\u{1b}[31mb\u{7}c", 2);
        assert_eq!(editor, "ab");

        let mut slash_blocked = SessionUiModel::with_startup(test_startup());
        reduce(
            &mut slash_blocked,
            SessionUiInput::SessionOpened(Box::new(running_snapshot())),
        );
        slash_blocked.composer = "/model".into();
        assert!(submit_composer(&mut slash_blocked).is_empty());
        assert_eq!(slash_blocked.composer, "/model");
        assert_eq!(
            slash_blocked.status,
            "Session switching is disabled while work or a request is active"
        );

        let mut slash_popup = SessionUiModel {
            composer: "/".into(),
            ..Default::default()
        };
        assert_eq!(
            reduce_slash_popup_key(
                &mut slash_popup,
                KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)
            ),
            Some(Vec::new())
        );
        open_model_picker(&mut draft);
        assert!(
            reduce_model_picker_key(&mut draft, KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE))
                .is_empty()
        );
        assert!(
            reduce_composer_key(
                &mut SessionUiModel::default(),
                KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE)
            )
            .is_empty()
        );
        assert_eq!(presentation_text("abcd", 2), "ab…");
        let mut metadata_snapshot = snapshot(SessionLifecycle::Ready);
        let entry = metadata_snapshot.transcript.entries.remove(0);
        assert!(tool_metadata(&entry).is_empty());
    }

    #[test]
    fn slash_popup_filters_navigates_executes_and_preserves_composer_ownership() {
        let mut model = SessionUiModel::default();
        assert!(reduce(&mut model, key(KeyCode::Char('/'), KeyModifiers::NONE)).is_empty());
        let all = rendered(&model, 100, 32);
        assert!(all.contains("Suggestions"));
        assert!(all.contains("Start a new session draft"));
        assert!(all.contains("Find and resume a saved session"));
        assert!(all.contains("↑/↓ select · Enter run · Esc close"));

        reduce(&mut model, key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::ShowSessions { query: None }]
        );
        assert!(model.composer.is_empty());

        model.composer = "/ref".into();
        assert_eq!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::RefreshSnapshots]
        );
        model.composer = "/resu".into();
        assert_eq!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::ShowSessions { query: None }]
        );

        model.composer = "/h".into();
        assert!(reduce(&mut model, key(KeyCode::Esc, KeyModifiers::NONE)).is_empty());
        assert_eq!(model.focus, SessionFocus::Composer);
        assert_eq!(model.composer, "/h");
        assert!(!rendered(&model, 100, 32).contains("Suggestions"));
        reduce(&mut model, key(KeyCode::Char('e'), KeyModifiers::NONE));
        assert_eq!(model.composer, "/he");
        assert!(rendered(&model, 100, 32).contains("Show keyboard shortcuts"));

        reduce(&mut model, key(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert!(model.command_palette);
        let palette = rendered(&model, 100, 32);
        assert!(palette.contains("Commands"));
        assert!(!palette.contains("Suggestions"));
    }

    #[test]
    fn slash_popup_stays_hidden_for_unknown_prompts_and_blocking_requests() {
        let mut prompt = SessionUiModel {
            composer: "/tmp/file".into(),
            ..Default::default()
        };
        assert!(!rendered(&prompt, 100, 32).contains("Suggestions"));
        assert_eq!(
            reduce(&mut prompt, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::Start {
                submission_id: 1,
                prompt: "/tmp/file".into(),
            }]
        );

        let mut blocked = permission_model();
        blocked.composer = "/".into();
        assert!(!rendered(&blocked, 100, 32).contains("Suggestions"));
        assert!(reduce(&mut blocked, key(KeyCode::Down, KeyModifiers::NONE)).is_empty());
        assert_eq!(blocked.composer, "/");
    }

    #[test]
    fn startup_catalog_keeps_a_fresh_draft_until_resume_is_explicit() {
        let existing = snapshot(SessionLifecycle::Ready);
        let summary = SessionSummary {
            session_id: existing.session_id,
            title: "Saved session".into(),
            workspace_root: "/workspace".into(),
            project_key: None,
            parent_session_id: None,
            lifecycle: SessionLifecycle::Ready,
            provider_name: "provider".into(),
            model: "model".into(),
            created_at_ms: 1,
            updated_at_ms: 2,
        };

        let mut startup = SessionUiModel::with_startup(test_startup());
        assert!(
            reduce(
                &mut startup,
                SessionUiInput::SessionCatalog(vec![summary.clone()])
            )
            .is_empty()
        );
        assert_eq!(startup.active_session, Some(ActiveSession::SessionDraft));
        assert!(startup.sessions.is_empty());

        let mut explicit_new = SessionUiModel::with_startup(test_startup());
        explicit_new.composer = "/new".into();
        assert!(reduce(&mut explicit_new, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert!(
            reduce(
                &mut explicit_new,
                SessionUiInput::SessionCatalog(vec![summary])
            )
            .is_empty()
        );
        assert_eq!(
            explicit_new.active_session,
            Some(ActiveSession::SessionDraft)
        );
    }

    #[test]
    fn mouse_wheel_scrolls_transcript_in_every_focus_mode_and_saturates() {
        let mut model = SessionUiModel::default();
        let mouse = |kind| {
            SessionUiInput::Mouse(MouseEvent {
                kind,
                column: 10,
                row: 10,
                modifiers: KeyModifiers::NONE,
            })
        };

        assert!(reduce(&mut model, mouse(MouseEventKind::ScrollUp)).is_empty());
        assert_eq!(model.scroll, 3);
        model.focus = SessionFocus::Navigation;
        reduce(&mut model, mouse(MouseEventKind::ScrollUp));
        assert_eq!(model.scroll, 6);
        reduce(&mut model, mouse(MouseEventKind::ScrollDown));
        reduce(&mut model, mouse(MouseEventKind::ScrollDown));
        reduce(&mut model, mouse(MouseEventKind::ScrollDown));
        assert_eq!(model.scroll, 0);
        reduce(&mut model, mouse(MouseEventKind::Moved));
        assert_eq!(model.scroll, 0);
    }

    #[test]
    fn slash_commands_keep_local_session_typed_and_prompt_paths_distinct() {
        let mut model = SessionUiModel::with_startup(test_startup());
        let existing = snapshot(SessionLifecycle::Ready);
        let summary = SessionSummary {
            session_id: existing.session_id,
            title: "Resume me".into(),
            workspace_root: "/workspace".into(),
            project_key: None,
            parent_session_id: None,
            lifecycle: SessionLifecycle::Ready,
            provider_name: "p".into(),
            model: "m".into(),
            created_at_ms: 1,
            updated_at_ms: 2,
        };

        model.composer = "/new".into();
        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(model.active_session, Some(ActiveSession::SessionDraft));
        assert!(model.sessions.is_empty());

        model.composer = format!("/resume {}", summary.session_id);
        assert_eq!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::ShowSessions {
                query: Some(summary.session_id.to_string()),
            }]
        );
        assert!(model.composer.is_empty());
        assert_eq!(
            reduce(
                &mut model,
                SessionUiInput::SessionCatalogReady {
                    sessions: vec![summary],
                    query: Some(existing.session_id.to_string()),
                }
            ),
            vec![SessionUiAction::OpenSession {
                session_id: existing.session_id,
            }]
        );
        assert!(
            reduce(
                &mut model,
                SessionUiInput::SessionOpened(Box::new(existing.clone()))
            )
            .is_empty()
        );
        assert_eq!(
            model.active_session,
            Some(ActiveSession::Existing(existing.session_id))
        );

        model.active_session = Some(ActiveSession::SessionDraft);
        model.sessions.clear();
        model.composer = "/tmp/file".into();
        assert_eq!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::Start {
                submission_id: 1,
                prompt: "/tmp/file".into(),
            }]
        );

        let mut running = snapshot(SessionLifecycle::Running);
        running.active_turn_id = Some(TurnId::from_uuid(SystemIdSource::default().next_uuid_v7()));
        let mut blocked = SessionUiModel::default();
        reduce(&mut blocked, SessionUiInput::Snapshot(vec![running]));
        blocked.composer = "/new".into();
        assert!(reduce(&mut blocked, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(blocked.composer, "/new");
        assert!(blocked.status.contains("Session switching is disabled"));

        for lifecycle in [SessionLifecycle::Failed, SessionLifecycle::Interrupted] {
            assert_terminal_session_switching_available(lifecycle);
        }

        let mut reconciliation = SessionUiModel {
            sessions: vec![snapshot(SessionLifecycle::ReconciliationRequired)],
            ..Default::default()
        };
        assert!(
            dispatch_builtin(&mut reconciliation, BuiltinCommand::Sessions, String::new())
                .is_empty()
        );
        assert!(
            reconciliation
                .status
                .contains("Session switching is disabled")
        );
    }

    #[test]
    fn session_management_commands_are_typed_and_workspace_scoped() {
        let mut model = SessionUiModel::with_startup(test_startup());
        let current = snapshot(SessionLifecycle::Ready);
        let session_id = current.session_id;
        reduce(&mut model, SessionUiInput::SessionOpened(Box::new(current)));
        assert_eq!(
            dispatch_builtin(&mut model, BuiltinCommand::Rename, "new title".into()),
            vec![SessionUiAction::RenameSession {
                session_id,
                title: "new title".into(),
            }]
        );
        assert_eq!(
            dispatch_builtin(&mut model, BuiltinCommand::Fork, "branch title".into()),
            vec![SessionUiAction::ForkSession {
                session_id,
                title: Some("branch title".into()),
            }]
        );
        assert_eq!(
            dispatch_builtin(&mut model, BuiltinCommand::Sessions, "durable".into()),
            vec![SessionUiAction::SearchSessions {
                query: "durable".into(),
            }]
        );
        assert!(
            dispatch_builtin(&mut model, BuiltinCommand::Sessions, "--all durable".into())
                .is_empty()
        );
        assert!(model.status.contains("current-workspace"));
    }

    #[test]
    fn session_management_feedback_refreshes_and_opens_forks() {
        let ids = SystemIdSource::default();
        let current = SessionId::from_uuid(ids.next_uuid_v7());
        let fork = SessionId::from_uuid(ids.next_uuid_v7());
        let (feedback_tx, feedback_rx) = std::sync::mpsc::channel();
        let (_progress_tx, progress_rx) = std::sync::mpsc::channel();
        let mut model = SessionUiModel {
            active_session: Some(ActiveSession::Existing(current)),
            ..SessionUiModel::default()
        };

        feedback_tx
            .send(SessionUiFeedback::session_management(Ok(
                SessionManagementOutcome::Updated("renamed".into()),
            )))
            .unwrap();
        feedback_tx
            .send(SessionUiFeedback::session_management(Ok(
                SessionManagementOutcome::Forked(fork),
            )))
            .unwrap();
        let (changed, actions) = drain_runtime_updates(&mut model, &feedback_rx, &progress_rx);
        assert!(changed);
        assert!(actions.contains(&SessionUiAction::RefreshSnapshots));
        assert!(actions.contains(&SessionUiAction::OpenSession { session_id: fork }));
        feedback_tx
            .send(SessionUiFeedback::session_management(
                Err("rejected".into()),
            ))
            .unwrap();
        let (changed, actions) = drain_runtime_updates(&mut model, &feedback_rx, &progress_rx);
        assert!(changed);
        assert!(actions.is_empty());
        assert!(model.status.contains("rejected"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn projection_defaults_and_action_adapter_cover_session_discovery_and_refresh() {
        let saved = snapshot(SessionLifecycle::Ready);
        let mut untitled = snapshot(SessionLifecycle::Ready);
        untitled.transcript.entries.clear();

        let mut projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![saved.clone(), untitled.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        let catalog = projection.session_catalog().unwrap();
        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog[0].title, "hello");
        assert_eq!(catalog[0].created_at_ms, 1);
        assert_eq!(catalog[0].updated_at_ms, 1);
        assert_eq!(catalog[1].title, "Untitled session");
        assert_eq!(catalog[1].created_at_ms, 0);
        assert_eq!(catalog[1].updated_at_ms, 0);
        assert!(
            catalog
                .iter()
                .all(|session| session.workspace_root.is_empty())
        );

        let missing = snapshot(SessionLifecycle::Ready).session_id;
        let mut missing_projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![saved.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        assert_eq!(
            missing_projection.session(missing).unwrap_err(),
            format!("session {missing} was not found")
        );

        let mut exact_projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![saved.clone()], vec![saved.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        let mut exact_model = SessionUiModel::default();
        let mut dispatched = Vec::new();
        assert!(
            !apply_session_actions(
                &mut exact_projection,
                &mut exact_model,
                &mut |action| {
                    dispatched.push(action);
                    Ok(())
                },
                vec![SessionUiAction::ShowSessions {
                    query: Some(saved.session_id.to_string()),
                }],
            )
            .unwrap()
        );
        assert!(dispatched.is_empty());
        assert_eq!(
            exact_model.active_session,
            Some(ActiveSession::Existing(saved.session_id))
        );

        let mut picker_projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![saved.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        let mut picker_model = SessionUiModel::default();
        assert!(
            !apply_session_actions(
                &mut picker_projection,
                &mut picker_model,
                &mut |_| Ok(()),
                vec![SessionUiAction::ShowSessions { query: None }],
            )
            .unwrap()
        );
        assert!(picker_model.session_picker);
        assert_eq!(picker_model.status, "Select a session to resume");

        let mut search_projection = ScriptedProjection {
            snapshots: VecDeque::from([
                vec![saved.clone()],
                vec![saved.clone()],
                vec![saved.clone()],
            ]),
            poll: SessionProjectionPoll::Empty,
        };
        assert_eq!(
            search_projection
                .search_session_catalog("hello")
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            search_projection.search_session_catalog("").unwrap().len(),
            1
        );
        let mut search_model = SessionUiModel::default();
        assert!(
            !apply_session_actions(
                &mut search_projection,
                &mut search_model,
                &mut |_| Ok(()),
                vec![SessionUiAction::SearchSessions {
                    query: "hello".into(),
                }],
            )
            .unwrap()
        );
        assert_eq!(search_model.session_catalog[0].session_id, saved.session_id);

        let mut missing_open_projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![saved.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        let mut missing_open_model = SessionUiModel::default();
        assert!(
            !apply_session_actions(
                &mut missing_open_projection,
                &mut missing_open_model,
                &mut |_| Ok(()),
                vec![SessionUiAction::OpenSession {
                    session_id: missing
                }],
            )
            .unwrap()
        );
        assert!(missing_open_model.status.contains("was not found"));

        let mut active_projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![saved.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        assert!(
            !apply_session_actions(
                &mut active_projection,
                &mut exact_model,
                &mut |_| Ok(()),
                vec![SessionUiAction::RefreshSnapshots],
            )
            .unwrap()
        );
        assert_eq!(exact_model.sessions[0].session_id, saved.session_id);

        let mut draft_projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![saved.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        let mut draft_model = SessionUiModel {
            active_session: Some(ActiveSession::SessionDraft),
            ..Default::default()
        };
        assert!(
            !apply_session_actions(
                &mut draft_projection,
                &mut draft_model,
                &mut |_| Ok(()),
                vec![SessionUiAction::RefreshSnapshots],
            )
            .unwrap()
        );
        assert_eq!(draft_model.session_catalog[0].session_id, saved.session_id);

        let mut snapshot_projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![saved.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        let mut snapshot_model = SessionUiModel::default();
        assert!(
            !apply_session_actions(
                &mut snapshot_projection,
                &mut snapshot_model,
                &mut |_| Ok(()),
                vec![SessionUiAction::RefreshSnapshots],
            )
            .unwrap()
        );
        assert_eq!(snapshot_model.sessions[0].session_id, saved.session_id);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn session_catalog_resolution_picker_keys_and_draft_materialization_are_total() {
        let mut first = snapshot(SessionLifecycle::Ready);
        let second = snapshot(SessionLifecycle::Ready);
        let first_summary = session_summary(&first, "same title", "/workspace/one");
        let second_summary = session_summary(&second, "same title", "/workspace/two");

        let mut startup_empty = SessionUiModel::with_startup(test_startup());
        assert!(
            reduce(
                &mut startup_empty,
                SessionUiInput::SessionCatalog(Vec::new())
            )
            .is_empty()
        );
        assert_eq!(
            startup_empty.active_session,
            Some(ActiveSession::SessionDraft)
        );

        let mut empty = SessionUiModel::default();
        assert!(
            reduce(
                &mut empty,
                SessionUiInput::SessionCatalogReady {
                    sessions: Vec::new(),
                    query: Some(String::new()),
                },
            )
            .is_empty()
        );
        assert!(empty.session_picker);
        assert_eq!(empty.status, "No saved sessions");

        let mut missing = SessionUiModel::default();
        assert!(
            reduce(
                &mut missing,
                SessionUiInput::SessionCatalogReady {
                    sessions: Vec::new(),
                    query: Some("missing".into()),
                },
            )
            .is_empty()
        );
        assert!(missing.status.contains("No exact session match"));

        let mut ambiguous = SessionUiModel::default();
        assert!(
            reduce(
                &mut ambiguous,
                SessionUiInput::SessionCatalogReady {
                    sessions: vec![first_summary.clone(), second_summary.clone()],
                    query: Some("same title".into()),
                },
            )
            .is_empty()
        );
        assert!(ambiguous.session_picker);
        assert!(ambiguous.status.contains("Multiple sessions match"));

        ambiguous.session_index = 0;
        assert!(reduce(&mut ambiguous, key(KeyCode::Down, KeyModifiers::NONE)).is_empty());
        assert_eq!(ambiguous.session_index, 1);
        assert!(reduce(&mut ambiguous, key(KeyCode::Char('k'), KeyModifiers::NONE)).is_empty());
        assert_eq!(ambiguous.session_index, 0);
        assert!(reduce(&mut ambiguous, key(KeyCode::Char('j'), KeyModifiers::NONE)).is_empty());
        assert_eq!(ambiguous.session_index, 1);
        assert!(reduce(&mut ambiguous, key(KeyCode::Up, KeyModifiers::NONE)).is_empty());
        assert_eq!(ambiguous.session_index, 0);
        assert!(reduce(&mut ambiguous, key(KeyCode::Char('x'), KeyModifiers::NONE)).is_empty());
        assert_eq!(
            reduce(&mut ambiguous, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::OpenSession {
                session_id: first.session_id,
            }]
        );
        assert!(reduce(&mut ambiguous, key(KeyCode::Esc, KeyModifiers::NONE)).is_empty());
        assert!(!ambiguous.session_picker);

        let mut no_rows = SessionUiModel {
            session_picker: true,
            ..Default::default()
        };
        assert!(reduce(&mut no_rows, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());

        let mut materializing = SessionUiModel::with_startup(test_startup());
        first.transcript.entries[0].source_key = "session:create:user".into();
        materializing.pending_submission = Some(PendingSubmission {
            submission_id: 9,
            prompt: "hello".into(),
            session_id: None,
            after_sequence: 0,
        });
        assert!(
            reduce(
                &mut materializing,
                SessionUiInput::Snapshot(vec![first.clone()]),
            )
            .is_empty()
        );
        assert_eq!(
            materializing.active_session,
            Some(ActiveSession::SessionDraft)
        );
        reduce(
            &mut materializing,
            SessionUiInput::SubmissionAssigned {
                submission_id: 9,
                session_id: first.session_id,
            },
        );
        assert_eq!(
            materializing.active_session,
            Some(ActiveSession::Existing(first.session_id))
        );
        assert!(materializing.pending_submission.is_none());
        assert!(
            reduce(
                &mut materializing,
                SessionUiInput::Snapshot(vec![first.clone(), second]),
            )
            .is_empty()
        );
        assert_eq!(
            materializing.selected_session().unwrap().session_id,
            first.session_id
        );
    }

    #[test]
    fn command_failure_and_non_tty_adapter_boundaries_are_explicit() {
        let mut disabled = SessionUiModel {
            pending_submission: Some(PendingSubmission {
                submission_id: 1,
                prompt: "busy".into(),
                session_id: None,
                after_sequence: 0,
            }),
            ..Default::default()
        };
        assert!(dispatch_builtin(&mut disabled, BuiltinCommand::New, String::new()).is_empty());
        assert!(disabled.status.contains("Session switching is disabled"));

        let mut invalid = SessionUiModel {
            composer: "/help unexpected".into(),
            ..Default::default()
        };
        assert!(submit_composer(&mut invalid).is_empty());
        assert_eq!(invalid.composer, "/help unexpected");
        assert!(invalid.status.contains("does not accept arguments"));

        let mut queued = SessionUiModel::default();
        reduce(
            &mut queued,
            SessionUiInput::Snapshot(vec![running_snapshot()]),
        );
        queued.queued_follow_up = Some("first".into());
        queued.composer = "second".into();
        assert!(submit_composer(&mut queued).is_empty());
        assert_eq!(queued.composer, "second");
        assert!(queued.pending_submission.is_none());
        assert_eq!(queued.status, "A follow-up is already queued");

        let mut projection = ScriptedProjection {
            snapshots: VecDeque::new(),
            poll: SessionProjectionPoll::Empty,
        };
        let (_feedback_tx, feedback_rx) = std::sync::mpsc::channel();
        let (_progress_tx, progress_rx) = std::sync::mpsc::channel();
        assert!(matches!(
            run_with_feedback_and_progress(
                &mut projection,
                test_startup(),
                |_| Ok(()),
                &feedback_rx,
                &progress_rx,
            ),
            Err(TuiError::NonTty)
        ));
    }

    #[test]
    fn session_picker_rendering_covers_populated_and_empty_catalogs() {
        let first = snapshot(SessionLifecycle::Ready);
        let second = snapshot(SessionLifecycle::Failed);
        let populated = SessionUiModel {
            session_picker: true,
            session_index: 1,
            session_catalog: vec![
                session_summary(&first, "First saved session", "/workspace/one"),
                session_summary(&second, "Second saved session", "/workspace/two"),
            ],
            ..Default::default()
        };
        let screen = rendered(&populated, 120, 32);
        assert!(screen.contains("Sessions"));
        assert!(screen.contains("First saved session"));
        assert!(screen.contains("Second saved session"));
        assert!(screen.contains("/workspace/one"));
        assert!(screen.contains("Enter resume"));

        let empty = SessionUiModel {
            session_picker: true,
            ..Default::default()
        };
        let screen = rendered(&empty, 100, 28);
        assert!(screen.contains("No saved sessions"));
    }

    #[test]
    fn unicode_graphemes_wrap_and_place_the_composer_cursor_by_display_width() {
        assert_eq!(display_width("界"), 2);
        assert_eq!(display_width("👩‍💻"), 2);
        assert_eq!(display_width("e\u{301}"), 1);
        assert_eq!(
            wrap_text("你好👩‍💻e\u{301}", 4),
            vec!["你好".to_owned(), "👩‍💻e\u{301}".to_owned()]
        );
        assert_eq!(wrapped_line_count(&"界".repeat(34), 66), 2);

        let model = SessionUiModel {
            startup: Some(test_startup()),
            composer: "a界👩‍💻e\u{301}".into(),
            ..Default::default()
        };
        let backend = TestBackend::new(72, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(frame, &model)).unwrap();
        let cursor = terminal.backend().cursor_position();
        assert_eq!((cursor.x, cursor.y), (12, 19));
        let screen = buffer_text(terminal.backend().buffer());
        assert!(screen.contains('界'));
        assert!(screen.contains("👩‍💻"));
        assert!(screen.contains("e\u{301}"));
    }

    #[test]
    fn exact_display_width_keeps_a_trailing_caret_row_for_every_grapheme_shape() {
        // At 72x24, inner composer box is width 68 -> framed content_width is 62.
        let ascii = "a".repeat(62);
        let cases = [
            ("ascii", ascii.clone()),
            ("cjk", "界".repeat(31)),
            ("emoji zwj", "👩‍💻".repeat(31)),
            ("combining", "e\u{301}".repeat(62)),
            ("tab", format!("{}\t{}", "a".repeat(56), "a".repeat(2))),
            ("trailing newline", format!("{ascii}\n")),
        ];

        for (name, text) in cases {
            let layout = composer_text_layout(&text, 62);
            assert_eq!(layout.rows.len(), 2, "{name}");
            assert_eq!(display_width(&layout.rows[0]), 62, "{name}");
            assert!(layout.rows[1].is_empty(), "{name}");
            assert_eq!((layout.caret_row, layout.caret_column), (1, 0), "{name}");

            let model = SessionUiModel {
                startup: Some(test_startup()),
                composer: text,
                ..Default::default()
            };
            let viewport = viewport_layout(Rect::new(0, 0, 72, 24), visual_state(&model), &model);
            assert_eq!(viewport.composer, Rect::new(0, 18, 72, 6), "{name}");
            let backend = TestBackend::new(72, 24);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|frame| render(frame, &model)).unwrap();
            let cursor = terminal.backend().cursor_position();
            assert_eq!((cursor.x, cursor.y), (6, 20), "{name}");
        }

        let mut pasted = SessionUiModel {
            startup: Some(test_startup()),
            ..Default::default()
        };
        reduce(&mut pasted, SessionUiInput::Paste(ascii.clone()));
        assert_eq!(pasted.composer, ascii);
        let backend = TestBackend::new(72, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(frame, &pasted)).unwrap();
        let cursor = terminal.backend().cursor_position();
        assert_eq!((cursor.x, cursor.y), (6, 20));

        pasted.composer.push('b');
        let layout = composer_text_layout(&pasted.composer, 62);
        assert_eq!(layout.rows.len(), 2);
        assert_eq!(layout.rows[1], "b");
        assert_eq!((layout.caret_row, layout.caret_column), (1, 1));
        terminal.draw(|frame| render(frame, &pasted)).unwrap();
        let cursor = terminal.backend().cursor_position();
        assert_eq!((cursor.x, cursor.y), (7, 20));
    }

    #[test]
    fn pending_input_uses_the_same_exact_boundary_layout_and_caret() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::WaitingInput);
        session.pending = Some(SessionPendingRequest::Input {
            turn_id,
            request_id: "boundary-input".into(),
            prompt: "value".into(),
            expected_turn_revision: 2,
        });
        let model = SessionUiModel {
            startup: Some(test_startup()),
            sessions: vec![session],
            input: "界".repeat(31),
            composer: "composer must not drive input layout".into(),
            ..Default::default()
        };

        assert_eq!(editor_text(&model), "界".repeat(31));
        let viewport = viewport_layout(Rect::new(0, 0, 72, 24), visual_state(&model), &model);
        assert_eq!(viewport.composer, Rect::new(0, 18, 72, 6));
        let backend = TestBackend::new(72, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(frame, &model)).unwrap();
        let cursor = terminal.backend().cursor_position();
        assert_eq!((cursor.x, cursor.y), (6, 20));
    }

    #[test]
    fn ctrl_c_requires_a_second_press_and_first_press_cancels_active_work() {
        let session = snapshot(SessionLifecycle::Running);
        let session_id = session.session_id;
        let mut model = SessionUiModel {
            sessions: vec![session],
            ..Default::default()
        };
        let now = Instant::now();

        assert_eq!(
            reduce_key_at(
                &mut model,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                now,
            ),
            vec![SessionUiAction::Cancel { session_id }]
        );
        assert_eq!(status_line(&model), "Ctrl+C again to exit");
        assert!(
            reduce_key_at(
                &mut model,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                now + Duration::from_millis(50),
            )
            .is_empty()
        );
        assert_eq!(
            reduce_key_at(
                &mut model,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                now + Duration::from_millis(250),
            ),
            vec![SessionUiAction::Quit]
        );
        assert!(model.ctrl_c_exit_armed_until.is_none());
    }

    #[test]
    fn ctrl_c_exit_confirmation_expires_and_other_input_disarms_it() {
        let mut model = SessionUiModel::default();
        let now = Instant::now();
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

        assert!(reduce_key_at(&mut model, ctrl_c, now).is_empty());
        assert!(
            reduce_key_at(
                &mut model,
                ctrl_c,
                now + CTRL_C_EXIT_WINDOW + Duration::from_millis(1),
            )
            .is_empty()
        );
        assert!(
            reduce_key_at(
                &mut model,
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
                now + CTRL_C_EXIT_WINDOW + Duration::from_millis(2),
            )
            .is_empty()
        );
        assert_eq!(model.composer, "x");
        assert!(model.ctrl_c_exit_armed_until.is_none());

        assert!(
            reduce_key_at(
                &mut model,
                ctrl_c,
                now + CTRL_C_EXIT_WINDOW + Duration::from_millis(3),
            )
            .is_empty()
        );
    }

    #[test]
    fn permission_and_input_branches_consume_the_whole_key_event() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut permission = snapshot(SessionLifecycle::WaitingPermission);
        permission.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: "exact-permission".into(),
            description: "write one file".into(),
            expected_turn_revision: 7,
        });
        let mut model = SessionUiModel {
            sessions: vec![permission],
            composer: "kept".into(),
            input: "also kept".into(),
            ..Default::default()
        };
        for code in [
            KeyCode::Enter,
            KeyCode::Char('q'),
            KeyCode::Char('?'),
            KeyCode::Esc,
        ] {
            assert!(reduce(&mut model, key(code, KeyModifiers::NONE)).is_empty());
        }
        reduce(&mut model, SessionUiInput::Paste("blocked paste".into()));
        assert_eq!(model.composer, "kept");
        assert_eq!(model.input, "also kept");
        assert_eq!(model.focus, SessionFocus::Composer);
        reduce(&mut model, SessionUiInput::FrameRendered);
        assert_eq!(
            reduce(&mut model, key(KeyCode::Char('d'), KeyModifiers::NONE)),
            vec![SessionUiAction::ResolvePermission {
                session_id: model.sessions[0].session_id,
                request_id: "exact-permission".into(),
                allow: false,
            }]
        );

        model.sessions[0].lifecycle = SessionLifecycle::WaitingInput;
        model.sessions[0].pending = Some(SessionPendingRequest::Input {
            turn_id,
            request_id: "exact-input".into(),
            prompt: "value".into(),
            expected_turn_revision: 8,
        });
        model.input.clear();
        reduce(&mut model, key(KeyCode::Char('j'), KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(model.input, "j\n");
        assert_eq!(model.composer, "kept");
        let input_submission_id = model.next_submission_id;
        assert_eq!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::ProvideInput {
                submission_id: input_submission_id,
                session_id: model.sessions[0].session_id,
                request_id: "exact-input".into(),
                value: "j\n".into(),
            }]
        );
    }

    #[test]
    fn presentation_groups_runs_and_pairs_tool_results_without_private_payloads() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::Ready);
        session.latest_turn_id = Some(turn_id);
        session.turns.push(latte_core::SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 3,
            status: SessionTurnStatus::Completed,
            turn_revision: 4,
            completed_at_ms: Some(4),
            failure_code: None,
        });
        session.transcript.entries = vec![
            transcript_entry(
                &ids,
                1,
                Some(turn_id),
                TranscriptKind::User,
                "检查输入",
                None,
            ),
            transcript_entry(
                &ids,
                2,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "Read crates/latte-tui/src/session.rs",
                Some(serde_json::json!({
                    "descriptor": {
                        "tool_call_id": "call_read",
                        "effect_id": "effect-read",
                        "name": "read_file",
                        "input": {"private_checkpoint": "never render this"}
                    }
                })),
            ),
            transcript_entry(
                &ids,
                3,
                Some(turn_id),
                TranscriptKind::ToolResult,
                "1,900 lines inspected",
                Some(serde_json::json!({
                    "tool_call_id": "call_read",
                    "name": "read_file",
                    "private_checkpoint": "never render this"
                })),
            ),
            transcript_entry(
                &ids,
                4,
                Some(turn_id),
                TranscriptKind::ToolResult,
                "orphan result remains readable",
                Some(serde_json::json!({"unexpected": [1, 2, 3]})),
            ),
        ];

        let projection = project_transcript(&session);
        assert_eq!(projection.len(), 1);
        assert_eq!(projection[0].heading, "Turn 3 · Completed");
        assert!(matches!(
            &projection[0].items[1],
            PresentationItem::Action {
                state: ActivityState::Succeeded,
                result: Some(ActionResult { text, .. }),
                ..
            } if text == "1,900 lines inspected"
        ));
        assert!(matches!(
            &projection[0].items[2],
            PresentationItem::Action { name, summary, .. }
                if name == "Tool result" && summary == "orphan result remains readable"
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn render_is_single_transcript_with_nested_activity_and_bounded_disclosure() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::Running);
        session.active_turn_id = Some(turn_id);
        session.latest_turn_id = Some(turn_id);
        session.turns.push(latte_core::SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            status: SessionTurnStatus::Running,
            turn_revision: 2,
            completed_at_ms: None,
            failure_code: None,
        });
        session.transcript.entries = vec![
            transcript_entry(
                &ids,
                1,
                Some(turn_id),
                TranscriptKind::User,
                "修复按键输入",
                None,
            ),
            transcript_entry(
                &ids,
                2,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "Search reduce_key in crates/latte-tui",
                Some(serde_json::json!({
                    "descriptor": {
                        "tool_call_id": "call_search",
                        "effect_id": "effect-search",
                        "name": "search",
                        "private_checkpoint": "never render this"
                    }
                })),
            ),
            transcript_entry(
                &ids,
                3,
                Some(turn_id),
                TranscriptKind::ToolResult,
                "18 matches",
                Some(serde_json::json!({
                    "tool_call_id": "call_search",
                    "name": "search",
                    "private_checkpoint": "never render this"
                })),
            ),
            transcript_entry(
                &ids,
                4,
                Some(turn_id),
                TranscriptKind::Assistant,
                "Input path located.",
                Some(serde_json::json!({"private_checkpoint": "never render this"})),
            ),
        ];
        session.transcript.has_more = true;
        let action_key = action_keys(Some(&session))[0].clone();
        let mut model = SessionUiModel {
            sessions: vec![session],
            size: (100, 30),
            focus: SessionFocus::Navigation,
            expanded_actions: BTreeSet::from([action_key]),
            progress: vec![SessionTransientProgress::AssistantDelta {
                turn_id,
                text: "Running tests...".into(),
            }],
            ..Default::default()
        };
        let screen = rendered(&model, 100, 30);
        assert!(screen.contains("Latte Code"));
        assert!(screen.contains("·  Running"));
        assert!(screen.contains("修 复 按 键 输 入"), "{screen}");
        assert!(!screen.contains("▎"), "{screen}");
        assert!(screen.contains("Turn 1 · Running"));
        assert!(screen.contains("search  Search reduce_key"));
        assert!(screen.contains("18 matches"));
        assert!(screen.contains("Input path located"));
        assert!(screen.contains("earlier transcript cards are omitted"));
        assert!(screen.contains("Running tests"));
        assert!(!screen.contains("Sessions"));
        assert!(!screen.contains("Transcript ·"));
        assert!(!screen.contains("Composer ·"));
        assert!(!screen.contains('┌'));
        assert!(!screen.contains('┐'));
        assert!(!screen.contains('┘'));
        assert!(!screen.contains("private_checkpoint"));

        model.help = true;
        let help = rendered(&model, 100, 30);
        assert!(help.contains("Single-session transcript"));

        let narrow = rendered(&model, 72, 24);
        assert!(narrow.contains("Latte Code"));
        assert!(!narrow.contains("Sessions"));

        model.help = false;
        let constrained = rendered(&model, 30, 8);
        assert!(constrained.contains("Latte Code"));
        assert!(!constrained.contains("Terminal too small"));
        assert!(is_submit(KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE)));
        assert!(is_submit(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::CONTROL
        )));
        assert!(is_submit(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        assert!(!is_submit(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::SHIFT
        )));
        assert!(is_newline(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::SHIFT
        )));
        let mut graphemes = "a👩‍💻".to_owned();
        pop_grapheme(&mut graphemes);
        assert_eq!(graphemes, "a");
        assert_eq!(
            centered(Rect::new(0, 0, 100, 100), 50, 50),
            Rect::new(25, 25, 50, 50)
        );
    }

    #[test]
    fn constrained_terminals_keep_rendering_the_product_layout() {
        let cases = [
            ("idle", idle_model()),
            ("working", working_model()),
            ("permission", permission_model()),
            ("reconciliation", reconciliation_model()),
            ("complete", complete_model()),
        ];
        for (name, model) in cases {
            for (width, height) in [(48, 24), (40, 16), (30, 8), (20, 5)] {
                let screen = rendered(&model, width, height);
                assert!(screen.contains("Latte Code"), "{name} {width}x{height}");
                assert!(screen.contains('›'), "{name} {width}x{height}");
                assert!(
                    !screen.contains("Terminal too small")
                        && !screen.contains("Resize to continue"),
                    "{name} {width}x{height}"
                );
            }
        }

        let permission = rendered(&permission_model(), 30, 8);
        assert!(permission.contains("Permission"));
        assert!(permission.contains("Ctrl+A"));

        let reconciliation = rendered(&reconciliation_model(), 30, 8);
        assert!(reconciliation.contains("Reconciliation"));
        assert!(reconciliation.contains("Ctrl+R"));

        let idle = idle_model();
        for (width, height) in [(48, 24), (40, 16), (30, 8), (20, 5)] {
            let screen = rendered(&idle, width, height);
            assert!(!screen.contains("Scoped repository changes, with evidence."));
            assert!(!screen.contains("Fix a failing test"));
            assert!(!screen.contains("Explain this codebase"));
            assert!(!screen.contains("Review my changes"));
            if width >= 40 {
                assert!(
                    screen.contains("Ctrl+Enter send · Ctrl+P commands"),
                    "{width}x{height}"
                );
                assert!(screen.contains("runtime-model"), "{width}x{height}");
                assert!(screen.contains("~/projects/latte-code"), "{width}x{height}");
                assert!(screen.contains("Ask mode"), "{width}x{height}");
            }
        }
    }

    #[test]
    fn test_backend_distinguishes_idle_permission_and_completed_states() {
        let idle = rendered(&idle_model(), 100, 30);
        assert!(idle.contains("╭────╮"));
        assert!(idle.contains("Latte Code"));
        assert!(!idle.contains("not bound"));
        assert!(idle.contains("Describe an outcome"));
        assert!(!idle.contains("Scoped repository changes, with evidence."));
        assert!(!idle.contains("Fix a failing test"));
        assert!(!idle.contains("Explain this codebase"));
        assert!(!idle.contains("Review my changes"));
        assert!(idle.contains("model:"));
        assert!(idle.contains("runtime-model"));
        assert!(idle.contains("directory:"));
        assert!(idle.contains("~/projects/latte-code"));
        assert!(idle.contains("permissions:"));
        assert!(idle.contains("Ask mode"));
        assert!(idle.contains("Ctrl+Enter send · Ctrl+P commands"));
        assert!(!idle.contains("Transcript ·"));
        assert!(!idle.contains("Composer ·"));

        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut permission = snapshot(SessionLifecycle::WaitingPermission);
        permission.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: "permission-state".into(),
            description: "Edit one file".into(),
            expected_turn_revision: 2,
        });
        let permission_screen = rendered(
            &SessionUiModel {
                sessions: vec![permission],
                ..Default::default()
            },
            80,
            24,
        );
        assert!(permission_screen.contains("Waiting for approval"));
        assert!(permission_screen.contains("Permission required"));
        assert!(permission_screen.contains("Edit one file"));
        assert!(permission_screen.contains("Enter does nothing"));
        assert!(!permission_screen.contains("Transcript ·"));
        assert!(!permission_screen.contains("Composer ·"));

        let mut complete = snapshot(SessionLifecycle::Ready);
        complete.transcript.entries.push(transcript_entry(
            &ids,
            2,
            Some(turn_id),
            TranscriptKind::Completion,
            "Composer input handling fixed.",
            None,
        ));
        complete.turns.push(latte_core::SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            status: SessionTurnStatus::Completed,
            turn_revision: 2,
            completed_at_ms: Some(2),
            failure_code: None,
        });
        let complete_screen = rendered(
            &SessionUiModel {
                sessions: vec![complete],
                ..Default::default()
            },
            80,
            18,
        );
        assert!(complete_screen.contains("Latte Code"));
        assert!(complete_screen.contains("·  Ready"));
        assert!(complete_screen.contains("● Completed"));
        assert!(complete_screen.contains("Composer input handling fixed"));
        assert!(complete_screen.contains("Ready for follow-up"));
        assert!(!complete_screen.contains("Changed"));
        assert!(!complete_screen.contains("Verified"));

        for lifecycle in [
            SessionLifecycle::Running,
            SessionLifecycle::WaitingInput,
            SessionLifecycle::Interrupted,
            SessionLifecycle::Failed,
            SessionLifecycle::ReconciliationRequired,
        ] {
            assert!(!lifecycle_label(lifecycle).is_empty());
            assert_ne!(lifecycle_color(lifecycle), Color::Reset);
        }
    }

    #[test]
    fn prototype_palette_uses_exact_rgb_roles() {
        assert_eq!(TERMINAL, palette::CANVAS);
        assert_eq!(TERMINAL_DEEP, palette::PANE);
        assert_eq!(SURFACE, palette::COMPOSER);
        assert_eq!(SURFACE_STRONG, palette::USER_CARD);
        assert_eq!(LINE, palette::BORDER);
        assert_eq!(LINE_SOFT, palette::HAIRLINE);
        assert_eq!(TEXT, palette::TEXT);
        assert_eq!(TEXT_SOFT, palette::TEXT_SOFT);
        assert_eq!(MUTED, palette::MUTED);
        assert_eq!(FAINT, palette::FAINT);
        assert_eq!(LATTE, palette::LATTE);
        assert_eq!(LATTE_BRIGHT, palette::LATTE_BRIGHT);
        assert_eq!(GREEN, palette::SUCCESS);
        assert_eq!(CYAN, palette::INFO);
        assert_eq!(RED, palette::DANGER);
        assert_eq!(AMBER, palette::WARNING);
        assert_eq!(DIFF_ADD, palette::SUCCESS);
        assert_eq!(DIFF_REMOVE, palette::DANGER);
    }

    #[test]
    fn prototype_row_bands_and_insets_are_exact_at_all_three_tiers() {
        let idle = idle_model();
        // Wide viewports use the 2-pane Editorial Stage + right tabbed workspace pane;
        // Medium and Narrow fall back to a focused single-column Editorial Stage.
        for (width, height, center_w, right_w, header_h, composer_y, composer_h, idle_inset) in [
            (160, 80, 125, 34, 20, 74, 6, 7),
            (120, 40, 87, 32, 15, 34, 6, 7),
            (100, 30, 100, 0, 15, 24, 6, 4),
            (72, 24, 72, 0, 12, 18, 6, 2),
        ] {
            let layout = viewport_layout(Rect::new(0, 0, width, height), VisualState::Idle, &idle);
            assert_eq!(layout.right_pane.width, right_w, "{width}x{height}");
            assert_eq!(
                layout.center,
                Rect::new(0, 0, center_w, height),
                "{width}x{height}"
            );
            assert_eq!(
                layout.header,
                Rect::new(0, 0, center_w, header_h),
                "{width}x{height}"
            );
            assert_eq!(layout.transcript.y, header_h, "{width}x{height}");
            assert_eq!(layout.transcript.bottom(), composer_y, "{width}x{height}");
            assert_eq!(
                layout.composer,
                Rect::new(0, composer_y, center_w, composer_h),
                "{width}x{height}"
            );
            assert_eq!(layout.tier.idle_inset(), idle_inset);
        }

        let working = working_model();
        for (width, height, center_w, right_w, header_h, composer_y, composer_h, inset) in [
            (120, 40, 87, 32, 2, 34, 6, 3),
            (100, 30, 100, 0, 2, 24, 6, 3),
            (72, 24, 72, 0, 2, 18, 6, 2),
        ] {
            let layout = viewport_layout(
                Rect::new(0, 0, width, height),
                VisualState::Active,
                &working,
            );
            assert_eq!(layout.right_pane.width, right_w, "{width}x{height}");
            assert_eq!(
                layout.header,
                Rect::new(0, 0, center_w, header_h),
                "{width}x{height}"
            );
            assert_eq!(layout.transcript.y, header_h, "{width}x{height}");
            assert_eq!(layout.transcript.bottom(), composer_y, "{width}x{height}");
            assert_eq!(
                layout.composer,
                Rect::new(0, composer_y, center_w, composer_h),
                "{width}x{height}"
            );
            assert_eq!(layout.transcript_inset, inset);
        }
    }

    #[test]
    fn test_backend_working_geometry_and_styles_match_the_prototype() {
        let model = working_model();
        let wide = rendered_buffer(&model, 120, 40);
        // Wide 2-pane Editorial Stage: center [0..87), divider @ 87, right pane [88..120).
        let layout = viewport_layout(Rect::new(0, 0, 120, 40), VisualState::Active, &model);
        let user_left = layout.center.x + layout.transcript_inset;
        let user_right = layout.center.right() - layout.transcript_inset - 1;
        let user_top = layout.transcript.y + 2;
        for y in user_top..user_top + 3 {
            for x in user_left..=user_right {
                assert_eq!(wide[(x, y)].bg, SURFACE_STRONG, "cell ({x},{y})");
            }
            assert_eq!(wide[(user_left, y)].symbol(), " ");
        }
        let comp_left = layout.center.x + layout.composer_inset;
        let comp_right = layout.center.right() - layout.composer_inset - 1;
        assert_eq!(wide[(comp_left, layout.composer.y)].symbol(), "╭");
        assert_eq!(wide[(comp_right, layout.composer.y)].symbol(), "╮");
        assert_eq!(wide[(comp_left, layout.composer.y)].fg, palette::OAT_FOCUS);
        assert_eq!(
            wide[(comp_left, layout.composer.bottom() - 1)].symbol(),
            "╰"
        );
        assert_eq!(
            wide[(comp_right, layout.composer.bottom() - 1)].symbol(),
            "╯"
        );
        assert_ne!(
            wide[(comp_left + 2, layout.composer.bottom() - 2)].symbol(),
            " "
        );

        let medium = rendered_buffer(&model, 100, 30);
        for y in 4..=6 {
            for x in 3..=96 {
                assert_eq!(medium[(x, y)].bg, SURFACE_STRONG, "cell ({x},{y})");
            }
        }
        assert_eq!(medium[(3, 24)].symbol(), "╭");
        assert_eq!(medium[(96, 24)].symbol(), "╮");

        let narrow = rendered_buffer(&model, 72, 24);
        assert_eq!(narrow[(2, 18)].symbol(), "╭");
        assert_eq!(narrow[(69, 18)].symbol(), "╮");
        assert_ne!(narrow[(2, 22)].symbol(), " ");
        assert_ne!(narrow[(2, 23)].symbol(), " ");
        for y in 2..18 {
            assert_eq!(narrow[(0, y)].symbol(), " ");
            assert_eq!(narrow[(1, y)].symbol(), " ");
        }
    }

    #[test]
    fn scrolling_only_changes_the_transcript_band() {
        let mut model = working_model();
        let ids = SystemIdSource::default();
        let turn_id = model.sessions[0].active_turn_id.unwrap();
        for sequence in 4..=48 {
            model.sessions[0].transcript.entries.push(transcript_entry(
                &ids,
                sequence,
                Some(turn_id),
                TranscriptKind::Assistant,
                &format!("scroll fixture row {sequence}"),
                None,
            ));
        }
        let layout = viewport_layout(Rect::new(0, 0, 120, 40), VisualState::Active, &model);
        let before = rendered_buffer(&model, 120, 40);
        let after = rendered_buffer(&SessionUiModel { scroll: 8, ..model }, 120, 40);
        for y in 0..layout.transcript.y {
            for x in 0..120 {
                assert_eq!(before[(x, y)], after[(x, y)], "header ({x},{y})");
            }
        }
        for y in layout.composer.y..40 {
            for x in 0..120 {
                assert_eq!(before[(x, y)], after[(x, y)], "composer ({x},{y})");
            }
        }
        assert!((layout.transcript.y..layout.transcript.bottom()).any(|y| {
            (layout.center.x..layout.center.right()).any(|x| before[(x, y)] != after[(x, y)])
        }));
    }

    #[test]
    fn idle_brand_environment_and_minimal_content_reflow_with_authoritative_values() {
        let model = idle_model();
        for (width, height) in [(160, 80), (120, 40), (100, 30), (72, 24)] {
            let layout = viewport_layout(Rect::new(0, 0, width, height), VisualState::Idle, &model);
            let buffer = rendered_buffer(&model, width, height);
            let center_tier = ViewportTier::for_width(layout.center.width);
            let inset = bounded_inset(layout.center.width, center_tier.idle_inset());
            let divider_y = layout.header.bottom() - 1;
            assert_eq!(
                buffer[(layout.center.x + inset, divider_y)].symbol(),
                "─",
                "{width}x{height}"
            );
            assert_eq!(
                buffer[(layout.center.x + inset, divider_y)].fg,
                LINE_SOFT,
                "{width}x{height}"
            );
            let (card_x, card_y) = find_symbol(&buffer, "┌").expect("environment card");
            assert_eq!(buffer[(card_x, card_y)].fg, LINE, "{width}x{height}");
            assert_eq!(
                buffer[(card_x, card_y)].bg,
                TERMINAL_DEEP,
                "{width}x{height}"
            );
            assert_eq!(
                buffer[(layout.center.x + layout.composer_inset, layout.composer.y)].symbol(),
                "╭",
                "{width}x{height}"
            );
            assert_eq!(
                buffer[(layout.center.x + layout.composer_inset, layout.composer.y)].fg,
                palette::OAT_FOCUS,
                "{width}x{height}"
            );
            let screen = buffer_text(&buffer);
            assert!(!screen.contains("Scoped repository changes, with evidence."));
            assert!(!screen.contains("Fix a failing test"));
            assert!(!screen.contains("Explain this codebase"));
            assert!(!screen.contains("Review my changes"));
            assert!(screen.contains("Ctrl+Enter send · Ctrl+P commands"));
        }
        let expanded = rendered_buffer(&model, 160, 80);
        let (tip_x, tip_y) = find_text_row(&expanded, "Tip:").expect("tip");
        assert_eq!(tip_x, 7);
        assert!(tip_y >= 19);
        let screen = buffer_text(&expanded);
        assert!(screen.contains("Build · runtime-model · Ask"));
        assert!(!screen.contains("xhigh"));
        assert!(!screen.contains("cost"));
        assert!(!screen.contains("branch"));
        assert!(!screen.contains("credential"));
    }

    #[test]
    fn idle_expanded_brand_cup_silhouette_is_complete() {
        let mut model = idle_model();
        model.right_pane_open = false;
        // With right pane closed at 160x80, center is 160x80 (IdleComposition::Expanded).
        let expanded = rendered_buffer(&model, 160, 80);
        let base_x = 7;
        let base_y = 5;
        for (x, y) in [
            (base_x + 1, base_y),
            (base_x + 3, base_y),
            (base_x + 5, base_y),
        ] {
            assert_mark_cell(&expanded, x, y, "╱");
        }
        assert_mark_cell(&expanded, base_x, base_y + 1, "╭");
        for x in base_x + 1..=base_x + 4 {
            assert_mark_cell(&expanded, x, base_y + 1, "─");
        }
        assert_mark_cell(&expanded, base_x + 5, base_y + 1, "╮");
        assert_mark_cell(&expanded, base_x, base_y + 2, "│");
        assert_mark_cell(&expanded, base_x + 5, base_y + 2, "├");
        assert_mark_cell(&expanded, base_x + 6, base_y + 2, "╮");
        assert_mark_cell(&expanded, base_x, base_y + 3, "╰");
        for x in base_x + 1..=base_x + 4 {
            assert_mark_cell(&expanded, x, base_y + 3, "─");
        }
        assert_mark_cell(&expanded, base_x + 5, base_y + 3, "╯");
        assert_mark_cell(&expanded, base_x + 6, base_y + 3, "╯");
    }

    #[test]
    fn idle_wide_brand_cup_silhouette_is_complete() {
        let mut model = idle_model();
        model.right_pane_open = false;
        // With right pane closed at 120x40, center is 120x40 (IdleComposition::Wide).
        let wide = rendered_buffer(&model, 120, 40);
        let base_x = 7;
        let base_y = 3;
        for (x, y) in [
            (base_x + 1, base_y),
            (base_x + 3, base_y),
            (base_x + 5, base_y),
        ] {
            assert_mark_cell(&wide, x, y, "╱");
        }
        assert_mark_cell(&wide, base_x, base_y + 1, "╭");
        for x in base_x + 1..=base_x + 4 {
            assert_mark_cell(&wide, x, base_y + 1, "─");
        }
        assert_mark_cell(&wide, base_x + 5, base_y + 1, "╮");
        assert_mark_cell(&wide, base_x, base_y + 2, "│");
        assert_mark_cell(&wide, base_x + 5, base_y + 2, "├");
        assert_mark_cell(&wide, base_x + 6, base_y + 2, "╮");
        assert_mark_cell(&wide, base_x, base_y + 3, "╰");
        for x in base_x + 1..=base_x + 4 {
            assert_mark_cell(&wide, x, base_y + 3, "─");
        }
        assert_mark_cell(&wide, base_x + 5, base_y + 3, "╯");
        assert_mark_cell(&wide, base_x + 6, base_y + 3, "╯");
    }

    #[test]
    fn idle_stacked_and_compact_brand_cups_remain_complete() {
        let model = idle_model();
        let stacked = rendered_buffer(&model, 100, 30);
        for (x, y) in [(5, 1), (7, 1), (9, 1)] {
            assert_mark_cell(&stacked, x, y, "╱");
        }
        assert_mark_cell(&stacked, 4, 2, "╭");
        for x in 5..=8 {
            assert_mark_cell(&stacked, x, 2, "─");
        }
        assert_mark_cell(&stacked, 9, 2, "╮");
        assert_mark_cell(&stacked, 4, 3, "│");
        assert_mark_cell(&stacked, 9, 3, "├");
        assert_mark_cell(&stacked, 10, 3, "╮");
        assert_mark_cell(&stacked, 4, 4, "╰");
        for x in 5..=8 {
            assert_mark_cell(&stacked, x, 4, "─");
        }
        assert_mark_cell(&stacked, 9, 4, "╯");
        assert_mark_cell(&stacked, 10, 4, "╯");

        let compact = rendered_buffer(&model, 72, 24);
        assert_mark_cell(&compact, 3, 1, "╱");
        assert_mark_cell(&compact, 5, 1, "╱");
        assert_mark_cell(&compact, 7, 1, "╱");
        assert_mark_cell(&compact, 2, 2, "╭");
        for x in 3..=6 {
            assert_mark_cell(&compact, x, 2, "─");
        }
        assert_mark_cell(&compact, 7, 2, "╮");
        assert_mark_cell(&compact, 2, 3, "│");
        assert_mark_cell(&compact, 7, 3, "├");
        assert_mark_cell(&compact, 8, 3, "╮");
        assert_mark_cell(&compact, 2, 4, "╰");
        for x in 3..=6 {
            assert_mark_cell(&compact, x, 4, "─");
        }
        assert_mark_cell(&compact, 7, 4, "╯");
        assert_mark_cell(&compact, 8, 4, "╯");

        let very_narrow = rendered_buffer(&model, 48, 24);
        assert_mark_cell(&very_narrow, 3, 1, "╱");
        assert_mark_cell(&very_narrow, 5, 1, "╱");
        assert_eq!(very_narrow[(7, 1)].symbol(), " ");
        assert_mark_cell(&very_narrow, 2, 2, "╭");
        for x in 3..=5 {
            assert_mark_cell(&very_narrow, x, 2, "─");
        }
        assert_mark_cell(&very_narrow, 6, 2, "╮");
        assert_mark_cell(&very_narrow, 2, 3, "│");
        assert_mark_cell(&very_narrow, 6, 3, "├");
        assert_mark_cell(&very_narrow, 7, 3, "╮");
        assert_mark_cell(&very_narrow, 2, 4, "╰");
        for x in 3..=5 {
            assert_mark_cell(&very_narrow, x, 4, "─");
        }
        assert_mark_cell(&very_narrow, 6, 4, "╯");
        assert_mark_cell(&very_narrow, 7, 4, "╯");
        let (very_narrow_title_x, _) =
            find_text_row(&very_narrow, "Latte Code").expect("very narrow brand title");
        assert_eq!(very_narrow_title_x, 10);

        let constrained = rendered(&model, 40, 16);
        assert!(constrained.contains("● Latte Code"));
        assert!(!constrained.contains(" ╱ ╱ ╱"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn permission_reconciliation_and_completion_keep_distinct_hierarchy() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut permission = snapshot(SessionLifecycle::WaitingPermission);
        permission.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: "permission-geometry".into(),
            description: "Edit src/lib.rs".into(),
            expected_turn_revision: 2,
        });
        let permission_buffer = rendered_buffer(
            &SessionUiModel {
                sessions: vec![permission],
                ..Default::default()
            },
            120,
            40,
        );
        let (permission_x, permission_y) =
            find_symbol(&permission_buffer, "┌").expect("permission card");
        let perm_layout = viewport_layout(
            Rect::new(0, 0, 120, 40),
            VisualState::Permission,
            &SessionUiModel::default(),
        );
        let perm_card_w = perm_layout
            .center
            .width
            .saturating_sub(perm_layout.transcript_inset * 2)
            .saturating_sub(2)
            .clamp(20, 76);
        assert_eq!(
            permission_x,
            perm_layout.center.x + perm_layout.transcript_inset + 1
        );
        assert_eq!(
            permission_buffer[(permission_x + perm_card_w - 1, permission_y)].symbol(),
            "┐"
        );
        assert_eq!(permission_buffer[(permission_x, permission_y)].fg, AMBER);
        assert_eq!(permission_buffer[(permission_x, permission_y)].bg, SURFACE);

        let effect_id = "effect-authoritative-7";
        let mut reconciliation = snapshot(SessionLifecycle::ReconciliationRequired);
        reconciliation.transcript.entries.push(transcript_entry(
            &ids,
            2,
            None,
            TranscriptKind::Failure,
            "effect outcome unknown",
            Some(serde_json::json!({"effect_id": effect_id, "status": "unknown"})),
        ));
        let reconciliation_buffer = rendered_buffer(
            &SessionUiModel {
                sessions: vec![reconciliation],
                ..Default::default()
            },
            120,
            40,
        );
        let (reconciliation_x, reconciliation_y) =
            find_symbol(&reconciliation_buffer, "┌").expect("reconciliation card");
        assert_eq!(
            reconciliation_x,
            perm_layout.center.x + perm_layout.transcript_inset + 1
        );
        assert_eq!(
            reconciliation_buffer[(reconciliation_x + perm_card_w - 1, reconciliation_y)].symbol(),
            "┐"
        );

        let mut complete = snapshot(SessionLifecycle::Ready);
        complete.latest_turn_id = Some(turn_id);
        complete.turns.push(latte_core::SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            status: SessionTurnStatus::Completed,
            turn_revision: 2,
            completed_at_ms: Some(2),
            failure_code: None,
        });
        complete.transcript.entries.push(transcript_entry(
            &ids,
            2,
            Some(turn_id),
            TranscriptKind::Completion,
            "The change is complete.",
            None,
        ));
        let complete_buffer = rendered_buffer(
            &SessionUiModel {
                sessions: vec![complete],
                ..Default::default()
            },
            120,
            40,
        );
        let (_, completed_y) = find_text_row(&complete_buffer, "Completed").expect("completed");
        let (prose_x, prose_y) =
            find_text_row(&complete_buffer, "The change is complete.").expect("completion prose");
        assert!(prose_y > completed_y);
        assert_eq!(complete_buffer[(prose_x, prose_y)].fg, TEXT);
        assert_eq!(complete_buffer[(prose_x, prose_y)].bg, TERMINAL);
        let complete_screen = buffer_text(&complete_buffer);
        assert!(!complete_screen.contains("Changed"));
        assert!(!complete_screen.contains("Verified"));
    }

    #[test]
    fn authoritative_repository_permission_tool_and_handoff_data_are_projected() {
        let working = rendered(&working_model(), 120, 40);
        assert!(working.contains("~/projects/latte-code"));
        assert!(working.contains("Query: reduce_key"));

        let permission = rendered(&permission_model(), 120, 40);
        assert!(permission.contains("Operation  Edit file"));
        assert!(permission.contains("Target     src/lib.rs"));
        assert!(permission.contains("Scope      Edit src/lib.rs"));

        let complete = rendered(&complete_model(), 120, 40);
        assert!(complete.contains("CHANGED"));
        assert!(complete.contains("crates/latte-tui/src/session.rs"));
        assert!(complete.contains("VERIFIED"));
        assert!(complete.contains("cargo test -p latte-tui"));
        assert!(complete.contains("all focused tests passed"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn test_backend_covers_every_prototype_state_at_all_required_sizes() {
        let cases = [
            ("idle", idle_model()),
            ("working", working_model()),
            ("permission", permission_model()),
            ("reconciliation", reconciliation_model()),
            ("complete", complete_model()),
        ];
        for (name, model) in cases {
            let state = visual_state(&model);
            for (width, height) in [(160, 80), (120, 40), (100, 30), (72, 24)] {
                let layout = viewport_layout(Rect::new(0, 0, width, height), state, &model);
                assert_eq!(
                    layout.header.height + layout.transcript.height + layout.composer.height,
                    height,
                    "{name} {width}x{height}"
                );
                let divider_width = u16::from(layout.divider_x.is_some());
                assert_eq!(
                    layout.center.width + divider_width + layout.right_pane.width,
                    width,
                    "{name} {width}x{height}"
                );
                assert_eq!(
                    layout.transcript.y,
                    layout.header.bottom(),
                    "{name} {width}x{height}"
                );
                assert_eq!(
                    layout.transcript.bottom(),
                    layout.composer.y,
                    "{name} {width}x{height}"
                );

                let buffer = rendered_buffer(&model, width, height);
                let screen = buffer_text(&buffer);
                assert!(
                    screen.contains("~/projects/latte-code"),
                    "{name} {width}x{height}"
                );
                let center_tier = ViewportTier::for_width(layout.center.width);
                let header_inset = if state == VisualState::Idle {
                    bounded_inset(layout.center.width, center_tier.idle_inset())
                } else {
                    layout.transcript_inset
                };
                let header_rule_y = layout.header.bottom() - 1;
                assert_eq!(
                    buffer[(layout.center.x + header_inset, header_rule_y)].symbol(),
                    "─",
                    "{name} {width}x{height}"
                );
                assert_eq!(
                    buffer[(layout.center.x + header_inset, header_rule_y)].fg,
                    LINE_SOFT,
                    "{name} {width}x{height}"
                );

                let composer_left = layout.center.x + layout.composer_inset;
                let composer_right = layout.center.right() - layout.composer_inset - 1;
                let expected_border =
                    if matches!(state, VisualState::Permission | VisualState::Reconciliation) {
                        AMBER
                    } else {
                        palette::OAT_FOCUS
                    };
                assert_eq!(
                    buffer[(composer_left, layout.composer.y)].symbol(),
                    "╭",
                    "{name} {width}x{height}"
                );
                assert_eq!(
                    buffer[(composer_left, layout.composer.y)].fg,
                    expected_border,
                    "{name} {width}x{height}"
                );
                assert_eq!(
                    buffer[(composer_right, layout.composer.y)].symbol(),
                    "╮",
                    "{name} {width}x{height}"
                );
                let bottom_border_y = if center_tier == ViewportTier::Narrow
                    && !matches!(state, VisualState::Permission | VisualState::Reconciliation)
                {
                    height - 3
                } else if matches!(state, VisualState::Permission | VisualState::Reconciliation) {
                    height - 2
                } else {
                    height - 1
                };
                assert_eq!(
                    buffer[(composer_left, bottom_border_y)].symbol(),
                    "╰",
                    "{name} {width}x{height}"
                );
                assert_eq!(
                    buffer[(composer_left, bottom_border_y)].fg,
                    expected_border,
                    "{name} {width}x{height}"
                );

                match state {
                    VisualState::Idle => {
                        assert!(screen.contains("Latte Code"), "{name} {width}x{height}");
                        assert!(!screen.contains("Connected"), "{name} {width}x{height}");
                        assert!(screen.contains("directory:"), "{name} {width}x{height}");
                        assert!(screen.contains("permissions:"), "{name} {width}x{height}");
                        assert!(
                            screen.contains("Ctrl+Enter send · Ctrl+P commands"),
                            "{name} {width}x{height}"
                        );
                        assert!(!screen.contains("Scoped repository changes, with evidence."));
                        assert!(!screen.contains("Fix a failing test"));
                        assert!(!screen.contains("Explain this codebase"));
                        assert!(!screen.contains("Review my changes"));
                    }
                    VisualState::Active => {
                        let transcript_left = layout.center.x + layout.transcript_inset;
                        let transcript_right = layout.center.right() - layout.transcript_inset;
                        let user_y = layout.transcript.y + 2;
                        for y in user_y..user_y + 3 {
                            for x in transcript_left..transcript_right {
                                assert_eq!(buffer[(x, y)].bg, SURFACE_STRONG, "{name} ({x},{y})");
                            }
                            assert_eq!(buffer[(transcript_left, y)].symbol(), " ", "{name}");
                        }
                    }
                    VisualState::Permission | VisualState::Reconciliation => {
                        let transcript_left = layout.center.x + layout.transcript_inset;
                        let card_x = transcript_left + 1;
                        let card_height = if state == VisualState::Permission {
                            8
                        } else {
                            7
                        };
                        let card_y = layout
                            .transcript
                            .bottom()
                            .saturating_sub(card_height)
                            .saturating_sub(1);
                        let card_width = layout
                            .center
                            .width
                            .saturating_sub(layout.transcript_inset * 2)
                            .saturating_sub(2)
                            .clamp(20, 76);
                        assert_eq!(buffer[(card_x, card_y)].symbol(), "┌", "{name}");
                        assert_eq!(buffer[(card_x, card_y)].fg, AMBER, "{name}");
                        assert_eq!(buffer[(card_x, card_y)].bg, SURFACE, "{name}");
                        assert_eq!(
                            buffer[(card_x + card_width - 1, card_y)].symbol(),
                            "┐",
                            "{name}"
                        );
                        assert!(
                            card_x + card_width <= layout.center.right() - layout.transcript_inset,
                            "{name}"
                        );
                    }
                    VisualState::Complete => {
                        let (heading_x, heading_y) =
                            find_text_row(&buffer, "Completed").expect("completed heading");
                        assert_eq!(buffer[(heading_x, heading_y)].fg, TEXT, "{name}");
                        let (prose_x, prose_y) =
                            find_text_row(&buffer, "The requested repository change")
                                .expect("completion prose");
                        assert!(prose_y > heading_y, "{name}");
                        assert_eq!(buffer[(prose_x, prose_y)].fg, TEXT, "{name}");
                        assert_eq!(buffer[(prose_x, prose_y)].bg, TERMINAL, "{name}");
                    }
                }
            }
        }
    }

    #[test]
    fn blocking_cards_ignore_transcript_scroll_and_keep_fixed_chrome() {
        for model in [permission_model(), reconciliation_model()] {
            for (width, height) in [(120, 40), (100, 30), (72, 24)] {
                let before = rendered_buffer(&model, width, height);
                let after = rendered_buffer(
                    &SessionUiModel {
                        scroll: u16::MAX,
                        ..model.clone()
                    },
                    width,
                    height,
                );
                let (card_x, card_y) =
                    find_symbol(&before, "┌").expect("blocking card before scroll");
                let (after_x, after_y) =
                    find_symbol(&after, "┌").expect("blocking card after scroll");
                let state = visual_state(&model);
                let layout = viewport_layout(Rect::new(0, 0, width, height), state, &model);
                let card_right = card_x
                    + layout
                        .center
                        .width
                        .saturating_sub(layout.transcript_inset * 2)
                        .saturating_sub(2)
                        .clamp(20, 76)
                    - 1;
                assert_eq!((after_x, after_y), (card_x, card_y));
                assert_eq!(before[(card_x, card_y)].symbol(), "┌");
                assert_eq!(after[(card_x, card_y)].symbol(), "┌");
                assert_eq!(after[(card_right, card_y)].symbol(), "┐");
                let card_height = if state == VisualState::Permission {
                    8
                } else {
                    7
                };
                for y in card_y..card_y + card_height {
                    for x in card_x..=card_right {
                        assert_eq!(before[(x, y)], after[(x, y)], "card ({x},{y})");
                    }
                }
                for y in layout.header.y..layout.header.bottom() {
                    for x in 0..width {
                        assert_eq!(before[(x, y)], after[(x, y)], "header ({x},{y})");
                    }
                }
                for y in layout.composer.y..layout.composer.bottom() {
                    for x in 0..width {
                        assert_eq!(before[(x, y)], after[(x, y)], "composer ({x},{y})");
                    }
                }
            }
        }
    }

    #[test]
    fn rendered_status_roles_use_only_the_prototype_rgb_palette() {
        for (lifecycle, expected) in [
            (SessionLifecycle::Ready, GREEN),
            (SessionLifecycle::Running, CYAN),
            (SessionLifecycle::WaitingPermission, AMBER),
            (SessionLifecycle::WaitingInput, AMBER),
            (SessionLifecycle::Interrupted, AMBER),
            (SessionLifecycle::Failed, RED),
            (SessionLifecycle::ReconciliationRequired, AMBER),
        ] {
            let model = lifecycle_model(lifecycle);
            let buffer = rendered_buffer(&model, 120, 40);
            assert_eq!(buffer[(3, 0)].symbol(), "●");
            assert_eq!(buffer[(3, 0)].fg, expected, "{lifecycle:?}");
        }

        for (status, expected) in [
            (SessionTurnStatus::Queued, CYAN),
            (SessionTurnStatus::Running, CYAN),
            (SessionTurnStatus::Cancelling, CYAN),
            (SessionTurnStatus::WaitingPermission, AMBER),
            (SessionTurnStatus::WaitingInput, AMBER),
            (SessionTurnStatus::Interrupted, AMBER),
            (SessionTurnStatus::Failed, RED),
            (SessionTurnStatus::Completed, GREEN),
        ] {
            let model = run_status_model(status);
            let buffer = rendered_buffer(&model, 120, 40);
            let (x, y) = (2..buffer.area.height)
                .find_map(|row| {
                    (0..86)
                        .find_map(|col| (buffer[(col, row)].symbol() == "●").then_some((col, row)))
                })
                .expect("phase status dot in editorial stage");
            assert_eq!(buffer[(x, y)].fg, expected, "{status:?}");
        }

        for (state, symbol, expected) in [
            (ActivityState::Recorded, "·", MUTED),
            (ActivityState::Running, "◌", CYAN),
            (ActivityState::Waiting, "!", AMBER),
            (ActivityState::Succeeded, "✓", GREEN),
            (ActivityState::Failed, "×", RED),
        ] {
            assert_eq!(activity_style(state), (symbol, expected));
        }
        for (model, symbol, expected) in [
            (activity_model(ActivityState::Recorded), "·", MUTED),
            (activity_model(ActivityState::Running), "◌", CYAN),
            (activity_model(ActivityState::Waiting), "!", AMBER),
            (activity_model(ActivityState::Succeeded), "✓", GREEN),
            (activity_model(ActivityState::Failed), "×", RED),
        ] {
            let buffer = rendered_buffer(&model, 120, 40);
            let (name_x, y) =
                find_text_row(&buffer, "Inspect  Inspect the repository").expect("activity row");
            let x = name_x.saturating_sub(2);
            assert_eq!(buffer[(x, y)].symbol(), symbol);
            assert_eq!(buffer[(x, y)].fg, expected, "{symbol}");
        }
    }

    #[test]
    fn snapshot_refresh_invalidates_stale_reconciliation_and_dispatches_one_queued_follow_up() {
        let mut model = SessionUiModel::default();
        let mut ready = snapshot(SessionLifecycle::Ready);
        ready.session_revision = 9;
        let session_id = ready.session_id;
        model.sessions = vec![snapshot(SessionLifecycle::ReconciliationRequired)];
        model.reconciliation_confirmation = Some((
            model.sessions[0].session_id,
            EffectId::new("stale").unwrap(),
        ));
        model.queued_follow_up = Some("continue from durable state".into());
        model.pending_submission = Some(PendingSubmission {
            submission_id: 41,
            prompt: "continue from durable state".into(),
            session_id: Some(session_id),
            after_sequence: u64::MAX,
        });

        let actions = reduce(&mut model, SessionUiInput::Snapshot(vec![ready]));
        assert_eq!(
            actions,
            vec![SessionUiAction::FollowUp {
                submission_id: 41,
                session_id,
                expected_session_revision: 9,
                expected_permission_mode: Some(latte_core::PermissionMode::Ask),
                uncertain_queue_id: None,
                prompt: "continue from durable state".into(),
            }]
        );
        assert!(model.reconciliation_confirmation.is_none());
        assert!(model.queued_follow_up.is_none());
        assert_eq!(model.selected_session().unwrap().session_id, session_id);

        let mut reconciling = snapshot(SessionLifecycle::ReconciliationRequired);
        reconciling.transcript.entries.push(transcript_entry(
            &SystemIdSource::default(),
            2,
            None,
            TranscriptKind::Failure,
            "unknown",
            Some(serde_json::json!({"status":"unknown","effect_id":"effect-current"})),
        ));
        let reconciling_id = reconciling.session_id;
        model.reconciliation_confirmation =
            Some((reconciling_id, EffectId::new("effect-current").unwrap()));
        assert!(reduce(&mut model, SessionUiInput::Snapshot(vec![reconciling])).is_empty());
        assert_eq!(
            model.reconciliation_confirmation,
            Some((reconciling_id, EffectId::new("effect-current").unwrap()))
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn reducer_key_matrix_keeps_every_mode_scoped_and_non_authoritative_keys_inert() {
        let now = Instant::now();
        let mut model = SessionUiModel {
            sessions: vec![snapshot(SessionLifecycle::Running)],
            connection: ConnectionState::Disconnected,
            ..SessionUiModel::default()
        };
        assert!(
            reduce_key_at(
                &mut model,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                now,
            )
            .is_empty()
        );
        assert_eq!(
            reduce_key_at(
                &mut model,
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
                now + Duration::from_secs(1),
            ),
            vec![SessionUiAction::RefreshSnapshots]
        );
        assert_eq!(
            reduce_key_at(
                &mut model,
                KeyEvent::new(KeyCode::F(10), KeyModifiers::NONE),
                now + Duration::from_secs(2),
            ),
            vec![SessionUiAction::Quit]
        );
        assert!(
            reduce_key_at(
                &mut model,
                KeyEvent::new_with_kind(
                    KeyCode::Char('x'),
                    KeyModifiers::NONE,
                    KeyEventKind::Release,
                ),
                now,
            )
            .is_empty()
        );

        model.connection = ConnectionState::Connected;
        model.reconciliation_confirmation = Some((
            model.sessions[0].session_id,
            EffectId::new("effect").unwrap(),
        ));
        assert!(
            reduce_key_at(
                &mut model,
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                now,
            )
            .is_empty()
        );
        assert!(model.reconciliation_confirmation.is_none());
        assert!(model.status.contains("cancelled"));
        model.reconciliation_confirmation = Some((
            model.sessions[0].session_id,
            EffectId::new("effect").unwrap(),
        ));
        assert!(
            reduce_key_at(
                &mut model,
                KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
                now,
            )
            .is_empty()
        );
        assert!(model.reconciliation_confirmation.is_none());

        let mut waiting = snapshot(SessionLifecycle::WaitingInput);
        waiting.pending = Some(SessionPendingRequest::Input {
            turn_id: TurnId::from_uuid(SystemIdSource::default().next_uuid_v7()),
            request_id: "input-matrix".into(),
            prompt: "value?".into(),
            expected_turn_revision: 2,
        });
        model.sessions = vec![waiting];
        model.input.clear();
        assert!(reduce(&mut model, SessionUiInput::Paste("pasted\nvalue".into())).is_empty());
        assert_eq!(model.input, "pasted\nvalue");
        model.input = "é".into();
        assert!(
            reduce_key_at(
                &mut model,
                KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
                now,
            )
            .is_empty()
        );
        assert!(model.input.is_empty());
        assert!(
            reduce_key_at(
                &mut model,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
                now,
            )
            .is_empty()
        );
        assert_eq!(model.input, "\n");
        assert!(
            reduce_key_at(
                &mut model,
                KeyEvent::new(KeyCode::Char('值'), KeyModifiers::NONE),
                now,
            )
            .is_empty()
        );
        assert_eq!(model.input, "\n值");
        assert!(
            reduce_key_at(
                &mut model,
                KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL),
                now,
            )
            .is_empty()
        );

        model.sessions.clear();
        for key in [
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
        ] {
            model.command_palette = true;
            let _ = reduce_palette_key(&mut model, key);
        }
        model.command_palette = true;
        model.command_index = BUILTINS
            .iter()
            .position(|item| item.id == BuiltinCommand::Quit)
            .expect("quit command");
        assert_eq!(
            reduce_palette_key(
                &mut model,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
            ),
            vec![SessionUiAction::Quit]
        );

        model.pending_submission = Some(PendingSubmission {
            submission_id: 1,
            prompt: "locked".into(),
            session_id: None,
            after_sequence: 0,
        });
        model.composer = "locked".into();
        assert!(
            reduce_composer_key(
                &mut model,
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)
            )
            .is_empty()
        );
        assert_eq!(model.composer, "lockedx");
        assert!(
            reduce_composer_key(
                &mut model,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)
            )
            .is_empty()
        );
        assert_eq!(model.composer, "lockedx\n");
        model.pending_submission = None;
        let _ = reduce_composer_key(
            &mut model,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        );
        assert_eq!(model.composer, "lockedx");
        let _ = reduce_composer_key(&mut model, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(model.focus, SessionFocus::Navigation);

        model.sessions = vec![snapshot(SessionLifecycle::Ready)];
        model.focus = SessionFocus::Navigation;
        for code in [
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::PageUp,
            KeyCode::PageDown,
            KeyCode::Home,
            KeyCode::Enter,
            KeyCode::Char(' '),
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Char('?'),
            KeyCode::Char('x'),
        ] {
            let _ = reduce_navigation_key(&mut model, KeyEvent::new(code, KeyModifiers::NONE));
        }
        let mut actionable = working_model();
        actionable.focus = SessionFocus::Navigation;
        actionable.expanded_actions.clear();
        let action_key = action_keys(actionable.selected_session())[0].clone();
        let _ = reduce_navigation_key(
            &mut actionable,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert!(actionable.expanded_actions.contains(&action_key));
        let _ = reduce_navigation_key(
            &mut actionable,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert!(!actionable.expanded_actions.contains(&action_key));
        let _ = reduce_navigation_key(
            &mut actionable,
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        );
        assert!(actionable.expanded_actions.contains(&action_key));
        let _ = reduce_navigation_key(
            &mut actionable,
            KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
        );
        assert!(!actionable.expanded_actions.contains(&action_key));
        assert_eq!(
            reduce_navigation_key(
                &mut model,
                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)
            ),
            vec![SessionUiAction::Quit]
        );
        let _ = reduce_navigation_key(
            &mut model,
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
        );
        assert_eq!(model.focus, SessionFocus::Composer);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn layout_state_and_text_helpers_are_total_at_zero_narrow_and_unicode_boundaries() {
        assert_eq!(SessionPermissionMode::Ask.label(), "Ask");
        assert_eq!(SessionPermissionMode::Ask.card_label(), "Ask mode");
        let startup = test_startup();
        let model = SessionUiModel::with_startup(startup.clone());
        assert_eq!(model.startup.as_ref(), Some(&startup));
        assert!(model.selected_session().is_none());
        assert!(model.authority_enabled());

        assert_eq!(app_rect(Rect::new(10, 2, 240, 5)), Rect::new(30, 2, 200, 5));
        assert_eq!(bounded_inset(0, 9), 0);
        assert_eq!(bounded_inset(5, 9), 2);
        for (width, tier) in [
            (110, ViewportTier::Wide),
            (78, ViewportTier::Medium),
            (20, ViewportTier::Narrow),
        ] {
            assert_eq!(ViewportTier::for_width(width), tier);
            assert!(tier.compact_inset() > 0);
            assert!(tier.idle_inset() > 0);
            assert!(tier.idle_composer_inset() > 0);
        }
        for (area, tier, expected) in [
            (
                Rect::new(0, 0, 120, 52),
                ViewportTier::Wide,
                IdleComposition::Expanded,
            ),
            (
                Rect::new(0, 0, 120, 20),
                ViewportTier::Wide,
                IdleComposition::Wide,
            ),
            (
                Rect::new(0, 0, 80, 20),
                ViewportTier::Medium,
                IdleComposition::Stacked,
            ),
            (
                Rect::new(0, 0, 20, 20),
                ViewportTier::Narrow,
                IdleComposition::Compact,
            ),
        ] {
            assert_eq!(IdleComposition::for_area(area, tier), expected);
            assert!(expected.header_height() > 0);
        }
        for state in [
            VisualState::Idle,
            VisualState::Active,
            VisualState::Permission,
            VisualState::Reconciliation,
            VisualState::Complete,
        ] {
            for area in [
                Rect::new(0, 0, 0, 0),
                Rect::new(0, 0, 20, 2),
                Rect::new(0, 0, 40, 8),
                Rect::new(0, 0, 120, 40),
            ] {
                let layout = viewport_layout(area, state, &model);
                assert_eq!(layout.app, area);
                assert_eq!(
                    layout.header.height + layout.transcript.height + layout.composer.height,
                    area.height
                );
                let divider_width = u16::from(layout.divider_x.is_some());
                assert_eq!(
                    layout.center.width + divider_width + layout.right_pane.width,
                    area.width
                );
            }
        }

        assert_eq!(wrap_text("", 0), vec![String::new()]);
        assert_eq!(wrap_text("a\tb", 4), vec!["a   ", "b"]);
        assert_eq!(clip_to_width("ignored", 0), "");
        assert_eq!(clip_to_width("a\tb", 4), "a   ");
        assert_eq!(clip_to_width("first\nsecond", 20), "first");
        assert_eq!(display_width("wide界"), 6);
        assert_eq!(display_width("reset\n界"), 2);
        assert_eq!(grapheme_width_at("\t", 1), 3);
        assert_eq!(wrapped_line_count("", 0), 1);
        assert_eq!(composer_text_layout("1234", 4).caret_row, 1);

        for (status, label) in [
            (SessionTurnStatus::Queued, "Queued"),
            (SessionTurnStatus::Running, "Running"),
            (SessionTurnStatus::Cancelling, "Cancelling"),
            (SessionTurnStatus::WaitingPermission, "Waiting permission"),
            (SessionTurnStatus::WaitingInput, "Waiting input"),
            (SessionTurnStatus::Interrupted, "Interrupted"),
            (SessionTurnStatus::Failed, "Failed"),
            (SessionTurnStatus::Completed, "Completed"),
        ] {
            assert_eq!(turn_status_label(status), label);
            let _ = turn_status_color(status);
        }
        for lifecycle in [
            SessionLifecycle::Ready,
            SessionLifecycle::Running,
            SessionLifecycle::WaitingPermission,
            SessionLifecycle::WaitingInput,
            SessionLifecycle::Interrupted,
            SessionLifecycle::Failed,
            SessionLifecycle::ReconciliationRequired,
        ] {
            assert!(!lifecycle_label(lifecycle).is_empty());
            let _ = lifecycle_color(lifecycle);
        }
        for state in [
            ActivityState::Recorded,
            ActivityState::Running,
            ActivityState::Waiting,
            ActivityState::Succeeded,
            ActivityState::Failed,
        ] {
            assert!(!activity_style(state).0.is_empty());
        }
        for connection in [
            ConnectionState::Connected,
            ConnectionState::Disconnected,
            ConnectionState::SnapshotRequired,
        ] {
            assert!(!connection_label(connection).is_empty());
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn permission_progress_visual_state_and_tiny_rendering_matrix_remains_secret_safe() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        for (name, input, operation, target) in [
            (
                "write_file",
                serde_json::json!({"path":"a.txt"}),
                "Write file",
                "a.txt",
            ),
            (
                "edit_file",
                serde_json::json!({"path":"b.txt"}),
                "Edit file",
                "b.txt",
            ),
            (
                "process",
                serde_json::json!({"cwd":"crates"}),
                "Run process",
                "crates",
            ),
            (
                "read_file",
                serde_json::json!({"path":"c.txt"}),
                "Read file",
                "c.txt",
            ),
            (
                "list_directory",
                serde_json::json!({"path":"src"}),
                "List directory",
                "src",
            ),
            (
                "search",
                serde_json::json!({"query":"needle"}),
                "Search workspace",
                "needle",
            ),
            (
                "custom_tool",
                serde_json::json!({}),
                "custom tool",
                "Not exposed by runtime",
            ),
        ] {
            let request_id = format!("request-{name}");
            let mut session = snapshot(SessionLifecycle::WaitingPermission);
            session.transcript.entries.push(transcript_entry(
                &ids,
                2,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "operation",
                Some(serde_json::json!({"descriptor":{
                    "effect_id":request_id,"name":name,"input":input
                }})),
            ));
            let presentation = permission_presentation(
                &session,
                &format!("request-{name}"),
                "scope\napi_key=live-secret-value",
            );
            assert_eq!(presentation.operation, operation);
            assert_eq!(presentation.target, target);
            assert!(!presentation.scope.contains("live-secret-value"));
            assert!(!presentation.scope.chars().any(char::is_control));
        }

        for progress in [
            SessionTransientProgress::ProviderAttempt { turn_id, number: 3 },
            SessionTransientProgress::AssistantDelta {
                turn_id,
                text: "answer".into(),
            },
            SessionTransientProgress::ToolProgress {
                turn_id,
                name: "read_file".into(),
                detail: "reading".into(),
            },
        ] {
            assert_eq!(progress_turn_id(&progress), turn_id);
            assert!(progress_text(&progress).starts_with('…'));
        }

        let mut idle = SessionUiModel::default();
        assert_eq!(visual_state(&idle), VisualState::Idle);
        idle.pending_submission = Some(PendingSubmission {
            submission_id: 1,
            prompt: "pending".into(),
            session_id: None,
            after_sequence: 0,
        });
        assert_eq!(visual_state(&idle), VisualState::Active);
        for (lifecycle, expected) in [
            (SessionLifecycle::Running, VisualState::Active),
            (SessionLifecycle::WaitingPermission, VisualState::Permission),
            (
                SessionLifecycle::ReconciliationRequired,
                VisualState::Reconciliation,
            ),
        ] {
            let model = SessionUiModel {
                sessions: vec![snapshot(lifecycle)],
                ..SessionUiModel::default()
            };
            assert_eq!(visual_state(&model), expected);
        }
        let mut complete = snapshot(SessionLifecycle::Ready);
        complete.transcript.entries.push(transcript_entry(
            &ids,
            2,
            Some(turn_id),
            TranscriptKind::Completion,
            "done",
            None,
        ));
        let complete_model = SessionUiModel {
            sessions: vec![complete],
            help: true,
            command_palette: true,
            ..SessionUiModel::default()
        };
        assert_eq!(visual_state(&complete_model), VisualState::Complete);
        for (width, height) in [(1, 1), (2, 2), (8, 3), (40, 8)] {
            let buffer = rendered_buffer(&complete_model, width, height);
            assert_eq!(buffer.area.width, width);
            assert_eq!(buffer.area.height, height);
        }
        let none =
            permission_presentation(&snapshot(SessionLifecycle::WaitingPermission), "none", "");
        assert_eq!(none.operation, "Repository operation");
        assert_eq!(none.target, "Not exposed by runtime");
        assert_eq!(none.scope, "[operation summary unavailable]");
    }

    #[test]
    fn standalone_transcript_rendering_distinguishes_roles_evidence_and_connection_state() {
        let lines_text = |lines: &[Line<'static>]| {
            lines.iter().fold(String::new(), |mut text, line| {
                for span in &line.spans {
                    text.push_str(span.content.as_ref());
                }
                text.push('\n');
                text
            })
        };

        let mut lines = Vec::new();
        render_message_lines(
            &mut lines,
            TranscriptKind::Completion,
            "completed response wraps",
            None,
            12,
        );
        let completion = lines_text(&lines);
        assert!(completion.contains("completed"));
        assert!(completion.contains("response"));

        lines.clear();
        for (kind, expected) in [
            (TranscriptKind::Permission, "! Permission · "),
            (TranscriptKind::Input, "? Input · "),
            (TranscriptKind::System, "· "),
            (TranscriptKind::ToolCall, "· "),
            (TranscriptKind::ToolResult, "· "),
        ] {
            render_message_lines(&mut lines, kind, "detail", None, 40);
            assert!(lines_text(&lines).contains(expected));
            lines.clear();
        }

        let empty_handoff = latte_core::Handoff {
            summary: "done".into(),
            files_changed: vec![],
            evidence: vec![],
        };
        render_completion_lines(&mut lines, "done", Some(&empty_handoff), 40);
        assert!(!lines_text(&lines).contains("VERIFIED"));
        lines.clear();
        let nonpassing_handoff = latte_core::Handoff {
            summary: "not yet verified".into(),
            files_changed: vec![],
            evidence: vec![
                latte_core::Evidence {
                    name: "cargo test".into(),
                    status: latte_core::VerificationStatus::Failed,
                    summary: String::new(),
                },
                latte_core::Evidence {
                    name: "cargo clippy".into(),
                    status: latte_core::VerificationStatus::NotRun,
                    summary: "blocked".into(),
                },
            ],
        };
        render_completion_lines(
            &mut lines,
            "not yet verified",
            Some(&nonpassing_handoff),
            40,
        );
        let evidence = lines_text(&lines);
        assert!(evidence.contains("× cargo test"));
        assert!(evidence.contains("· cargo clippy · blocked"));

        lines.clear();
        let turn_id = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        render_progress(
            &mut lines,
            &SessionTransientProgress::ProviderAttempt { turn_id, number: 2 },
            80,
        );
        assert!(lines_text(&lines).contains("provider attempt 2"));
        assert_eq!(surface_line("x", 4, TERMINAL, None).spans[0].content, " ");
        assert_eq!(wrap_text("abcdef", 3), ["abc", "def"]);

        let mut disconnected = idle_model();
        disconnected.connection = ConnectionState::Disconnected;
        assert!(
            rendered(&disconnected, 120, 40)
                .contains("actions disabled until the transcript can be refreshed")
        );
        let mut active = working_model();
        active.connection = ConnectionState::Disconnected;
        assert_eq!(
            composer_meta(&active, visual_state(&active)).1,
            "Ctrl+R refresh"
        );
        let mut reconciliation = reconciliation_model();
        reconciliation.reconciliation_confirmation = Some((
            reconciliation.sessions[0].session_id,
            EffectId::new("effect-authoritative-matrix").unwrap(),
        ));
        assert!(
            composer_meta(&reconciliation, VisualState::Reconciliation)
                .1
                .starts_with("Ctrl+A confirm failed")
        );
    }

    #[test]
    fn projection_boundaries_reject_malformed_reconciliation_and_keep_editors_scoped() {
        let ids = SystemIdSource::default();
        let malformed_effect = |payload| {
            let mut session = snapshot(SessionLifecycle::ReconciliationRequired);
            session.transcript.entries.push(transcript_entry(
                &ids,
                1,
                None,
                TranscriptKind::Failure,
                "unknown outcome",
                payload,
            ));
            reconciliation_effect_from_snapshot(&session)
        };
        assert!(malformed_effect(None).is_none());
        assert!(
            malformed_effect(Some(serde_json::json!({
                "status": "failed",
                "effect_id": "effect-1"
            })))
            .is_none()
        );
        assert!(malformed_effect(Some(serde_json::json!({"status": "unknown"}))).is_none());

        let mut permission = snapshot(SessionLifecycle::WaitingPermission);
        permission.transcript.entries.push(transcript_entry(
            &ids,
            2,
            None,
            TranscriptKind::ToolCall,
            "opaque operation",
            None,
        ));
        let presentation = permission_presentation(&permission, "missing", "safe scope");
        assert_eq!(presentation.operation, "Repository operation");
        assert_eq!(presentation.target, "Not exposed by runtime");

        let mut reconciliation = reconciliation_model();
        reconciliation.reconciliation_confirmation = Some((
            reconciliation.sessions[0].session_id,
            EffectId::new("effect-authoritative-matrix").unwrap(),
        ));
        assert!(rendered(&reconciliation, 120, 40).contains("Ctrl+A confirm failed"));

        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut waiting = snapshot(SessionLifecycle::WaitingInput);
        waiting.pending = Some(SessionPendingRequest::Input {
            turn_id,
            request_id: "input-prompt".into(),
            prompt: "enter the durable value".into(),
            expected_turn_revision: 2,
        });
        let input_model = SessionUiModel {
            startup: Some(test_startup()),
            sessions: vec![waiting],
            ..Default::default()
        };
        assert!(rendered(&input_model, 120, 40).contains("enter the durable value"));

        let active = SessionUiModel {
            startup: Some(test_startup()),
            sessions: vec![snapshot(SessionLifecycle::Running)],
            composer: "scoped follow-up draft".into(),
            ..Default::default()
        };
        assert!(rendered(&active, 120, 40).contains("scoped follow-up draft"));
        assert_eq!(wrap_text("ab界", 3), ["ab", "界"]);

        let mut submitting = SessionUiModel {
            pending_submission: Some(PendingSubmission {
                submission_id: 9,
                prompt: "pending".into(),
                session_id: None,
                after_sequence: 0,
            }),
            ..Default::default()
        };
        assert!(
            reduce(
                &mut submitting,
                SessionUiInput::SubmissionCompleted { submission_id: 9 }
            )
            .is_empty()
        );
        assert_eq!(
            submitting.status,
            "Submission accepted; synchronizing transcript"
        );
    }

    fn permission_model() -> SessionUiModel {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::WaitingPermission);
        session.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: "permission-matrix".into(),
            description: "Edit src/lib.rs".into(),
            expected_turn_revision: 2,
        });
        session.transcript.entries.push(transcript_entry(
            &ids,
            2,
            Some(turn_id),
            TranscriptKind::ToolCall,
            "Edit src/lib.rs",
            Some(serde_json::json!({
                "descriptor": {
                    "effect_id": "permission-matrix",
                    "tool_call_id": "permission-call",
                    "name": "edit_file",
                    "input": {"path": "src/lib.rs"}
                }
            })),
        ));
        SessionUiModel {
            startup: Some(test_startup()),
            sessions: vec![session],
            ..Default::default()
        }
    }

    fn reconciliation_model() -> SessionUiModel {
        let ids = SystemIdSource::default();
        let mut session = snapshot(SessionLifecycle::ReconciliationRequired);
        session.transcript.entries.push(transcript_entry(
            &ids,
            1,
            None,
            TranscriptKind::Failure,
            "effect outcome unknown",
            Some(serde_json::json!({
                "effect_id": "effect-authoritative-matrix",
                "status": "unknown"
            })),
        ));
        SessionUiModel {
            startup: Some(test_startup()),
            sessions: vec![session],
            ..Default::default()
        }
    }

    fn complete_model() -> SessionUiModel {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::Ready);
        session.latest_turn_id = Some(turn_id);
        session.turns.push(latte_core::SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            status: SessionTurnStatus::Completed,
            turn_revision: 2,
            completed_at_ms: Some(2),
            failure_code: None,
        });
        session.transcript.entries.push(transcript_entry(
            &ids,
            1,
            Some(turn_id),
            TranscriptKind::Completion,
            "The requested repository change is complete.",
            Some(serde_json::json!({
                "handoff": {
                    "summary": "The requested repository change is complete.",
                    "files_changed": ["crates/latte-tui/src/session.rs"],
                    "evidence": [{
                        "name": "cargo test -p latte-tui",
                        "status": "passed",
                        "summary": "all focused tests passed"
                    }]
                }
            })),
        ));
        SessionUiModel {
            startup: Some(test_startup()),
            sessions: vec![session],
            ..Default::default()
        }
    }

    fn lifecycle_model(lifecycle: SessionLifecycle) -> SessionUiModel {
        SessionUiModel {
            sessions: vec![snapshot(lifecycle)],
            ..Default::default()
        }
    }

    fn run_status_model(status: SessionTurnStatus) -> SessionUiModel {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::Running);
        session.turns.push(latte_core::SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            status,
            turn_revision: 2,
            completed_at_ms: (status == SessionTurnStatus::Completed).then_some(2),
            failure_code: None,
        });
        session.transcript.entries.push(transcript_entry(
            &ids,
            1,
            Some(turn_id),
            TranscriptKind::ToolCall,
            "Inspect the repository",
            Some(serde_json::json!({
                "descriptor": {"tool_call_id": "run-status-call", "name": "Inspect"}
            })),
        ));
        SessionUiModel {
            sessions: vec![session],
            ..Default::default()
        }
    }

    fn activity_model(state: ActivityState) -> SessionUiModel {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let lifecycle = if state == ActivityState::Waiting {
            SessionLifecycle::WaitingPermission
        } else {
            SessionLifecycle::Running
        };
        let mut session = snapshot(lifecycle);
        session.active_turn_id = (state != ActivityState::Recorded).then_some(turn_id);
        session.turns.push(latte_core::SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            status: if state == ActivityState::Waiting {
                SessionTurnStatus::WaitingPermission
            } else {
                SessionTurnStatus::Running
            },
            turn_revision: 2,
            completed_at_ms: None,
            failure_code: None,
        });
        session.transcript.entries.push(transcript_entry(
            &ids,
            1,
            Some(turn_id),
            TranscriptKind::ToolCall,
            "Inspect the repository",
            Some(serde_json::json!({
                "descriptor": {"tool_call_id": "activity-call", "name": "Inspect"}
            })),
        ));
        if matches!(state, ActivityState::Succeeded | ActivityState::Failed) {
            session.transcript.entries.push(transcript_entry(
                &ids,
                2,
                Some(turn_id),
                TranscriptKind::ToolResult,
                if state == ActivityState::Failed {
                    "Inspection failed"
                } else {
                    "Inspection complete"
                },
                Some(if state == ActivityState::Failed {
                    serde_json::json!({"tool_call_id": "activity-call", "error": "redacted"})
                } else {
                    serde_json::json!({"tool_call_id": "activity-call"})
                }),
            ));
        }
        SessionUiModel {
            sessions: vec![session],
            ..Default::default()
        }
    }

    fn idle_model() -> SessionUiModel {
        SessionUiModel::with_startup(test_startup())
    }

    fn test_startup() -> SessionStartupPresentation {
        SessionStartupPresentation {
            default_provider: "runtime-provider".into(),
            default_model: "runtime-model".into(),
            model_catalog: vec![
                SessionModelOption {
                    provider_name: "runtime-provider".into(),
                    model: "runtime-model".into(),
                    name: Some("Runtime Stable".into()),
                    is_default: true,
                },
                SessionModelOption {
                    provider_name: "runtime-provider".into(),
                    model: "runtime-model-fast".into(),
                    name: Some("Runtime Fast".into()),
                    is_default: false,
                },
                SessionModelOption {
                    provider_name: "other-provider".into(),
                    model: "other-model".into(),
                    name: None,
                    is_default: true,
                },
            ],
            workspace_display: "~/projects/latte-code".into(),
            permission_mode: SessionPermissionMode::Ask,
        }
    }

    #[test]
    fn missing_provider_keeps_tui_usable_and_prompt_local_until_configured() {
        let startup = SessionStartupPresentation {
            default_provider: String::new(),
            default_model: String::new(),
            model_catalog: Vec::new(),
            workspace_display: "~/projects/latte-code".into(),
            permission_mode: SessionPermissionMode::Ask,
        };
        let mut model = SessionUiModel::with_startup(startup);

        assert!(model.pending_model_selection.is_none());
        assert_eq!(model.status, PROVIDER_SETUP_GUIDANCE);
        assert!(rendered(&model, 100, 32).contains(MODEL_NOT_CONFIGURED));

        model.composer = "keep this prompt".into();
        assert!(submit_composer(&mut model).is_empty());
        assert_eq!(model.composer, "keep this prompt");
        assert!(model.pending_submission.is_none());
        assert_eq!(model.status, PROVIDER_SETUP_GUIDANCE);

        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::SHIFT)).is_empty());
        assert!(reduce(&mut model, key(KeyCode::Char('x'), KeyModifiers::NONE)).is_empty());
        assert_eq!(model.composer, "keep this prompt\nx");

        open_model_picker(&mut model);
        assert!(model.model_picker.is_none());
        assert_eq!(model.status, PROVIDER_SETUP_GUIDANCE);
    }

    fn working_model() -> SessionUiModel {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::Running);
        session.active_turn_id = Some(turn_id);
        session.latest_turn_id = Some(turn_id);
        session.turns.push(latte_core::SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            status: SessionTurnStatus::Running,
            turn_revision: 2,
            completed_at_ms: None,
            failure_code: None,
        });
        session.transcript.entries = vec![
            transcript_entry(
                &ids,
                1,
                Some(turn_id),
                TranscriptKind::User,
                "Fix the composer input path.",
                None,
            ),
            transcript_entry(
                &ids,
                2,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "Search reducer input handling",
                Some(serde_json::json!({
                    "descriptor": {
                        "tool_call_id": "call-search",
                        "name": "Search",
                        "input": {"query": "reduce_key"}
                    }
                })),
            ),
            transcript_entry(
                &ids,
                3,
                Some(turn_id),
                TranscriptKind::ToolResult,
                "Located the reducer.",
                Some(serde_json::json!({"tool_call_id": "call-search"})),
            ),
        ];
        let action_key = action_keys(Some(&session))[0].clone();
        SessionUiModel {
            startup: Some(test_startup()),
            sessions: vec![session],
            expanded_actions: BTreeSet::from([action_key]),
            ..Default::default()
        }
    }

    fn transcript_entry(
        ids: &SystemIdSource,
        sequence: u64,
        turn_id: Option<TurnId>,
        kind: TranscriptKind,
        text: &str,
        payload: Option<serde_json::Value>,
    ) -> TranscriptEntry {
        TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
            sequence,
            turn_id,
            kind,
            text: text.into(),
            payload,
            source_key: format!("entry-{sequence}"),
            created_at_ms: sequence,
        }
    }

    fn rendered(model: &SessionUiModel, width: u16, height: u16) -> String {
        buffer_text(&rendered_buffer(model, width, height))
    }

    fn rendered_buffer(model: &SessionUiModel, width: u16, height: u16) -> Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(frame, model)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn buffer_text(buffer: &Buffer) -> String {
        buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect()
    }

    fn usage(used_bytes: usize, budget: usize, discarded: usize, due: bool) -> ContextUsage {
        ContextUsage {
            request_budget_bytes: budget,
            used_bytes,
            remaining_bytes: budget.saturating_sub(used_bytes),
            context_cap_bytes: 65_536,
            estimated_used_tokens: used_bytes / 4,
            estimated_budget_tokens: budget / 4,
            estimated_remaining_tokens: budget.saturating_sub(used_bytes) / 4,
            discarded_segments: discarded,
            compaction_strategy: CompactionStrategy::SummarizeOnDiscard,
            trigger_ratio: if due { 1 } else { 90 },
            proactive_compaction_due: due,
        }
    }

    #[test]
    fn context_meter_renders_fill_percent_and_hints_for_the_open_session() {
        let session = snapshot(SessionLifecycle::Ready);
        let mut model = SessionUiModel {
            sessions: vec![session.clone()],
            size: (100, 24),
            ..Default::default()
        };
        reduce(
            &mut model,
            SessionUiInput::SessionOpened(Box::new(session.clone())),
        );
        // No fetch yet: the meter is absent, never fabricated.
        assert!(!rendered(&model, 100, 24).contains("Context"));

        reduce(
            &mut model,
            SessionUiInput::ContextUsage {
                session_id: session.session_id,
                usage: Box::new(usage(5_600, 10_000, 0, false)),
            },
        );
        let screen = rendered(&model, 100, 24);
        assert!(screen.contains("Context 56%"), "screen: {screen}");
        assert!(screen.contains("~1400/2500 tokens"));
        assert!(!screen.contains("compaction due"));
        assert!(!screen.contains("omitted"));

        // Due + discarded state surfaces both hints.
        reduce(
            &mut model,
            SessionUiInput::ContextUsage {
                session_id: session.session_id,
                usage: Box::new(usage(9_900, 10_000, 2, true)),
            },
        );
        let screen = rendered(&model, 100, 24);
        assert!(screen.contains("Context 99%"));
        assert!(screen.contains("compaction due"));
        assert!(screen.contains("2 older segment(s) omitted"));
    }

    #[test]
    fn context_meter_ignores_a_projection_owned_by_another_session() {
        let open = snapshot(SessionLifecycle::Ready);
        let mut model = SessionUiModel {
            sessions: vec![open.clone()],
            size: (100, 24),
            ..Default::default()
        };
        reduce(
            &mut model,
            SessionUiInput::SessionOpened(Box::new(open.clone())),
        );
        // A late fetch for a since-deselected (different) session must not
        // paint its meter over the current one.
        let other = snapshot(SessionLifecycle::Ready);
        reduce(
            &mut model,
            SessionUiInput::ContextUsage {
                session_id: other.session_id,
                usage: Box::new(usage(9_000, 10_000, 0, true)),
            },
        );
        assert!(!rendered(&model, 100, 24).contains("Context"));
    }

    #[test]
    fn context_meter_hidden_when_header_has_no_second_line() {
        let session = snapshot(SessionLifecycle::Ready);
        let mut model = SessionUiModel {
            sessions: vec![session.clone()],
            size: (30, 24),
            ..Default::default()
        };
        reduce(
            &mut model,
            SessionUiInput::SessionOpened(Box::new(session.clone())),
        );
        reduce(
            &mut model,
            SessionUiInput::ContextUsage {
                session_id: session.session_id,
                usage: Box::new(usage(5_000, 10_000, 0, false)),
            },
        );
        // Narrow tier uses a two-row header (status + rule); the meter needs
        // a free middle row.
        assert!(!rendered(&model, 30, 24).contains("Context"));
    }

    fn assert_mark_cell(buffer: &Buffer, x: u16, y: u16, symbol: &str) {
        assert_eq!(buffer[(x, y)].symbol(), symbol, "symbol at ({x},{y})");
        assert_eq!(buffer[(x, y)].fg, LATTE, "foreground at ({x},{y})");
    }

    fn find_symbol(buffer: &Buffer, symbol: &str) -> Option<(u16, u16)> {
        find_symbol_from_row(buffer, symbol, buffer.area.y)
    }

    fn find_symbol_from_row(buffer: &Buffer, symbol: &str, start_y: u16) -> Option<(u16, u16)> {
        for y in start_y..buffer.area.bottom() {
            for x in buffer.area.x..buffer.area.right() {
                if buffer[(x, y)].symbol() == symbol {
                    return Some((x, y));
                }
            }
        }
        None
    }

    fn find_text_row(buffer: &Buffer, text: &str) -> Option<(u16, u16)> {
        for y in buffer.area.y..buffer.area.bottom() {
            let row = (buffer.area.x..buffer.area.right())
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>();
            if let Some(byte_index) = row.find(text) {
                let x = u16::try_from(row[..byte_index].graphemes(true).count())
                    .unwrap_or_default()
                    + buffer.area.x;
                return Some((x, y));
            }
        }
        None
    }

    #[test]
    fn exact_session_and_search_cover_default_projection_filters() {
        let ready = snapshot(SessionLifecycle::Ready);
        let mut projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![ready.clone()], vec![ready.clone()]]),
            poll: SessionProjectionPoll::Empty,
        };
        assert!(
            projection
                .exact_session("no-such-session")
                .unwrap()
                .is_none()
        );
        let id = ready.session_id.to_string();
        let found = projection.search_session_catalog(&id).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].session_id, ready.session_id);
    }

    #[test]
    fn frame_rendered_without_a_permission_request_leaves_no_rendered_request() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::WaitingInput);
        session.pending = Some(SessionPendingRequest::Input {
            turn_id,
            request_id: "request-1".into(),
            prompt: "answer".into(),
            expected_turn_revision: 1,
        });
        let mut model = SessionUiModel {
            sessions: vec![session],
            ..Default::default()
        };
        reduce(&mut model, SessionUiInput::FrameRendered);
        assert!(model.rendered_permission_request.is_none());
    }

    #[test]
    fn session_catalog_ready_with_partial_matches_offers_a_picker() {
        let summary = session_summary(&snapshot(SessionLifecycle::Ready), "my title", "ws");
        let mut model = SessionUiModel::default();
        let actions = reduce(
            &mut model,
            SessionUiInput::SessionCatalogReady {
                sessions: vec![summary],
                query: Some("no-match".into()),
            },
        );
        assert!(actions.is_empty());
        assert!(model.session_picker);
        assert!(model.status.contains("sessions match"));
    }

    #[test]
    fn session_opened_tracks_reconciliation_effects() {
        let ids = SystemIdSource::default();
        let mut session = snapshot(SessionLifecycle::ReconciliationRequired);
        session.transcript.entries.push(transcript_entry(
            &ids,
            2,
            None,
            TranscriptKind::Failure,
            "unknown outcome",
            Some(serde_json::json!({
                "status": "unknown",
                "effect_id": "effect-1"
            })),
        ));
        let mut model = SessionUiModel::default();
        reduce(
            &mut model,
            SessionUiInput::SessionOpened(Box::new(session.clone())),
        );
        assert_eq!(
            model.reconciliation_hint,
            Some((session.session_id, EffectId::new("effect-1").unwrap()))
        );
    }

    #[test]
    fn stale_submission_and_switch_feedback_is_ignored() {
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let mut model = SessionUiModel::default();
        reduce(
            &mut model,
            SessionUiInput::ModelSwitchCompleted { switch_id: 99 },
        );
        assert!(model.pending_model_switch.is_none());
        reduce(
            &mut model,
            SessionUiInput::SubmissionAssigned {
                submission_id: 99,
                session_id,
            },
        );
        assert!(model.pending_submission.is_none());
        reduce(
            &mut model,
            SessionUiInput::SubmissionCompleted { submission_id: 99 },
        );
        assert!(model.pending_submission.is_none());
        reduce(
            &mut model,
            SessionUiInput::InputSubmissionError { submission_id: 99 },
        );
        assert!(model.pending_input_submission.is_none());
        reduce(
            &mut model,
            SessionUiInput::InputSubmissionCompleted { submission_id: 99 },
        );
        assert!(model.pending_input_submission.is_none());
    }

    #[test]
    fn ctrl_c_cancels_active_work_when_authority_is_connected() {
        let mut model = SessionUiModel {
            sessions: vec![running_snapshot()],
            connection: ConnectionState::Connected,
            ..Default::default()
        };
        let actions = reduce(&mut model, key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(
            actions,
            vec![SessionUiAction::Cancel {
                session_id: model.sessions[0].session_id
            }]
        );
    }

    #[test]
    fn slash_popup_accepts_ctrl_enter_as_a_submit() {
        let mut model = SessionUiModel {
            connection: ConnectionState::Connected,
            composer: "/help".into(),
            ..Default::default()
        };
        let actions = reduce(&mut model, key(KeyCode::Enter, KeyModifiers::CONTROL));
        assert!(actions.is_empty());
        assert!(model.help);
    }

    #[test]
    fn model_picker_ignores_control_characters() {
        let mut model = SessionUiModel::with_startup(test_startup());
        open_model_picker(&mut model);
        assert!(model.model_picker.is_some());
        reduce(&mut model, key(KeyCode::Char('\u{1}'), KeyModifiers::NONE));
        assert_eq!(model.model_picker.as_ref().unwrap().query, "");
    }

    #[test]
    fn session_commands_without_an_open_session_explain_the_requirement() {
        let mut model = SessionUiModel::default();
        let actions = dispatch_builtin(&mut model, BuiltinCommand::Rename, "new title".into());
        assert!(actions.is_empty());
        assert_eq!(model.status, "This command requires an open saved session");
        let actions = dispatch_builtin(&mut model, BuiltinCommand::Fork, String::new());
        assert!(actions.is_empty());
        assert_eq!(model.status, "This command requires an open saved session");
    }

    #[test]
    fn paste_in_navigation_focus_does_not_edit_the_composer() {
        let mut model = SessionUiModel {
            focus: SessionFocus::Navigation,
            ..Default::default()
        };
        reduce(&mut model, SessionUiInput::Paste("text".into()));
        assert!(model.composer.is_empty());
    }

    #[test]
    fn progress_buffer_caps_at_sixty_four_entries() {
        let mut model = SessionUiModel {
            connection: ConnectionState::Connected,
            ..Default::default()
        };
        let ids = SystemIdSource::default();
        for _ in 0..64 {
            let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
            record_progress(
                &mut model,
                SessionTransientProgress::ProviderAttempt { turn_id, number: 1 },
            );
        }
        assert_eq!(model.progress.len(), 64);
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        record_progress(
            &mut model,
            SessionTransientProgress::AssistantDelta {
                turn_id,
                text: "overflow".into(),
            },
        );
        record_progress(
            &mut model,
            SessionTransientProgress::ProviderAttempt { turn_id, number: 2 },
        );
        record_progress(
            &mut model,
            SessionTransientProgress::ToolProgress {
                turn_id,
                name: "tool".into(),
                detail: "complete".into(),
            },
        );
        assert_eq!(model.progress.len(), 64);
    }

    #[test]
    fn paste_strips_ansi_escape_sequences() {
        let mut model = SessionUiModel::default();
        reduce(
            &mut model,
            SessionUiInput::Paste("\u{1b}[31mred\u{1b}x".into()),
        );
        // The CSI sequence is consumed entirely; a lone ESC is skipped while
        // the following character is kept.
        assert_eq!(model.composer, "redx");
        let mut model = SessionUiModel::default();
        reduce(
            &mut model,
            SessionUiInput::Paste("\u{1b}[31mred\u{1b}[0m".into()),
        );
        assert_eq!(model.composer, "red");
    }

    #[test]
    fn slash_candidate_is_blocked_while_session_switch_is_unavailable() {
        let mut model = SessionUiModel {
            sessions: vec![running_snapshot()],
            ..Default::default()
        };
        model.composer = "/new".into();
        let actions = submit_composer(&mut model);
        assert!(actions.is_empty());
        assert_eq!(
            model.status,
            "Session switching is disabled while work or a request is active"
        );
    }

    #[test]
    fn stranded_follow_up_is_restored_after_snapshot() {
        let _ids = SystemIdSource::default();
        let mut session = snapshot(SessionLifecycle::Running);
        session.active_turn_id = None;
        let mut model = SessionUiModel {
            sessions: Vec::new(),
            active_session: Some(ActiveSession::Existing(session.session_id)),
            pending_submission: Some(PendingSubmission {
                submission_id: 1,
                prompt: "queued prompt".into(),
                session_id: Some(session.session_id),
                after_sequence: 0,
            }),
            queued_follow_up: Some("follow".into()),
            ..Default::default()
        };
        reduce(&mut model, SessionUiInput::Snapshot(vec![session]));
        assert!(model.pending_submission.is_none());
        assert_eq!(model.composer, "queued prompt");
        assert!(model.status.contains("Queued follow-up was not submitted"));
    }

    #[test]
    fn snapshot_with_pending_input_submission_skips_input_target_sync() {
        let ids = SystemIdSource::default();
        let mut model = SessionUiModel {
            pending_input_submission: Some(PendingInputSubmission {
                submission_id: 1,
                session_id: SessionId::from_uuid(ids.next_uuid_v7()),
                turn_id: TurnId::from_uuid(ids.next_uuid_v7()),
                request_id: "request-1".into(),
                value: "answer".into(),
                after_sequence: 0,
            }),
            ..Default::default()
        };
        reduce(&mut model, SessionUiInput::Snapshot(vec![]));
        assert!(model.pending_input_submission.is_some());
    }

    #[test]
    fn backspace_on_empty_composer_is_a_noop() {
        let mut model = SessionUiModel::default();
        let actions = reduce(&mut model, key(KeyCode::Backspace, KeyModifiers::NONE));
        assert!(actions.is_empty());
        assert!(model.composer.is_empty());
    }

    #[test]
    fn projection_falls_back_for_tool_names_and_skips_empty_text() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::Ready);
        session.active_turn_id = Some(turn_id);
        session.transcript.entries = vec![
            transcript_entry(
                &ids,
                1,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "named",
                Some(serde_json::json!({"name": "custom_tool"})),
            ),
            transcript_entry(
                &ids,
                2,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "anonymous",
                None,
            ),
            transcript_entry(&ids, 3, Some(turn_id), TranscriptKind::User, "", None),
        ];
        let groups = project_transcript(&session);
        assert_eq!(groups.len(), 1);
        let items = &groups[0].items;
        assert_eq!(items.len(), 2);
        let PresentationItem::Action { name, state, .. } = &items[0] else {
            panic!("expected action item");
        };
        assert_eq!(name, "custom_tool");
        assert_eq!(*state, ActivityState::Recorded);
        let PresentationItem::Action { name, .. } = &items[1] else {
            panic!("expected action item");
        };
        assert_eq!(name, "Tool action");
    }

    #[test]
    fn payload_string_rejects_missing_payload_and_non_string_values() {
        let ids = SystemIdSource::default();
        let entry = transcript_entry(&ids, 1, None, TranscriptKind::User, "x", None);
        assert!(payload_string(&entry, &["name"]).is_none());
        let entry = transcript_entry(
            &ids,
            2,
            None,
            TranscriptKind::User,
            "x",
            Some(serde_json::json!({"name": 42})),
        );
        assert!(payload_string(&entry, &["name"]).is_none());
    }

    #[test]
    fn tool_metadata_skips_empty_values() {
        let ids = SystemIdSource::default();
        let entry = transcript_entry(
            &ids,
            1,
            None,
            TranscriptKind::ToolCall,
            "tool",
            Some(serde_json::json!({
                "descriptor": {
                    "input": {
                        "path": "",
                        "argv": ["", 42]
                    }
                }
            })),
        );
        assert!(tool_metadata(&entry).is_empty());
    }

    #[test]
    fn presentation_text_filters_control_characters() {
        assert_eq!(presentation_text("a\u{1}b", 10), "ab");
    }

    #[test]
    fn render_is_total_at_zero_and_tiny_geometries() {
        // Zero-area frame returns before touching the layout.
        let _ = rendered_buffer(&SessionUiModel::default(), 0, 0);

        // Active state without a selected session renders a one-row header.
        let active_no_session = SessionUiModel {
            pending_submission: Some(PendingSubmission {
                submission_id: 1,
                prompt: "prompt".into(),
                session_id: None,
                after_sequence: 0,
            }),
            ..Default::default()
        };
        let _ = rendered_buffer(&active_no_session, 20, 3);

        // Idle constrained header with an unconfigured provider.
        let unconfigured = SessionStartupPresentation {
            default_provider: String::new(),
            default_model: String::new(),
            model_catalog: Vec::new(),
            workspace_display: "~/projects/latte-code".into(),
            permission_mode: SessionPermissionMode::Ask,
        };
        let _ = rendered_buffer(&SessionUiModel::with_startup(unconfigured), 20, 5);

        // Idle constrained header with a model but no provider draft.
        let model_only = SessionStartupPresentation {
            default_provider: String::new(),
            default_model: "runtime-model".into(),
            model_catalog: Vec::new(),
            workspace_display: "~/projects/latte-code".into(),
            permission_mode: SessionPermissionMode::Ask,
        };
        let _ = rendered_buffer(&SessionUiModel::with_startup(model_only.clone()), 20, 5);
        let _ = rendered_buffer(&SessionUiModel::with_startup(model_only), 20, 6);

        // Idle constrained header without startup metadata.
        let _ = rendered_buffer(&SessionUiModel::default(), 20, 5);

        // Idle layout with a zero-height transcript band.
        let _ = rendered_buffer(&SessionUiModel::with_startup(test_startup()), 20, 2);

        // Wide graphemes at one-column transcript width stay within the
        // wrapping contract (app width 5 minus two-column insets leaves 1).
        // Assistant text is wrapped (not clipped like user cards), so the
        // wide grapheme reaches the line-height state machine.
        let ids = SystemIdSource::default();
        let mut session = snapshot(SessionLifecycle::Ready);
        session.transcript.entries = vec![transcript_entry(
            &ids,
            1,
            None,
            TranscriptKind::Assistant,
            "界",
            None,
        )];
        let wide = SessionUiModel {
            sessions: vec![session],
            ..Default::default()
        };
        let _ = rendered_buffer(&wide, 5, 10);
        // Zero-width transcript band returns early from the line counter.
        let _ = rendered_buffer(&wide, 1, 10);
    }

    #[test]
    fn permission_presentation_falls_back_without_a_tool_descriptor() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::WaitingPermission);
        session.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: "effect-1".into(),
            description: "do thing".into(),
            expected_turn_revision: 1,
        });
        session.transcript.entries.push(transcript_entry(
            &ids,
            2,
            Some(turn_id),
            TranscriptKind::ToolCall,
            "tool",
            None,
        ));
        let presentation = permission_presentation(&session, "effect-1", "do thing");
        assert_eq!(presentation.operation, "Repository operation");
    }

    #[test]
    fn adapter_maps_projection_failures_to_typed_action_errors() {
        let mut sink = |_| Ok(());

        // Exact session lookup fails.
        let mut projection = ScriptedProjection {
            snapshots: VecDeque::new(),
            poll: SessionProjectionPoll::Empty,
        };
        let mut model = SessionUiModel::default();
        let result = apply_session_actions(
            &mut projection,
            &mut model,
            &mut sink,
            vec![SessionUiAction::ShowSessions {
                query: Some("q".into()),
            }],
        );
        assert!(matches!(result, Err(TuiError::Action(_))));

        // Exact lookup misses, then the catalog lookup fails.
        let ready = snapshot(SessionLifecycle::Ready);
        let mut projection = ScriptedProjection {
            snapshots: VecDeque::from([vec![ready]]),
            poll: SessionProjectionPoll::Empty,
        };
        let result = apply_session_actions(
            &mut projection,
            &mut model,
            &mut sink,
            vec![SessionUiAction::ShowSessions {
                query: Some("q".into()),
            }],
        );
        assert!(matches!(result, Err(TuiError::Action(_))));

        // Unfiltered catalog lookup fails.
        let mut projection = ScriptedProjection {
            snapshots: VecDeque::new(),
            poll: SessionProjectionPoll::Empty,
        };
        let result = apply_session_actions(
            &mut projection,
            &mut model,
            &mut sink,
            vec![SessionUiAction::ShowSessions { query: None }],
        );
        assert!(matches!(result, Err(TuiError::Action(_))));

        // Search catalog lookup fails.
        let mut projection = ScriptedProjection {
            snapshots: VecDeque::new(),
            poll: SessionProjectionPoll::Empty,
        };
        let result = apply_session_actions(
            &mut projection,
            &mut model,
            &mut sink,
            vec![SessionUiAction::SearchSessions { query: "q".into() }],
        );
        assert!(matches!(result, Err(TuiError::Action(_))));

        // Refresh of an active session fails.
        let ready = snapshot(SessionLifecycle::Ready);
        let mut model = SessionUiModel {
            sessions: vec![ready.clone()],
            active_session: Some(ActiveSession::Existing(ready.session_id)),
            ..Default::default()
        };
        let mut projection = ScriptedProjection {
            snapshots: VecDeque::new(),
            poll: SessionProjectionPoll::Empty,
        };
        let result = apply_session_actions(
            &mut projection,
            &mut model,
            &mut sink,
            vec![SessionUiAction::RefreshSnapshots],
        );
        assert!(matches!(result, Err(TuiError::Action(_))));

        // Refresh of a fresh draft without pending work fails.
        let mut model = SessionUiModel {
            active_session: Some(ActiveSession::SessionDraft),
            ..Default::default()
        };
        let mut projection = ScriptedProjection {
            snapshots: VecDeque::new(),
            poll: SessionProjectionPoll::Empty,
        };
        let result = apply_session_actions(
            &mut projection,
            &mut model,
            &mut sink,
            vec![SessionUiAction::RefreshSnapshots],
        );
        assert!(matches!(result, Err(TuiError::Action(_))));
    }

    #[test]
    fn buffer_search_helpers_report_missing_matches() {
        let buffer = rendered_buffer(&SessionUiModel::default(), 20, 20);
        assert!(find_symbol(&buffer, "⟡").is_none());
        assert!(find_symbol_from_row(&buffer, "⟡", 0).is_none());
        assert!(find_text_row(&buffer, "definitely-not-rendered").is_none());
    }

    #[test]
    fn ctrl_c_without_active_work_does_not_cancel() {
        let ready = snapshot(SessionLifecycle::Ready);
        let mut model = SessionUiModel {
            sessions: vec![ready],
            connection: ConnectionState::Connected,
            ..Default::default()
        };
        let actions = reduce(&mut model, key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(actions.is_empty());
    }

    #[test]
    fn slash_help_is_not_blocked_by_session_switch_guard() {
        let mut model = SessionUiModel {
            sessions: vec![running_snapshot()],
            ..Default::default()
        };
        model.composer = "/help".into();
        let actions = submit_composer(&mut model);
        assert!(actions.is_empty());
        assert!(model.help);
    }

    #[test]
    fn frame_rendered_tracks_permission_requests_and_handles_missing_pending() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let request_id = "request-1".to_owned();

        // Permission pending is recorded.
        let mut permission_session = snapshot(SessionLifecycle::WaitingPermission);
        permission_session.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: request_id.clone(),
            description: "do thing".into(),
            expected_turn_revision: 1,
        });
        let mut model = SessionUiModel {
            sessions: vec![permission_session],
            ..Default::default()
        };
        reduce(&mut model, SessionUiInput::FrameRendered);
        assert_eq!(
            model.rendered_permission_request,
            Some((model.sessions[0].session_id, request_id))
        );

        // Missing pending leaves no recorded request.
        let mut model = SessionUiModel {
            sessions: vec![snapshot(SessionLifecycle::Ready)],
            ..Default::default()
        };
        reduce(&mut model, SessionUiInput::FrameRendered);
        assert!(model.rendered_permission_request.is_none());
    }

    #[test]
    fn multiple_actions_branch_with_tee_and_ell() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::Ready);
        session.transcript.entries = vec![
            transcript_entry(
                &ids,
                1,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "first",
                Some(serde_json::json!({"name": "first_tool"})),
            ),
            transcript_entry(
                &ids,
                2,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "second",
                Some(serde_json::json!({"name": "second_tool"})),
            ),
        ];
        let model = SessionUiModel {
            sessions: vec![session],
            focus: SessionFocus::Navigation,
            ..Default::default()
        };
        let screen = rendered(&model, 100, 30);
        assert!(screen.contains("first_tool"));
        assert!(screen.contains("second_tool"));
        assert!(!screen.contains("├─"));
        assert!(!screen.contains("└─"));
    }

    #[test]
    fn expanded_failed_result_renders_in_red() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::Ready);
        session.transcript.entries = vec![
            transcript_entry(
                &ids,
                1,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "call",
                Some(serde_json::json!({
                    "descriptor": { "tool_call_id": "call-1", "name": "write_file" }
                })),
            ),
            transcript_entry(
                &ids,
                2,
                Some(turn_id),
                TranscriptKind::ToolResult,
                "it failed",
                Some(serde_json::json!({"tool_call_id": "call-1", "error": "denied"})),
            ),
        ];
        let action_key = action_keys(Some(&session))[0].clone();
        let model = SessionUiModel {
            sessions: vec![session],
            expanded_actions: BTreeSet::from([action_key]),
            ..Default::default()
        };
        let buffer = rendered_buffer(&model, 100, 30);
        let screen = buffer_text(&buffer);
        assert!(screen.contains("it failed"));
        // The failed result line uses the RED palette role.
        let red_used = buffer
            .content()
            .iter()
            .any(|cell| cell.fg == RED && cell.symbol() != " ");
        assert!(red_used);
    }

    #[test]
    fn progress_for_other_runs_is_skipped() {
        let ids = SystemIdSource::default();
        let mut model = working_model();
        let other_turn = TurnId::from_uuid(ids.next_uuid_v7());
        model
            .progress
            .push(SessionTransientProgress::AssistantDelta {
                turn_id: other_turn,
                text: "unrelated".into(),
            });
        // Rendering must not panic and the unrelated progress is skipped.
        let _ = rendered_buffer(&model, 100, 30);
    }

    #[test]
    fn completion_handoff_with_files_but_no_evidence_renders() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::Ready);
        session.transcript.entries = vec![transcript_entry(
            &ids,
            1,
            Some(turn_id),
            TranscriptKind::Completion,
            "done",
            Some(serde_json::json!({
                "handoff": {
                    "summary": "done",
                    "files_changed": ["src/lib.rs"],
                    "evidence": []
                }
            })),
        )];
        let model = SessionUiModel {
            sessions: vec![session],
            ..Default::default()
        };
        let screen = rendered(&model, 100, 30);
        assert!(screen.contains("CHANGED"));
        assert!(screen.contains("src/lib.rs"));
    }

    #[test]
    fn permission_presentation_falls_back_when_descriptor_is_absent() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::WaitingPermission);
        session.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: "effect-1".into(),
            description: "do thing".into(),
            expected_turn_revision: 1,
        });
        session.transcript.entries.push(transcript_entry(
            &ids,
            2,
            Some(turn_id),
            TranscriptKind::ToolCall,
            "tool",
            Some(serde_json::json!({})),
        ));
        let presentation = permission_presentation(&session, "effect-1", "do thing");
        assert_eq!(presentation.operation, "Repository operation");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn compact_and_cancel_slash_and_palette_flows_preserve_drafts_refresh_context_and_never_arm_exit()
     {
        let mut draft = SessionUiModel::with_startup(test_startup());
        draft.composer = "/compact".into();
        assert!(reduce(&mut draft, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(draft.composer, "/compact");
        assert_eq!(
            draft.command_notice.as_deref(),
            Some("This command requires an open saved session")
        );
        assert!(rendered(&draft, 100, 30).contains("This command requires an open saved session"));

        draft.composer = "/cancel".into();
        assert!(reduce(&mut draft, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(draft.composer, "/cancel");
        assert_eq!(
            draft.command_notice.as_deref(),
            Some("No active turn to cancel")
        );

        draft.composer = "/compact extra".into();
        assert!(reduce(&mut draft, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(draft.composer, "/compact extra");
        assert_eq!(
            draft.command_notice.as_deref(),
            Some("/compact does not accept arguments")
        );

        // Tab completes non-argument vs argument commands cleanly and clears notice.
        draft.composer = "/co".into();
        assert!(reduce(&mut draft, key(KeyCode::Tab, KeyModifiers::NONE)).is_empty());
        assert_eq!(draft.composer, "/compact");
        assert!(draft.command_notice.is_none());
        draft.composer = "/ren".into();
        assert!(reduce(&mut draft, key(KeyCode::Tab, KeyModifiers::NONE)).is_empty());
        assert_eq!(draft.composer, "/rename ");

        // Ready session: `/compact` dispatches `CompactSession`, locks submission,
        // and `Compaction` feedback refreshes both snapshot and context meter while
        // preserving the notice on same-session reload.
        let ready = snapshot(SessionLifecycle::Ready);
        let session_id = ready.session_id;
        let mut model = SessionUiModel::with_startup(test_startup());
        reduce(
            &mut model,
            SessionUiInput::SessionOpened(Box::new(ready.clone())),
        );

        // Selecting `/rename` (Required argument) from popup or palette completes into composer.
        model.composer = "/ren".into();
        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(model.composer, "/rename ");
        assert_eq!(
            model.command_notice.as_deref(),
            Some("/rename requires an argument")
        );

        model.composer.clear();
        model.command_palette = true;
        model.command_index = 7; // Rename
        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(model.composer, "/rename ");

        // Windowed palette scrolls cleanly to Compact (9) and Cancel (10) on 80x24.
        model.composer.clear();
        model.command_palette = true;
        model.command_index = 9;
        let palette_compact = rendered(&model, 80, 24);
        assert!(palette_compact.contains("Compact conversation history"));
        model.command_index = 10;
        let palette_cancel = rendered(&model, 80, 24);
        assert!(palette_cancel.contains("Cancel the active turn"));
        assert!(palette_cancel.contains("No active turn to cancel"));
        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(
            model.command_notice.as_deref(),
            Some("No active turn to cancel")
        );

        // Execute `/compact` via composer.
        model.composer = "/compact".into();
        assert_eq!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::CompactSession { session_id }]
        );
        assert!(model.composer.is_empty());
        assert_eq!(model.pending_compaction, Some(session_id));
        assert_eq!(
            model.command_notice.as_deref(),
            Some("Compacting conversation history…")
        );

        // Prompt submission is blocked while compaction is in flight.
        model.composer = "wait for me".into();
        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(model.composer, "wait for me");
        assert_eq!(
            model.command_notice.as_deref(),
            Some("Wait for compaction to finish before submitting")
        );

        let (feedback_tx, feedback_rx) = std::sync::mpsc::channel();
        let (_progress_tx, progress_rx) = std::sync::mpsc::channel();
        feedback_tx
            .send(SessionUiFeedback::compaction(Ok(
                "Compacted (light) · session revision 2".into(),
            )))
            .unwrap();
        let (changed, actions) = drain_runtime_updates(&mut model, &feedback_rx, &progress_rx);
        assert!(changed);
        assert_eq!(actions, vec![SessionUiAction::RefreshSnapshots]);
        assert!(model.pending_compaction.is_none());
        assert_eq!(
            model.command_notice.as_deref(),
            Some("Compacted (light) · session revision 2")
        );
        // Same-session reload preserves notice; narrow and medium viewports render it.
        let mut compacted_snapshot = ready.clone();
        compacted_snapshot.session_revision = 2;
        reduce(
            &mut model,
            SessionUiInput::SessionOpened(Box::new(compacted_snapshot)),
        );
        assert_eq!(
            model.command_notice.as_deref(),
            Some("Compacted (light) · session revision 2")
        );
        assert!(rendered(&model, 80, 24).contains("Compacted (light) · session revision 2"));
        assert!(rendered(&model, 60, 24).contains("Compacted (light)"));

        // Compaction error path also clears `pending_compaction` and refreshes.
        model.pending_compaction = Some(session_id);
        feedback_tx
            .send(SessionUiFeedback::compaction(Err("conflict".into())))
            .unwrap();
        let (_, err_actions) = drain_runtime_updates(&mut model, &feedback_rx, &progress_rx);
        assert_eq!(err_actions, vec![SessionUiAction::RefreshSnapshots]);
        assert!(model.pending_compaction.is_none());
        assert_eq!(
            model.command_notice.as_deref(),
            Some("Compaction failed: conflict")
        );

        // Editing clears `command_notice`.
        reduce(&mut model, key(KeyCode::Backspace, KeyModifiers::NONE));
        assert!(model.command_notice.is_none());

        // Running session: `/cancel` works even when a follow-up is queued, and
        // never arms `ctrl_c_exit_armed_until`.
        let running = running_snapshot();
        let running_id = running.session_id;
        let mut active = SessionUiModel::with_startup(test_startup());
        reduce(
            &mut active,
            SessionUiInput::SessionOpened(Box::new(running)),
        );
        active.queued_follow_up = Some("queued".into());
        active.pending_submission = Some(PendingSubmission {
            submission_id: 7,
            prompt: "queued".into(),
            session_id: Some(running_id),
            after_sequence: 1,
        });
        active.composer = "/cancel".into();
        assert_eq!(
            reduce(&mut active, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::Cancel {
                session_id: running_id
            }]
        );
        assert!(active.ctrl_c_exit_armed_until.is_none());
        assert_eq!(
            active.command_notice.as_deref(),
            Some("Cancelling active turn…")
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn waiting_input_closes_and_hides_overlays_and_batch4_renders_denied_cancelled_and_failed_ready()
     {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());

        // WaitingInput suppresses command_palette, help, session_picker, and model_picker.
        let mut waiting = snapshot(SessionLifecycle::WaitingInput);
        waiting.active_turn_id = Some(turn_id);
        waiting.pending = Some(SessionPendingRequest::Input {
            turn_id,
            request_id: "req-1".into(),
            prompt: "enter name".into(),
            expected_turn_revision: 2,
        });
        let mut model = SessionUiModel::with_startup(test_startup());
        model.active_session = Some(ActiveSession::Existing(waiting.session_id));
        model.command_palette = true;
        model.help = true;
        model.session_picker = true;
        open_model_picker(&mut model);
        model.command_palette = true;
        model.help = true;
        model.session_picker = true;
        reduce(&mut model, SessionUiInput::Snapshot(vec![waiting]));
        assert!(!model.command_palette);
        assert!(!model.help);
        assert!(!model.session_picker);
        assert!(model.model_picker.is_none());

        // PermissionDenied on a Ready session renders distinct header, footer, heading, and card.
        let mut denied = snapshot(SessionLifecycle::Ready);
        denied.latest_turn_id = Some(turn_id);
        denied.turns.push(SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            status: SessionTurnStatus::Failed,
            turn_revision: 2,
            completed_at_ms: Some(2),
            failure_code: Some(FailureCode::PermissionDenied),
        });
        denied.transcript.entries.push(transcript_entry(
            &ids,
            2,
            Some(turn_id),
            TranscriptKind::Failure,
            "permission denied",
            Some(serde_json::json!({ "status": "denied" })),
        ));
        let denied_model = SessionUiModel {
            sessions: vec![denied],
            ..Default::default()
        };
        let denied_screen = rendered(&denied_model, 110, 28);
        assert!(denied_screen.contains("Permission denied · ready"));
        assert!(denied_screen.contains("Turn 1 · Permission denied"));
        assert!(denied_screen.contains("! Permission denied · permission denied"));

        // Cancelled turn on a Failed session renders Cancelled across header, footer, heading, and card.
        let mut cancelled = snapshot(SessionLifecycle::Failed);
        cancelled.latest_turn_id = Some(turn_id);
        cancelled.turns.push(SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            status: SessionTurnStatus::Failed,
            turn_revision: 2,
            completed_at_ms: Some(2),
            failure_code: Some(FailureCode::Cancelled),
        });
        cancelled.transcript.entries.push(transcript_entry(
            &ids,
            2,
            Some(turn_id),
            TranscriptKind::Failure,
            "run cancelled while waiting",
            Some(serde_json::json!({ "code": "cancelled", "retryability": "terminal" })),
        ));
        let cancelled_model = SessionUiModel {
            sessions: vec![cancelled],
            ..Default::default()
        };
        let cancelled_screen = rendered(&cancelled_model, 110, 28);
        assert!(cancelled_screen.contains("Cancelled · m"));
        assert!(cancelled_screen.contains("Turn 1 · Cancelled"));
        assert!(cancelled_screen.contains("! Cancelled · run cancelled while waiting"));

        // Retryably failed turn on a Ready session renders `Last turn failed · ready` while keeping `! Failed ·`.
        let mut retryable = snapshot(SessionLifecycle::Ready);
        retryable.latest_turn_id = Some(turn_id);
        retryable.turns.push(SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            status: SessionTurnStatus::Failed,
            turn_revision: 2,
            completed_at_ms: Some(2),
            failure_code: Some(FailureCode::RuntimeFailed),
        });
        retryable.transcript.entries.push(transcript_entry(
            &ids,
            2,
            Some(turn_id),
            TranscriptKind::Failure,
            "provider timeout",
            Some(serde_json::json!({ "code": "runtime_failed", "retryability": "retryable" })),
        ));
        let retryable_model = SessionUiModel {
            sessions: vec![retryable],
            ..Default::default()
        };
        let retryable_screen = rendered(&retryable_model, 110, 28);
        assert!(retryable_screen.contains("Last turn failed · ready"));
        assert!(retryable_screen.contains("! Failed · provider timeout"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn cursor_editor_universal_newlines_permission_modes_diff_cards_and_long_messages_work() {
        let mut model = SessionUiModel::default();
        // Type "ac", move Left, insert 'b' -> "abc", Home -> '>', Ctrl+E -> '!', Ctrl+W -> deletes word.
        reduce(&mut model, key(KeyCode::Char('a'), KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Char('c'), KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Left, KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Char('b'), KeyModifiers::NONE));
        assert_eq!(model.composer, "abc");
        reduce(&mut model, key(KeyCode::Home, KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(model.composer, "bc");
        reduce(&mut model, key(KeyCode::End, KeyModifiers::NONE));
        // Ctrl+J and Alt+Enter both insert newlines across terminals.
        reduce(&mut model, key(KeyCode::Char('j'), KeyModifiers::CONTROL));
        reduce(&mut model, key(KeyCode::Char('x'), KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Enter, KeyModifiers::ALT));
        reduce(&mut model, key(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!(model.composer, "bc\nx\ny");
        // Vertical cursor movement across lines, then Ctrl+U deletes to line start.
        reduce(&mut model, key(KeyCode::Up, KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(model.composer, "bc\n\ny");

        // Submit records history; Up/Down recalls history and restores draft.
        let _ = reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        model.pending_submission = None;
        reduce(&mut model, key(KeyCode::Char('d'), KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(model.composer, "bc\n\ny");
        reduce(&mut model, key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(model.composer, "d");
        reduce(&mut model, key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(model.composer, "");

        // Shift+Tab cycles permission modes; `/mode full-auto` sets explicitly.
        assert_eq!(
            reduce(&mut model, key(KeyCode::BackTab, KeyModifiers::SHIFT)),
            vec![SessionUiAction::SetPermissionMode {
                change_id: 1,
                session_id: None,
                expected_permission_mode_version: None,
                mode: latte_core::PermissionMode::AutoEdit,
            }]
        );
        model.composer = "/mode full-auto".into();
        assert_eq!(
            reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)),
            vec![SessionUiAction::SetPermissionMode {
                change_id: 2,
                session_id: None,
                expected_permission_mode_version: None,
                mode: latte_core::PermissionMode::FullAuto,
            }]
        );

        // Permission card renders unified diff preview and supports `y`, `a`, `n`.
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut perm_session = snapshot(SessionLifecycle::WaitingPermission);
        perm_session.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: "perm-edit-diff".into(),
            description: "Edit src/lib.rs (replace one match; 6 bytes → 6 bytes)".into(),
            expected_turn_revision: 2,
        });
        perm_session.transcript.entries.push(transcript_entry(
            &ids,
            2,
            Some(turn_id),
            TranscriptKind::ToolCall,
            "Edit src/lib.rs",
            Some(serde_json::json!({
                "descriptor": {
                    "effect_id": "perm-edit-diff",
                    "name": "edit_file",
                    "input": {
                        "path": "src/lib.rs",
                        "before": "old_fn()",
                        "after": "new_fn()",
                    }
                }
            })),
        ));
        let mut perm_model = SessionUiModel {
            sessions: vec![perm_session.clone()],
            size: (110, 32),
            ..Default::default()
        };
        let screen = rendered(&perm_model, 110, 32);
        assert!(screen.contains("- old_fn()"));
        assert!(screen.contains("+ new_fn()"));
        reduce(&mut perm_model, SessionUiInput::FrameRendered);
        assert_eq!(
            reduce(&mut perm_model, key(KeyCode::Char('a'), KeyModifiers::NONE)),
            vec![
                SessionUiAction::SetPermissionMode {
                    change_id: 1,
                    session_id: Some(perm_session.session_id),
                    expected_permission_mode_version: Some(0),
                    mode: latte_core::PermissionMode::AutoEdit,
                },
                SessionUiAction::ResolvePermission {
                    session_id: perm_session.session_id,
                    request_id: "perm-edit-diff".into(),
                    allow: true,
                },
            ]
        );
        assert_eq!(
            reduce(&mut perm_model, key(KeyCode::Char('n'), KeyModifiers::NONE)),
            vec![SessionUiAction::ResolvePermission {
                session_id: perm_session.session_id,
                request_id: "perm-edit-diff".into(),
                allow: false,
            }]
        );

        // Long (>2 KiB) assistant message is preserved in full without 2 KiB truncation.
        let mut long_session = snapshot(SessionLifecycle::Ready);
        let long_text = format!("{}TAIL_MARKER_4096", "a".repeat(3_500));
        long_session.transcript.entries.push(transcript_entry(
            &ids,
            3,
            Some(turn_id),
            TranscriptKind::Assistant,
            &long_text,
            None,
        ));
        let projected = project_transcript(&long_session);
        let rendered_items = format!("{projected:?}");
        assert!(rendered_items.contains("TAIL_MARKER_4096"));

        // SubmissionResult::Err preserves redacted server reason when restored.
        let (tx, rx) = std::sync::mpsc::channel();
        let (_ptx, prx) = std::sync::mpsc::channel();
        let mut err_model = SessionUiModel {
            composer: "Hi".into(),
            ..Default::default()
        };
        let _ = reduce(&mut err_model, key(KeyCode::Enter, KeyModifiers::NONE));
        tx.send(SessionUiFeedback::submission(
            1,
            Err("500 Internal Server Error: workspace failure".into()),
        ))
        .unwrap();
        let (_, actions) = drain_runtime_updates(&mut err_model, &rx, &prx);
        assert_eq!(actions, vec![SessionUiAction::RefreshSnapshots]);
        reduce(&mut err_model, SessionUiInput::Snapshot(vec![]));
        assert!(
            err_model
                .submission_error
                .as_deref()
                .unwrap()
                .contains("500 Internal Server Error")
        );

        // Per-session permission_mode synchronization across session switch + error rollback (#11).
        let mut sess_a = snapshot(SessionLifecycle::Ready);
        sess_a.permission_mode = latte_core::PermissionMode::FullAuto;
        let mut sess_b = snapshot(SessionLifecycle::Ready);
        sess_b.permission_mode = latte_core::PermissionMode::Ask;
        let mut mode_model = SessionUiModel::default();
        reduce(
            &mut mode_model,
            SessionUiInput::Snapshot(vec![sess_a.clone(), sess_b.clone()]),
        );
        assert_eq!(
            mode_model.permission_mode,
            latte_core::PermissionMode::FullAuto
        );

        // Select session B (Ask) -> status bar reflects Ask!
        mode_model.selected = 1;
        sync_selected_permission_mode(&mut mode_model);
        assert_eq!(mode_model.permission_mode, latte_core::PermissionMode::Ask);
        assert!(rendered(&mode_model, 110, 28).contains("Ask"));

        // Switch back to session A (FullAuto) -> status bar reflects Full-auto, NOT stale Ask!
        mode_model.selected = 0;
        sync_selected_permission_mode(&mut mode_model);
        assert_eq!(
            mode_model.permission_mode,
            latte_core::PermissionMode::FullAuto
        );
        assert!(rendered(&mode_model, 110, 28).contains("Full-auto"));

        // Select session B (Ask), press Shift+Tab -> optimistic AutoEdit; server error rolls back to Ask!
        mode_model.selected = 1;
        sync_selected_permission_mode(&mut mode_model);
        let shift_tab_actions = reduce(&mut mode_model, key(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(
            shift_tab_actions,
            vec![SessionUiAction::SetPermissionMode {
                change_id: 1,
                session_id: Some(sess_b.session_id),
                expected_permission_mode_version: Some(0),
                mode: latte_core::PermissionMode::AutoEdit,
            }]
        );
        assert_eq!(
            mode_model.permission_mode,
            latte_core::PermissionMode::AutoEdit
        );
        tx.send(SessionUiFeedback::permission_mode(
            1,
            sess_b.session_id,
            latte_core::PermissionMode::AutoEdit,
            Err("permission mode RPC failed".into()),
        ))
        .unwrap();
        let _ = drain_runtime_updates(&mut mode_model, &rx, &prx);
        assert_eq!(
            mode_model.permission_mode,
            latte_core::PermissionMode::Ask,
            "failed SetPermissionMode must roll back to session's authoritative mode"
        );
        assert!(
            mode_model
                .command_notice
                .as_deref()
                .unwrap()
                .contains("permission mode RPC failed")
        );

        // Out-of-order generation guard: rapid Ask -> AutoEdit (id=2, slow fail) -> FullAuto (id=3, fast ok)
        // must keep FullAuto when stale id=2 fails or completes out of order!
        let _ = reduce(&mut mode_model, key(KeyCode::BackTab, KeyModifiers::SHIFT)); // id=2 -> AutoEdit
        let second = reduce(&mut mode_model, key(KeyCode::BackTab, KeyModifiers::SHIFT)); // id=3 -> FullAuto
        assert_eq!(
            second,
            vec![SessionUiAction::SetPermissionMode {
                change_id: 3,
                session_id: Some(sess_b.session_id),
                expected_permission_mode_version: Some(0),
                mode: latte_core::PermissionMode::FullAuto,
            }]
        );
        // Case 1: stale error (id=2) arrives while id=3 is still in flight -> ignored!
        tx.send(SessionUiFeedback::permission_mode(
            2,
            sess_b.session_id,
            latte_core::PermissionMode::AutoEdit,
            Err("stale timeout".into()),
        ))
        .unwrap();
        let (_, stale_in_flight_actions) = drain_runtime_updates(&mut mode_model, &rx, &prx);
        assert!(stale_in_flight_actions.is_empty());
        assert_eq!(
            mode_model.permission_mode,
            latte_core::PermissionMode::FullAuto
        );
        // Case 2: id=3 succeeds -> settles on FullAuto, then late error/completion from id=2 is ignored!
        tx.send(SessionUiFeedback::permission_mode(
            3,
            sess_b.session_id,
            latte_core::PermissionMode::FullAuto,
            Ok(1),
        ))
        .unwrap();
        tx.send(SessionUiFeedback::permission_mode(
            2,
            sess_b.session_id,
            latte_core::PermissionMode::AutoEdit,
            Err("late stale error".into()),
        ))
        .unwrap();
        let _ = drain_runtime_updates(&mut mode_model, &rx, &prx);
        assert_eq!(
            mode_model.permission_mode,
            latte_core::PermissionMode::FullAuto,
            "stale generation error must never revert UI to Ask while server holds FullAuto"
        );
        // Case 3: Ask/FullAuto -> Ask (id=4, ok) -> AutoEdit (id=5, fail): rollback uses id=4's Ask!
        let _ = reduce(&mut mode_model, key(KeyCode::BackTab, KeyModifiers::SHIFT)); // id=4 -> Ask
        let _ = reduce(&mut mode_model, key(KeyCode::BackTab, KeyModifiers::SHIFT)); // id=5 -> AutoEdit
        tx.send(SessionUiFeedback::permission_mode(
            4,
            sess_b.session_id,
            latte_core::PermissionMode::Ask,
            Ok(2),
        ))
        .unwrap();
        tx.send(SessionUiFeedback::permission_mode(
            5,
            sess_b.session_id,
            latte_core::PermissionMode::AutoEdit,
            Err("id=5 rejected".into()),
        ))
        .unwrap();
        let _ = drain_runtime_updates(&mut mode_model, &rx, &prx);
        assert_eq!(
            mode_model.permission_mode,
            latte_core::PermissionMode::Ask,
            "earlier settled generation updates rollback baseline for subsequent failure"
        );

        // Case 4: Downgrade gating — switching FullAuto -> Ask and immediately pressing Enter
        // holds the prompt until the server confirms Ask, and aborts + restores on failure!
        sess_a.permission_mode_version = 7;
        let mut gate_model = SessionUiModel::default();
        reduce(
            &mut gate_model,
            SessionUiInput::Snapshot(vec![sess_a.clone()]),
        );
        gate_model.composer = "/mode ask".into();
        let downgrade = reduce(&mut gate_model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            downgrade,
            vec![SessionUiAction::SetPermissionMode {
                change_id: 1,
                session_id: Some(sess_a.session_id),
                expected_permission_mode_version: Some(7),
                mode: latte_core::PermissionMode::Ask,
            }]
        );
        assert!(
            gate_model
                .command_notice
                .as_deref()
                .unwrap()
                .contains("Updating permission mode to Ask"),
            "must not claim mode is already set before server confirmation"
        );
        gate_model.composer = "run sensitive task".into();
        let held = reduce(&mut gate_model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            held.is_empty(),
            "prompt submitted while downgrade is pending must be held until server confirmation"
        );
        assert!(gate_model.composer.is_empty());

        // 4a: When the downgrade FAILS, the prompt is NEVER sent and is restored to composer!
        let mut fail_model = gate_model.clone();
        let fail_actions = reduce(
            &mut fail_model,
            SessionUiInput::PermissionModeError {
                change_id: 1,
                session_id: sess_a.session_id,
                error: "409 stale permission mode update".into(),
            },
        );
        assert_eq!(fail_actions, vec![SessionUiAction::RefreshSnapshots]);
        assert_eq!(
            fail_model.permission_mode,
            latte_core::PermissionMode::FullAuto
        );
        assert_eq!(fail_model.composer, "run sensitive task");
        assert!(fail_model.pending_submission.is_none());

        // 4b: When the downgrade SUCCEEDS, the held prompt dispatches immediately under Ask!
        let ok_actions = reduce(
            &mut gate_model,
            SessionUiInput::PermissionModeCompleted {
                change_id: 1,
                session_id: sess_a.session_id,
                mode: latte_core::PermissionMode::Ask,
                permission_mode_version: 8,
            },
        );
        assert_eq!(
            ok_actions,
            vec![SessionUiAction::FollowUp {
                submission_id: 1,
                session_id: sess_a.session_id,
                expected_session_revision: sess_a.session_revision,
                expected_permission_mode: Some(latte_core::PermissionMode::Ask),
                uncertain_queue_id: None,
                prompt: "run sensitive task".into(),
            }]
        );

        // 5: Queued follow-up submitted while Running under Ask is restored for confirmation
        //    if another client switches the session to FullAuto before the turn finishes!
        let mut run_sess = running_snapshot();
        run_sess.permission_mode = latte_core::PermissionMode::Ask;
        let mut q_model = SessionUiModel::default();
        reduce(
            &mut q_model,
            SessionUiInput::Snapshot(vec![run_sess.clone()]),
        );
        q_model.composer = "queued under ask".into();
        let q_actions = reduce(&mut q_model, key(KeyCode::Enter, KeyModifiers::NONE));
        let [
            SessionUiAction::QueueFollowUp {
                submission_id: 1,
                ref queue_id,
                session_id: got_sid,
                expected_permission_mode: Some(latte_core::PermissionMode::Ask),
                ref prompt,
            },
        ] = q_actions[..]
        else {
            panic!("expected QueueFollowUp action: {q_actions:?}");
        };
        assert_eq!(got_sid, run_sess.session_id);
        assert_eq!(prompt, "queued under ask");
        assert!(queue_id.starts_with("tui-q-"));
        reduce(
            &mut q_model,
            SessionUiInput::QueueAccepted {
                submission_id: 1,
                queue_id: Some("q-1".into()),
            },
        );
        reduce(
            &mut q_model,
            SessionUiInput::SubmissionCompleted { submission_id: 1 },
        );
        assert!(rendered(&q_model, 110, 28).contains("Follow-up queued"));
        reduce(
            &mut q_model,
            SessionUiInput::QueueStatus {
                session_id: run_sess.session_id,
                queue_id: "q-1".into(),
                status: QueuedFollowUpStatus::Rejected {
                    expected_permission_mode: latte_core::PermissionMode::Ask,
                    actual_permission_mode: latte_core::PermissionMode::FullAuto,
                },
            },
        );
        assert_eq!(q_model.composer, "queued under ask");
        assert!(q_model.pending_submission.is_none());
        assert_eq!(
            q_model.command_notice.as_deref(),
            Some(
                "Permission mode changed to Full-auto mode; queued prompt restored for confirmation"
            )
        );

        // 6: Late permission-mode receipt (`Ask / v1`) arriving AFTER TUI has already
        //    observed a newer server snapshot (`FullAuto / v2`) settles the local pending
        //    switch without regressing `session.{permission_mode, permission_mode_version}`
        //    or dispatching a gated submission under the wrong mode!
        let mut late_sess = snapshot(SessionLifecycle::Ready);
        late_sess.permission_mode = latte_core::PermissionMode::AutoEdit;
        late_sess.permission_mode_version = 0;
        let mut late_model = SessionUiModel::default();
        reduce(
            &mut late_model,
            SessionUiInput::Snapshot(vec![late_sess.clone()]),
        );
        late_model.composer = "/mode ask".into();
        let ask_actions = reduce(&mut late_model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            ask_actions,
            vec![SessionUiAction::SetPermissionMode {
                change_id: 1,
                session_id: Some(late_sess.session_id),
                expected_permission_mode_version: Some(0),
                mode: latte_core::PermissionMode::Ask,
            }]
        );
        // Hold a gated prompt expecting `Ask`.
        late_model.composer = "must stay ask".into();
        assert!(reduce(&mut late_model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());

        // First: SSE snapshot arrives with another client's newer `FullAuto / v2`!
        let mut newer_snap = late_sess.clone();
        newer_snap.permission_mode = latte_core::PermissionMode::FullAuto;
        newer_snap.permission_mode_version = 2;
        reduce(&mut late_model, SessionUiInput::Snapshot(vec![newer_snap]));

        // Second: our earlier transaction's `Ask / v1` receipt arrives late!
        tx.send(SessionUiFeedback::permission_mode(
            1,
            late_sess.session_id,
            latte_core::PermissionMode::Ask,
            Ok(1),
        ))
        .unwrap();
        let (_, late_actions) = drain_runtime_updates(&mut late_model, &rx, &prx);
        assert!(
            late_actions.is_empty(),
            "superseded v1 receipt must not dispatch gated prompt under FullAuto: {late_actions:?}"
        );
        assert!(late_model.pending_permission_mode.is_none());
        assert_eq!(
            late_model.permission_mode,
            latte_core::PermissionMode::FullAuto,
            "late v1 receipt must not regress displayed FullAuto mode"
        );
        assert_eq!(
            late_model.sessions[0].permission_mode,
            latte_core::PermissionMode::FullAuto
        );
        assert_eq!(
            late_model.sessions[0].permission_mode_version, 2,
            "late v1 receipt must preserve known v2 session version"
        );
        assert_eq!(late_model.composer, "must stay ask");
        assert!(
            late_model
                .command_notice
                .as_deref()
                .unwrap()
                .contains("Full-auto mode; prompt restored for confirmation")
        );
        // Subsequent mode switch uses `expected_permission_mode_version: Some(2)`, not `Some(1)`!
        late_model.composer.clear();
        let next_switch = reduce(&mut late_model, key(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(
            next_switch,
            vec![SessionUiAction::SetPermissionMode {
                change_id: 2,
                session_id: Some(late_sess.session_id),
                expected_permission_mode_version: Some(2),
                mode: latte_core::PermissionMode::Ask,
            }]
        );

        // 7: Per-item `QueueAccepted` + `QueueStatus` restores only the rejected item
        //    even when the session is still `Running` (tail item B executing) or mode flipped
        //    `Ask -> FullAuto -> Ask`, and works in both arrival orders (`Accepted -> Rejected`
        //    and `Rejected -> Accepted`).
        let mut multi_run = running_snapshot();
        multi_run.permission_mode = latte_core::PermissionMode::Ask;
        let mut reject_model = SessionUiModel::default();
        reduce(
            &mut reject_model,
            SessionUiInput::Snapshot(vec![multi_run.clone()]),
        );
        reject_model.composer = "item A queued in ask".into();
        let _ = reduce(&mut reject_model, key(KeyCode::Enter, KeyModifiers::NONE));
        tx.send(SessionUiFeedback::queue_accepted(
            1,
            Some("q-item-a".into()),
        ))
        .unwrap();
        let _ = drain_runtime_updates(&mut reject_model, &rx, &prx);
        // Snapshot reload while `q-item-a` is still pending triggers a targeted status check.
        let check_acts = reduce(
            &mut reject_model,
            SessionUiInput::Snapshot(vec![multi_run.clone()]),
        );
        assert_eq!(
            check_acts,
            vec![SessionUiAction::CheckQueuedFollowUp {
                session_id: multi_run.session_id,
                queue_id: "q-item-a".into(),
                include_queued: false,
            }]
        );
        // Unrelated queue_id rejection (e.g. another client's item) does NOT touch item A!
        tx.send(SessionUiFeedback::queue_status(
            multi_run.session_id,
            "q-other-client".into(),
            QueuedFollowUpStatus::Rejected {
                expected_permission_mode: latte_core::PermissionMode::Ask,
                actual_permission_mode: latte_core::PermissionMode::FullAuto,
            },
        ))
        .unwrap();
        let _ = drain_runtime_updates(&mut reject_model, &rx, &prx);
        assert!(reject_model.pending_submission.is_some());
        // Matching `q-item-a` rejection restores item A immediately while B keeps the session Running!
        tx.send(SessionUiFeedback::queue_status(
            multi_run.session_id,
            "q-item-a".into(),
            QueuedFollowUpStatus::Rejected {
                expected_permission_mode: latte_core::PermissionMode::Ask,
                actual_permission_mode: latte_core::PermissionMode::FullAuto,
            },
        ))
        .unwrap();
        let _ = drain_runtime_updates(&mut reject_model, &rx, &prx);
        assert!(reject_model.pending_submission.is_none());
        assert_eq!(reject_model.composer, "item A queued in ask");
        assert_eq!(
            reject_model.command_notice.as_deref(),
            Some(
                "Permission mode changed to Full-auto mode; queued prompt restored for confirmation"
            )
        );

        // Reverse arrival (`QueueStatus` from SSE before HTTP `QueueAccepted` settles):
        // `QueueAccepted` immediately dispatches `CheckQueuedFollowUp` so the client queries
        // the server's durable status record and restores the prompt.
        reject_model.composer = "item A early sse".into();
        let _ = reduce(&mut reject_model, key(KeyCode::Enter, KeyModifiers::NONE));
        tx.send(SessionUiFeedback::queue_status(
            multi_run.session_id,
            "q-early".into(),
            QueuedFollowUpStatus::Rejected {
                expected_permission_mode: latte_core::PermissionMode::Ask,
                actual_permission_mode: latte_core::PermissionMode::AutoEdit,
            },
        ))
        .unwrap();
        tx.send(SessionUiFeedback::queue_accepted(2, Some("q-early".into())))
            .unwrap();
        let (_, early_check_acts) = drain_runtime_updates(&mut reject_model, &rx, &prx);
        assert_eq!(
            early_check_acts,
            vec![SessionUiAction::CheckQueuedFollowUp {
                session_id: multi_run.session_id,
                queue_id: "q-early".into(),
                include_queued: false,
            }]
        );
        tx.send(SessionUiFeedback::queue_status(
            multi_run.session_id,
            "q-early".into(),
            QueuedFollowUpStatus::Rejected {
                expected_permission_mode: latte_core::PermissionMode::Ask,
                actual_permission_mode: latte_core::PermissionMode::AutoEdit,
            },
        ))
        .unwrap();
        let _ = drain_runtime_updates(&mut reject_model, &rx, &prx);
        assert!(reject_model.pending_submission.is_none());
        assert_eq!(reject_model.composer, "item A early sse");

        // 8: Two clients queue identical UTF-8 text; Client A succeeds (`Dispatched { turn_a }`)
        //    while Client B is later rejected (`Rejected`). B must NOT clear its pending submission
        //    when A's user card arrives, and ONLY B restores its prompt to the composer!
        let mut model_a = SessionUiModel::default();
        let mut model_b = SessionUiModel::default();
        reduce(
            &mut model_a,
            SessionUiInput::Snapshot(vec![multi_run.clone()]),
        );
        reduce(
            &mut model_b,
            SessionUiInput::Snapshot(vec![multi_run.clone()]),
        );
        model_a.composer = "继续".into();
        model_b.composer = "继续".into();
        let _ = reduce(&mut model_a, key(KeyCode::Enter, KeyModifiers::NONE));
        let _ = reduce(&mut model_b, key(KeyCode::Enter, KeyModifiers::NONE));
        reduce(
            &mut model_a,
            SessionUiInput::QueueAccepted {
                submission_id: 1,
                queue_id: Some("q-client-a".into()),
            },
        );
        reduce(
            &mut model_b,
            SessionUiInput::QueueAccepted {
                submission_id: 1,
                queue_id: Some("q-client-b".into()),
            },
        );
        let ids_dup = latte_core::SystemIdSource::default();
        let turn_a_id = TurnId::from_uuid(ids_dup.next_uuid_v7());
        let mut snap_after_a = multi_run.clone();
        snap_after_a.session_revision = snap_after_a.session_revision.saturating_add(1);
        snap_after_a.active_turn_id = Some(turn_a_id);
        snap_after_a.latest_turn_id = Some(turn_a_id);
        snap_after_a.turns.push(SessionTurnSummary {
            turn_id: turn_a_id,
            parent_turn_id: multi_run.latest_turn_id,
            turn_ordinal: 2,
            status: SessionTurnStatus::Running,
            turn_revision: 1,
            completed_at_ms: None,
            failure_code: None,
        });
        snap_after_a.transcript.entries.push(TranscriptEntry {
            entry_id: latte_core::TranscriptEntryId::from_uuid(ids_dup.next_uuid_v7()),
            sequence: 99,
            turn_id: Some(turn_a_id),
            kind: TranscriptKind::User,
            text: "继续".into(),
            payload: None,
            source_key: format!("follow-up:{turn_a_id}:user"),
            created_at_ms: 99,
        });
        // Both clients observe A's user card in the snapshot: NEITHER clears before `Dispatched`,
        // and B NEVER mistakes A's turn for B's!
        let _ = reduce(
            &mut model_a,
            SessionUiInput::Snapshot(vec![snap_after_a.clone()]),
        );
        let _ = reduce(
            &mut model_b,
            SessionUiInput::Snapshot(vec![snap_after_a.clone()]),
        );
        assert!(model_b.pending_submission.is_some());
        // Client A receives `Dispatched { turn_id: turn_a_id }` -> A clears cleanly, composer stays empty.
        let a_disp_acts = reduce(
            &mut model_a,
            SessionUiInput::QueueStatus {
                session_id: multi_run.session_id,
                queue_id: "q-client-a".into(),
                status: QueuedFollowUpStatus::Dispatched { turn_id: turn_a_id },
            },
        );
        assert!(a_disp_acts.is_empty());
        assert!(model_a.pending_submission.is_none());
        assert!(model_a.composer.is_empty());
        // Client B later receives `Rejected` -> B restores the prompt to its composer!
        reduce(
            &mut model_b,
            SessionUiInput::QueueStatus {
                session_id: multi_run.session_id,
                queue_id: "q-client-b".into(),
                status: QueuedFollowUpStatus::Rejected {
                    expected_permission_mode: latte_core::PermissionMode::Ask,
                    actual_permission_mode: latte_core::PermissionMode::FullAuto,
                },
            },
        );
        assert!(model_b.pending_submission.is_none());
        assert_eq!(model_b.composer, "继续");

        // 9: Cancellation (`Discarded`) and `Expired` both restore the draft and unlock submission!
        let mut cancel_model = SessionUiModel::with_startup(SessionStartupPresentation {
            default_provider: "main".into(),
            default_model: "mock".into(),
            model_catalog: Vec::new(),
            workspace_display: "~/workspace".into(),
            permission_mode: latte_core::PermissionMode::Ask,
        });
        reduce(
            &mut cancel_model,
            SessionUiInput::SessionOpened(Box::new(multi_run.clone())),
        );
        cancel_model.composer = "restore after peer cancel".into();
        let _ = reduce(&mut cancel_model, key(KeyCode::Enter, KeyModifiers::NONE));
        reduce(
            &mut cancel_model,
            SessionUiInput::QueueAccepted {
                submission_id: 1,
                queue_id: Some("q-cancelled".into()),
            },
        );
        let mut interrupted_snap = multi_run.clone();
        interrupted_snap.lifecycle = SessionLifecycle::Interrupted;
        interrupted_snap.active_turn_id = None;
        let _ = reduce(
            &mut cancel_model,
            SessionUiInput::Snapshot(vec![interrupted_snap]),
        );
        reduce(
            &mut cancel_model,
            SessionUiInput::QueueStatus {
                session_id: multi_run.session_id,
                queue_id: "q-cancelled".into(),
                status: QueuedFollowUpStatus::Discarded,
            },
        );
        assert!(cancel_model.pending_submission.is_none());
        assert_eq!(cancel_model.composer, "restore after peer cancel");
        // User can switch to a new session draft via Ctrl+P -> New without losing the restored draft,
        // edit it, and submit!
        let _ = reduce(
            &mut cancel_model,
            key(KeyCode::Char('p'), KeyModifiers::CONTROL),
        );
        let _ = reduce(&mut cancel_model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(cancel_model.composer, "restore after peer cancel");
        let _ = reduce(
            &mut cancel_model,
            key(KeyCode::Char('!'), KeyModifiers::NONE),
        );
        let resubmit_acts = reduce(&mut cancel_model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            resubmit_acts,
            vec![SessionUiAction::Start {
                submission_id: 2,
                prompt: "restore after peer cancel!".into(),
            }]
        );

        // `Expired` status also restores the draft for user confirmation.
        let mut exp_model = SessionUiModel::default();
        reduce(
            &mut exp_model,
            SessionUiInput::Snapshot(vec![multi_run.clone()]),
        );
        exp_model.composer = "expired draft".into();
        let _ = reduce(&mut exp_model, key(KeyCode::Enter, KeyModifiers::NONE));
        reduce(
            &mut exp_model,
            SessionUiInput::QueueAccepted {
                submission_id: 1,
                queue_id: Some("q-exp".into()),
            },
        );
        reduce(
            &mut exp_model,
            SessionUiInput::QueueStatus {
                session_id: multi_run.session_id,
                queue_id: "q-exp".into(),
                status: QueuedFollowUpStatus::Expired,
            },
        );
        assert!(exp_model.pending_submission.is_none());
        assert_eq!(exp_model.composer, "expired draft");

        // 10: Legacy v1 server (`QueueAccepted { queue_id: None }`) keeps the accepted item
        //     queued without retry errors while active, clears when durable, and restores on
        //     terminal interruption.
        let mut v1_model = SessionUiModel::default();
        reduce(
            &mut v1_model,
            SessionUiInput::Snapshot(vec![multi_run.clone()]),
        );
        v1_model.composer = "v1 queued prompt".into();
        let _ = reduce(&mut v1_model, key(KeyCode::Enter, KeyModifiers::NONE));
        let v1_acts = reduce(
            &mut v1_model,
            SessionUiInput::QueueAccepted {
                submission_id: 1,
                queue_id: None,
            },
        );
        assert!(v1_acts.is_empty());
        reduce(
            &mut v1_model,
            SessionUiInput::SubmissionCompleted { submission_id: 1 },
        );
        // Snapshot while still Running does NOT trigger retry error or restore prompt!
        let v1_snap_acts = reduce(
            &mut v1_model,
            SessionUiInput::Snapshot(vec![multi_run.clone()]),
        );
        assert!(v1_snap_acts.is_empty());
        assert!(v1_model.pending_submission.is_some());
        assert!(v1_model.composer.is_empty());
        assert!(v1_model.submission_error.is_none());
        // Terminal interruption on legacy v1 server restores the stranded prompt.
        let mut v1_interrupted = multi_run.clone();
        v1_interrupted.lifecycle = SessionLifecycle::Interrupted;
        v1_interrupted.active_turn_id = None;
        let _ = reduce(
            &mut v1_model,
            SessionUiInput::Snapshot(vec![v1_interrupted]),
        );
        assert!(v1_model.pending_submission.is_none());
        assert_eq!(v1_model.composer, "v1 queued prompt");

        // 11: Ambiguous queue transport failure (`QueueUncertain`) restores the prompt with an
        //     explicit uncertainty notice (never claiming persistence failed), reuses the exact
        //     client-minted `queue_id` on retry, and reconciles cleanly if `CheckQueuedFollowUp`
        //     later confirms `Queued`, `Dispatched`, `Rejected`, or `Discarded`.
        let mut unc_model = SessionUiModel::default();
        reduce(
            &mut unc_model,
            SessionUiInput::Snapshot(vec![multi_run.clone()]),
        );
        unc_model.composer = "lost 202 follow-up".into();
        let first_acts = reduce(&mut unc_model, key(KeyCode::Enter, KeyModifiers::NONE));
        let first_qid = match &first_acts[..] {
            [SessionUiAction::QueueFollowUp { queue_id, .. }] => queue_id.clone(),
            other => panic!("expected QueueFollowUp: {other:?}"),
        };
        tx.send(SessionUiFeedback::queue_uncertain(
            1,
            "connection reset before 202".into(),
        ))
        .unwrap();
        let (_, unc_refresh_acts) = drain_runtime_updates(&mut unc_model, &rx, &prx);
        assert_eq!(unc_refresh_acts, vec![SessionUiAction::RefreshSnapshots]);
        let unc_check_acts = reduce(
            &mut unc_model,
            SessionUiInput::Snapshot(vec![multi_run.clone()]),
        );
        assert_eq!(
            unc_check_acts,
            vec![SessionUiAction::CheckQueuedFollowUp {
                session_id: multi_run.session_id,
                queue_id: first_qid.clone(),
                include_queued: true,
            }]
        );
        assert!(unc_model.pending_submission.is_none());
        assert_eq!(unc_model.composer, "lost 202 follow-up");
        let err_banner = unc_model.submission_error.as_deref().unwrap();
        assert!(
            err_banner.contains("Queue delivery uncertain")
                && err_banner.contains("verify transcript before resending"),
            "unexpected banner: {err_banner}"
        );
        assert!(
            !err_banner.contains("Unable to persist submission"),
            "must not falsely claim persistence failed: {err_banner}"
        );
        // `Expired` keeps the uncertain retry `queue_id` intact so a user retry still deduplicates.
        assert!(
            reduce(
                &mut unc_model,
                SessionUiInput::QueueStatus {
                    session_id: multi_run.session_id,
                    queue_id: first_qid.clone(),
                    status: QueuedFollowUpStatus::Expired,
                },
            )
            .is_empty()
        );
        // Pressing Enter while still Running reuses `first_qid` verbatim!
        let retry_acts = reduce(&mut unc_model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            retry_acts,
            vec![SessionUiAction::QueueFollowUp {
                submission_id: 2,
                queue_id: first_qid.clone(),
                session_id: multi_run.session_id,
                expected_permission_mode: Some(latte_core::PermissionMode::Ask),
                prompt: "lost 202 follow-up".into(),
            }]
        );
        // Also cover background `QueueStatus` arriving while the uncertain draft is in composer:
        // (a) `Queued` promotes back to tracked pending submission so subsequent `Discarded` or
        //     `Rejected` still restores the user's original prompt;
        // (b) `Dispatched` clears draft and reconciles against `dispatched_turn_id`;
        // (c) `Discarded` while composer was cleared (e.g. `/cancel`) still restores prompt.
        tx.send(SessionUiFeedback::queue_uncertain(2, "timeout".into()))
            .unwrap();
        let _ = drain_runtime_updates(&mut unc_model, &rx, &prx);
        let _ = reduce(
            &mut unc_model,
            SessionUiInput::Snapshot(vec![multi_run.clone()]),
        );
        assert!(unc_model.pending_submission.is_none());
        let mut unc_queued = unc_model.clone();
        assert_eq!(
            reduce(
                &mut unc_queued,
                SessionUiInput::QueueStatus {
                    session_id: multi_run.session_id,
                    queue_id: first_qid.clone(),
                    status: QueuedFollowUpStatus::Queued,
                },
            ),
            vec![SessionUiAction::RefreshSnapshots]
        );
        assert!(unc_queued.composer.is_empty());
        assert!(unc_queued.submission_error.is_none());
        assert!(
            unc_queued.pending_submission.is_some(),
            "Queued status must restore tracked pending_submission until terminal settlement"
        );
        let mut unc_queued_rejected = unc_queued.clone();
        reduce(
            &mut unc_queued_rejected,
            SessionUiInput::QueueStatus {
                session_id: multi_run.session_id,
                queue_id: first_qid.clone(),
                status: QueuedFollowUpStatus::Rejected {
                    expected_permission_mode: latte_core::PermissionMode::Ask,
                    actual_permission_mode: latte_core::PermissionMode::FullAuto,
                },
            },
        );
        assert!(unc_queued_rejected.pending_submission.is_none());
        assert_eq!(unc_queued_rejected.composer, "lost 202 follow-up");
        // User confirmation after rejection allocates a fresh queue_id!
        let fresh_after_rej = reduce(
            &mut unc_queued_rejected,
            key(KeyCode::Enter, KeyModifiers::NONE),
        );
        match &fresh_after_rej[..] {
            [SessionUiAction::QueueFollowUp { queue_id, .. }] => {
                assert_ne!(queue_id, &first_qid);
            }
            other => panic!("expected fresh QueueFollowUp: {other:?}"),
        }
        reduce(
            &mut unc_queued,
            SessionUiInput::QueueStatus {
                session_id: multi_run.session_id,
                queue_id: first_qid.clone(),
                status: QueuedFollowUpStatus::Discarded,
            },
        );
        assert!(unc_queued.pending_submission.is_none());
        assert_eq!(unc_queued.composer, "lost 202 follow-up");
        assert_eq!(
            unc_queued.command_notice.as_deref(),
            Some("Active turn ended before queued follow-up could run; prompt restored")
        );

        let mut unc_cleared_disc = unc_model.clone();
        unc_cleared_disc.composer.clear();
        let _ = reduce(
            &mut unc_cleared_disc,
            SessionUiInput::QueueStatus {
                session_id: multi_run.session_id,
                queue_id: first_qid.clone(),
                status: QueuedFollowUpStatus::Discarded,
            },
        );
        assert_eq!(unc_cleared_disc.composer, "lost 202 follow-up");

        // Finding #1 regression: session transitions to `Ready`, user retries while status probe
        // fails AGAIN (`QueueUncertain`), then another client starts a turn (`Running`) ->
        // next Enter MUST still reuse `first_qid` rather than minting a duplicate ID!
        let mut ready_then_running_model = unc_model.clone();
        let mut ready_same_sess = multi_run.clone();
        ready_same_sess.lifecycle = SessionLifecycle::Ready;
        ready_same_sess.active_turn_id = None;
        let _ = reduce(
            &mut ready_then_running_model,
            SessionUiInput::Snapshot(vec![ready_same_sess.clone()]),
        );
        let ready_retry_acts = reduce(
            &mut ready_then_running_model,
            key(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert_eq!(
            ready_retry_acts,
            vec![SessionUiAction::FollowUp {
                submission_id: 3,
                session_id: ready_same_sess.session_id,
                expected_session_revision: ready_same_sess.session_revision,
                expected_permission_mode: Some(latte_core::PermissionMode::Ask),
                uncertain_queue_id: Some(first_qid.clone()),
                prompt: "lost 202 follow-up".into(),
            }]
        );
        // Probe fails again on the Ready retry -> `QueueUncertain` preserves `first_qid`!
        tx.send(SessionUiFeedback::queue_uncertain(
            3,
            "probe still down".into(),
        ))
        .unwrap();
        let _ = drain_runtime_updates(&mut ready_then_running_model, &rx, &prx);
        let _ = reduce(
            &mut ready_then_running_model,
            SessionUiInput::Snapshot(vec![ready_same_sess.clone()]),
        );
        assert_eq!(ready_then_running_model.composer, "lost 202 follow-up");
        // Another client starts a new turn -> session transitions back to `Running`.
        let _ = reduce(
            &mut ready_then_running_model,
            SessionUiInput::Snapshot(vec![multi_run.clone()]),
        );
        let running_again_acts = reduce(
            &mut ready_then_running_model,
            key(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert_eq!(
            running_again_acts,
            vec![SessionUiAction::QueueFollowUp {
                submission_id: 4,
                queue_id: first_qid.clone(),
                session_id: multi_run.session_id,
                expected_permission_mode: Some(latte_core::PermissionMode::Ask),
                prompt: "lost 202 follow-up".into(),
            }]
        );
        // Also verify Ready retry where prior queue_id settled as Discarded and FollowUp ran fresh:
        let mut ready_fresh_fu = unc_model.clone();
        let _ = reduce(
            &mut ready_fresh_fu,
            SessionUiInput::Snapshot(vec![ready_same_sess.clone()]),
        );
        let _ = reduce(&mut ready_fresh_fu, key(KeyCode::Enter, KeyModifiers::NONE));
        let mut ready_with_fresh_user = ready_same_sess.clone();
        ready_with_fresh_user
            .transcript
            .entries
            .push(TranscriptEntry {
                entry_id: latte_core::TranscriptEntryId::from_uuid(ids_dup.next_uuid_v7()),
                sequence: 500,
                turn_id: Some(TurnId::from_uuid(ids_dup.next_uuid_v7())),
                kind: TranscriptKind::User,
                text: "lost 202 follow-up".into(),
                payload: None,
                source_key: "follow-up:500:user".into(),
                created_at_ms: 500,
            });
        let _ = reduce(
            &mut ready_fresh_fu,
            SessionUiInput::Snapshot(vec![ready_with_fresh_user]),
        );
        reduce(
            &mut ready_fresh_fu,
            SessionUiInput::SubmissionCompleted { submission_id: 3 },
        );
        assert!(ready_fresh_fu.pending_submission.is_none());

        let disp_turn_id = TurnId::from_uuid(ids_dup.next_uuid_v7());
        let disp_acts = reduce(
            &mut unc_model,
            SessionUiInput::QueueStatus {
                session_id: multi_run.session_id,
                queue_id: first_qid.clone(),
                status: QueuedFollowUpStatus::Dispatched {
                    turn_id: disp_turn_id,
                },
            },
        );
        assert_eq!(disp_acts, vec![SessionUiAction::RefreshSnapshots]);
        assert!(unc_model.composer.is_empty());
        assert!(unc_model.submission_error.is_none());

        // Also cover `FollowUp` on a `Ready` session recovering an already-dispatched uncertain queue_id
        // via `QueueAccepted` + `QueueStatus(Dispatched)` when `queued_submission` started as `None`.
        let mut ready_recover = snapshot(SessionLifecycle::Ready);
        ready_recover.turns.push(SessionTurnSummary {
            turn_id: disp_turn_id,
            parent_turn_id: None,
            turn_ordinal: 2,
            status: SessionTurnStatus::Completed,
            turn_revision: 2,
            completed_at_ms: Some(200),
            failure_code: None,
        });
        let mut ready_unc_model = SessionUiModel::default();
        reduce(
            &mut ready_unc_model,
            SessionUiInput::Snapshot(vec![ready_recover.clone()]),
        );
        ready_unc_model.composer = "lost 202 follow-up".into();
        let fu_acts = reduce(
            &mut ready_unc_model,
            key(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert!(matches!(fu_acts[..], [SessionUiAction::FollowUp { .. }]));
        reduce(
            &mut ready_unc_model,
            SessionUiInput::QueueAccepted {
                submission_id: 1,
                queue_id: Some(first_qid.clone()),
            },
        );
        assert!(
            reduce(
                &mut ready_unc_model,
                SessionUiInput::QueueStatus {
                    session_id: ready_recover.session_id,
                    queue_id: first_qid,
                    status: QueuedFollowUpStatus::Dispatched {
                        turn_id: disp_turn_id,
                    },
                },
            )
            .is_empty()
        );
        assert!(ready_unc_model.pending_submission.is_none());

        // 12: Semantic compaction (`has_more == false`, original raw `User` entry replaced by
        //     `CompactSummary`, while `session.turns` retains `dispatched_turn_id`) confirms the
        //     dispatched queued submission and unlocks the composer for the next prompt!
        let mut compact_model = SessionUiModel::default();
        reduce(
            &mut compact_model,
            SessionUiInput::Snapshot(vec![multi_run.clone()]),
        );
        compact_model.composer = "summarized queued prompt".into();
        let compact_q_acts = reduce(&mut compact_model, key(KeyCode::Enter, KeyModifiers::NONE));
        let compact_qid = match &compact_q_acts[..] {
            [SessionUiAction::QueueFollowUp { queue_id, .. }] => queue_id.clone(),
            other => panic!("expected QueueFollowUp: {other:?}"),
        };
        reduce(
            &mut compact_model,
            SessionUiInput::QueueAccepted {
                submission_id: 1,
                queue_id: Some(compact_qid.clone()),
            },
        );
        let compacted_turn_id = TurnId::from_uuid(ids_dup.next_uuid_v7());
        let mut compacted_snap = multi_run.clone();
        compacted_snap.lifecycle = SessionLifecycle::Ready;
        compacted_snap.active_turn_id = None;
        compacted_snap.latest_turn_id = Some(compacted_turn_id);
        compacted_snap.session_revision = compacted_snap.session_revision.saturating_add(5);
        compacted_snap.transcript.has_more = false;
        compacted_snap.transcript.entries = vec![TranscriptEntry {
            entry_id: latte_core::TranscriptEntryId::from_uuid(ids_dup.next_uuid_v7()),
            sequence: 120,
            turn_id: Some(compacted_turn_id),
            kind: TranscriptKind::CompactSummary,
            text: "Compacted earlier turns including summarized queued prompt.".into(),
            payload: Some(serde_json::json!({ "summarized_through_sequence": 119 })),
            source_key: format!("{compacted_turn_id}:compact-summary:1"),
            created_at_ms: 120,
        }];
        compacted_snap.turns.push(SessionTurnSummary {
            turn_id: compacted_turn_id,
            parent_turn_id: multi_run.latest_turn_id,
            turn_ordinal: 2,
            status: SessionTurnStatus::Completed,
            turn_revision: 3,
            completed_at_ms: Some(125),
            failure_code: None,
        });
        let _ = reduce(
            &mut compact_model,
            SessionUiInput::QueueStatus {
                session_id: multi_run.session_id,
                queue_id: compact_qid,
                status: QueuedFollowUpStatus::Dispatched {
                    turn_id: compacted_turn_id,
                },
            },
        );
        let _ = reduce(
            &mut compact_model,
            SessionUiInput::Snapshot(vec![compacted_snap.clone()]),
        );
        assert!(
            compact_model.pending_submission.is_none(),
            "compacted snapshot retaining turn_id in session.turns must confirm dispatched turn even when has_more is false"
        );
        compact_model.composer = "next submission after compaction".into();
        let next_after_compact =
            reduce(&mut compact_model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            next_after_compact,
            vec![SessionUiAction::FollowUp {
                submission_id: 2,
                session_id: compacted_snap.session_id,
                expected_session_revision: compacted_snap.session_revision,
                expected_permission_mode: Some(compacted_snap.permission_mode),
                uncertain_queue_id: None,
                prompt: "next submission after compaction".into(),
            }]
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn cancelled_input_submission_clears_pending_state_and_allows_answering_second_session() {
        let mut session_a = running_snapshot();
        let turn_a = session_a.active_turn_id.unwrap();
        session_a.lifecycle = SessionLifecycle::WaitingInput;
        session_a.pending = Some(SessionPendingRequest::Input {
            turn_id: turn_a,
            request_id: "req-a".into(),
            prompt: "First question?".into(),
            expected_turn_revision: 1,
        });

        let mut session_b = running_snapshot();
        let turn_b = session_b.active_turn_id.unwrap();
        session_b.lifecycle = SessionLifecycle::WaitingInput;
        session_b.pending = Some(SessionPendingRequest::Input {
            turn_id: turn_b,
            request_id: "req-b".into(),
            prompt: "Second question?".into(),
            expected_turn_revision: 1,
        });

        let (feedback_tx, feedback_rx) = std::sync::mpsc::channel();
        let (_progress_tx, progress_rx) = std::sync::mpsc::channel();
        let mut model = SessionUiModel::default();
        reduce(
            &mut model,
            SessionUiInput::Snapshot(vec![session_a.clone(), session_b.clone()]),
        );
        reduce(
            &mut model,
            SessionUiInput::SessionOpened(Box::new(session_a.clone())),
        );
        for ch in "first answer".chars() {
            reduce(&mut model, key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let first_actions = reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            first_actions,
            vec![SessionUiAction::ProvideInput {
                submission_id: 1,
                session_id: session_a.session_id,
                request_id: "req-a".into(),
                value: "first answer".into(),
            }]
        );
        assert!(model.pending_input_submission.is_some());

        // Path 1: 409 conflict arrives from `POST /input`, triggering snapshot reload.
        feedback_tx
            .send(SessionUiFeedback::input_submission(
                1,
                Err("turn cancelled before input was committed".into()),
            ))
            .unwrap();
        let (_, err_actions) = drain_runtime_updates(&mut model, &feedback_rx, &progress_rx);
        assert_eq!(err_actions, vec![SessionUiAction::RefreshSnapshots]);

        let mut cancelled_a = session_a.clone();
        cancelled_a.session_revision += 1;
        cancelled_a.lifecycle = SessionLifecycle::Failed;
        cancelled_a.active_turn_id = None;
        cancelled_a.pending = None;
        cancelled_a.turns[0].status = SessionTurnStatus::Failed;
        cancelled_a.turns[0].failure_code = Some(latte_core::FailureCode::Cancelled);

        reduce(
            &mut model,
            SessionUiInput::SessionOpened(Box::new(cancelled_a.clone())),
        );
        assert!(model.pending_input_submission.is_none());
        assert!(model.input.is_empty());
        assert!(
            model.status.contains("Input was not submitted")
                && model
                    .status
                    .contains("turn cancelled before input was committed"),
            "unexpected status: {}",
            model.status
        );
        assert_eq!(model.command_notice.as_deref(), Some(model.status.as_str()));

        // Switch to `session_b` in the SAME TUI model and answer its input request!
        reduce(
            &mut model,
            SessionUiInput::SessionOpened(Box::new(session_b.clone())),
        );
        for ch in "second answer".chars() {
            reduce(&mut model, key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let second_actions = reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            second_actions,
            vec![SessionUiAction::ProvideInput {
                submission_id: 2,
                session_id: session_b.session_id,
                request_id: "req-b".into(),
                value: "second answer".into(),
            }]
        );

        // Path 2: SSE snapshot arrives BEFORE `InputSubmissionError` (no error detail yet),
        // followed by a paged (`has_more == true`) closed-request error path.
        let mut cancelled_b = session_b.clone();
        cancelled_b.session_revision += 1;
        cancelled_b.lifecycle = SessionLifecycle::Failed;
        cancelled_b.active_turn_id = None;
        cancelled_b.pending = None;
        cancelled_b.turns[0].status = SessionTurnStatus::Failed;
        cancelled_b.turns[0].failure_code = Some(latte_core::FailureCode::Cancelled);
        reduce(
            &mut model,
            SessionUiInput::Snapshot(vec![cancelled_a, cancelled_b]),
        );
        assert!(model.pending_input_submission.is_none());
        assert!(
            model
                .status
                .contains("turn cancelled before answer was committed")
        );
        // Late `InputSubmissionResult` after snapshot already cleared `pending_input_submission` is ignored.
        feedback_tx
            .send(SessionUiFeedback::input_submission(
                2,
                Err("late 409".into()),
            ))
            .unwrap();
        let (_, late_actions) = drain_runtime_updates(&mut model, &feedback_rx, &progress_rx);
        assert!(late_actions.is_empty());
        assert!(model.last_input_submission_error.is_none());

        // Path 3: Paged transcript (`has_more == true`) where input request ended before retry refresh.
        let mut session_c = running_snapshot();
        let turn_c = session_c.active_turn_id.unwrap();
        session_c.lifecycle = SessionLifecycle::WaitingInput;
        session_c.transcript.has_more = true;
        session_c.pending = Some(SessionPendingRequest::Input {
            turn_id: turn_c,
            request_id: "req-c".into(),
            prompt: "Third?".into(),
            expected_turn_revision: 1,
        });
        reduce(
            &mut model,
            SessionUiInput::SessionOpened(Box::new(session_c.clone())),
        );
        reduce(&mut model, key(KeyCode::Char('z'), KeyModifiers::NONE));
        let _ = reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        feedback_tx
            .send(SessionUiFeedback::input_submission(
                3,
                Err("request closed".into()),
            ))
            .unwrap();
        let _ = drain_runtime_updates(&mut model, &feedback_rx, &progress_rx);
        session_c.lifecycle = SessionLifecycle::Failed;
        session_c.pending = None;
        session_c.turns[0].status = SessionTurnStatus::Failed;
        reduce(
            &mut model,
            SessionUiInput::SessionOpened(Box::new(session_c)),
        );
        assert!(model.pending_input_submission.is_none());
        assert!(model.input.is_empty());
        assert!(
            model
                .status
                .contains("Input was not submitted (request closed).")
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn right_pane_mouse_tabs_split_drag_and_viewer_feedback_work() {
        let mut model = complete_model();
        model.size = (130, 36);
        let area = Rect::new(0, 0, 130, 36);

        // Apply ViewerUpdate via feedback channel drain.
        let (feedback_tx, feedback_rx) = std::sync::mpsc::channel();
        let (_progress_tx, progress_rx) = std::sync::mpsc::channel();
        feedback_tx
            .send(SessionUiFeedback::viewer_update(
                WorkspaceViewerUpdate::Snapshot {
                    request_id: 1,
                    tree: vec![
                        crate::widgets::ViewerTreeEntry {
                            path: "src".into(),
                            name: "src".into(),
                            depth: 0,
                            is_dir: true,
                            is_expanded: false,
                            status: Some(ViewerGitStatus::Modified),
                        },
                        crate::widgets::ViewerTreeEntry {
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
                    git_changes: vec![crate::widgets::ViewerGitChange {
                        path: "crates/latte-tui/src/session.rs".into(),
                        original_path: None,
                        status: ViewerGitStatus::Modified,
                        diff_stat: Some(crate::widgets::ViewerDiffStat {
                            added: 5,
                            deleted: 2,
                            binary: false,
                        }),
                    }],
                    git_error: None,
                },
            ))
            .unwrap();
        let (changed, _) = drain_runtime_updates(&mut model, &feedback_rx, &progress_rx);
        assert!(changed);
        assert!(model.viewer.initialized);

        let layout = viewport_layout(area, visual_state(&model), &model);
        let div_x = layout.divider_x.expect("divider");
        let mouse_event = |kind, column, row, modifiers| {
            SessionUiInput::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers,
            })
        };

        // Dragging the 1px vertical divider resizes the right pane cleanly.
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                div_x,
                5,
                KeyModifiers::NONE,
            ),
        );
        assert!(model.dragging_split);
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Drag(MouseButton::Left),
                div_x.saturating_sub(10),
                5,
                KeyModifiers::NONE,
            ),
        );
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Up(MouseButton::Left),
                div_x.saturating_sub(10),
                5,
                KeyModifiers::NONE,
            ),
        );
        assert!(!model.dragging_split);
        assert!(model.right_pane_width.unwrap() > layout.right_pane.width);

        // Clicking a changed file row in Overview jumps straight to Diff.
        let layout = viewport_layout(area, visual_state(&model), &model);
        let click_row = layout.right_pane.y
            + 2
            + u16::try_from(overview_changed_files_row_offset(&model)).unwrap();
        let diff_actions = reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                layout.right_pane.x + 2,
                click_row,
                KeyModifiers::NONE,
            ),
        );
        assert_eq!(model.right_pane_tab, RightPaneTab::Diff);
        assert!(diff_actions.iter().any(|action| matches!(
            action,
            SessionUiAction::ViewerLoadDiff { path, .. }
                if path == "crates/latte-tui/src/session.rs"
        )));

        // Clicking the Files tab switches to Files; clicking a dir emits ViewerExpandDir; clicking a file opens preview.
        let layout = viewport_layout(area, visual_state(&model), &model);
        let hitboxes = right_pane_tab_hitboxes(&model, layout.right_pane);
        let files_tab_rect = hitboxes.tabs[1];
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                files_tab_rect.x + 1,
                files_tab_rect.y,
                KeyModifiers::NONE,
            ),
        );
        assert_eq!(model.right_pane_tab, RightPaneTab::Files);

        let layout = viewport_layout(area, visual_state(&model), &model);
        let dir_actions = reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                layout.right_pane.x + 2,
                layout.right_pane.y + 2,
                KeyModifiers::NONE,
            ),
        );
        assert_eq!(
            dir_actions,
            vec![SessionUiAction::ViewerExpandDir {
                refresh_gen: 1,
                path: "src".into(),
            }]
        );
        let file_actions = reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                layout.right_pane.x + 2,
                layout.right_pane.y + 3,
                KeyModifiers::NONE,
            ),
        );
        assert_eq!(
            file_actions,
            vec![SessionUiAction::ViewerLoadPreview {
                request_id: 1,
                path: "README.md".into(),
            }]
        );
        assert!(model.viewer_files_in_preview);

        // Wheel scroll and Shift+wheel / ScrollLeft / ScrollRight over right pane scroll viewer independently.
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::ScrollDown,
                layout.right_pane.x + 2,
                10,
                KeyModifiers::NONE,
            ),
        );
        assert_eq!(model.viewer_v_scroll, 3);
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::ScrollUp,
                layout.right_pane.x + 2,
                10,
                KeyModifiers::NONE,
            ),
        );
        assert_eq!(model.viewer_v_scroll, 0);
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::ScrollDown,
                layout.right_pane.x + 2,
                10,
                KeyModifiers::SHIFT,
            ),
        );
        assert_eq!(model.viewer_h_scroll, 4);
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::ScrollUp,
                layout.right_pane.x + 2,
                10,
                KeyModifiers::SHIFT,
            ),
        );
        assert_eq!(model.viewer_h_scroll, 0);
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::ScrollRight,
                layout.right_pane.x + 2,
                10,
                KeyModifiers::NONE,
            ),
        );
        assert_eq!(model.viewer_h_scroll, 4);
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::ScrollLeft,
                layout.right_pane.x + 2,
                10,
                KeyModifiers::NONE,
            ),
        );
        assert_eq!(model.viewer_h_scroll, 0);

        // Clicking `← Files` returns to tree; clicking `×` closes the right pane.
        let layout = viewport_layout(area, visual_state(&model), &model);
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                layout.right_pane.x + 2,
                layout.right_pane.y + 2,
                KeyModifiers::NONE,
            ),
        );
        assert!(!model.viewer_files_in_preview);

        let layout = viewport_layout(area, visual_state(&model), &model);
        let close = right_pane_tab_hitboxes(&model, layout.right_pane)
            .close_button
            .expect("close button");
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                close.x,
                close.y,
                KeyModifiers::NONE,
            ),
        );
        assert!(!model.right_pane_open);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn completed_tool_cluster_folds_into_one_calm_row_until_ctrl_o_expands() {
        let ids = SystemIdSource::default();
        let mut session = snapshot(SessionLifecycle::Running);
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        session.active_turn_id = Some(turn_id);
        session.turns.push(SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            turn_revision: 1,
            status: SessionTurnStatus::Running,
            failure_code: None,
            completed_at_ms: None,
        });
        session.transcript.entries = vec![
            transcript_entry(
                &ids,
                1,
                Some(turn_id),
                TranscriptKind::User,
                "analyze repo",
                None,
            ),
            transcript_entry(
                &ids,
                2,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "Run shell command: find crates -name Cargo.toml (cwd: .)",
                Some(serde_json::json!({
                    "descriptor": {
                        "tool_call_id": "c1",
                        "name": "process",
                        "input": {"command": "find crates -name Cargo.toml"}
                    }
                })),
            ),
            transcript_entry(
                &ids,
                3,
                Some(turn_id),
                TranscriptKind::ToolResult,
                "crates/latte-tui/Cargo.toml",
                Some(serde_json::json!({
                    "tool_call_id": "c1",
                    "name": "process",
                    "failed": false
                })),
            ),
            transcript_entry(
                &ids,
                4,
                Some(turn_id),
                TranscriptKind::System,
                "permission allowed",
                None,
            ),
            transcript_entry(
                &ids,
                5,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "Read docs/README.md",
                Some(serde_json::json!({
                    "descriptor": {
                        "tool_call_id": "c2",
                        "name": "read_file",
                        "input": {"path": "docs/README.md"}
                    }
                })),
            ),
            transcript_entry(
                &ids,
                6,
                Some(turn_id),
                TranscriptKind::ToolResult,
                "# Docs",
                Some(serde_json::json!({
                    "tool_call_id": "c2",
                    "name": "read_file",
                    "failed": false
                })),
            ),
        ];
        let mut model = SessionUiModel {
            sessions: vec![session],
            size: (110, 32),
            ..Default::default()
        };
        let folded = rendered(&model, 110, 32);
        assert!(
            folded.contains("▸ Ran 1 command · read 1 file"),
            "consecutive completed tool calls should fold into one calm phase row:\n{folded}"
        );
        assert!(!folded.contains("permission allowed"), "{folded}");
        assert!(!folded.contains("Run shell command:"), "{folded}");

        // Ctrl+O expands the full tool details cleanly.
        reduce(
            &mut model,
            SessionUiInput::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
        );
        assert!(model.tools_expanded);
        let expanded = rendered(&model, 110, 32);
        assert!(
            expanded.contains("find crates -name Cargo.toml"),
            "{expanded}"
        );
        assert!(expanded.contains("Read docs/README.md"), "{expanded}");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn viewer_diff_error_halts_retries_windows_selector_and_gates_hidden_pane_keys() {
        // 1. M2 + S3: Diff error must NOT re-emit ViewerLoadDiff and must render in the Diff well.
        let mut model = SessionUiModel {
            size: (130, 36),
            right_pane_open: true,
            right_pane_tab: RightPaneTab::Diff,
            ..Default::default()
        };
        let gen1 = model.viewer.begin_refresh();
        let changes: Vec<crate::widgets::ViewerGitChange> = (1..=6)
            .map(|i| crate::widgets::ViewerGitChange {
                path: format!("src/file_{i}.rs"),
                original_path: None,
                status: crate::widgets::ViewerGitStatus::Modified,
                diff_stat: Some(crate::widgets::ViewerDiffStat {
                    added: i,
                    deleted: 1,
                    binary: false,
                }),
            })
            .collect();
        let actions = reduce(
            &mut model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::Snapshot {
                request_id: gen1,
                tree: vec![crate::widgets::ViewerTreeEntry {
                    path: "src/file_1.rs".into(),
                    name: "file_1.rs".into(),
                    depth: 0,
                    is_dir: false,
                    is_expanded: false,
                    status: Some(crate::widgets::ViewerGitStatus::Modified),
                }],
                tree_truncated: false,
                is_git_repo: true,
                branch: Some("main".into()),
                git_changes: changes,
                git_error: None,
            })),
        );
        let diff_req_id = match actions.as_slice() {
            [SessionUiAction::ViewerLoadDiff { request_id, path }] => {
                assert_eq!(path, "src/file_1.rs");
                *request_id
            }
            other => panic!("expected one initial ViewerLoadDiff, got {other:?}"),
        };
        let retry_actions = reduce(
            &mut model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::Error {
                scope: crate::widgets::ViewerErrorScope::Diff {
                    request_id: diff_req_id,
                },
                message: "permission denied reading diff".into(),
            })),
        );
        assert!(
            retry_actions.is_empty(),
            "failed diff load must halt instead of auto-retrying: {retry_actions:?}"
        );
        let diff_screen = rendered(&model, 130, 36);
        assert!(diff_screen.contains("! permission denied reading diff"));

        // 2. S10: Navigating past the 4th changed file windows the selector and shows 5/6.
        for _ in 0..4 {
            let _ = reduce(
                &mut model,
                SessionUiInput::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT)),
            );
        }
        assert_eq!(model.viewer_diff_index, 4);
        let windowed = rendered(&model, 130, 36);
        assert!(windowed.contains("file_5.rs"), "{windowed}");
        assert!(windowed.contains("5/6"), "{windowed}");

        // 3. S3: Preview error renders inside the Files preview well cleanly.
        let _ = reduce(
            &mut model,
            SessionUiInput::Key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::ALT)),
        );
        let preview_actions = reduce(
            &mut model,
            SessionUiInput::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
        );
        let preview_req_id = match preview_actions.as_slice() {
            [SessionUiAction::ViewerLoadPreview { request_id, .. }] => *request_id,
            other => panic!("expected ViewerLoadPreview, got {other:?}"),
        };
        assert!(
            reduce(
                &mut model,
                SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::Error {
                    scope: crate::widgets::ViewerErrorScope::Preview {
                        request_id: preview_req_id,
                    },
                    message: "cannot preview symlink".into(),
                })),
            )
            .is_empty()
        );
        let preview_screen = rendered(&model, 130, 36);
        assert!(preview_screen.contains("! cannot preview symlink"));

        // 4. S2: On narrow terminals where the right pane is hidden, Alt+Enter inserts a newline
        //    in Composer and Alt+Down / Ctrl+Left do not mutate hidden viewer state.
        model.size = (80, 24);
        model.viewer_files_in_preview = false;
        let tree_idx_before = model.viewer_tree_index;
        let width_before = model.right_pane_width;
        assert!(
            reduce(
                &mut model,
                SessionUiInput::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL)),
            )
            .is_empty()
        );
        assert_eq!(model.right_pane_width, width_before);
        assert!(
            reduce(
                &mut model,
                SessionUiInput::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT)),
            )
            .is_empty()
        );
        assert_eq!(model.viewer_tree_index, tree_idx_before);
        model.composer = "line1".into();
        let _ = reduce(
            &mut model,
            SessionUiInput::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
        );
        assert_eq!(model.composer, "line1\n");
    }
}
