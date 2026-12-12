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
    theme::{Theme, glyph},
    ui::{
        ActionState, ActionVariant, BreadcrumbBar, CodeReader, Composer, ComposerState, DiffReader,
        DiffStat, DisclosureRow, EmptyState, FilterInput, FloatTray, HeaderBar, KeyAction,
        LineSelection, ListRow, LogReader, MarkdownProse, QueueBar, SafetyKind, SafetyTray,
        SafetyTrayLayout, SectionLabel, Segmented, SplitMode, SplitShell, StatusSignal, StepRow,
        StepState, SurfaceBlock, TabHitboxes, TabItem as UiTabItem, TabStrip, TreeRow, WhisperBar,
        pulse_wave_spans,
    },
    widgets::{
        ViewerDiffLine, ViewerDiffLineKind, ViewerFileDiff, ViewerGitStatus,
        WorkspaceViewerProjection, WorkspaceViewerUpdate, clean_tool_label_and_summary,
        summarize_tool_cluster, word_wrap,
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
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use std::{
    collections::BTreeSet,
    io::{self, IsTerminal},
    sync::mpsc::Receiver,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;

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
    /// Prepares request-scoped state before the current model is drawn.
    PrepareFrame,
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
    /// One older page of transcript entries fetched for upward pagination.
    OlderTranscriptLoaded {
        session_id: SessionId,
        before_sequence: u64,
        page: Box<latte_core::TranscriptPage>,
    },
    OlderTranscriptError {
        session_id: SessionId,
        before_sequence: u64,
        error: String,
    },
}

/// Runtime completion delivered back to the terminal adapter. Submission
/// feedback carries the reducer-issued identity so an old async failure can
/// never restore a newer prompt.
#[derive(Clone, Debug, PartialEq)]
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
    OlderTranscript {
        session_id: SessionId,
        before_sequence: u64,
        result: Result<latte_core::TranscriptPage, String>,
    },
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

    #[must_use]
    pub fn older_transcript(
        session_id: SessionId,
        before_sequence: u64,
        result: Result<latte_core::TranscriptPage, String>,
    ) -> Self {
        Self::OlderTranscript {
            session_id,
            before_sequence,
            result,
        }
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
    /// Request an older page of transcript entries (`seq < before_sequence`)
    /// when the user scrolls to the top of a bounded 500-card transcript view.
    LoadOlderTranscript {
        session_id: SessionId,
        before_sequence: u64,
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

/// Active tab inside the right-hand workspace pane (`Changes` + `Checks` | `Files`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RightPaneTab {
    #[default]
    Changes,
    Files,
}

impl RightPaneTab {
    const ALL: [Self; 2] = [Self::Changes, Self::Files];

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Changes => Self::Files,
            Self::Files => Self::Changes,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Changes => "Changes",
            Self::Files => "Files",
        }
    }
}

/// View mode inside the drilled-down Right File Reader (`[Diff] File` `Segmented`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FileReaderMode {
    #[default]
    Diff,
    Source,
}

/// Active drilled-down reader target inside the Right Workspace Pane.
///
/// When `None`, the Right Pane renders as a slim `~30%` Index Rail (`Changes` +
/// `Checks` or `Files` tree). When `Some`, [`SplitMode::Elastic`] widens the
/// Right Pane to `~54%` for full-height single-scroll inspection (`DESIGN.md` §2.1 & §3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RightReaderTarget {
    File {
        path: String,
        origin: RightPaneTab,
        mode: FileReaderMode,
    },
    Check {
        index: usize,
    },
}

/// Keyboard focus target across the Pair Workbench (`Ctrl+]` toggles
/// `Composer ⇄ RightPane`; `Esc` or `/navigation` reaches transcript steps).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionFocus {
    #[default]
    Composer,
    RightPane,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScreenTextSelection {
    bounds: Rect,
    anchor: (u16, u16),
    active: (u16, u16),
    dragging: bool,
}

impl ScreenTextSelection {
    #[must_use]
    fn ordered_endpoints(self) -> ((u16, u16), (u16, u16)) {
        if (self.anchor.1, self.anchor.0) <= (self.active.1, self.active.0) {
            (self.anchor, self.active)
        } else {
            (self.active, self.anchor)
        }
    }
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
    ///Explicit command palette opened by `Ctrl+P` inside `FloatTray`.
    pub command_palette: bool,
    pub command_index: usize,
    command_query: String,
    command_filter_active: bool,
    slash_index: usize,
    slash_popup_state: SlashPopupState,
    file_mention_index: usize,
    file_mention_dismissed: Option<String>,
    pub session_picker: bool,
    pub session_index: usize,
    session_query: String,
    session_filter_active: bool,
    model_picker: Option<ModelPickerState>,
    pub pending_model_selection: Option<(String, String)>,
    pub focus: SessionFocus,
    pub navigation_index: usize,
    pub expanded_actions: BTreeSet<String>,
    /// Per-block disclosure toggle overrides for durable and live thinking blocks
    /// (inverted against `tools_expanded` for durable blocks, and collapsed-override for `"thinking:live"`).
    pub toggled_thinking: BTreeSet<String>,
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
    /// Tracks whether `ViewerLoadPreview` has already been auto-dispatched for
    /// the currently pending `write_file` overwrite approval request. The
    /// final tuple item is the viewer generation bound to that request.
    requested_permission_preview: Option<(SessionId, String, u64)>,
    /// `(request_id, session_id, max_transcript_seq)` recorded when a
    /// `ViewerLoadPreview` is dispatched so the resulting `active_preview` is
    /// stamped with the transcript sequence before the disk read started.
    pending_preview_request_seq: Option<(u64, Option<SessionId>, u64)>,
    /// `(session_id, max_transcript_seq)` at which `viewer.active_preview` was
    /// captured; superseded whenever a newer transcript mutation touches that
    /// path or runs `process`.
    active_preview_loaded_for: Option<(Option<SessionId>, u64)>,
    /// Optional keyboard/mouse selection across the 3 `Permission required` actions
    /// (`0 = Allow once`, `1 = Auto-edit/Full-auto`, `2 = Deny`). Starts as `None`
    /// on every new request so `Enter` never implicitly approves permission.
    permission_focus: Option<usize>,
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
    /// Resolved host-adaptive theme (`Dark`/`Light` × `TrueColor`/`Ansi256`/`Ansi16`/`None`).
    pub theme: Theme,
    /// Whether terminal UI mouse capture is active (`Ctrl+Y` runtime toggle).
    pub mouse_capture_enabled: bool,
    /// Whether the right workspace pane (`Changes` | `Files`) is open on wide
    /// viewports (`width >= 104 && height >= 12`).
    pub right_pane_open: bool,
    /// Active tab inside the right workspace pane.
    pub right_pane_tab: RightPaneTab,
    /// When `true`, pins the dual-pane split at `50% / 50%` (`Ctrl+\` or `z`);
    /// when `false` (default), uses [`SplitMode::Elastic`] (`30%` Index Rail ⇄ `54%` Reader).
    pub right_pane_pinned: bool,
    /// Optional user-resized width for the right workspace pane (`Ctrl+Left` /
    /// `Ctrl+Right` or dragging the vertical divider).
    pub right_pane_width: Option<u16>,
    /// Whether inline tool trajectories are globally expanded (`Ctrl+O`).
    pub tools_expanded: bool,
    /// Pure read-only workspace projection fed asynchronously by `latte-lens`.
    pub viewer: WorkspaceViewerProjection,
    /// Active drilled-down reader target (`None` = `30%` Index Rail).
    pub viewer_reader: Option<RightReaderTarget>,
    /// Selected line/range inside `CodeReader` or `DiffReader` for `@path:line` citation.
    pub viewer_line_selection: Option<LineSelection>,
    /// Currently selected relative file path for preview or diff inspection.
    pub viewer_selected_file: Option<String>,
    /// Selected row index inside the `Files` tree list.
    pub viewer_tree_index: usize,
    /// Synchronized flag indicating whether `CodeReader` source preview is open.
    pub viewer_files_in_preview: bool,
    /// Selected row index inside the `Changes` (+ `Checks`) rail list.
    pub viewer_diff_index: usize,
    /// Vertical scroll offset inside the right workspace pane.
    pub viewer_v_scroll: u16,
    /// Horizontal pan offset inside code, diff, and log readers.
    pub viewer_h_scroll: u16,
    /// Set to `true` when the user manually navigates the Right Pane during an
    /// active turn, pausing automatic Live Agent Follow until the next turn.
    viewer_manual_override: bool,
    /// Active mouse drag state for the `1ch` vertical pane divider.
    dragging_split: bool,
    /// Active mouse drag text-selection region inside the transcript or reader pane.
    text_selection: Option<ScreenTextSelection>,
    /// Text queued by `reduce_mouse` on drag-release for clipboard + OSC 52 copy.
    pub(crate) pending_clipboard_text: Option<String>,
    /// Monotonic animation frame counter advanced by [`SessionUiInput::Tick`]
    /// strictly while an active turn, submission, or compaction is running.
    pub anim_frame: u64,
    /// Wall-clock start of the currently running turn/submission for live elapsed badges.
    active_turn_started_at: Option<(Option<TurnId>, Instant)>,
    /// In-flight `(session_id, before_sequence)` upward transcript pagination request.
    loading_older_transcript: Option<(SessionId, u64)>,
    /// Sessions whose durable upward transcript history has been paged all the way to the beginning.
    older_transcript_exhausted: BTreeSet<SessionId>,
}

impl Default for SessionUiModel {
    fn default() -> Self {
        let mouse_capture_enabled =
            !crate::mouse_capture_opted_out(std::env::var_os("LATTE_TUI_MOUSE_CAPTURE").as_deref());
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
            command_query: String::new(),
            command_filter_active: false,
            slash_index: 0,
            slash_popup_state: SlashPopupState::Eligible,
            file_mention_index: 0,
            file_mention_dismissed: None,
            session_picker: false,
            session_index: 0,
            session_query: String::new(),
            session_filter_active: false,
            model_picker: None,
            pending_model_selection: None,
            focus: SessionFocus::Composer,
            navigation_index: 0,
            expanded_actions: BTreeSet::new(),
            toggled_thinking: BTreeSet::new(),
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
            requested_permission_preview: None,
            pending_preview_request_seq: None,
            active_preview_loaded_for: None,
            permission_focus: None,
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
            theme: Theme::default(),
            mouse_capture_enabled,
            right_pane_open: true,
            right_pane_tab: RightPaneTab::Changes,
            right_pane_pinned: false,
            right_pane_width: None,
            tools_expanded: false,
            viewer: WorkspaceViewerProjection::default(),
            viewer_reader: None,
            viewer_line_selection: None,
            viewer_selected_file: None,
            viewer_tree_index: 0,
            viewer_files_in_preview: false,
            viewer_diff_index: 0,
            viewer_v_scroll: 0,
            viewer_h_scroll: 0,
            viewer_manual_override: false,
            dragging_split: false,
            text_selection: None,
            pending_clipboard_text: None,
            anim_frame: 0,
            active_turn_started_at: None,
            loading_older_transcript: None,
            older_transcript_exhausted: BTreeSet::new(),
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

    fn begin_viewer_preview(&mut self) -> u64 {
        let session_id = self.selected_session().map(|s| s.session_id);
        let max_seq = self
            .selected_session()
            .and_then(|s| s.transcript.entries.last().map(|e| e.sequence))
            .unwrap_or(0);
        let request_id = self.viewer.begin_preview();
        self.active_preview_loaded_for = None;
        self.pending_preview_request_seq = Some((request_id, session_id, max_seq));
        request_id
    }

    #[cfg(test)]
    fn begin_current_permission_preview(&mut self) -> u64 {
        let (session_id, request_id) = self
            .selected_session()
            .and_then(|session| match session.pending.as_ref()? {
                SessionPendingRequest::Permission { request_id, .. } => {
                    Some((session.session_id, request_id.clone()))
                }
                SessionPendingRequest::Input { .. } => None,
            })
            .expect("selected pending permission");
        let preview_request_id = self.begin_viewer_preview();
        self.requested_permission_preview = Some((session_id, request_id, preview_request_id));
        preview_request_id
    }

    fn preview_is_fresh_after_mutation(
        &self,
        session_id: SessionId,
        last_mutation_seq: Option<u64>,
    ) -> bool {
        let Some(mut_seq) = last_mutation_seq else {
            return true;
        };
        matches!(
            self.active_preview_loaded_for,
            Some((Some(loaded_sid), loaded_seq))
                if loaded_sid == session_id && loaded_seq >= mut_seq
        )
    }

    fn mark_selected_permission_rendered(&mut self) -> bool {
        let next = self.selected_session().and_then(|session| {
            let SessionPendingRequest::Permission { request_id, .. } = session.pending.as_ref()?
            else {
                return None;
            };
            Some((session.session_id, request_id.clone()))
        });
        if self.rendered_permission_request != next {
            self.permission_focus = None;
            self.rendered_permission_request = next;
            return self.rendered_permission_request.is_some();
        }
        false
    }

    fn permission_was_rendered(&self, session_id: SessionId, request_id: &str) -> bool {
        self.rendered_permission_request.as_ref().is_some_and(
            |(rendered_session_id, rendered_request_id)| {
                *rendered_session_id == session_id && rendered_request_id == request_id
            },
        )
    }
}

pub fn reduce(model: &mut SessionUiModel, input: SessionUiInput) -> Vec<SessionUiAction> {
    let actions = reduce_inner(model, input);
    sync_active_timer(model);
    actions
}

#[allow(clippy::too_many_lines)]
fn reduce_inner(model: &mut SessionUiModel, input: SessionUiInput) -> Vec<SessionUiAction> {
    match input {
        SessionUiInput::Resize(width, height) => model.size = (width, height),
        SessionUiInput::PrepareFrame => {
            return maybe_request_pending_overwrite_preview(model);
        }
        SessionUiInput::FrameRendered => {
            if model.mark_selected_permission_rendered() {
                model.viewer_v_scroll = 0;
                model.viewer_h_scroll = 0;
            }
            let preview_actions = maybe_request_pending_overwrite_preview(model);
            if !preview_actions.is_empty() {
                return preview_actions;
            }
        }
        SessionUiInput::Connected => {
            model.connection = ConnectionState::Connected;
            model.progress.clear();
            model.toggled_thinking.remove("thinking:live");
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
            model.toggled_thinking.remove("thinking:live");
            model.status = "Event gap: reloading transcript snapshot".into();
            return vec![SessionUiAction::RefreshSnapshots];
        }
        SessionUiInput::Snapshot(mut sessions) => {
            let selected_id = model.selected_session().map(|session| session.session_id);
            preserve_loaded_older_transcript_prefixes(
                &model.sessions,
                &mut sessions,
                &mut model.older_transcript_exhausted,
            );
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
            model.toggled_thinking.remove("thinking:live");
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
            let next_pending_perm = model.selected_session().and_then(|session| {
                let SessionPendingRequest::Permission { request_id, .. } =
                    session.pending.as_ref()?
                else {
                    return None;
                };
                Some((session.session_id, request_id.clone()))
            });
            if next_pending_perm != model.rendered_permission_request {
                model.permission_focus = None;
                if next_pending_perm.is_some() {
                    model.viewer_v_scroll = 0;
                    model.viewer_h_scroll = 0;
                } else {
                    model.rendered_permission_request = None;
                }
            }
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
            model.connection = ConnectionState::Connected;
            model.session_catalog = sessions;
            model.session_index = model
                .session_index
                .min(model.session_catalog.len().saturating_sub(1));
        }
        SessionUiInput::SessionCatalogReady { sessions, query } => {
            model.connection = ConnectionState::Connected;
            model.session_catalog = sessions;
            model.session_index = 0;
            model.session_query.clear();
            model.session_filter_active = false;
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
            let mut snapshot = *snapshot;
            let session_id = snapshot.session_id;
            let same_session = model
                .selected_session()
                .is_some_and(|current| current.session_id == session_id);
            if same_session {
                let mut wrapped = vec![snapshot];
                preserve_loaded_older_transcript_prefixes(
                    &model.sessions,
                    &mut wrapped,
                    &mut model.older_transcript_exhausted,
                );
                snapshot = wrapped.remove(0);
            } else {
                model.loading_older_transcript = None;
                model.older_transcript_exhausted.remove(&session_id);
                model.command_notice = None;
                model.command_palette = false;
                model.help = false;
                model.uncertain_queue_retry = None;
            }
            model.connection = ConnectionState::Connected;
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
            model.toggled_thinking.remove("thinking:live");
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
            let next_pending_perm = model.selected_session().and_then(|session| {
                let SessionPendingRequest::Permission { request_id, .. } =
                    session.pending.as_ref()?
                else {
                    return None;
                };
                Some((session.session_id, request_id.clone()))
            });
            if next_pending_perm != model.rendered_permission_request {
                model.permission_focus = None;
                if next_pending_perm.is_some() {
                    model.viewer_v_scroll = 0;
                    model.viewer_h_scroll = 0;
                } else {
                    model.rendered_permission_request = None;
                }
            }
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
        SessionUiInput::Paste(value) => return reduce_paste(model, &value),
        SessionUiInput::OlderTranscriptLoaded {
            session_id,
            before_sequence,
            page,
        } => {
            if model.loading_older_transcript == Some((session_id, before_sequence)) {
                model.loading_older_transcript = None;
            }
            if let Some(session) = model
                .sessions
                .iter_mut()
                .find(|session| session.session_id == session_id)
            {
                let oldest = session
                    .transcript
                    .entries
                    .first()
                    .map_or(u64::MAX, |entry| entry.sequence);
                let mut prepended: Vec<TranscriptEntry> = page
                    .entries
                    .into_iter()
                    .filter(|entry| entry.sequence < oldest)
                    .collect();
                prepended.sort_by_key(|entry| entry.sequence);
                prepended.dedup_by_key(|entry| entry.sequence);
                let added = prepended.len();
                if added > 0 {
                    prepended.append(&mut session.transcript.entries);
                    session.transcript.entries = prepended;
                }
                session.transcript.has_more = page.has_more;
                let reached_start = !page.has_more
                    || session
                        .transcript
                        .entries
                        .first()
                        .is_none_or(|entry| entry.sequence <= 1);
                if reached_start {
                    model.older_transcript_exhausted.insert(session_id);
                } else {
                    model.older_transcript_exhausted.remove(&session_id);
                }
                model.status = if added > 0 {
                    format!("Loaded {added} earlier transcript cards")
                } else {
                    "Reached beginning of transcript".into()
                };
            }
        }
        SessionUiInput::OlderTranscriptError {
            session_id,
            before_sequence,
            error,
        } => {
            if model.loading_older_transcript == Some((session_id, before_sequence)) {
                model.loading_older_transcript = None;
            }
            model.status = format!("Could not load earlier transcript cards: {error}");
        }
        SessionUiInput::ViewerUpdate(update) => {
            let is_snapshot = matches!(*update, WorkspaceViewerUpdate::Snapshot { .. });
            let preview_request_id = match &*update {
                WorkspaceViewerUpdate::FilePreview { request_id, .. } => Some(*request_id),
                _ => None,
            };
            let is_file_payload = matches!(
                *update,
                WorkspaceViewerUpdate::FilePreview { .. } | WorkspaceViewerUpdate::FileDiff { .. }
            );
            if !model.viewer.apply(*update) {
                return Vec::new();
            }
            if let Some(req_id) = preview_request_id {
                let fallback_sid = model.selected_session().map(|s| s.session_id);
                let fallback_seq = model
                    .selected_session()
                    .and_then(|s| s.transcript.entries.last().map(|e| e.sequence))
                    .unwrap_or(0);
                let (_, sid, seq) = model
                    .pending_preview_request_seq
                    .take()
                    .filter(|(rid, _, _)| *rid == req_id)
                    .unwrap_or((req_id, fallback_sid, fallback_seq));
                model.active_preview_loaded_for = Some((sid, seq));
            } else if model.viewer.active_preview.is_none() {
                model.active_preview_loaded_for = None;
            }
            if model.viewer.tree.is_empty() {
                model.viewer_tree_index = 0;
            } else {
                model.viewer_tree_index = model
                    .viewer_tree_index
                    .min(model.viewer.tree.len().saturating_sub(1));
            }
            let total_changes_items =
                merged_changed_files(model).len() + session_check_items(model).len();
            if total_changes_items == 0 {
                model.viewer_diff_index = 0;
            } else {
                model.viewer_diff_index = model
                    .viewer_diff_index
                    .min(total_changes_items.saturating_sub(1));
            }
            if is_file_payload && model.viewer_line_selection.is_none() {
                model.viewer_line_selection = Some(LineSelection::single(0));
            }
            if is_snapshot
                && let Some(RightReaderTarget::File { path, mode, .. }) =
                    model.viewer_reader.clone()
            {
                match mode {
                    FileReaderMode::Diff
                        if model.viewer.active_diff.is_none()
                            && model.viewer.diff_error.is_none() =>
                    {
                        let request_id = model.viewer.begin_diff();
                        return vec![SessionUiAction::ViewerLoadDiff { request_id, path }];
                    }
                    FileReaderMode::Source
                        if model.viewer.active_preview.is_none()
                            && model.viewer.preview_error.is_none() =>
                    {
                        let request_id = model.begin_viewer_preview();
                        return vec![SessionUiAction::ViewerLoadPreview { request_id, path }];
                    }
                    FileReaderMode::Diff | FileReaderMode::Source => {}
                }
            }
            if is_snapshot {
                let preview_actions = maybe_request_pending_overwrite_preview(model);
                if !preview_actions.is_empty() {
                    return preview_actions;
                }
            }
        }
        SessionUiInput::Tick => {
            model.anim_frame = model.anim_frame.wrapping_add(1);
        }
    }
    Vec::new()
}

const ANIM_TICK_INTERVAL: Duration = Duration::from_millis(180);

fn is_model_actively_working(model: &SessionUiModel) -> bool {
    model.connection == ConnectionState::Connected
        && (model.pending_compaction.is_some()
            || (model.pending_submission.is_some() && model.queued_submission.is_none())
            || model
                .selected_session()
                .is_some_and(|s| s.lifecycle == SessionLifecycle::Running))
}

fn sync_active_timer(model: &mut SessionUiModel) {
    if !is_model_actively_working(model) {
        model.active_turn_started_at = None;
        return;
    }
    let current_turn = model.selected_session().and_then(|s| s.active_turn_id);
    match model.active_turn_started_at {
        None => {
            model.active_turn_started_at = Some((current_turn, Instant::now()));
        }
        Some((None, started)) if current_turn.is_some() => {
            model.active_turn_started_at = Some((current_turn, started));
        }
        Some((Some(prev_turn), _)) if current_turn.is_some() && current_turn != Some(prev_turn) => {
            model.active_turn_started_at = Some((current_turn, Instant::now()));
        }
        Some(_) => {}
    }
}

fn format_elapsed_compact(elapsed: Duration) -> Option<String> {
    let secs = elapsed.as_secs();
    if secs == 0 {
        None
    } else if secs < 60 {
        Some(format!("{secs}s"))
    } else {
        Some(format!("{}m {:02}s", secs / 60, secs % 60))
    }
}

fn active_elapsed_badge(model: &SessionUiModel) -> Option<String> {
    model
        .active_turn_started_at
        .and_then(|(_, started)| format_elapsed_compact(started.elapsed()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkingStatusKind {
    WavePulse,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkingStatusLine {
    kind: WorkingStatusKind,
    label: String,
}

impl WorkingStatusLine {
    fn wave(label: impl Into<String>) -> Self {
        Self {
            kind: WorkingStatusKind::WavePulse,
            label: label.into(),
        }
    }

    fn unknown(label: impl Into<String>) -> Self {
        Self {
            kind: WorkingStatusKind::Unknown,
            label: label.into(),
        }
    }
}

fn running_tool_phase_label(tool_name: &str) -> &'static str {
    match tool_name {
        "read_file" | "Read" => "Reading file…",
        "read_project_manifest" => "Reading project manifest…",
        "list_directory" | "List" => "Exploring files…",
        "search" | "search_files" | "grep" | "Grep" | "Glob" | "glob" => "Searching workspace…",
        "process" | "Bash" | "bash" => "Running command…",
        "edit_file" | "Edit" => "Editing file…",
        "write_file" | "Write" => "Writing file…",
        "git_diff" => "Inspecting Git diff…",
        _ => "Executing tool…",
    }
}

/// Derives the live active-turn status line from reported session & progress state
/// (aligned with Continue's `executionStatus.ts` — silence is never misreported as thinking,
/// and disconnection downgrades to `Unknown`).
fn derive_working_status(model: &SessionUiModel) -> Option<WorkingStatusLine> {
    let running_session = model
        .selected_session()
        .filter(|s| s.lifecycle == SessionLifecycle::Running);
    let is_sending = model.pending_submission.is_some() && model.queued_submission.is_none();
    if model.pending_compaction.is_none() && running_session.is_none() && !is_sending {
        return None;
    }
    if model.connection != ConnectionState::Connected {
        return Some(WorkingStatusLine::unknown(
            "Connection lost · awaiting runtime state",
        ));
    }
    if model.pending_compaction.is_some() {
        return Some(WorkingStatusLine::wave("Compacting context…"));
    }
    if let Some(session) = running_session {
        if model.command_notice.as_deref() == Some("Cancelling active turn…") {
            return Some(WorkingStatusLine::wave("Stopping…"));
        }
        let active_turn = session.active_turn_id;
        if model.progress.iter().any(|p| {
            matches!(
                p,
                SessionTransientProgress::AssistantDelta { turn_id, text }
                    if Some(*turn_id) == active_turn && !text.is_empty()
            )
        }) {
            return Some(WorkingStatusLine::wave("Generating response…"));
        }
        if let Some(attempt) = model.progress.iter().find_map(|p| match p {
            SessionTransientProgress::ProviderAttempt { turn_id, number }
                if Some(*turn_id) == active_turn && *number >= 2 =>
            {
                Some(*number)
            }
            _ => None,
        }) {
            return Some(WorkingStatusLine::wave(format!(
                "Retrying response · provider attempt {attempt}…"
            )));
        }
        if model.progress.iter().any(|p| {
            matches!(
                p,
                SessionTransientProgress::ThinkingDelta { turn_id, text }
                    if Some(*turn_id) == active_turn && !text.is_empty()
            )
        }) {
            return Some(WorkingStatusLine::wave("Thinking…"));
        }
        let running_tools: Vec<String> = project_transcript(session)
            .into_iter()
            .rev()
            .find(|g| g.turn_id == active_turn || active_turn.is_none())
            .into_iter()
            .flat_map(|g| g.items)
            .filter_map(|item| match item {
                PresentationItem::Action {
                    name,
                    state: ActivityState::Running,
                    ..
                } => Some(name),
                _ => None,
            })
            .collect();
        let label = match running_tools.as_slice() {
            [] => "Waiting for response…".into(),
            [single] => running_tool_phase_label(single).to_owned(),
            many => format!("Executing {} tools…", many.len()),
        };
        return Some(WorkingStatusLine::wave(label));
    }
    Some(WorkingStatusLine::wave("Sending prompt…"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckItemStatus {
    Passed,
    Failed,
    Running,
    Recorded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionCheckItem {
    title: String,
    command: Option<String>,
    output: String,
    status: CheckItemStatus,
}

fn session_check_items(model: &SessionUiModel) -> Vec<SessionCheckItem> {
    let Some(session) = model.selected_session() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for group in project_transcript(session) {
        for item in group.items {
            if let PresentationItem::Action {
                name,
                summary,
                metadata,
                state,
                result,
                ..
            } = item
                && name == "process"
            {
                let cmd = metadata
                    .iter()
                    .find(|(k, _)| k == "Command" || k == "Shell")
                    .map(|(_, v)| v.clone())
                    .or_else(|| {
                        let (_, clean) = clean_tool_label_and_summary(&name, &summary);
                        (!clean.is_empty()).then_some(clean)
                    });
                let title = cmd
                    .as_deref()
                    .map_or_else(|| "process".into(), |c| format!("$ {c}"));
                let status = match state {
                    ActivityState::Succeeded => CheckItemStatus::Passed,
                    ActivityState::Failed => CheckItemStatus::Failed,
                    ActivityState::Running | ActivityState::Waiting => CheckItemStatus::Running,
                    ActivityState::Recorded => CheckItemStatus::Recorded,
                };
                let output = result
                    .as_ref()
                    .map_or_else(|| summary.clone(), |r| r.text.clone());
                out.push(SessionCheckItem {
                    title,
                    command: cmd,
                    output,
                    status,
                });
            }
        }
    }
    let (_, evidence_list) = session_handoff_summary(session);
    for ev in &evidence_list {
        let formatted = format_verification_evidence(ev);
        let status = match ev.status {
            latte_core::VerificationStatus::Passed => CheckItemStatus::Passed,
            latte_core::VerificationStatus::Failed => CheckItemStatus::Failed,
            latte_core::VerificationStatus::NotRun => CheckItemStatus::Recorded,
        };
        out.push(SessionCheckItem {
            title: formatted.clone(),
            command: Some(ev.name.clone()),
            output: if ev.summary.trim().is_empty() {
                formatted
            } else {
                ev.summary.clone()
            },
            status,
        });
    }
    out
}

#[allow(clippy::too_many_lines)]
fn reduce_key(model: &mut SessionUiModel, key: KeyEvent) -> Vec<SessionUiAction> {
    reduce_key_at(model, key, Instant::now())
}

fn close_right_reader(model: &mut SessionUiModel) {
    model.viewer_reader = None;
    model.viewer_files_in_preview = false;
    model.viewer_line_selection = None;
    model.viewer_v_scroll = 0;
    model.viewer_h_scroll = 0;
}

fn switch_right_pane_tab(model: &mut SessionUiModel, tab: RightPaneTab) -> Vec<SessionUiAction> {
    model.right_pane_open = true;
    close_right_reader(model);
    model.right_pane_tab = tab;
    model.viewer_v_scroll = 0;
    model.viewer_h_scroll = 0;
    let mut actions = Vec::new();
    if !model.viewer.initialized {
        let request_id = model.viewer.begin_refresh();
        actions.push(SessionUiAction::ViewerRefresh { request_id });
    }
    actions
}

fn open_file_in_preview_from(
    model: &mut SessionUiModel,
    path: String,
    origin: RightPaneTab,
) -> Vec<SessionUiAction> {
    model.right_pane_open = true;
    model.right_pane_tab = origin;
    model.viewer_files_in_preview = true;
    model.viewer_reader = Some(RightReaderTarget::File {
        path: path.clone(),
        origin,
        mode: FileReaderMode::Source,
    });
    model.viewer_selected_file = Some(path.clone());
    model.viewer_line_selection = Some(LineSelection::single(0));
    model.viewer_v_scroll = 0;
    model.viewer_h_scroll = 0;
    let mut actions = Vec::new();
    if !model.viewer.initialized {
        let refresh_id = model.viewer.begin_refresh();
        actions.push(SessionUiAction::ViewerRefresh {
            request_id: refresh_id,
        });
    }
    let request_id = model.begin_viewer_preview();
    actions.push(SessionUiAction::ViewerLoadPreview { request_id, path });
    actions
}

fn open_file_in_preview(model: &mut SessionUiModel, path: String) -> Vec<SessionUiAction> {
    open_file_in_preview_from(model, path, RightPaneTab::Files)
}

fn open_file_in_diff_from(
    model: &mut SessionUiModel,
    path: String,
    origin: RightPaneTab,
) -> Vec<SessionUiAction> {
    model.right_pane_open = true;
    model.right_pane_tab = origin;
    model.viewer_files_in_preview = false;
    model.viewer_reader = Some(RightReaderTarget::File {
        path: path.clone(),
        origin,
        mode: FileReaderMode::Diff,
    });
    model.viewer_selected_file = Some(path.clone());
    model.viewer_line_selection = Some(LineSelection::single(0));
    model.viewer_v_scroll = 0;
    model.viewer_h_scroll = 0;
    let changed = merged_changed_files(model);
    if let Some(idx) = changed.iter().position(|(p, _, _)| p == &path) {
        model.viewer_diff_index = idx;
    }
    let mut actions = Vec::new();
    if !model.viewer.initialized {
        let refresh_id = model.viewer.begin_refresh();
        actions.push(SessionUiAction::ViewerRefresh {
            request_id: refresh_id,
        });
    }
    let request_id = model.viewer.begin_diff();
    actions.push(SessionUiAction::ViewerLoadDiff { request_id, path });
    actions
}

fn open_file_in_diff(model: &mut SessionUiModel, path: String) -> Vec<SessionUiAction> {
    open_file_in_diff_from(model, path, RightPaneTab::Changes)
}

fn open_check_in_reader(model: &mut SessionUiModel, check_index: usize) {
    model.right_pane_open = true;
    model.right_pane_tab = RightPaneTab::Changes;
    model.viewer_files_in_preview = false;
    model.viewer_reader = Some(RightReaderTarget::Check { index: check_index });
    model.viewer_line_selection = None;
    model.viewer_v_scroll = 0;
    model.viewer_h_scroll = 0;
}

fn step_reader_changed_file(model: &mut SessionUiModel, delta: isize) -> Vec<SessionUiAction> {
    let changed = merged_changed_files(model);
    if changed.is_empty() {
        return Vec::new();
    }
    let current = model
        .viewer_selected_file
        .as_deref()
        .and_then(|cur| changed.iter().position(|(p, _, _)| p == cur))
        .unwrap_or(model.viewer_diff_index.min(changed.len() - 1));
    let next = if delta < 0 {
        if current == 0 {
            changed.len() - 1
        } else {
            current - 1
        }
    } else {
        (current + 1) % changed.len()
    };
    model.viewer_diff_index = next;
    let target_path = changed[next].0.clone();
    match &model.viewer_reader {
        Some(RightReaderTarget::File {
            origin,
            mode: FileReaderMode::Source,
            ..
        }) => open_file_in_preview_from(model, target_path, *origin),
        Some(RightReaderTarget::File { origin, .. }) => {
            open_file_in_diff_from(model, target_path, *origin)
        }
        _ => open_file_in_diff(model, target_path),
    }
}

fn active_reader_line_count(model: &SessionUiModel) -> usize {
    match &model.viewer_reader {
        Some(RightReaderTarget::File {
            mode: FileReaderMode::Diff,
            ..
        }) => model
            .viewer
            .active_diff
            .as_ref()
            .map_or(0, |d| d.lines.len()),
        Some(RightReaderTarget::File {
            mode: FileReaderMode::Source,
            ..
        }) => model
            .viewer
            .active_preview
            .as_ref()
            .map_or(0, |p| p.lines.len()),
        Some(RightReaderTarget::Check { index }) => session_check_items(model)
            .get(*index)
            .map_or(0, |item| item.output.lines().count() + 1),
        None => 0,
    }
}

fn move_reader_line_selection(model: &mut SessionUiModel, delta: isize, extend: bool) {
    let count = active_reader_line_count(model);
    if count == 0 {
        return;
    }
    if matches!(model.viewer_reader, Some(RightReaderTarget::Check { .. })) {
        if delta < 0 {
            model.viewer_v_scroll = model
                .viewer_v_scroll
                .saturating_sub(u16::try_from(delta.unsigned_abs()).unwrap_or(1));
        } else {
            model.viewer_v_scroll = model
                .viewer_v_scroll
                .saturating_add(u16::try_from(delta).unwrap_or(1));
        }
        return;
    }
    let current = model
        .viewer_line_selection
        .unwrap_or_else(|| LineSelection::single(usize::from(model.viewer_v_scroll)));
    let next_active = if delta < 0 {
        current.active.saturating_sub(delta.unsigned_abs())
    } else {
        current
            .active
            .saturating_add(usize::try_from(delta).unwrap_or(0))
            .min(count - 1)
    };
    let next = if extend {
        LineSelection {
            anchor: current.anchor.min(count - 1),
            active: next_active,
        }
    } else {
        LineSelection::single(next_active)
    };
    model.viewer_line_selection = Some(next);
    let body_h = usize::from(model.size.1.saturating_sub(3).max(1));
    let scroll = usize::from(model.viewer_v_scroll);
    if next_active < scroll {
        model.viewer_v_scroll = u16::try_from(next_active).unwrap_or(0);
    } else if next_active >= scroll + body_h {
        model.viewer_v_scroll =
            u16::try_from(next_active.saturating_sub(body_h.saturating_sub(1))).unwrap_or(0);
    }
}

fn format_active_citation_token(model: &SessionUiModel) -> Option<String> {
    match &model.viewer_reader {
        Some(RightReaderTarget::File { path, mode, .. }) => {
            let line_range = model.viewer_line_selection.and_then(|sel| match mode {
                FileReaderMode::Source => model
                    .viewer
                    .active_preview
                    .as_ref()
                    .and_then(|p| sel.preview_line_range(p.lines.len())),
                FileReaderMode::Diff => model
                    .viewer
                    .active_diff
                    .as_ref()
                    .and_then(|d| sel.diff_line_range(&d.lines)),
            });
            Some(match line_range {
                Some((start, end)) if start == end => format!("@{path}:{start}"),
                Some((start, end)) => format!("@{path}:{start}-{end}"),
                None => format!("@{path}"),
            })
        }
        Some(RightReaderTarget::Check { .. }) => None,
        None => match model.right_pane_tab {
            RightPaneTab::Changes => merged_changed_files(model)
                .get(model.viewer_diff_index)
                .map(|(path, _, _)| format!("@{path}")),
            RightPaneTab::Files => model.viewer.tree.get(model.viewer_tree_index).map(|entry| {
                if entry.is_dir {
                    format!("@{}/", entry.path)
                } else {
                    format!("@{}", entry.path)
                }
            }),
        },
    }
}

fn cite_into_composer(model: &mut SessionUiModel) -> bool {
    let Some(token) = format_active_citation_token(model) else {
        return false;
    };
    let pos = cursor_byte_pos(&model.composer, model.composer_tail_offset);
    let needs_lead_space = pos > 0
        && !model.composer[..pos]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace);
    let mut payload = String::with_capacity(token.len() + 2);
    if needs_lead_space {
        payload.push(' ');
    }
    payload.push_str(&token);
    payload.push(' ');
    insert_editor_text_at_cursor(
        &mut model.composer,
        &mut model.composer_tail_offset,
        &payload,
        16 * 1024,
    );
    model.focus = SessionFocus::Composer;
    model.command_notice = None;
    model.status = format!("Cited {token} in composer");
    true
}

fn right_pane_visible(model: &SessionUiModel) -> bool {
    let area = app_rect(Rect::new(0, 0, model.size.0, model.size.1));
    model.right_pane_open && area.width >= 104 && area.height >= 12
}

fn adjust_right_pane_width(model: &mut SessionUiModel, delta: i16) {
    let area = app_rect(Rect::new(0, 0, model.size.0, model.size.1));
    if area.width < 104 {
        return;
    }
    let state = visual_state(model);
    let current = viewport_layout(area, state, model).right_pane.width;
    let base = if current > 0 { current } else { 30 };
    let max_right = area.width.saturating_sub(47).max(26);
    let next = if delta >= 0 {
        base.saturating_add(delta.unsigned_abs()).min(max_right)
    } else {
        base.saturating_sub(delta.unsigned_abs()).max(26)
    };
    model.right_pane_open = true;
    model.right_pane_width = Some(next);
}

#[must_use]
const fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

#[must_use]
fn clamped_rail_scroll(scroll: u16, body_rows: usize, total: usize) -> usize {
    if total <= body_rows || body_rows == 0 {
        0
    } else {
        usize::from(scroll).min(total - body_rows)
    }
}

fn active_right_pane_scroll_bounds(
    model: &SessionUiModel,
    layout: ViewportLayout,
) -> (usize, usize) {
    if model.viewer_reader.is_some() {
        let body_rows = usize::from(right_reader_body_rect(layout.right_pane).height);
        return (active_reader_line_count(model), body_rows);
    }
    if !model.viewer_manual_override
        && let Some(diff) = pending_permission_synthetic_diff(model)
    {
        let body_rows = usize::from(right_reader_body_rect(layout.right_pane).height);
        return (diff.lines.len(), body_rows);
    }
    let body_rows = usize::from(rail_body_rect(layout.right_pane).height);
    let total = match model.right_pane_tab {
        RightPaneTab::Files => model.viewer.tree.len(),
        RightPaneTab::Changes => {
            let changed = merged_changed_files(model);
            let checks = session_check_items(model);
            changes_rail_item_rows(changed.len(), checks.len()).len()
        }
    };
    (total, body_rows)
}

fn sync_rail_selection_into_view(model: &mut SessionUiModel) {
    let area = app_rect(Rect::new(0, 0, model.size.0, model.size.1));
    let layout = viewport_layout(area, visual_state(model), model);
    let body_rows = usize::from(rail_body_rect(layout.right_pane).height.max(1));
    let (visual_row, total) = match model.right_pane_tab {
        RightPaneTab::Files => {
            let total = model.viewer.tree.len();
            (model.viewer_tree_index.min(total.saturating_sub(1)), total)
        }
        RightPaneTab::Changes => {
            let changed = merged_changed_files(model);
            let checks = session_check_items(model);
            let row_map = changes_rail_item_rows(changed.len(), checks.len());
            let total_items = changed.len() + checks.len();
            let sel = model.viewer_diff_index.min(total_items.saturating_sub(1));
            let row = row_map
                .iter()
                .position(|slot| *slot == Some(sel))
                .unwrap_or(0);
            (row, row_map.len())
        }
    };
    let max_scroll = total.saturating_sub(body_rows);
    let cur = usize::from(model.viewer_v_scroll).min(max_scroll);
    let next = if visual_row < cur {
        visual_row
    } else if visual_row >= cur + body_rows {
        visual_row.saturating_sub(body_rows - 1)
    } else {
        cur
    };
    model.viewer_v_scroll = u16::try_from(next.min(max_scroll)).unwrap_or(u16::MAX);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveFloatTrayKind {
    Models,
    Sessions,
    Commands,
    Shortcuts,
    Slash,
    Files,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveFloatTrayGeometry {
    kind: ActiveFloatTrayKind,
    rect: Rect,
    item_start_y: u16,
    visible_items: usize,
    scroll_start: usize,
    total_items: usize,
}

#[allow(clippy::too_many_lines)]
fn active_float_tray_geometry(
    model: &SessionUiModel,
    visual_state: VisualState,
    layout: ViewportLayout,
) -> Option<ActiveFloatTrayGeometry> {
    if matches!(
        visual_state,
        VisualState::Permission | VisualState::Reconciliation
    ) {
        return None;
    }
    if model
        .selected_session()
        .is_some_and(session_blocks_overlays)
    {
        return None;
    }
    let anchor_top = if layout.queue_bar.height > 0 {
        layout.queue_bar.y
    } else {
        layout.composer.y
    };
    let cbox = composer_box_rect(layout);
    let composer_box = Rect::new(cbox.x, anchor_top, cbox.width, cbox.height);
    let stage_top = layout.transcript.y;
    let avail_h = composer_box.y.saturating_sub(stage_top);
    if avail_h < 3 || composer_box.width < 12 {
        return None;
    }

    let (kind, has_filter, total_items, selected_idx, visible_cap, max_rows): (
        ActiveFloatTrayKind,
        bool,
        usize,
        usize,
        usize,
        u16,
    ) = if let Some(picker) = model.model_picker.as_ref() {
        let len = filtered_model_options(model).len();
        (
            ActiveFloatTrayKind::Models,
            true,
            len,
            picker.index.min(len.saturating_sub(1)),
            6,
            12,
        )
    } else if model.session_picker {
        let len = filtered_sessions(model).len();
        (
            ActiveFloatTrayKind::Sessions,
            true,
            len,
            model.session_index.min(len.saturating_sub(1)),
            6,
            12,
        )
    } else if model.command_palette {
        let len = filtered_commands(model).len();
        (
            ActiveFloatTrayKind::Commands,
            true,
            len,
            model.command_index.min(len.saturating_sub(1)),
            8,
            12,
        )
    } else if model.help {
        (ActiveFloatTrayKind::Shortcuts, false, 6, 0, 6, 9)
    } else {
        let slash = slash_popup_suggestions(model);
        if slash.is_empty() {
            let files = file_mention_candidates(model);
            if files.is_empty() {
                return None;
            }
            let len = files.len();
            (
                ActiveFloatTrayKind::Files,
                false,
                len,
                model.file_mention_index.min(len.saturating_sub(1)),
                6,
                9,
            )
        } else {
            let len = slash.len();
            (
                ActiveFloatTrayKind::Slash,
                false,
                len,
                model.slash_index.min(len.saturating_sub(1)),
                6,
                9,
            )
        }
    };

    let scroll_start = rail_scroll_start(selected_idx, 0, visible_cap, total_items);
    let shown_rows = total_items.saturating_sub(scroll_start).min(visible_cap);
    let filter_u16 = u16::from(has_filter);
    let footer_u16 = u16::from(avail_h >= 5);
    let body_count = u16::try_from(shown_rows.max(1)).unwrap_or(max_rows);
    let desired_h = (2 + filter_u16 + body_count + footer_u16)
        .min(max_rows.max(4))
        .min(avail_h);
    let rect = Rect::new(
        composer_box.x,
        composer_box.y.saturating_sub(desired_h),
        composer_box.width,
        desired_h,
    );
    let inner_h = usize::from(rect.height.saturating_sub(2));
    let filter_rows = usize::from(has_filter && inner_h >= 2);
    let reserve_footer = usize::from(footer_u16 > 0 && inner_h > filter_rows + 1);
    let max_body = inner_h.saturating_sub(filter_rows + reserve_footer);
    let item_start_y = rect
        .y
        .saturating_add(1 + u16::try_from(filter_rows).unwrap_or(0));

    Some(ActiveFloatTrayGeometry {
        kind,
        rect,
        item_start_y,
        visible_items: shown_rows.min(max_body),
        scroll_start,
        total_items,
    })
}

fn has_inplace_safety_tray(model: &SessionUiModel, visual_state: VisualState) -> bool {
    let Some(session) = model.selected_session() else {
        return false;
    };
    match visual_state {
        VisualState::Permission => {
            matches!(
                session.pending,
                Some(SessionPendingRequest::Permission { .. })
            )
        }
        VisualState::Reconciliation => reconciliation_effect_id(model, session).is_some(),
        VisualState::Idle | VisualState::Active | VisualState::Complete => false,
    }
}

fn safety_tray_anchor(layout: ViewportLayout) -> (Rect, Rect) {
    let cbox = composer_box_rect(layout);
    let anchor_top = if layout.queue_bar.height > 0 {
        layout.queue_bar.y
    } else {
        layout.composer.y
    };
    let box_rect = Rect::new(cbox.x, anchor_top, cbox.width, cbox.height);
    let safety_anchor = if layout.app.height >= 12 && cbox.height >= 3 {
        Rect::new(cbox.x, cbox.bottom(), cbox.width, cbox.height)
    } else {
        box_rect
    };
    (box_rect, safety_anchor)
}

fn build_permission_tray_parts<'a>(
    model: &'a SessionUiModel,
    session: &'a SessionSnapshot,
    request_id: &'a str,
    description: &'a str,
    box_width: u16,
) -> (Vec<Line<'static>>, [KeyAction<'a>; 3]) {
    let theme = &model.theme;
    let perm = permission_presentation(session, request_id, description);
    let bg = theme.plane.elevated;
    let inner_w = usize::from(box_width.saturating_sub(4)).max(8);
    let mut body = vec![
        Line::from(vec![
            Span::styled(" ", Style::default().bg(bg)),
            Span::styled(perm.operation.clone(), theme.primary_on(bg, true)),
            Span::styled(glyph::SEP, theme.faint_on(bg)),
            Span::styled(
                clip_path_left(
                    &perm.target,
                    inner_w.saturating_sub(perm.operation.len() + 4),
                ),
                Style::default().fg(theme.syntax.inline_code).bg(bg),
            ),
        ]),
        Line::from(vec![
            Span::styled(" ", Style::default().bg(bg)),
            Span::styled(clip_to_width(&perm.scope, inner_w), theme.muted_on(bg)),
        ]),
    ];
    for dl in perm.diff_lines.iter().take(4) {
        body.push(Line::from(vec![
            Span::styled(" ", Style::default().bg(bg)),
            Span::styled(
                clip_to_width(&dl.text, inner_w),
                Style::default().fg(dl.color).bg(bg),
            ),
        ]));
    }
    let is_proc = pending_permission_tool_name(session, request_id).as_deref() == Some("process");
    let auto_label = if is_proc { "Full-auto" } else { "Auto-edit" };
    let chip_state = |idx: usize| {
        if model.permission_focus == Some(idx) {
            ActionState::Focused
        } else {
            ActionState::Rest
        }
    };
    let actions = [
        KeyAction {
            key: "y",
            label: "Allow once",
            variant: ActionVariant::Primary,
            state: chip_state(0),
        },
        KeyAction {
            key: "a",
            label: auto_label,
            variant: ActionVariant::Subtle,
            state: chip_state(1),
        },
        KeyAction {
            key: "n",
            label: "Deny",
            variant: ActionVariant::Danger,
            state: chip_state(2),
        },
    ];
    (body, actions)
}

fn build_reconciliation_tray_parts<'a>(
    model: &'a SessionUiModel,
    session: &'a SessionSnapshot,
    effect_id: &'a EffectId,
    box_width: u16,
) -> (Vec<Line<'static>>, Vec<KeyAction<'a>>) {
    let theme = &model.theme;
    let bg = theme.plane.elevated;
    let inner_w = usize::from(box_width.saturating_sub(4)).max(8);
    let open = model
        .reconciliation_confirmation
        .as_ref()
        .is_some_and(|(sid, _)| *sid == session.session_id);
    let body = vec![
        Line::from(vec![
            Span::styled(" Effect ", theme.muted_on(bg)),
            Span::styled(
                clip_to_width(effect_id.as_str(), inner_w.saturating_sub(8)),
                theme.primary_on(bg, true),
            ),
        ]),
        Line::from(Span::styled(
            " Outcome unknown — never inferred as succeeded.",
            Style::default().fg(theme.accent.caution).bg(bg),
        )),
    ];
    let actions = if open {
        vec![
            KeyAction {
                key: "Ctrl+A",
                label: "Confirm failed",
                variant: ActionVariant::Danger,
                state: ActionState::Focused,
            },
            KeyAction {
                key: "Esc",
                label: "Cancel",
                variant: ActionVariant::Subtle,
                state: ActionState::Rest,
            },
        ]
    } else {
        vec![KeyAction {
            key: "Ctrl+R",
            label: "Review",
            variant: ActionVariant::Primary,
            state: ActionState::Rest,
        }]
    };
    (body, actions)
}

fn active_safety_tray_layout(
    model: &SessionUiModel,
    visual_state: VisualState,
    layout: ViewportLayout,
) -> Option<SafetyTrayLayout> {
    let session = model.selected_session()?;
    let (box_rect, safety_anchor) = safety_tray_anchor(layout);
    let stage_top = layout.transcript.y;
    match visual_state {
        VisualState::Permission => {
            let SessionPendingRequest::Permission {
                request_id,
                description,
                ..
            } = session.pending.as_ref()?
            else {
                return None;
            };
            let (body, actions) = build_permission_tray_parts(
                model,
                session,
                request_id,
                description,
                box_rect.width,
            );
            SafetyTray {
                kind: SafetyKind::Approval,
                body_lines: body,
                actions: &actions,
                trailing_note: None,
            }
            .layout(safety_anchor, stage_top, &model.theme)
        }
        VisualState::Reconciliation => {
            let effect_id = reconciliation_effect_id(model, session)?;
            let (body, actions) =
                build_reconciliation_tray_parts(model, session, &effect_id, box_rect.width);
            SafetyTray {
                kind: SafetyKind::Reconcile,
                body_lines: body,
                actions: &actions,
                trailing_note: None,
            }
            .layout(safety_anchor, stage_top, &model.theme)
        }
        VisualState::Idle | VisualState::Active | VisualState::Complete => None,
    }
}

fn step_permission_focus(model: &mut SessionUiModel, forward: bool) {
    model.permission_focus = Some(if forward {
        match model.permission_focus {
            None | Some(2) => 0,
            Some(idx) => idx + 1,
        }
    } else {
        match model.permission_focus {
            None | Some(0) => 2,
            Some(idx) => idx - 1,
        }
    });
}

fn is_permission_confirm_key(key: KeyEvent, plain_or_shift: bool) -> bool {
    let enter_mods_ok = !key.modifiers.intersects(
        KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META,
    );
    (key.code == KeyCode::Enter && enter_mods_ok)
        || (plain_or_shift && matches!(key.code, KeyCode::Char(' ' | '\r' | '\n' | '\u{3000}')))
        || (key.modifiers == KeyModifiers::CONTROL && matches!(key.code, KeyCode::Char('j' | 'm')))
}

fn dispatch_permission_choice(
    model: &mut SessionUiModel,
    session: &SessionSnapshot,
    request_id: &str,
    choice: usize,
) -> Vec<SessionUiAction> {
    match choice {
        0 => vec![SessionUiAction::ResolvePermission {
            session_id: session.session_id,
            request_id: request_id.to_owned(),
            allow: true,
        }],
        1 => {
            let is_process =
                pending_permission_tool_name(session, request_id).as_deref() == Some("process");
            let next_mode = if is_process {
                latte_core::PermissionMode::FullAuto
            } else {
                latte_core::PermissionMode::AutoEdit
            };
            let (change_id, expected_permission_mode_version) =
                set_model_permission_mode(model, next_mode);
            vec![
                SessionUiAction::SetPermissionMode {
                    change_id,
                    session_id: Some(session.session_id),
                    expected_permission_mode_version,
                    mode: next_mode,
                },
                SessionUiAction::ResolvePermission {
                    session_id: session.session_id,
                    request_id: request_id.to_owned(),
                    allow: true,
                },
            ]
        }
        _ => vec![SessionUiAction::ResolvePermission {
            session_id: session.session_id,
            request_id: request_id.to_owned(),
            allow: false,
        }],
    }
}

fn try_reduce_safety_tray_click(
    model: &mut SessionUiModel,
    visual_state: VisualState,
    layout: ViewportLayout,
    mouse: MouseEvent,
) -> Option<Vec<SessionUiAction>> {
    let geo = active_safety_tray_layout(model, visual_state, layout)?;
    if !rect_contains(geo.rect, mouse.column, mouse.row) {
        return None;
    }
    model.focus = SessionFocus::Composer;
    let clicked_idx = geo
        .action_hitboxes
        .iter()
        .position(|hb| rect_contains(*hb, mouse.column, mouse.row));
    let Some(idx) = clicked_idx else {
        return Some(Vec::new());
    };
    let session = model.selected_session()?.clone();
    match visual_state {
        VisualState::Permission => {
            let SessionPendingRequest::Permission { request_id, .. } = session.pending.as_ref()?
            else {
                return Some(Vec::new());
            };
            if model.authority_enabled()
                && model.permission_was_rendered(session.session_id, request_id)
            {
                return Some(dispatch_permission_choice(model, &session, request_id, idx));
            }
            Some(Vec::new())
        }
        VisualState::Reconciliation => {
            let open = model
                .reconciliation_confirmation
                .as_ref()
                .is_some_and(|(sid, _)| *sid == session.session_id);
            let key_ev = match (open, idx) {
                (true, 0) => KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
                (true, _) => KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                (false, _) => KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            };
            Some(reduce_key(model, key_ev))
        }
        VisualState::Idle | VisualState::Active | VisualState::Complete => None,
    }
}

fn try_reduce_float_tray_click(
    model: &mut SessionUiModel,
    tray: ActiveFloatTrayGeometry,
    layout: ViewportLayout,
    mouse: MouseEvent,
) -> Option<Vec<SessionUiAction>> {
    if rect_contains(tray.rect, mouse.column, mouse.row) {
        if tray.kind == ActiveFloatTrayKind::Shortcuts {
            model.help = false;
            return Some(Vec::new());
        }
        if tray.total_items > 0
            && mouse.row >= tray.item_start_y
            && usize::from(mouse.row - tray.item_start_y) < tray.visible_items
        {
            let target_idx = (tray.scroll_start + usize::from(mouse.row - tray.item_start_y))
                .min(tray.total_items - 1);
            match tray.kind {
                ActiveFloatTrayKind::Models => {
                    if let Some(picker) = model.model_picker.as_mut() {
                        picker.index = target_idx;
                    }
                }
                ActiveFloatTrayKind::Sessions => model.session_index = target_idx,
                ActiveFloatTrayKind::Commands => model.command_index = target_idx,
                ActiveFloatTrayKind::Slash => model.slash_index = target_idx,
                ActiveFloatTrayKind::Files => model.file_mention_index = target_idx,
                ActiveFloatTrayKind::Shortcuts => {}
            }
            return Some(reduce_key(
                model,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            ));
        }
        return Some(Vec::new());
    }
    if mouse.row < layout.composer.y {
        return Some(reduce_key(
            model,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        ));
    }
    None
}

fn render_offscreen_buffer(model: &SessionUiModel) -> ratatui::buffer::Buffer {
    let w = model.size.0.max(1);
    let h = model.size.1.max(1);
    let mut term =
        Terminal::new(ratatui::backend::TestBackend::new(w, h)).expect("TestBackend is infallible");
    let _ = term.draw(|frame| render(frame, model));
    term.backend().buffer().clone()
}

fn extract_selected_text(model: &SessionUiModel, sel: ScreenTextSelection) -> String {
    let buf = render_offscreen_buffer(model);
    let bounds = sel.bounds.intersection(buf.area);
    if bounds.width == 0 || bounds.height == 0 {
        return String::new();
    }
    let ((start_x, start_y), (end_x, end_y)) = sel.ordered_endpoints();
    let min_y = start_y.max(bounds.y);
    let max_y = end_y.min(bounds.bottom().saturating_sub(1));
    if min_y > max_y {
        return String::new();
    }
    let mut out_lines = Vec::with_capacity(usize::from(max_y - min_y + 1));
    for y in min_y..=max_y {
        let row_x0 = if y == start_y {
            start_x.clamp(bounds.x, bounds.right() - 1)
        } else {
            bounds.x
        };
        let row_x1 = if y == end_y {
            end_x.clamp(bounds.x, bounds.right() - 1)
        } else {
            bounds.right() - 1
        };
        if row_x0 > row_x1 {
            continue;
        }
        let mut line = String::new();
        let mut x = row_x0;
        while x <= row_x1 {
            let sym = buf[(x, y)].symbol();
            line.push_str(sym);
            let step = u16::try_from(display_width(sym).max(1)).unwrap_or(1);
            x = x.saturating_add(step);
        }
        out_lines.push(line.trim_end_matches(' ').to_owned());
    }
    out_lines.join("\n")
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TranscriptClickTarget {
    LoadOlderHistory,
    ToolsGlobal,
    Action(String),
    Thinking(String),
}

fn session_has_loadable_older_history(model: &SessionUiModel, session: &SessionSnapshot) -> bool {
    if session.transcript.has_more {
        return true;
    }
    let first_seq = session
        .transcript
        .entries
        .first()
        .map_or(1, |entry| entry.sequence);
    first_seq > 1
        && !model
            .older_transcript_exhausted
            .contains(&session.session_id)
        && session
            .transcript
            .entries
            .iter()
            .any(|entry| entry.kind == TranscriptKind::CompactSummary)
}

fn preserve_loaded_older_transcript_prefixes(
    previous: &[SessionSnapshot],
    incoming: &mut [SessionSnapshot],
    exhausted: &mut BTreeSet<SessionId>,
) {
    for next in incoming {
        let Some(incoming_first_seq) = next.transcript.entries.first().map(|entry| entry.sequence)
        else {
            continue;
        };
        if incoming_first_seq <= 1 && !next.transcript.has_more {
            continue;
        }
        let Some(prev) = previous
            .iter()
            .find(|candidate| candidate.session_id == next.session_id)
        else {
            continue;
        };
        let Some(prev_max_seq) = prev.transcript.entries.last().map(|entry| entry.sequence) else {
            continue;
        };
        // Only stitch the loaded prefix when `prev` overlaps or is strictly
        // contiguous with `incoming_first_seq`. If a long disconnect advanced
        // the server's bounded tail past `prev_max_seq + 1`, stitching would
        // silently drop the missing middle sequences and misreport `has_more`.
        if prev_max_seq.saturating_add(1) < incoming_first_seq {
            exhausted.remove(&next.session_id);
            continue;
        }
        let mut older_prefix: Vec<TranscriptEntry> = prev
            .transcript
            .entries
            .iter()
            .filter(|entry| entry.sequence < incoming_first_seq)
            .cloned()
            .collect();
        if !older_prefix.is_empty() {
            older_prefix.append(&mut next.transcript.entries);
            next.transcript.entries = older_prefix;
            next.transcript.has_more = prev.transcript.has_more;
        }
    }
}

fn trigger_older_transcript_load(model: &mut SessionUiModel) -> Vec<SessionUiAction> {
    if !model.authority_enabled() || model.loading_older_transcript.is_some() {
        return Vec::new();
    }
    let Some(session) = model.selected_session() else {
        return Vec::new();
    };
    if !session_has_loadable_older_history(model, session) {
        return Vec::new();
    }
    let Some(oldest_seq) = session
        .transcript
        .entries
        .first()
        .map(|entry| entry.sequence)
        .filter(|&seq| seq > 1)
    else {
        return Vec::new();
    };
    let session_id = session.session_id;
    model.loading_older_transcript = Some((session_id, oldest_seq));
    vec![SessionUiAction::LoadOlderTranscript {
        session_id,
        before_sequence: oldest_seq,
    }]
}

fn maybe_load_older_transcript_near_top(model: &mut SessionUiModel) -> Vec<SessionUiAction> {
    if !model.authority_enabled() || model.loading_older_transcript.is_some() {
        return Vec::new();
    }
    let has_more = model
        .selected_session()
        .is_some_and(|session| session_has_loadable_older_history(model, session));
    if !has_more {
        return Vec::new();
    }
    let area = Rect::new(0, 0, model.size.0, model.size.1);
    let state = visual_state(model);
    let layout = viewport_layout(area, state, model);
    let t_rect = transcript_content_rect(layout);
    if t_rect.width == 0 || t_rect.height == 0 {
        return trigger_older_transcript_load(model);
    }
    let (lines, _) = build_transcript_lines(model, t_rect.width);
    let maximum_top_offset = lines.len().saturating_sub(usize::from(t_rect.height));
    let rows_above_tail = usize::from(model.scroll).min(maximum_top_offset);
    let top_offset = maximum_top_offset.saturating_sub(rows_above_tail);
    if top_offset <= 16 {
        trigger_older_transcript_load(model)
    } else {
        Vec::new()
    }
}

fn transcript_click_target_at_row(
    model: &SessionUiModel,
    bounds: Rect,
    row: u16,
) -> Option<TranscriptClickTarget> {
    if bounds.width == 0 || bounds.height == 0 || row < bounds.y || row >= bounds.bottom() {
        return None;
    }
    let (lines, targets) = build_transcript_lines(model, bounds.width);
    let maximum_top_offset = lines.len().saturating_sub(usize::from(bounds.height));
    let rows_above_tail = usize::from(model.scroll).min(maximum_top_offset);
    let top_offset = maximum_top_offset.saturating_sub(rows_above_tail);
    let line_index = top_offset.saturating_add(usize::from(row - bounds.y));
    targets.get(&line_index).cloned()
}

fn whisper_bar_token_key(
    model: &SessionUiModel,
    state: VisualState,
    layout: ViewportLayout,
    column: u16,
) -> Option<KeyEvent> {
    if matches!(state, VisualState::Permission | VisualState::Reconciliation) {
        return None;
    }
    let (_, right_text) = composer_meta_for_width(model, state, layout.center.width);
    if right_text.is_empty() {
        return None;
    }
    let cbox = composer_box_rect(layout);
    let right_w = u16::try_from(display_width(&right_text)).unwrap_or(0);
    if right_w == 0 || right_w > cbox.width {
        return None;
    }
    let right_start = cbox.right().saturating_sub(right_w);
    for (token, key_ev) in [
        (
            "^P commands",
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        ),
        (
            "Shift+Tab mode",
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        ),
        (
            "^S sessions",
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        ),
        (
            "^C interrupt",
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ),
        (
            "^O details",
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        ),
        (
            "Ctrl+R refresh",
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        ),
    ] {
        if let Some(byte_idx) = right_text.find(token) {
            let prefix_w = u16::try_from(display_width(&right_text[..byte_idx])).unwrap_or(0);
            let token_w = u16::try_from(display_width(token)).unwrap_or(0);
            let x0 = right_start.saturating_add(prefix_w);
            let x1 = x0.saturating_add(token_w);
            if column >= x0 && column < x1 {
                return Some(key_ev);
            }
        }
    }
    None
}

#[allow(clippy::too_many_lines)]
fn reduce_mouse(model: &mut SessionUiModel, mouse: MouseEvent) -> Vec<SessionUiAction> {
    let area = app_rect(Rect::new(0, 0, model.size.0, model.size.1));
    let state = visual_state(model);
    let layout = viewport_layout(area, state, model);
    let in_right_pane = rect_contains(layout.right_pane, mouse.column, mouse.row);

    match mouse.kind {
        MouseEventKind::ScrollUp => {
            if in_right_pane {
                if model.viewer_reader.is_some()
                    || pending_permission_synthetic_diff(model).is_none()
                {
                    model.viewer_manual_override = true;
                }
                if mouse.modifiers.contains(KeyModifiers::SHIFT) {
                    model.viewer_h_scroll = model.viewer_h_scroll.saturating_sub(4);
                } else {
                    let (total, body_rows) = active_right_pane_scroll_bounds(model, layout);
                    if total == 0 {
                        model.viewer_v_scroll = model.viewer_v_scroll.saturating_sub(3);
                    } else {
                        let cur = clamped_rail_scroll(model.viewer_v_scroll, body_rows, total);
                        model.viewer_v_scroll = u16::try_from(cur.saturating_sub(3)).unwrap_or(0);
                    }
                }
            } else if let Some(tray) = active_float_tray_geometry(model, state, layout)
                && rect_contains(tray.rect, mouse.column, mouse.row)
            {
                return reduce_key(model, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
            } else {
                model.scroll = model.scroll.saturating_add(3);
                return maybe_load_older_transcript_near_top(model);
            }
        }
        MouseEventKind::ScrollDown => {
            if in_right_pane {
                if model.viewer_reader.is_some()
                    || pending_permission_synthetic_diff(model).is_none()
                {
                    model.viewer_manual_override = true;
                }
                if mouse.modifiers.contains(KeyModifiers::SHIFT) {
                    model.viewer_h_scroll = model.viewer_h_scroll.saturating_add(4);
                } else {
                    let (total, body_rows) = active_right_pane_scroll_bounds(model, layout);
                    if total == 0 {
                        model.viewer_v_scroll = model.viewer_v_scroll.saturating_add(3);
                    } else {
                        let max_scroll = total.saturating_sub(body_rows);
                        let cur = usize::from(model.viewer_v_scroll).min(max_scroll);
                        model.viewer_v_scroll =
                            u16::try_from((cur + 3).min(max_scroll)).unwrap_or(u16::MAX);
                    }
                }
            } else if let Some(tray) = active_float_tray_geometry(model, state, layout)
                && rect_contains(tray.rect, mouse.column, mouse.row)
            {
                return reduce_key(model, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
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
            model.text_selection = None;

            // 1. Start dragging the 1ch vertical split divider (with +/-1 col forgiveness).
            if let Some(div_x) = layout.divider_x
                && mouse.column.abs_diff(div_x) <= 1
                && mouse.row >= area.y
                && mouse.row < area.bottom()
            {
                model.dragging_split = true;
                return Vec::new();
            }

            // 2. Left Stage clicks: SafetyTray/FloatTray, HeaderBar `^B Pane «`, Composer, WhisperBar, Transcript.
            if !in_right_pane {
                if let Some(actions) = try_reduce_safety_tray_click(model, state, layout, mouse) {
                    return actions;
                }
                if let Some(tray) = active_float_tray_geometry(model, state, layout)
                    && let Some(actions) = try_reduce_float_tray_click(model, tray, layout, mouse)
                {
                    return actions;
                }
                if mouse.row == layout.header.y
                    && !model.right_pane_open
                    && area.width >= 104
                    && mouse.column >= area.right().saturating_sub(15)
                {
                    model.right_pane_open = true;
                    if !model.viewer.initialized {
                        let request_id = model.viewer.begin_refresh();
                        return vec![SessionUiAction::ViewerRefresh { request_id }];
                    }
                    return Vec::new();
                }
                let cbox = composer_box_rect(layout);
                if mouse.row >= cbox.y && mouse.row < cbox.bottom() {
                    model.focus = SessionFocus::Composer;
                    return Vec::new();
                }
                if mouse.row >= cbox.bottom() && mouse.row < layout.composer.bottom() {
                    model.focus = SessionFocus::Composer;
                    if let Some(key_ev) = whisper_bar_token_key(model, state, layout, mouse.column)
                    {
                        return reduce_key(model, key_ev);
                    }
                    return Vec::new();
                }
                let t_rect = transcript_content_rect(layout);
                if rect_contains(t_rect, mouse.column, mouse.row) {
                    model.text_selection = Some(ScreenTextSelection {
                        bounds: t_rect,
                        anchor: (mouse.column, mouse.row),
                        active: (mouse.column, mouse.row),
                        dragging: true,
                    });
                }
                return Vec::new();
            }

            // 3. Right Workspace Pane clicks (`30%` Index Rail vs `54%` Drilled-Down Reader).
            model.viewer_manual_override = true;
            model.focus = SessionFocus::RightPane;
            if let Some(reader) = model.viewer_reader.clone() {
                if mouse.row == layout.right_pane.y {
                    let hits = right_reader_breadcrumb_hitboxes(model, &reader, layout.right_pane);
                    if hits
                        .hide
                        .is_some_and(|r| mouse.column >= r.x && mouse.column < r.right())
                    {
                        model.right_pane_open = false;
                        model.focus = SessionFocus::Composer;
                        return Vec::new();
                    }
                    if hits
                        .back
                        .is_some_and(|r| mouse.column >= r.x && mouse.column < r.right())
                    {
                        close_right_reader(model);
                        return Vec::new();
                    }
                    if hits
                        .prev
                        .is_some_and(|r| mouse.column >= r.x && mouse.column < r.right())
                    {
                        return step_reader_changed_file(model, -1);
                    }
                    if hits
                        .next
                        .is_some_and(|r| mouse.column >= r.x && mouse.column < r.right())
                    {
                        return step_reader_changed_file(model, 1);
                    }
                    if let RightReaderTarget::File { path, origin, .. } = reader {
                        for (seg_idx, rect) in hits.segmented.items.iter().enumerate() {
                            if mouse.column >= rect.x && mouse.column < rect.right() {
                                return if seg_idx == 0 {
                                    open_file_in_diff_from(model, path, origin)
                                } else {
                                    open_file_in_preview_from(model, path, origin)
                                };
                            }
                        }
                    }
                    return Vec::new();
                }
                // Reader bottom WhisperBar (`@ cite ...` on left, `Esc rail` on right).
                if layout.right_pane.height >= 4
                    && mouse.row == layout.right_pane.bottom().saturating_sub(1)
                {
                    if mouse.column >= layout.right_pane.right().saturating_sub(10) {
                        close_right_reader(model);
                    } else if mouse.column < layout.right_pane.x + layout.right_pane.width / 2
                        && matches!(reader, RightReaderTarget::File { .. })
                    {
                        let _ = cite_into_composer(model);
                    }
                    return Vec::new();
                }
                // Reader body click: select line (or Shift+Click range); gutter cites `@path:line`, body drags text!
                let r_body = right_reader_body_rect(layout.right_pane);
                if rect_contains(r_body, mouse.column, mouse.row) {
                    let gutter_cols = active_reader_gutter_cols(model, r_body.width);
                    let gutter_right = r_body.x.saturating_add(gutter_cols);
                    if matches!(reader, RightReaderTarget::File { .. }) {
                        let count = active_reader_line_count(model);
                        if count > 0 {
                            let max_scroll = count.saturating_sub(usize::from(r_body.height));
                            let top = usize::from(model.viewer_v_scroll).min(max_scroll);
                            let clicked_idx =
                                (top + usize::from(mouse.row - r_body.y)).min(count - 1);
                            let next_sel = if mouse.modifiers.contains(KeyModifiers::SHIFT)
                                && let Some(prev) = model.viewer_line_selection
                            {
                                LineSelection {
                                    anchor: prev.anchor.min(count - 1),
                                    active: clicked_idx,
                                }
                            } else {
                                LineSelection::single(clicked_idx)
                            };
                            model.viewer_line_selection = Some(next_sel);
                            if mouse.column < gutter_right {
                                let _ = cite_into_composer(model);
                                return Vec::new();
                            }
                        }
                    }
                    if mouse.column >= gutter_right && r_body.width > gutter_cols {
                        model.text_selection = Some(ScreenTextSelection {
                            bounds: Rect::new(
                                gutter_right,
                                r_body.y,
                                r_body.width - gutter_cols,
                                r_body.height,
                            ),
                            anchor: (mouse.column, mouse.row),
                            active: (mouse.column, mouse.row),
                            dragging: true,
                        });
                    }
                }
                return Vec::new();
            }

            // Index Rail row 0: `TabStrip` (`Changes` | `Files` ··· `↻` | `»`).
            if mouse.row == layout.right_pane.y {
                let hitboxes = right_pane_tab_hitboxes(model, layout.right_pane);
                for (act_idx, rect) in hitboxes.trailing_actions.iter().enumerate() {
                    if mouse.column >= rect.x && mouse.column < rect.right() {
                        if act_idx == 0 {
                            let request_id = model.viewer.begin_refresh();
                            set_notice(model, "Refreshing workspace changes and files");
                            return vec![SessionUiAction::ViewerRefresh { request_id }];
                        }
                        model.right_pane_open = false;
                        model.focus = SessionFocus::Composer;
                        return Vec::new();
                    }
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

            // Index Rail bottom WhisperBar (`Elastic`/`Pinned 50%` on left, `^] focus · ^B hide` on right).
            if layout.right_pane.height >= 5
                && mouse.row == layout.right_pane.bottom().saturating_sub(1)
            {
                if mouse.column >= layout.right_pane.right().saturating_sub(9) {
                    model.right_pane_open = false;
                    model.focus = SessionFocus::Composer;
                } else if mouse.column >= layout.right_pane.right().saturating_sub(19) {
                    model.focus = SessionFocus::Composer;
                } else {
                    model.right_pane_pinned = !model.right_pane_pinned;
                    model.right_pane_width = None;
                }
                return Vec::new();
            }

            // Index Rail body rows (`rail_body_rect`).
            let body = rail_body_rect(layout.right_pane);
            if !rect_contains(body, mouse.column, mouse.row) {
                return Vec::new();
            }
            let rel_row = usize::from(mouse.row - body.y);
            let body_rows = usize::from(body.height);
            match model.right_pane_tab {
                RightPaneTab::Files => {
                    let total = model.viewer.tree.len();
                    let start = clamped_rail_scroll(model.viewer_v_scroll, body_rows, total);
                    let idx = start + rel_row;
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
                RightPaneTab::Changes => {
                    let changed = merged_changed_files(model);
                    let checks = session_check_items(model);
                    let row_map = changes_rail_item_rows(changed.len(), checks.len());
                    let start =
                        clamped_rail_scroll(model.viewer_v_scroll, body_rows, row_map.len());
                    if let Some(Some(item_idx)) = row_map.get(start + rel_row).copied() {
                        model.viewer_diff_index = item_idx;
                        if item_idx < changed.len() {
                            return open_file_in_diff(model, changed[item_idx].0.clone());
                        }
                        open_check_in_reader(model, item_idx - changed.len());
                    }
                }
            }
        }
        MouseEventKind::Drag(MouseButton::Left) if model.dragging_split => {
            if area.width >= 104 {
                let desired_right = area.right().saturating_sub(mouse.column.saturating_add(1));
                let max_right = area.width.saturating_sub(47).max(26);
                model.right_pane_width = Some(desired_right.clamp(26, max_right));
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if let Some(sel) = model.text_selection.as_mut()
                && sel.dragging
                && sel.bounds.width > 0
                && sel.bounds.height > 0
            {
                let cx = mouse
                    .column
                    .clamp(sel.bounds.x, sel.bounds.right().saturating_sub(1));
                let cy = mouse
                    .row
                    .clamp(sel.bounds.y, sel.bounds.bottom().saturating_sub(1));
                sel.active = (cx, cy);
            }
        }
        MouseEventKind::Up(_) => {
            model.dragging_split = false;
            if let Some(mut sel) = model.text_selection.take() {
                sel.dragging = false;
                if sel.anchor == sel.active {
                    let t_rect = transcript_content_rect(layout);
                    if sel.bounds == t_rect
                        && let Some(target) =
                            transcript_click_target_at_row(model, t_rect, sel.anchor.1)
                    {
                        match target {
                            TranscriptClickTarget::LoadOlderHistory => {
                                return trigger_older_transcript_load(model);
                            }
                            TranscriptClickTarget::ToolsGlobal => {
                                model.tools_expanded = !model.tools_expanded;
                                model.expanded_actions.clear();
                            }
                            TranscriptClickTarget::Action(key) => {
                                if !model.expanded_actions.remove(&key) {
                                    model.expanded_actions.insert(key);
                                }
                            }
                            TranscriptClickTarget::Thinking(key) => {
                                if !model.toggled_thinking.remove(&key) {
                                    model.toggled_thinking.insert(key);
                                }
                            }
                        }
                    }
                } else {
                    let extracted = extract_selected_text(model, sel);
                    if !extracted.trim().is_empty() {
                        let chars = extracted.chars().count();
                        model.pending_clipboard_text = Some(extracted);
                        set_notice(model, format!("Copied {chars} chars to clipboard"));
                    }
                }
            }
        }
        _ => {}
    }
    Vec::new()
}

fn rail_scroll_start(selected: usize, scroll: usize, body_rows: usize, total: usize) -> usize {
    if total <= body_rows || body_rows == 0 {
        0
    } else if selected >= scroll + body_rows {
        selected.saturating_sub(body_rows - 1)
    } else {
        scroll.min(selected).min(total - body_rows)
    }
}

/// Maps each visual line in the `Changes` rail to `Some(item_index)` (`0..changes`
/// for changed files, `changes..changes+checks` for check rows) or `None` for blank
/// spacer / `Checks` section heading rows.
fn changes_rail_item_rows(changes_len: usize, checks_len: usize) -> Vec<Option<usize>> {
    let mut map = Vec::new();
    for i in 0..changes_len {
        map.push(Some(i));
    }
    if checks_len > 0 {
        if changes_len > 0 {
            map.push(None);
        }
        map.push(None); // SectionLabel("Checks")
        for j in 0..checks_len {
            map.push(Some(changes_len + j));
        }
    }
    map
}

#[allow(clippy::too_many_lines)]
fn reduce_key_at(model: &mut SessionUiModel, key: KeyEvent, now: Instant) -> Vec<SessionUiAction> {
    if key.kind == KeyEventKind::Release {
        return Vec::new();
    }
    model.text_selection = None;
    if key.code == KeyCode::F(10)
        || (key.code == KeyCode::Char('q') && key.modifiers == KeyModifiers::CONTROL)
    {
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
    if key.code == KeyCode::Char('y') && key.modifiers == KeyModifiers::CONTROL {
        model.mouse_capture_enabled = !model.mouse_capture_enabled;
        set_notice(
            model,
            if model.mouse_capture_enabled {
                "Mouse: UI click & scroll enabled (Ctrl+Y for native select)"
            } else {
                "Mouse: native terminal select enabled (Ctrl+Y for UI mouse)"
            },
        );
        return Vec::new();
    }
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
                let plain_or_shift = !key.modifiers.intersects(
                    KeyModifiers::CONTROL
                        | KeyModifiers::ALT
                        | KeyModifiers::SUPER
                        | KeyModifiers::HYPER
                        | KeyModifiers::META,
                );
                if key.code == KeyCode::Esc
                    || (plain_or_shift
                        && matches!(
                            key.code,
                            KeyCode::Char(
                                'd' | 'D' | 'n' | 'N' | '3' | 'ｄ' | 'Ｄ' | 'ｎ' | 'Ｎ' | '３'
                            )
                        ))
                {
                    return dispatch_permission_choice(model, &session, request_id, 2);
                }
                if (key.code == KeyCode::Char('a') && key.modifiers == KeyModifiers::CONTROL)
                    || (plain_or_shift
                        && matches!(
                            key.code,
                            KeyCode::Char('y' | 'Y' | '1' | 'ｙ' | 'Ｙ' | '１')
                        ))
                {
                    return dispatch_permission_choice(model, &session, request_id, 0);
                }
                if plain_or_shift
                    && matches!(
                        key.code,
                        KeyCode::Char('a' | 'A' | '2' | 'ａ' | 'Ａ' | '２')
                    )
                {
                    return dispatch_permission_choice(model, &session, request_id, 1);
                }
                let alt_only = key.modifiers == KeyModifiers::ALT;
                if matches!(key.code, KeyCode::PageUp) || (alt_only && key.code == KeyCode::Up) {
                    let step = if key.code == KeyCode::PageUp { 10 } else { 3 };
                    model.viewer_v_scroll = model.viewer_v_scroll.saturating_sub(step);
                    return Vec::new();
                }
                if matches!(key.code, KeyCode::PageDown) || (alt_only && key.code == KeyCode::Down)
                {
                    if let Some(diff) = pending_permission_synthetic_diff(model) {
                        let max_scroll =
                            u16::try_from(diff.lines.len().saturating_sub(1)).unwrap_or(u16::MAX);
                        let step = if key.code == KeyCode::PageDown { 10 } else { 3 };
                        model.viewer_v_scroll =
                            model.viewer_v_scroll.saturating_add(step).min(max_scroll);
                    }
                    return Vec::new();
                }
                if alt_only && key.code == KeyCode::Left {
                    model.viewer_h_scroll = model.viewer_h_scroll.saturating_sub(6);
                    return Vec::new();
                }
                if alt_only && key.code == KeyCode::Right {
                    model.viewer_h_scroll = model.viewer_h_scroll.saturating_add(6);
                    return Vec::new();
                }
                if (!alt_only && matches!(key.code, KeyCode::Left | KeyCode::Up))
                    || key.code == KeyCode::BackTab
                    || (key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT))
                    || (plain_or_shift
                        && matches!(
                            key.code,
                            KeyCode::Char('h' | 'H' | 'k' | 'K' | 'ｈ' | 'Ｈ' | 'ｋ' | 'Ｋ')
                        ))
                {
                    step_permission_focus(model, false);
                    return Vec::new();
                }
                if (!alt_only && matches!(key.code, KeyCode::Right | KeyCode::Down))
                    || key.code == KeyCode::Tab
                    || (plain_or_shift
                        && matches!(
                            key.code,
                            KeyCode::Char('l' | 'L' | 'j' | 'J' | 'ｌ' | 'Ｌ' | 'ｊ' | 'Ｊ')
                        ))
                {
                    step_permission_focus(model, true);
                    return Vec::new();
                }
                // `Enter` is strictly inert until the user has explicitly selected an
                // option (`AGENTS.md` — Enter never implicitly approves), and once an
                // option is selected every Enter/Return/Space variant confirms it.
                if is_permission_confirm_key(key, plain_or_shift)
                    && let Some(choice) = model.permission_focus
                {
                    return dispatch_permission_choice(model, &session, request_id, choice);
                }
            }
            // Permission owns the entire event. Untouched Enter, printable characters,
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
    if key.code == KeyCode::Char('p') && key.modifiers == KeyModifiers::CONTROL {
        model.command_palette = true;
        model.command_index = 0;
        model.command_query.clear();
        model.command_filter_active = false;
        model.help = false;
        return Vec::new();
    }
    if key.code == KeyCode::Char('s') && key.modifiers == KeyModifiers::CONTROL {
        model.help = false;
        return dispatch_builtin(model, BuiltinCommand::Sessions, String::new());
    }
    if key.code == KeyCode::Char('k') && key.modifiers == KeyModifiers::CONTROL {
        model.help = false;
        return dispatch_builtin(model, BuiltinCommand::Model, String::new());
    }
    if model.help {
        if key.code == KeyCode::Char('q')
            && key.modifiers.is_empty()
            && model.focus == SessionFocus::Navigation
        {
            return vec![SessionUiAction::Quit];
        }
        if matches!(
            key.code,
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?' | 'q')
        ) {
            model.help = false;
        }
        return Vec::new();
    }
    if let Some(actions) = reduce_slash_popup_key(model, key) {
        return actions;
    }
    if let Some(actions) = reduce_file_mention_key(model, key) {
        return actions;
    }
    if key.code == KeyCode::F(3)
        || (key.code == KeyCode::Char('i') && key.modifiers == KeyModifiers::CONTROL)
        || (key.code == KeyCode::Char('b') && key.modifiers == KeyModifiers::CONTROL)
    {
        model.right_pane_open = !model.right_pane_open;
        if !model.right_pane_open && model.focus == SessionFocus::RightPane {
            model.focus = SessionFocus::Composer;
        }
        if model.right_pane_open && !model.viewer.initialized {
            let request_id = model.viewer.begin_refresh();
            return vec![SessionUiAction::ViewerRefresh { request_id }];
        }
        return Vec::new();
    }
    if matches!(key.code, KeyCode::Char(']' | '5' | '\u{1d}'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
    {
        if model.focus == SessionFocus::RightPane {
            model.focus = SessionFocus::Composer;
        } else {
            model.right_pane_open = true;
            model.focus = SessionFocus::RightPane;
            if !model.viewer.initialized {
                let request_id = model.viewer.begin_refresh();
                return vec![SessionUiAction::ViewerRefresh { request_id }];
            }
        }
        return Vec::new();
    }
    if matches!(key.code, KeyCode::Char('\\' | '4' | '\u{1c}'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
    {
        model.right_pane_open = true;
        model.right_pane_pinned = !model.right_pane_pinned;
        model.right_pane_width = None;
        set_notice(
            model,
            if model.right_pane_pinned {
                "Workspace split pinned (50% / 50%)"
            } else {
                "Workspace split elastic (30% rail / 54% reader)"
            },
        );
        return Vec::new();
    }
    if key.code == KeyCode::Char('o') && key.modifiers == KeyModifiers::CONTROL {
        model.tools_expanded = !model.tools_expanded;
        model.expanded_actions.clear();
        model.toggled_thinking.clear();
        return Vec::new();
    }
    if key.code == KeyCode::F(6) {
        model.viewer_manual_override = true;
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
        model.viewer_manual_override = true;
        match key.code {
            KeyCode::Char('1') => return switch_right_pane_tab(model, RightPaneTab::Changes),
            KeyCode::Char('2') => return switch_right_pane_tab(model, RightPaneTab::Files),
            KeyCode::Up if right_pane_visible(model) => {
                return reduce_right_pane_key(
                    model,
                    KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
                );
            }
            KeyCode::Down if right_pane_visible(model) => {
                return reduce_right_pane_key(
                    model,
                    KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                );
            }
            KeyCode::Left if right_pane_visible(model) => {
                return reduce_right_pane_key(
                    model,
                    KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
                );
            }
            KeyCode::Right if right_pane_visible(model) => {
                return reduce_right_pane_key(
                    model,
                    KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
                );
            }
            KeyCode::Enter if right_pane_visible(model) => {
                return reduce_right_pane_key(
                    model,
                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                );
            }
            _ => {}
        }
    }
    match model.focus {
        SessionFocus::Composer => reduce_composer_key(model, key),
        SessionFocus::RightPane => reduce_right_pane_key(model, key),
        SessionFocus::Navigation => reduce_navigation_key(model, key),
    }
}

#[allow(clippy::too_many_lines)]
fn reduce_right_pane_key(model: &mut SessionUiModel, key: KeyEvent) -> Vec<SessionUiAction> {
    model.viewer_manual_override = true;
    match key.code {
        KeyCode::Char('1') if key.modifiers.is_empty() => {
            return switch_right_pane_tab(model, RightPaneTab::Changes);
        }
        KeyCode::Char('2') if key.modifiers.is_empty() => {
            return switch_right_pane_tab(model, RightPaneTab::Files);
        }
        KeyCode::Tab if key.modifiers.is_empty() => {
            let next_tab = model.right_pane_tab.next();
            return switch_right_pane_tab(model, next_tab);
        }
        KeyCode::Char('z') if key.modifiers.is_empty() => {
            model.right_pane_pinned = !model.right_pane_pinned;
            model.right_pane_width = None;
            return Vec::new();
        }
        KeyCode::Char('?') if key.modifiers.is_empty() => {
            model.help = true;
            return Vec::new();
        }
        KeyCode::Char('@') => {
            let _ = cite_into_composer(model);
            return Vec::new();
        }
        _ => {}
    }

    if let Some(reader) = model.viewer_reader.clone() {
        match key.code {
            KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('h') if key.modifiers.is_empty() => {
                close_right_reader(model);
            }
            KeyCode::Left if key.modifiers.is_empty() => {
                if model.viewer_h_scroll > 0 {
                    model.viewer_h_scroll = model.viewer_h_scroll.saturating_sub(6);
                } else {
                    close_right_reader(model);
                }
            }
            KeyCode::Right | KeyCode::Char('l') if key.modifiers.is_empty() => {
                model.viewer_h_scroll = model.viewer_h_scroll.saturating_add(6);
            }
            KeyCode::Up | KeyCode::Char('k') if key.modifiers.is_empty() => {
                move_reader_line_selection(model, -1, false);
            }
            KeyCode::Down | KeyCode::Char('j') if key.modifiers.is_empty() => {
                move_reader_line_selection(model, 1, false);
            }
            KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                move_reader_line_selection(model, -1, true);
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                move_reader_line_selection(model, 1, true);
            }
            KeyCode::Char('K') => move_reader_line_selection(model, -1, true),
            KeyCode::Char('J') => move_reader_line_selection(model, 1, true),
            KeyCode::PageUp => move_reader_line_selection(model, -10, false),
            KeyCode::PageDown => move_reader_line_selection(model, 10, false),
            KeyCode::Char('[') if key.modifiers.is_empty() => {
                return step_reader_changed_file(model, -1);
            }
            KeyCode::Char(']') if key.modifiers.is_empty() => {
                return step_reader_changed_file(model, 1);
            }
            KeyCode::Char('d') if key.modifiers.is_empty() => {
                if let RightReaderTarget::File { path, origin, .. } = reader {
                    return open_file_in_diff_from(model, path, origin);
                }
            }
            KeyCode::Char('p' | 'f') if key.modifiers.is_empty() => {
                if let RightReaderTarget::File { path, origin, .. } = reader {
                    return open_file_in_preview_from(model, path, origin);
                }
            }
            _ => {}
        }
        return Vec::new();
    }

    // Index Rail keyboard handling (`Changes` + `Checks` | `Files` tree).
    match key.code {
        KeyCode::Esc | KeyCode::Char('i') if key.modifiers.is_empty() => {
            model.focus = SessionFocus::Composer;
        }
        KeyCode::Char('q') if key.modifiers.is_empty() => {
            return vec![SessionUiAction::Quit];
        }
        KeyCode::Up | KeyCode::Char('k') if key.modifiers.is_empty() => {
            match model.right_pane_tab {
                RightPaneTab::Changes => {
                    model.viewer_diff_index = model.viewer_diff_index.saturating_sub(1);
                }
                RightPaneTab::Files => {
                    model.viewer_tree_index = model.viewer_tree_index.saturating_sub(1);
                }
            }
            sync_rail_selection_into_view(model);
        }
        KeyCode::Down | KeyCode::Char('j') if key.modifiers.is_empty() => {
            match model.right_pane_tab {
                RightPaneTab::Changes => {
                    let total =
                        merged_changed_files(model).len() + session_check_items(model).len();
                    if total > 0 {
                        model.viewer_diff_index = (model.viewer_diff_index + 1).min(total - 1);
                    }
                }
                RightPaneTab::Files => {
                    let total = model.viewer.tree.len();
                    if total > 0 {
                        model.viewer_tree_index = (model.viewer_tree_index + 1).min(total - 1);
                    }
                }
            }
            sync_rail_selection_into_view(model);
        }
        KeyCode::Left | KeyCode::Char('h') if key.modifiers.is_empty() => {
            if model.right_pane_tab == RightPaneTab::Files
                && let Some(entry) = model.viewer.tree.get(model.viewer_tree_index).cloned()
                && entry.is_dir
                && entry.is_expanded
            {
                model.viewer.collapse_directory(&entry.path);
            }
        }
        KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') if key.modifiers.is_empty() => {
            match model.right_pane_tab {
                RightPaneTab::Changes => {
                    let changed = merged_changed_files(model);
                    let checks = session_check_items(model);
                    let idx = model.viewer_diff_index;
                    if idx < changed.len() {
                        return open_file_in_diff(model, changed[idx].0.clone());
                    } else if idx < changed.len() + checks.len() {
                        open_check_in_reader(model, idx - changed.len());
                    }
                }
                RightPaneTab::Files => {
                    if let Some(entry) = model.viewer.tree.get(model.viewer_tree_index).cloned() {
                        if entry.is_dir {
                            if entry.is_expanded {
                                if key.code == KeyCode::Enter {
                                    model.viewer.collapse_directory(&entry.path);
                                }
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
            }
        }
        _ => {}
    }
    Vec::new()
}

fn session_blocks_overlays(session: &SessionSnapshot) -> bool {
    matches!(
        session.lifecycle,
        SessionLifecycle::WaitingPermission
            | SessionLifecycle::WaitingInput
            | SessionLifecycle::ReconciliationRequired
    ) || session.pending.is_some()
}

fn session_accepts_prompt_submission(session: &SessionSnapshot) -> bool {
    latte_core::snapshot_accepts_idle_follow_up(session)
}

fn close_overlays_for_blocking_session(model: &mut SessionUiModel) {
    model.command_palette = false;
    model.command_query.clear();
    model.command_filter_active = false;
    model.help = false;
    model.session_picker = false;
    model.session_query.clear();
    model.session_filter_active = false;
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
        accepts_idle_follow_up: session.is_some_and(latte_core::snapshot_accepts_idle_follow_up),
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileMentionCandidate {
    path: String,
    is_dir: bool,
    is_expanded: bool,
    status: Option<ViewerGitStatus>,
}

/// Returns `(token_byte_start, token_byte_end, query_without_at)` when the
/// token immediately before the cursor in `model.composer` is an active `@`
/// workspace file mention.
fn active_file_mention_token(model: &SessionUiModel) -> Option<(usize, usize, String)> {
    if model.focus != SessionFocus::Composer
        || model.pending_submission.is_some()
        || model.help
        || model.command_palette
        || model.session_picker
        || model.model_picker.is_some()
        || model
            .selected_session()
            .is_some_and(session_blocks_overlays)
    {
        return None;
    }
    let caret = cursor_byte_pos(&model.composer, model.composer_tail_offset);
    let prefix = &model.composer[..caret];
    let token_start = prefix.rfind(char::is_whitespace).map_or(0, |ws| {
        ws + prefix[ws..].chars().next().map_or(1, char::len_utf8)
    });
    let token = &model.composer[token_start..caret];
    let query = token.strip_prefix('@')?;
    if query.contains(':') || query.chars().any(char::is_whitespace) {
        return None;
    }
    if model.file_mention_dismissed.as_deref() == Some(token) {
        return None;
    }
    Some((token_start, caret, query.to_owned()))
}

fn file_mention_candidates(model: &SessionUiModel) -> Vec<FileMentionCandidate> {
    let Some((_, _, query)) = active_file_mention_token(model) else {
        return Vec::new();
    };
    let q_lower = query.to_ascii_lowercase();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for entry in &model.viewer.tree {
        if seen.insert(entry.path.clone()) {
            out.push(FileMentionCandidate {
                path: entry.path.clone(),
                is_dir: entry.is_dir,
                is_expanded: entry.is_expanded,
                status: entry.status,
            });
        }
    }
    for (path, status, _) in merged_changed_files(model) {
        if seen.insert(path.clone()) {
            out.push(FileMentionCandidate {
                path,
                is_dir: false,
                is_expanded: false,
                status: Some(status),
            });
        }
    }
    out.retain(|cand| q_lower.is_empty() || cand.path.to_ascii_lowercase().contains(&q_lower));
    out.sort_by_key(|cand| {
        let lower = cand.path.to_ascii_lowercase();
        let prefix_rank = u8::from(!lower.starts_with(&q_lower));
        let base_rank = u8::from(
            !lower
                .rsplit('/')
                .next()
                .is_some_and(|b| b.starts_with(&q_lower)),
        );
        (prefix_rank, base_rank, cand.path.len())
    });
    out.truncate(24);
    out
}

fn apply_file_mention_completion(
    model: &mut SessionUiModel,
    candidate: &FileMentionCandidate,
) -> Vec<SessionUiAction> {
    let Some((start, end, _)) = active_file_mention_token(model) else {
        return Vec::new();
    };
    let replacement = if candidate.is_dir {
        format!("@{}/", candidate.path)
    } else {
        format!("@{} ", candidate.path)
    };
    model.composer.replace_range(start..end, &replacement);
    let new_caret = start + replacement.len();
    model.composer_tail_offset = model.composer.len().saturating_sub(new_caret);
    model.file_mention_index = 0;
    model.file_mention_dismissed = None;
    if candidate.is_dir && !candidate.is_expanded {
        return vec![SessionUiAction::ViewerExpandDir {
            refresh_gen: model.viewer.refresh_gen(),
            path: candidate.path.clone(),
        }];
    }
    Vec::new()
}

fn reduce_file_mention_key(
    model: &mut SessionUiModel,
    key: KeyEvent,
) -> Option<Vec<SessionUiAction>> {
    let (start, end, _) = active_file_mention_token(model)?;
    let candidates = file_mention_candidates(model);
    if candidates.is_empty() {
        return None;
    }
    match key.code {
        KeyCode::Esc => {
            model.file_mention_dismissed = Some(model.composer[start..end].to_owned());
            Some(Vec::new())
        }
        KeyCode::Up if key.modifiers.is_empty() => {
            model.file_mention_index = model.file_mention_index.saturating_sub(1);
            Some(Vec::new())
        }
        KeyCode::Down if key.modifiers.is_empty() => {
            model.file_mention_index =
                (model.file_mention_index + 1).min(candidates.len().saturating_sub(1));
            Some(Vec::new())
        }
        KeyCode::Tab | KeyCode::Enter if key.modifiers.is_empty() => {
            let idx = model.file_mention_index.min(candidates.len() - 1);
            Some(apply_file_mention_completion(model, &candidates[idx]))
        }
        _ => None,
    }
}

fn filtered_commands(model: &SessionUiModel) -> Vec<&'static CommandDescriptor> {
    let q = model
        .command_query
        .trim()
        .trim_start_matches('/')
        .to_ascii_lowercase();
    BUILTINS
        .iter()
        .filter(|cmd| {
            q.is_empty()
                || cmd.name.to_ascii_lowercase().contains(&q)
                || cmd
                    .aliases
                    .iter()
                    .any(|a| a.to_ascii_lowercase().contains(&q))
                || cmd.description.to_ascii_lowercase().contains(&q)
        })
        .collect()
}

fn reduce_palette_key(model: &mut SessionUiModel, key: KeyEvent) -> Vec<SessionUiAction> {
    let commands = filtered_commands(model);
    match key.code {
        KeyCode::Esc => {
            model.command_palette = false;
            model.command_query.clear();
            model.command_filter_active = false;
        }
        KeyCode::Char('p') if key.modifiers == KeyModifiers::CONTROL => {
            model.command_palette = false;
            model.command_query.clear();
            model.command_filter_active = false;
        }
        KeyCode::Up if key.modifiers.is_empty() => {
            model.command_index = model.command_index.saturating_sub(1);
        }
        KeyCode::Down if key.modifiers.is_empty() => {
            model.command_index = (model.command_index + 1).min(commands.len().saturating_sub(1));
        }
        KeyCode::Char('k')
            if key.modifiers.is_empty()
                && !model.command_filter_active
                && model.command_query.is_empty() =>
        {
            model.command_index = model.command_index.saturating_sub(1);
        }
        KeyCode::Char('j')
            if key.modifiers.is_empty()
                && !model.command_filter_active
                && model.command_query.is_empty() =>
        {
            model.command_index = (model.command_index + 1).min(commands.len().saturating_sub(1));
        }
        KeyCode::Char('/')
            if key.modifiers.is_empty()
                && !model.command_filter_active
                && model.command_query.is_empty() =>
        {
            model.command_filter_active = true;
        }
        KeyCode::Backspace if key.modifiers.is_empty() => {
            pop_grapheme(&mut model.command_query);
            model.command_index = 0;
        }
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) && !ch.is_control() => {
            if model.command_query.len() < 128 {
                model.command_filter_active = true;
                model.command_query.push(ch);
                model.command_index = 0;
            }
        }
        KeyCode::Enter => {
            let Some(&command) =
                commands.get(model.command_index.min(commands.len().saturating_sub(1)))
            else {
                return Vec::new();
            };
            model.command_palette = false;
            model.command_query.clear();
            model.command_filter_active = false;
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

fn filtered_sessions(model: &SessionUiModel) -> Vec<&SessionSummary> {
    let q = model.session_query.trim().to_ascii_lowercase();
    model
        .session_catalog
        .iter()
        .filter(|s| {
            q.is_empty()
                || s.title.to_ascii_lowercase().contains(&q)
                || s.model.to_ascii_lowercase().contains(&q)
                || s.session_id.to_string().to_ascii_lowercase().contains(&q)
        })
        .collect()
}

fn reduce_session_picker_key(model: &mut SessionUiModel, key: KeyEvent) -> Vec<SessionUiAction> {
    let sessions = filtered_sessions(model);
    match key.code {
        KeyCode::Esc => {
            if model.session_filter_active || !model.session_query.is_empty() {
                model.session_query.clear();
                model.session_filter_active = false;
                model.session_index = 0;
            } else {
                model.session_picker = false;
            }
        }
        KeyCode::Char('s') if key.modifiers == KeyModifiers::CONTROL => {
            model.session_picker = false;
            model.session_query.clear();
            model.session_filter_active = false;
        }
        KeyCode::Up if key.modifiers.is_empty() => {
            model.session_index = model.session_index.saturating_sub(1);
        }
        KeyCode::Down if key.modifiers.is_empty() => {
            model.session_index = (model.session_index + 1).min(sessions.len().saturating_sub(1));
        }
        KeyCode::Char('k')
            if key.modifiers.is_empty()
                && !model.session_filter_active
                && model.session_query.is_empty() =>
        {
            model.session_index = model.session_index.saturating_sub(1);
        }
        KeyCode::Char('j')
            if key.modifiers.is_empty()
                && !model.session_filter_active
                && model.session_query.is_empty() =>
        {
            model.session_index = (model.session_index + 1).min(sessions.len().saturating_sub(1));
        }
        KeyCode::Char('/')
            if key.modifiers.is_empty()
                && !model.session_filter_active
                && model.session_query.is_empty() =>
        {
            model.session_filter_active = true;
        }
        KeyCode::Backspace if key.modifiers.is_empty() => {
            pop_grapheme(&mut model.session_query);
            if model.session_query.is_empty() {
                model.session_filter_active = false;
            }
            model.session_index = 0;
        }
        KeyCode::Char(ch)
            if model.session_filter_active
                && !key.modifiers.contains(KeyModifiers::CONTROL)
                && !ch.is_control() =>
        {
            if model.session_query.len() < 128 {
                model.session_query.push(ch);
                model.session_index = 0;
            }
        }
        KeyCode::Enter => {
            if let Some(session) = sessions
                .get(model.session_index.min(sessions.len().saturating_sub(1)))
                .copied()
            {
                let session_id = session.session_id;
                model.session_query.clear();
                model.session_filter_active = false;
                return vec![SessionUiAction::OpenSession { session_id }];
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
        KeyCode::Char('k') if key.modifiers == KeyModifiers::CONTROL => {
            model.model_picker = None;
        }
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
                if !session_accepts_prompt_submission(session) {
                    if session.lifecycle == SessionLifecycle::Failed {
                        set_notice(
                            model,
                            "Model switching is unavailable on a failed session — use /new or /fork",
                        );
                    }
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
            model.toggled_thinking.remove("thinking:live");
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

#[allow(clippy::too_many_lines)]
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
            return maybe_load_older_transcript_near_top(model);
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
        model.file_mention_index = 0;
        model.file_mention_dismissed = None;
        model.command_notice = None;
        if active_file_mention_token(model).is_some() && !model.viewer.initialized {
            let request_id = model.viewer.begin_refresh();
            return vec![SessionUiAction::ViewerRefresh { request_id }];
        }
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
        KeyCode::PageUp => {
            model.scroll = model.scroll.saturating_add(8);
            return maybe_load_older_transcript_near_top(model);
        }
        KeyCode::PageDown => model.scroll = model.scroll.saturating_sub(8),
        KeyCode::Home => {
            model.scroll = u16::MAX;
            return trigger_older_transcript_load(model);
        }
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

fn append_bounded_filter_query(target: &mut String, value: &str, max_bytes: usize) -> bool {
    let before = target.len();
    for ch in value.chars().filter(|ch| !ch.is_control()) {
        if target.len() + ch.len_utf8() > max_bytes {
            break;
        }
        target.push(ch);
    }
    target.len() != before
}

fn reduce_paste(model: &mut SessionUiModel, value: &str) -> Vec<SessionUiAction> {
    model.ctrl_c_exit_armed_until = None;
    model.ctrl_c_last_observed_at = None;
    if let Some(session) = model.selected_session()
        && matches!(
            session.pending,
            Some(SessionPendingRequest::Permission { .. })
        )
    {
        // Bracketed clipboard paste is strictly inert during a permission gate:
        // ordinary or multi-character pastes must never grant approval or change
        // the session's authorization mode (`PermissionMode`).
        return Vec::new();
    }
    let blocked = model.pending_input_submission.is_some()
        || model.reconciliation_confirmation.is_some()
        || model
            .selected_session()
            .is_some_and(|session| session.lifecycle == SessionLifecycle::ReconciliationRequired);
    if blocked {
        return Vec::new();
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
        return Vec::new();
    }
    if model.help {
        return Vec::new();
    }
    if let Some(picker) = model.model_picker.as_mut() {
        if append_bounded_filter_query(&mut picker.query, value, 256) {
            picker.index = 0;
        }
        return Vec::new();
    }
    if model.session_picker {
        if append_bounded_filter_query(&mut model.session_query, value, 128) {
            model.session_filter_active = true;
            model.session_index = 0;
        }
        return Vec::new();
    }
    if model.command_palette {
        if append_bounded_filter_query(&mut model.command_query, value, 128) {
            model.command_filter_active = true;
            model.command_index = 0;
        }
        return Vec::new();
    }
    if model.focus == SessionFocus::Composer {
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
    Vec::new()
}

fn record_progress(model: &mut SessionUiModel, progress: SessionTransientProgress) {
    if model.connection != ConnectionState::Connected {
        return;
    }
    match progress {
        SessionTransientProgress::ThinkingDelta { turn_id, text } => {
            if let Some(SessionTransientProgress::ThinkingDelta {
                text: current, ..
            }) = model.progress.iter_mut().rev().find(|item| {
                matches!(
                    item,
                    SessionTransientProgress::ThinkingDelta { turn_id: candidate, .. }
                        if *candidate == turn_id
                )
            }) {
                append_bounded(current, &text, latte_core::SESSION_TEXT_CAP_BYTES);
                return;
            }
            if model.progress.len() >= 64 {
                model.progress.remove(0);
            }
            model
                .progress
                .push(SessionTransientProgress::ThinkingDelta { turn_id, text });
        }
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
        && !session_accepts_prompt_submission(session)
        && !(session.lifecycle == SessionLifecycle::Running
            && session.active_turn_id.is_some()
            && session.pending.is_none())
    {
        set_notice(
            model,
            "Session ended with a terminal failure — use /new, /fork, or /sessions",
        );
        model.status =
            "This session has no runnable child; use /new or /sessions before submitting".into();
        return Vec::new();
    }
    let prompt = std::mem::take(&mut model.composer);
    model.composer_tail_offset = 0;
    model.viewer_manual_override = false;
    model.file_mention_dismissed = None;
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
            && (session_accepts_prompt_submission(session)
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
    model.viewer_manual_override = false;
    let prior_uncertain = model.uncertain_queue_retry.take();
    let matching_uncertain_qid =
        matching_uncertain_queue_id(prior_uncertain.as_ref(), session_id, &prompt);
    match model.selected_session() {
        None => dispatch_draft_submission(model, submission_id, prompt),
        Some(session) if session_accepts_prompt_submission(session) => {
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

pub const TERMINAL: Color = Color::Reset;
pub const TERMINAL_DEEP: Color = Color::Rgb(0x10, 0x10, 0x0F);
pub const SURFACE: Color = Color::Rgb(0x19, 0x18, 0x17);
pub const SURFACE_STRONG: Color = Color::Rgb(0x20, 0x1F, 0x1D);
pub const LINE: Color = Color::Rgb(0x30, 0x30, 0x36);
pub const LINE_SOFT: Color = Color::Rgb(0x56, 0x56, 0x60);
pub const TEXT: Color = Color::Rgb(0xE4, 0xE4, 0xE7);
pub const TEXT_SOFT: Color = Color::Rgb(0xA8, 0xA8, 0xB0);
pub const MUTED: Color = Color::Rgb(0x74, 0x74, 0x7C);
pub const FAINT: Color = Color::Rgb(0x52, 0x52, 0x5A);
pub const LATTE: Color = Color::Rgb(0x7C, 0xA6, 0xF2);
pub const LATTE_BRIGHT: Color = Color::Rgb(0x7C, 0xA6, 0xF2);
pub const GREEN: Color = Color::Rgb(0x6B, 0xC4, 0x8D);
pub const CYAN: Color = Color::Rgb(0x8A, 0xB8, 0xE6);
pub const RED: Color = Color::Rgb(0xE5, 0x73, 0x73);
pub const AMBER: Color = Color::Rgb(0xE5, 0xB5, 0x67);
pub const DIFF_ADD: Color = Color::Rgb(0x6B, 0xC4, 0x8D);
pub const DIFF_REMOVE: Color = Color::Rgb(0xE5, 0x73, 0x73);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewportTier {
    Wide,
    Medium,
    Narrow,
}

impl ViewportTier {
    const fn for_width(width: u16) -> Self {
        if width >= 110 {
            Self::Wide
        } else if width >= 76 {
            Self::Medium
        } else {
            Self::Narrow
        }
    }

    const fn stage_inset(self) -> u16 {
        match self {
            Self::Wide | Self::Medium => 3,
            Self::Narrow => 2,
        }
    }

    #[cfg(test)]
    const fn idle_composer_inset(self) -> u16 {
        self.stage_inset()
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
    queue_bar: Rect,
    composer: Rect,
    whisper_rows: u16,
    transcript_inset: u16,
    composer_inset: u16,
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
    Thinking {
        key: String,
        text: String,
    },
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
                            *state = if turn_id == session.active_turn_id
                                && matches!(
                                    session.lifecycle,
                                    SessionLifecycle::Running | SessionLifecycle::WaitingInput
                                ) {
                                ActivityState::Running
                            } else {
                                ActivityState::Recorded
                            };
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
                        if let Some(thinking) = assistant_thinking_text(entry) {
                            let duplicate_prior = items.iter().rev().any(|item| {
                                matches!(
                                    item,
                                    PresentationItem::Thinking { text: prior, .. }
                                        if prior.trim() == thinking.trim()
                                )
                            });
                            if !duplicate_prior {
                                items.push(PresentationItem::Thinking {
                                    key: format!("thinking:{}", entry.entry_id),
                                    text: thinking,
                                });
                            }
                        }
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
                        if kind == TranscriptKind::Assistant
                            && let Some(thinking) = assistant_thinking_text(entry)
                        {
                            items.push(PresentationItem::Thinking {
                                key: format!("thinking:{}", entry.entry_id),
                                text: thinking,
                            });
                        }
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

fn assistant_thinking_text(entry: &TranscriptEntry) -> Option<String> {
    let payload = entry.payload.as_ref()?;
    if let Some(raw) = payload
        .get("reasoning_content")
        .and_then(serde_json::Value::as_str)
    {
        let clean = presentation_text(raw, latte_core::SESSION_TEXT_CAP_BYTES);
        if !clean.trim().is_empty() {
            return Some(clean);
        }
    }
    if let Some(blocks) = payload
        .get("thinking_blocks")
        .and_then(serde_json::Value::as_array)
    {
        let mut parts = Vec::new();
        let mut saw_redacted = false;
        for block in blocks {
            match block.get("type").and_then(serde_json::Value::as_str) {
                Some("thinking") => {
                    if let Some(text) = block.get("thinking").and_then(serde_json::Value::as_str) {
                        let clean = presentation_text(text, latte_core::SESSION_TEXT_CAP_BYTES);
                        if !clean.trim().is_empty() {
                            parts.push(clean);
                        }
                    }
                }
                Some("redacted_thinking") => {
                    saw_redacted = true;
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n\n"));
        }
        if saw_redacted {
            return Some("[Redacted reasoning]".into());
        }
    }
    None
}

fn thinking_preview_summary(label: &str, text: &str, prefer_last_line: bool) -> String {
    let candidate = if prefer_last_line {
        text.lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
    } else {
        text.lines().map(str::trim).find(|line| !line.is_empty())
    };
    let Some(raw_line) = candidate else {
        return label.to_owned();
    };
    let stripped = raw_line.trim_start_matches(['#', '-', '*', '>']).trim();
    let compact = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return label.to_owned();
    }
    let multi_line = text.lines().filter(|line| !line.trim().is_empty()).count() > 1;
    let mut preview = String::new();
    let mut truncated = false;
    for (idx, ch) in compact.chars().enumerate() {
        if idx >= 88 {
            truncated = true;
            break;
        }
        preview.push(ch);
    }
    if (truncated || multi_line) && !preview.ends_with('…') {
        preview.push('…');
    }
    format!("{label} · {preview}")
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
    } else if let Some(shell) = input
        .get("shell")
        .or_else(|| input.get("command"))
        .and_then(serde_json::Value::as_str)
    {
        let command = presentation_text(shell, 512);
        if !command.is_empty() {
            metadata.push(("Shell".into(), command));
        }
    }
    metadata
}

fn presentation_text(value: &str, cap: usize) -> String {
    let sanitized = crate::ui::sanitize_terminal_text(value);
    let redacted = latte_core::redact_session_text(&sanitized);
    let mut output = String::with_capacity(redacted.len().min(cap));
    for ch in redacted.chars() {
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
            |turn| {
                format!(
                    "Turn {} · {}",
                    turn.turn_ordinal.saturating_add(1),
                    turn_outcome_label(turn)
                )
            },
        )
}

const fn turn_outcome_label(turn: &SessionTurnSummary) -> &'static str {
    match (turn.status, turn.failure_code) {
        (SessionTurnStatus::Failed, Some(FailureCode::PermissionDenied)) => "Permission denied",
        (SessionTurnStatus::Failed, Some(FailureCode::Cancelled)) => "Cancelled",
        (status, _) => turn_status_label(status),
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
        (SessionLifecycle::Failed, _) if latte_core::snapshot_is_reconciled_turn(session) => {
            ("Reconciled", AMBER)
        }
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
                PresentationItem::Thinking { .. }
                | PresentationItem::Message { .. }
                | PresentationItem::Completion { .. } => None,
            })
            .collect()
    })
}

/// Renders the Dual-Pane Pair Workbench (`Left P0 Stage` + `│` + `Right P1 Workspace`)
/// assembled strictly from [`crate::ui`] primitives and [`crate::theme::Theme`] tokens.
pub fn render(frame: &mut Frame<'_>, model: &SessionUiModel) {
    let theme = &model.theme;
    let area = app_rect(frame.area());
    let visual_state = visual_state(model);
    let split = SplitShell {
        right_open: model.right_pane_open,
        mode: active_split_mode(model),
        custom_right_width: model.right_pane_width,
        right_focused: model.focus == SessionFocus::RightPane || model.dragging_split,
    };
    let _ = split.render(frame, area, theme);
    if area.width == 0 || area.height == 0 {
        return;
    }
    let layout = viewport_layout(area, visual_state, model);
    if layout.right_pane.width > 0 {
        render_right_pane(frame, model, layout);
    }
    render_header(frame, model, visual_state, layout);
    if visual_state == VisualState::Idle && model.pending_submission.is_none() {
        render_welcome(frame, model, layout);
    } else {
        render_transcript(frame, model, visual_state, layout);
    }
    render_queue_bar(frame, model, layout);
    render_composer(frame, model, visual_state, layout);
    render_overlay_tray(frame, model, visual_state, layout);
    if let Some(sel) = model.text_selection {
        paint_screen_text_selection(frame, sel);
    }
}

fn paint_screen_text_selection(frame: &mut Frame<'_>, sel: ScreenTextSelection) {
    if sel.anchor == sel.active {
        return;
    }
    let buf = frame.buffer_mut();
    let bounds = sel.bounds.intersection(buf.area);
    if bounds.width == 0 || bounds.height == 0 {
        return;
    }
    let ((start_x, start_y), (end_x, end_y)) = sel.ordered_endpoints();
    let min_y = start_y.max(bounds.y);
    let max_y = end_y.min(bounds.bottom().saturating_sub(1));
    if min_y > max_y {
        return;
    }
    for y in min_y..=max_y {
        let row_x0 = if y == start_y {
            start_x.clamp(bounds.x, bounds.right() - 1)
        } else {
            bounds.x
        };
        let row_x1 = if y == end_y {
            end_x.clamp(bounds.x, bounds.right() - 1)
        } else {
            bounds.right() - 1
        };
        for x in row_x0..=row_x1 {
            buf[(x, y)].set_style(Style::default().add_modifier(Modifier::REVERSED));
        }
    }
}

fn active_split_mode(model: &SessionUiModel) -> SplitMode {
    if model.right_pane_pinned {
        SplitMode::Pinned
    } else {
        let in_reader = model.viewer_reader.is_some()
            || (!model.viewer_manual_override
                && pending_permission_synthetic_diff(model).is_some());
        SplitMode::Elastic { in_reader }
    }
}

fn normalize_synthetic_diff_rel_path(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    trimmed
        .strip_prefix("./")
        .unwrap_or(&trimmed)
        .trim_matches('/')
        .to_owned()
}

#[derive(Clone, Debug)]
struct PriorFileContent {
    lines: Vec<String>,
    exact_sha256: Option<String>,
    exact_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default)]
struct TranscriptPriorState {
    content: Option<PriorFileContent>,
    last_mutation_seq: Option<u64>,
}

#[derive(Clone, Debug)]
struct TranscriptCallRecord {
    tool_name: String,
    norm_path: Option<String>,
    input: serde_json::Value,
}

fn canonical_transcript_tool_name(raw: &str) -> &str {
    match raw {
        "Read" => "read_file",
        "Write" => "write_file",
        "Edit" => "edit_file",
        "Bash" => "process",
        other => other,
    }
}

#[allow(clippy::too_many_lines)]
fn inspect_prior_file_in_transcript(
    session: &SessionSnapshot,
    target_norm: &str,
    stop_effect_id: &str,
) -> TranscriptPriorState {
    const MAX_TRANSCRIPT_EDIT_BYTES: usize = 16 * 1024 * 1024;
    use std::collections::{HashMap, VecDeque};

    let mut by_effect_id: HashMap<String, TranscriptCallRecord> = HashMap::new();
    let mut assistant_queues: HashMap<(Option<TurnId>, String), VecDeque<TranscriptCallRecord>> =
        HashMap::new();
    let mut call_queues: HashMap<(Option<TurnId>, String), VecDeque<TranscriptCallRecord>> =
        HashMap::new();
    let mut current: Option<PriorFileContent> = None;
    let mut last_mutation_seq: Option<u64> = None;

    for entry in &session.transcript.entries {
        match entry.kind {
            TranscriptKind::Assistant => {
                let Some(calls) = entry
                    .payload
                    .as_ref()
                    .and_then(|p| p.get("tool_calls"))
                    .and_then(serde_json::Value::as_array)
                else {
                    continue;
                };
                assistant_queues.retain(|(tid, _), _| *tid != entry.turn_id);
                call_queues.retain(|(tid, _), _| *tid != entry.turn_id);
                for call in calls {
                    let Some(cid) = call.get("id").and_then(serde_json::Value::as_str) else {
                        continue;
                    };
                    let Some(raw_name) = call.get("name").and_then(serde_json::Value::as_str)
                    else {
                        continue;
                    };
                    let inp = call
                        .get("input")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    let norm_path = inp
                        .get("path")
                        .or_else(|| inp.get("file_path"))
                        .and_then(serde_json::Value::as_str)
                        .map(normalize_synthetic_diff_rel_path);
                    assistant_queues
                        .entry((entry.turn_id, cid.to_owned()))
                        .or_default()
                        .push_back(TranscriptCallRecord {
                            tool_name: canonical_transcript_tool_name(raw_name).to_owned(),
                            norm_path,
                            input: inp,
                        });
                }
            }
            TranscriptKind::ToolCall => {
                let Some(payload) = entry.payload.as_ref() else {
                    continue;
                };
                let desc = payload.get("descriptor").unwrap_or(payload);
                if desc.get("effect_id").and_then(serde_json::Value::as_str) == Some(stop_effect_id)
                {
                    break;
                }
                let Some(raw_name) = desc.get("name").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                let inp = desc
                    .get("input")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let norm_path = inp
                    .get("path")
                    .or_else(|| inp.get("file_path"))
                    .and_then(serde_json::Value::as_str)
                    .map(normalize_synthetic_diff_rel_path);
                let record = TranscriptCallRecord {
                    tool_name: canonical_transcript_tool_name(raw_name).to_owned(),
                    norm_path,
                    input: inp,
                };
                if let Some(eff_id) = desc.get("effect_id").and_then(serde_json::Value::as_str) {
                    by_effect_id.insert(eff_id.to_owned(), record.clone());
                }
                if let Some(call_id) = desc
                    .get("tool_call_id")
                    .or_else(|| desc.get("id"))
                    .and_then(serde_json::Value::as_str)
                {
                    if let Some(q) = assistant_queues.get_mut(&(entry.turn_id, call_id.to_owned()))
                    {
                        let _ = q.pop_front();
                    }
                    call_queues
                        .entry((entry.turn_id, call_id.to_owned()))
                        .or_default()
                        .push_back(record);
                }
            }
            TranscriptKind::ToolResult => {
                let Some(payload) = entry.payload.as_ref() else {
                    continue;
                };
                let call_id = payload
                    .get("tool_call_id")
                    .and_then(serde_json::Value::as_str);
                let popped_queue_rec = call_id.and_then(|cid| {
                    let key = (entry.turn_id, cid.to_owned());
                    call_queues
                        .get_mut(&key)
                        .and_then(VecDeque::pop_front)
                        .or_else(|| assistant_queues.get_mut(&key).and_then(VecDeque::pop_front))
                });
                let record = payload
                    .get("effect_id")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|eff| by_effect_id.get(eff).cloned())
                    .or(popped_queue_rec);
                let Some(record) = record else {
                    continue;
                };
                if record.tool_name == "process" {
                    current = None;
                    last_mutation_seq = Some(entry.sequence);
                    continue;
                }
                if record.norm_path.as_deref() != Some(target_norm) {
                    continue;
                }
                if payload.get("error").is_some() {
                    continue;
                }
                match record.tool_name.as_str() {
                    "read_file" => {
                        if payload
                            .get("truncated")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        let out = payload.get("output").cloned().or_else(|| {
                            payload
                                .get("provider_content")
                                .and_then(serde_json::Value::as_str)
                                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                        });
                        if let Some(out) = out
                            && out
                                .get("start_line")
                                .and_then(serde_json::Value::as_u64)
                                .unwrap_or(1)
                                <= 1
                            && !out
                                .get("has_more")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false)
                            && out
                                .get("total_lines")
                                .and_then(serde_json::Value::as_u64)
                                .zip(out.get("end_line").and_then(serde_json::Value::as_u64))
                                .is_none_or(|(total, end)| total == end)
                            && let Some(text) =
                                out.get("content").and_then(serde_json::Value::as_str)
                        {
                            let exact_sha256 = out
                                .get("sha256")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned);
                            let exact_bytes = out.get("size").and_then(serde_json::Value::as_u64);
                            current = Some(PriorFileContent {
                                lines: text.lines().map(str::to_owned).collect(),
                                exact_sha256,
                                exact_bytes,
                            });
                        }
                    }
                    "write_file" => {
                        last_mutation_seq = Some(entry.sequence);
                        current = record
                            .input
                            .get("content")
                            .and_then(serde_json::Value::as_str)
                            .map(|text| {
                                let exact_sha256 = record
                                    .input
                                    .get("content_sha256")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_owned);
                                let exact_bytes = record
                                    .input
                                    .get("content_bytes")
                                    .and_then(serde_json::Value::as_u64);
                                PriorFileContent {
                                    lines: text.lines().map(str::to_owned).collect(),
                                    exact_sha256,
                                    exact_bytes,
                                }
                            });
                    }
                    "edit_file" => {
                        last_mutation_seq = Some(entry.sequence);
                        let Some(prev) = current.as_ref() else {
                            continue;
                        };
                        let before = record
                            .input
                            .get("before")
                            .or_else(|| record.input.get("anchor"))
                            .or_else(|| record.input.get("old_string"))
                            .and_then(serde_json::Value::as_str);
                        let after = record
                            .input
                            .get("after")
                            .or_else(|| record.input.get("new_string"))
                            .and_then(serde_json::Value::as_str);
                        let replace_all = record
                            .input
                            .get("replace_all")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        let (Some(before), Some(after)) = (before, after) else {
                            current = None;
                            continue;
                        };
                        if before.is_empty() {
                            current = None;
                            continue;
                        }
                        let reconstructed = prev.lines.join("\n");
                        let exact_count = reconstructed.match_indices(before).count();
                        let count = if replace_all {
                            exact_count
                        } else {
                            usize::from(exact_count == 1)
                        };
                        if count == 0 {
                            current = None;
                            continue;
                        }
                        let removed = count.saturating_mul(before.len());
                        let next_len = reconstructed
                            .len()
                            .saturating_sub(removed)
                            .checked_add(count.saturating_mul(after.len()));
                        if count.checked_mul(after.len()).is_none()
                            || next_len.is_none_or(|len| len > MAX_TRANSCRIPT_EDIT_BYTES)
                        {
                            current = None;
                            continue;
                        }
                        let updated = if replace_all {
                            reconstructed.replace(before, after)
                        } else {
                            reconstructed.replacen(before, after, 1)
                        };
                        current = Some(PriorFileContent {
                            lines: updated.lines().map(str::to_owned).collect(),
                            exact_sha256: None,
                            exact_bytes: None,
                        });
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    TranscriptPriorState {
        content: current,
        last_mutation_seq,
    }
}

fn maybe_request_pending_overwrite_preview(model: &mut SessionUiModel) -> Vec<SessionUiAction> {
    let Some((session_id, request_id)) = model.selected_session().and_then(|session| {
        let SessionPendingRequest::Permission { request_id, .. } = session.pending.as_ref()? else {
            return None;
        };
        Some((session.session_id, request_id.clone()))
    }) else {
        model.requested_permission_preview = None;
        return Vec::new();
    };
    if !model.viewer.initialized {
        return Vec::new();
    }
    if model
        .requested_permission_preview
        .as_ref()
        .is_some_and(|(sid, rid, _)| *sid == session_id && *rid == request_id)
    {
        return Vec::new();
    }
    let Some(path) = pending_write_overwrite_needing_preview(model) else {
        return Vec::new();
    };
    let preview_req_id = model.begin_viewer_preview();
    model.requested_permission_preview = Some((session_id, request_id, preview_req_id));
    vec![SessionUiAction::ViewerLoadPreview {
        request_id: preview_req_id,
        path,
    }]
}

fn pending_write_overwrite_needing_preview(model: &SessionUiModel) -> Option<String> {
    let session = model.selected_session()?;
    let SessionPendingRequest::Permission { request_id, .. } = session.pending.as_ref()? else {
        return None;
    };
    let descriptor = session.transcript.entries.iter().rev().find_map(|entry| {
        if entry.kind != TranscriptKind::ToolCall {
            return None;
        }
        let payload = entry.payload.as_ref()?;
        let desc = payload.get("descriptor").unwrap_or(payload);
        (desc.get("effect_id").and_then(serde_json::Value::as_str) == Some(request_id))
            .then_some(desc)
    })?;
    if descriptor.get("name").and_then(serde_json::Value::as_str) != Some("write_file") {
        return None;
    }
    let input = descriptor.get("input")?;
    let raw_path = input.get("path").and_then(serde_json::Value::as_str)?;
    let norm = normalize_synthetic_diff_rel_path(raw_path);
    let prior = inspect_prior_file_in_transcript(session, &norm, request_id);
    let is_overwrite =
        input
            .get("create_intent")
            .and_then(serde_json::Value::as_bool)
            == Some(false)
            || input.get("precondition").is_some()
            || prior.last_mutation_seq.is_some()
            || model.viewer.tree.iter().any(|entry| {
                !entry.is_dir && normalize_synthetic_diff_rel_path(&entry.path) == norm
            })
            || model.viewer.git_changes.iter().any(|change| {
                normalize_synthetic_diff_rel_path(&change.path) == norm
                    && change.status != ViewerGitStatus::Deleted
            });
    if !is_overwrite {
        return None;
    }
    // Never suppress the disk read merely because the transcript contains an
    // exact-looking prior write/read or an older active preview. The file may
    // have changed outside the agent since that entry was recorded. The
    // per-request `requested_permission_preview` guard in the caller prevents
    // duplicate reads for the same pending approval.
    Some(norm)
}

fn classify_zero_line_diff_overwrite(
    prior: &PriorFileContent,
    prop_sha: Option<&str>,
    prop_bytes: Option<u64>,
) -> Option<bool> {
    if let (Some(prior_sha), Some(p_sha)) = (prior.exact_sha256.as_deref(), prop_sha) {
        let len_matches = prior
            .exact_bytes
            .zip(prop_bytes)
            .is_none_or(|(a, b)| a == b);
        return Some(prior_sha == p_sha && len_matches);
    }
    // A certified raw-byte length mismatch is conclusive even when an older
    // pending approval has no content digest.
    if let (Some(prior_len), Some(p_len)) = (prior.exact_bytes, prop_bytes)
        && prior_len != p_len
    {
        return Some(false);
    }
    // Deliberately do not compare display `content` with transcript text:
    // legacy pending cards predate engine-certified byte metadata, and their
    // strings may have lost CR characters or secrets during redaction.
    None
}

#[allow(clippy::too_many_lines)]
fn pending_permission_synthetic_diff(model: &SessionUiModel) -> Option<ViewerFileDiff> {
    let session = model.selected_session()?;
    let SessionPendingRequest::Permission { request_id, .. } = session.pending.as_ref()? else {
        return None;
    };
    let descriptor = session.transcript.entries.iter().rev().find_map(|entry| {
        if entry.kind != TranscriptKind::ToolCall {
            return None;
        }
        let desc = entry.payload.as_ref()?.get("descriptor")?;
        (desc.get("effect_id").and_then(serde_json::Value::as_str) == Some(request_id))
            .then_some(desc)
    })?;
    let name = descriptor.get("name").and_then(serde_json::Value::as_str)?;
    let input = descriptor.get("input")?;
    let raw_path = input.get("path").and_then(serde_json::Value::as_str)?;
    let path = presentation_text(raw_path, 360);
    let norm_path = normalize_synthetic_diff_rel_path(raw_path);
    let mut lines = Vec::new();
    let mut added = 0usize;
    let mut deleted = 0usize;
    let mut status = ViewerGitStatus::Modified;
    match name {
        "edit_file" => {
            if let Some(before) = input
                .get("before")
                .or_else(|| input.get("anchor"))
                .and_then(serde_json::Value::as_str)
            {
                for (i, row) in before.lines().take(200).enumerate() {
                    deleted += 1;
                    lines.push(ViewerDiffLine {
                        text: format!("-{}", presentation_text(row, 320)),
                        kind: ViewerDiffLineKind::Removed,
                        old_line: Some(i + 1),
                        new_line: None,
                    });
                }
            }
            if let Some(after) = input.get("after").and_then(serde_json::Value::as_str) {
                for (i, row) in after.lines().take(200).enumerate() {
                    added += 1;
                    lines.push(ViewerDiffLine {
                        text: format!("+{}", presentation_text(row, 320)),
                        kind: ViewerDiffLineKind::Added,
                        old_line: None,
                        new_line: Some(i + 1),
                    });
                }
            }
        }
        "write_file" => {
            let content = input.get("content").and_then(serde_json::Value::as_str)?;
            let new_rows: Vec<&str> = content.lines().collect();
            let prior = inspect_prior_file_in_transcript(session, &norm_path, request_id);
            let permission_preview_is_current =
                model.requested_permission_preview.as_ref().is_some_and(
                    |(preview_session_id, preview_request_id, preview_generation)| {
                        *preview_session_id == session.session_id
                            && preview_request_id == request_id
                            && *preview_generation == model.viewer.last_preview_request_id
                    },
                );
            let matching_preview = model.viewer.active_preview.as_ref().filter(|preview| {
                permission_preview_is_current
                    && normalize_synthetic_diff_rel_path(&preview.path) == norm_path
                    && model.preview_is_fresh_after_mutation(
                        session.session_id,
                        prior.last_mutation_seq,
                    )
            });
            let saw_truncated_preview = matching_preview.is_some_and(|p| p.truncated);
            let disk_prior = matching_preview
                .filter(|preview| preview.unsupported_reason.is_none() && !preview.truncated)
                .map(|preview| PriorFileContent {
                    lines: preview.lines.clone(),
                    exact_sha256: preview.raw_sha256.clone(),
                    exact_bytes: preview.raw_text.as_ref().map(|s| s.len() as u64),
                });
            let disk_prior_available = disk_prior.is_some();
            let using_transcript_prior = disk_prior.is_none() && prior.content.is_some();
            let old_content = disk_prior.or_else(|| prior.content.clone());
            let is_overwrite = input
                .get("create_intent")
                .and_then(serde_json::Value::as_bool)
                == Some(false)
                || input.get("precondition").is_some()
                || prior.last_mutation_seq.is_some()
                || matching_preview.is_some()
                || old_content.is_some()
                || model.viewer.tree.iter().any(|entry| {
                    !entry.is_dir && normalize_synthetic_diff_rel_path(&entry.path) == norm_path
                })
                || model.viewer.git_changes.iter().any(|change| {
                    normalize_synthetic_diff_rel_path(&change.path) == norm_path
                        && change.status != ViewerGitStatus::Deleted
                });
            if !is_overwrite {
                status = ViewerGitStatus::Added;
                for (i, row) in new_rows.iter().take(200).enumerate() {
                    added += 1;
                    lines.push(ViewerDiffLine {
                        text: format!("+{}", presentation_text(row, 320)),
                        kind: ViewerDiffLineKind::Added,
                        old_line: None,
                        new_line: Some(i + 1),
                    });
                }
            } else if let Some(prior) = old_content {
                let old_rows = &prior.lines;
                let mut prefix = 0usize;
                while prefix < old_rows.len()
                    && prefix < new_rows.len()
                    && old_rows[prefix] == new_rows[prefix]
                {
                    prefix += 1;
                }
                let mut suffix = 0usize;
                while suffix < old_rows.len().saturating_sub(prefix)
                    && suffix < new_rows.len().saturating_sub(prefix)
                    && old_rows[old_rows.len() - 1 - suffix]
                        == new_rows[new_rows.len() - 1 - suffix]
                {
                    suffix += 1;
                }
                let old_mid_end = old_rows.len() - suffix;
                let new_mid_end = new_rows.len() - suffix;
                deleted = old_mid_end.saturating_sub(prefix);
                added = new_mid_end.saturating_sub(prefix);
                if deleted == 0 && added == 0 {
                    // Only the top-level field added by the current engine is
                    // provenance-bound. `input.content_*` survives from legacy
                    // provider-controlled descriptors and must remain untrusted.
                    let certified = descriptor.get("certified_content").and_then(|identity| {
                        Some((
                            identity.get("content_sha256")?.as_str()?,
                            identity.get("content_bytes")?.as_u64()?,
                        ))
                    });
                    let (prop_sha, prop_bytes) = match certified {
                        Some((sha, bytes)) => (Some(sha), Some(bytes)),
                        None => (None, None),
                    };
                    let banner = if disk_prior_available {
                        match classify_zero_line_diff_overwrite(&prior, prop_sha, prop_bytes) {
                            Some(true) => "── No line changes (identical content overwrite) ──",
                            Some(false) => {
                                "── Byte content differs; visible line text is unchanged (exact difference unavailable) ──"
                            }
                            None => {
                                "── No visible line-text changes (exact line endings unavailable) ──"
                            }
                        }
                    } else if saw_truncated_preview {
                        "── No visible line-text changes (prior preview truncated; current bytes unverified) ──"
                    } else {
                        "── No visible line-text changes (current file bytes unavailable) ──"
                    };
                    lines.push(ViewerDiffLine {
                        text: banner.into(),
                        kind: ViewerDiffLineKind::Metadata,
                        old_line: None,
                        new_line: None,
                    });
                } else {
                    if using_transcript_prior {
                        let banner = if saw_truncated_preview {
                            "── Prior preview truncated; showing transcript-known old lines (current bytes unverified) ──"
                        } else {
                            "── Current disk preview unavailable; showing transcript-known old lines ──"
                        };
                        lines.push(ViewerDiffLine {
                            text: banner.into(),
                            kind: ViewerDiffLineKind::Metadata,
                            old_line: None,
                            new_line: None,
                        });
                    }
                    let ctx_before = prefix.saturating_sub(3);
                    for (idx, row) in old_rows.iter().enumerate().take(prefix).skip(ctx_before) {
                        lines.push(ViewerDiffLine {
                            text: format!(" {}", presentation_text(row, 320)),
                            kind: ViewerDiffLineKind::Context,
                            old_line: Some(idx + 1),
                            new_line: Some(idx + 1),
                        });
                    }
                    for (idx, row) in old_rows.iter().enumerate().take(old_mid_end).skip(prefix) {
                        if lines.len() >= 200 {
                            break;
                        }
                        lines.push(ViewerDiffLine {
                            text: format!("-{}", presentation_text(row, 320)),
                            kind: ViewerDiffLineKind::Removed,
                            old_line: Some(idx + 1),
                            new_line: None,
                        });
                    }
                    for (idx, row) in new_rows.iter().enumerate().take(new_mid_end).skip(prefix) {
                        if lines.len() >= 400 {
                            break;
                        }
                        lines.push(ViewerDiffLine {
                            text: format!("+{}", presentation_text(row, 320)),
                            kind: ViewerDiffLineKind::Added,
                            old_line: None,
                            new_line: Some(idx + 1),
                        });
                    }
                    let ctx_after_end = (old_mid_end + 3).min(old_rows.len());
                    for (offset, idx) in (old_mid_end..ctx_after_end).enumerate() {
                        if lines.len() >= 406 {
                            break;
                        }
                        lines.push(ViewerDiffLine {
                            text: format!(" {}", presentation_text(&old_rows[idx], 320)),
                            kind: ViewerDiffLineKind::Context,
                            old_line: Some(idx + 1),
                            new_line: Some(new_mid_end + offset + 1),
                        });
                    }
                }
            } else {
                lines.push(ViewerDiffLine {
                    text: if saw_truncated_preview {
                        "── Overwriting existing file (prior preview truncated; showing proposed content) ──"
                            .into()
                    } else {
                        "── Overwriting existing file (previous lines unavailable in preview) ──"
                            .into()
                    },
                    kind: ViewerDiffLineKind::Metadata,
                    old_line: None,
                    new_line: None,
                });
                for (i, row) in new_rows.iter().take(200).enumerate() {
                    added += 1;
                    lines.push(ViewerDiffLine {
                        text: format!("+{}", presentation_text(row, 320)),
                        kind: ViewerDiffLineKind::Added,
                        old_line: None,
                        new_line: Some(i + 1),
                    });
                }
            }
        }
        _ => return None,
    }
    (!lines.is_empty()).then_some(ViewerFileDiff {
        path,
        status: Some(status),
        lines,
        added,
        deleted,
    })
}

const fn app_rect(area: Rect) -> Rect {
    area
}

fn transcript_content_rect(layout: ViewportLayout) -> Rect {
    let inset = layout.transcript_inset;
    let top_gap = u16::from(layout.transcript.height >= 6);
    Rect::new(
        layout.center.x + inset,
        layout.transcript.y + top_gap,
        layout.center.width.saturating_sub(inset * 2),
        layout.transcript.height.saturating_sub(top_gap),
    )
}

fn rail_body_rect(right_pane: Rect) -> Rect {
    let top_spacer = u16::from(right_pane.height >= 8);
    let reserve_footer = u16::from(right_pane.height >= 5);
    Rect::new(
        right_pane.x,
        right_pane.y.saturating_add(1 + top_spacer),
        right_pane.width,
        right_pane
            .height
            .saturating_sub(1 + top_spacer + reserve_footer),
    )
}

fn right_reader_body_rect(right_pane: Rect) -> Rect {
    let top_rule = u16::from(right_pane.height >= 10);
    let reserve_footer = u16::from(right_pane.height >= 4);
    Rect::new(
        right_pane.x,
        right_pane.y.saturating_add(1 + top_rule),
        right_pane.width,
        right_pane
            .height
            .saturating_sub(1 + top_rule + reserve_footer),
    )
}

fn active_reader_gutter_cols(model: &SessionUiModel, body_width: u16) -> u16 {
    match &model.viewer_reader {
        Some(RightReaderTarget::File {
            path,
            mode: FileReaderMode::Diff,
            ..
        }) => model
            .viewer
            .active_diff
            .as_ref()
            .filter(|d| d.path == *path && !d.lines.is_empty())
            .map_or(2, |d| DiffReader::gutter_cols(d, body_width)),
        Some(RightReaderTarget::File {
            path,
            mode: FileReaderMode::Source,
            ..
        }) => model
            .viewer
            .active_preview
            .as_ref()
            .filter(|p| p.path == *path && p.unsupported_reason.is_none() && !p.lines.is_empty())
            .map_or(2, |p| CodeReader::gutter_cols(p, body_width)),
        Some(RightReaderTarget::Check { .. }) => 2,
        None => pending_permission_synthetic_diff(model)
            .filter(|_| !model.viewer_manual_override)
            .map_or(0, |d| DiffReader::gutter_cols(&d, body_width)),
    }
}

fn bounded_inset(width: u16, desired: u16) -> u16 {
    desired.min(width.saturating_sub(1) / 2)
}

fn queued_follow_up_preview(model: &SessionUiModel) -> Option<&str> {
    if model.queued_submission.is_some()
        && let Some(pending) = model.pending_submission.as_ref()
    {
        return Some(pending.prompt.as_str());
    }
    None
}

fn viewport_layout(area: Rect, state: VisualState, model: &SessionUiModel) -> ViewportLayout {
    let tier = ViewportTier::for_width(area.width);
    let split = SplitShell {
        right_open: model.right_pane_open,
        mode: active_split_mode(model),
        custom_right_width: model.right_pane_width,
        right_focused: model.focus == SessionFocus::RightPane || model.dragging_split,
    };
    let geo = split.layout(area);
    let center = geo.left;
    let center_tier = ViewportTier::for_width(center.width);
    let inset = bounded_inset(center.width, center_tier.stage_inset());

    let show_top_rule = center.height >= 10;
    let show_context_row = center.height >= 10
        && center.width >= 32
        && model.selected_session().is_some_and(|session| {
            model
                .context_usage
                .as_ref()
                .is_some_and(|(sid, _)| *sid == session.session_id)
        });
    let header_height =
        u16::from(center.height >= 4) + u16::from(show_top_rule || show_context_row);
    let queue_height = u16::from(queued_follow_up_preview(model).is_some() && center.height >= 8);

    // Single-frame Composer (top border + 1..=5 prompt rows + bottom border) + 1 WhisperBar row.
    let inner_w = center.width.saturating_sub(inset * 2);
    let content_w = inner_w.saturating_sub(6).max(1);
    let editor = editor_text(model);
    let editor_rows = if editor.is_empty() {
        1usize
    } else {
        composer_text_layout(editor.as_str(), content_w).rows.len()
    };
    let prompt_rows = u16::try_from(editor_rows.clamp(1, 5)).unwrap_or(1);
    let (meta_left, meta_right) = composer_meta_for_width(model, state, center.width);
    let whisper_rows = if center.height >= 12
        && meta_right.is_empty()
        && composer_notice_active(model, state)
        && display_width(&meta_left) > usize::from(inner_w)
    {
        2
    } else {
        u16::from(center.height >= 5)
    };
    let desired_composer = if center.height >= 5 {
        prompt_rows + 2 + whisper_rows
    } else {
        center.height.min(2)
    };

    let reserve_transcript = u16::from(center.height >= header_height + queue_height + 3);
    let max_composer = center
        .height
        .saturating_sub(header_height + queue_height + reserve_transcript);
    let composer_height = desired_composer.min(max_composer.max(center.height.min(1)));
    let transcript_height = center
        .height
        .saturating_sub(header_height + queue_height + composer_height);

    let queue_y = center
        .bottom()
        .saturating_sub(composer_height + queue_height);
    ViewportLayout {
        app: area,
        tier,
        divider_x: geo.divider_x,
        right_pane: geo.right,
        center,
        header: Rect::new(center.x, center.y, center.width, header_height),
        transcript: Rect::new(
            center.x,
            center.y + header_height,
            center.width,
            transcript_height,
        ),
        queue_bar: Rect::new(center.x, queue_y, center.width, queue_height),
        composer: Rect::new(
            center.x,
            center.bottom().saturating_sub(composer_height),
            center.width,
            composer_height,
        ),
        whisper_rows,
        transcript_inset: inset,
        composer_inset: inset,
    }
}

fn composer_box_rect(layout: ViewportLayout) -> Rect {
    let inset = bounded_inset(layout.composer.width, layout.composer_inset);
    let inner_w = layout.composer.width.saturating_sub(inset * 2);
    let whisper_rows = if layout.composer.height >= 4 {
        layout
            .whisper_rows
            .min(layout.composer.height.saturating_sub(3))
    } else {
        0
    };
    let box_h = layout.composer.height.saturating_sub(whisper_rows).max(1);
    Rect::new(layout.composer.x + inset, layout.composer.y, inner_w, box_h)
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

#[cfg(test)]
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

fn right_pane_tabs(model: &SessionUiModel) -> [UiTabItem<'static>; 2] {
    let changes_count = merged_changed_files(model).len();
    [
        UiTabItem {
            label: RightPaneTab::Changes.label(),
            count: (changes_count > 0).then_some(changes_count),
            active: model.right_pane_tab == RightPaneTab::Changes,
        },
        UiTabItem {
            label: RightPaneTab::Files.label(),
            count: None,
            active: model.right_pane_tab == RightPaneTab::Files,
        },
    ]
}

const RIGHT_RAIL_TRAILING_ACTIONS: [&str; 2] = [glyph::PANE_REFRESH, glyph::PANE_HIDE];

fn right_pane_tab_hitboxes(model: &SessionUiModel, pane: Rect) -> TabHitboxes {
    let tabs = right_pane_tabs(model);
    let strip = TabStrip {
        items: &tabs,
        trailing_actions: &RIGHT_RAIL_TRAILING_ACTIONS,
        bg: model.theme.plane.recessed,
    };
    // Measure hitboxes deterministically using an offscreen 1-row TestBackend frame.
    let mut term = Terminal::new(ratatui::backend::TestBackend::new(
        pane.right().max(1),
        pane.y.saturating_add(1).max(1),
    ))
    .expect("TestBackend is infallible");
    let mut out = TabHitboxes::default();
    let _ = term.draw(|f| {
        out = strip.render(f, Rect::new(pane.x, pane.y, pane.width, 1), &model.theme);
    });
    out
}

fn right_reader_breadcrumb_hitboxes(
    model: &SessionUiModel,
    reader: &RightReaderTarget,
    pane: Rect,
) -> crate::ui::BreadcrumbHitboxes {
    let mut term = Terminal::new(ratatui::backend::TestBackend::new(
        pane.right().max(1),
        pane.y.saturating_add(1).max(1),
    ))
    .expect("TestBackend is infallible");
    let mut out = crate::ui::BreadcrumbHitboxes::default();
    let _ = term.draw(|f| {
        out = render_reader_breadcrumb(f, model, reader, Rect::new(pane.x, pane.y, pane.width, 1));
    });
    out
}

fn render_reader_breadcrumb(
    frame: &mut Frame<'_>,
    model: &SessionUiModel,
    reader: &RightReaderTarget,
    row: Rect,
) -> crate::ui::BreadcrumbHitboxes {
    let theme = &model.theme;
    let bg = theme.plane.recessed;
    match reader {
        RightReaderTarget::File { path, origin, mode } => {
            let changed = merged_changed_files(model);
            let stat = model
                .viewer
                .active_diff
                .as_ref()
                .filter(|d| d.path == *path && (d.added > 0 || d.deleted > 0))
                .map(|d| DiffStat {
                    added: d.added,
                    deleted: d.deleted,
                    binary: false,
                })
                .or_else(|| {
                    changed
                        .iter()
                        .find(|(p, _, _)| p == path)
                        .and_then(|(_, _, st)| st.map(DiffStat::from_viewer))
                });
            let active_seg = match mode {
                FileReaderMode::Diff => 0,
                FileReaderMode::Source => 1,
            };
            let bar = BreadcrumbBar {
                parent: origin.label(),
                subject: path,
                diff_stat: stat,
                has_stepper: changed.len() > 1,
                segmented: Some(Segmented {
                    options: &["Diff", "File"],
                    active: active_seg,
                    bg,
                }),
                bg,
            };
            bar.render(frame, row, theme)
        }
        RightReaderTarget::Check { index } => {
            let checks = session_check_items(model);
            let title = checks.get(*index).map_or("Check", |c| c.title.as_str());
            let bar = BreadcrumbBar {
                parent: RightPaneTab::Changes.label(),
                subject: title,
                diff_stat: None,
                has_stepper: false,
                segmented: None,
                bg,
            };
            bar.render(frame, row, theme)
        }
    }
}

#[allow(clippy::too_many_lines)]
fn render_right_pane(frame: &mut Frame<'_>, model: &SessionUiModel, layout: ViewportLayout) {
    let area = layout.right_pane;
    if area.width < 8 || area.height < 4 {
        return;
    }
    let theme = &model.theme;
    let bg = theme.plane.recessed;

    // 0. Live Agent Follow: auto-preview pending approval diff in Right Reader when open!
    if model.viewer_reader.is_none()
        && !model.viewer_manual_override
        && let Some(diff) = pending_permission_synthetic_diff(model)
    {
        let _ = BreadcrumbBar {
            parent: "Approval",
            subject: &diff.path,
            diff_stat: Some(DiffStat {
                added: diff.added,
                deleted: diff.deleted,
                binary: false,
            }),
            has_stepper: false,
            segmented: None,
            bg,
        }
        .render(frame, Rect::new(area.x, area.y, area.width, 1), theme);
        let body = right_reader_body_rect(area);
        DiffReader {
            diff: &diff,
            v_scroll: model.viewer_v_scroll,
            h_scroll: model.viewer_h_scroll,
            selection: None,
        }
        .render(frame, body, theme);
        if area.height >= 4 {
            WhisperBar {
                left: vec![
                    Span::styled(" ", Style::default().bg(bg)),
                    Span::styled(
                        format!("{} Proposed edit", glyph::GATE),
                        Style::default().fg(theme.accent.caution).bg(bg),
                    ),
                ],
                right: "PgUp/PgDn · Alt+↑/↓ scroll · Alt+←/→ pan ",
                bg,
            }
            .render(
                frame,
                Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1),
                theme,
            );
        }
        return;
    }

    // 1. Drilled-down Full-Height Reader (`54%` Elastic or `50%` Pinned).
    if let Some(reader) = model.viewer_reader.as_ref() {
        let _ = render_reader_breadcrumb(
            frame,
            model,
            reader,
            Rect::new(area.x, area.y, area.width, 1),
        );
        let reserve_footer = u16::from(area.height >= 4);
        let body = right_reader_body_rect(area);
        match reader {
            RightReaderTarget::File {
                path,
                mode: FileReaderMode::Diff,
                ..
            } => {
                if let Some(diff) = model
                    .viewer
                    .active_diff
                    .as_ref()
                    .filter(|d| d.path == *path)
                {
                    DiffReader {
                        diff,
                        v_scroll: model.viewer_v_scroll,
                        h_scroll: model.viewer_h_scroll,
                        selection: model.viewer_line_selection,
                    }
                    .render(frame, body, theme);
                } else if let Some(error) = model.viewer.diff_error.as_deref() {
                    let msg = format!(
                        "  {} {}",
                        glyph::FAIL,
                        clip_to_width(error, usize::from(body.width.saturating_sub(5)))
                    );
                    frame.render_widget(
                        Paragraph::new(Line::from(Span::styled(
                            msg,
                            Style::default().fg(theme.accent.danger).bg(bg),
                        )))
                        .style(Style::default().bg(bg)),
                        body,
                    );
                } else {
                    let empty = ViewerFileDiff {
                        path: path.clone(),
                        status: None,
                        lines: Vec::new(),
                        added: 0,
                        deleted: 0,
                    };
                    if model.viewer.initialized {
                        frame.render_widget(
                            Paragraph::new(Line::from(Span::styled(
                                format!("  {} Loading diff…", glyph::PULSE),
                                theme.muted_on(bg),
                            )))
                            .style(Style::default().bg(bg)),
                            body,
                        );
                    } else {
                        DiffReader {
                            diff: &empty,
                            v_scroll: 0,
                            h_scroll: 0,
                            selection: None,
                        }
                        .render(frame, body, theme);
                    }
                }
            }
            RightReaderTarget::File {
                path,
                mode: FileReaderMode::Source,
                ..
            } => {
                if let Some(preview) = model
                    .viewer
                    .active_preview
                    .as_ref()
                    .filter(|p| p.path == *path)
                {
                    CodeReader {
                        preview,
                        v_scroll: model.viewer_v_scroll,
                        h_scroll: model.viewer_h_scroll,
                        selection: model.viewer_line_selection,
                    }
                    .render(frame, body, theme);
                } else if let Some(error) = model.viewer.preview_error.as_deref() {
                    let msg = format!(
                        "  {} {}",
                        glyph::FAIL,
                        clip_to_width(error, usize::from(body.width.saturating_sub(5)))
                    );
                    frame.render_widget(
                        Paragraph::new(Line::from(Span::styled(
                            msg,
                            Style::default().fg(theme.accent.danger).bg(bg),
                        )))
                        .style(Style::default().bg(bg)),
                        body,
                    );
                } else {
                    frame.render_widget(
                        Paragraph::new(Line::from(Span::styled(
                            format!("  {} Loading preview…", glyph::PULSE),
                            theme.muted_on(bg),
                        )))
                        .style(Style::default().bg(bg)),
                        body,
                    );
                }
            }
            RightReaderTarget::Check { index } => {
                let checks = session_check_items(model);
                if let Some(item) = checks.get(*index) {
                    LogReader {
                        command: item.command.as_deref(),
                        output: &item.output,
                        failed: item.status == CheckItemStatus::Failed,
                        v_scroll: model.viewer_v_scroll,
                        h_scroll: model.viewer_h_scroll,
                    }
                    .render(frame, body, theme);
                }
            }
        }
        if reserve_footer > 0 {
            let mut cite_label = format_active_citation_token(model)
                .map_or_else(|| "Esc rail".to_owned(), |tok| format!("@ cite {tok}"));
            if model.viewer_h_scroll > 0 {
                use std::fmt::Write as _;
                let _ = write!(cite_label, " · col +{}", model.viewer_h_scroll);
            }
            let right_hint = if matches!(reader, RightReaderTarget::File { .. }) {
                "j/k line · d/p mode · Esc rail"
            } else {
                "j/k scroll · Esc rail"
            };
            WhisperBar {
                left: vec![
                    Span::styled(" ", Style::default().bg(bg)),
                    Span::styled(cite_label, Style::default().fg(theme.accent.focus).bg(bg)),
                ],
                right: right_hint,
                bg,
            }
            .render(
                frame,
                Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1),
                theme,
            );
        }
        return;
    }

    // 2. Slim `~30%` Index Rail (`Changes` + `Checks` | `Files` tree).
    let tabs = right_pane_tabs(model);
    let _ = TabStrip {
        items: &tabs,
        trailing_actions: &RIGHT_RAIL_TRAILING_ACTIONS,
        bg,
    }
    .render(frame, Rect::new(area.x, area.y, area.width, 1), theme);

    let reserve_footer = u16::from(area.height >= 5);
    let body = rail_body_rect(area);
    match model.right_pane_tab {
        RightPaneTab::Changes => render_changes_rail(frame, model, body),
        RightPaneTab::Files => render_files_rail(frame, model, body),
    }

    if reserve_footer > 0 {
        let pin_label = if model.right_pane_pinned {
            "Pinned 50%"
        } else {
            "Elastic"
        };
        let branch_or_pin = model
            .viewer
            .branch
            .as_deref()
            .map_or_else(|| pin_label.to_owned(), |b| format!("{b} · {pin_label}"));
        WhisperBar {
            left: vec![
                Span::styled(" ", Style::default().bg(bg)),
                Span::styled(branch_or_pin, theme.muted_on(bg)),
            ],
            right: "^] focus · ^B hide ",
            bg,
        }
        .render(
            frame,
            Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1),
            theme,
        );
    }
}

fn split_change_filename_and_dir(path: &str, max_dir_width: usize) -> (&str, Option<String>) {
    let trimmed = path.trim_end_matches('/');
    let Some((dir, base)) = trimmed.rsplit_once('/') else {
        return (trimmed, None);
    };
    if base.is_empty() || dir.is_empty() || max_dir_width < 4 {
        return (if base.is_empty() { trimmed } else { base }, None);
    }
    if display_width(dir) <= max_dir_width {
        return (base, Some(dir.to_owned()));
    }
    let segs: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() >= 2 {
        let first = segs[0];
        let last = segs[segs.len() - 1];
        let two_seg = format!("{first}/.../{last}");
        if display_width(&two_seg) <= max_dir_width {
            return (base, Some(two_seg));
        }
        let tail_seg = format!(".../{last}");
        if display_width(&tail_seg) <= max_dir_width {
            return (base, Some(tail_seg));
        }
    }
    let clipped = clip_path_left(dir, max_dir_width);
    if clipped.is_empty() {
        (base, None)
    } else {
        (base, Some(clipped))
    }
}

#[allow(clippy::too_many_lines)]
fn render_changes_rail(frame: &mut Frame<'_>, model: &SessionUiModel, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = &model.theme;
    let bg = theme.plane.recessed;
    let changed = merged_changed_files(model);
    let checks = session_check_items(model);

    if changed.is_empty() && checks.is_empty() {
        let hint = if model.viewer.initialized && !model.viewer.is_git_repo {
            "Not a Git repository · turn edits and checks appear here."
        } else {
            "Modified files and verification checks appear here."
        };
        EmptyState {
            mark: &[],
            title: "Working tree clean",
            subtitle: None,
            hint,
            meta_line: None,
            shortcuts: &[],
            bg,
        }
        .render(
            frame,
            Rect::new(
                area.x.saturating_add(1),
                area.y,
                area.width.saturating_sub(2),
                area.height,
            ),
            theme,
        );
        return;
    }

    let total_items = changed.len() + checks.len();
    let selected_item = model.viewer_diff_index.min(total_items.saturating_sub(1));
    let rail_focused = model.focus == SessionFocus::RightPane;
    let mut all_lines = Vec::new();

    for (idx, (path, status, stat)) in changed.iter().enumerate() {
        let is_cur = idx == selected_item;
        let is_sel = is_cur && rail_focused;
        let diff_stat = stat.map(DiffStat::from_viewer);
        let stat_w = diff_stat.map_or(0, DiffStat::width);
        let show_stat = stat_w > 0 && usize::from(area.width) > stat_w + 10;
        let right_reserve = if show_stat { stat_w + 2 } else { 1 };
        let body_budget = usize::from(area.width)
            .saturating_sub(3 + right_reserve)
            .max(1);
        let raw_base =
            path.trim_end_matches('/')
                .rsplit_once('/')
                .map_or(
                    path.as_str(),
                    |(_, b)| if b.is_empty() { path.as_str() } else { b },
                );
        let dir_budget = body_budget.saturating_sub(display_width(raw_base) + 2);
        let (filename, parent_dir) = split_change_filename_and_dir(path, dir_budget);
        all_lines.push(
            ListRow {
                lead: status.badge(),
                lead_color: Some(theme.git_status_color(*status)),
                title: filename,
                title_color: (is_cur && !rail_focused).then_some(theme.ink.primary),
                clip_title_left: false,
                detail: parent_dir.as_deref(),
                right_text: None,
                diff_stat,
                selected: is_sel,
                disabled: false,
                rest_bg: bg,
            }
            .to_line(area.width, theme),
        );
    }

    if !checks.is_empty() {
        if !changed.is_empty() {
            all_lines.push(Line::from(Span::styled("", Style::default().bg(bg))));
        }
        all_lines.push(
            SectionLabel {
                title: "Checks",
                count: Some(checks.len()),
                bg,
            }
            .to_line(area.width, theme),
        );
        for (c_idx, item) in checks.iter().enumerate() {
            let item_idx = changed.len() + c_idx;
            let (lead, color) = match item.status {
                CheckItemStatus::Passed => (glyph::CHECK, theme.accent.positive),
                CheckItemStatus::Failed => (glyph::FAIL, theme.accent.danger),
                CheckItemStatus::Running => (glyph::TERM_PROMPT, theme.accent.positive),
                CheckItemStatus::Recorded => ("·", theme.ink.muted),
            };
            all_lines.push(
                ListRow {
                    lead,
                    lead_color: Some(color),
                    title: &item.title,
                    title_color: None,
                    clip_title_left: false,
                    detail: None,
                    right_text: None,
                    diff_stat: None,
                    selected: item_idx == selected_item && rail_focused,
                    disabled: false,
                    rest_bg: bg,
                }
                .to_line(area.width, theme),
            );
        }
    }

    let body_rows = usize::from(area.height);
    let start = clamped_rail_scroll(model.viewer_v_scroll, body_rows, all_lines.len());
    let visible: Vec<Line<'static>> = all_lines.into_iter().skip(start).take(body_rows).collect();
    frame.render_widget(Paragraph::new(visible).style(Style::default().bg(bg)), area);
}

fn render_files_rail(frame: &mut Frame<'_>, model: &SessionUiModel, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = &model.theme;
    let bg = theme.plane.recessed;
    if let Some(error) = model.viewer.error.as_deref() {
        let msg = format!(
            " {} {}",
            glyph::FAIL,
            clip_to_width(error, usize::from(area.width.saturating_sub(4)))
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                msg,
                Style::default().fg(theme.accent.danger).bg(bg),
            )))
            .style(Style::default().bg(bg)),
            area,
        );
        return;
    }
    if model.viewer.tree.is_empty() {
        let msg = if model.viewer.initialized {
            " Workspace is empty"
        } else {
            " Loading workspace files…"
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, theme.muted_on(bg))))
                .style(Style::default().bg(bg)),
            area,
        );
        return;
    }
    let total = model.viewer.tree.len();
    let selected = model.viewer_tree_index.min(total.saturating_sub(1));
    let body_rows = usize::from(area.height);
    let start = clamped_rail_scroll(model.viewer_v_scroll, body_rows, total);
    let rail_focused = model.focus == SessionFocus::RightPane;
    let lines: Vec<Line<'static>> = model
        .viewer
        .tree
        .iter()
        .enumerate()
        .skip(start)
        .take(body_rows)
        .map(|(idx, entry)| {
            TreeRow {
                depth: entry.depth,
                is_dir: entry.is_dir,
                is_expanded: entry.is_expanded,
                name: &entry.name,
                status: entry.status,
                selected: idx == selected && rail_focused,
                rest_bg: bg,
            }
            .to_line(area.width, theme)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines).style(Style::default().bg(bg)), area);
}

fn header_status_signal<'a>(
    model: &SessionUiModel,
    visual_state: VisualState,
    running_label: &'a str,
) -> StatusSignal<'a> {
    if model.connection != ConnectionState::Connected {
        return StatusSignal::Unknown(connection_label(model.connection));
    }
    if model.pending_compaction.is_some() {
        return StatusSignal::Compacting;
    }
    match visual_state {
        VisualState::Idle | VisualState::Complete => StatusSignal::Idle,
        VisualState::Permission => StatusSignal::Waiting("Approval"),
        VisualState::Reconciliation => StatusSignal::Unknown("Reconcile"),
        VisualState::Active => {
            let Some(session) = model.selected_session() else {
                return StatusSignal::Running("Starting");
            };
            match session.lifecycle {
                SessionLifecycle::WaitingInput => StatusSignal::Waiting("Input"),
                SessionLifecycle::Interrupted => StatusSignal::Waiting("Interrupted"),
                SessionLifecycle::Failed => StatusSignal::Failed("Failed"),
                SessionLifecycle::Ready => StatusSignal::Idle,
                SessionLifecycle::Running
                | SessionLifecycle::WaitingPermission
                | SessionLifecycle::ReconciliationRequired => StatusSignal::Running(running_label),
            }
        }
    }
}

fn render_header(
    frame: &mut Frame<'_>,
    model: &SessionUiModel,
    visual_state: VisualState,
    layout: ViewportLayout,
) {
    if layout.header.height == 0 {
        return;
    }
    let theme = &model.theme;
    let inset = layout.transcript_inset;
    let width = layout.center.width.saturating_sub(inset * 2);
    if width == 0 {
        return;
    }
    let x = layout.center.x + inset;
    let title = "Latte Code";

    let trailing_owned: Option<(String, Color)> =
        if !model.right_pane_open && layout.app.width >= 104 && width >= 28 {
            Some(("^B Pane".into(), theme.ink.muted))
        } else if let Some(ws) = active_workspace_display(model) {
            let budget = usize::from(width / 2).max(10);
            Some((clip_path_left(&ws, budget), theme.ink.muted))
        } else {
            None
        };
    let trailing_ref = trailing_owned
        .as_ref()
        .map(|(label, color)| (label.as_str(), *color));

    let running_label = active_elapsed_badge(model)
        .map_or_else(|| "Running".to_owned(), |el| format!("Running · {el}"));
    let _ = HeaderBar {
        title,
        signal: header_status_signal(model, visual_state, &running_label),
        anim_frame: model.anim_frame,
        trailing: trailing_ref,
        bg: theme.plane.canvas,
    }
    .render(frame, Rect::new(x, layout.header.y, width, 1), theme);

    // Fixed top-right `«` show-sidebar quick-button sharing the exact same 3 cells
    // (`app.right() - 3 .. app.right()`, row 0) as the open sidebar's `»` hide button.
    if !model.right_pane_open && layout.app.width >= 104 {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {} ", glyph::PANE_SHOW),
                theme.muted_on(theme.plane.canvas),
            ))),
            Rect::new(layout.app.right().saturating_sub(3), layout.header.y, 3, 1),
        );
    }

    if layout.header.height >= 2 {
        let rule_y = layout.header.y + 1;
        let rule_style = Style::default().fg(theme.ink.border).bg(theme.plane.canvas);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "─".repeat(usize::from(layout.center.width)),
                rule_style,
            ))),
            Rect::new(layout.center.x, rule_y, layout.center.width, 1),
        );
        if let Some(div_x) = layout.divider_x {
            let cross_style = if model.focus == SessionFocus::RightPane || model.dragging_split {
                Style::default()
                    .fg(theme.focus_border())
                    .bg(theme.plane.canvas)
            } else {
                rule_style
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled("┼", cross_style))),
                Rect::new(div_x, rule_y, 1, 1),
            );
        }
        if layout.right_pane.width > 0 {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "─".repeat(usize::from(layout.right_pane.width)),
                    Style::default()
                        .fg(theme.ink.border)
                        .bg(theme.plane.recessed),
                ))),
                Rect::new(layout.right_pane.x, rule_y, layout.right_pane.width, 1),
            );
        }
        if layout.center.width >= 32
            && layout.center.height >= 10
            && let Some(session) = model.selected_session()
        {
            render_context_meter(
                frame,
                model,
                session.session_id,
                Rect::new(layout.center.x, rule_y, layout.center.width, 1),
            );
        }
    }
}

fn render_context_meter(
    frame: &mut Frame<'_>,
    model: &SessionUiModel,
    session_id: SessionId,
    area: Rect,
) {
    let Some((_, usage)) = model
        .context_usage
        .as_ref()
        .filter(|(meter_session, _)| *meter_session == session_id)
    else {
        return;
    };
    let theme = &model.theme;
    let bg = theme.plane.canvas;
    let rule_style = Style::default().fg(theme.ink.border).bg(bg);
    let byte_budget = usage.request_budget_bytes.max(1);
    let byte_percent = usage.used_bytes.saturating_mul(100).min(100 * byte_budget) / byte_budget;
    let percent = if usage.estimated_budget_tokens > 0 {
        let tok_budget = usage.estimated_budget_tokens;
        let tok_percent = usage
            .estimated_used_tokens
            .saturating_mul(100)
            .min(100 * tok_budget)
            / tok_budget;
        byte_percent.max(tok_percent)
    } else {
        byte_percent
    };
    let mut meter_spans = vec![
        Span::styled(" ", Style::default().bg(bg)),
        Span::styled(format!("Context {percent}%"), theme.faint_on(bg)),
        Span::styled(
            format!(
                "  ~{}/{} tokens",
                usage.estimated_used_tokens, usage.estimated_budget_tokens
            ),
            theme.faint_on(bg),
        ),
    ];
    if usage.discarded_segments > 0 {
        meter_spans.push(Span::styled(
            format!("  · {} older segment(s) omitted", usage.discarded_segments),
            Style::default().fg(theme.accent.caution).bg(bg),
        ));
    }
    if usage.proactive_compaction_due {
        meter_spans.push(Span::styled(
            "  · compaction due",
            Style::default()
                .fg(theme.accent.caution)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        ));
    }
    meter_spans.push(Span::styled(" ", Style::default().bg(bg)));
    let meter_w: usize = meter_spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let total_w = usize::from(area.width);
    if meter_w + 4 <= total_w {
        let right_rules = 2usize;
        let left_rules = total_w.saturating_sub(meter_w + right_rules);
        let mut full = Vec::with_capacity(meter_spans.len() + 2);
        full.push(Span::styled("─".repeat(left_rules), rule_style));
        full.extend(meter_spans);
        full.push(Span::styled("─".repeat(right_rules), rule_style));
        frame.render_widget(Paragraph::new(Line::from(full)), area);
    } else {
        frame.render_widget(
            Paragraph::new(Line::from(meter_spans)).style(Style::default().bg(bg)),
            area,
        );
    }
}

fn render_welcome(frame: &mut Frame<'_>, model: &SessionUiModel, layout: ViewportLayout) {
    if layout.transcript.height == 0 {
        return;
    }
    let theme = &model.theme;
    let bg = theme.plane.canvas;
    let inset = layout.transcript_inset;
    let width = layout.center.width.saturating_sub(inset * 2);
    if width == 0 {
        return;
    }
    let x = layout.center.x + inset;
    let mut top_y = layout.transcript.y;
    let mut avail_h = layout.transcript.height;

    if let Some(error) = model.submission_error.as_deref()
        && avail_h >= 2
    {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(vec![
                    Span::styled(
                        format!("{} ", glyph::FAIL),
                        Style::default()
                            .fg(theme.accent.danger)
                            .bg(bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        clip_to_width(error, usize::from(width.saturating_sub(3))),
                        Style::default().fg(theme.accent.danger).bg(bg),
                    ),
                ]),
                Line::from(Span::styled(
                    "Your prompt has been restored in the composer.",
                    theme.secondary_on(bg),
                )),
            ])
            .style(Style::default().bg(bg)),
            Rect::new(x, top_y, width, 2),
        );
        top_y = top_y.saturating_add(3);
        avail_h = avail_h.saturating_sub(3);
    }

    let reserve_conn = u16::from(model.connection != ConnectionState::Connected && avail_h >= 2);
    let empty_h = avail_h.saturating_sub(reserve_conn);
    if empty_h > 0 {
        let cup: &[&str] = if width < 52 {
            &[" ╱ ╱", "╭───╮", "│   ├╮", "╰───╯╯"]
        } else {
            &[" ╱ ╱ ╱", "╭────╮", "│    ├╮", "╰────╯╯"]
        };
        let version = format!("v{}", env!("CARGO_PKG_VERSION"));
        let model_lbl = active_model_label(model);
        let meta = match active_workspace_display(model) {
            Some(ws) => format!(
                "{} · {} · {}",
                clip_path_left(&ws, usize::from(width / 2).max(12)),
                model_lbl,
                model.permission_mode.label()
            ),
            None => format!("{model_lbl} · {}", model.permission_mode.label()),
        };
        EmptyState {
            mark: cup,
            title: "Latte Code",
            subtitle: Some(&version),
            hint: "Tip: Describe an outcome. Latte Code will inspect, edit, and verify the repository.",
            meta_line: Some(&meta),
            shortcuts: &[
                ("/", "commands"),
                ("@", "mention file"),
                ("^S", "sessions"),
                ("^K", "model"),
                ("^B", "pane"),
            ],
            bg,
        }
        .render(frame, Rect::new(x, top_y, width, empty_h), theme);
    }

    if model.connection != ConnectionState::Connected {
        let msg = format!(
            "{} {} · actions disabled until the transcript can be refreshed",
            glyph::UNKNOWN,
            connection_label(model.connection)
        );
        let conn_y = layout.transcript.bottom().saturating_sub(1);
        frame.render_widget(
            Paragraph::new(clip_to_width(&msg, usize::from(width)))
                .style(Style::default().fg(theme.accent.caution).bg(bg)),
            Rect::new(x, conn_y, width, 1),
        );
    }
}

#[allow(clippy::too_many_lines)]
fn render_transcript(
    frame: &mut Frame<'_>,
    model: &SessionUiModel,
    _visual_state: VisualState,
    layout: ViewportLayout,
) {
    if layout.transcript.height == 0 {
        return;
    }
    let theme = &model.theme;
    let area = transcript_content_rect(layout);
    if area.width == 0 || area.height == 0 {
        return;
    }

    let (lines, _) = build_transcript_lines(model, area.width);
    let rendered_line_count = lines.len();
    let paragraph = Paragraph::new(lines).style(theme.canvas_style());
    let maximum_top_offset = rendered_line_count.saturating_sub(usize::from(area.height));
    let rows_above_tail = usize::from(model.scroll).min(maximum_top_offset);
    let top_offset = maximum_top_offset.saturating_sub(rows_above_tail);
    frame.render_widget(
        paragraph.scroll((u16::try_from(top_offset).unwrap_or(u16::MAX), 0)),
        area,
    );
}

#[allow(clippy::too_many_lines)]
fn build_transcript_lines(
    model: &SessionUiModel,
    width: u16,
) -> (
    Vec<Line<'static>>,
    std::collections::BTreeMap<usize, TranscriptClickTarget>,
) {
    let theme = &model.theme;
    let bg = theme.plane.canvas;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut click_targets = std::collections::BTreeMap::new();
    if width == 0 {
        return (lines, click_targets);
    }
    let mut action_index = 0usize;
    if let Some(pending) = model.pending_submission.as_ref()
        && model.queued_submission.is_none()
    {
        render_message_lines(
            &mut lines,
            TranscriptKind::User,
            &pending.prompt,
            None,
            width,
            theme,
        );
    }
    if let Some(session) = model.selected_session() {
        if session_has_loadable_older_history(model, session) {
            let loading_this = model
                .loading_older_transcript
                .is_some_and(|(sid, _)| sid == session.session_id);
            let banner = if loading_this {
                "[⟳ earlier transcript cards are omitted — loading older history…]"
            } else {
                "[↑ earlier transcript cards are omitted — scroll up or click to load older history]"
            };
            for row in word_wrap(banner, width.max(1)) {
                let row_idx = lines.len();
                lines.push(Line::from(Span::styled(row, theme.faint_on(bg))));
                click_targets.insert(row_idx, TranscriptClickTarget::LoadOlderHistory);
            }
            lines.push(Line::from(""));
        }
        let groups = project_transcript(session);
        let multi_turn = groups.iter().filter(|g| g.turn_id.is_some()).count() > 1;

        for group in groups {
            let last_action_index = group
                .items
                .iter()
                .rposition(|item| matches!(item, PresentationItem::Action { .. }));
            let has_later_success = |from: usize, items: &[PresentationItem]| -> bool {
                items[from + 1..].iter().any(|it| {
                    matches!(
                        it,
                        PresentationItem::Action {
                            state: ActivityState::Succeeded,
                            ..
                        }
                    )
                })
            };
            let fold_clusters = !model.tools_expanded && model.focus != SessionFocus::Navigation;
            let items = group.items;
            if multi_turn && group.turn_id.is_some() && !items.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!("── {}", group.heading),
                    theme.faint_on(bg),
                )));
            }
            let mut item_index = 0usize;
            let mut prev_was_tool = false;
            let mut prev_was_prose = false;

            while item_index < items.len() {
                if fold_clusters && is_quiet_permission_noise(&items[item_index]) {
                    item_index += 1;
                    continue;
                }
                // Graded failure folding (`DESIGN.md`): completed steps and recovered
                // intermediate failures fold into one 1-line `DisclosureRow`; unrecovered
                // tail failures remain visible as `✕` `StepRow`s!
                if fold_clusters
                    && is_foldable_cluster_action(
                        &items[item_index],
                        &model.expanded_actions,
                        has_later_success(item_index, &items),
                    )
                {
                    let mut end = item_index;
                    let mut cluster_names = Vec::new();
                    while end < items.len() {
                        if is_quiet_permission_noise(&items[end]) {
                            end += 1;
                            continue;
                        }
                        if is_foldable_cluster_action(
                            &items[end],
                            &model.expanded_actions,
                            has_later_success(end, &items),
                        ) && let PresentationItem::Action { name, .. } = &items[end]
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
                        let base_summary = summarize_tool_cluster(&cluster_names);
                        let summary_text =
                            format!("{base_summary} · {} steps", cluster_names.len());
                        let header_line_index = lines.len();
                        lines.push(
                            DisclosureRow {
                                expanded: false,
                                lead_override: None,
                                summary: &summary_text,
                                summary_color: None,
                                diff_stat: None,
                                hint: Some("^O details"),
                                bg,
                            }
                            .to_line(width, theme),
                        );
                        click_targets.insert(header_line_index, TranscriptClickTarget::ToolsGlobal);
                        action_index = action_index.saturating_add(cluster_names.len());
                        item_index = end;
                        prev_was_tool = true;
                        prev_was_prose = false;
                        continue;
                    }
                }

                match &items[item_index] {
                    PresentationItem::Thinking { key, text } => {
                        if prev_was_prose {
                            lines.push(Line::from(""));
                        }
                        let expanded = model.tools_expanded ^ model.toggled_thinking.contains(key);
                        let summary_text = if expanded {
                            "Thought".to_owned()
                        } else {
                            thinking_preview_summary("Thought", text, false)
                        };
                        let header_line_index = lines.len();
                        lines.push(
                            DisclosureRow {
                                expanded,
                                lead_override: None,
                                summary: &summary_text,
                                summary_color: Some(if expanded {
                                    theme.ink.secondary
                                } else {
                                    theme.ink.muted
                                }),
                                diff_stat: None,
                                hint: expanded.then_some("hide"),
                                bg,
                            }
                            .to_line(width, theme),
                        );
                        click_targets.insert(
                            header_line_index,
                            TranscriptClickTarget::Thinking(key.clone()),
                        );
                        if expanded {
                            let well_width = width.saturating_sub(4).max(8);
                            let clean_thinking = crate::ui::sanitize_terminal_text(text);
                            let trimmed_thinking = clean_thinking.trim_end_matches(['\r', '\n']);
                            let wrapped = word_wrap(trimmed_thinking, well_width);
                            for detail in wrapped.iter().take(16) {
                                let body_line_index = lines.len();
                                lines.push(well_line(detail, width, theme.ink.muted, theme));
                                click_targets.insert(
                                    body_line_index,
                                    TranscriptClickTarget::Thinking(key.clone()),
                                );
                            }
                            if wrapped.len() > 16 {
                                let more_line_index = lines.len();
                                lines.push(well_line(
                                    &format!("… ({} more lines)", wrapped.len() - 16),
                                    width,
                                    theme.ink.faint,
                                    theme,
                                ));
                                click_targets.insert(
                                    more_line_index,
                                    TranscriptClickTarget::Thinking(key.clone()),
                                );
                            }
                            lines.push(Line::from(""));
                        }
                        prev_was_tool = !expanded;
                        prev_was_prose = false;
                    }
                    PresentationItem::Message {
                        kind,
                        text,
                        failure_code,
                    } => {
                        if prev_was_tool && *kind != TranscriptKind::User {
                            lines.push(Line::from(""));
                        }
                        render_message_lines(&mut lines, *kind, text, *failure_code, width, theme);
                        prev_was_tool = false;
                        prev_was_prose =
                            matches!(kind, TranscriptKind::Assistant | TranscriptKind::Completion);
                    }
                    PresentationItem::Completion { text, handoff } => {
                        if prev_was_tool {
                            lines.push(Line::from(""));
                        }
                        render_completion_lines(&mut lines, text, handoff.as_ref(), width, theme);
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
                        let (clean_verb, clean_target) =
                            if model.focus == SessionFocus::Navigation || expanded {
                                (name.clone(), summary.clone())
                            } else {
                                clean_tool_label_and_summary(name, summary)
                            };
                        let has_details = !metadata.is_empty() || result.is_some();
                        let trailing_hint = if !has_details {
                            None
                        } else if !expanded && last_action_index == Some(item_index) {
                            Some("^O details")
                        } else if expanded && last_action_index == Some(item_index) {
                            Some("^O hide")
                        } else {
                            None
                        };
                        let step_state = match state {
                            ActivityState::Succeeded | ActivityState::Recorded => {
                                StepState::Completed
                            }
                            ActivityState::Running => StepState::Running,
                            ActivityState::Waiting => StepState::Waiting,
                            ActivityState::Failed => StepState::Failed,
                        };
                        let header_line_index = lines.len();
                        lines.push(
                            StepRow {
                                verb: &clean_verb,
                                target: &clean_target,
                                state: step_state,
                                selected,
                                anim_frame: model.anim_frame,
                                trailing_hint,
                            }
                            .to_line(width, theme),
                        );
                        if has_details {
                            click_targets.insert(
                                header_line_index,
                                if model.tools_expanded {
                                    TranscriptClickTarget::ToolsGlobal
                                } else {
                                    TranscriptClickTarget::Action(key.clone())
                                },
                            );
                        }
                        if expanded && has_details {
                            let action_toggle_target = if model.tools_expanded {
                                TranscriptClickTarget::ToolsGlobal
                            } else {
                                TranscriptClickTarget::Action(key.clone())
                            };
                            let well_width = width.saturating_sub(4).max(8);
                            for (label, value) in metadata {
                                for (index, detail) in
                                    word_wrap(&format!("{label}: {value}"), well_width)
                                        .into_iter()
                                        .take(4)
                                        .enumerate()
                                {
                                    let detail_line_index = lines.len();
                                    lines.push(well_line(
                                        &detail,
                                        width,
                                        if index == 0 {
                                            theme.ink.secondary
                                        } else {
                                            theme.ink.muted
                                        },
                                        theme,
                                    ));
                                    click_targets
                                        .insert(detail_line_index, action_toggle_target.clone());
                                }
                            }
                            if let Some(res) = result.as_ref() {
                                let clean_res = crate::ui::sanitize_terminal_text(&res.text);
                                for detail in word_wrap(&clean_res, well_width).into_iter().take(6)
                                {
                                    let res_line_index = lines.len();
                                    lines.push(well_line(
                                        &detail,
                                        width,
                                        if res.failed {
                                            theme.accent.danger
                                        } else {
                                            theme.ink.muted
                                        },
                                        theme,
                                    ));
                                    click_targets
                                        .insert(res_line_index, action_toggle_target.clone());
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
    }

    for progress in &model.progress {
        if model
            .selected_session()
            .is_none_or(|session| session.active_turn_id != Some(progress_turn_id(progress)))
        {
            continue;
        }
        match progress {
            SessionTransientProgress::ThinkingDelta { text, .. } if !text.trim().is_empty() => {
                let safe = presentation_text(text, latte_core::SESSION_TEXT_CAP_BYTES);
                if !safe.trim().is_empty() {
                    let live_key = "thinking:live";
                    let expanded = !model.toggled_thinking.contains(live_key);
                    let summary_text = if expanded {
                        "Thinking…".to_owned()
                    } else {
                        thinking_preview_summary("Thinking…", &safe, true)
                    };
                    let header_line_index = lines.len();
                    lines.push(
                        DisclosureRow {
                            expanded,
                            lead_override: None,
                            summary: &summary_text,
                            summary_color: Some(if expanded {
                                theme.ink.secondary
                            } else {
                                theme.ink.muted
                            }),
                            diff_stat: None,
                            hint: Some(if expanded { "hide" } else { "show" }),
                            bg,
                        }
                        .to_line(width, theme),
                    );
                    click_targets.insert(
                        header_line_index,
                        TranscriptClickTarget::Thinking(live_key.to_owned()),
                    );
                    if expanded {
                        let well_width = width.saturating_sub(4).max(8);
                        let clean_thinking = crate::ui::sanitize_terminal_text(&safe);
                        let trimmed_thinking = clean_thinking.trim_end_matches(['\r', '\n']);
                        let wrapped = word_wrap(trimmed_thinking, well_width);
                        let start = wrapped.len().saturating_sub(8);
                        if start > 0 {
                            lines.push(well_line(
                                &format!("… ({start} earlier lines)"),
                                width,
                                theme.ink.faint,
                                theme,
                            ));
                        }
                        for detail in &wrapped[start..] {
                            lines.push(well_line(detail, width, theme.ink.muted, theme));
                        }
                        lines.push(Line::from(""));
                    }
                }
            }
            SessionTransientProgress::AssistantDelta { text, .. } => {
                let safe = presentation_text(text, latte_core::SESSION_TEXT_CAP_BYTES);
                lines.extend((MarkdownProse { text: &safe }).to_lines(width, theme));
            }
            SessionTransientProgress::ToolProgress { name, detail, .. }
                if !detail.trim().is_empty() =>
            {
                let (clean_verb, _) = clean_tool_label_and_summary(name, "");
                let body = format!("{clean_verb}: {}", presentation_text(detail, 240));
                let clipped = clip_to_width(&body, usize::from(width.saturating_sub(6)).max(1));
                lines.push(Line::from(vec![
                    Span::styled("   ↳ ", theme.faint_on(bg)),
                    Span::styled(clipped, theme.muted_on(bg)),
                ]));
            }
            SessionTransientProgress::ThinkingDelta { .. }
            | SessionTransientProgress::ToolProgress { .. }
            | SessionTransientProgress::ProviderAttempt { .. } => {}
        }
    }

    if let Some(working) = derive_working_status(model) {
        if !lines.is_empty()
            && lines
                .last()
                .is_some_and(|last| last.spans.iter().any(|s| !s.content.trim().is_empty()))
        {
            lines.push(Line::from(""));
        }
        match working.kind {
            WorkingStatusKind::WavePulse => {
                let mut spans = pulse_wave_spans(model.anim_frame, theme.accent.focus, bg, theme);
                let elapsed_str = active_elapsed_badge(model)
                    .map_or_else(String::new, |el| format!("{}{el}", glyph::SEP));
                let budget = usize::from(width)
                    .saturating_sub(4 + display_width(&elapsed_str))
                    .max(1);
                let clipped_label = clip_to_width(&working.label, budget);
                spans.push(Span::styled(
                    format!(" {clipped_label}"),
                    theme.secondary_on(bg),
                ));
                if !elapsed_str.is_empty() {
                    spans.push(Span::styled(elapsed_str, theme.faint_on(bg)));
                }
                lines.push(Line::from(spans));
            }
            WorkingStatusKind::Unknown => {
                let clipped =
                    clip_to_width(&working.label, usize::from(width.saturating_sub(3)).max(1));
                lines.push(Line::from(StatusSignal::Unknown(&clipped).spans_animated(
                    model.anim_frame,
                    theme,
                    bg,
                )));
            }
        }
    }

    (lines, click_targets)
}

fn well_line(content: &str, width: u16, fg: Color, theme: &Theme) -> Line<'static> {
    let well_bg = theme.plane.recessed;
    let total = usize::from(width);
    let inner = total.saturating_sub(4);
    let clipped = clip_to_width(content, inner);
    let pad = inner.saturating_sub(display_width(&clipped));
    Line::from(vec![
        Span::styled("  ", Style::default().bg(well_bg)),
        Span::styled(clipped, Style::default().fg(fg).bg(well_bg)),
        Span::styled(
            format!("{}  ", " ".repeat(pad)),
            Style::default().bg(well_bg),
        ),
    ])
}

fn render_message_lines(
    lines: &mut Vec<Line<'static>>,
    kind: TranscriptKind,
    text: &str,
    failure_code: Option<FailureCode>,
    width: u16,
    theme: &Theme,
) {
    let bg = theme.plane.canvas;
    if kind == TranscriptKind::User {
        lines.extend(SurfaceBlock { text }.to_lines(width, theme));
        return;
    }
    if kind == TranscriptKind::Completion || kind == TranscriptKind::Assistant {
        lines.extend(MarkdownProse { text }.to_lines(width, theme));
        return;
    }
    if kind == TranscriptKind::Failure {
        let (sigil, label, color) = match failure_code {
            Some(FailureCode::PermissionDenied) => {
                (glyph::GATE, "Permission denied", theme.accent.caution)
            }
            Some(FailureCode::Cancelled) => (glyph::GATE, "Cancelled", theme.accent.caution),
            _ => (glyph::FAIL, "Failed", theme.accent.danger),
        };
        let trimmed_text = text.trim();
        let full = if trimmed_text.is_empty() || trimmed_text.eq_ignore_ascii_case(label) {
            label.to_owned()
        } else {
            format!("{label} · {text}")
        };
        let wrapped = word_wrap(&full, width.saturating_sub(3).max(1));
        for (idx, row) in wrapped.into_iter().enumerate() {
            if idx == 0 {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{sigil} "),
                        Style::default()
                            .fg(color)
                            .bg(bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        row,
                        Style::default()
                            .fg(color)
                            .bg(bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
            } else {
                lines.push(Line::from(Span::styled(
                    format!("  {row}"),
                    theme.secondary_on(bg),
                )));
            }
        }
        return;
    }
    let (prefix, color) = match kind {
        TranscriptKind::User
        | TranscriptKind::Completion
        | TranscriptKind::Assistant
        | TranscriptKind::Failure => unreachable!(),
        TranscriptKind::Permission => (
            format!("{} Permission · ", glyph::GATE),
            theme.accent.caution,
        ),
        TranscriptKind::Input => ("? Input · ".into(), theme.accent.focus),
        TranscriptKind::System => ("· ".into(), theme.ink.muted),
        TranscriptKind::CompactSummary => ("▸ Compacted · ".into(), theme.ink.muted),
        TranscriptKind::ToolResultElision => ("▸ Elided tool results · ".into(), theme.ink.muted),
        TranscriptKind::ToolCall | TranscriptKind::ToolResult => ("· ".into(), theme.ink.secondary),
    };
    let style = Style::default().fg(color).bg(bg);
    let prefix_width = u16::try_from(display_width(&prefix)).unwrap_or(width);
    for (index, row) in word_wrap(text, width.saturating_sub(prefix_width).max(1))
        .into_iter()
        .enumerate()
    {
        lines.push(Line::from(Span::styled(
            format!("{}{row}", if index == 0 { prefix.as_str() } else { "  " }),
            style,
        )));
    }
}

fn render_completion_lines(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    handoff: Option<&latte_core::Handoff>,
    width: u16,
    theme: &Theme,
) {
    let bg = theme.plane.canvas;
    lines.extend(MarkdownProse { text }.to_lines(width, theme));
    let Some(handoff) = handoff else {
        return;
    };
    if handoff.files_changed.is_empty() && handoff.evidence.is_empty() {
        return;
    }
    lines.push(Line::from(""));
    if !handoff.files_changed.is_empty() {
        let joined = handoff.files_changed.join(", ");
        for (idx, row) in word_wrap(&joined, width.saturating_sub(10).max(4))
            .into_iter()
            .enumerate()
        {
            let lead = if idx == 0 { "Changed   " } else { "          " };
            lines.push(Line::from(vec![
                Span::styled(lead, theme.muted_on(bg)),
                Span::styled(row, theme.secondary_on(bg)),
            ]));
        }
    }
    for evidence in &handoff.evidence {
        let (symbol, color) = match evidence.status {
            latte_core::VerificationStatus::Passed => (glyph::CHECK, theme.accent.positive),
            latte_core::VerificationStatus::Failed => (glyph::FAIL, theme.accent.danger),
            latte_core::VerificationStatus::NotRun => ("·", theme.accent.caution),
        };
        let detail = format_verification_evidence(evidence);
        for (index, row) in word_wrap(&detail, width.saturating_sub(4).max(4))
            .into_iter()
            .enumerate()
        {
            if index == 0 {
                lines.push(Line::from(vec![
                    Span::styled(format!("{symbol} "), Style::default().fg(color).bg(bg)),
                    Span::styled(row, theme.secondary_on(bg)),
                ]));
            } else {
                lines.push(Line::from(Span::styled(
                    format!("  {row}"),
                    theme.muted_on(bg),
                )));
            }
        }
    }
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

fn is_foldable_cluster_action(
    item: &PresentationItem,
    expanded_actions: &BTreeSet<String>,
    recovered_later: bool,
) -> bool {
    match item {
        PresentationItem::Action {
            key,
            state: ActivityState::Succeeded | ActivityState::Recorded,
            ..
        } => !expanded_actions.contains(key),
        PresentationItem::Action {
            key,
            state: ActivityState::Failed,
            ..
        } => recovered_later && !expanded_actions.contains(key),
        _ => false,
    }
}

#[cfg(test)]
fn render_progress(
    lines: &mut Vec<Line<'static>>,
    progress: &SessionTransientProgress,
    width: u16,
    theme: &Theme,
) {
    let bg = theme.plane.canvas;
    if let SessionTransientProgress::AssistantDelta { text, .. } = progress {
        let safe = presentation_text(text, latte_core::SESSION_TEXT_CAP_BYTES);
        for mut line in (MarkdownProse { text: &safe }).to_lines(width, theme) {
            for span in &mut line.spans {
                if span.style.fg == Some(theme.ink.primary) {
                    span.style.fg = Some(theme.ink.secondary);
                }
            }
            lines.push(line);
        }
    } else {
        let msg = progress_text(progress);
        for (idx, row) in word_wrap(&msg, width.saturating_sub(4).max(1))
            .into_iter()
            .enumerate()
        {
            if idx == 0 {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("{} ", glyph::PULSE),
                        Style::default().fg(theme.accent.positive).bg(bg),
                    ),
                    Span::styled(row, theme.muted_on(bg)),
                ]));
            } else {
                lines.push(Line::from(Span::styled(
                    format!("    {row}"),
                    theme.muted_on(bg),
                )));
            }
        }
    }
}

fn render_queue_bar(frame: &mut Frame<'_>, model: &SessionUiModel, layout: ViewportLayout) {
    if layout.queue_bar.height == 0 {
        return;
    }
    let Some(preview) = queued_follow_up_preview(model) else {
        return;
    };
    let inset = bounded_inset(layout.queue_bar.width, layout.composer_inset);
    let inner = Rect::new(
        layout.queue_bar.x + inset,
        layout.queue_bar.y,
        layout.queue_bar.width.saturating_sub(inset * 2),
        1,
    );
    QueueBar {
        prompt_preview: preview,
        hint: "/cancel to abort & restore",
    }
    .render(frame, inner, &model.theme);
}

#[allow(clippy::too_many_lines)]
fn render_composer(
    frame: &mut Frame<'_>,
    model: &SessionUiModel,
    visual_state: VisualState,
    layout: ViewportLayout,
) {
    let area = layout.composer;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = &model.theme;
    let waiting_input_prompt = model.selected_session().and_then(|session| {
        let Some(SessionPendingRequest::Input { prompt, .. }) = session.pending.as_ref() else {
            return None;
        };
        Some(presentation_text(prompt, 160))
    });

    let placeholder: Option<String> =
        if model.pending_submission.is_some() && model.composer.is_empty() {
            Some(if model.queued_submission.is_some() {
                "Follow-up queued…".into()
            } else {
                "Submitting…".into()
            })
        } else if visual_state == VisualState::Reconciliation {
            Some("Resolve the unknown effect outcome before continuing".into())
        } else if visual_state == VisualState::Permission {
            Some("Resolve the permission request above to continue".into())
        } else if let Some(prompt) = waiting_input_prompt.as_deref() {
            model.input.is_empty().then(|| prompt.to_owned())
        } else if model.composer.is_empty() {
            let has_history = visual_state == VisualState::Complete
                || model
                    .selected_session()
                    .is_some_and(|s| !s.turns.is_empty() || !s.transcript.entries.is_empty());
            Some(if has_history {
                "Ask a follow-up, /command, or @file".into()
            } else {
                "Ask Latte Code to change this repository".into()
            })
        } else {
            None
        };

    let float_tray_open = model.help
        || model.command_palette
        || model.session_picker
        || model.model_picker.is_some()
        || !slash_popup_suggestions(model).is_empty()
        || !file_mention_candidates(model).is_empty();

    let state = if matches!(
        visual_state,
        VisualState::Permission | VisualState::Reconciliation
    ) {
        ComposerState::Caution
    } else if waiting_input_prompt.is_some() {
        ComposerState::AnsweringQuestion
    } else if model.pending_submission.is_some() && model.composer.is_empty() {
        ComposerState::Locked
    } else if model.focus != SessionFocus::Composer || float_tray_open {
        ComposerState::Unfocused
    } else if model.permission_mode == latte_core::PermissionMode::FullAuto {
        ComposerState::Caution
    } else {
        ComposerState::Focused
    };

    let box_rect = composer_box_rect(layout);
    let inplace_safety = has_inplace_safety_tray(model, visual_state)
        && layout.app.height >= 12
        && box_rect.height >= 3;
    if !inplace_safety {
        let framed = box_rect.height >= 3 && box_rect.width >= 12;
        let lead_cols: u16 = if framed { 3 } else { 2 };
        let content_width = if framed {
            box_rect.width.saturating_sub(2 + lead_cols + 1).max(1)
        } else {
            box_rect.width.saturating_sub(lead_cols).max(1)
        };
        let (raw_editor, tail_offset) = editor_text_and_tail(model);
        let editor_layout =
            composer_text_layout_with_cursor(raw_editor, tail_offset, content_width);

        let show_cursor = !matches!(
            visual_state,
            VisualState::Permission | VisualState::Reconciliation
        ) && !model.help
            && !model.command_palette
            && !model.session_picker
            && model.model_picker.is_none()
            && (waiting_input_prompt.is_some() || model.focus == SessionFocus::Composer);
        let caret = show_cursor.then_some((editor_layout.caret_row, editor_layout.caret_column));

        let cursor_xy = Composer {
            rows: &editor_layout.rows,
            placeholder: placeholder.as_deref(),
            state,
            caret,
        }
        .render(frame, box_rect, theme);

        if let Some(pos) = cursor_xy {
            frame.set_cursor_position(pos);
        }
    }

    // 1-row borderless WhisperBar directly below Composer (`DESIGN.md` §2.1).
    if layout.composer.height > box_rect.height {
        let whisper_rect = Rect::new(
            box_rect.x,
            box_rect.bottom(),
            box_rect.width,
            layout.composer.height - box_rect.height,
        );
        let (left_text, right_text) =
            composer_meta_for_width(model, visual_state, layout.center.width);
        let left_style = if model.permission_mode == latte_core::PermissionMode::FullAuto
            || matches!(
                visual_state,
                VisualState::Permission | VisualState::Reconciliation
            ) {
            Style::default()
                .fg(theme.accent.caution)
                .bg(theme.plane.canvas)
        } else if composer_notice_active(model, visual_state) {
            theme.secondary_on(theme.plane.canvas)
        } else {
            theme.muted_on(theme.plane.canvas)
        };
        WhisperBar {
            left: vec![Span::styled(left_text, left_style)],
            right: &right_text,
            bg: theme.plane.canvas,
        }
        .render(frame, whisper_rect, theme);
    }
}

/// Renders either the blocking [`SafetyTray`] (`Approval`, `Question`, `Reconcile`)
/// or the active [`FloatTray`] (`Models`, `Sessions`, `Commands`, `Shortcuts`,
/// `/` Slash, `@` Files) anchored `0` rows directly above `Composer` — **zero
/// full-screen or centered modals** (`DESIGN.md` §2.8).
#[allow(clippy::too_many_lines)]
fn render_overlay_tray(
    frame: &mut Frame<'_>,
    model: &SessionUiModel,
    visual_state: VisualState,
    layout: ViewportLayout,
) {
    let theme = &model.theme;
    let (box_rect, safety_anchor) = safety_tray_anchor(layout);
    let stage_top = layout.transcript.y;

    // 1. High-trust SafetyTray preempts all non-blocking trays and replaces Composer in-place.
    if let Some(session) = model.selected_session() {
        match visual_state {
            VisualState::Permission => {
                if let Some(SessionPendingRequest::Permission {
                    request_id,
                    description,
                    ..
                }) = session.pending.as_ref()
                {
                    let (body, actions) = build_permission_tray_parts(
                        model,
                        session,
                        request_id,
                        description,
                        box_rect.width,
                    );
                    let _ = SafetyTray {
                        kind: SafetyKind::Approval,
                        body_lines: body,
                        actions: &actions,
                        trailing_note: None,
                    }
                    .render_above(frame, safety_anchor, stage_top, theme);
                    return;
                }
            }
            VisualState::Reconciliation => {
                if let Some(effect_id) = reconciliation_effect_id(model, session) {
                    let (body, actions) =
                        build_reconciliation_tray_parts(model, session, &effect_id, box_rect.width);
                    let _ = SafetyTray {
                        kind: SafetyKind::Reconcile,
                        body_lines: body,
                        actions: &actions,
                        trailing_note: None,
                    }
                    .render_above(frame, safety_anchor, stage_top, theme);
                    return;
                }
            }
            VisualState::Active | VisualState::Complete | VisualState::Idle => {}
        }
        if let Some(SessionPendingRequest::Input { prompt, .. }) = session.pending.as_ref() {
            let bg = theme.plane.elevated;
            let inner_w = box_rect.width.saturating_sub(4).max(8);
            let body: Vec<Line<'static>> = word_wrap(&presentation_text(prompt, 360), inner_w)
                .into_iter()
                .take(4)
                .map(|row| {
                    Line::from(vec![
                        Span::styled(" ", Style::default().bg(bg)),
                        Span::styled(row, theme.primary_on(bg, false)),
                    ])
                })
                .collect();
            let _ = SafetyTray {
                kind: SafetyKind::Question,
                body_lines: body,
                actions: &[],
                trailing_note: Some("Type answer below · Enter submit · Shift+Enter newline"),
            }
            .render_above(frame, box_rect, stage_top, theme);
            return;
        }
        if session_blocks_overlays(session) {
            return;
        }
    }

    let tray_bg = theme.plane.elevated;
    let inner_w = box_rect.width.saturating_sub(2);

    // 2. FloatTray::Models (`Ctrl+K` / `/model`).
    if let Some(picker) = model.model_picker.as_ref() {
        let options = filtered_model_options(model);
        let selected_idx = picker.index.min(options.len().saturating_sub(1));
        let current = selected_provider_model(model);
        let visible_cap = 6usize;
        let start = rail_scroll_start(selected_idx, 0, visible_cap, options.len());
        let mut rows = Vec::new();
        if options.is_empty() {
            rows.push(Line::from(Span::styled(
                "  No matching provider models",
                theme.muted_on(tray_bg).add_modifier(Modifier::ITALIC),
            )));
        } else {
            for (idx, opt) in options.iter().enumerate().skip(start).take(visible_cap) {
                let is_sel = idx == selected_idx;
                let is_cur = current
                    .as_ref()
                    .is_some_and(|(prov, m)| prov == &opt.provider_name && m == &opt.model);
                let title = opt.name.as_deref().unwrap_or(opt.model.as_str());
                let detail = format!(
                    "{}{}",
                    opt.provider_name,
                    if opt.name.is_some() {
                        format!("/{}", opt.model)
                    } else {
                        String::new()
                    }
                );
                rows.push(
                    ListRow {
                        lead: if is_cur { glyph::ACTIVE_DOT } else { "" },
                        lead_color: is_cur.then_some(theme.accent.focus),
                        title,
                        title_color: None,
                        clip_title_left: false,
                        detail: Some(&detail),
                        right_text: opt.is_default.then_some(("default", theme.ink.muted)),
                        diff_stat: None,
                        selected: is_sel,
                        disabled: false,
                        rest_bg: tray_bg,
                    }
                    .to_line(inner_w, theme),
                );
            }
        }
        let count_lbl = format!(
            "{}/{}",
            options.len(),
            model.startup.as_ref().map_or(0, |s| s.model_catalog.len())
        );
        let _ = FloatTray {
            title: "Models",
            filter: Some(FilterInput {
                query: &picker.query,
                placeholder: "Filter provider or model…",
                count_label: Some(&count_lbl),
                bg: tray_bg,
            }),
            rows,
            footer: Some("↑/↓ select · Enter switch · Esc close"),
        }
        .render_above(frame, box_rect, stage_top, 12, theme);
        return;
    }

    // 3. FloatTray::Sessions (`Ctrl+S` / `/sessions`).
    if model.session_picker {
        let sessions = filtered_sessions(model);
        let selected_idx = model.session_index.min(sessions.len().saturating_sub(1));
        let active_id = model.selected_session().map(|s| s.session_id);
        let visible_cap = 6usize;
        let start = rail_scroll_start(selected_idx, 0, visible_cap, sessions.len());
        let mut rows = Vec::new();
        if sessions.is_empty() {
            let empty_msg = if model.session_catalog.is_empty() {
                "  No saved sessions"
            } else {
                "  No matching sessions"
            };
            rows.push(Line::from(Span::styled(
                empty_msg,
                theme.muted_on(tray_bg).add_modifier(Modifier::ITALIC),
            )));
        } else {
            for (idx, sess) in sessions.iter().enumerate().skip(start).take(visible_cap) {
                let is_sel = idx == selected_idx;
                let is_cur = active_id == Some(sess.session_id);
                let title = presentation_text(&sess.title, 120);
                let ws_det = presentation_text(&sess.workspace_root, 36);
                let model_det = if ws_det.is_empty() {
                    presentation_text(&sess.model, 48)
                } else {
                    format!("{} · {ws_det}", presentation_text(&sess.model, 32))
                };
                let (life_lbl, life_fg) = session_summary_badge(sess.lifecycle, theme);
                rows.push(
                    ListRow {
                        lead: if is_cur { glyph::ACTIVE_DOT } else { "" },
                        lead_color: is_cur.then_some(theme.accent.focus),
                        title: &title,
                        title_color: None,
                        clip_title_left: false,
                        detail: Some(&model_det),
                        right_text: Some((life_lbl, life_fg)),
                        diff_stat: None,
                        selected: is_sel,
                        disabled: false,
                        rest_bg: tray_bg,
                    }
                    .to_line(inner_w, theme),
                );
            }
        }
        let count_lbl = format!("{}", sessions.len());
        let session_placeholder = if model.session_filter_active {
            "Filter sessions…"
        } else {
            "Press / to filter sessions…"
        };
        let _ = FloatTray {
            title: "Sessions",
            filter: Some(FilterInput {
                query: &model.session_query,
                placeholder: session_placeholder,
                count_label: Some(&count_lbl),
                bg: tray_bg,
            }),
            rows,
            footer: Some("↑/↓ select · Enter resume · Esc close"),
        }
        .render_above(frame, box_rect, stage_top, 12, theme);
        return;
    }

    // 4. FloatTray::Commands (`Ctrl+P`).
    if model.command_palette {
        let commands = filtered_commands(model);
        let ctx = command_context(model);
        let selected_idx = model.command_index.min(commands.len().saturating_sub(1));
        let visible_cap = 8usize;
        let start = rail_scroll_start(selected_idx, 0, visible_cap, commands.len());
        let mut rows = Vec::new();
        if commands.is_empty() {
            rows.push(Line::from(Span::styled(
                "  No matching commands",
                theme.muted_on(tray_bg).add_modifier(Modifier::ITALIC),
            )));
        } else {
            for (idx, cmd) in commands.iter().enumerate().skip(start).take(visible_cap) {
                let avail = command_availability(cmd.id, &ctx);
                let cmd_title = format!("/{}", cmd.name);
                let detail = match avail {
                    CommandAvailability::Enabled => cmd.description.to_owned(),
                    CommandAvailability::Disabled { reason } => {
                        format!("{} ({reason})", cmd.description)
                    }
                };
                rows.push(
                    ListRow {
                        lead: "",
                        lead_color: None,
                        title: &cmd_title,
                        title_color: None,
                        clip_title_left: false,
                        detail: Some(&detail),
                        right_text: cmd.argument_hint.map(|h| (h, theme.ink.faint)),
                        diff_stat: None,
                        selected: idx == selected_idx,
                        disabled: !avail.is_enabled(),
                        rest_bg: tray_bg,
                    }
                    .to_line(inner_w, theme),
                );
            }
        }
        let _ = FloatTray {
            title: "Commands",
            filter: Some(FilterInput {
                query: &model.command_query,
                placeholder: "Type or / to filter commands…",
                count_label: None,
                bg: tray_bg,
            }),
            rows,
            footer: Some("↑/↓ select · Enter run · Esc close"),
        }
        .render_above(frame, box_rect, stage_top, 12, theme);
        return;
    }

    // 5. FloatTray::Shortcuts (`/help` or `?`).
    if model.help {
        let shortcut_items = [
            (
                "^B · ^] · ^\\",
                "Toggle workspace pane · Switch focus · Pin 50% split",
            ),
            (
                "^S · ^K · ^P",
                "Sessions picker · Model picker · Commands palette",
            ),
            (
                "/ · @ · ^O",
                "Slash commands · Mention workspace file · Expand tools",
            ),
            (
                "Shift+Tab · ^Y",
                "Cycle Ask/Auto-edit/Full-auto · Toggle UI/native mouse",
            ),
            (
                "1/2 · j/k · @",
                "Right pane tabs · Navigate lines · Cite @path:line",
            ),
            (
                "^C · ^Q / F10",
                "Cancel active turn (2x exit) · Quit Latte Code",
            ),
        ];
        let rows: Vec<Line<'static>> = shortcut_items
            .iter()
            .map(|(keys, desc)| {
                ListRow {
                    lead: "·",
                    lead_color: Some(theme.accent.focus),
                    title: keys,
                    title_color: Some(theme.ink.primary),
                    clip_title_left: false,
                    detail: Some(desc),
                    right_text: None,
                    diff_stat: None,
                    selected: false,
                    disabled: false,
                    rest_bg: tray_bg,
                }
                .to_line(inner_w, theme)
            })
            .collect();
        let _ = FloatTray {
            title: "Shortcuts",
            filter: None,
            rows,
            footer: Some("Esc or Enter to close"),
        }
        .render_above(frame, box_rect, stage_top, 9, theme);
        return;
    }

    // 6. FloatTray::SlashSuggestions (`/` prefix in Composer).
    let slash = slash_popup_suggestions(model);
    if !slash.is_empty() {
        let ctx = command_context(model);
        let selected_idx = model.slash_index.min(slash.len().saturating_sub(1));
        let visible_cap = 6usize;
        let start = rail_scroll_start(selected_idx, 0, visible_cap, slash.len());
        let rows: Vec<Line<'static>> = slash
            .iter()
            .enumerate()
            .skip(start)
            .take(visible_cap)
            .map(|(idx, cmd)| {
                let avail = command_availability(cmd.id, &ctx);
                let title = match cmd.argument_hint {
                    Some(hint) => format!("/{} {hint}", cmd.name),
                    None => format!("/{}", cmd.name),
                };
                let detail = match avail {
                    CommandAvailability::Enabled => cmd.description.to_owned(),
                    CommandAvailability::Disabled { reason } => {
                        format!("{} ({reason})", cmd.description)
                    }
                };
                ListRow {
                    lead: "",
                    lead_color: None,
                    title: &title,
                    title_color: None,
                    clip_title_left: false,
                    detail: Some(&detail),
                    right_text: None,
                    diff_stat: None,
                    selected: idx == selected_idx,
                    disabled: !avail.is_enabled(),
                    rest_bg: tray_bg,
                }
                .to_line(inner_w, theme)
            })
            .collect();
        let _ = FloatTray {
            title: "Suggestions",
            filter: None,
            rows,
            footer: Some("↑/↓ select · Tab complete · Enter run · Esc close"),
        }
        .render_above(frame, box_rect, stage_top, 9, theme);
        return;
    }

    // 7. FloatTray::FileMentions (`@` token before cursor in Composer).
    let files = file_mention_candidates(model);
    if !files.is_empty() {
        let selected_idx = model.file_mention_index.min(files.len().saturating_sub(1));
        let visible_cap = 6usize;
        let start = rail_scroll_start(selected_idx, 0, visible_cap, files.len());
        let rows: Vec<Line<'static>> = files
            .iter()
            .enumerate()
            .skip(start)
            .take(visible_cap)
            .map(|(idx, cand)| {
                let disp = if cand.is_dir {
                    format!("@{}/", cand.path)
                } else {
                    format!("@{}", cand.path)
                };
                let badge = cand
                    .status
                    .map(|st| (st.badge(), theme.git_status_color(st)));
                ListRow {
                    lead: if cand.is_dir {
                        glyph::DISCLOSE_CLOSED
                    } else {
                        ""
                    },
                    lead_color: None,
                    title: &disp,
                    title_color: None,
                    clip_title_left: true,
                    detail: None,
                    right_text: badge,
                    diff_stat: None,
                    selected: idx == selected_idx,
                    disabled: false,
                    rest_bg: tray_bg,
                }
                .to_line(inner_w, theme)
            })
            .collect();
        let _ = FloatTray {
            title: "Files",
            filter: None,
            rows,
            footer: Some("↑/↓ select · Tab drill/complete · Enter insert · Esc close"),
        }
        .render_above(frame, box_rect, stage_top, 9, theme);
    }
}

fn session_summary_badge(lifecycle: SessionLifecycle, theme: &Theme) -> (&'static str, Color) {
    match lifecycle {
        SessionLifecycle::Ready => ("Ready", theme.ink.muted),
        SessionLifecycle::Running => ("Running", theme.accent.positive),
        SessionLifecycle::WaitingPermission => ("Approval", theme.accent.caution),
        SessionLifecycle::WaitingInput => ("Input", theme.accent.focus),
        SessionLifecycle::Interrupted => ("Interrupted", theme.accent.caution),
        SessionLifecycle::Failed => ("Failed", theme.accent.danger),
        SessionLifecycle::ReconciliationRequired => ("Reconcile", theme.accent.caution),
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

#[cfg(test)]
fn composer_meta(model: &SessionUiModel, state: VisualState) -> (String, String) {
    composer_meta_for_width(model, state, 120)
}

#[allow(clippy::too_many_lines)]
fn composer_meta_for_width(
    model: &SessionUiModel,
    state: VisualState,
    center_width: u16,
) -> (String, String) {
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
        let box_w = usize::from(center_width.saturating_sub(6));
        if let Some(notice) = model.command_notice.as_deref() {
            let left = presentation_text(notice, 140);
            let hint = "Enter send · ^P commands";
            let right = if display_width(&left) + 2 + display_width(hint) > box_w {
                String::new()
            } else {
                hint.into()
            };
            return (left, right);
        }
        if selected_provider_model(model).is_none()
            && model
                .startup
                .as_ref()
                .is_some_and(|startup| startup.default_model.is_empty())
        {
            return (
                format!("{MODEL_NOT_CONFIGURED} · Provider setup required"),
                "Configure ~/.latte/latte-code.jsonc".into(),
            );
        }
        if model.submission_error.is_some() {
            return (
                "Submission failed · prompt restored".into(),
                "Enter retry · ^P commands".into(),
            );
        }
        if !model.status.is_empty() && model.status != "Ready" {
            let left = presentation_text(&model.status, 140);
            let hint = "Enter send · ^P commands";
            let right = if display_width(&left) + 2 + display_width(hint) > box_w {
                String::new()
            } else {
                hint.into()
            };
            return (left, right);
        }
        let left = model.startup.as_ref().map_or_else(String::new, |startup| {
            let selected = selected_provider_model(model)
                .map_or_else(|| startup.default_model.clone(), |(_, m)| m);
            format!(
                "{} · {}",
                model.permission_mode.label(),
                presentation_text(&selected, 80)
            )
        });
        return (left, "Enter send · Shift+Tab mode · ^P commands".into());
    };
    let model_name = presentation_text(&session.binding.model, 80);
    let mode_label = model.permission_mode.label();
    let left = if let Some(notice) = model.command_notice.as_deref()
        && ((!matches!(state, VisualState::Permission | VisualState::Reconciliation)
            && session.pending.is_none())
            || notice.starts_with("Command rejected:"))
    {
        presentation_text(notice, 140)
    } else {
        match state {
            VisualState::Permission => format!("Awaiting approval · {model_name}"),
            VisualState::Reconciliation => format!("Reconciliation · {model_name}"),
            VisualState::Complete => {
                format!("Ready for follow-up · {model_name} · {mode_label}")
            }
            VisualState::Active => {
                let status_label = session_status_presentation(session).0;
                if let Some(elapsed) = active_elapsed_badge(model) {
                    format!("{status_label} · {model_name} · {mode_label} · {elapsed}")
                } else {
                    format!("{status_label} · {model_name} · {mode_label}")
                }
            }
            VisualState::Idle => unreachable!(),
        }
    };
    let ctrl_c_armed = model
        .ctrl_c_exit_armed_until
        .is_some_and(|deadline| Instant::now() <= deadline);
    let compact = center_width < 96;
    let mut right: String = if ctrl_c_armed {
        "Ctrl+C again to exit".into()
    } else if model.connection != ConnectionState::Connected {
        "Ctrl+R refresh".into()
    } else if state == VisualState::Reconciliation {
        if model.reconciliation_confirmation.is_some() {
            if compact {
                "Ctrl+A confirm failed · Esc cancel".into()
            } else {
                "Ctrl+A confirm failed · d/Esc cancel · Enter does nothing".into()
            }
        } else {
            "Ctrl+R review · Enter does nothing".into()
        }
    } else if state == VisualState::Permission {
        if model.permission_focus.is_some() {
            if compact {
                "Enter/Space confirm · y/a/n".into()
            } else {
                "←/→ select · Enter/Space confirm · y/a/n · Esc deny".into()
            }
        } else if compact {
            "y/a/n · ←/→ select · Enter does nothing".into()
        } else {
            "y/a/n · ←/→ select · click · Enter does nothing".into()
        }
    } else if matches!(session.pending, Some(SessionPendingRequest::Input { .. })) {
        "Enter send · Shift+Enter newline".into()
    } else if model.focus == SessionFocus::RightPane {
        "1/2 tab · j/k move · @ cite · Esc composer".into()
    } else if model.focus == SessionFocus::Navigation {
        if compact {
            "j/k select · Enter expand · Esc".into()
        } else {
            "j/k select · Enter expand · Esc composer".into()
        }
    } else if session.lifecycle == SessionLifecycle::Running {
        if compact {
            "Enter queue · ^C interrupt".into()
        } else {
            "Enter queue · ^C interrupt · ^O details".into()
        }
    } else if session.lifecycle == SessionLifecycle::Failed
        && !session_accepts_prompt_submission(session)
    {
        if compact {
            "/new · ^P commands".into()
        } else {
            "/new or /fork · ^S sessions · ^P commands".into()
        }
    } else if compact {
        "Enter send · ^P commands".into()
    } else {
        "Enter send · Shift+Tab mode · ^P commands".into()
    };
    let box_w = usize::from(center_width.saturating_sub(6));
    if !ctrl_c_armed
        && composer_notice_active(model, state)
        && display_width(&left) + 2 + display_width(&right) > box_w
    {
        right.clear();
    }
    (left, right)
}

#[cfg(test)]
fn status_line(model: &SessionUiModel) -> String {
    composer_meta(model, visual_state(model)).1
}

#[cfg(test)]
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

#[cfg(test)]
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
    crate::ui::clip_path_left(text, max_width)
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
    crate::ui::display_width(text)
}

fn grapheme_width_at(grapheme: &str, column: usize) -> usize {
    crate::ui::grapheme_width_at(grapheme, column)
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
            } else if let Some(shell) = input
                .get("shell")
                .or_else(|| input.get("command"))
                .and_then(serde_json::Value::as_str)
            {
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
        .or_else(|| (name.as_deref() == Some("process") && input.is_some()).then_some("."))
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

#[cfg(test)]
fn progress_text(progress: &SessionTransientProgress) -> String {
    match progress {
        SessionTransientProgress::ProviderAttempt { number, .. } => {
            format!("… provider attempt {number}")
        }
        SessionTransientProgress::ThinkingDelta { text, .. } => {
            format!(
                "… thinking: {}",
                presentation_text(text, latte_core::SESSION_TEXT_CAP_BYTES)
            )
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
        | SessionTransientProgress::ThinkingDelta { turn_id, .. }
        | SessionTransientProgress::AssistantDelta { turn_id, .. }
        | SessionTransientProgress::ToolProgress { turn_id, .. } => *turn_id,
    }
}

#[cfg(test)]
fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let w = area.width.saturating_mul(width) / 100;
    let h = area.height.saturating_mul(height) / 100;
    Rect::new(
        area.x + area.width.saturating_sub(w) / 2,
        area.y + area.height.saturating_sub(h) / 2,
        w,
        h,
    )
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
            SessionUiFeedback::OlderTranscript {
                session_id,
                before_sequence,
                result: Ok(page),
            } => reduce(
                model,
                SessionUiInput::OlderTranscriptLoaded {
                    session_id,
                    before_sequence,
                    page: Box::new(page),
                },
            ),
            SessionUiFeedback::OlderTranscript {
                session_id,
                before_sequence,
                result: Err(error),
            } => reduce(
                model,
                SessionUiInput::OlderTranscriptError {
                    session_id,
                    before_sequence,
                    error,
                },
            ),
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
    model.theme = Theme::detect();
    model.mouse_capture_enabled = guard.mouse_capture_enabled();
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
    let mut last_anim_tick = Instant::now();
    loop {
        if is_model_actively_working(&model) && last_anim_tick.elapsed() >= ANIM_TICK_INTERVAL {
            reduce(&mut model, SessionUiInput::Tick);
            last_anim_tick = Instant::now();
            redraw = true;
        }
        if model
            .ctrl_c_exit_armed_until
            .is_some_and(|deadline| Instant::now() > deadline)
        {
            model.ctrl_c_exit_armed_until = None;
            redraw = true;
        }
        if redraw {
            let prepare_actions = reduce(&mut model, SessionUiInput::PrepareFrame);
            if apply_session_actions(projection, &mut model, &mut sink, prepare_actions)? {
                return Ok(());
            }
            let _ = crossterm::execute!(io::stdout(), crossterm::terminal::BeginSynchronizedUpdate);
            let mut drawn_size = model.size;
            let draw_result = terminal.draw(|frame| {
                drawn_size = (frame.area().width, frame.area().height);
                render(frame, &model);
            });
            let _ = crossterm::execute!(io::stdout(), crossterm::terminal::EndSynchronizedUpdate);
            draw_result?;
            model.size = drawn_size;
            let frame_actions = reduce(&mut model, SessionUiInput::FrameRendered);
            let needs_follow_up_redraw = !frame_actions.is_empty();
            if apply_session_actions(projection, &mut model, &mut sink, frame_actions)? {
                return Ok(());
            }
            redraw = needs_follow_up_redraw;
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
        let poll_timeout = if is_model_actively_working(&model) {
            ANIM_TICK_INTERVAL
                .saturating_sub(last_anim_tick.elapsed())
                .min(Duration::from_millis(60))
                .max(Duration::from_millis(10))
        } else {
            Duration::from_millis(80)
        };
        if event::poll(poll_timeout)? {
            match event::read()? {
                Event::Key(key) => {
                    let actions = reduce(&mut model, SessionUiInput::Key(key));
                    if guard.mouse_capture_enabled() != model.mouse_capture_enabled {
                        let _ = guard.set_mouse_capture(model.mouse_capture_enabled);
                    }
                    if apply_session_actions(projection, &mut model, &mut sink, actions)? {
                        return Ok(());
                    }
                    redraw = true;
                }
                Event::Mouse(mouse) => {
                    let actions = reduce(&mut model, SessionUiInput::Mouse(mouse));
                    if let Some(copied) = model.pending_clipboard_text.take() {
                        let _ = crate::clipboard::copy_text(&copied);
                    }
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
                    let actions = reduce(&mut model, SessionUiInput::Paste(value));
                    if apply_session_actions(projection, &mut model, &mut sink, actions)? {
                        return Ok(());
                    }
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

        assert!(screen.contains("? Reconciliation required"));
        assert!(screen.contains(effect_id));
        assert!(screen.contains("Review"));
        assert!(screen.contains("Enter does nothing"));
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
        assert!(rendered.contains("Deny"));
        assert!(rendered.contains("Allow once"));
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
        let (_, card_y) = find_symbol(&buffer, "╭").expect("process permission SafetyTray");

        assert!(
            card_y > 20,
            "permission SafetyTray must anchor directly above Composer"
        );
        assert!(rendered.contains("Permission required"));
        assert!(rendered.contains("Run process · ."));
        assert!(rendered.contains("Run argv: git status (cwd: .)"));
        assert!(rendered.contains("Deny"));
        assert!(rendered.contains("Allow once"));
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
        assert!(screen.contains("Models"));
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
        assert!(all.contains("↑/↓ select · Tab complete · Enter run · Esc close"));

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
        assert_eq!((cursor.x, cursor.y), (12, 21));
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
            assert_eq!(viewport.composer, Rect::new(0, 19, 72, 5), "{name}");
            let backend = TestBackend::new(72, 24);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|frame| render(frame, &model)).unwrap();
            let cursor = terminal.backend().cursor_position();
            assert_eq!((cursor.x, cursor.y), (6, 21), "{name}");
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
        assert_eq!((cursor.x, cursor.y), (6, 21));

        pasted.composer.push('b');
        let layout = composer_text_layout(&pasted.composer, 62);
        assert_eq!(layout.rows.len(), 2);
        assert_eq!(layout.rows[1], "b");
        assert_eq!((layout.caret_row, layout.caret_column), (1, 1));
        terminal.draw(|frame| render(frame, &pasted)).unwrap();
        let cursor = terminal.backend().cursor_position();
        assert_eq!((cursor.x, cursor.y), (7, 21));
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
        assert_eq!(viewport.composer, Rect::new(0, 19, 72, 5));
        let backend = TestBackend::new(72, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(frame, &model)).unwrap();
        let cursor = terminal.backend().cursor_position();
        assert_eq!((cursor.x, cursor.y), (6, 21));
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
        assert_eq!(projection[0].heading, "Turn 4 · Completed");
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
        assert!(screen.contains("••• Running"));
        assert!(screen.contains("修 复 按 键 输 入"), "{screen}");
        assert!(screen.contains("› 修 复 按 键 输 入"), "{screen}");
        assert!(screen.contains("search Search reduce_key"));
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
        assert!(help.contains("Shortcuts"));

        model.help = false;
        let narrow = rendered(&model, 72, 24);
        assert!(narrow.contains("Latte Code"));
        assert!(!narrow.contains("Sessions"));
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
        assert!(permission.contains("Allow"));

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
            if width >= 40 && height >= 8 {
                assert!(screen.contains("runtime-model"), "{width}x{height}");
                assert!(screen.contains("Ask"), "{width}x{height}");
            }
            if width >= 40 && height >= 14 {
                assert!(screen.contains("latte-code"), "{width}x{height}");
            }
            if width >= 48 && height >= 14 {
                assert!(screen.contains("~/projects/latte-code"), "{width}x{height}");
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
        assert!(idle.contains("runtime-model"));
        assert!(idle.contains("~/projects/latte-code"));
        assert!(idle.contains("Ask"));
        assert!(idle.contains("^P"));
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
        assert!(permission_screen.contains("Approval"));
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
        assert!(!complete_screen.contains("● Ready"));
        assert!(!complete_screen.contains("● Completed"));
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
    fn theme_tokens_follow_host_adaptive_planes_and_decoupled_accents() {
        let dark = Theme::dark_truecolor();
        assert_eq!(TERMINAL, Color::Reset);
        assert_ne!(TERMINAL_DEEP, Color::Reset);
        assert_eq!(dark.plane.canvas, Color::Reset);
        assert_eq!(dark.plane.recessed, Color::Reset);
        assert_eq!(dark.plane.elevated, Color::Reset);
        assert_eq!(dark.plane.soft, Color::Reset);
        assert!(!dark.has_surface_fills());
        assert_eq!(TEXT, dark.ink.primary);
        assert_eq!(MUTED, dark.ink.muted);
        assert_eq!(FAINT, dark.ink.faint);
        assert_eq!(dark.accent.focus, Color::Rgb(0x7C, 0xA6, 0xF2));
        assert_eq!(dark.syntax.inline_code, Color::Rgb(0x8A, 0xB8, 0xE6));
        assert_ne!(dark.syntax.inline_code, dark.accent.focus);
        assert_ne!(dark.accent.focus, dark.accent.caution);
        assert_eq!(GREEN, dark.accent.positive);
        assert_eq!(RED, dark.accent.danger);
        assert_eq!(AMBER, dark.accent.caution);
    }

    #[test]
    fn row_bands_and_elastic_split_insets_are_exact_at_all_three_tiers() {
        let idle = idle_model();
        // Full terminal width (including >200 cols); >= 104 cols opens the 30% right rail (clamped 28..=42); < 104 auto-collapses.
        for (width, height, center_w, right_w, header_h, composer_y, composer_h, inset) in [
            (240, 80, 197, 42, 2, 76, 4, 3),
            (160, 80, 117, 42, 2, 76, 4, 3),
            (120, 40, 83, 36, 2, 36, 4, 3),
            (100, 30, 100, 0, 2, 26, 4, 3),
            (72, 24, 72, 0, 2, 20, 4, 2),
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
            assert_eq!(layout.transcript_inset, inset, "{width}x{height}");
        }

        let working = working_model();
        for (width, height, center_w, right_w, header_h, composer_y, composer_h, inset) in [
            (120, 40, 83, 36, 2, 36, 4, 3),
            (100, 30, 100, 0, 2, 26, 4, 3),
            (72, 24, 72, 0, 2, 20, 4, 2),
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
    fn test_backend_working_geometry_and_styles_follow_single_frame_law() {
        let model = working_model();
        let wide = rendered_buffer(&model, 120, 40);
        let layout = viewport_layout(Rect::new(0, 0, 120, 40), VisualState::Active, &model);
        let (_, prompt_y) =
            find_text_row(&wide, "Fix the composer input path.").expect("user prompt row");
        let user_left = layout.center.x + layout.transcript_inset;
        let user_right = layout.center.right() - layout.transcript_inset - 1;
        assert_eq!(wide[(user_left, prompt_y)].symbol(), "›");
        assert_eq!(wide[(user_left, prompt_y)].fg, model.theme.accent.focus);
        for x in user_left..=user_right {
            assert_eq!(wide[(x, prompt_y)].bg, Color::Reset);
        }
        let box_rect = composer_box_rect(layout);
        assert_eq!(box_rect.height, 3);
        assert_eq!(wide[(box_rect.x, box_rect.y)].symbol(), "╭");
        assert_eq!(wide[(box_rect.right() - 1, box_rect.y)].symbol(), "╮");
        assert_eq!(
            wide[(box_rect.x, box_rect.y)].fg,
            model.theme.focus_border()
        );
        assert_eq!(wide[(box_rect.x, box_rect.y + 1)].bg, Color::Reset);
        assert_eq!(wide[(box_rect.x, box_rect.bottom() - 1)].symbol(), "╰");
        assert_eq!(
            wide[(box_rect.right() - 1, box_rect.bottom() - 1)].symbol(),
            "╯"
        );
        // WhisperBar sits on the borderless row directly below Composer.
        assert_ne!(
            wide[(box_rect.x, layout.composer.bottom() - 1)].symbol(),
            "╰"
        );

        let medium = rendered_buffer(&model, 100, 30);
        let med_box = composer_box_rect(viewport_layout(
            Rect::new(0, 0, 100, 30),
            VisualState::Active,
            &model,
        ));
        assert_eq!(medium[(med_box.x, med_box.y)].symbol(), "╭");
        assert_eq!(medium[(med_box.right() - 1, med_box.y)].symbol(), "╮");

        let narrow = rendered_buffer(&model, 72, 24);
        let nar_box = composer_box_rect(viewport_layout(
            Rect::new(0, 0, 72, 24),
            VisualState::Active,
            &model,
        ));
        assert_eq!(narrow[(nar_box.x, nar_box.y)].symbol(), "╭");
        assert_eq!(narrow[(nar_box.right() - 1, nar_box.y)].symbol(), "╮");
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
    fn idle_brand_empty_state_follows_single_frame_law_without_boxed_cards() {
        let model = idle_model();
        for (width, height) in [(160, 80), (120, 40), (100, 30), (72, 24)] {
            let layout = viewport_layout(Rect::new(0, 0, width, height), VisualState::Idle, &model);
            let buffer = rendered_buffer(&model, width, height);
            let box_rect = composer_box_rect(layout);
            // Single-Frame Law: no square-corner `┌─┐` environment box anywhere at rest.
            assert!(
                find_symbol(&buffer, "┌").is_none(),
                "no legacy boxed card at {width}x{height}"
            );
            assert_eq!(
                buffer[(box_rect.x, box_rect.y)].symbol(),
                "╭",
                "{width}x{height}"
            );
            assert_eq!(
                buffer[(box_rect.x, box_rect.y)].fg,
                model.theme.focus_border(),
                "{width}x{height}"
            );
            let screen = buffer_text(&buffer);
            assert!(screen.contains("Latte Code"), "{width}x{height}");
            assert!(screen.contains("~/projects/latte-code"), "{width}x{height}");
            assert!(screen.contains("^P"), "{width}x{height}");
            assert!(!screen.contains("Scoped repository changes, with evidence."));
            assert!(!screen.contains("Fix a failing test"));
        }
        let expanded = rendered_buffer(&model, 160, 80);
        let screen = buffer_text(&expanded);
        assert!(screen.contains("Ask · runtime-model"));
        assert!(!screen.contains("xhigh"));
        assert!(!screen.contains("cost"));
        assert!(!screen.contains("credential"));
    }

    #[test]
    fn idle_brand_cup_mark_renders_cleanly_on_roomy_and_compact_viewports() {
        let mut model = idle_model();
        model.right_pane_open = false;
        for (width, height) in [(160, 80), (120, 40), (100, 30), (72, 24)] {
            let screen = rendered(&model, width, height);
            assert!(
                screen.contains("╱ ╱ ╱"),
                "cup steam missing at {width}x{height}"
            );
            assert!(
                screen.contains("╭────╮"),
                "cup rim missing at {width}x{height}"
            );
            assert!(
                screen.contains("│    ├╮"),
                "cup handle missing at {width}x{height}"
            );
            assert!(
                screen.contains("╰────╯╯"),
                "cup base missing at {width}x{height}"
            );
        }
        let constrained = rendered(&model, 40, 10);
        assert!(constrained.contains("Latte Code"));
        assert!(!constrained.contains("╱ ╱ ╱"));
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
        let perm_model = SessionUiModel {
            sessions: vec![permission],
            ..Default::default()
        };
        let permission_buffer = rendered_buffer(&perm_model, 120, 40);
        let perm_layout = viewport_layout(
            Rect::new(0, 0, 120, 40),
            VisualState::Permission,
            &perm_model,
        );
        let perm_box = composer_box_rect(perm_layout);
        // SafetyTray replaces Composer in-place with exact Composer width and Amber border.
        let tray_bottom_y = perm_box.bottom() - 1;
        assert_eq!(permission_buffer[(perm_box.x, tray_bottom_y)].symbol(), "╰");
        assert_eq!(
            permission_buffer[(perm_box.right() - 1, tray_bottom_y)].symbol(),
            "╯"
        );
        assert_eq!(
            permission_buffer[(perm_box.x, tray_bottom_y)].fg,
            perm_model.theme.accent.caution
        );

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
        let recon_model = SessionUiModel {
            sessions: vec![reconciliation],
            ..Default::default()
        };
        let reconciliation_buffer = rendered_buffer(&recon_model, 120, 40);
        assert_eq!(
            reconciliation_buffer[(perm_box.x, tray_bottom_y)].symbol(),
            "╰"
        );
        assert_eq!(
            reconciliation_buffer[(perm_box.right() - 1, tray_bottom_y)].symbol(),
            "╯"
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
        let (prose_x, prose_y) =
            find_text_row(&complete_buffer, "The change is complete.").expect("completion prose");
        let (_, whisper_y) =
            find_text_row(&complete_buffer, "Ready for follow-up").expect("whisper");
        assert!(prose_y < whisper_y);
        assert_eq!(complete_buffer[(prose_x, prose_y)].fg, TEXT);
        assert_eq!(complete_buffer[(prose_x, prose_y)].bg, Color::Reset);
        let complete_screen = buffer_text(&complete_buffer);
        assert!(!complete_screen.contains("● Completed"));
    }

    #[test]
    fn authoritative_repository_permission_tool_and_handoff_data_are_projected() {
        let working = rendered(&working_model(), 120, 40);
        assert!(working.contains("~/projects/latte-code"));
        assert!(working.contains("Query: reduce_key"));

        let permission = rendered(&permission_model(), 120, 40);
        assert!(permission.contains("Edit file · src/lib.rs"));
        assert!(permission.contains("Edit src/lib.rs"));

        let complete = rendered(&complete_model(), 120, 40);
        assert!(complete.contains("Changed"));
        assert!(complete.contains("crates/latte-tui/src/session.rs"));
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
                assert!(screen.contains("latte-code"), "{name} {width}x{height}");

                let box_rect = composer_box_rect(layout);
                if matches!(state, VisualState::Permission | VisualState::Reconciliation) {
                    let tray_bottom = box_rect.bottom() - 1;
                    let tray_top = (1..=tray_bottom)
                        .rev()
                        .find(|&y| buffer[(box_rect.x, y)].symbol() == "╭")
                        .expect("in-place SafetyTray top corner");
                    assert_eq!(
                        buffer[(box_rect.x, tray_top)].fg,
                        model.theme.accent.caution,
                        "{name} {width}x{height}"
                    );
                    assert_eq!(
                        buffer[(box_rect.right() - 1, tray_top)].symbol(),
                        "╮",
                        "{name} {width}x{height}"
                    );
                    assert_eq!(
                        buffer[(box_rect.x, tray_bottom)].symbol(),
                        "╰",
                        "{name} {width}x{height}"
                    );
                    assert_eq!(
                        buffer[(box_rect.x, tray_bottom)].fg,
                        model.theme.accent.caution,
                        "{name} {width}x{height}"
                    );
                    assert_eq!(
                        buffer[(box_rect.right() - 1, tray_bottom)].symbol(),
                        "╯",
                        "{name} {width}x{height}"
                    );
                } else {
                    assert_eq!(
                        buffer[(box_rect.x, box_rect.y)].symbol(),
                        "╭",
                        "{name} {width}x{height}"
                    );
                    assert_eq!(
                        buffer[(box_rect.x, box_rect.y)].fg,
                        model.theme.focus_border(),
                        "{name} {width}x{height}"
                    );
                    assert_eq!(
                        buffer[(box_rect.right() - 1, box_rect.y)].symbol(),
                        "╮",
                        "{name} {width}x{height}"
                    );
                    assert_eq!(
                        buffer[(box_rect.x, box_rect.bottom() - 1)].symbol(),
                        "╰",
                        "{name} {width}x{height}"
                    );
                    assert_eq!(
                        buffer[(box_rect.x, box_rect.bottom() - 1)].fg,
                        model.theme.focus_border(),
                        "{name} {width}x{height}"
                    );
                }

                match state {
                    VisualState::Idle => {
                        assert!(screen.contains("Latte Code"), "{name} {width}x{height}");
                        assert!(!screen.contains("Connected"), "{name} {width}x{height}");
                        assert!(screen.contains("^P"), "{name} {width}x{height}");
                    }
                    VisualState::Active => {
                        let (_, prompt_y) = find_text_row(&buffer, "Fix the composer input path.")
                            .expect("user prompt");
                        let transcript_left = layout.center.x + layout.transcript_inset;
                        assert_eq!(
                            buffer[(transcript_left, prompt_y)].bg,
                            model.theme.plane.soft,
                            "{name}"
                        );
                    }
                    VisualState::Permission | VisualState::Reconciliation => {}
                    VisualState::Complete => {
                        let (prose_x, prose_y) =
                            find_text_row(&buffer, "The requested repository change")
                                .expect("completion prose");
                        assert_eq!(buffer[(prose_x, prose_y)].fg, TEXT, "{name}");
                        assert_eq!(buffer[(prose_x, prose_y)].bg, Color::Reset, "{name}");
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
                let state = visual_state(&model);
                let layout = viewport_layout(Rect::new(0, 0, width, height), state, &model);
                let box_rect = composer_box_rect(layout);
                let tray_bottom = box_rect.bottom() - 1;
                let tray_top = (1..=tray_bottom)
                    .rev()
                    .find(|&y| before[(box_rect.x, y)].symbol() == "╭")
                    .expect("SafetyTray top corner");
                for y in tray_top..=tray_bottom {
                    for x in box_rect.x..box_rect.right() {
                        assert_eq!(before[(x, y)], after[(x, y)], "tray ({x},{y})");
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
    fn rendered_status_signals_and_step_rows_enforce_visual_silence() {
        let dark = Theme::dark_truecolor();
        // Ready lifecycle enforces visual silence in HeaderBar (no `● Ready` noise).
        let ready_screen = rendered(&lifecycle_model(SessionLifecycle::Ready), 120, 40);
        assert!(!ready_screen.contains("● Ready"));

        for (lifecycle, token) in [
            (SessionLifecycle::Running, "••• Running"),
            (SessionLifecycle::WaitingPermission, "Approval"),
            (SessionLifecycle::WaitingInput, "⏸ Input"),
            (SessionLifecycle::Interrupted, "Interrupted"),
            (SessionLifecycle::Failed, "✕ Failed"),
            (SessionLifecycle::ReconciliationRequired, "Reconcile"),
        ] {
            let screen = rendered(&lifecycle_model(lifecycle), 120, 40);
            assert!(
                screen.contains(token),
                "missing {token} for {lifecycle:?}:\n{screen}"
            );
        }

        // Normal completed/recorded tool steps omit `✓` checkmarks; running/waiting/failed carry semantic glyphs.
        for (state, expected_lead, expected_fg) in [
            (ActivityState::Recorded, "·", dark.ink.faint),
            (ActivityState::Running, ">", dark.accent.positive),
            (ActivityState::Waiting, "⏸", dark.accent.caution),
            (ActivityState::Succeeded, "·", dark.ink.faint),
            (ActivityState::Failed, "✕", dark.accent.danger),
        ] {
            let mut model = activity_model(state);
            model.tools_expanded = true;
            let buffer = rendered_buffer(&model, 120, 40);
            let (name_x, y) =
                find_text_row(&buffer, "Inspect Inspect the repository").expect("activity row");
            if matches!(state, ActivityState::Succeeded | ActivityState::Recorded) {
                let row_str: String = (0..name_x).map(|col| buffer[(col, y)].symbol()).collect();
                assert!(!row_str.contains('✓'), "completed tool step must omit ✓");
            }
            let lead_x = (0..name_x)
                .find(|&col| buffer[(col, y)].symbol() == expected_lead)
                .unwrap_or_else(|| panic!("expected lead {expected_lead} for {state:?}"));
            assert_eq!(buffer[(lead_x, y)].fg, expected_fg, "{state:?}");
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

        assert_eq!(app_rect(Rect::new(10, 2, 240, 5)), Rect::new(10, 2, 240, 5));
        assert_eq!(bounded_inset(0, 9), 0);
        assert_eq!(bounded_inset(5, 9), 2);
        for (width, tier) in [
            (110, ViewportTier::Wide),
            (78, ViewportTier::Medium),
            (20, ViewportTier::Narrow),
        ] {
            assert_eq!(ViewportTier::for_width(width), tier);
            assert!(tier.stage_inset() > 0);
            assert!(tier.idle_composer_inset() > 0);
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
    #[allow(clippy::too_many_lines)]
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

        let theme = Theme::dark_truecolor();
        let mut lines = Vec::new();
        render_message_lines(
            &mut lines,
            TranscriptKind::Completion,
            "completed response wraps",
            None,
            12,
            &theme,
        );
        let completion = lines_text(&lines);
        assert!(completion.contains("completed"));
        assert!(completion.contains("response"));

        lines.clear();
        for (kind, expected) in [
            (TranscriptKind::Permission, "⏸ Permission · "),
            (TranscriptKind::Input, "? Input · "),
            (TranscriptKind::System, "· "),
            (TranscriptKind::ToolCall, "· "),
            (TranscriptKind::ToolResult, "· "),
        ] {
            render_message_lines(&mut lines, kind, "detail", None, 40, &theme);
            assert!(lines_text(&lines).contains(expected), "{kind:?}");
            lines.clear();
        }

        let empty_handoff = latte_core::Handoff {
            summary: "done".into(),
            files_changed: vec![],
            evidence: vec![],
        };
        render_completion_lines(&mut lines, "done", Some(&empty_handoff), 40, &theme);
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
            &theme,
        );
        let evidence = lines_text(&lines);
        assert!(evidence.contains("✕ cargo test"));
        assert!(evidence.contains("· cargo clippy · blocked"));

        lines.clear();
        let turn_id = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        render_progress(
            &mut lines,
            &SessionTransientProgress::ProviderAttempt { turn_id, number: 2 },
            80,
            &theme,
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
        assert!(screen.contains("Changed"));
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
        assert!(denied_screen.contains("⏸ Permission denied"));
        assert!(!denied_screen.contains("Permission denied · permission denied"));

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
        assert!(cancelled_screen.contains("⏸ Cancelled · run cancelled while waiting"));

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
        assert!(retryable_screen.contains("✕ Failed · provider timeout"));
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

        // Clicking a changed file row in Changes (`rail_body_rect.y`) drills directly into DiffReader.
        let layout = viewport_layout(area, visual_state(&model), &model);
        let click_row = rail_body_rect(layout.right_pane).y;
        let diff_actions = reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                layout.right_pane.x + 2,
                click_row,
                KeyModifiers::NONE,
            ),
        );
        assert!(matches!(
            model.viewer_reader,
            Some(RightReaderTarget::File {
                ref path,
                mode: FileReaderMode::Diff,
                origin: RightPaneTab::Changes,
            }) if path == "crates/latte-tui/src/session.rs"
        ));
        assert!(diff_actions.iter().any(|action| matches!(
            action,
            SessionUiAction::ViewerLoadDiff { path, .. }
                if path == "crates/latte-tui/src/session.rs"
        )));

        // Exit reader back to rail, then click the Files tab (`tabs[1]`).
        model.viewer_reader = None;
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
        let rail_body = rail_body_rect(layout.right_pane);
        let dir_actions = reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                layout.right_pane.x + 2,
                rail_body.y,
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
                rail_body.y + 1,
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
        let layout = viewport_layout(area, visual_state(&model), &model);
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

        // Clicking `‹ Files` in BreadcrumbBar returns to tree; clicking `^B` closes the right pane.
        let layout = viewport_layout(area, visual_state(&model), &model);
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                layout.right_pane.x + 1,
                layout.right_pane.y,
                KeyModifiers::NONE,
            ),
        );
        assert!(!model.viewer_files_in_preview);
        assert!(model.viewer_reader.is_none());

        let layout = viewport_layout(area, visual_state(&model), &model);
        let close = right_pane_tab_hitboxes(&model, layout.right_pane)
            .trailing_actions
            .last()
            .copied()
            .expect("hide pane action");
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
            right_pane_tab: RightPaneTab::Changes,
            viewer_reader: Some(RightReaderTarget::File {
                path: "src/file_1.rs".into(),
                mode: FileReaderMode::Diff,
                origin: RightPaneTab::Changes,
            }),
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
        assert!(diff_screen.contains("✕ permission denied reading diff"));

        // 2. Collapse back to Changes rail and navigate down to the 5th changed file.
        model.viewer_reader = None;
        for _ in 0..4 {
            let _ = reduce(
                &mut model,
                SessionUiInput::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT)),
            );
        }
        assert_eq!(model.viewer_diff_index, 4);
        let windowed = rendered(&model, 130, 36);
        assert!(windowed.contains("file_5.rs"), "{windowed}");

        // 3. Preview error renders inside the Files Source reader cleanly.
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
        assert!(preview_screen.contains("✕ cannot preview symlink"));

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

    #[test]
    #[allow(clippy::too_many_lines)]
    fn file_mention_tray_filters_expands_directories_completes_files_and_dismisses() {
        let mut model = SessionUiModel {
            size: (120, 34),
            ..Default::default()
        };
        // Typing `@` when viewer is not yet initialized triggers `ViewerRefresh`.
        let refresh_actions = reduce(&mut model, key(KeyCode::Char('@'), KeyModifiers::NONE));
        let req_id = match refresh_actions.as_slice() {
            [SessionUiAction::ViewerRefresh { request_id }] => *request_id,
            other => panic!("expected ViewerRefresh on initial '@', got {other:?}"),
        };
        assert_eq!(model.composer, "@");

        reduce(
            &mut model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::Snapshot {
                request_id: req_id,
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
                        path: "Cargo.toml".into(),
                        name: "Cargo.toml".into(),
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
                    path: "src/lib.rs".into(),
                    original_path: None,
                    status: ViewerGitStatus::Modified,
                    diff_stat: None,
                }],
                git_error: None,
            })),
        );

        let tray_screen = rendered(&model, 120, 34);
        assert!(tray_screen.contains("@src/"), "{tray_screen}");
        assert!(tray_screen.contains("@Cargo.toml"), "{tray_screen}");

        // Tab on unexpanded directory `src` completes `@src/` and requests `ViewerExpandDir`.
        let expand_actions = reduce(&mut model, key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(model.composer, "@src/");
        assert!(matches!(
            expand_actions.as_slice(),
            [SessionUiAction::ViewerExpandDir { path, .. }] if path == "src"
        ));

        // Filter to `src/lib.rs` and press Enter -> inserts `@src/lib.rs ` into Composer.
        reduce(&mut model, key(KeyCode::Char('l'), KeyModifiers::NONE));
        let enter_actions = reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(enter_actions.is_empty());
        assert_eq!(model.composer, "@src/lib.rs ");

        // Start a second `@C` mention, navigate Down/Up, press Esc to dismiss without erasing.
        for ch in ['i', 'n', ' ', '@', 'C'] {
            reduce(&mut model, key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert!(rendered(&model, 120, 34).contains("@Cargo.toml"));
        reduce(&mut model, key(KeyCode::Down, KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Up, KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(model.composer, "@src/lib.rs in @C");
        assert!(file_mention_candidates(&model).is_empty());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn dual_pane_reader_citations_checks_log_elastic_pin_and_mouse_gutter_work() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut session = snapshot(SessionLifecycle::Ready);
        session.latest_turn_id = Some(turn_id);
        session.turns.push(SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            turn_revision: 2,
            status: SessionTurnStatus::Completed,
            completed_at_ms: Some(2),
            failure_code: None,
        });
        session.transcript.entries = vec![
            transcript_entry(
                &ids,
                1,
                Some(turn_id),
                TranscriptKind::User,
                "verify changes",
                None,
            ),
            transcript_entry(
                &ids,
                2,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "Run cargo test",
                Some(serde_json::json!({
                    "descriptor": {
                        "tool_call_id": "chk-1",
                        "name": "process",
                        "input": {"command": "cargo test -p latte-tui"}
                    }
                })),
            ),
            transcript_entry(
                &ids,
                3,
                Some(turn_id),
                TranscriptKind::ToolResult,
                "\x1b[32mtest ok\x1b[0m\nall passed",
                Some(serde_json::json!({
                    "tool_call_id": "chk-1",
                    "name": "process",
                    "failed": false
                })),
            ),
        ];

        let mut model = SessionUiModel {
            sessions: vec![session],
            size: (132, 36),
            ..Default::default()
        };
        let gen1 = model.viewer.begin_refresh();
        reduce(
            &mut model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::Snapshot {
                request_id: gen1,
                tree: vec![crate::widgets::ViewerTreeEntry {
                    path: "src/lib.rs".into(),
                    name: "lib.rs".into(),
                    depth: 0,
                    is_dir: false,
                    is_expanded: false,
                    status: Some(ViewerGitStatus::Modified),
                }],
                tree_truncated: false,
                is_git_repo: true,
                branch: Some("feat/ui".into()),
                git_changes: vec![
                    crate::widgets::ViewerGitChange {
                        path: "src/lib.rs".into(),
                        original_path: None,
                        status: ViewerGitStatus::Modified,
                        diff_stat: Some(crate::widgets::ViewerDiffStat {
                            added: 2,
                            deleted: 1,
                            binary: false,
                        }),
                    },
                    crate::widgets::ViewerGitChange {
                        path: "src/other.rs".into(),
                        original_path: None,
                        status: ViewerGitStatus::Added,
                        diff_stat: Some(crate::widgets::ViewerDiffStat {
                            added: 4,
                            deleted: 0,
                            binary: false,
                        }),
                    },
                ],
                git_error: None,
            })),
        );

        let rail_layout = viewport_layout(Rect::new(0, 0, 132, 36), visual_state(&model), &model);

        // Ctrl+] focuses Right Pane; Enter on first changed file drills into 54% DiffReader.
        reduce(&mut model, key(KeyCode::Char(']'), KeyModifiers::CONTROL));
        assert_eq!(model.focus, SessionFocus::RightPane);
        let diff_actions = reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        let diff_req = match diff_actions.as_slice() {
            [SessionUiAction::ViewerLoadDiff { request_id, path }] if path == "src/lib.rs" => {
                *request_id
            }
            other => panic!("expected ViewerLoadDiff, got {other:?}"),
        };
        let reader_layout = viewport_layout(Rect::new(0, 0, 132, 36), visual_state(&model), &model);
        assert!(
            reader_layout.right_pane.width > rail_layout.right_pane.width,
            "drilling into reader must elastically widen right pane"
        );

        reduce(
            &mut model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::FileDiff {
                request_id: diff_req,
                diff: crate::widgets::ViewerFileDiff {
                    path: "src/lib.rs".into(),
                    status: Some(ViewerGitStatus::Modified),
                    lines: vec![
                        crate::widgets::ViewerDiffLine {
                            text: "@@ -10,2 +10,3 @@".into(),
                            kind: crate::widgets::ViewerDiffLineKind::Hunk,
                            old_line: None,
                            new_line: None,
                        },
                        crate::widgets::ViewerDiffLine {
                            text: "+let alpha = 1;".into(),
                            kind: crate::widgets::ViewerDiffLineKind::Added,
                            old_line: None,
                            new_line: Some(10),
                        },
                        crate::widgets::ViewerDiffLine {
                            text: "+let beta = 2;".into(),
                            kind: crate::widgets::ViewerDiffLineKind::Added,
                            old_line: None,
                            new_line: Some(11),
                        },
                    ],
                    added: 2,
                    deleted: 0,
                },
            })),
        );

        // Move to row 1 (`j`), extend range to row 2 (`J`), and press `@` -> cites `@src/lib.rs:10-11`!
        reduce(&mut model, key(KeyCode::Char('j'), KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Char('J'), KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Char('@'), KeyModifiers::NONE));
        assert_eq!(model.focus, SessionFocus::Composer);
        assert_eq!(model.composer, "@src/lib.rs:10-11 ");

        // Refocus Right Pane (`Ctrl+]`), switch to Source mode (`p`), load preview, and cite via mouse gutter click!
        reduce(&mut model, key(KeyCode::Char(']'), KeyModifiers::CONTROL));
        let prev_actions = reduce(&mut model, key(KeyCode::Char('p'), KeyModifiers::NONE));
        let prev_req = match prev_actions.as_slice() {
            [SessionUiAction::ViewerLoadPreview { request_id, path }] if path == "src/lib.rs" => {
                *request_id
            }
            other => panic!("expected ViewerLoadPreview, got {other:?}"),
        };
        reduce(
            &mut model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::FilePreview {
                request_id: prev_req,
                preview: crate::widgets::ViewerFilePreview {
                    path: "src/lib.rs".into(),
                    lines: vec!["fn a() {}".into(), "fn b() {}".into(), "fn c() {}".into()],
                    highlights: Vec::new(),
                    truncated: false,
                    show_line_numbers: true,
                    unsupported_reason: None,
                    raw_text: None,
                    raw_sha256: None,
                },
            })),
        );
        let cur_layout = viewport_layout(Rect::new(0, 0, 132, 36), visual_state(&model), &model);
        let r_body = right_reader_body_rect(cur_layout.right_pane);
        // Click gutter on 3rd line (`row = r_body.y + 2`, `col = right_pane.x + 1`).
        reduce(
            &mut model,
            SessionUiInput::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: cur_layout.right_pane.x + 1,
                row: r_body.y + 2,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert_eq!(model.focus, SessionFocus::Composer);
        assert_eq!(model.composer, "@src/lib.rs:10-11 @src/lib.rs:3 ");

        // Step next/prev changed file (`]` / `[`) and toggle pin (`z` and `Ctrl+\`).
        reduce(&mut model, key(KeyCode::Char(']'), KeyModifiers::CONTROL));
        let step_next = reduce(&mut model, key(KeyCode::Char(']'), KeyModifiers::NONE));
        assert!(matches!(
            step_next.as_slice(),
            [SessionUiAction::ViewerLoadPreview { path, .. }] if path == "src/other.rs"
        ));
        let step_prev = reduce(&mut model, key(KeyCode::Char('['), KeyModifiers::NONE));
        assert!(matches!(
            step_prev.as_slice(),
            [SessionUiAction::ViewerLoadPreview { path, .. }] if path == "src/lib.rs"
        ));
        reduce(&mut model, key(KeyCode::Char('z'), KeyModifiers::NONE));
        assert!(model.right_pane_pinned);
        reduce(&mut model, key(KeyCode::Char('\\'), KeyModifiers::CONTROL));
        assert!(!model.right_pane_pinned);

        // Collapse back to Changes rail (`h`), move down to `Checks` row, and drill into `LogReader`!
        reduce(&mut model, key(KeyCode::Char('h'), KeyModifiers::NONE));
        assert!(model.viewer_reader.is_none());
        reduce(&mut model, key(KeyCode::Char('j'), KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Char('j'), KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            model.viewer_reader,
            Some(RightReaderTarget::Check { index: 0 })
        ));
        let check_screen = rendered(&model, 132, 36);
        assert!(check_screen.contains("$ cargo test -p latte-tui"));
        assert!(check_screen.contains("test ok"));
        assert!(!check_screen.contains('\x1b'));
        reduce(&mut model, key(KeyCode::Char('j'), KeyModifiers::NONE));
        reduce(&mut model, key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(model.viewer_reader.is_none());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn live_agent_follow_previews_pending_approval_diff_and_trays_filter_cleanly() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut perm_session = snapshot(SessionLifecycle::WaitingPermission);
        perm_session.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: "eff-follow".into(),
            description: "Edit src/app.rs".into(),
            expected_turn_revision: 2,
        });
        perm_session.transcript.entries.push(transcript_entry(
            &ids,
            2,
            Some(turn_id),
            TranscriptKind::ToolCall,
            "Edit src/app.rs",
            Some(serde_json::json!({
                "descriptor": {
                    "effect_id": "eff-follow",
                    "name": "edit_file",
                    "input": {
                        "path": "src/app.rs",
                        "before": "let old_val = 1;",
                        "after": "let new_val = 2;"
                    }
                }
            })),
        ));
        let mut model = SessionUiModel {
            sessions: vec![perm_session],
            size: (130, 34),
            ..Default::default()
        };
        let screen = rendered(&model, 130, 34);
        assert!(screen.contains("‹ Approval"), "{screen}");
        assert!(screen.contains("-let old_val = 1;"), "{screen}");
        assert!(screen.contains("+let new_val = 2;"), "{screen}");

        // Manual override suppresses automatic follow so user inspection isn't hijacked.
        model.viewer_manual_override = true;
        let manual_screen = rendered(&model, 130, 34);
        assert!(!manual_screen.contains("‹ Approval"));

        // Ctrl+Y toggles mouse_capture_enabled; Ctrl+S / Ctrl+K / Ctrl+P / Ctrl+Q work cleanly.
        let mut ready = SessionUiModel::with_startup(test_startup());
        let s1 = snapshot(SessionLifecycle::Ready);
        let s2 = snapshot(SessionLifecycle::Failed);
        ready.session_catalog = vec![
            session_summary(&s1, "Alpha refactor", "~/ws1"),
            session_summary(&s2, "Beta bugfix", "~/ws2"),
        ];

        assert!(ready.mouse_capture_enabled);
        reduce(&mut ready, key(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert!(!ready.mouse_capture_enabled);
        reduce(&mut ready, key(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert!(ready.mouse_capture_enabled);

        // Ctrl+K toggles model picker on and off.
        reduce(&mut ready, key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert!(ready.model_picker.is_some());
        reduce(&mut ready, key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert!(ready.model_picker.is_none());

        // Ctrl+S opens session picker; `/` enters live filter mode; Esc clears filter first, second Esc closes.
        let _ = reduce(&mut ready, key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        ready.session_picker = true;
        reduce(&mut ready, key(KeyCode::Char('/'), KeyModifiers::NONE));
        for ch in "beta".chars() {
            reduce(&mut ready, key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(filtered_sessions(&ready).len(), 1);
        assert_eq!(filtered_sessions(&ready)[0].title, "Beta bugfix");
        reduce(&mut ready, key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(ready.session_picker);
        assert_eq!(filtered_sessions(&ready).len(), 2);
        reduce(&mut ready, key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!ready.session_picker);

        // Ctrl+P opens command palette and filters live on typing.
        reduce(&mut ready, key(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert!(ready.command_palette);
        for ch in "comp".chars() {
            reduce(&mut ready, key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(filtered_commands(&ready).len(), 1);
        assert_eq!(filtered_commands(&ready)[0].id, BuiltinCommand::Compact);
        reduce(&mut ready, key(KeyCode::Backspace, KeyModifiers::NONE));
        reduce(&mut ready, key(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert!(!ready.command_palette);

        // Ctrl+Q quits cleanly from Composer focus.
        assert_eq!(
            reduce(&mut ready, key(KeyCode::Char('q'), KeyModifiers::CONTROL)),
            vec![SessionUiAction::Quit]
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn mouse_quick_controls_wheel_scroll_filename_first_changes_and_drag_copy_work() {
        let mouse_event = |kind, column, row, modifiers| {
            SessionUiInput::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers,
            })
        };
        assert_eq!(
            split_change_filename_and_dir("DESIGN.md", 20),
            ("DESIGN.md", None)
        );
        assert_eq!(
            split_change_filename_and_dir("crates/latte-code/tests/e2e/ui.rs", 16),
            ("ui.rs", Some("crates/.../e2e".into()))
        );
        assert_eq!(
            split_change_filename_and_dir("crates/latte-code/tests/e2e/ui.rs", 9),
            ("ui.rs", Some(".../e2e".into()))
        );
        assert_eq!(
            split_change_filename_and_dir("crates/latte-code/tests/e2e/ui.rs", 2),
            ("ui.rs", None)
        );

        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut sess = snapshot(SessionLifecycle::Ready);
        sess.turns.push(latte_core::SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            status: SessionTurnStatus::Completed,
            turn_revision: 2,
            completed_at_ms: Some(2),
            failure_code: None,
        });
        sess.latest_turn_id = Some(turn_id);
        sess.transcript.entries.push(transcript_entry(
            &ids,
            1,
            Some(turn_id),
            TranscriptKind::User,
            "Check 界面渲染 output",
            None,
        ));
        sess.transcript.entries.push(transcript_entry(
            &ids,
            2,
            Some(turn_id),
            TranscriptKind::ToolCall,
            "Read a",
            Some(serde_json::json!({"descriptor":{"tool_call_id":"c1","name":"read_file","input":{"path":"a.rs"}}})),
        ));
        sess.transcript.entries.push(transcript_entry(
            &ids,
            3,
            Some(turn_id),
            TranscriptKind::ToolResult,
            "ok a",
            Some(serde_json::json!({"tool_call_id":"c1"})),
        ));
        sess.transcript.entries.push(transcript_entry(
            &ids,
            4,
            Some(turn_id),
            TranscriptKind::ToolCall,
            "Read b",
            Some(serde_json::json!({"descriptor":{"tool_call_id":"c2","name":"read_file","input":{"path":"b.rs"}}})),
        ));
        sess.transcript.entries.push(transcript_entry(
            &ids,
            5,
            Some(turn_id),
            TranscriptKind::ToolResult,
            "ok b",
            Some(serde_json::json!({"tool_call_id":"c2"})),
        ));
        sess.transcript.entries.push(transcript_entry(
            &ids,
            6,
            Some(turn_id),
            TranscriptKind::Completion,
            "Result: 界面渲染 passed cleanly.",
            None,
        ));

        let mut model = SessionUiModel::with_startup(test_startup());
        model.active_session = Some(ActiveSession::Existing(sess.session_id));
        model.sessions = vec![sess];
        model.size = (140, 18);

        let req = model.viewer.begin_refresh();
        let changes: Vec<crate::widgets::ViewerGitChange> = (0..18)
            .map(|i| crate::widgets::ViewerGitChange {
                path: format!("crates/latte-code/src/module_{i:02}.rs"),
                original_path: None,
                status: ViewerGitStatus::Modified,
                diff_stat: Some(crate::widgets::ViewerDiffStat {
                    added: i + 1,
                    deleted: 0,
                    binary: false,
                }),
            })
            .collect();
        reduce(
            &mut model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::Snapshot {
                request_id: req,
                tree: Vec::new(),
                tree_truncated: false,
                is_git_repo: true,
                branch: Some("feat/tui".into()),
                git_changes: changes,
                git_error: None,
            })),
        );

        // 1. Free mouse-wheel scrolling in `Changes` works even while `viewer_diff_index == 0`!
        let layout = viewport_layout(Rect::new(0, 0, 140, 18), visual_state(&model), &model);
        assert_eq!(model.viewer_diff_index, 0);
        let top_screen = rendered(&model, 140, 18);
        assert!(top_screen.contains("module_00.rs"));
        assert!(!top_screen.contains("module_17.rs"));
        for _ in 0..4 {
            reduce(
                &mut model,
                SessionUiInput::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: layout.right_pane.x + 4,
                    row: layout.right_pane.y + 4,
                    modifiers: KeyModifiers::NONE,
                }),
            );
        }
        assert!(model.viewer_v_scroll > 0);
        let scrolled_screen = rendered(&model, 140, 18);
        assert!(
            scrolled_screen.contains("module_17.rs"),
            "{scrolled_screen}"
        );

        // 2. Top-right quick buttons (`↻` refresh, `»` hide, `«` same-spot show) + footer `Elastic` pin toggle!
        let hits = right_pane_tab_hitboxes(&model, layout.right_pane);
        assert_eq!(hits.trailing_actions.len(), 2);
        let refresh_col = hits.trailing_actions[0].x + 1;
        let hide_col = hits.trailing_actions[1].x + 1;
        assert_eq!(hits.trailing_actions[1].right(), 140);

        reduce(
            &mut model,
            SessionUiInput::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: layout.right_pane.x + 2,
                row: layout.right_pane.bottom() - 1,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert!(model.right_pane_pinned);

        let pinned_hits = right_pane_tab_hitboxes(
            &model,
            viewport_layout(Rect::new(0, 0, 140, 18), visual_state(&model), &model).right_pane,
        );
        let refresh_actions = reduce(
            &mut model,
            SessionUiInput::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: pinned_hits.trailing_actions[0].x + 1,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert!(matches!(
            refresh_actions.as_slice(),
            [SessionUiAction::ViewerRefresh { .. }]
        ));
        assert_eq!(refresh_col, pinned_hits.trailing_actions[0].x + 1);

        // Hide via `»` at `hide_col`, then re-show via `«` at the exact same `(hide_col, 0)`!
        reduce(
            &mut model,
            SessionUiInput::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: hide_col,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert!(!model.right_pane_open);
        let hidden_screen = rendered(&model, 140, 18);
        assert!(hidden_screen.contains("«"));
        reduce(
            &mut model,
            SessionUiInput::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: hide_col,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert!(model.right_pane_open);

        // 3. Click Left WhisperBar `^P commands` to open FloatTray, wheel down, and click to run `/help`;
        //    then click outside the tray to dismiss!
        let cur_layout = viewport_layout(Rect::new(0, 0, 140, 18), visual_state(&model), &model);
        let cbox = composer_box_rect(cur_layout);
        reduce(
            &mut model,
            SessionUiInput::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: cbox.right() - 3,
                row: cbox.bottom(),
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert!(model.command_palette);
        let tray = active_float_tray_geometry(&model, visual_state(&model), cur_layout)
            .expect("commands tray geometry");
        reduce(
            &mut model,
            SessionUiInput::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: tray.rect.x + 4,
                row: tray.item_start_y,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert_eq!(model.command_index, 1);
        // Click outside tray dismisses it.
        reduce(
            &mut model,
            SessionUiInput::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: cbox.x + 2,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert!(!model.command_palette);

        // 4. Stationary click on `^O details` disclosure row toggles `tools_expanded`.
        let buf = rendered_buffer(&model, 140, 18);
        let (_, details_y) = find_text_row(&buf, "^O details").expect("folded tool cluster row");
        reduce(
            &mut model,
            SessionUiInput::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: cur_layout.center.x + 6,
                row: details_y,
                modifiers: KeyModifiers::NONE,
            }),
        );
        reduce(
            &mut model,
            SessionUiInput::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: cur_layout.center.x + 6,
                row: details_y,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert!(model.tools_expanded);
        model.tools_expanded = false;

        // 5. Drag text selection across CJK + ASCII prose highlights cells (`REVERSED`) while dragging
        //    and copies clean text into `pending_clipboard_text` on release!
        let buf2 = rendered_buffer(&model, 140, 18);
        let (res_x, res_y) = find_text_row(&buf2, "Result: ").expect("completion prose row");
        reduce(
            &mut model,
            SessionUiInput::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: res_x,
                row: res_y,
                modifiers: KeyModifiers::NONE,
            }),
        );
        reduce(
            &mut model,
            SessionUiInput::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: res_x + 31,
                row: res_y,
                modifiers: KeyModifiers::NONE,
            }),
        );
        let drag_buf = rendered_buffer(&model, 140, 18);
        assert!(
            drag_buf[(res_x, res_y)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        reduce(
            &mut model,
            SessionUiInput::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: res_x + 31,
                row: res_y,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert_eq!(
            model.pending_clipboard_text.as_deref(),
            Some("Result: 界面渲染 passed cleanly.")
        );

        // 6. Keyboard `j`/`k` in Changes and Files scrolls selection into view (`sync_rail_selection_into_view`),
        //    and Right WhisperBar + BreadcrumbBar `»` + Reader reverse-drag copy work cleanly.
        model.focus = SessionFocus::RightPane;
        model.viewer_v_scroll = 0;
        for _ in 0..16 {
            reduce(&mut model, key(KeyCode::Char('j'), KeyModifiers::NONE));
        }
        assert!(model.viewer_v_scroll > 0);
        for _ in 0..16 {
            reduce(&mut model, key(KeyCode::Char('k'), KeyModifiers::NONE));
        }
        assert_eq!(model.viewer_v_scroll, 0);

        // Right Index Rail WhisperBar: left toggles pin, middle focuses composer, right hides pane.
        let r_layout = viewport_layout(Rect::new(0, 0, 140, 18), visual_state(&model), &model);
        let r_foot_y = r_layout.right_pane.bottom() - 1;
        let was_pinned = model.right_pane_pinned;
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                r_layout.right_pane.x + 2,
                r_foot_y,
                KeyModifiers::NONE,
            ),
        );
        assert_ne!(model.right_pane_pinned, was_pinned);
        let r_layout = viewport_layout(Rect::new(0, 0, 140, 18), visual_state(&model), &model);
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                r_layout.right_pane.right() - 14,
                r_foot_y,
                KeyModifiers::NONE,
            ),
        );
        assert_eq!(model.focus, SessionFocus::Composer);
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                r_layout.right_pane.right() - 3,
                r_foot_y,
                KeyModifiers::NONE,
            ),
        );
        assert!(!model.right_pane_open);
        model.right_pane_open = true;

        // Open CodeReader on `module_00.rs`, reverse-drag copy code without line numbers, click `@ cite`,
        // click `Esc rail` / `BreadcrumbBar` `»`.
        let p_actions = open_file_in_preview(&mut model, "src/lib.rs".into());
        let p_req = match p_actions.as_slice() {
            [SessionUiAction::ViewerLoadPreview { request_id, .. }] => *request_id,
            other => panic!("unexpected actions: {other:?}"),
        };
        reduce(
            &mut model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::FilePreview {
                request_id: p_req,
                preview: crate::widgets::ViewerFilePreview {
                    path: "src/lib.rs".into(),
                    lines: vec!["pub fn alpha() {}".into(), "pub fn beta() {}".into()],
                    highlights: Vec::new(),
                    truncated: false,
                    show_line_numbers: true,
                    unsupported_reason: None,
                    raw_text: None,
                    raw_sha256: None,
                },
            })),
        );
        let reader_view = viewport_layout(Rect::new(0, 0, 140, 18), visual_state(&model), &model);
        let rd_body = right_reader_body_rect(reader_view.right_pane);
        let g_cols = active_reader_gutter_cols(&model, rd_body.width);
        let code_x = rd_body.x + g_cols;
        model.pending_clipboard_text = None;
        // Reverse drag (right-to-left) exercises `ordered_endpoints` reverse branch!
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                code_x + 16,
                rd_body.y,
                KeyModifiers::NONE,
            ),
        );
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Drag(MouseButton::Left),
                code_x,
                rd_body.y,
                KeyModifiers::NONE,
            ),
        );
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Up(MouseButton::Left),
                code_x,
                rd_body.y,
                KeyModifiers::NONE,
            ),
        );
        assert_eq!(
            model.pending_clipboard_text.as_deref(),
            Some("pub fn alpha() {}")
        );
        // Click Reader WhisperBar left (`@ cite`) and right (`Esc rail`).
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                reader_view.right_pane.x + 3,
                reader_view.right_pane.bottom() - 1,
                KeyModifiers::NONE,
            ),
        );
        assert!(model.composer.contains("@src/lib.rs:1"));
        let _ = open_file_in_preview(&mut model, "src/lib.rs".into());
        let reader_view = viewport_layout(Rect::new(0, 0, 140, 18), visual_state(&model), &model);
        // Click BreadcrumbBar `»` hide button.
        let bc_hits = right_reader_breadcrumb_hitboxes(
            &model,
            model.viewer_reader.as_ref().unwrap(),
            reader_view.right_pane,
        );
        let bc_hide = bc_hits.hide.expect("breadcrumb hide button");
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                bc_hide.x + 1,
                bc_hide.y,
                KeyModifiers::NONE,
            ),
        );
        assert!(!model.right_pane_open);
        model.right_pane_open = true;
        close_right_reader(&mut model);

        // 7. Click FloatTray rows for Models (`Ctrl+K`), Sessions (`Ctrl+S`), Shortcuts (`?`), Slash (`/`), and Files (`@`),
        //    plus Left WhisperBar `Shift+Tab mode` click!
        model.composer.clear();
        model.composer_tail_offset = 0;
        let l_layout = viewport_layout(Rect::new(0, 0, 140, 18), visual_state(&model), &model);
        let cbox = composer_box_rect(l_layout);
        // Left WhisperBar `Shift+Tab mode` click cycles permission mode.
        let mode_actions = reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                cbox.right() - 20,
                cbox.bottom(),
                KeyModifiers::NONE,
            ),
        );
        assert!(matches!(
            mode_actions.as_slice(),
            [SessionUiAction::SetPermissionMode { .. }]
        ));

        // Models tray click
        reduce(&mut model, key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        let tray = active_float_tray_geometry(&model, visual_state(&model), l_layout).unwrap();
        let _ = reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                tray.rect.x + 4,
                tray.item_start_y,
                KeyModifiers::NONE,
            ),
        );
        model.model_picker = None;
        model.pending_model_switch = None;

        // Sessions tray click
        let s_cat = snapshot(SessionLifecycle::Ready);
        model.session_catalog = vec![session_summary(&s_cat, "Saved S1", "~/ws")];
        model.session_picker = true;
        let tray = active_float_tray_geometry(&model, visual_state(&model), l_layout).unwrap();
        let s_act = reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                tray.rect.x + 4,
                tray.item_start_y,
                KeyModifiers::NONE,
            ),
        );
        assert!(matches!(
            s_act.as_slice(),
            [SessionUiAction::OpenSession { .. }]
        ));
        model.session_picker = false;

        // Shortcuts tray click closes help
        model.help = true;
        let tray = active_float_tray_geometry(&model, visual_state(&model), l_layout).unwrap();
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                tray.rect.x + 4,
                tray.rect.y + 1,
                KeyModifiers::NONE,
            ),
        );
        assert!(!model.help);

        // Slash suggestions tray click
        model.focus = SessionFocus::Composer;
        model.composer = "/hel".into();
        model.composer_tail_offset = 0;
        let tray = active_float_tray_geometry(&model, visual_state(&model), l_layout).unwrap();
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                tray.rect.x + 4,
                tray.item_start_y,
                KeyModifiers::NONE,
            ),
        );
        assert!(model.help);
        model.help = false;

        // `@` File mention tray click
        model.composer = "@mod".into();
        model.composer_tail_offset = 0;
        let tray = active_float_tray_geometry(&model, visual_state(&model), l_layout).unwrap();
        reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                tray.rect.x + 4,
                tray.item_start_y,
                KeyModifiers::NONE,
            ),
        );
        assert!(
            model
                .composer
                .starts_with("@crates/latte-code/src/module_00.rs")
        );

        // 8. SafetyTray clicks: Permission (`Allow once` & `Deny`) and Reconciliation (`Review`, `Cancel`, `Confirm`).
        let mut perm_sess = snapshot(SessionLifecycle::WaitingPermission);
        perm_sess.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: "req-mouse".into(),
            description: "Write file".into(),
            expected_turn_revision: 2,
        });
        let mut perm_model = SessionUiModel {
            sessions: vec![perm_sess],
            size: (120, 24),
            ..Default::default()
        };
        reduce(&mut perm_model, SessionUiInput::FrameRendered);
        let p_layout = viewport_layout(
            Rect::new(0, 0, 120, 24),
            visual_state(&perm_model),
            &perm_model,
        );
        let p_box = composer_box_rect(p_layout);
        let chip_y = p_box.bottom() - 2;
        let allow_act = reduce(
            &mut perm_model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                p_box.x + 4,
                chip_y,
                KeyModifiers::NONE,
            ),
        );
        assert!(matches!(
            allow_act.as_slice(),
            [SessionUiAction::ResolvePermission { allow: true, .. }]
        ));

        let mut rec_sess = snapshot(SessionLifecycle::ReconciliationRequired);
        let eff_id = EffectId::new("eff-mouse-1").unwrap();
        let mut rec_model = SessionUiModel {
            sessions: vec![rec_sess.clone()],
            reconciliation_hint: Some((rec_sess.session_id, eff_id)),
            size: (120, 24),
            ..Default::default()
        };
        let rec_layout = viewport_layout(
            Rect::new(0, 0, 120, 24),
            visual_state(&rec_model),
            &rec_model,
        );
        let rec_box = composer_box_rect(rec_layout);
        let rec_chip_y = rec_box.bottom() - 2;
        // Click `[Ctrl+R] Review`
        reduce(
            &mut rec_model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                rec_box.x + 4,
                rec_chip_y,
                KeyModifiers::NONE,
            ),
        );
        assert!(rec_model.reconciliation_confirmation.is_some());
        // Click `[Esc] Cancel`
        reduce(
            &mut rec_model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                rec_box.x + 30,
                rec_chip_y,
                KeyModifiers::NONE,
            ),
        );
        assert!(rec_model.reconciliation_confirmation.is_none());
        // Click `[Ctrl+R] Review` then `[Ctrl+A] Confirm failed`
        reduce(
            &mut rec_model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                rec_box.x + 4,
                rec_chip_y,
                KeyModifiers::NONE,
            ),
        );
        let confirm_act = reduce(
            &mut rec_model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                rec_box.x + 4,
                rec_chip_y,
                KeyModifiers::NONE,
            ),
        );
        assert!(matches!(
            confirm_act.as_slice(),
            [SessionUiAction::ReconcileUnknown { .. }]
        ));
        rec_sess.lifecycle = SessionLifecycle::Ready;
        let _ = rec_sess;
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn live_working_status_and_animation_ticks_track_all_execution_phases() {
        let mut model = idle_model();
        assert_eq!(derive_working_status(&model), None);
        assert!(!is_model_actively_working(&model));
        assert_eq!(format_elapsed_compact(Duration::from_millis(900)), None);
        assert_eq!(
            format_elapsed_compact(Duration::from_secs(7)),
            Some("7s".into())
        );
        assert_eq!(
            format_elapsed_compact(Duration::from_secs(75)),
            Some("1m 15s".into())
        );

        // 1. Optimistic pending submission before Running snapshot arrives -> "Sending prompt…"
        model.pending_submission = Some(PendingSubmission {
            submission_id: 1,
            prompt: "find provider config".into(),
            session_id: None,
            after_sequence: 0,
        });
        sync_active_timer(&mut model);
        assert!(is_model_actively_working(&model));
        assert_eq!(
            derive_working_status(&model),
            Some(WorkingStatusLine {
                kind: WorkingStatusKind::WavePulse,
                label: "Sending prompt…".into(),
            })
        );
        for _ in 0..4 {
            assert!(reduce(&mut model, SessionUiInput::Tick).is_empty());
        }
        assert_eq!(model.anim_frame, 4);

        // 2. Running session waiting on LLM -> "Waiting for response…"
        let mut running = working_model();
        sync_active_timer(&mut running);
        running.active_turn_started_at = Some((
            running.selected_session().and_then(|s| s.active_turn_id),
            Instant::now()
                .checked_sub(Duration::from_secs(4))
                .expect("checked Instant sub"),
        ));
        let wait_screen = rendered(&running, 120, 40);
        assert!(wait_screen.contains("Waiting for response…"));
        assert!(wait_screen.contains("4s"));
        assert!(wait_screen.contains("Enter queue · ^C interrupt"));

        // 3. Running tool variants + retry + streaming delta + compaction + disconnection.
        let turn_id = running
            .selected_session()
            .and_then(|s| s.active_turn_id)
            .expect("active turn");
        for (tool, expected_phase) in [
            ("read_file", "Reading file…"),
            ("read_project_manifest", "Reading project manifest…"),
            ("list_directory", "Exploring files…"),
            ("search", "Searching workspace…"),
            ("process", "Running command…"),
            ("edit_file", "Editing file…"),
            ("write_file", "Writing file…"),
            ("git_diff", "Inspecting Git diff…"),
            ("custom_op", "Executing tool…"),
        ] {
            assert_eq!(running_tool_phase_label(tool), expected_phase);
        }

        reduce(
            &mut running,
            SessionUiInput::Progress(SessionTransientProgress::ProviderAttempt {
                turn_id,
                number: 2,
            }),
        );
        assert_eq!(
            derive_working_status(&running),
            Some(WorkingStatusLine {
                kind: WorkingStatusKind::WavePulse,
                label: "Retrying response · provider attempt 2…".into(),
            })
        );

        reduce(
            &mut running,
            SessionUiInput::Progress(SessionTransientProgress::AssistantDelta {
                turn_id,
                text: "Here is the answer".into(),
            }),
        );
        assert_eq!(
            derive_working_status(&running),
            Some(WorkingStatusLine {
                kind: WorkingStatusKind::WavePulse,
                label: "Generating response…".into(),
            })
        );

        reduce(
            &mut running,
            SessionUiInput::Progress(SessionTransientProgress::ToolProgress {
                turn_id,
                name: "process".into(),
                detail: "cargo test --locked".into(),
            }),
        );
        assert!(rendered(&running, 120, 40).contains("Bash: cargo test --locked"));

        running.connection = ConnectionState::Disconnected;
        assert_eq!(
            derive_working_status(&running),
            Some(WorkingStatusLine {
                kind: WorkingStatusKind::Unknown,
                label: "Connection lost · awaiting runtime state".into(),
            })
        );
        assert!(rendered(&running, 120, 40).contains("Connection lost · awaiting runtime state"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn safety_tray_approval_supports_uppercase_numeric_ime_paste_arrows_and_exact_mouse_hitboxes() {
        let mouse_event = |kind: MouseEventKind, column: u16, row: u16, modifiers: KeyModifiers| {
            SessionUiInput::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers,
            })
        };
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let make_perm_model = |req_id: &str, tool_name: &str| -> SessionUiModel {
            let mut sess = snapshot(SessionLifecycle::WaitingPermission);
            sess.active_turn_id = Some(turn_id);
            sess.pending = Some(SessionPendingRequest::Permission {
                turn_id,
                request_id: req_id.into(),
                description: "Run shell command: ls -la".into(),
                expected_turn_revision: 2,
            });
            sess.transcript.entries.push(transcript_entry(
                &ids,
                2,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "shell",
                Some(serde_json::json!({
                    "descriptor": {
                        "effect_id": req_id,
                        "name": tool_name,
                        "input": {"shell": "ls -la"}
                    }
                })),
            ));
            SessionUiModel {
                sessions: vec![sess],
                size: (120, 30),
                ..Default::default()
            }
        };

        // 1. Before FrameRendered: keys, IME paste, and mouse clicks must NOT resolve unseen prompt.
        let mut unrendered = make_perm_model("req-0", "process");
        assert!(
            reduce(
                &mut unrendered,
                key(KeyCode::Char('Y'), KeyModifiers::SHIFT)
            )
            .is_empty()
        );
        assert!(reduce(&mut unrendered, SessionUiInput::Paste("y".into())).is_empty());
        let lay0 = viewport_layout(
            Rect::new(0, 0, 120, 30),
            visual_state(&unrendered),
            &unrendered,
        );
        let geo0 = active_safety_tray_layout(&unrendered, visual_state(&unrendered), lay0)
            .expect("safety tray layout");
        assert!(
            reduce(
                &mut unrendered,
                mouse_event(
                    MouseEventKind::Down(MouseButton::Left),
                    geo0.action_hitboxes[0].x + 2,
                    geo0.action_hitboxes[0].y,
                    KeyModifiers::NONE,
                ),
            )
            .is_empty()
        );

        // 2. Rendered prompt: untouched Enter & Space are inert; process omits cwd -> `Run process · .`
        let mut model = make_perm_model("req-1", "process");
        reduce(&mut model, SessionUiInput::FrameRendered);
        let screen0 = rendered(&model, 120, 30);
        assert!(screen0.contains("Run process · ."));
        assert!(screen0.contains("Enter does nothing"));
        assert!(reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert!(reduce(&mut model, key(KeyCode::Char(' '), KeyModifiers::NONE)).is_empty());
        assert!(reduce(&mut model, SessionUiInput::Paste("not-a-shortcut".into())).is_empty());

        // 3. Uppercase/Shift, numeric, Esc, fullwidth, and IME single-char paste shortcuts.
        for k in [
            KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT),
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('ｙ'), KeyModifiers::NONE),
        ] {
            let act = reduce(&mut model, SessionUiInput::Key(k));
            assert!(matches!(
                act.as_slice(),
                [SessionUiAction::ResolvePermission { allow: true, .. }]
            ));
        }
        for k in [
            KeyEvent::new(KeyCode::Char('N'), KeyModifiers::SHIFT),
            KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        ] {
            let act = reduce(&mut model, SessionUiInput::Key(k));
            assert!(matches!(
                act.as_slice(),
                [SessionUiAction::ResolvePermission { allow: false, .. }]
            ));
        }
        for k in [
            KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT),
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
        ] {
            let act = reduce(&mut model, SessionUiInput::Key(k));
            assert_eq!(act.len(), 2);
        }
        // Ordinary and multi-character pastes are strictly inert during `WaitingPermission`
        // (even when an option is focused) and must never approve or escalate `PermissionMode`.
        model.permission_mode = latte_core::PermissionMode::Ask;
        model.permission_focus = Some(1);
        for pasted in [
            "y",
            "ｙ\n",
            "\x1b[31myy\x1b[0m",
            "a",
            "aa",
            "aaaa",
            "n",
            "nn",
            "1",
            "2",
            "3",
            "\n",
            " ",
        ] {
            assert!(
                reduce(&mut model, SessionUiInput::Paste(pasted.into())).is_empty(),
                "paste {pasted:?} must not dispatch permission actions"
            );
        }
        assert_eq!(model.permission_mode, latte_core::PermissionMode::Ask);
        model.permission_focus = None;

        // 3b. SSE Lagged / Disconnected recovery via `SessionOpened` & `SessionCatalog`
        //     must restore `ConnectionState::Connected` so all 3 approval paths remain live!
        let mut recovered = make_perm_model("req-lag", "process");
        let lag_snap = recovered.selected_session().cloned().unwrap();
        let _ = reduce(&mut recovered, SessionUiInput::Disconnected);
        assert!(!recovered.authority_enabled());
        let _ = reduce(&mut recovered, SessionUiInput::SessionCatalog(Vec::new()));
        assert!(recovered.authority_enabled());
        let _ = reduce(&mut recovered, SessionUiInput::Lagged);
        assert!(!recovered.authority_enabled());
        let _ = reduce(
            &mut recovered,
            SessionUiInput::SessionOpened(Box::new(lag_snap)),
        );
        assert!(recovered.authority_enabled());
        reduce(&mut recovered, SessionUiInput::FrameRendered);
        // Untouched IME newline/space paste while unfocused stays inert.
        assert!(reduce(&mut recovered, SessionUiInput::Paste("\n".into())).is_empty());
        assert!(reduce(&mut recovered, SessionUiInput::Paste(String::new())).is_empty());
        // Direct character key works even after selecting another option with arrows/Vim keys!
        assert!(reduce(&mut recovered, key(KeyCode::Char('l'), KeyModifiers::NONE)).is_empty());
        assert_eq!(recovered.permission_focus, Some(0));
        assert!(reduce(&mut recovered, key(KeyCode::Char('j'), KeyModifiers::NONE)).is_empty());
        assert_eq!(recovered.permission_focus, Some(1));
        assert!(matches!(
            reduce(&mut recovered, key(KeyCode::Char('y'), KeyModifiers::NONE)).as_slice(),
            [SessionUiAction::ResolvePermission { allow: true, .. }]
        ));
        // Selecting via Vim `h` / `k` and confirming via `Enter`, `Ctrl+Enter`,
        // `Ctrl+J` (raw LF), and `Ctrl+M` confirm the focused option, while
        // pasted `"l"`, `"h"`, and `"\r\n"` remain strictly inert.
        assert!(reduce(&mut recovered, key(KeyCode::Char('h'), KeyModifiers::NONE)).is_empty());
        assert_eq!(recovered.permission_focus, Some(0));
        assert!(reduce(&mut recovered, key(KeyCode::Char('k'), KeyModifiers::NONE)).is_empty());
        assert_eq!(recovered.permission_focus, Some(2));
        assert!(matches!(
            reduce(&mut recovered, key(KeyCode::Enter, KeyModifiers::CONTROL)).as_slice(),
            [SessionUiAction::ResolvePermission { allow: false, .. }]
        ));
        assert!(reduce(&mut recovered, SessionUiInput::Paste("l".into())).is_empty());
        assert_eq!(recovered.permission_focus, Some(2));
        assert!(reduce(&mut recovered, SessionUiInput::Paste("h".into())).is_empty());
        assert_eq!(recovered.permission_focus, Some(2));
        assert!(reduce(&mut recovered, SessionUiInput::Paste("\r\n".into())).is_empty());
        assert_eq!(recovered.permission_focus, Some(2));
        assert!(reduce(&mut recovered, key(KeyCode::Right, KeyModifiers::NONE)).is_empty());
        assert_eq!(recovered.permission_focus, Some(0));
        assert!(matches!(
            reduce(
                &mut recovered,
                key(KeyCode::Char('j'), KeyModifiers::CONTROL)
            )
            .as_slice(),
            [SessionUiAction::ResolvePermission { allow: true, .. }]
        ));

        // 4. Arrow / Tab focus navigation + Enter / Space confirmation + CommandError visibility.
        let mut nav_model = make_perm_model("req-2", "write_file");
        reduce(&mut nav_model, SessionUiInput::FrameRendered);
        assert_eq!(nav_model.permission_focus, None);
        assert!(reduce(&mut nav_model, key(KeyCode::Right, KeyModifiers::NONE)).is_empty());
        assert_eq!(nav_model.permission_focus, Some(0));
        assert!(rendered(&nav_model, 120, 30).contains("Enter/Space confirm"));
        assert!(reduce(&mut nav_model, key(KeyCode::Left, KeyModifiers::NONE)).is_empty());
        assert_eq!(nav_model.permission_focus, Some(2));
        assert!(matches!(
            reduce(&mut nav_model, key(KeyCode::Enter, KeyModifiers::NONE)).as_slice(),
            [SessionUiAction::ResolvePermission { allow: false, .. }]
        ));
        assert!(reduce(&mut nav_model, key(KeyCode::Right, KeyModifiers::NONE)).is_empty());
        assert_eq!(nav_model.permission_focus, Some(0));
        assert!(matches!(
            reduce(&mut nav_model, key(KeyCode::Char(' '), KeyModifiers::NONE)).as_slice(),
            [SessionUiAction::ResolvePermission { allow: true, .. }]
        ));
        reduce(
            &mut nav_model,
            SessionUiInput::CommandError("409 conflict".into()),
        );
        assert!(rendered(&nav_model, 120, 30).contains("Command rejected: 409 conflict"));

        // 5. Exact mouse hitboxes across all 3 chips (including `[n] Deny` & bottom border row)
        //    plus body click consumption (never starts transcript text selection) & compact fallback.
        let mut click_model = make_perm_model("req-3", "process");
        reduce(&mut click_model, SessionUiInput::FrameRendered);
        let lay = viewport_layout(
            Rect::new(0, 0, 120, 30),
            visual_state(&click_model),
            &click_model,
        );
        let geo = active_safety_tray_layout(&click_model, visual_state(&click_model), lay)
            .expect("safety tray layout");
        assert_eq!(geo.action_hitboxes.len(), 3);
        // Body click inside SafetyTray consumes event without starting text selection.
        assert!(
            reduce(
                &mut click_model,
                mouse_event(
                    MouseEventKind::Down(MouseButton::Left),
                    geo.rect.x + 3,
                    geo.rect.y + 1,
                    KeyModifiers::NONE,
                ),
            )
            .is_empty()
        );
        assert!(click_model.text_selection.is_none());
        // Click `[y] Allow once` (chip 0), `[a] Full-auto` (chip 1), and `[n] Deny` bottom border row (chip 2, y + 1).
        assert!(matches!(
            reduce(
                &mut click_model,
                mouse_event(
                    MouseEventKind::Down(MouseButton::Left),
                    geo.action_hitboxes[0].x + 2,
                    geo.action_hitboxes[0].y,
                    KeyModifiers::NONE,
                ),
            )
            .as_slice(),
            [SessionUiAction::ResolvePermission { allow: true, .. }]
        ));
        assert_eq!(
            reduce(
                &mut click_model,
                mouse_event(
                    MouseEventKind::Down(MouseButton::Left),
                    geo.action_hitboxes[1].x + 2,
                    geo.action_hitboxes[1].y,
                    KeyModifiers::NONE,
                ),
            )
            .len(),
            2
        );
        assert!(matches!(
            reduce(
                &mut click_model,
                mouse_event(
                    MouseEventKind::Down(MouseButton::Left),
                    geo.action_hitboxes[2].x + 2,
                    geo.action_hitboxes[2].y + 1,
                    KeyModifiers::NONE,
                ),
            )
            .as_slice(),
            [SessionUiAction::ResolvePermission { allow: false, .. }]
        ));

        // Ultra-compact (< 4 available rows above Composer) layout computes 1-row action hitboxes.
        let mut tiny_model = make_perm_model("req-4", "process");
        tiny_model.size = (60, 8);
        let tiny_lay = viewport_layout(
            Rect::new(0, 0, 60, 8),
            visual_state(&tiny_model),
            &tiny_model,
        );
        let tiny_geo = active_safety_tray_layout(&tiny_model, visual_state(&tiny_model), tiny_lay)
            .expect("compact safety tray layout");
        assert!(!tiny_geo.action_hitboxes.is_empty());
        let _ = rendered(&tiny_model, 60, 8);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn interrupted_session_submits_follow_up_and_failed_session_surfaces_whisper_notice() {
        let startup = test_startup();

        let mut interrupted = snapshot(SessionLifecycle::Interrupted);
        interrupted.active_turn_id = None;
        interrupted.pending = None;
        let session_id = interrupted.session_id;
        let expected_rev = interrupted.session_revision;

        let mut model = SessionUiModel::with_startup(startup.clone());
        reduce(
            &mut model,
            SessionUiInput::SessionOpened(Box::new(interrupted)),
        );
        assert!(
            composer_meta_for_width(&model, visual_state(&model), 120)
                .1
                .contains("Enter send")
        );

        // Model picker selection works on an idle Interrupted session.
        open_model_picker(&mut model);
        let switch_acts = reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            switch_acts.as_slice(),
            [SessionUiAction::SwitchModel {
                session_id: sid,
                model: target,
                ..
            }] if *sid == session_id && target == "runtime-model"
        ));
        model.pending_model_switch = None;

        // Pressing Enter submits FollowUp directly on the idle Interrupted session.
        model.composer = "现在你在做什么".into();
        let follow_acts = reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            follow_acts,
            vec![SessionUiAction::FollowUp {
                submission_id: 1,
                session_id,
                expected_session_revision: expected_rev,
                expected_permission_mode: Some(latte_core::PermissionMode::Ask),
                uncertain_queue_id: None,
                prompt: "现在你在做什么".into(),
            }]
        );
        assert!(model.composer.is_empty());

        // User-cancelled waiting turn (`SessionLifecycle::Failed` + `FailureCode::Cancelled`) also accepts FollowUp.
        let cancel_tid = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let mut cancelled = snapshot(SessionLifecycle::Failed);
        cancelled.active_turn_id = None;
        cancelled.pending = None;
        cancelled.latest_turn_id = Some(cancel_tid);
        cancelled.turns.push(SessionTurnSummary {
            turn_id: cancel_tid,
            parent_turn_id: None,
            turn_ordinal: 1,
            status: SessionTurnStatus::Failed,
            turn_revision: 2,
            completed_at_ms: Some(10),
            failure_code: Some(FailureCode::Cancelled),
        });
        let mut cancel_model = SessionUiModel::with_startup(startup.clone());
        reduce(
            &mut cancel_model,
            SessionUiInput::SessionOpened(Box::new(cancelled)),
        );
        assert!(
            composer_meta_for_width(&cancel_model, visual_state(&cancel_model), 120)
                .1
                .contains("Enter send")
        );
        cancel_model.composer = "continue after cancel".into();
        assert!(matches!(
            reduce(&mut cancel_model, key(KeyCode::Enter, KeyModifiers::NONE)).as_slice(),
            [SessionUiAction::FollowUp { prompt, .. }] if prompt == "continue after cancel"
        ));

        // Unrecoverable terminal Failed session preserves draft, sets status + visible notice, and omits `Enter send`.
        let mut failed = snapshot(SessionLifecycle::Failed);
        failed.active_turn_id = None;
        failed.pending = None;
        let mut failed_model = SessionUiModel::with_startup(startup);
        reduce(
            &mut failed_model,
            SessionUiInput::SessionOpened(Box::new(failed)),
        );
        assert!(
            !composer_meta_for_width(&failed_model, visual_state(&failed_model), 120)
                .1
                .contains("Enter send")
        );
        assert!(
            composer_meta_for_width(&failed_model, visual_state(&failed_model), 80)
                .1
                .contains("/new")
        );
        failed_model.composer = "cannot submit".into();
        assert!(reduce(&mut failed_model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert_eq!(failed_model.composer, "cannot submit");
        assert!(failed_model.status.contains("no runnable child"));
        assert!(
            failed_model
                .command_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("terminal failure"))
        );

        open_model_picker(&mut failed_model);
        assert!(reduce(&mut failed_model, key(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
        assert!(
            failed_model
                .command_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("failed session"))
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn whisper_bar_token_clicks_and_overlay_ime_paste_stay_strictly_scoped() {
        let mouse_event = |kind, column, row, modifiers| {
            SessionUiInput::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers,
            })
        };
        let mut model = SessionUiModel::with_startup(test_startup());
        model.size = (140, 32);

        // 1. In Permission state, clicking WhisperBar ("Enter does nothing") must NOT fire Ctrl+P or Shift+Tab.
        let mut perm = snapshot(SessionLifecycle::WaitingPermission);
        perm.pending = Some(SessionPendingRequest::Permission {
            request_id: "req-w".into(),
            turn_id: TurnId::from_uuid(SystemIdSource::default().next_uuid_v7()),
            description: "Run shell".into(),
            expected_turn_revision: 1,
        });
        reduce(&mut model, SessionUiInput::SessionOpened(Box::new(perm)));
        reduce(&mut model, SessionUiInput::FrameRendered);
        let lay_perm = viewport_layout(Rect::new(0, 0, 140, 32), visual_state(&model), &model);
        let cbox_perm = composer_box_rect(lay_perm);
        for col in [cbox_perm.right() - 4, cbox_perm.right() - 20] {
            assert!(
                reduce(
                    &mut model,
                    mouse_event(
                        MouseEventKind::Down(MouseButton::Left),
                        col,
                        cbox_perm.bottom(),
                        KeyModifiers::NONE,
                    ),
                )
                .is_empty()
            );
        }
        assert!(!model.command_palette);
        assert_eq!(model.permission_mode, latte_core::PermissionMode::Ask);

        // 2. Ready session: clicking `^P commands` opens palette; IME paste filters palette without touching composer.
        let ready = snapshot(SessionLifecycle::Ready);
        reduce(&mut model, SessionUiInput::SessionOpened(Box::new(ready)));
        let lay_ready = viewport_layout(Rect::new(0, 0, 140, 32), visual_state(&model), &model);
        let cbox_ready = composer_box_rect(lay_ready);
        let _ = reduce(
            &mut model,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                cbox_ready.right() - 3,
                cbox_ready.bottom(),
                KeyModifiers::NONE,
            ),
        );
        assert!(model.command_palette);
        let _ = reduce(&mut model, SessionUiInput::Paste("quit\n".into()));
        assert_eq!(model.command_query, "quit");
        assert!(model.composer.is_empty());
        model.command_palette = false;
        model.command_query.clear();

        // 3. ModelPicker, SessionPicker, and Help route/ignore paste without leaking into composer.
        open_model_picker(&mut model);
        let _ = reduce(&mut model, SessionUiInput::Paste("fast".into()));
        assert_eq!(model.model_picker.as_ref().unwrap().query, "fast");
        assert!(model.composer.is_empty());
        model.model_picker = None;

        model.session_picker = true;
        let _ = reduce(&mut model, SessionUiInput::Paste("配置".into()));
        assert!(model.session_filter_active);
        assert_eq!(model.session_query, "配置");
        assert!(model.composer.is_empty());
        model.session_picker = false;

        model.help = true;
        let _ = reduce(&mut model, SessionUiInput::Paste("ignored".into()));
        assert!(model.composer.is_empty());
        model.help = false;

        // 4. Terminal Failed session: clicking `^S sessions` on WhisperBar dispatches ShowSessions.
        let mut failed = snapshot(SessionLifecycle::Failed);
        failed.active_turn_id = None;
        reduce(&mut model, SessionUiInput::SessionOpened(Box::new(failed)));
        let (_, right_failed) =
            composer_meta_for_width(&model, visual_state(&model), lay_ready.center.width);
        let s_offset = right_failed.find("^S sessions").unwrap();
        let right_w = u16::try_from(display_width(&right_failed)).unwrap();
        let prefix_w = u16::try_from(display_width(&right_failed[..s_offset])).unwrap();
        let s_col = cbox_ready.right() - right_w + prefix_w + 2;
        assert_eq!(
            reduce(
                &mut model,
                mouse_event(
                    MouseEventKind::Down(MouseButton::Left),
                    s_col,
                    cbox_ready.bottom(),
                    KeyModifiers::NONE,
                ),
            ),
            vec![SessionUiAction::ShowSessions { query: None }]
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn thinking_blocks_and_bidirectional_tool_click_expand_collapse_cover_all_paths() {
        let click_row = |model: &mut SessionUiModel, col: u16, row: u16| {
            let _ = reduce(
                model,
                SessionUiInput::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: col,
                    row,
                    modifiers: KeyModifiers::NONE,
                }),
            );
            let _ = reduce(
                model,
                SessionUiInput::Mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: col,
                    row,
                    modifiers: KeyModifiers::NONE,
                }),
            );
        };

        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());

        // 1. Live streaming `ThinkingDelta`: coalesces >8 lines, sets working status to `Thinking…`,
        //    supports click collapse (`show`) and re-expand (`hide`), then yields to `Generating response…`.
        let mut live_session = snapshot(SessionLifecycle::Running);
        live_session.active_turn_id = Some(turn_id);
        live_session.latest_turn_id = Some(turn_id);
        live_session.turns.push(SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            turn_revision: 1,
            status: SessionTurnStatus::Running,
            failure_code: None,
            completed_at_ms: None,
        });
        live_session.transcript.entries.push(transcript_entry(
            &ids,
            1,
            Some(turn_id),
            TranscriptKind::User,
            "你看看当前的电脑磁盘使用量",
            None,
        ));
        let mut live_model = SessionUiModel {
            sessions: vec![live_session],
            size: (120, 34),
            ..Default::default()
        };
        for idx in 1..=10 {
            let _ = reduce(
                &mut live_model,
                SessionUiInput::Progress(SessionTransientProgress::ThinkingDelta {
                    turn_id,
                    text: format!("Reasoning line {idx}: check mounted volumes\n"),
                }),
            );
        }
        assert_eq!(
            progress_text(&live_model.progress[0]),
            format!(
                "… thinking: {}",
                (1..=10)
                    .map(|idx| format!("Reasoning line {idx}: check mounted volumes\n"))
                    .collect::<Vec<_>>()
                    .concat()
            )
        );
        let live_buf = rendered_buffer(&live_model, 120, 34);
        let live_text = rendered(&live_model, 120, 34);
        assert!(live_text.contains("▾ Thinking…"), "{live_text}");
        assert!(live_text.contains("… (2 earlier lines)"), "{live_text}");
        assert!(
            live_text.contains("Reasoning line 10: check mounted volumes"),
            "{live_text}"
        );
        assert!(live_text.contains("••• Thinking…"), "{live_text}");

        // Click `▾ Thinking…` to tuck live reasoning away, then click again to re-open.
        let (live_x, live_y) = find_text_row(&live_buf, "▾ Thinking…").expect("live thinking row");
        click_row(&mut live_model, live_x + 2, live_y);
        let collapsed_live = rendered(&live_model, 120, 34);
        assert!(
            collapsed_live.contains("▸ Thinking… · Reasoning line 10")
                && !collapsed_live.contains("… (2 earlier lines)"),
            "{collapsed_live}"
        );
        let collapsed_live_buf = rendered_buffer(&live_model, 120, 34);
        let (reopen_x, reopen_y) =
            find_text_row(&collapsed_live_buf, "▸ Thinking…").expect("collapsed live thinking");
        click_row(&mut live_model, reopen_x + 2, reopen_y);
        assert!(rendered(&live_model, 120, 34).contains("▾ Thinking…"));

        // Streaming `AssistantDelta` transitions working status from `Thinking…` to `Generating response…`.
        let _ = reduce(
            &mut live_model,
            SessionUiInput::Progress(SessionTransientProgress::AssistantDelta {
                turn_id,
                text: "磁盘报告如下：".into(),
            }),
        );
        assert!(rendered(&live_model, 120, 34).contains("Generating response…"));

        // 2. Durable single-tool turn (`df -h` screenshot reproduction) + durable thinking blocks
        //    (`reasoning_content`, `thinking_blocks`, and `redacted_thinking`).
        let long_reasoning = (1..=26)
            .map(|n| format!("Step {n}: inspect mounted APFS volumes"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut durable = snapshot(SessionLifecycle::Ready);
        durable.latest_turn_id = Some(turn_id);
        durable.turns.push(SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            turn_revision: 4,
            status: SessionTurnStatus::Completed,
            failure_code: None,
            completed_at_ms: Some(100),
        });
        durable.transcript.entries = vec![
            transcript_entry(
                &ids,
                1,
                Some(turn_id),
                TranscriptKind::User,
                "你看看当前的电脑磁盘使用量",
                None,
            ),
            // Intermediate tool-calling assistant entry with empty `.text` and `reasoning_content`!
            transcript_entry(
                &ids,
                2,
                Some(turn_id),
                TranscriptKind::Assistant,
                "",
                Some(serde_json::json!({
                    "reasoning_content": long_reasoning
                })),
            ),
            transcript_entry(
                &ids,
                3,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "Run shell command: df -h (cwd: .)",
                Some(serde_json::json!({
                    "descriptor": {
                        "tool_call_id": "call-df",
                        "name": "process",
                        "input": { "shell": "df -h" }
                    }
                })),
            ),
            transcript_entry(
                &ids,
                4,
                Some(turn_id),
                TranscriptKind::ToolResult,
                r#"{"exit_code":0,"stdout":"Filesystem Size Used Avail\n/dev/disk3s3s1 460Gi 17Gi 129Gi"}"#,
                Some(serde_json::json!({
                    "tool_call_id": "call-df",
                    "name": "process"
                })),
            ),
            // Anthropic `thinking_blocks` + `redacted_thinking` coverage.
            transcript_entry(
                &ids,
                5,
                Some(turn_id),
                TranscriptKind::Assistant,
                "",
                Some(serde_json::json!({
                    "thinking_blocks": [
                        { "type": "redacted_thinking", "data": "enc" }
                    ]
                })),
            ),
            // Final assistant entry paired with `Completion` (Completion deduplicates prose but keeps Thinking!).
            transcript_entry(
                &ids,
                6,
                Some(turn_id),
                TranscriptKind::Assistant,
                "Disk summary: 460Gi total, 129Gi free.",
                Some(serde_json::json!({
                    "thinking_blocks": [
                        { "type": "thinking", "thinking": "Summarize df -h output for the user." }
                    ]
                })),
            ),
            transcript_entry(
                &ids,
                7,
                Some(turn_id),
                TranscriptKind::Completion,
                "Disk summary: 460Gi total, 129Gi free.",
                Some(serde_json::json!({
                    "reasoning_content": "Summarize df -h output for the user."
                })),
            ),
        ];

        let mut model = SessionUiModel {
            size: (120, 38),
            ..Default::default()
        };
        let _ = reduce(&mut model, SessionUiInput::Snapshot(vec![durable]));
        let initial = rendered(&model, 120, 38);
        assert!(
            initial.contains("▸ Thought · Step 1: inspect mounted APFS volumes…"),
            "{initial}"
        );
        assert!(
            initial.contains("▸ Thought · [Redacted reasoning]"),
            "{initial}"
        );
        assert!(
            initial.contains("▸ Thought · Summarize df -h output for the user."),
            "{initial}"
        );
        assert!(
            initial.contains("Bash df -h") && initial.contains("^O details"),
            "{initial}"
        );
        assert!(!initial.contains("Shell: df -h"), "{initial}");

        // Click 1 on single `df -h` tool row -> expands (`Shell: df -h` + `^O hide` visible).
        let buf0 = rendered_buffer(&model, 120, 38);
        let (tool_x, tool_y) = find_text_row(&buf0, "Bash df -h").expect("collapsed df -h row");
        click_row(&mut model, tool_x + 2, tool_y);
        let expanded_tool = rendered(&model, 120, 38);
        assert!(
            expanded_tool.contains("process Run shell command: df -h (cwd: .)")
                && expanded_tool.contains("Shell: df -h")
                && expanded_tool.contains("^O hide"),
            "single tool row did not expand on click:\n{expanded_tool}"
        );

        // Click 2 on expanded `process Run shell command: df -h` header -> collapses RIGHT BACK!
        let buf1 = rendered_buffer(&model, 120, 38);
        let (exp_tool_x, exp_tool_y) =
            find_text_row(&buf1, "process Run shell command: df -h").expect("expanded df -h row");
        click_row(&mut model, exp_tool_x + 2, exp_tool_y);
        let recollapsed_tool = rendered(&model, 120, 38);
        assert!(
            recollapsed_tool.contains("Bash df -h")
                && recollapsed_tool.contains("^O details")
                && !recollapsed_tool.contains("Shell: df -h"),
            "expanded single tool row failed to collapse on second click:\n{recollapsed_tool}"
        );

        // Click 1 on `▸ Thought · Step 1` -> expands >16-line reasoning with `… (10 more lines)`,
        // then Click 2 on `▾ Thought` -> collapses RIGHT BACK!
        let buf2 = rendered_buffer(&model, 120, 38);
        let (th_x, th_y) =
            find_text_row(&buf2, "▸ Thought · Step 1").expect("collapsed thought row");
        click_row(&mut model, th_x + 2, th_y);
        let expanded_thought = rendered(&model, 120, 38);
        assert!(
            expanded_thought.contains("▾ Thought")
                && expanded_thought.contains("Step 16: inspect mounted APFS volumes")
                && expanded_thought.contains("… (10 more lines)"),
            "{expanded_thought}"
        );
        let buf3 = rendered_buffer(&model, 120, 38);
        let (th_open_x, th_open_y) =
            find_text_row(&buf3, "▾ Thought").expect("expanded thought header");
        click_row(&mut model, th_open_x + 2, th_open_y);
        let recollapsed_thought = rendered(&model, 120, 38);
        assert!(
            recollapsed_thought.contains("▸ Thought · Step 1")
                && !recollapsed_thought.contains("Step 16: inspect mounted APFS volumes"),
            "{recollapsed_thought}"
        );

        // Ctrl+O globally expands both tools and thoughts; clicking an expanded tool header collapses tools back!
        let _ = reduce(
            &mut model,
            SessionUiInput::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
        );
        assert!(model.tools_expanded);
        let all_open_buf = rendered_buffer(&model, 120, 38);
        let (all_tool_x, all_tool_y) =
            find_text_row(&all_open_buf, "process Run shell command: df -h")
                .expect("globally expanded tool header");
        click_row(&mut model, all_tool_x + 2, all_tool_y);
        assert!(!model.tools_expanded);
        assert!(!rendered(&model, 120, 38).contains("Shell: df -h"));

        // Terminated (`Failed`) turn with an unmatched `"started"` system marker must NOT stay stuck
        // in `ActivityState::Running` (`>_ process`), folding cleanly to `Recorded` (`·`).
        let failed_turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut failed_sess = snapshot(SessionLifecycle::Failed);
        failed_sess.active_turn_id = None;
        failed_sess.latest_turn_id = Some(failed_turn_id);
        failed_sess.turns.push(SessionTurnSummary {
            turn_id: failed_turn_id,
            parent_turn_id: None,
            turn_ordinal: 2,
            turn_revision: 3,
            status: SessionTurnStatus::Failed,
            failure_code: Some(FailureCode::RuntimeFailed),
            completed_at_ms: Some(200),
        });
        failed_sess.transcript.entries = vec![
            transcript_entry(
                &ids,
                1,
                Some(failed_turn_id),
                TranscriptKind::ToolCall,
                "Run shell command: du -sh ~ (cwd: .)",
                Some(serde_json::json!({
                    "descriptor": {
                        "effect_id": "eff-du",
                        "tool_call_id": "call-du",
                        "name": "process",
                        "input": { "shell": "du -sh ~" }
                    }
                })),
            ),
            transcript_entry(
                &ids,
                2,
                Some(failed_turn_id),
                TranscriptKind::System,
                "started",
                Some(serde_json::json!({ "status": "started", "effect_id": "eff-du" })),
            ),
        ];
        let projected_failed = project_transcript(&failed_sess);
        assert!(matches!(
            &projected_failed[0].items[0],
            PresentationItem::Action {
                state: ActivityState::Recorded,
                ..
            }
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn upward_transcript_pagination_and_reconciled_session_continuation_cover_all_ui_paths() {
        use latte_core::TranscriptPage;
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut sess = snapshot(SessionLifecycle::Ready);
        let sid = sess.session_id;
        sess.latest_turn_id = Some(turn_id);
        sess.turns = vec![SessionTurnSummary {
            turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            turn_revision: 4,
            status: SessionTurnStatus::Completed,
            failure_code: None,
            completed_at_ms: Some(100),
        }];
        // Populate tail sequences 11..=35 with `has_more = true`.
        sess.transcript = TranscriptPage {
            entries: (11_u64..=35_u64)
                .map(|seq| {
                    transcript_entry(
                        &ids,
                        seq,
                        Some(turn_id),
                        if seq % 2 == 1 {
                            TranscriptKind::User
                        } else {
                            TranscriptKind::Assistant
                        },
                        &format!("card-{seq}"),
                        None,
                    )
                })
                .collect(),
            next_after: Some(35),
            has_more: true,
        };

        let mut model = SessionUiModel {
            size: (120, 20),
            ..SessionUiModel::default()
        };
        let _ = reduce(&mut model, SessionUiInput::SessionOpened(Box::new(sess)));

        // Scroll to the top via `Home` in Navigation focus -> emits `LoadOlderTranscript`!
        model.focus = SessionFocus::Navigation;
        let _ = rendered(&model, 120, 20);
        let home_actions = reduce(&mut model, key(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(
            home_actions,
            vec![SessionUiAction::LoadOlderTranscript {
                session_id: sid,
                before_sequence: 11,
            }]
        );
        assert_eq!(model.loading_older_transcript, Some((sid, 11)));
        model.focus = SessionFocus::Composer;

        // Duplicate `PageUp` or banner click while loading is deduplicated (no duplicate HTTP storm).
        assert!(reduce(&mut model, key(KeyCode::PageUp, KeyModifiers::NONE)).is_empty());

        // Error clears loading flag and surfaces feedback without corrupting existing entries.
        let _ = reduce(
            &mut model,
            SessionUiInput::OlderTranscriptError {
                session_id: sid,
                before_sequence: 11,
                error: "temporary network error".into(),
            },
        );
        assert!(model.loading_older_transcript.is_none());

        // Clicking the `[↑ earlier transcript cards are omitted — click or scroll up to load]` banner triggers load!
        let buf = rendered_buffer(&model, 120, 20);
        let (bx, by) = find_text_row(&buf, "earlier transcript cards are omitted")
            .expect("omitted banner at top of transcript");
        let _ = reduce(
            &mut model,
            SessionUiInput::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: bx + 2,
                row: by,
                modifiers: KeyModifiers::NONE,
            }),
        );
        let click_actions = reduce(
            &mut model,
            SessionUiInput::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: bx + 2,
                row: by,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert_eq!(
            click_actions,
            vec![SessionUiAction::LoadOlderTranscript {
                session_id: sid,
                before_sequence: 11,
            }]
        );

        // Deliver page 6..=10 (plus duplicate 11 to test dedup) with `has_more = true`.
        let _ = reduce(
            &mut model,
            SessionUiInput::OlderTranscriptLoaded {
                session_id: sid,
                before_sequence: 11,
                page: Box::new(TranscriptPage {
                    entries: (6_u64..=11_u64)
                        .map(|seq| {
                            transcript_entry(
                                &ids,
                                seq,
                                Some(turn_id),
                                TranscriptKind::Assistant,
                                &format!("card-{seq}"),
                                None,
                            )
                        })
                        .collect(),
                    next_after: Some(11),
                    has_more: true,
                }),
            },
        );
        assert!(model.loading_older_transcript.is_none());
        assert_eq!(
            model.sessions[0]
                .transcript
                .entries
                .first()
                .unwrap()
                .sequence,
            6
        );
        assert!(model.sessions[0].transcript.has_more);

        // Live tail refresh (`SessionUiInput::Snapshot` carrying only tail 12..=36) MUST preserve prepended 6..=11!
        let mut refreshed_tail = model.sessions[0].clone();
        refreshed_tail.session_revision += 1;
        refreshed_tail.sequence = 36;
        refreshed_tail.transcript = TranscriptPage {
            entries: (12_u64..=36_u64)
                .map(|seq| {
                    transcript_entry(
                        &ids,
                        seq,
                        Some(turn_id),
                        TranscriptKind::Assistant,
                        &format!("card-{seq}"),
                        None,
                    )
                })
                .collect(),
            next_after: Some(36),
            has_more: true,
        };
        let _ = reduce(&mut model, SessionUiInput::Snapshot(vec![refreshed_tail]));
        assert_eq!(
            model.sessions[0]
                .transcript
                .entries
                .first()
                .unwrap()
                .sequence,
            6,
            "live snapshot refresh must preserve already-loaded older transcript cards"
        );
        assert_eq!(
            model.sessions[0]
                .transcript
                .entries
                .last()
                .unwrap()
                .sequence,
            36
        );
        assert!(model.sessions[0].transcript.has_more);

        // Mouse wheel `ScrollUp` at the top triggers the final page 1..=5 (`has_more = false`).
        model.scroll = u16::MAX;
        let _ = rendered(&model, 120, 20);
        let wheel_actions = reduce(
            &mut model,
            SessionUiInput::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert_eq!(
            wheel_actions,
            vec![SessionUiAction::LoadOlderTranscript {
                session_id: sid,
                before_sequence: 6,
            }]
        );
        let _ = reduce(
            &mut model,
            SessionUiInput::OlderTranscriptLoaded {
                session_id: sid,
                before_sequence: 6,
                page: Box::new(TranscriptPage {
                    entries: (1_u64..=5_u64)
                        .map(|seq| {
                            transcript_entry(
                                &ids,
                                seq,
                                Some(turn_id),
                                TranscriptKind::User,
                                &format!("card-{seq}"),
                                None,
                            )
                        })
                        .collect(),
                    next_after: Some(5),
                    has_more: false,
                }),
            },
        );
        assert!(!model.sessions[0].transcript.has_more);
        assert_eq!(
            model.sessions[0]
                .transcript
                .entries
                .first()
                .unwrap()
                .sequence,
            1
        );

        // Reconciled `Failed` session renders `Reconciled` in WhisperBar and unlocks follow-up submission!
        let rec_turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut rec_sess = snapshot(SessionLifecycle::Failed);
        let rec_sid = rec_sess.session_id;
        let rec_rev = rec_sess.session_revision;
        rec_sess.active_turn_id = None;
        rec_sess.latest_turn_id = Some(rec_turn_id);
        rec_sess.turns = vec![SessionTurnSummary {
            turn_id: rec_turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            turn_revision: 3,
            status: SessionTurnStatus::Failed,
            failure_code: Some(FailureCode::RuntimeFailed),
            completed_at_ms: Some(200),
        }];
        rec_sess.transcript = TranscriptPage {
            entries: vec![transcript_entry(
                &ids,
                1,
                Some(rec_turn_id),
                TranscriptKind::Failure,
                "unknown effect acknowledged failed; turn aborted",
                None,
            )],
            next_after: Some(1),
            has_more: false,
        };
        let _ = reduce(
            &mut model,
            SessionUiInput::SessionOpened(Box::new(rec_sess)),
        );
        let rec_screen = rendered(&model, 120, 24);
        assert!(
            rec_screen.contains("Reconciled"),
            "WhisperBar should display Reconciled state:\n{rec_screen}"
        );
        assert!(
            !rec_screen.contains("Session ended with a terminal failure"),
            "reconciled session must not show bricked terminal failure lock:\n{rec_screen}"
        );
        let _ = reduce(&mut model, SessionUiInput::Paste("发生了什么错误？".into()));
        let submit_actions = reduce(&mut model, key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            submit_actions.iter().any(|action| matches!(
                action,
                SessionUiAction::FollowUp {
                    session_id,
                    expected_session_revision,
                    prompt,
                    ..
                } if *session_id == rec_sid && *expected_session_revision == rec_rev && prompt == "发生了什么错误？"
            )),
            "expected FollowUp action on reconciled session, got {submit_actions:?}"
        );

        // Calibrated high-token-density ContextUsage reflects token fill % in header (`Context 84% ~5898/7000 tokens`).
        let mut calibrated_usage = usage(5_898, 28_000, 0, false);
        calibrated_usage.estimated_used_tokens = 5_898;
        calibrated_usage.estimated_budget_tokens = 7_000;
        let _ = reduce(
            &mut model,
            SessionUiInput::ContextUsage {
                session_id: rec_sid,
                usage: Box::new(calibrated_usage),
            },
        );
        let calibrated_header = rendered(&model, 120, 24);
        assert!(
            calibrated_header.contains("Context 84%"),
            "calibrated token fill should render 84% instead of 21%:\n{calibrated_header}"
        );

        // Pre-compaction older history (`has_more == false`, `CompactSummary` starting at seq > 1)
        // remains upward-paginatable until sequence 1 is reached!
        let mut comp_sess = snapshot(SessionLifecycle::Ready);
        let comp_sid = comp_sess.session_id;
        let comp_turn = TurnId::from_uuid(ids.next_uuid_v7());
        comp_sess.transcript = TranscriptPage {
            entries: vec![transcript_entry(
                &ids,
                10,
                Some(comp_turn),
                TranscriptKind::CompactSummary,
                "Compacted summary",
                None,
            )],
            next_after: Some(10),
            has_more: false,
        };
        let _ = reduce(
            &mut model,
            SessionUiInput::SessionOpened(Box::new(comp_sess)),
        );
        assert!(rendered(&model, 120, 24).contains("earlier transcript cards are omitted"));
        let comp_page_up = reduce(&mut model, key(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(
            comp_page_up,
            vec![SessionUiAction::LoadOlderTranscript {
                session_id: comp_sid,
                before_sequence: 10,
            }]
        );
        let _ = reduce(
            &mut model,
            SessionUiInput::OlderTranscriptLoaded {
                session_id: comp_sid,
                before_sequence: 10,
                page: Box::new(TranscriptPage {
                    entries: vec![transcript_entry(
                        &ids,
                        1,
                        Some(comp_turn),
                        TranscriptKind::User,
                        "pre-compaction anchor",
                        None,
                    )],
                    next_after: Some(1),
                    has_more: false,
                }),
            },
        );
        let after_comp_page = rendered(&model, 120, 24);
        assert!(after_comp_page.contains("pre-compaction anchor"));
        assert!(!after_comp_page.contains("earlier transcript cards are omitted"));

        // 3. Disjoint reconnect gap (`prev` has seq 1..=12, incoming bounded tail starts at seq 50
        //    with `has_more = true`) MUST NOT stitch non-adjacent history or hide the gap!
        let mut disjoint_tail = snapshot(SessionLifecycle::Ready);
        disjoint_tail.session_id = comp_sid;
        disjoint_tail.transcript = TranscriptPage {
            entries: vec![transcript_entry(
                &ids,
                50,
                Some(comp_turn),
                TranscriptKind::Assistant,
                "post-reconnect tail card 50",
                None,
            )],
            next_after: Some(50),
            has_more: true,
        };
        let _ = reduce(&mut model, SessionUiInput::Snapshot(vec![disjoint_tail]));
        let after_disjoint = rendered(&model, 120, 24);
        assert!(after_disjoint.contains("post-reconnect tail card 50"));
        assert!(
            !after_disjoint.contains("pre-compaction anchor"),
            "disjoint older prefix must not be stitched across a sequence gap"
        );
        assert!(
            after_disjoint.contains("earlier transcript cards are omitted"),
            "disjoint reconnect tail must preserve has_more omission banner"
        );

        // 4. `write_file` overwrite synthetic diff + non-conflicting scroll/pan keys (`PgUp/PgDn` + `Alt+Arrow`).
        let mut ow_snap = snapshot(SessionLifecycle::WaitingPermission);
        let ow_turn = TurnId::from_uuid(ids.next_uuid_v7());
        ow_snap.active_turn_id = Some(ow_turn);
        ow_snap.pending = Some(SessionPendingRequest::Permission {
            turn_id: ow_turn,
            request_id: "eff-ow-write".into(),
            description: "Overwrite app.rs".into(),
            expected_turn_revision: 3,
        });
        ow_snap.transcript = TranscriptPage {
            entries: vec![
                transcript_entry(
                    &ids,
                    1,
                    Some(ow_turn),
                    TranscriptKind::ToolCall,
                    "Read app.rs",
                    Some(serde_json::json!({
                        "descriptor": {
                            "effect_id": "eff-ow-read",
                            "tool_call_id": "tc-r1",
                            "name": "read_file",
                            "input": { "path": "src/app.rs" }
                        }
                    })),
                ),
                transcript_entry(
                    &ids,
                    2,
                    Some(ow_turn),
                    TranscriptKind::ToolResult,
                    "ok",
                    Some(serde_json::json!({
                        "effect_id": "eff-ow-read",
                        "tool_call_id": "tc-r1",
                        "name": "read_file",
                        "output": {
                            "content": "fn header() {}\nlet old_val = 1;\nfn footer() {}\n",
                            "start_line": 1,
                            "has_more": false
                        }
                    })),
                ),
                transcript_entry(
                    &ids,
                    3,
                    Some(ow_turn),
                    TranscriptKind::ToolCall,
                    "Edit app.rs",
                    Some(serde_json::json!({
                        "descriptor": {
                            "effect_id": "eff-ow-edit",
                            "tool_call_id": "tc-e1",
                            "name": "edit_file",
                            "input": {
                                "path": "src/app.rs",
                                "before": "let old_val = 1;",
                                "after": "let mid_val = 2;"
                            }
                        }
                    })),
                ),
                transcript_entry(
                    &ids,
                    4,
                    Some(ow_turn),
                    TranscriptKind::ToolResult,
                    "ok",
                    Some(serde_json::json!({
                        "effect_id": "eff-ow-edit",
                        "tool_call_id": "tc-e1",
                        "name": "edit_file",
                        "output": { "size": 45 }
                    })),
                ),
                transcript_entry(
                    &ids,
                    5,
                    Some(ow_turn),
                    TranscriptKind::ToolCall,
                    "Overwrite app.rs",
                    Some(serde_json::json!({
                        "descriptor": {
                            "effect_id": "eff-ow-write",
                            "tool_call_id": "tc-w1",
                            "name": "write_file",
                            "input": {
                                "path": "src/app.rs",
                                "content": "fn header() {}\nlet final_val = 3;\nfn footer() {}\n",
                                "create_intent": false
                            }
                        }
                    })),
                ),
            ],
            next_after: Some(5),
            has_more: false,
        };
        let mut ow_model = SessionUiModel::default();
        let _ = reduce(&mut ow_model, SessionUiInput::Snapshot(vec![ow_snap]));
        reduce(&mut ow_model, SessionUiInput::FrameRendered);
        let ow_diff =
            pending_permission_synthetic_diff(&ow_model).expect("overwrite synthetic diff");
        assert_eq!(ow_diff.status, Some(ViewerGitStatus::Modified));
        assert_eq!(ow_diff.deleted, 1);
        assert_eq!(ow_diff.added, 1);
        assert!(ow_diff.lines.iter().any(|l| l.text == "-let mid_val = 2;"));
        assert!(
            ow_diff
                .lines
                .iter()
                .any(|l| l.text == "+let final_val = 3;")
        );

        // `Alt+Down`, `PageDown`, `Alt+Up`, `PageUp`, `Alt+Right`, `Alt+Left` scroll/pan without touching `permission_focus`.
        assert_eq!(ow_model.permission_focus, None);
        reduce(&mut ow_model, key(KeyCode::Down, KeyModifiers::ALT));
        assert!(ow_model.viewer_v_scroll > 0);
        assert_eq!(ow_model.permission_focus, None);
        reduce(&mut ow_model, key(KeyCode::Up, KeyModifiers::ALT));
        reduce(&mut ow_model, key(KeyCode::PageDown, KeyModifiers::NONE));
        reduce(&mut ow_model, key(KeyCode::PageUp, KeyModifiers::NONE));
        reduce(&mut ow_model, key(KeyCode::Right, KeyModifiers::ALT));
        assert_eq!(ow_model.viewer_h_scroll, 6);
        reduce(&mut ow_model, key(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(ow_model.viewer_h_scroll, 0);
        assert_eq!(ow_model.permission_focus, None);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn overwrite_approval_preview_rejects_truncated_previews_reused_call_ids_and_newline_mutations()
    {
        use latte_core::TranscriptPage;
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());

        // 1. Cold-start FrameRendered before viewer initialization defers ViewerLoadPreview
        //    until Snapshot arrives, then dispatches ViewerLoadPreview exactly once.
        let mut trunc_snap = snapshot(SessionLifecycle::WaitingPermission);
        trunc_snap.active_turn_id = Some(turn_id);
        trunc_snap.latest_turn_id = Some(turn_id);
        trunc_snap.pending = Some(SessionPendingRequest::Permission {
            request_id: "eff-trunc-write".into(),
            turn_id,
            expected_turn_revision: 2,
            description: "Write big.txt".into(),
        });
        trunc_snap.transcript = TranscriptPage {
            entries: vec![transcript_entry(
                &ids,
                1,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "Write big.txt",
                Some(serde_json::json!({
                    "descriptor": {
                        "effect_id": "eff-trunc-write",
                        "tool_call_id": "tc-trunc",
                        "name": "write_file",
                        "input": {
                            "path": "big.txt",
                            "content": "line1\nline2\n",
                            "create_intent": false
                        }
                    }
                })),
            )],
            next_after: Some(1),
            has_more: false,
        };
        let mut trunc_model = SessionUiModel::default();
        let _ = reduce(&mut trunc_model, SessionUiInput::Snapshot(vec![trunc_snap]));
        assert!(
            reduce(&mut trunc_model, SessionUiInput::FrameRendered).is_empty(),
            "must wait until viewer is initialized before requesting preview"
        );
        let snap_req = trunc_model.viewer.begin_refresh();
        let actions = reduce(
            &mut trunc_model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::Snapshot {
                request_id: snap_req,
                tree: Vec::new(),
                tree_truncated: false,
                is_git_repo: false,
                branch: None,
                git_changes: Vec::new(),
                git_error: None,
            })),
        );
        assert!(
            matches!(
                actions.as_slice(),
                [SessionUiAction::ViewerLoadPreview { path, .. }] if path == "big.txt"
            ),
            "Snapshot arrival must trigger deferred ViewerLoadPreview: {actions:?}"
        );
        assert!(
            reduce(&mut trunc_model, SessionUiInput::FrameRendered).is_empty(),
            "must not re-request ViewerLoadPreview on subsequent frames"
        );

        // Deliver a TRUNCATED preview whose visible prefix matches `content`: must NEVER report identical overwrite!
        let prev_req = match &actions[0] {
            SessionUiAction::ViewerLoadPreview { request_id, .. } => *request_id,
            other => panic!("unexpected action: {other:?}"),
        };
        let _ = reduce(
            &mut trunc_model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::FilePreview {
                request_id: prev_req,
                preview: crate::widgets::ViewerFilePreview {
                    path: "big.txt".into(),
                    lines: vec!["line1".into(), "line2".into()],
                    highlights: Vec::new(),
                    truncated: true,
                    show_line_numbers: true,
                    unsupported_reason: None,
                    raw_text: None,
                    raw_sha256: None,
                },
            })),
        );
        let trunc_diff = pending_permission_synthetic_diff(&trunc_model).expect("trunc diff");
        assert!(
            !trunc_diff
                .lines
                .iter()
                .any(|l| l.text.contains("identical content overwrite")),
            "truncated preview must never be treated as complete old file: {:?}",
            trunc_diff.lines
        );
        assert!(
            trunc_diff
                .lines
                .iter()
                .any(|l| l.text.contains("prior preview truncated")),
            "expected truncated warning banner: {:?}",
            trunc_diff.lines
        );

        // 2. Cross-round reused `tool_call_id` (`"dup"`) WITHOUT `effect_id` on legacy/synthetic entries:
        //    Round 1 reads `notes.txt` ("OLD_A\n"), Round 2 reads `other.txt` ("NEW_B\n") with the SAME `"dup"` id,
        //    Round 3 proposes overwriting `notes.txt` with `"NEW_B\n"`. Must show `-OLD_A` / `+NEW_B`, NOT identical!
        let mut dup_snap = snapshot(SessionLifecycle::WaitingPermission);
        dup_snap.active_turn_id = Some(turn_id);
        dup_snap.latest_turn_id = Some(turn_id);
        dup_snap.pending = Some(SessionPendingRequest::Permission {
            request_id: "eff-dup-write".into(),
            turn_id,
            expected_turn_revision: 3,
            description: "Write notes.txt".into(),
        });
        dup_snap.transcript = TranscriptPage {
            entries: vec![
                transcript_entry(
                    &ids,
                    1,
                    Some(turn_id),
                    TranscriptKind::ToolCall,
                    "Read notes.txt",
                    Some(serde_json::json!({
                        "tool_call_id": "dup",
                        "name": "read_file",
                        "input": { "path": "notes.txt" }
                    })),
                ),
                transcript_entry(
                    &ids,
                    2,
                    Some(turn_id),
                    TranscriptKind::ToolResult,
                    "ok",
                    Some(serde_json::json!({
                        "tool_call_id": "dup",
                        "output": {
                            "content": "OLD_A\n",
                            "start_line": 1,
                            "end_line": 1,
                            "total_lines": 1,
                            "has_more": false
                        }
                    })),
                ),
                transcript_entry(
                    &ids,
                    3,
                    Some(turn_id),
                    TranscriptKind::ToolCall,
                    "Read other.txt",
                    Some(serde_json::json!({
                        "tool_call_id": "dup",
                        "name": "read_file",
                        "input": { "path": "other.txt" }
                    })),
                ),
                transcript_entry(
                    &ids,
                    4,
                    Some(turn_id),
                    TranscriptKind::ToolResult,
                    "ok",
                    Some(serde_json::json!({
                        "tool_call_id": "dup",
                        "output": {
                            "content": "NEW_B\n",
                            "start_line": 1,
                            "end_line": 1,
                            "total_lines": 1,
                            "has_more": false
                        }
                    })),
                ),
                transcript_entry(
                    &ids,
                    5,
                    Some(turn_id),
                    TranscriptKind::ToolCall,
                    "Overwrite notes.txt",
                    Some(serde_json::json!({
                        "descriptor": {
                            "effect_id": "eff-dup-write",
                            "tool_call_id": "dup",
                            "name": "write_file",
                            "input": {
                                "path": "notes.txt",
                                "content": "NEW_B\n",
                                "create_intent": false
                            }
                        }
                    })),
                ),
            ],
            next_after: Some(5),
            has_more: false,
        };
        let mut dup_model = SessionUiModel::default();
        let _ = reduce(&mut dup_model, SessionUiInput::Snapshot(vec![dup_snap]));
        let dup_diff = pending_permission_synthetic_diff(&dup_model).expect("dup diff");
        assert_eq!(dup_diff.deleted, 1);
        assert_eq!(dup_diff.added, 1);
        assert!(dup_diff.lines.iter().any(|l| l.text == "-OLD_A"));
        assert!(dup_diff.lines.iter().any(|l| l.text == "+NEW_B"));

        // 3. A legacy pending card without engine-certified byte metadata and no fresh disk
        //    identity must report UNKNOWN, never claim identical bytes or a line-ending change.
        let mut nl_snap = dup_model.sessions[0].clone();
        if let Some(last) = nl_snap.transcript.entries.last_mut() {
            last.payload = Some(serde_json::json!({
                "descriptor": {
                    "effect_id": "eff-dup-write",
                    "tool_call_id": "dup",
                    "name": "write_file",
                    "input": {
                        "path": "notes.txt",
                        "content": "OLD_A",
                        "create_intent": false
                    }
                }
            }));
        }
        let _ = reduce(&mut dup_model, SessionUiInput::Snapshot(vec![nl_snap]));
        let nl_diff = pending_permission_synthetic_diff(&dup_model).expect("newline diff");
        assert!(
            nl_diff
                .lines
                .iter()
                .any(|l| l.text.contains("current file bytes unavailable")),
            "uncertified legacy overwrite must not infer exact byte equality: {:?}",
            nl_diff.lines
        );
        assert!(
            !nl_diff
                .lines
                .iter()
                .any(|l| l.text.contains("identical content overwrite")),
            "legacy payload must never claim identical content overwrite"
        );

        // 4. Stale `active_preview` loaded before a newer `write_file` `ToolResult` must be
        //    superseded by the newer transcript mutation (and re-requested after a `process` run).
        let stale_req = dup_model.begin_viewer_preview();
        let _ = reduce(
            &mut dup_model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::FilePreview {
                request_id: stale_req,
                preview: crate::widgets::ViewerFilePreview {
                    path: "notes.txt".into(),
                    lines: vec!["STALE_DISK".into()],
                    highlights: Vec::new(),
                    truncated: false,
                    show_line_numbers: true,
                    unsupported_reason: None,
                    raw_text: Some("STALE_DISK\n".into()),
                    raw_sha256: None,
                },
            })),
        );
        let mut stale_snap = dup_model.sessions[0].clone();
        stale_snap.pending = Some(SessionPendingRequest::Permission {
            request_id: "eff-after-write".into(),
            turn_id,
            expected_turn_revision: 4,
            description: "Write notes.txt again".into(),
        });
        stale_snap.transcript.entries.push(transcript_entry(
            &ids,
            6,
            Some(turn_id),
            TranscriptKind::ToolResult,
            "written",
            Some(serde_json::json!({
                "effect_id": "eff-dup-write",
                "tool_call_id": "dup",
                "output": { "size": 5 }
            })),
        ));
        stale_snap.transcript.entries.push(transcript_entry(
            &ids,
            7,
            Some(turn_id),
            TranscriptKind::ToolCall,
            "Second overwrite notes.txt",
            Some(serde_json::json!({
                "descriptor": {
                    "effect_id": "eff-after-write",
                    "tool_call_id": "tc-w2",
                    "name": "write_file",
                    "input": {
                        "path": "notes.txt",
                        "content": "OLD_A\n",
                        "content_bytes": 6,
                        "content_sha256": "sha-old-a-newline",
                        "create_intent": false
                    },
                    "certified_content": {
                        "content_bytes": 6,
                        "content_sha256": "sha-old-a-newline"
                    }
                }
            })),
        ));
        let _ = reduce(&mut dup_model, SessionUiInput::Snapshot(vec![stale_snap]));
        let post_write_diff =
            pending_permission_synthetic_diff(&dup_model).expect("post-write diff");
        assert!(
            !post_write_diff
                .lines
                .iter()
                .any(|l| l.text.contains("STALE_DISK")),
            "preview loaded before a newer mutation must not be used as current old content: {:?}",
            post_write_diff.lines
        );
        assert!(
            post_write_diff
                .lines
                .iter()
                .any(|l| l.text.contains("current file bytes unavailable")),
            "stale preview/transcript fallback must not claim exact byte identity: {:?}",
            post_write_diff.lines
        );

        // A fresh disk preview captured after the mutation provides the authoritative old hash.
        let fresh_req = dup_model.begin_current_permission_preview();
        let _ = reduce(
            &mut dup_model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::FilePreview {
                request_id: fresh_req,
                preview: crate::widgets::ViewerFilePreview {
                    path: "notes.txt".into(),
                    lines: vec!["OLD_A".into()],
                    highlights: Vec::new(),
                    truncated: false,
                    show_line_numbers: true,
                    unsupported_reason: None,
                    raw_text: Some("OLD_A".into()),
                    raw_sha256: Some("sha-old-a-without-newline".into()),
                },
            })),
        );
        let fresh_write_diff =
            pending_permission_synthetic_diff(&dup_model).expect("fresh-write diff");
        assert!(
            fresh_write_diff.lines.iter().any(|l| l
                .text
                .contains("Byte content differs; visible line text is unchanged")),
            "fresh old hash plus proposed hash must report an exact byte change: {:?}",
            fresh_write_diff.lines
        );

        // 5. Redacted `\r`-stripped `EffectView` payloads (`LF -> CRLF`, `CRLF -> LF`, `CRLF == CRLF`)
        //    and uncertified `raw_text: None` previews must NEVER misreport changes as identical!
        let sha_lf = "sha256-lf-4-bytes";
        let sha_crlf = "sha256-crlf-6-bytes";
        let mut crlf_snap = dup_model.sessions[0].clone();
        crlf_snap.pending = Some(SessionPendingRequest::Permission {
            request_id: "eff-lf-to-crlf".into(),
            turn_id,
            expected_turn_revision: 5,
            description: "Convert crlf.txt to CRLF".into(),
        });
        // Note: `redact_session_value` strips `\r`, so `content` arrives as `"a\nb\n"`, while
        // `content_bytes` is `6` and `content_sha256` is `sha_crlf`!
        crlf_snap.transcript.entries.push(transcript_entry(
            &ids,
            8,
            Some(turn_id),
            TranscriptKind::ToolCall,
            "Write crlf.txt with CRLF",
            Some(serde_json::json!({
                "descriptor": {
                    "effect_id": "eff-lf-to-crlf",
                    "tool_call_id": "tc-crlf",
                    "name": "write_file",
                    "input": {
                        "path": "crlf.txt",
                        "content": "a\nb\n",
                        "content_bytes": 6,
                        "content_sha256": sha_crlf,
                        "create_intent": false
                    },
                    "certified_content": {
                        "content_bytes": 6,
                        "content_sha256": sha_crlf
                    }
                }
            })),
        ));
        let _ = reduce(&mut dup_model, SessionUiInput::Snapshot(vec![crlf_snap]));
        let crlf_req = dup_model.begin_current_permission_preview();
        let _ = reduce(
            &mut dup_model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::FilePreview {
                request_id: crlf_req,
                preview: crate::widgets::ViewerFilePreview {
                    path: "crlf.txt".into(),
                    lines: vec!["a".into(), "b".into()],
                    highlights: Vec::new(),
                    truncated: false,
                    show_line_numbers: true,
                    unsupported_reason: None,
                    raw_text: Some("a\nb\n".into()),
                    raw_sha256: Some(sha_lf.into()),
                },
            })),
        );
        let lf_to_crlf_diff = pending_permission_synthetic_diff(&dup_model).expect("lf->crlf diff");
        assert!(
            lf_to_crlf_diff.lines.iter().any(|l| l
                .text
                .contains("Byte content differs; visible line text is unchanged")),
            "LF -> CRLF with redacted transcript payload must report a certified byte difference: {:?}",
            lf_to_crlf_diff.lines
        );

        // Byte-identical CRLF -> CRLF (`sha_crlf == sha_crlf`, `6 == 6`) still reports identical!
        let same_crlf_req = dup_model.begin_current_permission_preview();
        let _ = reduce(
            &mut dup_model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::FilePreview {
                request_id: same_crlf_req,
                preview: crate::widgets::ViewerFilePreview {
                    path: "crlf.txt".into(),
                    lines: vec!["a".into(), "b".into()],
                    highlights: Vec::new(),
                    truncated: false,
                    show_line_numbers: true,
                    unsupported_reason: None,
                    raw_text: Some("a\r\nb\r\n".into()),
                    raw_sha256: Some(sha_crlf.into()),
                },
            })),
        );
        let same_crlf_diff =
            pending_permission_synthetic_diff(&dup_model).expect("crlf==crlf diff");
        assert!(
            same_crlf_diff
                .lines
                .iter()
                .any(|l| l.text.contains("identical content overwrite")),
            "byte-identical CRLF overwrite must report identical: {:?}",
            same_crlf_diff.lines
        );

        // Uncertified preview (`raw_text: None, raw_sha256: None`) must NEVER claim identical!
        let uncert_req = dup_model.begin_current_permission_preview();
        let _ = reduce(
            &mut dup_model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::FilePreview {
                request_id: uncert_req,
                preview: crate::widgets::ViewerFilePreview {
                    path: "crlf.txt".into(),
                    lines: vec!["a".into(), "b".into()],
                    highlights: Vec::new(),
                    truncated: false,
                    show_line_numbers: true,
                    unsupported_reason: None,
                    raw_text: None,
                    raw_sha256: None,
                },
            })),
        );
        let uncert_diff = pending_permission_synthetic_diff(&dup_model).expect("uncert diff");
        assert!(
            !uncert_diff
                .lines
                .iter()
                .any(|l| l.text.contains("identical content overwrite")),
            "uncertified preview must never claim identical content overwrite: {:?}",
            uncert_diff.lines
        );
        assert_eq!(
            pending_write_overwrite_needing_preview(&dup_model).as_deref(),
            Some("crlf.txt")
        );

        // 5b. A pre-upgrade descriptor may already contain provider-forged input
        // identity claims. Only the new top-level provenance field is trustworthy.
        let mut forged_snap = dup_model.sessions[0].clone();
        let mut found_forged_descriptor = false;
        for entry in forged_snap.transcript.entries.iter_mut().rev() {
            let Some(descriptor) = entry
                .payload
                .as_mut()
                .and_then(|payload| payload.get_mut("descriptor"))
            else {
                continue;
            };
            if descriptor
                .get("effect_id")
                .and_then(serde_json::Value::as_str)
                != Some("eff-lf-to-crlf")
            {
                continue;
            }
            descriptor["input"] = serde_json::json!({
                "path": "crlf.txt",
                "content": "a\nb",
                "content_bytes": 6,
                "content_sha256": sha_crlf,
                "create_intent": false
            });
            descriptor
                .as_object_mut()
                .expect("descriptor object")
                .remove("certified_content");
            found_forged_descriptor = true;
            break;
        }
        assert!(found_forged_descriptor);
        let _ = reduce(&mut dup_model, SessionUiInput::Snapshot(vec![forged_snap]));
        let forged_req = dup_model.begin_current_permission_preview();
        let _ = reduce(
            &mut dup_model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::FilePreview {
                request_id: forged_req,
                preview: crate::widgets::ViewerFilePreview {
                    path: "crlf.txt".into(),
                    lines: vec!["a".into(), "b".into()],
                    highlights: Vec::new(),
                    truncated: false,
                    show_line_numbers: true,
                    unsupported_reason: None,
                    raw_text: Some("a\r\nb\r\n".into()),
                    raw_sha256: Some(sha_crlf.into()),
                },
            })),
        );
        let forged_diff = pending_permission_synthetic_diff(&dup_model).expect("forged diff");
        assert!(
            forged_diff
                .lines
                .iter()
                .any(|line| line.text.contains("exact line endings unavailable")),
            "legacy input identity claims must not certify identical bytes: {:?}",
            forged_diff.lines
        );
        assert!(
            !forged_diff
                .lines
                .iter()
                .any(|line| line.text.contains("identical content overwrite")),
            "forged legacy hash/length must not produce a false identical banner"
        );

        for entry in &mut dup_model.sessions[0].transcript.entries {
            let Some(descriptor) = entry
                .payload
                .as_mut()
                .and_then(|payload| payload.get_mut("descriptor"))
            else {
                continue;
            };
            if descriptor
                .get("effect_id")
                .and_then(serde_json::Value::as_str)
                == Some("eff-lf-to-crlf")
            {
                descriptor["certified_content"] = serde_json::json!({
                    "content_bytes": 3,
                    "content_sha256": "sha-proposed-no-final-newline"
                });
            }
        }
        let certified_forged_diff =
            pending_permission_synthetic_diff(&dup_model).expect("certified forged diff");
        assert!(
            certified_forged_diff.lines.iter().any(|line| line
                .text
                .contains("Byte content differs; visible line text is unchanged")),
            "a certified hash mismatch alone must not claim a specific line-ending change: {:?}",
            certified_forged_diff.lines
        );
        assert!(
            !certified_forged_diff.lines.iter().any(|line| line
                .text
                .contains("Line endings or trailing newline changed")),
            "the mismatch may be any byte change, not only CRLF or a trailing newline"
        );

        // 6. Cover `TranscriptKind::Assistant` `tool_calls` queue + `edit_file` reconstruction
        //    in `inspect_prior_file_in_transcript`, multiline Down-arrow cursor navigation, and
        //    reader breadcrumb `prev`/`next`/`segmented` mouse hitboxes!
        let asst_snap = SessionSnapshot {
            pending: Some(SessionPendingRequest::Permission {
                request_id: "eff-post-edit".into(),
                turn_id,
                expected_turn_revision: 6,
                description: "Overwrite edit_target.txt".into(),
            }),
            transcript: TranscriptPage {
                entries: vec![
                    transcript_entry(
                        &ids,
                        1,
                        Some(turn_id),
                        TranscriptKind::Assistant,
                        "Reading and editing edit_target.txt",
                        Some(serde_json::json!({
                            "tool_calls": [
                                {
                                    "id": "asst-r1",
                                    "name": "Read",
                                    "input": { "file_path": "edit_target.txt" }
                                },
                                {
                                    "id": "asst-e1",
                                    "name": "Edit",
                                    "input": {
                                        "file_path": "edit_target.txt",
                                        "old_string": "ALPHA",
                                        "new_string": "OMEGA",
                                        "replace_all": true
                                    }
                                }
                            ]
                        })),
                    ),
                    transcript_entry(
                        &ids,
                        2,
                        Some(turn_id),
                        TranscriptKind::ToolResult,
                        "read ok",
                        Some(serde_json::json!({
                            "tool_call_id": "asst-r1",
                            "output": {
                                "content": "ALPHA_1\nALPHA_2\nKEEP_3\n",
                                "start_line": 1,
                                "end_line": 3,
                                "total_lines": 3,
                                "has_more": false
                            }
                        })),
                    ),
                    transcript_entry(
                        &ids,
                        3,
                        Some(turn_id),
                        TranscriptKind::ToolResult,
                        "edit ok",
                        Some(serde_json::json!({
                            "tool_call_id": "asst-e1",
                            "output": { "applied": 2 }
                        })),
                    ),
                    transcript_entry(
                        &ids,
                        4,
                        Some(turn_id),
                        TranscriptKind::ToolCall,
                        "Overwrite edit_target.txt",
                        Some(serde_json::json!({
                            "descriptor": {
                                "effect_id": "eff-post-edit",
                                "tool_call_id": "tc-post-edit",
                                "name": "write_file",
                                "input": {
                                    "path": "edit_target.txt",
                                    "content": "OMEGA_1\nREPLACED_2\nKEEP_3\n",
                                    "create_intent": false
                                }
                            }
                        })),
                    ),
                ],
                next_after: Some(4),
                has_more: false,
            },
            ..dup_model.sessions[0].clone()
        };
        let mut asst_model = SessionUiModel::default();
        let _ = reduce(&mut asst_model, SessionUiInput::Snapshot(vec![asst_snap]));
        let asst_diff = pending_permission_synthetic_diff(&asst_model).expect("post-edit diff");
        assert!(asst_diff.lines.iter().any(|l| l.text == "-OMEGA_2"));
        assert!(asst_diff.lines.iter().any(|l| l.text == "+REPLACED_2"));

        // Multiline composer Up/Down cursor navigation across lines.
        let multi = "first_line\nsecond_line\nthird";
        let mut tail = multi.len() - 4; // col 4 on line 1
        assert!(move_cursor_vertical(multi, &mut tail, 1));
        assert!(move_cursor_vertical(multi, &mut tail, -1));

        // Reader breadcrumb mouse clicks on `prev` (`‹`), `next` (`›`), and `segmented` (`Diff`/`File`).
        let mut crumb_model = SessionUiModel::default();
        let refresh_req = crumb_model.viewer.begin_refresh();
        let _ = reduce(
            &mut crumb_model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::Snapshot {
                request_id: refresh_req,
                tree: vec![
                    crate::widgets::ViewerTreeEntry {
                        path: "a.rs".into(),
                        name: "a.rs".into(),
                        depth: 0,
                        is_dir: false,
                        is_expanded: false,
                        status: Some(ViewerGitStatus::Modified),
                    },
                    crate::widgets::ViewerTreeEntry {
                        path: "b.rs".into(),
                        name: "b.rs".into(),
                        depth: 0,
                        is_dir: false,
                        is_expanded: false,
                        status: Some(ViewerGitStatus::Modified),
                    },
                ],
                tree_truncated: false,
                is_git_repo: true,
                branch: Some("main".into()),
                git_changes: vec![
                    crate::widgets::ViewerGitChange {
                        path: "a.rs".into(),
                        original_path: None,
                        status: ViewerGitStatus::Modified,
                        diff_stat: None,
                    },
                    crate::widgets::ViewerGitChange {
                        path: "b.rs".into(),
                        original_path: None,
                        status: ViewerGitStatus::Modified,
                        diff_stat: None,
                    },
                ],
                git_error: None,
            })),
        );
        let _ = reduce(&mut crumb_model, SessionUiInput::Resize(140, 32));
        let _ = open_file_in_diff(&mut crumb_model, "a.rs".into());
        let c_layout = viewport_layout(
            Rect::new(0, 0, 140, 32),
            visual_state(&crumb_model),
            &crumb_model,
        );
        let left_click = |column: u16, row: u16| {
            SessionUiInput::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        let reader_ref = crumb_model.viewer_reader.clone().expect("reader");
        let hits = right_reader_breadcrumb_hitboxes(&crumb_model, &reader_ref, c_layout.right_pane);
        if let Some(next_r) = hits.next {
            let next_acts = reduce(
                &mut crumb_model,
                left_click(next_r.x, c_layout.right_pane.y),
            );
            assert!(!next_acts.is_empty());
        }
        let reader_ref2 = crumb_model.viewer_reader.clone().expect("reader2");
        let hits2 =
            right_reader_breadcrumb_hitboxes(&crumb_model, &reader_ref2, c_layout.right_pane);
        if let Some(prev_r) = hits2.prev {
            let prev_acts = reduce(
                &mut crumb_model,
                left_click(prev_r.x, c_layout.right_pane.y),
            );
            assert!(!prev_acts.is_empty());
        }
        if hits2.segmented.items.len() >= 2 {
            let file_seg = hits2.segmented.items[1];
            let seg_acts = reduce(
                &mut crumb_model,
                left_click(file_seg.x, c_layout.right_pane.y),
            );
            assert!(matches!(
                seg_acts.as_slice(),
                [SessionUiAction::ViewerLoadPreview { .. }]
            ));
            let diff_seg = hits2.segmented.items[0];
            let seg_acts_back = reduce(
                &mut crumb_model,
                left_click(diff_seg.x, c_layout.right_pane.y),
            );
            assert!(matches!(
                seg_acts_back.as_slice(),
                [SessionUiAction::ViewerLoadDiff { .. }]
            ));
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn pending_overwrite_preview_ignores_certified_transcript_and_old_preview() {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut snap = snapshot(SessionLifecycle::WaitingPermission);
        snap.active_turn_id = Some(turn_id);
        snap.latest_turn_id = Some(turn_id);
        snap.pending = Some(SessionPendingRequest::Permission {
            request_id: "eff-refresh-write".into(),
            turn_id,
            expected_turn_revision: 2,
            description: "Write stale.txt".into(),
        });
        snap.transcript.entries = vec![
            transcript_entry(
                &ids,
                1,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "Read stale.txt",
                Some(serde_json::json!({
                    "descriptor": {
                        "effect_id": "eff-refresh-read",
                        "tool_call_id": "tc-refresh-read",
                        "name": "read_file",
                        "input": { "path": "stale.txt" }
                    }
                })),
            ),
            transcript_entry(
                &ids,
                2,
                Some(turn_id),
                TranscriptKind::ToolResult,
                "read ok",
                Some(serde_json::json!({
                    "effect_id": "eff-refresh-read",
                    "tool_call_id": "tc-refresh-read",
                    "output": {
                        "content": "OLD\n",
                        "start_line": 1,
                        "end_line": 1,
                        "total_lines": 1,
                        "has_more": false,
                        "sha256": "old-sha",
                        "size": 4
                    }
                })),
            ),
            transcript_entry(
                &ids,
                3,
                Some(turn_id),
                TranscriptKind::ToolCall,
                "Overwrite stale.txt",
                Some(serde_json::json!({
                    "descriptor": {
                        "effect_id": "eff-refresh-write",
                        "tool_call_id": "tc-refresh-write",
                        "name": "write_file",
                        "input": {
                            "path": "stale.txt",
                            "content": "NEW\n",
                            "create_intent": false
                        }
                    }
                })),
            ),
        ];
        let mut model = SessionUiModel::default();
        let _ = reduce(&mut model, SessionUiInput::Snapshot(vec![snap]));
        let session_id = model
            .selected_session()
            .expect("selected session")
            .session_id;
        model.viewer.initialized = true;
        model.viewer.active_preview = Some(crate::widgets::ViewerFilePreview {
            path: "stale.txt".into(),
            lines: vec!["STALE_OLD_PREVIEW".into()],
            highlights: Vec::new(),
            truncated: false,
            show_line_numbers: true,
            unsupported_reason: None,
            raw_text: Some("STALE_OLD_PREVIEW\n".into()),
            raw_sha256: Some("stale-preview-sha".into()),
        });
        model.active_preview_loaded_for = Some((Some(session_id), 999));

        let before_read = pending_permission_synthetic_diff(&model).expect("approval diff");
        assert!(
            !before_read
                .lines
                .iter()
                .any(|line| line.text.contains("STALE_OLD_PREVIEW")),
            "an unscoped old preview must not be used before the permission read: {:?}",
            before_read.lines
        );
        assert!(
            before_read
                .lines
                .iter()
                .any(|line| line.text.contains("Current disk preview unavailable")),
            "transcript-known lines must be explicitly labeled while disk bytes are unverified: {:?}",
            before_read.lines
        );

        let actions = reduce(&mut model, SessionUiInput::PrepareFrame);
        let preview_request_id = match actions.as_slice() {
            [SessionUiAction::ViewerLoadPreview { request_id, path }] if path == "stale.txt" => {
                *request_id
            }
            _ => panic!(
                "certified transcript prior and old preview must not suppress a fresh disk read: {actions:?}"
            ),
        };
        assert!(
            model.viewer.active_preview.is_none(),
            "beginning the permission-scoped read must clear the stale preview before the next frame"
        );
        assert!(
            reduce(&mut model, SessionUiInput::PrepareFrame).is_empty(),
            "the same pending request must not dispatch duplicate reads"
        );

        let _ = reduce(
            &mut model,
            SessionUiInput::ViewerUpdate(Box::new(WorkspaceViewerUpdate::FilePreview {
                request_id: preview_request_id,
                preview: crate::widgets::ViewerFilePreview {
                    path: "stale.txt".into(),
                    lines: vec!["CURRENT_DISK".into()],
                    highlights: Vec::new(),
                    truncated: false,
                    show_line_numbers: true,
                    unsupported_reason: None,
                    raw_text: Some("CURRENT_DISK\n".into()),
                    raw_sha256: Some("current-disk-sha".into()),
                },
            })),
        );
        let after_read = pending_permission_synthetic_diff(&model).expect("approval diff");
        assert!(
            after_read
                .lines
                .iter()
                .any(|line| line.text == "-CURRENT_DISK"),
            "the exact permission-scoped response must replace the provisional transcript prior: {:?}",
            after_read.lines
        );

        let legacy = PriorFileContent {
            lines: vec!["OLD".into()],
            exact_sha256: None,
            exact_bytes: None,
        };
        assert_eq!(classify_zero_line_diff_overwrite(&legacy, None, None), None);
        let certified = PriorFileContent {
            lines: vec!["OLD".into()],
            exact_sha256: Some("old-sha".into()),
            exact_bytes: Some(4),
        };
        assert_eq!(
            classify_zero_line_diff_overwrite(&certified, Some("old-sha"), Some(4)),
            Some(true)
        );
        assert_eq!(
            classify_zero_line_diff_overwrite(&certified, Some("new-sha"), Some(4)),
            Some(false)
        );
        assert_eq!(
            classify_zero_line_diff_overwrite(&certified, None, Some(5)),
            Some(false)
        );
    }
}
