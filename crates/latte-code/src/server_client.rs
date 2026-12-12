//! HTTP+SSE client for the latte-code server.
//!
//! `run`/`list`/`show`/`resume` are thin entry points: every engine operation
//! goes through the server's HTTP API, whether the server is embedded in the
//! same process (default, random loopback port) or standalone (`--server`).
//! The server is the single engine host; there is no in-process shortcut.

use crate::prepare_server;
use futures::StreamExt;
use latte_core::{
    ContextUsage, FailureCode, SessionCommandId, SessionId, SessionLifecycle, SessionSnapshot,
    SessionSummary, SessionTransientProgress, SessionTurnStatus, TranscriptKind,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

/// SSE idle/read timeout: if no bytes arrive for this long, the stream is
/// considered dead and the observer reconnects (§8.1). This is NOT a total
/// request timeout — healthy long-lived streams are never forcibly closed.
const SSE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// A classified client failure. Each variant maps to a stable process exit
/// code and JSON error code (see `exit_code`/`code`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// The server could not be reached. Exit 71.
    Unreachable(String),
    /// Bad arguments or configuration. Exit 2.
    Usage(String),
    /// The session does not exist. Exit 4.
    NotFound(String),
    /// Authentication failed. Exit 70.
    Unauthorized(String),
    /// A revision fence conflict. Exit 1.
    Conflict(String),
    /// An `Idempotency-Key` / `command_id` was reused with a different payload. Exit 1.
    IdempotencyMismatch(String),
    /// An internal server or infrastructure failure. Exit 70.
    Internal(String),
    /// Any other unclassified client/protocol failure. Exit 1.
    Unclassified(String),
}

impl ClientError {
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::Unreachable(_) => 71,
            Self::Usage(_) => 2,
            Self::NotFound(_) => 4,
            Self::Unauthorized(_) | Self::Internal(_) => 70,
            Self::Conflict(_) | Self::IdempotencyMismatch(_) | Self::Unclassified(_) => 1,
        }
    }

    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unreachable(_) => "server_unreachable",
            Self::Usage(_) => "usage",
            Self::NotFound(_) => "not_found",
            Self::Unauthorized(_) => "unauthorized",
            Self::Internal(_) => "internal",
            Self::Conflict(_) => "conflict",
            Self::IdempotencyMismatch(_) => "idempotency_mismatch",
            Self::Unclassified(_) => "unclassified",
        }
    }

    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Unreachable(message)
            | Self::Usage(message)
            | Self::NotFound(message)
            | Self::Unauthorized(message)
            | Self::Internal(message)
            | Self::Conflict(message)
            | Self::IdempotencyMismatch(message)
            | Self::Unclassified(message) => message,
        }
    }

    /// Returns `true` when the server explicitly rejected the request without
    /// accepting it, as opposed to an ambiguous transport/server failure where
    /// the request may already have landed.
    #[must_use]
    pub const fn is_certified_rejection(&self) -> bool {
        matches!(
            self,
            Self::Usage(_)
                | Self::NotFound(_)
                | Self::Unauthorized(_)
                | Self::Conflict(_)
                | Self::IdempotencyMismatch(_)
        )
    }
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message())
    }
}

impl std::error::Error for ClientError {}

#[allow(clippy::needless_pass_by_value)]
fn network(error: reqwest::Error) -> ClientError {
    if error.is_connect() || error.is_timeout() {
        ClientError::Unreachable(error.to_string())
    } else {
        ClientError::Unclassified(error.to_string())
    }
}

fn map_error_status(status: reqwest::StatusCode, body: &Value) -> ClientError {
    let error = body.get("error");
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("server error")
        .to_string();
    match error
        .and_then(|error| error.get("type"))
        .and_then(Value::as_str)
    {
        Some("unauthorized") => return ClientError::Unauthorized(message),
        Some("not_found") => return ClientError::NotFound(message),
        Some("rejected") => return ClientError::Usage(message),
        Some("conflict") => return ClientError::Conflict(message),
        Some("idempotency_mismatch") => return ClientError::IdempotencyMismatch(message),
        Some("failed") => return ClientError::Internal(format!("{status}: {message}")),
        _ => {}
    }
    if status == reqwest::StatusCode::UNAUTHORIZED {
        ClientError::Unauthorized(message)
    } else if status == reqwest::StatusCode::NOT_FOUND {
        ClientError::NotFound(message)
    } else if status == reqwest::StatusCode::BAD_REQUEST {
        ClientError::Usage(message)
    } else if status == reqwest::StatusCode::CONFLICT {
        ClientError::Conflict(message)
    } else if status == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
        ClientError::IdempotencyMismatch(message)
    } else if status.is_server_error() {
        ClientError::Internal(format!("{status}: {message}"))
    } else {
        ClientError::Unclassified(format!("{status}: {message}"))
    }
}

// ---------------------------------------------------------------------------
// Command parsing
// ---------------------------------------------------------------------------

/// A parsed session command (v2 contract; the v1 run-id contract is removed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCommand {
    /// Create a session and stream it to a terminal state.
    Run {
        prompt: String,
        focus: Option<PathBuf>,
    },
    /// List sessions in the workspace.
    List,
    /// Show one session snapshot.
    Show { session_id: String },
    /// Show one session's read-only context-usage projection.
    Context { session_id: String },
    /// Force compaction of an idle session's history.
    Compact { session_id: String },
    /// Append a follow-up turn to an existing session.
    Resume { session_id: String, prompt: String },
}

/// A parsed command plus its connection flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSessionCommand {
    pub command: SessionCommand,
    pub json: bool,
    pub server: Option<String>,
    pub token: Option<String>,
    pub permission_mode: Option<latte_core::PermissionMode>,
}

/// Parses `run`/`list`/`show`/`resume` plus the shared `--json`/`--server`/
/// `--token` flags (accepted in any position). `--focus` is only valid on
/// `run`; `--auto` and `--permission-mode` are valid on `run` and `resume`.
///
/// # Errors
/// Returns a usage message for unknown commands/options, missing values, wrong
/// arity, or malformed session ids.
#[allow(clippy::too_many_lines)]
pub fn parse_session_command(args: &[String]) -> Result<ParsedSessionCommand, String> {
    let (name, rest) = args.split_first().ok_or_else(|| {
        "expected a command: run | list | show | context | compact | resume".to_string()
    })?;
    let mut json = false;
    let mut server = None;
    let mut token = None;
    let mut focus = None;
    let mut permission_mode = None;
    let mut positional = Vec::new();
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--" => {
                // Everything after `--` is positional (prompt content),
                // even tokens that look like `--flag`.
                positional.extend(iter.cloned());
                break;
            }
            "--json" => json = true,
            "--server" => server = Some(next_value(&mut iter, "--server")?),
            "--token" => token = Some(next_value(&mut iter, "--token")?),
            "--focus" if name == "run" => {
                focus = Some(PathBuf::from(next_value(&mut iter, "--focus")?));
            }
            "--focus" => return Err("--focus is only valid with run".to_string()),
            "--auto" if name == "run" || name == "resume" => {
                permission_mode = Some(latte_core::PermissionMode::FullAuto);
            }
            "--auto" => return Err("--auto is only valid with run or resume".to_string()),
            "--permission-mode" if name == "run" || name == "resume" => {
                let raw = next_value(&mut iter, "--permission-mode")?;
                let mode = latte_core::PermissionMode::parse_mode(&raw).map_err(|_| {
                    format!(
                        "invalid --permission-mode `{raw}`: expected ask, auto-edit, or full-auto"
                    )
                })?;
                permission_mode = Some(mode);
            }
            "--permission-mode" => {
                return Err("--permission-mode is only valid with run or resume".to_string());
            }
            // Removed v1 flags that must remain hard errors.
            flag @ ("--allow" | "--deny") => {
                return Err(format!(
                    "{flag} is no longer supported; use the permission API"
                ));
            }
            // For run/resume, unknown --flag tokens are prompt content
            // (e.g. `latte-code run cargo test --workspace`). For list/show,
            // reject them as unknown options since they take no prompt.
            other if other.starts_with("--") && (name == "run" || name == "resume") => {
                positional.push(other.to_string());
            }
            other if other.starts_with("--") => return Err(format!("unknown option: {other}")),
            other => positional.push(other.to_string()),
        }
    }
    let command = match name.as_str() {
        "run" => {
            if positional.is_empty() {
                return Err("run requires a prompt".to_string());
            }
            SessionCommand::Run {
                prompt: positional.join(" "),
                focus,
            }
        }
        "list" => {
            if !positional.is_empty() {
                return Err("list takes no arguments".to_string());
            }
            SessionCommand::List
        }
        "show" => {
            if positional.len() != 1 {
                return Err("show requires exactly one session id".to_string());
            }
            let session_id = positional.remove(0);
            parse_session_id(&session_id).map_err(|error| error.to_string())?;
            SessionCommand::Show { session_id }
        }
        "context" => {
            if positional.len() != 1 {
                return Err("context requires exactly one session id".to_string());
            }
            let session_id = positional.remove(0);
            parse_session_id(&session_id).map_err(|error| error.to_string())?;
            SessionCommand::Context { session_id }
        }
        "compact" => {
            if positional.len() != 1 {
                return Err("compact requires exactly one session id".to_string());
            }
            let session_id = positional.remove(0);
            parse_session_id(&session_id).map_err(|error| error.to_string())?;
            SessionCommand::Compact { session_id }
        }
        "resume" => {
            if positional.len() < 2 {
                return Err("resume requires a session id and a prompt".to_string());
            }
            parse_session_id(&positional[0]).map_err(|error| error.to_string())?;
            let prompt = positional[1..].join(" ");
            SessionCommand::Resume {
                session_id: positional.remove(0),
                prompt,
            }
        }
        other => return Err(format!("unknown command: {other}")),
    };
    Ok(ParsedSessionCommand {
        command,
        json,
        server,
        token,
        permission_mode,
    })
}

fn next_value<'a, I: Iterator<Item = &'a String>>(
    iter: &mut I,
    flag: &str,
) -> Result<String, String> {
    iter.next()
        .cloned()
        .ok_or_else(|| format!("{flag} requires a value"))
}

/// Parses a session id (UUID).
///
/// # Errors
/// Returns a usage error for malformed ids.
pub fn parse_session_id(value: &str) -> Result<SessionId, ClientError> {
    Uuid::parse_str(value)
        .map(SessionId::from_uuid)
        .map_err(|_| ClientError::Usage(format!("invalid session id: {value}")))
}

// ---------------------------------------------------------------------------
// Terminal classification (pure, mirrors design doc §6.4)
// ---------------------------------------------------------------------------

/// CLI process outcome synthesized from the durable session projection.
///
/// Latte Code separates three orthogonal status dimensions:
/// 1. **Session continuability** (`SessionSnapshot.lifecycle` / [`SessionLifecycle`]):
///    whether the session can accept a follow-up turn (`ready` means continuable,
///    not "the last turn succeeded").
/// 2. **Latest turn outcome** (`SessionTurnSummary.{status, failure_code}`):
///    whether the most recent turn completed, failed retryably, or ended with
///    permission denial / cancellation.
/// 3. **CLI invocation outcome** (`TerminalOutcome`, emitted as top-level
///    `status` and mapped to process exit code): synthesizes dimensions 1 + 2 so
///    `{"status": "denied", "data": {"session": {"lifecycle": "ready"}}}` reports
///    both that this invocation was denied (exit `11`) and that the session
///    remains continuable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalOutcome {
    Completed,
    Failed,
    Denied,
    Waiting,
    Interrupted,
    ReconciliationRequired,
}

impl TerminalOutcome {
    #[must_use]
    pub const fn status(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Denied => "denied",
            Self::Waiting => "waiting",
            Self::Interrupted => "interrupted",
            Self::ReconciliationRequired => "reconciliation_required",
        }
    }

    #[must_use]
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::Completed => 0,
            Self::Denied => 11,
            Self::Failed | Self::ReconciliationRequired => 1,
            Self::Waiting => 10,
            Self::Interrupted => 130,
        }
    }
}

/// Synthesizes [`TerminalOutcome`] from `snapshot.lifecycle` + the latest
/// [`latte_core::SessionTurnSummary`] per the §6.4 exit-code table. Returns
/// `None` while the session still has an active running turn.
#[must_use]
pub fn classify(snapshot: &SessionSnapshot) -> Option<TerminalOutcome> {
    match snapshot.lifecycle {
        SessionLifecycle::Running => None,
        SessionLifecycle::WaitingPermission | SessionLifecycle::WaitingInput => {
            Some(TerminalOutcome::Waiting)
        }
        SessionLifecycle::Interrupted => Some(TerminalOutcome::Interrupted),
        SessionLifecycle::ReconciliationRequired => Some(TerminalOutcome::ReconciliationRequired),
        SessionLifecycle::Failed => Some(TerminalOutcome::Failed),
        SessionLifecycle::Ready => match latest_turn(snapshot) {
            Some(turn) if turn.status == SessionTurnStatus::Completed => {
                Some(TerminalOutcome::Completed)
            }
            Some(turn) if turn.status == SessionTurnStatus::Failed => {
                if turn.failure_code == Some(FailureCode::PermissionDenied) {
                    Some(TerminalOutcome::Denied)
                } else {
                    Some(TerminalOutcome::Failed)
                }
            }
            _ => Some(TerminalOutcome::Failed),
        },
    }
}

/// The newest child turn by `turn_ordinal`.
fn latest_turn(snapshot: &SessionSnapshot) -> Option<&latte_core::SessionTurnSummary> {
    snapshot.turns.iter().max_by_key(|turn| turn.turn_ordinal)
}

/// The result of observing a session to completion.
#[derive(Debug)]
pub enum TurnResult {
    /// The session reached a terminal state.
    Terminal {
        snapshot: SessionSnapshot,
        outcome: TerminalOutcome,
    },
    /// The user interrupted locally (Ctrl+C); a best-effort cancel was sent.
    Cancelled { snapshot: Option<SessionSnapshot> },
}

impl TurnResult {
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::Terminal { outcome, .. } => outcome.exit_code(),
            Self::Cancelled { .. } => 130,
        }
    }

    #[must_use]
    pub const fn status(&self) -> &'static str {
        match self {
            Self::Terminal { outcome, .. } => outcome.status(),
            Self::Cancelled { .. } => "cancelled",
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> Option<&SessionSnapshot> {
        match self {
            Self::Terminal { snapshot, .. }
            | Self::Cancelled {
                snapshot: Some(snapshot),
            } => Some(snapshot),
            Self::Cancelled { snapshot: None } => None,
        }
    }
}

// ---------------------------------------------------------------------------
// SSE events
// ---------------------------------------------------------------------------

/// A decoded workspace event.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// Durable session state changed; refetch the snapshot.
    SessionChanged {
        session_id: String,
        session_revision: u64,
    },
    /// Transient provider progress.
    Progress {
        session_id: String,
        turn_id: String,
        progress: Value,
    },
    /// A previously queued follow-up item settled (`dispatched`, `rejected`, or `discarded`).
    QueueStatus {
        session_id: String,
        queue_id: String,
        status: latte_core::QueuedFollowUpStatus,
    },
    /// The client fell behind or the server signalled a resync.
    ResyncRequired,
}

/// Decodes one SSE frame (event type + raw data payload).
#[must_use]
pub fn parse_sse_frame(event_type: Option<&str>, data: &str) -> Option<StreamEvent> {
    let value: Value = serde_json::from_str(data).ok()?;
    match event_type {
        Some("session_changed") => Some(StreamEvent::SessionChanged {
            session_id: value.get("session_id")?.as_str()?.to_string(),
            session_revision: value
                .get("session_revision")
                .or_else(|| value.get("revision"))?
                .as_u64()?,
        }),
        Some("progress") => Some(StreamEvent::Progress {
            session_id: value.get("session_id")?.as_str()?.to_string(),
            turn_id: value.get("turn_id")?.as_str()?.to_string(),
            progress: value.get("progress")?.clone(),
        }),
        Some("queue_status") => Some(StreamEvent::QueueStatus {
            session_id: value.get("session_id")?.as_str()?.to_string(),
            queue_id: value.get("queue_id")?.as_str()?.to_string(),
            status: serde_json::from_value(value.get("status")?.clone()).ok()?,
        }),
        Some("resync_required") => Some(StreamEvent::ResyncRequired),
        _ => None,
    }
}

/// Incremental SSE line decoder: feed one line (without newline) at a time; a
/// blank line dispatches the accumulated frame.
#[derive(Debug, Default)]
struct SseDecoder {
    event_type: Option<String>,
    data: String,
}

impl SseDecoder {
    fn line(&mut self, line: &str) -> Option<StreamEvent> {
        if line.is_empty() {
            let event = parse_sse_frame(self.event_type.as_deref(), &self.data);
            self.event_type = None;
            self.data.clear();
            return event;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.event_type = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(rest.trim_start());
        }
        // Comments (`:`) and unknown fields are ignored.
        None
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Renders a progress payload for stderr streaming. Assistant deltas stream
/// through verbatim; tool progress becomes a compact line; provider attempts
/// are noise on the CLI and render as nothing.
#[must_use]
pub fn render_progress(progress: &Value) -> Option<String> {
    let progress: SessionTransientProgress = serde_json::from_value(progress.clone()).ok()?;
    match progress {
        SessionTransientProgress::AssistantDelta { text, .. } => Some(text),
        SessionTransientProgress::ToolProgress { name, detail, .. } => {
            Some(format!("[tool] {name}: {detail}\n"))
        }
        SessionTransientProgress::ProviderAttempt { .. }
        | SessionTransientProgress::ThinkingDelta { .. } => None,
    }
}

/// The lifecycle's stable `snake_case` name (the serde representation).
#[must_use]
pub const fn lifecycle_name(lifecycle: SessionLifecycle) -> &'static str {
    match lifecycle {
        SessionLifecycle::Ready => "ready",
        SessionLifecycle::Running => "running",
        SessionLifecycle::WaitingPermission => "waiting_permission",
        SessionLifecycle::WaitingInput => "waiting_input",
        SessionLifecycle::Interrupted => "interrupted",
        SessionLifecycle::Failed => "failed",
        SessionLifecycle::ReconciliationRequired => "reconciliation_required",
    }
}

/// Renders the human-readable session summary: header line plus the last
/// assistant (or failure) message text.
#[must_use]
pub fn render_session_text(snapshot: &SessionSnapshot) -> String {
    let status = classify(snapshot).map_or_else(
        || lifecycle_name(snapshot.lifecycle),
        TerminalOutcome::status,
    );
    let mut out = format!(
        "session {}: {} (revision {})",
        snapshot.session_id, status, snapshot.session_revision
    );
    if let Some(text) = last_message_text(snapshot) {
        out.push('\n');
        out.push_str(&text);
    }
    out
}

/// Renders one session list row.
#[must_use]
pub fn render_session_row(snapshot: &SessionSnapshot) -> String {
    format!(
        "{}\t{}\trev {}",
        snapshot.session_id,
        lifecycle_name(snapshot.lifecycle),
        snapshot.session_revision
    )
}

fn last_message_text(snapshot: &SessionSnapshot) -> Option<String> {
    snapshot
        .transcript
        .entries
        .iter()
        .rev()
        .find(|entry| {
            matches!(
                entry.kind,
                TranscriptKind::Assistant | TranscriptKind::Failure
            )
        })
        .map(|entry| entry.text.clone())
}

#[must_use]
pub fn run_envelope(result: &TurnResult) -> Value {
    json!({
        "version": 2,
        "status": result.status(),
        "data": { "session": result.snapshot() },
    })
}

#[must_use]
pub fn list_envelope(sessions: &[SessionSnapshot]) -> Value {
    json!({
        "version": 2,
        "status": "completed",
        "data": { "sessions": sessions },
    })
}

#[must_use]
pub fn session_envelope(snapshot: &SessionSnapshot) -> Value {
    json!({
        "version": 2,
        "status": "completed",
        "data": { "session": snapshot },
    })
}

#[must_use]
pub fn context_envelope(usage: &ContextUsage) -> Value {
    json!({
        "version": 2,
        "status": "completed",
        "data": { "context": usage },
    })
}

/// Renders the read-only context-usage projection for the non-JSON terminal
/// surface. Byte figures are exact; token figures are visibly labeled as
/// estimates so the display never implies they are hard boundaries.
#[must_use]
pub fn render_context_usage(usage: &ContextUsage) -> String {
    let fill_pct = usage
        .used_bytes
        .checked_mul(100)
        .and_then(|scaled| scaled.checked_div(usage.request_budget_bytes))
        .unwrap_or(0);
    let mut lines = vec![
        format!(
            "context window: {} / {} bytes used ({}%)",
            usage.used_bytes, usage.request_budget_bytes, fill_pct
        ),
        format!("remaining: {} bytes", usage.remaining_bytes),
        format!(
            "estimated tokens: {} used / {} budget / {} remaining (bytes/token estimate, not metered)",
            usage.estimated_used_tokens,
            usage.estimated_budget_tokens,
            usage.estimated_remaining_tokens
        ),
        format!("discardable segments: {}", usage.discarded_segments),
        format!("compaction strategy: {:?}", usage.compaction_strategy),
    ];
    if usage.proactive_compaction_due {
        lines.push(format!(
            "proactive compaction threshold reached ({}% trigger ratio)",
            usage.trigger_ratio
        ));
    }
    lines.join("\n")
}

/// JSON envelope for the idle-only manual compact operation. The empty-state
/// is reported as `status:"noop"` (not an error) because an explicit compact
/// against an already-small session is a successful, idempotent call.
#[must_use]
pub fn compact_envelope(result: &latte_core::ManualCompactionResult) -> Value {
    let status = match result.state {
        latte_core::ManualCompactionState::Compacted { .. } => "completed",
        latte_core::ManualCompactionState::NothingToCompact { .. } => "noop",
    };
    json!({
        "version": 2,
        "status": status,
        "data": { "compact": result.state },
    })
}

/// Renders the manual compact result for the non-JSON terminal surface.
#[must_use]
pub fn render_compact(result: &latte_core::ManualCompactionResult) -> String {
    use latte_core::{
        ManualCompactionIdleReason as Reason, ManualCompactionState, ManualCompactionTier as Tier,
    };
    match result.state {
        ManualCompactionState::Compacted {
            tier,
            session_revision,
        } => {
            let how = match tier {
                Tier::Elided => {
                    "elided older tool results into deterministic skeletons (no model request)"
                }
                Tier::Summarized => "summarized older history",
            };
            format!("compacted history ({how}); session revision {session_revision}")
        }
        ManualCompactionState::NothingToCompact { reason } => {
            let why = match reason {
                Reason::Empty => "session has no conversation history yet",
                Reason::Disabled => "compaction is disabled in the resolved profile",
                Reason::BreakerTripped => {
                    "compaction is temporarily unavailable after repeated \
                    summary failures (restart resets it)"
                }
                Reason::NothingToCompress => "history is below the smallest compaction boundary",
            };
            format!("nothing to compact: {why}")
        }
    }
}

#[must_use]
pub fn error_envelope(error: &ClientError) -> Value {
    json!({
        "version": 2,
        "status": "failed",
        "error": { "code": error.code(), "message": error.message() },
    })
}

// ---------------------------------------------------------------------------
// Server surface (trait: real HTTP impl below, scripted mock in tests)
// ---------------------------------------------------------------------------

/// The server surface the session commands drive. [`ServerClient`] is the
/// HTTP+SSE implementation; tests use a scripted mock.
pub trait SessionServer {
    /// Resolves (creating if needed) the workspace id for `root`.
    async fn resolve_workspace(&mut self, root: &Path) -> Result<String, ClientError>;
    /// Picks the default provider binding from the workspace catalog.
    async fn default_binding(&mut self, workspace_id: &str) -> Result<Value, ClientError>;
    /// Creates a session and starts its first turn. Returns the accepted
    /// revision.
    /// Creates a session with an optional initial permission mode and returns
    /// the accepted initial revision.
    #[allow(clippy::too_many_arguments)]
    async fn create_session_with_mode(
        &mut self,
        workspace_id: &str,
        session_id: SessionId,
        command_id: SessionCommandId,
        prompt: &str,
        focus: Option<&Path>,
        binding: &Value,
        permission_mode: Option<latte_core::PermissionMode>,
    ) -> Result<u64, ClientError>;
    /// Appends a follow-up turn with an optional permission mode override.
    /// Returns the accepted revision and the workspace id that owns the session.
    async fn follow_up_with_mode(
        &mut self,
        session_id: &SessionId,
        command_id: &SessionCommandId,
        expected_revision: u64,
        prompt: &str,
        permission_mode: Option<latte_core::PermissionMode>,
    ) -> Result<(u64, String), ClientError>;
    /// Fetches the authoritative session snapshot.
    async fn snapshot(&mut self, session_id: &SessionId) -> Result<SessionSnapshot, ClientError>;
    /// Fetches the read-only context-usage projection for one session.
    async fn context_usage(&mut self, session_id: &SessionId) -> Result<ContextUsage, ClientError>;
    /// Forces the idle-only manual compaction of one session.
    async fn compact_session(
        &mut self,
        session_id: &SessionId,
    ) -> Result<latte_core::ManualCompactionResult, ClientError>;
    /// Lists the workspace's durable sessions.
    async fn list_sessions(
        &mut self,
        workspace_id: &str,
    ) -> Result<Vec<SessionSnapshot>, ClientError>;
    /// Requests cancellation of the active turn.
    async fn cancel(
        &mut self,
        session_id: &SessionId,
        session_revision: u64,
        turn_revision: u64,
    ) -> Result<(), ClientError>;
    /// Opens the workspace event stream; subsequent
    /// [`next_event`](Self::next_event) calls read from it.
    async fn open_events(&mut self, workspace_id: &str) -> Result<(), ClientError>;
    /// Reads the next event, or `None` when the stream has ended.
    async fn next_event(&mut self) -> Result<Option<StreamEvent>, ClientError>;
}

// ---------------------------------------------------------------------------
// Orchestration
// ---------------------------------------------------------------------------

/// Creates a session and observes it to a terminal state, streaming progress
/// through `on_progress`. `cancel` resolves on local Ctrl+C.
#[cfg(test)]
pub async fn run_session(
    server: &mut impl SessionServer,
    root: &Path,
    prompt: &str,
    focus: Option<&Path>,
    on_progress: &mut impl FnMut(&str),
    cancel: impl std::future::Future<Output = ()>,
) -> Result<TurnResult, ClientError> {
    run_session_with_mode(server, root, prompt, focus, None, on_progress, cancel).await
}

/// Creates a session with an optional permission mode and observes it to a
/// terminal state.
pub async fn run_session_with_mode(
    server: &mut impl SessionServer,
    root: &Path,
    prompt: &str,
    focus: Option<&Path>,
    permission_mode: Option<latte_core::PermissionMode>,
    on_progress: &mut impl FnMut(&str),
    cancel: impl std::future::Future<Output = ()>,
) -> Result<TurnResult, ClientError> {
    let mut cancel = std::pin::pin!(cancel);
    let workspace_id = tokio::select! {
        result = server.resolve_workspace(root) => result?,
        () = &mut cancel => return Ok(TurnResult::Cancelled { snapshot: None }),
    };
    let binding = tokio::select! {
        result = server.default_binding(&workspace_id) => result?,
        () = &mut cancel => return Ok(TurnResult::Cancelled { snapshot: None }),
    };
    let session_id = SessionId::from_uuid(Uuid::now_v7());
    let command_id = SessionCommandId::from_uuid(Uuid::now_v7());
    let create_fut = server.create_session_with_mode(
        &workspace_id,
        session_id,
        command_id,
        prompt,
        focus,
        &binding,
        permission_mode,
    );
    tokio::select! {
        result = create_fut => result?,
        () = &mut cancel => {
            // The session may have been created server-side even though the
            // response hasn't arrived; best-effort cancel to avoid leaving
            // a background provider call.
            return Ok(cancel_session(server, &session_id).await);
        }
    };
    observe_session(server, &workspace_id, &session_id, on_progress, cancel).await
}

/// Appends a follow-up turn and observes the session to a terminal state.
#[cfg(test)]
pub async fn resume_session(
    server: &mut impl SessionServer,
    root: &Path,
    session_id: &str,
    prompt: &str,
    on_progress: &mut impl FnMut(&str),
    cancel: impl std::future::Future<Output = ()>,
) -> Result<TurnResult, ClientError> {
    resume_session_with_mode(server, root, session_id, prompt, None, on_progress, cancel).await
}

/// Appends a follow-up turn with an optional permission mode override and
/// observes the session to a terminal state.
pub async fn resume_session_with_mode(
    server: &mut impl SessionServer,
    root: &Path,
    session_id: &str,
    prompt: &str,
    permission_mode: Option<latte_core::PermissionMode>,
    on_progress: &mut impl FnMut(&str),
    cancel: impl std::future::Future<Output = ()>,
) -> Result<TurnResult, ClientError> {
    let mut cancel = std::pin::pin!(cancel);
    let _workspace_id = tokio::select! {
        result = server.resolve_workspace(root) => result?,
        () = &mut cancel => return Ok(TurnResult::Cancelled { snapshot: None }),
    };
    let session_id = parse_session_id(session_id)?;
    let snapshot = tokio::select! {
        result = server.snapshot(&session_id) => result?,
        () = &mut cancel => return Ok(cancel_session(server, &session_id).await),
    };
    // One stable command identity for the whole turn: every HTTP attempt of
    // this resume reuses it, so a crash-safe retry replays the acceptance
    // instead of appending a duplicate turn.
    let command_id = SessionCommandId::from_uuid(Uuid::now_v7());
    let follow_fut = server.follow_up_with_mode(
        &session_id,
        &command_id,
        snapshot.session_revision,
        prompt,
        permission_mode,
    );
    let (_, event_workspace_id) = tokio::select! {
        result = follow_fut => result?,
        () = &mut cancel => return Ok(cancel_session(server, &session_id).await),
    };
    observe_session(
        server,
        &event_workspace_id,
        &session_id,
        on_progress,
        cancel,
    )
    .await
}

/// Observes a session to a terminal state: unconditional snapshot resync on
/// (re)connect (§8.1), progress streamed, Ctrl+C mapped to cancel.
async fn observe_session(
    server: &mut impl SessionServer,
    workspace_id: &str,
    session_id: &SessionId,
    on_progress: &mut impl FnMut(&str),
    cancel: impl std::future::Future<Output = ()>,
) -> Result<TurnResult, ClientError> {
    let mut cancel = std::pin::pin!(cancel);
    // Resync before subscribing: a fast turn may already be terminal.
    let pre_terminal = tokio::select! {
        result = check_terminal(server, session_id) => result?,
        () = &mut cancel => return Ok(cancel_session(server, session_id).await),
    };
    if let Some(result) = pre_terminal {
        return Ok(result);
    }
    tokio::select! {
        result = server.open_events(workspace_id) => result?,
        () = &mut cancel => return Ok(cancel_session(server, session_id).await),
    };
    // Unconditional resync after connecting (§8.1).
    let post_terminal = tokio::select! {
        result = check_terminal(server, session_id) => result?,
        () = &mut cancel => return Ok(cancel_session(server, session_id).await),
    };
    if let Some(result) = post_terminal {
        return Ok(result);
    }
    let session_id_str = session_id.to_string();
    loop {
        tokio::select! {
            () = &mut cancel => {
                return Ok(cancel_session(server, session_id).await);
            }
            event = server.next_event() => {
                // Both stream-end (Ok(None)) and read errors (Err) enter the
                // same reconnect path: resync, reconnect, resync (§8.1).
                // Errors from `open_events`/`snapshot` in the reconnect path
                // still propagate via `?`, so a down server exits cleanly.
                let event = event.unwrap_or_default();
                match event {
                    None => {
                        // Stream ended: resync, reconnect, resync. Every await
                        // in this window polls cancel so Ctrl+C returns 130
                        // promptly instead of waiting out the full reconnect
                        // sequence (including the 250ms backoff).
                        let reconnect_terminal = tokio::select! {
                            result = check_terminal(server, session_id) => result?,
                            () = &mut cancel => return Ok(cancel_session(server, session_id).await),
                        };
                        if let Some(result) = reconnect_terminal {
                            return Ok(result);
                        }
                        tokio::select! {
                            () = tokio::time::sleep(Duration::from_millis(250)) => {}
                            () = &mut cancel => return Ok(cancel_session(server, session_id).await),
                        }
                        tokio::select! {
                            result = server.open_events(workspace_id) => result?,
                            () = &mut cancel => return Ok(cancel_session(server, session_id).await),
                        };
                        let post_reconnect_terminal = tokio::select! {
                            result = check_terminal(server, session_id) => result?,
                            () = &mut cancel => return Ok(cancel_session(server, session_id).await),
                        };
                        if let Some(result) = post_reconnect_terminal {
                            return Ok(result);
                        }
                    }
                    Some(StreamEvent::Progress {
                        session_id,
                        progress,
                        ..
                    }) if session_id == session_id_str => {
                        if let Some(text) = render_progress(&progress) {
                            on_progress(&text);
                        }
                    }
                    Some(StreamEvent::Progress { .. }) => {
                        // Progress for another session in the same workspace.
                    }
                    Some(
                        StreamEvent::SessionChanged { .. }
                        | StreamEvent::QueueStatus { .. }
                        | StreamEvent::ResyncRequired,
                    ) => {
                        let changed_terminal = tokio::select! {
                            result = check_terminal(server, session_id) => result?,
                            () = &mut cancel => return Ok(cancel_session(server, session_id).await),
                        };
                        if let Some(result) = changed_terminal {
                            return Ok(result);
                        }
                    }
                }
            }
        }
    }
}

async fn check_terminal(
    server: &mut impl SessionServer,
    session_id: &SessionId,
) -> Result<Option<TurnResult>, ClientError> {
    let snapshot = server.snapshot(session_id).await?;
    Ok(classify(&snapshot).map(|outcome| TurnResult::Terminal { snapshot, outcome }))
}

async fn cancel_session(server: &mut impl SessionServer, session_id: &SessionId) -> TurnResult {
    let snapshot = server.snapshot(session_id).await.ok();
    if let Some(snapshot) = &snapshot {
        let turn_revision = latest_turn(snapshot).map_or(0, |turn| turn.turn_revision);
        let _ = server
            .cancel(session_id, snapshot.session_revision, turn_revision)
            .await;
    }
    TurnResult::Cancelled { snapshot }
}

// ---------------------------------------------------------------------------
// Embedded server
// ---------------------------------------------------------------------------

/// A server running inside the client process. The bearer token stays in
/// memory (nothing is written to disk); the listener binds a random loopback
/// port.
pub struct EmbeddedServer {
    base_url: String,
    token: String,
    shutdown: Option<tokio::sync::watch::Sender<bool>>,
    handle: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

impl EmbeddedServer {
    /// Builds the server state and starts serving on `127.0.0.1:0`.
    ///
    /// # Errors
    /// Propagates setup failures (configuration, storage, bind) as classified
    /// client errors.
    pub async fn start(root: &Path, storage_home: &Path) -> Result<Self, ClientError> {
        let (state, token, _token_path) = prepare_server(root, storage_home).map_err(|error| {
            // Configuration failures stay usage errors (exit 2); storage/engine
            // failures are internal (exit 70), matching the standalone `serve`
            // command's `exit_for_setup` mapping.
            if error.code == "usage" {
                ClientError::Usage(error.message)
            } else {
                ClientError::Internal(format!("server setup: {}", error.message))
            }
        })?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|error| {
                ClientError::Internal(format!("cannot bind loopback port: {error}"))
            })?;
        let port = listener
            .local_addr()
            .map_err(|error| ClientError::Internal(error.to_string()))?
            .port();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let shutdown = async move {
            let _ = shutdown_rx.wait_for(|stop| *stop).await;
        };
        let handle = tokio::spawn(latte_server::serve_with_shutdown(state, listener, shutdown));
        Ok(Self {
            base_url: format!("http://127.0.0.1:{port}"),
            token,
            shutdown: Some(shutdown_tx),
            handle: Some(handle),
        })
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Signals the embedded server to stop and waits for the port to release.
    pub async fn shutdown(mut self) {
        self.signal_shutdown();
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }

    fn signal_shutdown(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(true);
        }
    }
}

impl Drop for EmbeddedServer {
    fn drop(&mut self) {
        // Backstop for forgotten shutdowns: signal the server so it cannot
        // outlive the process. The explicit `shutdown` path additionally waits
        // for the task and port release.
        self.signal_shutdown();
    }
}

/// Connects to a standalone server or starts an embedded one, returning the
/// client and the embedded server handle (when embedded).
///
/// # Errors
/// Returns [`ClientError::Usage`] for missing tokens/configuration and
/// [`ClientError::Unreachable`] when the server cannot be contacted.
pub async fn connect(
    server: Option<String>,
    token: Option<String>,
    root: &Path,
    storage_home: &Path,
) -> Result<(ServerClient, Option<EmbeddedServer>), ClientError> {
    let Some(url) = server else {
        let embedded = EmbeddedServer::start(root, storage_home).await?;
        let client = ServerClient::new(
            embedded.base_url().to_string(),
            embedded.token().to_string(),
        );
        return Ok((client, Some(embedded)));
    };
    let token = resolve_remote_token(token, storage_home)?;
    let client = ServerClient::new(url.trim_end_matches('/').to_string(), token);
    client.health_check().await?;
    Ok((client, None))
}

fn resolve_remote_token(
    explicit: Option<String>,
    storage_home: &Path,
) -> Result<String, ClientError> {
    if let Some(token) = explicit {
        return Ok(token);
    }
    let path = storage_home.join("server.token");
    std::fs::read_to_string(&path)
        .map(|token| token.trim().to_string())
        .map_err(|_| {
            ClientError::Usage(format!(
                "no token: pass --token or start a server that writes {}",
                path.display()
            ))
        })
}

// ---------------------------------------------------------------------------
// HTTP client
// ---------------------------------------------------------------------------

type ByteStream =
    std::pin::Pin<Box<dyn futures::Stream<Item = reqwest::Result<bytes::Bytes>> + Send>>;

struct EventStream {
    stream: ByteStream,
    buf: Vec<u8>,
    decoder: SseDecoder,
    done: bool,
}

impl EventStream {
    /// Drains all complete lines from the buffer, feeding the decoder.
    fn drain_lines(&mut self) -> Result<Option<StreamEvent>, ClientError> {
        loop {
            let Some(newline) = self.buf.iter().position(|&byte| byte == b'\n') else {
                return Ok(None);
            };
            let line_bytes: Vec<u8> = self.buf[..newline].to_vec();
            self.buf.drain(..=newline);
            let line = String::from_utf8(line_bytes).map_err(|error| {
                ClientError::Unclassified(format!("invalid UTF-8 in SSE: {error}"))
            })?;
            if let Some(event) = self.decoder.line(line.trim_end_matches('\r')) {
                return Ok(Some(event));
            }
        }
    }
}

/// A cloneable handle for making HTTP calls to the server.
///
/// This is the lightweight, cloneable counterpart to [`ServerClient`].
/// It holds only the HTTP client + connection details (no SSE state),
/// so it can be shared across tasks (e.g. TUI action dispatch + projection).
#[derive(Clone)]
pub struct ServerHandle {
    http: reqwest::Client,
    /// Long-turn HTTP client (connect timeout only, no 30s total request timeout)
    /// for synchronous turn-resuming / provider-calling endpoints
    /// (`resolve_permission`, `provide_input`, `compact_session`), whose execution
    /// legitimately spans full tool timeouts (`<= 600s`) and multi-round LLM turns.
    turn_http: reqwest::Client,
    base_url: String,
    token: String,
}

impl ServerHandle {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    async fn get(&self, path: &str) -> Result<Value, ClientError> {
        let response = self
            .http
            .get(self.url(path))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(network)?;
        Self::json(response).await
    }

    async fn post(
        &self,
        path: &str,
        body: Value,
        idempotency_key: Option<&str>,
    ) -> Result<Value, ClientError> {
        let mut request = self
            .http
            .post(self.url(path))
            .bearer_auth(&self.token)
            .json(&body);
        if let Some(key) = idempotency_key {
            request = request.header("Idempotency-Key", key);
        }
        let response = request.send().await.map_err(network)?;
        Self::json(response).await
    }

    async fn post_long_turn(&self, path: &str, body: Value) -> Result<Value, ClientError> {
        let response = self
            .turn_http
            .post(self.url(path))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .map_err(network)?;
        Self::json(response).await
    }

    async fn patch(&self, path: &str, body: Value) -> Result<Value, ClientError> {
        let response = self
            .http
            .patch(self.url(path))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .map_err(network)?;
        Self::json(response).await
    }

    async fn json(response: reqwest::Response) -> Result<Value, ClientError> {
        let status = response.status();
        let bytes = response.bytes().await.map_err(|error| {
            ClientError::Unclassified(format!("cannot read response body: {error}"))
        })?;
        if status.is_success() {
            if bytes.is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_slice(&bytes).map_err(|error| {
                ClientError::Unclassified(format!("invalid JSON from server: {error}"))
            });
        }
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Err(map_error_status(status, &value))
    }

    // -- TUI operations (inherent async methods) -----------------------------

    /// Resolves (creating if needed) the workspace id for `root`.
    pub async fn resolve_workspace_id(&self, root: &Path) -> Result<String, ClientError> {
        let value = self
            .post("/v1/workspaces", json!({ "path": root }), None)
            .await?;
        value
            .get("workspace_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                ClientError::Unclassified("workspace response missing workspace_id".into())
            })
    }

    /// Maximum number of cursor pages a single list call will fetch. The
    /// server caps each page at 200 sessions, so this bounds one call to
    /// 12,800 sessions and guards against a cursor chain that never
    /// terminates.
    const MAX_SESSION_PAGES: usize = 64;

    /// Fetches every page of a cursor-paged `sessions` endpoint, following
    /// `next_cursor` until the server reports no more pages. `base_path` must
    /// not already carry a `cursor` parameter. `what` labels the item kind in
    /// deserialization errors.
    async fn fetch_all_sessions<T: serde::de::DeserializeOwned>(
        &self,
        base_path: &str,
        what: &str,
    ) -> Result<Vec<T>, ClientError> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..Self::MAX_SESSION_PAGES {
            let path = match &cursor {
                None => base_path.to_owned(),
                Some(cursor) => {
                    let separator = if base_path.contains('?') { '&' } else { '?' };
                    format!(
                        "{base_path}{separator}cursor={}",
                        urlencoding::encode(cursor)
                    )
                }
            };
            let value = self.get(&path).await?;
            let sessions = value.get("sessions").cloned().unwrap_or_else(|| json!([]));
            all.extend(
                serde_json::from_value::<Vec<T>>(sessions).map_err(|error| {
                    ClientError::Unclassified(format!("invalid {what}: {error}"))
                })?,
            );
            match value.get("next_cursor").and_then(Value::as_str) {
                None => return Ok(all),
                Some(next) => cursor = Some(next.to_owned()),
            }
        }
        Err(ClientError::Unclassified(format!(
            "session listing exceeded {} pages",
            Self::MAX_SESSION_PAGES
        )))
    }

    /// Lists all durable sessions in the workspace, following cursor
    /// pagination until every page has been fetched.
    pub async fn list_sessions(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<SessionSnapshot>, ClientError> {
        self.fetch_all_sessions(
            &format!("/v1/workspaces/{workspace_id}/sessions?limit=200"),
            "sessions list",
        )
        .await
    }

    /// Fetches the authoritative snapshot for one session.
    pub async fn snapshot(&self, session_id: &SessionId) -> Result<SessionSnapshot, ClientError> {
        let value = self.get(&format!("/v1/sessions/{session_id}")).await?;
        let snapshot = value.get("snapshot").cloned().ok_or_else(|| {
            ClientError::Unclassified("snapshot response missing snapshot".into())
        })?;
        serde_json::from_value(snapshot)
            .map_err(|error| ClientError::Unclassified(format!("invalid snapshot: {error}")))
    }

    /// Fetches a session snapshot, returning `None` if the session does not exist.
    pub async fn try_snapshot(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionSnapshot>, ClientError> {
        match self.snapshot(session_id).await {
            Ok(snapshot) => Ok(Some(snapshot)),
            Err(ClientError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Fetches the read-only context-usage projection for one session: exact
    /// bytes used/remaining, display token estimates, the discardable segment
    /// count, and the proactive-compaction flag under the resolved profile.
    pub async fn context_usage(&self, session_id: &SessionId) -> Result<ContextUsage, ClientError> {
        let value = self
            .get(&format!("/v1/sessions/{session_id}/context"))
            .await?;
        let usage = value
            .get("usage")
            .cloned()
            .ok_or_else(|| ClientError::Unclassified("context response missing usage".into()))?;
        serde_json::from_value(usage)
            .map_err(|error| ClientError::Unclassified(format!("invalid context usage: {error}")))
    }

    /// Drives the idle-only manual compact operation. The endpoint is
    /// idempotent at the snapshot level: calling it on an already compact
    /// session returns a `nothing_to_compact` state instead of an error.
    pub async fn compact_session(
        &self,
        session_id: &SessionId,
    ) -> Result<latte_core::ManualCompactionResult, ClientError> {
        let value = self
            .post_long_turn(&format!("/v1/sessions/{session_id}/compact"), json!({}))
            .await?;
        let snapshot = value
            .get("snapshot")
            .cloned()
            .ok_or_else(|| ClientError::Unclassified("compact response missing snapshot".into()))?;
        let state = value
            .get("state")
            .cloned()
            .ok_or_else(|| ClientError::Unclassified("compact response missing state".into()))?;
        Ok(latte_core::ManualCompactionResult {
            snapshot: serde_json::from_value(snapshot)
                .map_err(|error| ClientError::Unclassified(format!("invalid snapshot: {error}")))?,
            state: serde_json::from_value(state).map_err(|error| {
                ClientError::Unclassified(format!("invalid compact state: {error}"))
            })?,
        })
    }

    /// Creates a session with an optional initial permission mode and starts
    /// its first turn.
    pub async fn create_session_with_mode(
        &self,
        workspace_id: &str,
        session_id: SessionId,
        command_id: SessionCommandId,
        prompt: &str,
        binding: &Value,
        permission_mode: Option<latte_core::PermissionMode>,
    ) -> Result<u64, ClientError> {
        let mut body = json!({
            "session_id": session_id.to_string(),
            "command_id": command_id.to_string(),
            "prompt": prompt,
            "binding": binding,
        });
        if let Some(mode) = permission_mode
            && let Some(object) = body.as_object_mut()
        {
            object.insert("permission_mode".into(), json!(mode));
        }
        let value = self
            .post(
                &format!("/v1/workspaces/{workspace_id}/sessions"),
                body,
                Some(&command_id.to_string()),
            )
            .await?;
        value
            .get("accepted_revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                ClientError::Unclassified("create response missing accepted_revision".into())
            })
    }

    /// Updates a session's durable permission mode with an optional server-owned
    /// version CAS fence, returning the transaction's committed
    /// `(permission_mode, permission_mode_version)`.
    pub async fn set_permission_mode_versioned(
        &self,
        session_id: &SessionId,
        permission_mode: latte_core::PermissionMode,
        expected_permission_mode_version: Option<u64>,
    ) -> Result<(latte_core::PermissionMode, u64), ClientError> {
        let mut body = json!({ "permission_mode": permission_mode });
        if let Some(version) = expected_permission_mode_version
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("expected_permission_mode_version".into(), json!(version));
        }
        let value = self
            .post(
                &format!("/v1/sessions/{session_id}/permission-mode"),
                body,
                None,
            )
            .await?;
        let confirmed_mode = value
            .get("permission_mode")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ClientError::Unclassified("permission-mode response missing permission_mode".into())
            })
            .and_then(|raw| {
                latte_core::PermissionMode::parse_mode(raw).map_err(ClientError::Unclassified)
            })?;
        let confirmed_version = value
            .get("permission_mode_version")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                ClientError::Unclassified(
                    "permission-mode response missing permission_mode_version".into(),
                )
            })?;
        Ok((confirmed_mode, confirmed_version))
    }

    /// Appends a follow-up turn while atomically verifying that the server's
    /// durable permission mode matches `expected_permission_mode` when provided.
    pub async fn follow_up(
        &self,
        session_id: &SessionId,
        command_id: &SessionCommandId,
        expected_revision: u64,
        prompt: &str,
        expected_permission_mode: Option<latte_core::PermissionMode>,
    ) -> Result<(), ClientError> {
        let mut body = json!({
            "command_id": command_id.to_string(),
            "prompt": prompt,
            "expected_session_revision": expected_revision,
        });
        if let Some(expected_mode) = expected_permission_mode
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("expected_permission_mode".into(), json!(expected_mode));
        }
        self.post(
            &format!("/v1/sessions/{session_id}/follow-up"),
            body,
            Some(&command_id.to_string()),
        )
        .await?;
        Ok(())
    }

    /// Requests cancellation of the active turn.
    pub async fn cancel(
        &self,
        session_id: &SessionId,
        session_revision: u64,
        turn_revision: u64,
    ) -> Result<(), ClientError> {
        let body = json!({
            "expected_session_revision": session_revision,
            "expected_turn_revision": turn_revision,
        });
        self.post(&format!("/v1/sessions/{session_id}/cancel"), body, None)
            .await?;
        Ok(())
    }

    /// Renames a session.
    pub async fn rename_session(
        &self,
        session_id: &SessionId,
        title: &str,
    ) -> Result<(), ClientError> {
        self.patch(
            &format!("/v1/sessions/{session_id}"),
            json!({ "title": title }),
        )
        .await?;
        Ok(())
    }

    /// Forks a session. Returns the new fork's session id.
    pub async fn fork_session(
        &self,
        session_id: &SessionId,
        title: Option<&str>,
    ) -> Result<SessionId, ClientError> {
        let body = match title {
            Some(title) => json!({ "title": title }),
            None => json!({}),
        };
        let value = self
            .post(&format!("/v1/sessions/{session_id}/fork"), body, None)
            .await?;
        let snapshot = value
            .get("snapshot")
            .ok_or_else(|| ClientError::Unclassified("fork response missing snapshot".into()))?;
        let session_id = snapshot
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(|| ClientError::Unclassified("fork snapshot missing session_id".into()))?;
        parse_session_id(session_id)
    }

    /// Switches the model binding for a session.
    pub async fn switch_model(
        &self,
        session_id: &SessionId,
        expected_revision: u64,
        binding: &Value,
    ) -> Result<(), ClientError> {
        let body = json!({
            "binding": binding,
            "expected_session_revision": expected_revision,
        });
        self.post(&format!("/v1/sessions/{session_id}/model"), body, None)
            .await?;
        Ok(())
    }

    #[cfg(test)]
    pub async fn queue_follow_up(
        &self,
        session_id: &SessionId,
        prompt: &str,
        expected_permission_mode: Option<latte_core::PermissionMode>,
    ) -> Result<(Option<String>, u64), ClientError> {
        self.queue_follow_up_with_id(session_id, None, prompt, expected_permission_mode)
            .await
    }

    /// Queues a follow-up prompt with an optional client-generated `queue_id` so
    /// retries after a lost `202` response deduplicate idempotently on v2 servers.
    /// Older v1 servers returning `202 {"position": n}` without `queue_id` map
    /// cleanly to `Ok((None, position))`.
    pub async fn queue_follow_up_with_id(
        &self,
        session_id: &SessionId,
        queue_id: Option<&str>,
        prompt: &str,
        expected_permission_mode: Option<latte_core::PermissionMode>,
    ) -> Result<(Option<String>, u64), ClientError> {
        let mut body = json!({ "prompt": prompt });
        if let Some(qid) = queue_id
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("queue_id".into(), json!(qid));
        }
        if let Some(expected_mode) = expected_permission_mode
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("expected_permission_mode".into(), json!(expected_mode));
        }
        let value = self
            .post(&format!("/v1/sessions/{session_id}/queue"), body, queue_id)
            .await?;
        let queue_id = match value.get("queue_id") {
            None | Some(Value::Null) => None,
            Some(raw) => Some(
                raw.as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        ClientError::Unclassified("queue response invalid queue_id".into())
                    })?
                    .to_owned(),
            ),
        };
        let position = value
            .get("position")
            .and_then(Value::as_u64)
            .ok_or_else(|| ClientError::Unclassified("queue response missing position".into()))?;
        Ok((queue_id, position))
    }

    /// Queries the authoritative status of a queued follow-up item by `queue_id`.
    pub async fn queued_follow_up_status(
        &self,
        session_id: &SessionId,
        queue_id: &str,
    ) -> Result<latte_core::QueuedFollowUpStatus, ClientError> {
        let value = self
            .get(&format!("/v1/sessions/{session_id}/queue/{queue_id}"))
            .await?;
        serde_json::from_value(value)
            .map_err(|err| ClientError::Unclassified(format!("invalid queue status: {err}")))
    }

    /// Provides input for a waiting-input session.
    pub async fn provide_input(
        &self,
        session_id: &SessionId,
        session_revision: u64,
        turn_revision: u64,
        request_id: &str,
        value: &str,
    ) -> Result<(), ClientError> {
        let body = json!({
            "request_id": request_id,
            "value": value,
            "expected_session_revision": session_revision,
            "expected_turn_revision": turn_revision,
        });
        let resp = self
            .post_long_turn(&format!("/v1/sessions/{session_id}/input"), body)
            .await?;
        if let Some(snapshot) = resp
            .get("snapshot")
            .and_then(|raw| serde_json::from_value::<SessionSnapshot>(raw.clone()).ok())
            && !snapshot.transcript.has_more
            && let Some(turn) = snapshot.turns.last()
            && matches!(
                turn.status,
                latte_core::SessionTurnStatus::Failed | latte_core::SessionTurnStatus::Interrupted
            )
            && !snapshot.transcript.entries.iter().any(|entry| {
                entry.kind == latte_core::TranscriptKind::User
                    && entry.source_key == format!("{}:input:{request_id}:card", turn.turn_id)
            })
        {
            return Err(ClientError::Conflict(
                "turn cancelled before input was committed".into(),
            ));
        }
        Ok(())
    }

    /// Resolves a pending permission request.
    pub async fn resolve_permission(
        &self,
        session_id: &SessionId,
        session_revision: u64,
        turn_revision: u64,
        request_id: &str,
        allow: bool,
    ) -> Result<(), ClientError> {
        let body = json!({
            "allow": allow,
            "expected_session_revision": session_revision,
            "expected_turn_revision": turn_revision,
        });
        self.post_long_turn(
            &format!("/v1/sessions/{session_id}/permissions/{request_id}"),
            body,
        )
        .await?;
        Ok(())
    }

    /// Reconciles an unknown effect (aborts the child process).
    pub async fn reconcile_effect(
        &self,
        session_id: &SessionId,
        effect_id: &str,
    ) -> Result<(), ClientError> {
        self.post(
            &format!("/v1/sessions/{session_id}/effects/{effect_id}/reconcile"),
            json!({}),
            None,
        )
        .await?;
        Ok(())
    }

    /// Fetches up to `limit` earlier transcript entries strictly older than
    /// `before_sequence` for upward TUI history pagination.
    pub async fn transcript_before(
        &self,
        session_id: &SessionId,
        before_sequence: u64,
        limit: usize,
    ) -> Result<latte_core::TranscriptPage, ClientError> {
        let value = self
            .get(&format!(
                "/v1/sessions/{session_id}/transcript?before={before_sequence}&limit={limit}"
            ))
            .await?;
        serde_json::from_value(value).map_err(|err| {
            ClientError::Unclassified(format!("invalid transcript page response: {err}"))
        })
    }

    /// Searches sessions by title or ID fragment, following cursor pagination
    /// until every page has been fetched.
    pub async fn search_sessions(
        &self,
        workspace_id: &str,
        query: &str,
    ) -> Result<Vec<SessionSummary>, ClientError> {
        self.fetch_all_sessions(
            &format!(
                "/v1/workspaces/{workspace_id}/sessions/search?q={}&limit=200",
                urlencoding::encode(query)
            ),
            "search results",
        )
        .await
    }

    /// Finds sessions whose title exactly matches `title`, following cursor
    /// pagination until every page has been fetched. Uses the server's
    /// exact-title index.
    pub async fn find_sessions_by_exact_title(
        &self,
        workspace_id: &str,
        title: &str,
    ) -> Result<Vec<SessionSummary>, ClientError> {
        self.fetch_all_sessions(
            &format!(
                "/v1/workspaces/{workspace_id}/sessions/exact-title?q={}&limit=200",
                urlencoding::encode(title)
            ),
            "exact-title results",
        )
        .await
    }

    /// Returns the full binding catalog for the workspace.
    pub async fn bindings_catalog(&self, workspace_id: &str) -> Result<Vec<Value>, ClientError> {
        let value = self
            .get(&format!("/v1/workspaces/{workspace_id}/bindings"))
            .await?;
        let bindings = value
            .get("bindings")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                ClientError::Unclassified("bindings response missing bindings".into())
            })?;
        Ok(bindings.clone())
    }
}

/// The HTTP+SSE implementation of [`SessionServer`].
///
/// Two reqwest clients are used: `http` for REST calls (30s total timeout)
/// and `sse_http` for the long-lived SSE stream (connect timeout only, no
/// total timeout — healthy streams must not be forcibly closed; §8.3).
pub struct ServerClient {
    handle: ServerHandle,
    sse_http: reqwest::Client,
    workspace_id: Option<String>,
    events: Option<EventStream>,
}

impl ServerClient {
    #[must_use]
    pub fn new(base_url: String, token: String) -> Self {
        Self::with_rest_timeout(base_url, token, Duration::from_secs(30))
    }

    /// Constructs a client with a custom REST timeout. Production uses
    /// [`Self::new`] (30s); tests inject a smaller value to verify that the
    /// SSE stream is not subject to the REST client's total timeout.
    #[must_use]
    fn with_rest_timeout(base_url: String, token: String, rest_timeout: Duration) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(rest_timeout)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        // Long-lived client: connect timeout + TCP keepalive only, NO 30s total
        // request timeout. Shared by the SSE stream (whose per-read idle timeout
        // is enforced in `next_event`, §8.1) and synchronous turn-executing
        // endpoints (`resolve_permission`, `provide_input`, `compact_session`).
        let sse_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .tcp_keepalive(Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            handle: ServerHandle {
                http,
                turn_http: sse_http.clone(),
                base_url,
                token,
            },
            sse_http,
            workspace_id: None,
            events: None,
        }
    }

    /// Returns a cloneable handle for making HTTP calls without SSE state.
    #[must_use]
    pub fn handle(&self) -> ServerHandle {
        self.handle.clone()
    }

    fn url(&self, path: &str) -> String {
        self.handle.url(path)
    }

    async fn health_check(&self) -> Result<(), ClientError> {
        let response = self
            .handle
            .http
            .get(self.url("/health"))
            .send()
            .await
            .map_err(network)?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(ClientError::Unreachable(format!(
                "health check failed: {}",
                response.status()
            )))
        }
    }

    async fn get(&self, path: &str) -> Result<Value, ClientError> {
        self.handle.get(path).await
    }

    async fn post(
        &self,
        path: &str,
        body: Value,
        idempotency_key: Option<&str>,
    ) -> Result<Value, ClientError> {
        self.handle.post(path, body, idempotency_key).await
    }
}

impl SessionServer for ServerClient {
    async fn resolve_workspace(&mut self, root: &Path) -> Result<String, ClientError> {
        if let Some(id) = &self.workspace_id {
            return Ok(id.clone());
        }
        let value = self
            .post("/v1/workspaces", json!({ "path": root }), None)
            .await?;
        let id = value
            .get("workspace_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ClientError::Unclassified("workspace response missing workspace_id".into())
            })?
            .to_string();
        self.workspace_id = Some(id.clone());
        Ok(id)
    }

    async fn default_binding(&mut self, workspace_id: &str) -> Result<Value, ClientError> {
        let value = self
            .get(&format!("/v1/workspaces/{workspace_id}/bindings"))
            .await?;
        let bindings = value
            .get("bindings")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                ClientError::Unclassified("bindings response missing bindings".into())
            })?;
        let selected = bindings
            .iter()
            .find(|entry| {
                entry
                    .get("is_default")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            })
            .or_else(|| bindings.first())
            .ok_or_else(|| {
                ClientError::Usage(
                    "no provider models configured; set default_model and at least one provider model"
                        .into(),
                )
            })?;
        selected
            .get("binding")
            .cloned()
            .ok_or_else(|| ClientError::Unclassified("binding entry missing binding".into()))
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_session_with_mode(
        &mut self,
        workspace_id: &str,
        session_id: SessionId,
        command_id: SessionCommandId,
        prompt: &str,
        focus: Option<&Path>,
        binding: &Value,
        permission_mode: Option<latte_core::PermissionMode>,
    ) -> Result<u64, ClientError> {
        let mut body = json!({
            "session_id": session_id.to_string(),
            "command_id": command_id.to_string(),
            "prompt": prompt,
            "binding": binding,
            "focus": focus.map(|path| path.display().to_string()),
        });
        if let Some(mode) = permission_mode
            && let Some(object) = body.as_object_mut()
        {
            object.insert("permission_mode".into(), json!(mode));
        }
        let value = self
            .post(
                &format!("/v1/workspaces/{workspace_id}/sessions"),
                body,
                Some(&command_id.to_string()),
            )
            .await?;
        value
            .get("accepted_revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                ClientError::Unclassified("create response missing accepted_revision".into())
            })
    }

    async fn follow_up_with_mode(
        &mut self,
        session_id: &SessionId,
        command_id: &SessionCommandId,
        expected_revision: u64,
        prompt: &str,
        permission_mode: Option<latte_core::PermissionMode>,
    ) -> Result<(u64, String), ClientError> {
        let mut body = json!({
            "command_id": command_id.to_string(),
            "prompt": prompt,
            "expected_session_revision": expected_revision,
        });
        if let Some(mode) = permission_mode
            && let Some(object) = body.as_object_mut()
        {
            object.insert("permission_mode".into(), json!(mode));
        }
        // Follow-up is a durable mutation: the stable command_id doubles as
        // the Idempotency-Key so a timeout/retry replays instead of
        // appending a duplicate turn.
        let value = self
            .post(
                &format!("/v1/sessions/{session_id}/follow-up"),
                body,
                Some(&command_id.to_string()),
            )
            .await?;
        let revision = value
            .get("accepted_revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                ClientError::Unclassified("follow-up response missing accepted_revision".into())
            })?;
        let workspace_id = value
            .get("workspace_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                ClientError::Unclassified("follow-up response missing workspace_id".into())
            })?;
        Ok((revision, workspace_id))
    }

    async fn snapshot(&mut self, session_id: &SessionId) -> Result<SessionSnapshot, ClientError> {
        let value = self.get(&format!("/v1/sessions/{session_id}")).await?;
        let snapshot = value.get("snapshot").cloned().ok_or_else(|| {
            ClientError::Unclassified("snapshot response missing snapshot".into())
        })?;
        serde_json::from_value(snapshot)
            .map_err(|error| ClientError::Unclassified(format!("invalid snapshot: {error}")))
    }

    async fn context_usage(&mut self, session_id: &SessionId) -> Result<ContextUsage, ClientError> {
        self.handle.context_usage(session_id).await
    }

    async fn compact_session(
        &mut self,
        session_id: &SessionId,
    ) -> Result<latte_core::ManualCompactionResult, ClientError> {
        self.handle.compact_session(session_id).await
    }

    async fn list_sessions(
        &mut self,
        workspace_id: &str,
    ) -> Result<Vec<SessionSnapshot>, ClientError> {
        // Follow cursor pagination so sessions beyond the first page are not
        // silently dropped (regression guard: clients must honor next_cursor).
        self.handle
            .fetch_all_sessions(
                &format!("/v1/workspaces/{workspace_id}/sessions?limit=200"),
                "sessions list",
            )
            .await
    }

    async fn cancel(
        &mut self,
        session_id: &SessionId,
        session_revision: u64,
        turn_revision: u64,
    ) -> Result<(), ClientError> {
        let body = json!({
            "expected_session_revision": session_revision,
            "expected_turn_revision": turn_revision,
        });
        self.post(&format!("/v1/sessions/{session_id}/cancel"), body, None)
            .await?;
        Ok(())
    }

    async fn open_events(&mut self, workspace_id: &str) -> Result<(), ClientError> {
        // Uses the SSE-specific client (no total timeout): the stream is
        // long-lived and the 2s keepalive comments bound read latency.
        // Idle/read timeout is enforced per-read in `next_event` (§8.1).
        let response = self
            .sse_http
            .get(self.url(&format!("/v1/workspaces/{workspace_id}/events")))
            .bearer_auth(&self.handle.token)
            .send()
            .await
            .map_err(network)?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.json::<Value>().await.unwrap_or_default();
            return Err(map_error_status(status, &body));
        }
        self.events = Some(EventStream {
            stream: Box::pin(response.bytes_stream()),
            buf: Vec::new(),
            decoder: SseDecoder::default(),
            done: false,
        });
        Ok(())
    }

    async fn next_event(&mut self) -> Result<Option<StreamEvent>, ClientError> {
        let Some(events) = self.events.as_mut() else {
            return Err(ClientError::Unclassified("event stream not open".into()));
        };
        if events.done {
            return Ok(None);
        }
        loop {
            match events.drain_lines() {
                Ok(Some(event)) => return Ok(Some(event)),
                Ok(None) => {}
                Err(_) => {
                    // Malformed SSE: treat as stream-end so the observer
                    // reconnects and resyncs (§8.1) instead of exiting.
                    events.done = true;
                    return Ok(None);
                }
            }
            // Per-read idle timeout: 30s without bytes means the stream is
            // dead. Read errors, idle timeouts, and graceful stream end all
            // enter the reconnect path (Ok(None)) rather than propagating.
            if let Ok(Some(Ok(bytes))) =
                tokio::time::timeout(SSE_IDLE_TIMEOUT, events.stream.next()).await
            {
                events.buf.extend_from_slice(&bytes);
            } else {
                events.done = true;
                return events.drain_lines().map_or(Ok(None), Ok);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use latte_core::{
        SessionProviderBinding, SessionTurnSummary, TranscriptEntry, TranscriptEntryId,
        TranscriptPage, TurnId,
    };
    use std::sync::{Arc, Mutex};

    fn binding() -> SessionProviderBinding {
        SessionProviderBinding {
            binding_version: 1,
            provider_name: "main".into(),
            provider_type: "openai-chat".into(),
            protocol: "openai-chat".into(),
            model: "mock".into(),
            config_fingerprint: "cfg".into(),
            tools_fingerprint: "tools".into(),
            aliases: std::collections::BTreeMap::new(),
            credential_ref_id: "env:TEST_OPENAI_KEY".into(),
            data_scope_id: "main/mock".into(),
            credential_generation: 0,
        }
    }

    fn snapshot(lifecycle: SessionLifecycle, runs: Vec<SessionTurnSummary>) -> SessionSnapshot {
        SessionSnapshot {
            session_id: SessionId::from_uuid(Uuid::now_v7()),
            session_revision: 1,
            sequence: 0,
            lifecycle,
            permission_mode: latte_core::PermissionMode::Ask,
            permission_mode_version: 0,
            binding: binding(),
            latest_turn_id: runs.last().map(|run| run.turn_id),
            active_turn_id: None,
            pending: None,
            turns: runs,
            transcript: TranscriptPage {
                entries: Vec::new(),
                next_after: None,
                has_more: false,
            },
            focus: None,
        }
    }

    fn turn_summary(
        status: SessionTurnStatus,
        failure_code: Option<FailureCode>,
    ) -> SessionTurnSummary {
        SessionTurnSummary {
            turn_id: TurnId::from_uuid(Uuid::now_v7()),
            parent_turn_id: None,
            turn_ordinal: 1,
            status,
            turn_revision: 1,
            completed_at_ms: None,
            failure_code,
        }
    }

    // -- parsing -------------------------------------------------------------

    #[test]
    fn parses_every_command_shape() {
        let args = |values: &[&str]| values.iter().map(ToString::to_string).collect::<Vec<_>>();
        let parsed = parse_session_command(&args(&["run", "fix", "it"])).unwrap();
        assert_eq!(
            parsed.command,
            SessionCommand::Run {
                prompt: "fix it".into(),
                focus: None
            }
        );
        assert!(!parsed.json);
        let parsed = parse_session_command(&args(&[
            "run",
            "--focus",
            "src/lib.rs",
            "--json",
            "--server",
            "http://127.0.0.1:9",
            "fix",
            "it",
        ]))
        .unwrap();
        assert_eq!(
            parsed.command,
            SessionCommand::Run {
                prompt: "fix it".into(),
                focus: Some(PathBuf::from("src/lib.rs"))
            }
        );
        assert!(parsed.json);
        assert_eq!(parsed.server.as_deref(), Some("http://127.0.0.1:9"));
        let parsed = parse_session_command(&args(&["list", "--json"])).unwrap();
        assert_eq!(parsed.command, SessionCommand::List);
        assert!(parsed.json);
        let id = "01900000-0000-7000-8000-000000000001";
        let parsed = parse_session_command(&args(&["show", id, "--token", "secret"])).unwrap();
        assert_eq!(
            parsed.command,
            SessionCommand::Show {
                session_id: id.into()
            }
        );
        assert_eq!(parsed.token.as_deref(), Some("secret"));
        let parsed = parse_session_command(&args(&["resume", id, "continue", "please"])).unwrap();
        assert_eq!(
            parsed.command,
            SessionCommand::Resume {
                session_id: id.into(),
                prompt: "continue please".into()
            }
        );
    }

    #[test]
    fn rejects_bad_command_shapes() {
        let args = |values: &[&str]| values.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert!(parse_session_command(&args(&[])).is_err());
        assert!(parse_session_command(&args(&["wat"])).is_err());
        assert!(parse_session_command(&args(&["run"])).is_err());
        assert!(parse_session_command(&args(&["run", "--focus"])).is_err());
        assert!(parse_session_command(&args(&["list", "extra"])).is_err());
        assert!(parse_session_command(&args(&["show"])).is_err());
        assert!(parse_session_command(&args(&["show", "a", "b"])).is_err());
        assert!(parse_session_command(&args(&["show", "not-a-uuid"])).is_err());
        assert!(parse_session_command(&args(&["resume", "not-a-uuid", "x"])).is_err());
        assert!(
            parse_session_command(&args(&["resume", "01900000-0000-7000-8000-000000000001"]))
                .is_err()
        );
        assert!(parse_session_command(&args(&["list", "--focus", "x"])).is_err());
        // run/resume accept unknown --flag tokens as prompt content.
        assert!(parse_session_command(&args(&["run", "--bogus"])).is_ok());
        assert!(parse_session_command(&args(&["run", "--server"])).is_err());
        // --token without a value.
        assert!(parse_session_command(&args(&["run", "--token"])).is_err());
        assert!(parse_session_command(&args(&["list", "--token"])).is_err());
    }

    #[test]
    fn rejects_removed_v1_permission_flags() {
        let args = |values: &[&str]| values.iter().map(ToString::to_string).collect::<Vec<_>>();
        let error = parse_session_command(&args(&["run", "--allow", "fix"])).unwrap_err();
        assert!(
            error.contains("--allow") && error.contains("permission API"),
            "unexpected error: {error}"
        );
        let error = parse_session_command(&args(&[
            "resume",
            "01900000-0000-7000-8000-000000000001",
            "--deny",
            "x",
        ]))
        .unwrap_err();
        assert!(
            error.contains("--deny") && error.contains("permission API"),
            "unexpected error: {error}"
        );
        // `--auto` and `--permission-mode` parse cleanly on `run` and `resume`
        // and reject invalid modes or non-turn subcommands.
        let auto_run = parse_session_command(&args(&["run", "--auto", "fix", "bug"])).unwrap();
        assert_eq!(
            auto_run.permission_mode,
            Some(latte_core::PermissionMode::FullAuto)
        );
        let auto_edit = parse_session_command(&args(&[
            "resume",
            "01900000-0000-7000-8000-000000000001",
            "--permission-mode",
            "auto-edit",
            "continue",
        ]))
        .unwrap();
        assert_eq!(
            auto_edit.permission_mode,
            Some(latte_core::PermissionMode::AutoEdit)
        );
        assert!(parse_session_command(&args(&["list", "--auto"])).is_err());
        assert!(
            parse_session_command(&args(&["show", "--permission-mode", "ask", "foo"])).is_err()
        );
        assert!(
            parse_session_command(&args(&["run", "--permission-mode", "bogus", "hi"])).is_err()
        );
    }

    #[test]
    fn lifecycle_name_covers_every_variant() {
        assert_eq!(lifecycle_name(SessionLifecycle::Ready), "ready");
        assert_eq!(lifecycle_name(SessionLifecycle::Running), "running");
        assert_eq!(
            lifecycle_name(SessionLifecycle::WaitingPermission),
            "waiting_permission"
        );
        assert_eq!(
            lifecycle_name(SessionLifecycle::WaitingInput),
            "waiting_input"
        );
        assert_eq!(lifecycle_name(SessionLifecycle::Interrupted), "interrupted");
        assert_eq!(lifecycle_name(SessionLifecycle::Failed), "failed");
        assert_eq!(
            lifecycle_name(SessionLifecycle::ReconciliationRequired),
            "reconciliation_required"
        );
    }

    // -- classification ------------------------------------------------------

    #[test]
    fn classifies_every_terminal_state() {
        assert_eq!(classify(&snapshot(SessionLifecycle::Running, vec![])), None);
        assert_eq!(
            classify(&snapshot(
                SessionLifecycle::Ready,
                vec![turn_summary(SessionTurnStatus::Completed, None)]
            )),
            Some(TerminalOutcome::Completed)
        );
        assert_eq!(
            classify(&snapshot(
                SessionLifecycle::Ready,
                vec![turn_summary(
                    SessionTurnStatus::Failed,
                    Some(FailureCode::PermissionDenied)
                )]
            )),
            Some(TerminalOutcome::Denied)
        );
        assert_eq!(
            classify(&snapshot(
                SessionLifecycle::Ready,
                vec![turn_summary(SessionTurnStatus::Failed, None)]
            )),
            Some(TerminalOutcome::Failed)
        );
        assert_eq!(
            classify(&snapshot(SessionLifecycle::WaitingPermission, vec![])),
            Some(TerminalOutcome::Waiting)
        );
        assert_eq!(
            classify(&snapshot(SessionLifecycle::WaitingInput, vec![])),
            Some(TerminalOutcome::Waiting)
        );
        assert_eq!(
            classify(&snapshot(SessionLifecycle::Interrupted, vec![])),
            Some(TerminalOutcome::Interrupted)
        );
        assert_eq!(
            classify(&snapshot(SessionLifecycle::ReconciliationRequired, vec![])),
            Some(TerminalOutcome::ReconciliationRequired)
        );
        assert_eq!(
            classify(&snapshot(SessionLifecycle::Failed, vec![])),
            Some(TerminalOutcome::Failed)
        );
        // Ready without a usable run still terminates as failed.
        assert_eq!(
            classify(&snapshot(SessionLifecycle::Ready, vec![])),
            Some(TerminalOutcome::Failed)
        );
        // The newest run by ordinal wins.
        let mut older = turn_summary(SessionTurnStatus::Failed, None);
        older.turn_ordinal = 1;
        let mut newer = turn_summary(SessionTurnStatus::Completed, None);
        newer.turn_ordinal = 2;
        assert_eq!(
            classify(&snapshot(SessionLifecycle::Ready, vec![older, newer])),
            Some(TerminalOutcome::Completed)
        );
    }

    #[test]
    fn exit_codes_and_status_strings_match_the_contract() {
        assert_eq!(TerminalOutcome::Completed.exit_code(), 0);
        assert_eq!(TerminalOutcome::Denied.exit_code(), 11);
        assert_eq!(TerminalOutcome::Failed.exit_code(), 1);
        assert_eq!(TerminalOutcome::ReconciliationRequired.exit_code(), 1);
        assert_eq!(TerminalOutcome::Waiting.exit_code(), 10);
        assert_eq!(TerminalOutcome::Interrupted.exit_code(), 130);
        assert_eq!(TerminalOutcome::Completed.status(), "completed");
        assert_eq!(TerminalOutcome::Denied.status(), "denied");
        assert_eq!(TerminalOutcome::Waiting.status(), "waiting");
        assert_eq!(TerminalOutcome::Interrupted.status(), "interrupted");
        assert_eq!(
            TerminalOutcome::ReconciliationRequired.status(),
            "reconciliation_required"
        );
    }

    // -- SSE decoding --------------------------------------------------------

    #[test]
    fn decodes_sse_frames() {
        assert_eq!(
            parse_sse_frame(
                Some("session_changed"),
                r#"{"session_id":"01900000-0000-7000-8000-000000000001","session_revision":7}"#
            ),
            Some(StreamEvent::SessionChanged {
                session_id: "01900000-0000-7000-8000-000000000001".into(),
                session_revision: 7
            })
        );
        assert_eq!(
            parse_sse_frame(
                Some("session_changed"),
                r#"{"session_id":"01900000-0000-7000-8000-000000000001","revision":7}"#
            ),
            Some(StreamEvent::SessionChanged {
                session_id: "01900000-0000-7000-8000-000000000001".into(),
                session_revision: 7
            })
        );
        let progress = parse_sse_frame(
            Some("progress"),
            r#"{"session_id":"s","turn_id":"r","progress":{"type":"assistant_delta","turn_id":"01900000-0000-7000-8000-000000000001","text":"hi"}}"#,
        )
        .unwrap();
        assert_eq!(
            render_progress(&match progress {
                StreamEvent::Progress { progress, .. } => progress,
                other => panic!("{other:?}"),
            }),
            Some("hi".to_string())
        );
        assert_eq!(
            parse_sse_frame(Some("resync_required"), "{}"),
            Some(StreamEvent::ResyncRequired)
        );
        assert_eq!(parse_sse_frame(Some("unknown"), "{}"), None);
        assert_eq!(parse_sse_frame(Some("session_changed"), "not json"), None);
    }

    #[test]
    fn sse_decoder_accumulates_frames() {
        let mut decoder = SseDecoder::default();
        assert!(decoder.line("event: session_changed").is_none());
        assert!(
            decoder
                .line("data: {\"session_id\":\"s\",\"revision\":1}")
                .is_none()
        );
        let event = decoder.line("").unwrap();
        assert_eq!(
            event,
            StreamEvent::SessionChanged {
                session_id: "s".into(),
                session_revision: 1
            }
        );
        // Comments and keepalives are ignored.
        assert!(decoder.line(": keepalive").is_none());
        assert!(decoder.line("").is_none());
    }

    #[test]
    fn progress_rendering_covers_every_variant() {
        let turn_id = "01900000-0000-7000-8000-000000000001";
        let delta = serde_json::json!({"type":"assistant_delta","turn_id":turn_id,"text":"hello"});
        assert_eq!(render_progress(&delta), Some("hello".into()));
        let tool = serde_json::json!({"type":"tool_progress","turn_id":turn_id,"name":"read","detail":"src/lib.rs"});
        assert_eq!(
            render_progress(&tool),
            Some("[tool] read: src/lib.rs\n".into())
        );
        let attempt = serde_json::json!({"type":"provider_attempt","turn_id":turn_id,"number":1});
        assert_eq!(render_progress(&attempt), None);
        let thinking =
            serde_json::json!({"type":"thinking_delta","turn_id":turn_id,"text":"plan step"});
        assert_eq!(render_progress(&thinking), None);
        assert_eq!(render_progress(&serde_json::json!({"type":"bogus"})), None);
    }

    // -- rendering -----------------------------------------------------------

    #[test]
    fn renders_session_text_and_rows() {
        let mut snapshot = snapshot(
            SessionLifecycle::Ready,
            vec![turn_summary(SessionTurnStatus::Completed, None)],
        );
        snapshot.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(Uuid::now_v7()),
            sequence: 0,
            turn_id: None,
            kind: TranscriptKind::Assistant,
            text: "final answer".into(),
            payload: None,
            source_key: "test".into(),
            created_at_ms: 0,
        });
        let text = render_session_text(&snapshot);
        assert!(text.contains("session "));
        assert!(text.contains(": completed (revision 1)"));
        assert!(text.contains("final answer"));
        let row = render_session_row(&snapshot);
        assert!(row.contains("\tready\trev 1"));
        assert_eq!(
            lifecycle_name(SessionLifecycle::WaitingPermission),
            "waiting_permission"
        );
    }

    #[test]
    fn envelopes_use_version_2() {
        let snapshot = snapshot(
            SessionLifecycle::Ready,
            vec![turn_summary(SessionTurnStatus::Completed, None)],
        );
        let result = TurnResult::Terminal {
            snapshot: snapshot.clone(),
            outcome: TerminalOutcome::Completed,
        };
        let envelope = run_envelope(&result);
        assert_eq!(envelope["version"], 2);
        assert_eq!(envelope["status"], "completed");
        assert!(envelope["data"]["session"].is_object());
        let cancelled = TurnResult::Cancelled {
            snapshot: Some(snapshot.clone()),
        };
        assert_eq!(run_envelope(&cancelled)["status"], "cancelled");
        assert!(
            run_envelope(&TurnResult::Cancelled { snapshot: None })["data"]["session"].is_null()
        );
        assert_eq!(
            list_envelope(std::slice::from_ref(&snapshot))["data"]["sessions"][0]["session_id"],
            snapshot.session_id.to_string()
        );
        assert_eq!(
            session_envelope(&snapshot)["data"]["session"]["session_id"],
            snapshot.session_id.to_string()
        );
        let error = ClientError::Unreachable("nope".into());
        assert_eq!(
            error_envelope(&error)["error"]["code"],
            "server_unreachable"
        );
        assert_eq!(error.exit_code(), 71);
        assert_eq!(ClientError::Usage("x".into()).exit_code(), 2);
        assert_eq!(ClientError::NotFound("x".into()).exit_code(), 4);
        assert_eq!(ClientError::Unauthorized("x".into()).exit_code(), 70);
        assert_eq!(ClientError::Conflict("x".into()).exit_code(), 1);
        assert_eq!(ClientError::IdempotencyMismatch("x".into()).exit_code(), 1);
        assert_eq!(
            ClientError::IdempotencyMismatch("x".into()).code(),
            "idempotency_mismatch"
        );
        assert_eq!(ClientError::IdempotencyMismatch("x".into()).message(), "x");
        assert_eq!(ClientError::Internal("x".into()).exit_code(), 70);
        assert_eq!(ClientError::Internal("x".into()).code(), "internal");
        assert_eq!(ClientError::Unclassified("x".into()).exit_code(), 1);
        assert_eq!(ClientError::Unclassified("x".into()).code(), "unclassified");
    }

    // -- mock server + orchestration ----------------------------------------

    #[derive(Default)]
    // Behavioral flags for a test mock; explicit bools read clearer than an
    // enum of mutually-compatible toggles.
    #[allow(clippy::struct_excessive_bools)]
    struct MockServer {
        workspace_id: String,
        binding: Value,
        snapshots: Mutex<std::collections::VecDeque<Result<SessionSnapshot, ClientError>>>,
        events: Mutex<std::collections::VecDeque<Option<StreamEvent>>>,
        created: Mutex<Vec<(String, String, Option<String>)>>,
        followed_up: Mutex<Vec<(String, String, u64, String)>>,
        cancelled: Mutex<Vec<(u64, u64)>>,
        opened: Mutex<Vec<String>>,
        listed: Mutex<u32>,
        fail_resolve: bool,
        fail_binding: bool,
        read_error_once: Mutex<bool>,
        // When true, `resolve_workspace` parks forever. Tests use this to fire
        // cancel into a select! where the init branch is the only other
        // contender and is pending — the cancel outcome is then deterministic
        // (an immediately-ready cancel future would race the sync mock methods
        // and lose ~1/2^n of the time).
        park_resolve: bool,
        // Fired once from `open_events` so tests can park a cancel future until
        // the session has entered the observe phase (deterministic alternative
        // to `yield_now`, which races the init phase on loaded CI runners).
        observe_signal: Option<tokio::sync::oneshot::Sender<()>>,
        // Fired once from the second `open_events` call (the reconnect after a
        // stream end/read error), paired with `park_reconnect` to park that
        // call forever — lets tests fire cancel into a pending reconnect
        // select! with no timing race.
        reconnect_signal: Option<tokio::sync::oneshot::Sender<()>>,
        park_reconnect: bool,
        // Deterministic cancel injection for the remaining select! arms: the
        // phase fires its paired signal once and then parks forever, so a
        // cancel future awaiting the signal is the only ready branch.
        park_binding: bool,
        binding_signal: Option<tokio::sync::oneshot::Sender<()>>,
        park_create: bool,
        create_signal: Option<tokio::sync::oneshot::Sender<()>>,
        park_follow_up: bool,
        follow_up_signal: Option<tokio::sync::oneshot::Sender<()>>,
        park_open: bool,
        // On the nth snapshot call (1-based) the gate fires its signal; when
        // `park_snapshot` is set the call then parks forever, letting a cancel
        // future awaiting the signal win the surrounding select! deterministically.
        snapshot_gate: Mutex<Option<(usize, tokio::sync::oneshot::Sender<()>)>>,
        park_snapshot: bool,
        fail_create: bool,
        fail_reopen: bool,
    }

    impl MockServer {
        fn new() -> Self {
            Self {
                workspace_id: "ws-1".into(),
                binding: json!({"version":1}),
                ..Default::default()
            }
        }

        fn push_snapshot(&self, snapshot: SessionSnapshot) {
            self.snapshots.lock().unwrap().push_back(Ok(snapshot));
        }

        fn push_event(&self, event: StreamEvent) {
            self.events.lock().unwrap().push_back(Some(event));
        }

        fn end_stream(&self) {
            self.events.lock().unwrap().push_back(None);
        }

        fn take_created(&self) -> Vec<(String, String, Option<String>)> {
            self.created.lock().unwrap().clone()
        }
    }

    // `unknown_lints` keeps this portable across clippy versions: the lint
    // exists on CI's stable (1.98+) but not on older local toolchains.
    #[allow(unknown_lints, clippy::unused_async_trait_impl)]
    impl SessionServer for MockServer {
        async fn resolve_workspace(&mut self, _root: &Path) -> Result<String, ClientError> {
            if self.fail_resolve {
                return Err(ClientError::Unclassified("resolve failed".into()));
            }
            if self.park_resolve {
                std::future::pending::<()>().await;
            }
            Ok(self.workspace_id.clone())
        }

        async fn default_binding(&mut self, _workspace_id: &str) -> Result<Value, ClientError> {
            if self.fail_binding {
                return Err(ClientError::Usage("no binding".into()));
            }
            if self.park_binding {
                if let Some(signal) = self.binding_signal.take() {
                    let _ = signal.send(());
                }
                std::future::pending::<()>().await;
            }
            Ok(self.binding.clone())
        }

        async fn create_session_with_mode(
            &mut self,
            _workspace_id: &str,
            session_id: SessionId,
            command_id: SessionCommandId,
            prompt: &str,
            focus: Option<&Path>,
            _binding: &Value,
            _permission_mode: Option<latte_core::PermissionMode>,
        ) -> Result<u64, ClientError> {
            if self.fail_create {
                return Err(ClientError::Unclassified("create rejected".into()));
            }
            if self.park_create {
                if let Some(signal) = self.create_signal.take() {
                    let _ = signal.send(());
                }
                std::future::pending::<()>().await;
            }
            self.created.lock().unwrap().push((
                session_id.to_string(),
                prompt.to_string(),
                focus.map(|path| path.display().to_string()),
            ));
            let _ = command_id;
            Ok(1)
        }

        async fn follow_up_with_mode(
            &mut self,
            session_id: &SessionId,
            command_id: &SessionCommandId,
            expected_revision: u64,
            prompt: &str,
            _permission_mode: Option<latte_core::PermissionMode>,
        ) -> Result<(u64, String), ClientError> {
            if self.park_follow_up {
                if let Some(signal) = self.follow_up_signal.take() {
                    let _ = signal.send(());
                }
                std::future::pending::<()>().await;
            }
            self.followed_up.lock().unwrap().push((
                session_id.to_string(),
                command_id.to_string(),
                expected_revision,
                prompt.to_string(),
            ));
            Ok((2, "mock-workspace".into()))
        }

        async fn snapshot(
            &mut self,
            _session_id: &SessionId,
        ) -> Result<SessionSnapshot, ClientError> {
            let should_fire = {
                let mut guard = self.snapshot_gate.lock().unwrap();
                match guard.as_mut() {
                    Some((remaining, _)) => {
                        *remaining = remaining.saturating_sub(1);
                        *remaining == 0
                    }
                    None => false,
                }
            };
            if should_fire {
                let (_, signal) = self.snapshot_gate.lock().unwrap().take().unwrap();
                let _ = signal.send(());
                if self.park_snapshot {
                    std::future::pending::<()>().await;
                    unreachable!();
                }
            }
            self.snapshots
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(ClientError::Unclassified(
                    "snapshot queue empty".into(),
                )))
        }

        async fn context_usage(
            &mut self,
            _session_id: &SessionId,
        ) -> Result<ContextUsage, ClientError> {
            Err(ClientError::Unclassified(
                "context usage is not scripted on the mock server".into(),
            ))
        }

        async fn compact_session(
            &mut self,
            _session_id: &SessionId,
        ) -> Result<latte_core::ManualCompactionResult, ClientError> {
            Err(ClientError::Unclassified(
                "manual compaction is not scripted on the mock server".into(),
            ))
        }

        async fn list_sessions(
            &mut self,
            _workspace_id: &str,
        ) -> Result<Vec<SessionSnapshot>, ClientError> {
            *self.listed.lock().unwrap() += 1;
            Ok(Vec::new())
        }

        async fn cancel(
            &mut self,
            _session_id: &SessionId,
            session_revision: u64,
            turn_revision: u64,
        ) -> Result<(), ClientError> {
            self.cancelled
                .lock()
                .unwrap()
                .push((session_revision, turn_revision));
            Ok(())
        }

        async fn open_events(&mut self, workspace_id: &str) -> Result<(), ClientError> {
            let call = {
                let mut opened = self.opened.lock().unwrap();
                opened.push(workspace_id.to_string());
                opened.len()
            };
            if call == 1 {
                if let Some(signal) = self.observe_signal.take() {
                    let _ = signal.send(());
                }
                if self.park_open {
                    std::future::pending::<()>().await;
                }
            } else {
                if let Some(signal) = self.reconnect_signal.take() {
                    let _ = signal.send(());
                }
                if self.fail_reopen {
                    return Err(ClientError::Unclassified("reconnect rejected".into()));
                }
                if self.park_reconnect {
                    // Park forever so tests can fire cancel into a pending
                    // reconnect select! (cancel is the only ready branch).
                    std::future::pending::<()>().await;
                }
            }
            Ok(())
        }

        async fn next_event(&mut self) -> Result<Option<StreamEvent>, ClientError> {
            // Simulate a transient SSE read error once.
            if std::mem::replace(&mut *self.read_error_once.lock().unwrap(), false) {
                return Err(ClientError::Unclassified("simulated SSE read error".into()));
            }
            // Rewrite sentinel "self" session ids to the created session so
            // the observer's session filter sees them as its own; other ids
            // pass through unchanged (and must be filtered by the observer).
            let Some(event) = self.events.lock().unwrap().pop_front() else {
                // No queued event: stay pending so select! does not mistake an
                // idle stream for a closed one (the real SSE stream blocks).
                std::future::pending::<()>().await;
                unreachable!()
            };
            let created = self.created.lock().unwrap();
            let created_id = created.first().map(|(id, _, _)| id.clone());
            drop(created);
            Ok(event.map(|event| match (created_id, event) {
                (
                    Some(created),
                    StreamEvent::SessionChanged {
                        session_id,
                        session_revision,
                    },
                ) if session_id == "self" => StreamEvent::SessionChanged {
                    session_id: created,
                    session_revision,
                },
                (
                    Some(created),
                    StreamEvent::Progress {
                        session_id,
                        turn_id,
                        progress,
                    },
                ) if session_id == "self" => StreamEvent::Progress {
                    session_id: created,
                    turn_id,
                    progress,
                },
                (_, other) => other,
            }))
        }
    }

    fn assistant_progress(session_id: &str) -> StreamEvent {
        StreamEvent::Progress {
            session_id: session_id.into(),
            turn_id: "01900000-0000-7000-8000-000000000001".into(),
            progress: json!({"type":"assistant_delta","turn_id":"01900000-0000-7000-8000-000000000001","text":"chunk"}),
        }
    }

    #[tokio::test]
    async fn run_session_streams_progress_and_completes() {
        let mut server = MockServer::new();
        // observe: resync (running), post-connect resync (running), then events.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        // Another session's progress must not leak into this run's output.
        server.push_event(assistant_progress("other-session"));
        server.push_event(assistant_progress("self"));
        server.push_event(StreamEvent::SessionChanged {
            session_id: "self".into(),
            session_revision: 2,
        });
        server.push_snapshot(snapshot(
            SessionLifecycle::Ready,
            vec![turn_summary(SessionTurnStatus::Completed, None)],
        ));
        let mut printed = String::new();
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "do it",
            None,
            &mut |text| printed.push_str(text),
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 0);
        assert_eq!(result.status(), "completed");
        assert_eq!(printed, "chunk");
        let created = server.take_created();
        assert_eq!(created.len(), 1);
        assert_eq!(created[0].1, "do it");
        assert_eq!(server.opened.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_session_maps_every_terminal_outcome() {
        for (lifecycle, runs, expected_code, expected_status) in [
            (
                SessionLifecycle::Ready,
                vec![turn_summary(SessionTurnStatus::Completed, None)],
                0,
                "completed",
            ),
            (
                SessionLifecycle::Ready,
                vec![turn_summary(
                    SessionTurnStatus::Failed,
                    Some(FailureCode::PermissionDenied),
                )],
                11,
                "denied",
            ),
            (
                SessionLifecycle::Ready,
                vec![turn_summary(SessionTurnStatus::Failed, None)],
                1,
                "failed",
            ),
            (SessionLifecycle::WaitingPermission, vec![], 10, "waiting"),
            (SessionLifecycle::Interrupted, vec![], 130, "interrupted"),
            (
                SessionLifecycle::ReconciliationRequired,
                vec![],
                1,
                "reconciliation_required",
            ),
            (SessionLifecycle::Failed, vec![], 1, "failed"),
        ] {
            let mut server = MockServer::new();
            server.push_snapshot(snapshot(lifecycle, runs));
            let result = run_session(
                &mut server,
                Path::new("/workspace"),
                "x",
                None,
                &mut |_| {},
                std::future::pending(),
            )
            .await
            .unwrap();
            assert_eq!(result.exit_code(), expected_code);
            assert_eq!(result.status(), expected_status);
        }
    }

    #[tokio::test]
    async fn run_session_cancels_on_ctrl_c() {
        let (observe_tx, observe_rx) = tokio::sync::oneshot::channel::<()>();
        let mut server = MockServer::new();
        server.observe_signal = Some(observe_tx);
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        // The cancel future can only complete after `open_events` fires, which
        // happens inside `observe_session` — so init (resolve/binding/create)
        // is guaranteed to have finished and the cancel deterministically
        // exercises the observe-phase `cancel_session` path.
        let cancel = async {
            let _ = observe_rx.await;
        };
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
        assert_eq!(server.cancelled.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_session_cancel_during_initialization_returns_cancelled_without_cancel_call() {
        let mut server = MockServer::new();
        // Park the init phase forever: cancel is then the only ready branch in
        // the first select!, so it wins deterministically (no snapshots, no
        // create_session, no cancel_session).
        server.park_resolve = true;
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            std::future::ready(()),
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
        // Cancel fired during initialization: no session was created, so
        // cancel_session was never called.
        assert_eq!(server.cancelled.lock().unwrap().len(), 0);
        assert!(server.created.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_session_cancel_during_reconnect_cancels_session() {
        // Stream end enters the reconnect branch (resync → 250ms backoff →
        // open_events → resync). The reconnect open_events parks forever and
        // signals `reconnect_rx`, so cancel fires deterministically into a
        // pending reconnect select! — proving the reconnect window is
        // cancel-aware and best-effort cancels the session.
        let (reconnect_tx, reconnect_rx) = tokio::sync::oneshot::channel::<()>();
        let mut server = MockServer::new();
        server.reconnect_signal = Some(reconnect_tx);
        server.park_reconnect = true;
        // observe: pre-subscribe resync (running), post-connect resync (running)
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        // reconnect: resync (running), then cancel_session's snapshot
        server.end_stream();
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        let cancel = async {
            let _ = reconnect_rx.await;
        };
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
        assert_eq!(server.cancelled.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_session_reconnects_after_stream_end() {
        let mut server = MockServer::new();
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.end_stream();
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        // second stream: a change event then terminal snapshot.
        server.push_event(StreamEvent::SessionChanged {
            session_id: "s".into(),
            session_revision: 3,
        });
        server.push_snapshot(snapshot(
            SessionLifecycle::Ready,
            vec![turn_summary(SessionTurnStatus::Completed, None)],
        ));
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 0);
        assert_eq!(server.opened.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn run_session_reconnects_after_sse_read_error() {
        let mut server = MockServer::new();
        // Initial check: running.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        // Post-connect resync: still running.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        // Simulate a transient SSE read error.
        *server.read_error_once.lock().unwrap() = true;
        // Reconnect resync: still running.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        // Post-reconnect resync: terminal.
        server.push_snapshot(snapshot(
            SessionLifecycle::Ready,
            vec![turn_summary(SessionTurnStatus::Completed, None)],
        ));
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 0);
        assert_eq!(server.opened.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn run_session_propagates_errors() {
        let mut server = MockServer::new();
        server.fail_resolve = true;
        let error = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(error, ClientError::Unclassified("resolve failed".into()));

        let mut server = MockServer::new();
        server.fail_binding = true;
        let error = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), "usage");
    }

    #[tokio::test]
    async fn resume_session_follows_up_then_observes() {
        let mut server = MockServer::new();
        let id = "01900000-0000-7000-8000-000000000001";
        // Revision fetch (Ready), pre-subscribe resync, post-connect resync,
        // then the resync event's terminal snapshot.
        server.push_snapshot(snapshot(SessionLifecycle::Ready, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_event(StreamEvent::ResyncRequired);
        server.push_snapshot(snapshot(
            SessionLifecycle::Ready,
            vec![turn_summary(SessionTurnStatus::Completed, None)],
        ));
        let result = resume_session(
            &mut server,
            Path::new("/workspace"),
            id,
            "continue",
            &mut |_| {},
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 0);
        let followed = server.followed_up.lock().unwrap().clone();
        assert_eq!(followed.len(), 1);
        assert_eq!(followed[0].0, id);
        assert_eq!(followed[0].2, 1); // expected revision from the snapshot
        assert_eq!(followed[0].3, "continue");
    }

    #[tokio::test]
    async fn resume_session_subscribes_to_session_workspace_not_cwd_workspace() {
        // The cwd resolves to "ws-1" but the follow-up response returns
        // "mock-workspace" (the session's actual workspace). The SSE
        // subscription must use the session's workspace, not the cwd's.
        let mut server = MockServer::new();
        let id = "01900000-0000-7000-8000-000000000001";
        server.push_snapshot(snapshot(SessionLifecycle::Ready, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_event(StreamEvent::ResyncRequired);
        server.push_snapshot(snapshot(
            SessionLifecycle::Ready,
            vec![turn_summary(SessionTurnStatus::Completed, None)],
        ));
        let result = resume_session(
            &mut server,
            Path::new("/different-workspace"),
            id,
            "continue",
            &mut |_| {},
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 0);
        let opened = server.opened.lock().unwrap().clone();
        assert!(
            opened.iter().any(|ws| ws == "mock-workspace"),
            "expected open_events to use the session's workspace 'mock-workspace', got {opened:?}"
        );
        assert!(
            !opened.iter().any(|ws| ws == "ws-1"),
            "open_events must not use the cwd workspace 'ws-1', got {opened:?}"
        );
    }

    // -- real HTTP client against a mock axum server -------------------------

    struct MockHttp {
        base_url: String,
        _server: tokio::task::JoinHandle<()>,
        shutdown: tokio::sync::watch::Sender<bool>,
    }

    impl MockHttp {
        fn client(&self, token: &str) -> ServerClient {
            ServerClient::new(self.base_url.clone(), token.into())
        }

        fn client_with_rest_timeout(&self, token: &str, timeout: Duration) -> ServerClient {
            ServerClient::with_rest_timeout(self.base_url.clone(), token.into(), timeout)
        }
    }

    impl Drop for MockHttp {
        fn drop(&mut self) {
            let _ = self.shutdown.send(true);
        }
    }

    fn auth(headers: &axum::http::HeaderMap) -> bool {
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            == Some("Bearer token")
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn http_client_drives_the_full_rest_surface() {
        use axum::extract::{Path, State};
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicU64, Ordering};

        #[derive(Clone)]
        struct Api {
            created: Arc<AtomicU64>,
            cancelled: Arc<AtomicU64>,
        }

        async fn workspace(
            State(_api): State<Api>,
            axum::Json(body): axum::Json<Value>,
        ) -> impl IntoResponse {
            assert!(body.get("path").is_some());
            (
                axum::http::StatusCode::OK,
                axum::Json(json!({ "workspace_id": "ws-1", "path": body["path"] })),
            )
        }

        async fn bindings(State(_api): State<Api>, Path(ws): Path<String>) -> impl IntoResponse {
            assert_eq!(ws, "ws-1");
            (
                axum::http::StatusCode::OK,
                axum::Json(json!({ "bindings": [
                    { "provider_name": "main", "model": "mock", "name": null,
                      "is_default": true, "binding": { "version": 1 } }
                ] })),
            )
        }

        async fn create(
            State(api): State<Api>,
            Path(ws): Path<String>,
            headers: axum::http::HeaderMap,
            axum::Json(body): axum::Json<Value>,
        ) -> impl IntoResponse {
            assert_eq!(ws, "ws-1");
            assert!(auth(&headers));
            assert_eq!(
                headers.get("idempotency-key").unwrap().to_str().unwrap(),
                body["command_id"].as_str().unwrap()
            );
            api.created.fetch_add(1, Ordering::SeqCst);
            (
                axum::http::StatusCode::ACCEPTED,
                axum::Json(json!({ "session_id": body["session_id"], "accepted_revision": 3 })),
            )
        }

        async fn snapshot(Path(id): Path<String>) -> impl IntoResponse {
            (
                axum::http::StatusCode::OK,
                axum::Json(json!({ "snapshot": {
                    "session_id": id,
                    "revision": 3,
                    "sequence": 0,
                    "lifecycle": "ready",
                    "binding": {
                        "version": 1, "provider_name": "main", "provider_type": "openai-chat",
                        "protocol": "openai-chat", "model": "mock",
                        "config_fingerprint": "c", "tools_fingerprint": "t", "aliases": {},
                        "credential_ref_id": "env:K", "data_scope_id": "main/mock",
                        "credential_generation": 0
                    },
                    "latest_turn_id": null,
                    "active_turn_id": null,
                    "turns": [],
                    "transcript": { "entries": [], "next_after": null, "has_more": false }
                } })),
            )
        }

        async fn list(Path(ws): Path<String>) -> impl IntoResponse {
            assert_eq!(ws, "ws-1");
            (
                axum::http::StatusCode::OK,
                axum::Json(json!({ "sessions": [], "next_cursor": null })),
            )
        }

        async fn follow_up(
            Path(_id): Path<String>,
            headers: axum::http::HeaderMap,
            axum::Json(body): axum::Json<Value>,
        ) -> impl IntoResponse {
            assert_eq!(body["expected_session_revision"], 1);
            assert!(
                body["command_id"]
                    .as_str()
                    .is_some_and(|value| !value.is_empty()),
                "follow-up body must carry a stable command_id"
            );
            assert_eq!(
                headers.get("idempotency-key").and_then(|v| v.to_str().ok()),
                body["command_id"].as_str(),
                "Idempotency-Key must equal body command_id"
            );
            (
                axum::http::StatusCode::ACCEPTED,
                axum::Json(json!({ "accepted_revision": 2, "workspace_id": "mock-workspace" })),
            )
        }

        async fn cancel(State(api): State<Api>, Path(_id): Path<String>) -> impl IntoResponse {
            api.cancelled.fetch_add(1, Ordering::SeqCst);
            axum::http::StatusCode::OK
        }

        // -- TUI endpoint handlers -------------------------------------------

        async fn rename(
            Path(id): Path<String>,
            axum::Json(body): axum::Json<Value>,
        ) -> impl IntoResponse {
            assert!(body.get("title").is_some(), "rename requires title");
            (
                axum::http::StatusCode::OK,
                axum::Json(json!({ "snapshot": { "session_id": id, "revision": 1 } })),
            )
        }

        async fn fork(Path(_id): Path<String>) -> impl IntoResponse {
            let fork_id = Uuid::now_v7().to_string();
            (
                axum::http::StatusCode::OK,
                axum::Json(json!({ "snapshot": { "session_id": fork_id, "revision": 1 } })),
            )
        }

        async fn switch_model(
            Path(_id): Path<String>,
            axum::Json(body): axum::Json<Value>,
        ) -> impl IntoResponse {
            assert!(
                body.get("binding").is_some(),
                "switch_model requires binding"
            );
            assert!(
                body.get("expected_session_revision").is_some(),
                "switch_model requires expected_session_revision"
            );
            axum::http::StatusCode::OK
        }

        async fn queue(
            Path(_id): Path<String>,
            axum::Json(body): axum::Json<Value>,
        ) -> impl IntoResponse {
            assert!(body.get("prompt").is_some(), "queue requires prompt");
            (
                axum::http::StatusCode::ACCEPTED,
                axum::Json(json!({ "queue_id": "q-1", "position": 1 })),
            )
        }

        async fn provide_input(
            Path(_id): Path<String>,
            axum::Json(body): axum::Json<Value>,
        ) -> impl IntoResponse {
            assert!(body.get("request_id").is_some());
            assert!(body.get("value").is_some());
            axum::http::StatusCode::OK
        }

        async fn resolve_permission(
            Path((_id, _req_id)): Path<(String, String)>,
            axum::Json(body): axum::Json<Value>,
        ) -> impl IntoResponse {
            assert!(body.get("allow").is_some());
            axum::http::StatusCode::OK
        }

        async fn reconcile(Path((_id, _effect_id)): Path<(String, String)>) -> impl IntoResponse {
            axum::http::StatusCode::OK
        }

        async fn search(
            Path(ws): Path<String>,
            axum::extract::Query(query): axum::extract::Query<
                std::collections::HashMap<String, String>,
            >,
        ) -> impl IntoResponse {
            assert_eq!(ws, "ws-1");
            assert!(query.contains_key("q"), "search requires q param");
            (
                axum::http::StatusCode::OK,
                axum::Json(json!({ "sessions": [], "next_cursor": null })),
            )
        }

        async fn events() -> impl IntoResponse {
            let stream = futures::stream::iter([Ok::<_, std::convert::Infallible>(
                axum::response::sse::Event::default()
                    .event("session_changed")
                    .data(r#"{"session_id":"s","revision":9}"#),
            )]);
            axum::response::sse::Sse::new(stream)
        }

        let api = Api {
            created: Arc::new(AtomicU64::new(0)),
            cancelled: Arc::new(AtomicU64::new(0)),
        };
        let app = axum::Router::new()
            .route("/health", axum::routing::get(|| async { "ok" }))
            .route("/v1/workspaces", axum::routing::post(workspace))
            .route("/v1/workspaces/{ws}/bindings", axum::routing::get(bindings))
            .route(
                "/v1/workspaces/{ws}/sessions",
                axum::routing::post(create).get(list),
            )
            .route("/v1/workspaces/{ws}/events", axum::routing::get(events))
            .route("/v1/sessions/{id}", axum::routing::get(snapshot))
            .route(
                "/v1/sessions/{id}/follow-up",
                axum::routing::post(follow_up),
            )
            .route("/v1/sessions/{id}/cancel", axum::routing::post(cancel))
            .route("/v1/sessions/{id}", axum::routing::patch(rename))
            .route("/v1/sessions/{id}/fork", axum::routing::post(fork))
            .route("/v1/sessions/{id}/model", axum::routing::post(switch_model))
            .route("/v1/sessions/{id}/queue", axum::routing::post(queue))
            .route(
                "/v1/sessions/{id}/input",
                axum::routing::post(provide_input),
            )
            .route(
                "/v1/sessions/{id}/permissions/{req_id}",
                axum::routing::post(resolve_permission),
            )
            .route(
                "/v1/sessions/{id}/effects/{effect_id}/reconcile",
                axum::routing::post(reconcile),
            )
            .route(
                "/v1/workspaces/{ws}/sessions/search",
                axum::routing::get(search),
            )
            .with_state(api);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let shutdown = async move {
            let _ = shutdown_rx.wait_for(|stop| *stop).await;
        };
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await;
        });
        let mock = MockHttp {
            base_url: format!("http://127.0.0.1:{port}"),
            _server: server,
            shutdown: shutdown_tx,
        };

        let mut client = mock.client("token");
        let ws = client
            .resolve_workspace(std::path::Path::new("/tmp/ws"))
            .await
            .unwrap();
        assert_eq!(ws, "ws-1");
        // Cached on the second call.
        assert_eq!(
            client
                .resolve_workspace(std::path::Path::new("/tmp/ws"))
                .await
                .unwrap(),
            "ws-1"
        );
        let binding = client.default_binding(&ws).await.unwrap();
        assert_eq!(binding["version"], 1);
        let revision = client
            .create_session_with_mode(
                &ws,
                SessionId::from_uuid(Uuid::now_v7()),
                SessionCommandId::from_uuid(Uuid::now_v7()),
                "hello",
                None,
                &binding,
                None,
            )
            .await
            .unwrap();
        assert_eq!(revision, 3);
        let snapshot = client
            .snapshot(&SessionId::from_uuid(
                Uuid::parse_str("01900000-0000-7000-8000-000000000001").unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(snapshot.session_revision, 3);
        assert!(client.list_sessions(&ws).await.unwrap().is_empty());
        let revision = client
            .follow_up_with_mode(
                &SessionId::from_uuid(
                    Uuid::parse_str("01900000-0000-7000-8000-000000000001").unwrap(),
                ),
                &SessionCommandId::from_uuid(Uuid::now_v7()),
                1,
                "more",
                None,
            )
            .await
            .unwrap();
        let (revision, event_ws) = revision;
        assert_eq!(revision, 2);
        assert_eq!(event_ws, "mock-workspace");
        client.open_events(&ws).await.unwrap();
        let event = client.next_event().await.unwrap().unwrap();
        assert_eq!(
            event,
            StreamEvent::SessionChanged {
                session_id: "s".into(),
                session_revision: 9
            }
        );
        assert!(client.next_event().await.unwrap().is_none());
        client
            .cancel(
                &SessionId::from_uuid(
                    Uuid::parse_str("01900000-0000-7000-8000-000000000001").unwrap(),
                ),
                1,
                1,
            )
            .await
            .unwrap();
        // TUI operations go through ServerHandle (the TUI's production path),
        // not the SessionServer trait.
        let session_id =
            SessionId::from_uuid(Uuid::parse_str("01900000-0000-7000-8000-000000000001").unwrap());
        client
            .handle()
            .rename_session(&session_id, "new title")
            .await
            .unwrap();
        let fork_id = client
            .handle()
            .fork_session(&session_id, None)
            .await
            .unwrap();
        assert_ne!(fork_id, session_id);
        client
            .handle()
            .switch_model(&session_id, 1, &json!({"version": 1}))
            .await
            .unwrap();
        let position = client
            .handle()
            .queue_follow_up(&session_id, "queued", Some(latte_core::PermissionMode::Ask))
            .await
            .unwrap();
        assert_eq!(position, (Some("q-1".to_owned()), 1));
        client
            .handle()
            .provide_input(&session_id, 1, 1, "req-1", "answer")
            .await
            .unwrap();
        client
            .handle()
            .resolve_permission(&session_id, 1, 1, "req-1", true)
            .await
            .unwrap();
        client
            .handle()
            .reconcile_effect(&session_id, "effect-1")
            .await
            .unwrap();
        let results = client.handle().search_sessions(&ws, "test").await.unwrap();
        assert!(results.is_empty());
        let catalog = client.handle().bindings_catalog(&ws).await.unwrap();
        assert!(!catalog.is_empty());
        let _ = mock;
    }

    #[tokio::test]
    async fn http_client_maps_error_statuses() {
        let app = axum::Router::new()
            .route(
                "/v1/sessions/{id}",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(json!({ "error": { "type": "internal", "message": "boom" } })),
                    )
                }),
            )
            .fallback(|| async {
                (
                    axum::http::StatusCode::NOT_FOUND,
                    axum::Json(json!({ "error": { "type": "not_found", "message": "missing" } })),
                )
            });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let shutdown = async move {
            let _ = shutdown_rx.wait_for(|stop| *stop).await;
        };
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await;
        });
        let mock = MockHttp {
            base_url: format!("http://127.0.0.1:{port}"),
            _server: server,
            shutdown: shutdown_tx,
        };
        let mut client = mock.client("token");
        let error = client
            .snapshot(&SessionId::from_uuid(Uuid::now_v7()))
            .await
            .unwrap_err();
        assert_eq!(
            error,
            ClientError::Internal("500 Internal Server Error: boom".into())
        );
        let error = client.list_sessions("ws").await.unwrap_err();
        assert_eq!(error, ClientError::NotFound("missing".into()));
        let _ = mock;
    }

    #[tokio::test]
    async fn search_sessions_follows_next_cursor_until_exhausted() {
        // The mock returns three pages; the client must follow next_cursor
        // and return every session instead of silently dropping later pages.
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_requests = requests.clone();
        let summary = |id: &str| {
            json!({
                "session_id": id,
                "title": format!("session {id}"),
                "workspace_root": "/tmp/ws",
                "lifecycle": "ready",
                "provider_name": "main",
                "model": "mock",
                "created_at_ms": 1,
                "updated_at_ms": 1,
            })
        };
        let app = axum::Router::new().route(
            "/v1/workspaces/{ws}/sessions/search",
            axum::routing::get(
                move |axum::extract::Query(query): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| {
                    let requests = server_requests.clone();
                    async move {
                        let page = requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        let (sessions, next_cursor) = match page {
                            1 => (
                                vec![summary("01900000-0000-7000-8000-000000000100")],
                                Some("cursor-2".to_owned()),
                            ),
                            2 => {
                                assert_eq!(
                                    query.get("cursor").map(String::as_str),
                                    Some("cursor-2"),
                                    "page 2 must carry the page-1 cursor"
                                );
                                (
                                    vec![summary("01900000-0000-7000-8000-000000000200")],
                                    Some("cursor-3".to_owned()),
                                )
                            }
                            _ => {
                                assert_eq!(
                                    query.get("cursor").map(String::as_str),
                                    Some("cursor-3"),
                                    "page 3 must carry the page-2 cursor"
                                );
                                (vec![summary("01900000-0000-7000-8000-000000000300")], None)
                            }
                        };
                        axum::Json(json!({ "sessions": sessions, "next_cursor": next_cursor }))
                    }
                },
            ),
        );
        let mock = mock_http_app(app).await;
        let results = mock
            .client("token")
            .handle()
            .search_sessions("ws-1", "session")
            .await
            .unwrap();
        assert_eq!(results.len(), 3, "all three pages must be fetched");
        assert_eq!(
            results[0].session_id.to_string(),
            "01900000-0000-7000-8000-000000000100"
        );
        assert_eq!(
            results[2].session_id.to_string(),
            "01900000-0000-7000-8000-000000000300"
        );
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "client must stop once next_cursor is null"
        );
        let _ = mock;
    }

    #[tokio::test]
    async fn search_sessions_caps_cursor_chain_length() {
        // A server that always returns a cursor must not loop forever: the
        // client aborts after MAX_SESSION_PAGES requests.
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_requests = requests.clone();
        let app = axum::Router::new().route(
            "/v1/workspaces/{ws}/sessions/search",
            axum::routing::get(move || {
                let requests = server_requests.clone();
                async move {
                    requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::Json(json!({ "sessions": [], "next_cursor": "forever" }))
                }
            }),
        );
        let mock = mock_http_app(app).await;
        let error = mock
            .client("token")
            .handle()
            .search_sessions("ws-1", "loop")
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("exceeded"),
            "unexpected error: {error}"
        );
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            ServerHandle::MAX_SESSION_PAGES
        );
        let _ = mock;
    }

    #[tokio::test]
    async fn http_client_reports_unreachable() {
        // Nothing listens on this port.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let client = ServerClient::new(format!("http://127.0.0.1:{port}"), "token".into());
        let error = client.health_check().await.unwrap_err();
        assert_eq!(error.code(), "server_unreachable");
    }

    /// Starts an axum mock server and returns its [`MockHttp`] handle.
    async fn mock_http_app(app: axum::Router) -> MockHttp {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let shutdown = async move {
            let _ = shutdown_rx.wait_for(|stop| *stop).await;
        };
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await;
        });
        MockHttp {
            base_url: format!("http://127.0.0.1:{port}"),
            _server: server,
            shutdown: shutdown_tx,
        }
    }

    #[tokio::test]
    async fn http_client_maps_response_contract_violations() {
        // Every endpoint returns 200 with a body that violates the response
        // contract, exercising each method's field-extraction error path.
        let app = axum::Router::new()
            .route(
                "/v1/workspaces",
                axum::routing::post(|| async { axum::Json(json!({})) }),
            )
            .route(
                "/v1/workspaces/{ws}/sessions",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({ "sessions": "not-an-array" })),
                    )
                }),
            )
            .route(
                "/v1/workspaces/{ws}/bindings",
                axum::routing::get(|| async {
                    (axum::http::StatusCode::OK, axum::Json(json!({})))
                }),
            )
            .route(
                "/v1/workspaces/{ws}/sessions/search",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({ "sessions": "not-an-array" })),
                    )
                }),
            )
            .route(
                "/v1/workspaces/{ws}/sessions/exact-title",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({ "sessions": "not-an-array" })),
                    )
                }),
            )
            .route(
                "/v1/sessions/{id}",
                axum::routing::get(|| async {
                    (axum::http::StatusCode::OK, axum::Json(json!({})))
                }),
            )
            .route(
                "/v1/sessions/{id}/fork",
                axum::routing::post(|| async {
                    (axum::http::StatusCode::OK, axum::Json(json!({})))
                }),
            )
            .route(
                "/v1/sessions/{id}/queue",
                axum::routing::post(|| async {
                    (axum::http::StatusCode::OK, axum::Json(json!({})))
                }),
            );
        let mock = mock_http_app(app).await;
        let client = mock.client("token");
        let handle = client.handle();
        let id = SessionId::from_uuid(Uuid::now_v7());

        // resolve_workspace_id: missing workspace_id.
        let error = handle
            .resolve_workspace_id(std::path::Path::new("/tmp"))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("missing workspace_id"),
            "{error}"
        );
        // list_sessions: malformed sessions array.
        let error = handle.list_sessions("ws").await.unwrap_err();
        assert!(
            error.to_string().contains("invalid sessions list"),
            "{error}"
        );
        // bindings_catalog: missing bindings.
        let error = handle.bindings_catalog("ws").await.unwrap_err();
        assert!(error.to_string().contains("missing bindings"), "{error}");
        // search_sessions: malformed results.
        let error = handle.search_sessions("ws", "q").await.unwrap_err();
        assert!(
            error.to_string().contains("invalid search results"),
            "{error}"
        );
        // find_sessions_by_exact_title: malformed results.
        let error = handle
            .find_sessions_by_exact_title("ws", "q")
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("invalid exact-title results"),
            "{error}"
        );
        // snapshot: missing snapshot field.
        let error = handle.snapshot(&id).await.unwrap_err();
        assert!(error.to_string().contains("missing snapshot"), "{error}");
        // fork_session: missing snapshot field.
        let error = handle.fork_session(&id, None).await.unwrap_err();
        assert!(error.to_string().contains("missing snapshot"), "{error}");
        // queue_follow_up: missing position (omitted queue_id is valid legacy v1).
        let error = handle.queue_follow_up(&id, "p", None).await.unwrap_err();
        assert!(error.to_string().contains("missing position"), "{error}");
        let _ = mock;
    }

    #[tokio::test]
    async fn http_client_maps_malformed_payloads_and_status_failures() {
        // Endpoints that return 200 with syntactically invalid JSON or a
        // snapshot field that cannot deserialize.
        let app = axum::Router::new()
            .route(
                "/v1/workspaces/{ws}/sessions",
                axum::routing::get(|| async {
                    (axum::http::StatusCode::OK, "this is not json".to_string())
                }),
            )
            .route(
                "/v1/sessions/{id}",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({ "snapshot": "not-a-snapshot-object" })),
                    )
                }),
            )
            .route(
                "/v1/workspaces/{ws}/bindings",
                axum::routing::get(|| async {
                    // Entry without a binding field → default_binding fails.
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({ "bindings": [{"is_default": true}] })),
                    )
                }),
            )
            .route(
                "/v1/workspaces/{ws}/events",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(json!({ "error": { "message": "boom" } })),
                    )
                }),
            )
            .route(
                "/health",
                axum::routing::get(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
            );
        let mock = mock_http_app(app).await;
        let mut client = mock.client("token");
        let handle = client.handle();
        let id = SessionId::from_uuid(Uuid::now_v7());

        // Invalid JSON body → Failed("invalid JSON from server").
        let error = handle.list_sessions("ws").await.unwrap_err();
        assert!(
            error.to_string().contains("invalid JSON from server"),
            "{error}"
        );
        // Snapshot field that cannot deserialize → Failed("invalid snapshot").
        let error = handle.snapshot(&id).await.unwrap_err();
        assert!(error.to_string().contains("invalid snapshot"), "{error}");
        // Binding entry missing the binding field → Failed.
        let error = client.default_binding("ws").await.unwrap_err();
        assert!(error.to_string().contains("missing binding"), "{error}");
        // open_events on a 500 → Internal.
        let error = client.open_events("ws").await.unwrap_err();
        assert!(matches!(error, ClientError::Internal(_)), "{error:?}");
        // health_check on a 500 → Unreachable.
        let error = client.health_check().await.unwrap_err();
        assert_eq!(error.code(), "server_unreachable");
        let _ = mock;
    }

    #[tokio::test]
    async fn http_client_default_binding_rejects_empty_catalog() {
        let app = axum::Router::new().route(
            "/v1/workspaces/{ws}/bindings",
            axum::routing::get(|| async {
                (
                    axum::http::StatusCode::OK,
                    axum::Json(json!({ "bindings": [] })),
                )
            }),
        );
        let mock = mock_http_app(app).await;
        let mut client = mock.client("token");
        let error = client.default_binding("ws").await.unwrap_err();
        assert!(matches!(error, ClientError::Usage(_)), "{error:?}");
        let _ = mock;
    }

    #[tokio::test]
    async fn http_client_caches_workspace_id_and_maps_try_snapshot() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new()
            .route(
                "/v1/workspaces",
                axum::routing::post({
                    let calls = calls.clone();
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            axum::Json(json!({ "workspace_id": "ws-cached" }))
                        }
                    }
                }),
            )
            .route(
                "/v1/sessions/{id}",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::NOT_FOUND,
                        axum::Json(json!({ "error": { "message": "missing" } })),
                    )
                }),
            );
        let mock = mock_http_app(app).await;
        let mut client = mock.client("token");
        // First resolve hits the server; the second is cached.
        let first = client
            .resolve_workspace(std::path::Path::new("/tmp"))
            .await
            .unwrap();
        let second = client
            .resolve_workspace(std::path::Path::new("/tmp"))
            .await
            .unwrap();
        assert_eq!(first, "ws-cached");
        assert_eq!(second, "ws-cached");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // try_snapshot maps NotFound → None.
        let id = SessionId::from_uuid(Uuid::now_v7());
        let handle = client.handle();
        assert!(handle.try_snapshot(&id).await.unwrap().is_none());
        let _ = mock;
    }

    #[tokio::test]
    async fn http_client_next_event_without_open_fails() {
        let client = ServerClient::new("http://127.0.0.1:1".into(), "token".into());
        let mut client = client;
        let error = client.next_event().await.unwrap_err();
        assert!(
            error.to_string().contains("event stream not open"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn http_client_reports_body_read_failure() {
        // A raw TCP server that sends a successful response header with a
        // Content-Length larger than the body it actually sends, then closes
        // the connection — reqwest fails while reading the body.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                use std::io::Write;
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"short\":",
                );
                let _ = stream.flush();
                // Drop the stream without sending the remaining bytes.
            }
        });
        let client = ServerClient::new(format!("http://127.0.0.1:{port}"), "token".into());
        let error = client.handle().list_sessions("ws").await.unwrap_err();
        // The body read failure maps to a Failed error (not Unreachable).
        assert!(matches!(error, ClientError::Unclassified(_)), "{error:?}");
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn sse_stream_survives_rest_client_timeout() {
        // The SSE stream must NOT inherit the REST client's total timeout.
        // Use a 1s REST timeout and verify the SSE stream stays alive for
        // >2s with events arriving every 500ms.
        use axum::response::sse::{Event, Sse};
        use futures::stream;

        async fn events() -> Sse<impl stream::Stream<Item = Result<Event, std::convert::Infallible>>>
        {
            let s = stream::unfold(0u32, |i| async move {
                if i >= 5 {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                let event = Event::default()
                    .event("session_changed")
                    .data(format!(r#"{{"session_id":"s","revision":{i}}}"#));
                Some((Ok(event), i + 1))
            });
            Sse::new(s)
        }

        let app =
            axum::Router::new().route("/v1/workspaces/{ws}/events", axum::routing::get(events));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let shutdown = async move {
            let _ = shutdown_rx.wait_for(|stop| *stop).await;
        };
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await;
        });
        let mock = MockHttp {
            base_url: format!("http://127.0.0.1:{port}"),
            _server: server,
            shutdown: shutdown_tx,
        };
        // REST timeout = 1s; the SSE stream must survive past it.
        let mut client = mock.client_with_rest_timeout("token", Duration::from_secs(1));
        client.open_events("ws-1").await.unwrap();
        // Read 5 events over 2.5s. If the SSE stream inherited the 1s REST
        // timeout, next_event would return Ok(None) after ~1s and we'd only
        // get ~2 events.
        let mut count = 0;
        for _ in 0..5 {
            let event = client.next_event().await.unwrap();
            assert!(event.is_some(), "stream ended prematurely at event {count}");
            count += 1;
        }
        assert_eq!(count, 5);
        let _ = mock;
    }

    #[tokio::test]
    async fn embedded_server_starts_serves_and_shuts_down() {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join(".git")).unwrap();
        std::fs::create_dir_all(temp.path().join(".latte")).unwrap();
        std::fs::write(
            temp.path().join(".latte/latte-code.jsonc"),
            r#"{version:1,default_model:"main/mock",providers:{main:{type:"openai-chat",models:["mock"],base_url:"http://127.0.0.1:1",api_key:{source:"env",name:"TEST_OPENAI_KEY"}}},verification:{argv:["true"]}}"#,
        )
        .unwrap();
        let embedded = EmbeddedServer::start(temp.path(), home.path())
            .await
            .unwrap();
        let url = embedded.base_url().to_string();
        // Health check without auth.
        let health = reqwest::Client::new()
            .get(format!("{url}/health"))
            .send()
            .await
            .unwrap();
        assert!(health.status().is_success());
        // Authenticated workspace resolve.
        let response = reqwest::Client::new()
            .post(format!("{url}/v1/workspaces"))
            .bearer_auth(embedded.token())
            .json(&json!({ "path": temp.path() }))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        // Unauthenticated request is rejected.
        let unauthorized = reqwest::Client::new()
            .get(format!("{url}/v1/workspaces"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);
        let port: u16 = url.rsplit(':').next().unwrap().parse().unwrap();
        embedded.shutdown().await;
        // The port is released after shutdown.
        assert!(
            tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .is_ok()
        );
    }

    #[test]
    fn map_error_status_covers_all_branches() {
        let body = json!({"error": {"message": "test message"}});
        assert_eq!(
            map_error_status(reqwest::StatusCode::UNAUTHORIZED, &body),
            ClientError::Unauthorized("test message".into())
        );
        assert_eq!(
            map_error_status(reqwest::StatusCode::NOT_FOUND, &body),
            ClientError::NotFound("test message".into())
        );
        assert_eq!(
            map_error_status(reqwest::StatusCode::BAD_REQUEST, &body),
            ClientError::Usage("test message".into())
        );
        assert_eq!(
            map_error_status(reqwest::StatusCode::CONFLICT, &body),
            ClientError::Conflict("test message".into())
        );
        assert_eq!(
            map_error_status(reqwest::StatusCode::UNPROCESSABLE_ENTITY, &body),
            ClientError::IdempotencyMismatch("test message".into())
        );
        assert_eq!(
            map_error_status(reqwest::StatusCode::INTERNAL_SERVER_ERROR, &body),
            ClientError::Internal("500 Internal Server Error: test message".into())
        );
        assert_eq!(
            map_error_status(reqwest::StatusCode::FORBIDDEN, &body),
            ClientError::Unclassified("403 Forbidden: test message".into())
        );
        // Explicit `error.type` classifications take precedence over status code.
        for (error_type, status, expected) in [
            (
                "unauthorized",
                reqwest::StatusCode::FORBIDDEN,
                ClientError::Unauthorized("typed".into()),
            ),
            (
                "not_found",
                reqwest::StatusCode::BAD_REQUEST,
                ClientError::NotFound("typed".into()),
            ),
            (
                "rejected",
                reqwest::StatusCode::UNPROCESSABLE_ENTITY,
                ClientError::Usage("typed".into()),
            ),
            (
                "conflict",
                reqwest::StatusCode::BAD_REQUEST,
                ClientError::Conflict("typed".into()),
            ),
            (
                "idempotency_mismatch",
                reqwest::StatusCode::CONFLICT,
                ClientError::IdempotencyMismatch("typed".into()),
            ),
            (
                "failed",
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                ClientError::Internal("500 Internal Server Error: typed".into()),
            ),
        ] {
            let typed = json!({"error": {"type": error_type, "message": "typed"}});
            assert_eq!(map_error_status(status, &typed), expected);
        }
        // Missing error.message falls back to "server error".
        let empty = json!({});
        assert_eq!(
            map_error_status(reqwest::StatusCode::BAD_REQUEST, &empty),
            ClientError::Usage("server error".into())
        );
    }

    #[test]
    fn render_compact_and_envelope_cover_every_tier_and_idle_reason() {
        use latte_core::{
            ManualCompactionIdleReason as Reason, ManualCompactionResult, ManualCompactionState,
            ManualCompactionTier as Tier,
        };
        let base = snapshot(SessionLifecycle::Ready, vec![]);
        for (state, expected_status, expected_snippet) in [
            (
                ManualCompactionState::Compacted {
                    tier: Tier::Elided,
                    session_revision: 5,
                },
                "completed",
                "session revision 5",
            ),
            (
                ManualCompactionState::Compacted {
                    tier: Tier::Summarized,
                    session_revision: 9,
                },
                "completed",
                "summarized older history",
            ),
            (
                ManualCompactionState::NothingToCompact {
                    reason: Reason::Empty,
                },
                "noop",
                "no conversation history",
            ),
            (
                ManualCompactionState::NothingToCompact {
                    reason: Reason::Disabled,
                },
                "noop",
                "disabled in the resolved profile",
            ),
            (
                ManualCompactionState::NothingToCompact {
                    reason: Reason::BreakerTripped,
                },
                "noop",
                "temporarily unavailable",
            ),
            (
                ManualCompactionState::NothingToCompact {
                    reason: Reason::NothingToCompress,
                },
                "noop",
                "below the smallest compaction boundary",
            ),
        ] {
            let result = ManualCompactionResult {
                snapshot: base.clone(),
                state,
            };
            let envelope = compact_envelope(&result);
            assert_eq!(envelope["status"], expected_status);
            assert!(render_compact(&result).contains(expected_snippet));
        }
    }

    #[test]
    fn resolve_remote_token_uses_explicit_or_file() {
        let tmp = tempfile::tempdir().unwrap();
        // Explicit token wins.
        assert_eq!(
            resolve_remote_token(Some("explicit".into()), tmp.path()).unwrap(),
            "explicit"
        );
        // No explicit token, no file → Usage error.
        assert!(resolve_remote_token(None, tmp.path()).is_err());
        // File token is trimmed.
        std::fs::write(tmp.path().join("server.token"), "  file-token  \n").unwrap();
        assert_eq!(
            resolve_remote_token(None, tmp.path()).unwrap(),
            "file-token"
        );
    }

    // -- TUI operation integration tests (embedded server) -------------------

    /// Sets up an embedded server with a workspace that has a provider config.
    /// Returns the server handle and the workspace id.
    async fn tui_test_server() -> (EmbeddedServer, String, ServerHandle) {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join(".git")).unwrap();
        std::fs::create_dir_all(temp.path().join(".latte")).unwrap();
        std::fs::write(
            temp.path().join(".latte/latte-code.jsonc"),
            r#"{version:1,default_model:"main/mock",providers:{main:{type:"openai-chat",models:["mock"],base_url:"http://127.0.0.1:1",api_key:{source:"env",name:"TEST_OPENAI_KEY"}}},verification:{argv:["true"]}}"#,
        )
        .unwrap();
        let embedded = EmbeddedServer::start(temp.path(), home.path())
            .await
            .unwrap();
        let handle = ServerHandle {
            http: reqwest::Client::new(),
            turn_http: reqwest::Client::new(),
            base_url: embedded.base_url().to_string(),
            token: embedded.token().to_string(),
        };
        let workspace_id = handle.resolve_workspace_id(temp.path()).await.unwrap();
        // Leak temp dirs so the server can read the config for the test's lifetime.
        std::mem::forget(temp);
        std::mem::forget(home);
        (embedded, workspace_id, handle)
    }

    #[tokio::test]
    async fn tui_bindings_catalog_returns_configured_bindings() {
        let (embedded, workspace_id, handle) = tui_test_server().await;
        let bindings = handle.bindings_catalog(&workspace_id).await.unwrap();
        assert!(!bindings.is_empty(), "bindings catalog must not be empty");
        assert!(
            bindings[0].get("binding").is_some(),
            "binding entry must have binding field"
        );
        embedded.shutdown().await;
    }

    #[tokio::test]
    async fn tui_search_sessions_returns_empty_for_unknown_query() {
        let (embedded, workspace_id, handle) = tui_test_server().await;
        let results = handle
            .search_sessions(&workspace_id, "nonexistent-session-xyz")
            .await
            .unwrap();
        assert!(results.is_empty());
        embedded.shutdown().await;
    }

    #[tokio::test]
    async fn tui_rename_session_returns_not_found_for_unknown_id() {
        let (embedded, _workspace_id, handle) = tui_test_server().await;
        let unknown_id = SessionId::from_uuid(Uuid::now_v7());
        let result = handle.rename_session(&unknown_id, "new title").await;
        assert!(matches!(result, Err(ClientError::NotFound(_))));
        embedded.shutdown().await;
    }

    #[tokio::test]
    async fn tui_fork_session_returns_not_found_for_unknown_id() {
        let (embedded, _workspace_id, handle) = tui_test_server().await;
        let unknown_id = SessionId::from_uuid(Uuid::now_v7());
        let result = handle.fork_session(&unknown_id, None).await;
        assert!(matches!(result, Err(ClientError::NotFound(_))));
        embedded.shutdown().await;
    }

    #[tokio::test]
    async fn tui_switch_model_returns_error_for_unknown_id() {
        let (embedded, _workspace_id, handle) = tui_test_server().await;
        let unknown_id = SessionId::from_uuid(Uuid::now_v7());
        // The server may reject the invalid binding (400) before checking
        // the session (404); either proves the HTTP round-trip works.
        let result = handle
            .switch_model(&unknown_id, 0, &json!({"version": 1}))
            .await;
        assert!(result.is_err(), "switch_model on unknown session must fail");
        embedded.shutdown().await;
    }

    #[tokio::test]
    async fn tui_queue_follow_up_returns_not_found_for_unknown_id() {
        let (embedded, _workspace_id, handle) = tui_test_server().await;
        let unknown_id = SessionId::from_uuid(Uuid::now_v7());
        let result = handle.queue_follow_up(&unknown_id, "prompt", None).await;
        assert!(matches!(result, Err(ClientError::NotFound(_))));
        embedded.shutdown().await;
    }

    #[tokio::test]
    async fn tui_provide_input_returns_not_found_for_unknown_id() {
        let (embedded, _workspace_id, handle) = tui_test_server().await;
        let unknown_id = SessionId::from_uuid(Uuid::now_v7());
        let result = handle
            .provide_input(&unknown_id, 0, 0, "req-1", "value")
            .await;
        assert!(matches!(result, Err(ClientError::NotFound(_))));
        embedded.shutdown().await;
    }

    #[tokio::test]
    async fn tui_provide_input_rejects_legacy_200_snapshot_when_turn_cancelled_without_input_card()
    {
        let sid = SessionId::from_uuid(Uuid::now_v7());
        let tid = TurnId::from_uuid(Uuid::now_v7());
        let snap = SessionSnapshot {
            session_id: sid,
            session_revision: 3,
            sequence: 2,
            lifecycle: SessionLifecycle::Failed,
            permission_mode: latte_core::PermissionMode::Ask,
            permission_mode_version: 0,
            binding: binding(),
            latest_turn_id: Some(tid),
            active_turn_id: None,
            pending: None,
            turns: vec![latte_core::SessionTurnSummary {
                turn_id: tid,
                parent_turn_id: None,
                turn_ordinal: 1,
                status: latte_core::SessionTurnStatus::Failed,
                turn_revision: 2,
                completed_at_ms: Some(10),
                failure_code: Some(latte_core::FailureCode::Cancelled),
            }],
            transcript: latte_core::TranscriptPage {
                entries: Vec::new(),
                next_after: None,
                has_more: false,
            },
            focus: None,
        };
        let app = axum::Router::new().route(
            "/v1/sessions/{id}/input",
            axum::routing::post(move || {
                let snap = snap.clone();
                async move { axum::Json(json!({ "snapshot": snap })) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let handle = ServerClient::new(url, "tok".into()).handle();
        let err = handle
            .provide_input(&sid, 2, 1, "req-1", "answer")
            .await
            .unwrap_err();
        assert!(
            matches!(err, ClientError::Conflict(ref msg) if msg.contains("turn cancelled before input was committed")),
            "expected Conflict, got {err:?}"
        );
        server_task.abort();
    }

    #[tokio::test]
    async fn tui_resolve_permission_returns_not_found_for_unknown_id() {
        let (embedded, _workspace_id, handle) = tui_test_server().await;
        let unknown_id = SessionId::from_uuid(Uuid::now_v7());
        let result = handle
            .resolve_permission(&unknown_id, 0, 0, "req-1", true)
            .await;
        assert!(matches!(result, Err(ClientError::NotFound(_))));
        embedded.shutdown().await;
    }

    #[tokio::test]
    async fn tui_reconcile_effect_returns_not_found_for_unknown_id() {
        let (embedded, _workspace_id, handle) = tui_test_server().await;
        let unknown_id = SessionId::from_uuid(Uuid::now_v7());
        let result = handle.reconcile_effect(&unknown_id, "effect-1").await;
        assert!(matches!(result, Err(ClientError::NotFound(_))));
        embedded.shutdown().await;
    }

    #[tokio::test]
    async fn tui_server_handle_is_cloneable() {
        let (embedded, _workspace_id, handle) = tui_test_server().await;
        let cloned = handle.clone();
        assert_eq!(handle.base_url, cloned.base_url);
        assert_eq!(handle.token, cloned.token);
        embedded.shutdown().await;
    }

    #[tokio::test]
    async fn tui_client_handle_returns_cloneable_handle() {
        let (embedded, workspace_id, _handle) = tui_test_server().await;
        let client = ServerClient::new(
            embedded.base_url().to_string(),
            embedded.token().to_string(),
        );
        let handle = client.handle();
        // The handle can make independent HTTP calls.
        let bindings = handle.bindings_catalog(&workspace_id).await.unwrap();
        assert!(!bindings.is_empty());
        embedded.shutdown().await;
    }

    // -- SSE parsing edge cases ---------------------------------------------

    #[test]
    fn parse_sse_frame_rejects_malformed_and_missing_fields() {
        // Invalid JSON data.
        assert_eq!(parse_sse_frame(Some("session_changed"), "not json"), None);
        // session_changed missing session_id / revision.
        assert_eq!(parse_sse_frame(Some("session_changed"), "{}"), None);
        assert_eq!(
            parse_sse_frame(Some("session_changed"), r#"{"session_id":"s"}"#),
            None
        );
        assert_eq!(
            parse_sse_frame(Some("session_changed"), r#"{"revision":3}"#),
            None
        );
        assert_eq!(
            parse_sse_frame(Some("session_changed"), r#"{"session_id":7,"revision":1}"#),
            None
        );
        // Fields present but wrong type.
        assert_eq!(
            parse_sse_frame(
                Some("session_changed"),
                r#"{"session_id":"s","revision":"not-a-number"}"#
            ),
            None
        );
        // progress missing session_id / turn_id / progress.
        assert_eq!(parse_sse_frame(Some("progress"), "{}"), None);
        assert_eq!(
            parse_sse_frame(Some("progress"), r#"{"session_id":"s"}"#),
            None
        );
        assert_eq!(
            parse_sse_frame(Some("progress"), r#"{"session_id":"s","turn_id":"r"}"#),
            None
        );
        // progress fields present but wrong type.
        assert_eq!(
            parse_sse_frame(
                Some("progress"),
                r#"{"session_id":"s","turn_id":123,"progress":{}}"#
            ),
            None
        );
        // progress is cloned verbatim (type not validated at parse time).
        assert_eq!(
            parse_sse_frame(
                Some("progress"),
                r#"{"session_id":"s","turn_id":"r","progress":"not-an-object"}"#
            ),
            Some(StreamEvent::Progress {
                session_id: "s".into(),
                turn_id: "r".into(),
                progress: json!("not-an-object"),
            })
        );
        // progress with all fields decodes.
        assert_eq!(
            parse_sse_frame(
                Some("progress"),
                r#"{"session_id":"s","turn_id":"r","progress":{"type":"assistant_delta","turn_id":"r","text":"hi"}}"#
            ),
            Some(StreamEvent::Progress {
                session_id: "s".into(),
                turn_id: "r".into(),
                progress: json!({"type":"assistant_delta","turn_id":"r","text":"hi"}),
            })
        );
        // resync_required ignores the payload shape.
        assert_eq!(
            parse_sse_frame(Some("resync_required"), "{}"),
            Some(StreamEvent::ResyncRequired)
        );
        // Unknown / absent event types.
        assert_eq!(parse_sse_frame(Some("unknown"), "{}"), None);
        assert_eq!(parse_sse_frame(None, "{}"), None);
    }

    #[test]
    fn sse_decoder_accumulates_multiline_data_and_ignores_comments() {
        let mut decoder = SseDecoder::default();
        // Comments and unknown fields are ignored.
        assert_eq!(decoder.line(": keepalive"), None);
        assert_eq!(decoder.line("id: 42"), None);
        assert_eq!(decoder.line("event: session_changed"), None);
        // Multi-line data payloads are joined with newlines.
        assert_eq!(decoder.line("data: {\"session_id\":\"s\","), None);
        assert_eq!(decoder.line("data: \"revision\": 7}"), None);
        assert_eq!(
            decoder.line(""),
            Some(StreamEvent::SessionChanged {
                session_id: "s".into(),
                session_revision: 7,
            })
        );
        // State is reset after dispatch.
        assert_eq!(decoder.event_type, None);
        assert_eq!(decoder.data, "");
        assert_eq!(decoder.line(""), None);
    }

    // -- rendering edge cases ------------------------------------------------

    #[test]
    fn render_session_text_covers_non_terminal_and_message_kinds() {
        // Non-terminal snapshot: status comes from lifecycle_name, not classify.
        let mut snap = snapshot(SessionLifecycle::Running, vec![]);
        snap.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(Uuid::now_v7()),
            sequence: 0,
            turn_id: None,
            kind: TranscriptKind::Assistant,
            text: "working on it".into(),
            payload: None,
            source_key: "test".into(),
            created_at_ms: 1,
        });
        let text = render_session_text(&snap);
        assert!(text.contains(": running (revision 1)"), "{text}");
        assert!(text.contains("working on it"), "{text}");

        // Failure entries are surfaced too.
        let mut snap = snapshot(SessionLifecycle::Failed, vec![]);
        snap.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(Uuid::now_v7()),
            sequence: 0,
            turn_id: None,
            kind: TranscriptKind::Failure,
            text: "boom".into(),
            payload: None,
            source_key: "test".into(),
            created_at_ms: 2,
        });
        let text = render_session_text(&snap);
        assert!(text.contains("boom"), "{text}");

        // Only the latest assistant/failure entry is appended.
        let mut snap = snapshot(SessionLifecycle::Running, vec![]);
        snap.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(Uuid::now_v7()),
            sequence: 0,
            turn_id: None,
            kind: TranscriptKind::Assistant,
            text: "first".into(),
            payload: None,
            source_key: "test".into(),
            created_at_ms: 3,
        });
        snap.transcript.entries.push(TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(Uuid::now_v7()),
            sequence: 1,
            turn_id: None,
            kind: TranscriptKind::Assistant,
            text: "second".into(),
            payload: None,
            source_key: "test".into(),
            created_at_ms: 4,
        });
        let text = render_session_text(&snap);
        assert!(text.contains("second"), "{text}");
        assert!(!text.contains("first"), "{text}");

        // No assistant/failure entry → no message appended.
        let snap = snapshot(SessionLifecycle::Running, vec![]);
        let text = render_session_text(&snap);
        assert!(!text.contains('\n'), "{text}");
    }

    // -- cancel injection into every select! arm -----------------------------

    #[tokio::test]
    async fn run_session_cancel_during_binding_returns_cancelled() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut server = MockServer::new();
        server.park_binding = true;
        server.binding_signal = Some(tx);
        let cancel = async {
            let _ = rx.await;
        };
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
        assert!(server.created.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_session_cancel_during_create_cancels_session() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut server = MockServer::new();
        server.park_create = true;
        server.create_signal = Some(tx);
        // cancel_session fetches one last snapshot before cancelling.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        let cancel = async {
            let _ = rx.await;
        };
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
        // The session may have been created server-side, so cancel_session
        // best-effort cancels it.
        assert_eq!(server.cancelled.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_session_propagates_create_failure() {
        let mut server = MockServer::new();
        server.fail_create = true;
        let error = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(error, ClientError::Unclassified("create rejected".into()));
    }

    #[tokio::test]
    async fn resume_session_rejects_bad_session_id() {
        let mut server = MockServer::new();
        let error = resume_session(
            &mut server,
            Path::new("/workspace"),
            "not-a-uuid",
            "continue",
            &mut |_| {},
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ClientError::Usage(_)), "{error:?}");
    }

    #[tokio::test]
    async fn resume_session_cancel_during_resolve_returns_cancelled() {
        let mut server = MockServer::new();
        server.park_resolve = true;
        let result = resume_session(
            &mut server,
            Path::new("/workspace"),
            "01900000-0000-7000-8000-000000000001",
            "continue",
            &mut |_| {},
            std::future::ready(()),
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
    }

    #[tokio::test]
    async fn resume_session_cancel_during_snapshot_returns_cancelled() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut server = MockServer::new();
        *server.snapshot_gate.lock().unwrap() = Some((1, tx));
        server.park_snapshot = true;
        // cancel_session fetches one last snapshot before cancelling.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        let cancel = async {
            let _ = rx.await;
        };
        let result = resume_session(
            &mut server,
            Path::new("/workspace"),
            "01900000-0000-7000-8000-000000000001",
            "continue",
            &mut |_| {},
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
    }

    #[tokio::test]
    async fn resume_session_cancel_during_follow_up_returns_cancelled() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut server = MockServer::new();
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        // cancel_session fetches one last snapshot before cancelling.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.park_follow_up = true;
        server.follow_up_signal = Some(tx);
        let cancel = async {
            let _ = rx.await;
        };
        let result = resume_session(
            &mut server,
            Path::new("/workspace"),
            "01900000-0000-7000-8000-000000000001",
            "continue",
            &mut |_| {},
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
        assert_eq!(server.cancelled.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_session_cancel_during_pre_terminal_check() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut server = MockServer::new();
        *server.snapshot_gate.lock().unwrap() = Some((1, tx));
        server.park_snapshot = true;
        // cancel_session fetches one last snapshot before cancelling.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        let cancel = async {
            let _ = rx.await;
        };
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
        assert_eq!(server.cancelled.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_session_cancel_during_open_events() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut server = MockServer::new();
        server.observe_signal = Some(tx);
        server.park_open = true;
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        // cancel_session fetches one last snapshot before cancelling.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        let cancel = async {
            let _ = rx.await;
        };
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
        assert_eq!(server.cancelled.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_session_cancel_during_post_terminal_check() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut server = MockServer::new();
        *server.snapshot_gate.lock().unwrap() = Some((2, tx));
        server.park_snapshot = true;
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        // cancel_session fetches one last snapshot before cancelling.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        let cancel = async {
            let _ = rx.await;
        };
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
        assert_eq!(server.cancelled.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_session_cancel_during_reconnect_resync() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut server = MockServer::new();
        *server.snapshot_gate.lock().unwrap() = Some((3, tx));
        server.park_snapshot = true;
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        // reconnect resync snapshot + cancel_session snapshot.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.end_stream();
        let cancel = async {
            let _ = rx.await;
        };
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
        assert_eq!(server.cancelled.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_session_cancel_during_reconnect_backoff() {
        // The mock responds instantly, so by the time the 250ms reconnect
        // backoff starts the timed cancel is already pending — the backoff
        // select! is cancel-aware without any parking.
        let mut server = MockServer::new();
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.end_stream();
        // reconnect resync snapshot + cancel_session snapshot.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        let cancel = tokio::time::sleep(Duration::from_millis(50));
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
        assert_eq!(server.cancelled.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_session_cancel_during_post_reconnect_resync() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut server = MockServer::new();
        *server.snapshot_gate.lock().unwrap() = Some((4, tx));
        server.park_snapshot = true;
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.end_stream();
        // reconnect resync snapshot; the gate parks the post-reconnect resync.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        // cancel_session fetches one last snapshot before cancelling.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        let cancel = async {
            let _ = rx.await;
        };
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
        assert_eq!(server.cancelled.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_session_cancel_during_changed_resync() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut server = MockServer::new();
        *server.snapshot_gate.lock().unwrap() = Some((3, tx));
        server.park_snapshot = true;
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        // cancel_session fetches one last snapshot before cancelling.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_event(StreamEvent::SessionChanged {
            session_id: "self".into(),
            session_revision: 2,
        });
        let cancel = async {
            let _ = rx.await;
        };
        let result = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            cancel,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code(), 130);
        assert_eq!(result.status(), "cancelled");
        assert_eq!(server.cancelled.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_session_propagates_reconnect_open_failure() {
        let mut server = MockServer::new();
        server.fail_reopen = true;
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        server.end_stream();
        // The reconnect resync needs a snapshot before open_events fails.
        server.push_snapshot(snapshot(SessionLifecycle::Running, vec![]));
        let error = run_session(
            &mut server,
            Path::new("/workspace"),
            "x",
            None,
            &mut |_| {},
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            ClientError::Unclassified("reconnect rejected".into())
        );
    }

    #[tokio::test]
    async fn set_permission_mode_versioned_validates_committed_mode_and_version_receipt() {
        let step = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_step = step.clone();
        let app = axum::Router::new().route(
            "/v1/sessions/{id}/permission-mode",
            axum::routing::post(move || {
                let step = server_step.clone();
                async move {
                    match step.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                        0 => axum::Json(json!({
                            "session_id": "s1",
                            "permission_mode": "auto_edit",
                            "permission_mode_version": 4,
                        })),
                        1 => axum::Json(json!({
                            "session_id": "s1",
                            "permission_mode_version": 5,
                        })),
                        _ => axum::Json(json!({
                            "session_id": "s1",
                            "permission_mode": "ask",
                        })),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.wait_for(|stop| *stop).await;
                })
                .await;
        });
        let mock = MockHttp {
            base_url: format!("http://127.0.0.1:{port}"),
            _server: server,
            shutdown: shutdown_tx,
        };
        let handle = mock.client("token").handle();
        let sid = SessionId::from_uuid(Uuid::now_v7());
        assert_eq!(
            handle
                .set_permission_mode_versioned(&sid, latte_core::PermissionMode::AutoEdit, Some(3),)
                .await
                .unwrap(),
            (latte_core::PermissionMode::AutoEdit, 4)
        );
        assert!(
            handle
                .set_permission_mode_versioned(&sid, latte_core::PermissionMode::Ask, Some(4))
                .await
                .is_err()
        );
        assert!(
            handle
                .set_permission_mode_versioned(&sid, latte_core::PermissionMode::Ask, None)
                .await
                .is_err()
        );
        let _ = mock;
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn queue_follow_up_and_status_and_sse_queue_status_round_trip() {
        let dispatched_tid = latte_core::TurnId::from_uuid(Uuid::now_v7());
        assert_eq!(
            parse_sse_frame(
                Some("queue_status"),
                r#"{"session_id":"s1","queue_id":"q1","status":{"status":"rejected","expected_permission_mode":"ask","actual_permission_mode":"full_auto"}}"#,
            ),
            Some(StreamEvent::QueueStatus {
                session_id: "s1".into(),
                queue_id: "q1".into(),
                status: latte_core::QueuedFollowUpStatus::Rejected {
                    expected_permission_mode: latte_core::PermissionMode::Ask,
                    actual_permission_mode: latte_core::PermissionMode::FullAuto,
                },
            })
        );
        assert_eq!(
            parse_sse_frame(
                Some("queue_status"),
                &format!(
                    r#"{{"session_id":"s1","queue_id":"q2","status":{{"status":"dispatched","turn_id":"{dispatched_tid}"}}}}"#
                ),
            ),
            Some(StreamEvent::QueueStatus {
                session_id: "s1".into(),
                queue_id: "q2".into(),
                status: latte_core::QueuedFollowUpStatus::Dispatched {
                    turn_id: dispatched_tid,
                },
            })
        );
        assert_eq!(
            parse_sse_frame(
                Some("queue_status"),
                r#"{"session_id":"s1","queue_id":"q3","status":{"status":"discarded"}}"#,
            ),
            Some(StreamEvent::QueueStatus {
                session_id: "s1".into(),
                queue_id: "q3".into(),
                status: latte_core::QueuedFollowUpStatus::Discarded,
            })
        );
        assert!(parse_sse_frame(Some("queue_status"), r#"{"session_id":"s1"}"#).is_none());

        let tid_for_mock = dispatched_tid;
        let app = axum::Router::new()
            .route(
                "/v1/sessions/{id}/queue",
                axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                    match body.get("prompt").and_then(Value::as_str) {
                        Some("no-pos") => axum::Json(json!({ "queue_id": "q-no-pos" })),
                        Some("legacy-v1") => axum::Json(json!({ "position": 1 })),
                        Some("bad-qid") => axum::Json(json!({ "queue_id": "", "position": 1 })),
                        _ => axum::Json(json!({ "queue_id": "q-ok", "position": 1 })),
                    }
                }),
            )
            .route(
                "/v1/sessions/{id}/queue/{qid}",
                axum::routing::get(
                    move |axum::extract::Path((_id, qid)): axum::extract::Path<(
                        String,
                        String,
                    )>| async move {
                        match qid.as_str() {
                            "q-queued" => {
                                axum::Json(json!({ "queue_id": qid, "status": "queued" }))
                            }
                            "q-disp" => axum::Json(json!({
                                "queue_id": qid,
                                "status": "dispatched",
                                "turn_id": tid_for_mock,
                            })),
                            "q-disc" => {
                                axum::Json(json!({ "queue_id": qid, "status": "discarded" }))
                            }
                            "q-exp" => axum::Json(json!({ "queue_id": qid, "status": "expired" })),
                            "q-rej" => axum::Json(json!({
                                "queue_id": qid,
                                "status": "rejected",
                                "expected_permission_mode": "ask",
                                "actual_permission_mode": "full_auto",
                            })),
                            _ => axum::Json(json!({ "queue_id": qid, "status": "rejected" })),
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.wait_for(|stop| *stop).await;
                })
                .await;
        });
        let mock = MockHttp {
            base_url: format!("http://127.0.0.1:{port}"),
            _server: server,
            shutdown: shutdown_tx,
        };
        let handle = mock.client("token").handle();
        let sid = SessionId::from_uuid(Uuid::now_v7());
        assert_eq!(
            handle
                .queue_follow_up(&sid, "hi", Some(latte_core::PermissionMode::Ask))
                .await
                .unwrap(),
            (Some("q-ok".to_owned()), 1)
        );
        // Legacy v1 server response `202 {"position": 1}` without `queue_id` succeeds cleanly.
        assert_eq!(
            handle
                .queue_follow_up(&sid, "legacy-v1", None)
                .await
                .unwrap(),
            (None, 1)
        );
        assert!(handle.queue_follow_up(&sid, "bad-qid", None).await.is_err());
        assert!(
            handle
                .queue_follow_up(&sid, "no-pos", None)
                .await
                .unwrap_err()
                .to_string()
                .contains("missing position")
        );
        assert_eq!(
            handle
                .queued_follow_up_status(&sid, "q-queued")
                .await
                .unwrap(),
            latte_core::QueuedFollowUpStatus::Queued
        );
        assert_eq!(
            handle
                .queued_follow_up_status(&sid, "q-disp")
                .await
                .unwrap(),
            latte_core::QueuedFollowUpStatus::Dispatched {
                turn_id: dispatched_tid,
            }
        );
        assert_eq!(
            handle
                .queued_follow_up_status(&sid, "q-disc")
                .await
                .unwrap(),
            latte_core::QueuedFollowUpStatus::Discarded
        );
        assert_eq!(
            handle.queued_follow_up_status(&sid, "q-exp").await.unwrap(),
            latte_core::QueuedFollowUpStatus::Expired
        );
        assert_eq!(
            handle.queued_follow_up_status(&sid, "q-rej").await.unwrap(),
            latte_core::QueuedFollowUpStatus::Rejected {
                expected_permission_mode: latte_core::PermissionMode::Ask,
                actual_permission_mode: latte_core::PermissionMode::FullAuto,
            }
        );
        assert!(handle.queued_follow_up_status(&sid, "q-bad").await.is_err());
        let _ = mock;
    }

    #[tokio::test]
    async fn long_turn_endpoints_outlive_short_control_plane_rest_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sid = SessionId::from_uuid(Uuid::now_v7());
        let snap = snapshot(SessionLifecycle::Ready, Vec::new());
        let snap_perm = snap.clone();
        let snap_in = snap.clone();
        let snap_cmp = snap.clone();
        let snap_get = snap;
        let app = axum::Router::new()
            .route(
                "/v1/sessions/{id}",
                axum::routing::get(move || {
                    let s = snap_get.clone();
                    async move {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        axum::Json(json!({ "snapshot": s }))
                    }
                }),
            )
            .route(
                "/v1/sessions/{id}/permissions/{req_id}",
                axum::routing::post(move || {
                    let s = snap_perm.clone();
                    async move {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        axum::Json(json!({ "snapshot": s }))
                    }
                }),
            )
            .route(
                "/v1/sessions/{id}/input",
                axum::routing::post(move || {
                    let s = snap_in.clone();
                    async move {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        axum::Json(json!({ "snapshot": s }))
                    }
                }),
            )
            .route(
                "/v1/sessions/{id}/compact",
                axum::routing::post(move || {
                    let s = snap_cmp.clone();
                    async move {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        axum::Json(json!({
                            "snapshot": s,
                            "state": latte_core::ManualCompactionState::NothingToCompact {
                                reason: latte_core::ManualCompactionIdleReason::Empty
                            }
                        }))
                    }
                }),
            );
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.wait_for(|stop| *stop).await;
                })
                .await;
        });
        let mock = MockHttp {
            base_url: format!("http://127.0.0.1:{port}"),
            _server: server,
            shutdown: shutdown_tx,
        };
        let handle = mock
            .client_with_rest_timeout("token", Duration::from_millis(120))
            .handle();

        // Short control-plane GET enforces the 120ms REST timeout.
        assert!(handle.snapshot(&sid).await.is_err());

        // Turn-resuming / provider-calling endpoints use `turn_http` and succeed past 120ms.
        handle
            .resolve_permission(&sid, 1, 1, "perm-1", true)
            .await
            .expect("resolve_permission must not inherit short REST timeout");
        handle
            .provide_input(&sid, 1, 1, "in-1", "ok")
            .await
            .expect("provide_input must not inherit short REST timeout");
        handle
            .compact_session(&sid)
            .await
            .expect("compact_session must not inherit short REST timeout");
        let _ = mock;
    }

    #[tokio::test]
    async fn server_handle_transcript_before_fetches_older_page_and_rejects_malformed_json() {
        let sid = SessionId::from_uuid(Uuid::now_v7());
        let bad_sid = SessionId::from_uuid(Uuid::now_v7());
        let ok_sid = sid;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().route(
            "/v1/sessions/{id}/transcript",
            axum::routing::get(
                move |axum::extract::Path(id): axum::extract::Path<String>,
                      axum::extract::Query(params): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| async move {
                    if id == ok_sid.to_string() {
                        assert_eq!(params.get("before").map(String::as_str), Some("42"));
                        assert_eq!(params.get("limit").map(String::as_str), Some("100"));
                        axum::Json(json!({
                            "entries": [],
                            "next_after": 41,
                            "has_more": true
                        }))
                    } else {
                        axum::Json(json!({ "unexpected": true }))
                    }
                },
            ),
        );
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.wait_for(|stop| *stop).await;
                })
                .await;
        });
        let mock = MockHttp {
            base_url: format!("http://127.0.0.1:{port}"),
            _server: server,
            shutdown: shutdown_tx,
        };
        let handle = mock.client("token").handle();
        let page = handle.transcript_before(&sid, 42, 100).await.unwrap();
        assert!(page.entries.is_empty());
        assert_eq!(page.next_after, Some(41));
        assert!(page.has_more);
        assert!(matches!(
            handle.transcript_before(&bad_sid, 10, 10).await,
            Err(ClientError::Unclassified(_))
        ));
    }
}
