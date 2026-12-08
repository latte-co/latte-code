//! Additive v2 conversation-session protocol.
//!
//! This module intentionally does not alter any v1 command, event, or turn
//! representation.  A decoder which only understands protocol v1 can keep
//! reading its existing records byte-for-byte, while v2 consumers use the
//! separate envelopes below.

use crate::{
    EffectId, ProjectKey, SessionCommandId, SessionEventId, SessionId, TranscriptEntryId, TurnId,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, sync::LazyLock};

/// Version of the additive conversation protocol.
pub const SESSION_PROTOCOL_VERSION: u16 = 2;
/// Maximum durable display text accepted by the session protocol.
pub const SESSION_TEXT_CAP_BYTES: usize = 64 * 1024;
/// Maximum number of bytes in an accepted `OpenAI` Chat-compatible tool-call ID.
pub const OPENAI_CHAT_TOOL_CALL_ID_MAX_BYTES: usize = 256;

/// Returns whether an untrusted provider-issued opaque identifier is safe to
/// use as a durable protocol identifier.
///
/// The accepted grammar is the deliberately small ASCII subset
/// `[A-Za-z0-9_-]{1,256}`. `OpenAI`'s normal `call_…` IDs fit this grammar, as
/// do safe IDs from compatible Chat backends. In particular, it excludes
/// assignment separators, whitespace, controls, and Unicode lookalikes. Those
/// characters can be transformed by transcript redaction, so accepting them
/// would make a provider identity unsuitable as a durable effect key.
///
/// This rule applies to provider-issued tool-call and input-request
/// identifiers. It does not classify ordinary code or tool input such as
/// `token=value` as invalid.
#[must_use]
pub fn valid_openai_chat_opaque_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= OPENAI_CHAT_TOOL_CALL_ID_MAX_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// Returns whether a provider-issued Chat-compatible tool-call ID is safe.
#[must_use]
pub fn valid_openai_chat_tool_call_id(id: &str) -> bool {
    valid_openai_chat_opaque_id(id)
}

/// Returns whether a provider-issued Chat-compatible input-request ID is
/// safe. Input IDs become durable request, deduplication, and transcript keys
/// just like tool-call IDs, so they deliberately share the exact grammar.
#[must_use]
pub fn valid_openai_chat_input_request_id(id: &str) -> bool {
    valid_openai_chat_opaque_id(id)
}

/// Lifecycle of the conversation projection, distinct from its child turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLifecycle {
    /// A session may receive a follow-up. Its newest child either completed,
    /// failed with an explicitly retryable runtime error, or was denied a
    /// requested permission. `Ready` answers "can the session continue", not
    /// "did the last turn succeed": a denied turn leaves the session ready.
    Ready,
    /// The active child is talking to a provider or preparing work.
    Running,
    /// The active child requires an explicit permission decision.
    WaitingPermission,
    /// The active child requires non-secret user input.
    WaitingInput,
    /// Provider work was interrupted before an external effect started.
    Interrupted,
    /// A terminal child failure which cannot be continued.
    Failed,
    /// An external effect may have happened and must be reconciled first.
    ReconciliationRequired,
}

impl SessionLifecycle {
    #[must_use]
    pub const fn accepts_follow_up(self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// Observable lifecycle of one queued follow-up item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum QueuedFollowUpStatus {
    Queued,
    Dispatched {
        turn_id: TurnId,
    },
    Rejected {
        expected_permission_mode: PermissionMode,
        actual_permission_mode: PermissionMode,
    },
    Discarded,
    Expired,
}

/// Session-scoped permission posture enforced by `latte-engine`.
///
/// Hard safety boundaries (workspace path containment, symlink mutation
/// refusal, `deny_globs`, and destructive command blocks) remain enforced
/// unconditionally in every mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Ask before file mutations and non-allowlisted process executions.
    #[default]
    Ask,
    /// Auto-allow workspace-contained file mutations (`edit_file`, `write_file`);
    /// continue asking for non-allowlisted process executions.
    #[serde(alias = "auto-edit")]
    AutoEdit,
    /// Auto-allow workspace-contained file mutations and non-denied process executions.
    #[serde(alias = "full-auto", alias = "auto")]
    FullAuto,
}

impl PermissionMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::AutoEdit => "auto_edit",
            Self::FullAuto => "full_auto",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::AutoEdit => "Auto-edit",
            Self::FullAuto => "Full-auto",
        }
    }

    #[must_use]
    pub const fn card_label(self) -> &'static str {
        match self {
            Self::Ask => "Ask mode",
            Self::AutoEdit => "Auto-edit mode",
            Self::FullAuto => "Full-auto mode",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Ask => Self::AutoEdit,
            Self::AutoEdit => Self::FullAuto,
            Self::FullAuto => Self::Ask,
        }
    }

    /// Parses a user-supplied permission mode identifier.
    ///
    /// # Errors
    ///
    /// Returns a human-readable message when `value` is not a recognized mode.
    pub fn parse_mode(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ask" => Ok(Self::Ask),
            "auto_edit" | "auto-edit" | "autoedit" => Ok(Self::AutoEdit),
            "full_auto" | "full-auto" | "fullauto" | "auto" => Ok(Self::FullAuto),
            other => Err(format!(
                "invalid permission mode `{other}`; expected `ask`, `auto-edit`, or `full-auto`"
            )),
        }
    }
}

/// Outcome of a session create operation.
#[derive(Clone, Debug, PartialEq)]
pub enum CreateOutcome<T = SessionSnapshot> {
    /// A new session was created.
    Created(T),
    /// The session already existed (idempotent replay).
    Replayed(T),
}

/// Error class for a session-create acceptance failure, carried by the
/// durable-acceptance signal so the HTTP layer can map it to the right status
/// code without inspecting error strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreateAcceptError {
    /// A durable command-id reuse with a different payload. Maps to 422
    /// Unprocessable Entity (idempotency mismatch).
    IdempotencyMismatch(String),
    /// A non-replay create for an already-existing session, or a revision
    /// conflict. Maps to 409 Conflict.
    Conflict(String),
    /// Any other acceptance failure. Maps to 500.
    Failed(String),
}

/// Tier that performed an idle-only manual compaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualCompactionTier {
    /// Deterministic tool-result skeletons; no model request was made.
    Elided,
    /// Model-generated summary.
    Summarized,
}

/// Machine-stable reason a manual compaction had nothing to do. The session
/// is unchanged in every case.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualCompactionIdleReason {
    /// No durable conversation history exists yet.
    Empty,
    /// The resolved compaction strategy is `Off`.
    Disabled,
    /// The process-local summarizer-failure breaker is open (clears on
    /// restart).
    BreakerTripped,
    /// The history does not reach a compressible boundary (a single,
    /// newest-always-retained segment).
    NothingToCompress,
}

/// Outcome state of an explicit idle-only manual compaction request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualCompactionState {
    /// A durable compaction card was appended; later windows project from it.
    Compacted {
        tier: ManualCompactionTier,
        /// Session revision after the card append.
        #[serde(rename = "revision", alias = "session_revision")]
        session_revision: u64,
    },
    /// Nothing to compact; the session is unchanged.
    NothingToCompact { reason: ManualCompactionIdleReason },
}

/// Snapshot plus outcome state returned by the manual-compact surface.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManualCompactionResult {
    pub snapshot: SessionSnapshot,
    pub state: ManualCompactionState,
}

/// A serializable copy of every semantic provider-binding field.  Credential
/// *values* are intentionally absent; only the stable non-secret reference
/// and generation are durable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionProviderBinding {
    /// Schema version of the provider-binding record itself (not the session protocol).
    #[serde(rename = "version", alias = "binding_version")]
    pub binding_version: u32,
    pub provider_name: String,
    pub provider_type: String,
    pub protocol: String,
    pub model: String,
    pub config_fingerprint: String,
    pub tools_fingerprint: String,
    pub aliases: BTreeMap<String, String>,
    pub credential_ref_id: String,
    pub data_scope_id: String,
    pub credential_generation: u64,
}

impl SessionProviderBinding {
    /// Validates fields before any credential resolution or history egress.
    ///
    /// # Errors
    ///
    /// Returns a secret-safe explanation when a binding field is malformed.
    pub fn validate(&self) -> Result<(), String> {
        for (name, value) in [
            ("provider_name", &self.provider_name),
            ("provider_type", &self.provider_type),
            ("protocol", &self.protocol),
            ("model", &self.model),
            ("config_fingerprint", &self.config_fingerprint),
            ("tools_fingerprint", &self.tools_fingerprint),
            ("credential_ref_id", &self.credential_ref_id),
            ("data_scope_id", &self.data_scope_id),
        ] {
            if value.trim().is_empty() || value.len() > 1024 || value.chars().any(char::is_control)
            {
                return Err(format!("invalid {name}"));
            }
        }
        if self.aliases.len() > 256
            || self.aliases.iter().any(|(key, value)| {
                key.is_empty()
                    || value.is_empty()
                    || key.len() > 256
                    || value.len() > 256
                    || key.chars().any(char::is_control)
                    || value.chars().any(char::is_control)
            })
        {
            return Err("invalid provider aliases".into());
        }
        Ok(())
    }
}

/// A compact immutable child-turn record shown in the session list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTurnSummary {
    #[serde(alias = "run_id")]
    pub turn_id: TurnId,
    #[serde(alias = "parent_run_id")]
    pub parent_turn_id: Option<TurnId>,
    #[serde(rename = "ordinal", alias = "turn_ordinal")]
    pub turn_ordinal: u64,
    pub status: SessionTurnStatus,
    #[serde(alias = "run_revision")]
    pub turn_revision: u64,
    pub completed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_code: Option<crate::protocol::FailureCode>,
}

/// Session-safe projection of a v1 child status. It deliberately has no
/// transition API: `latte-engine` is the only writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionTurnStatus {
    Queued,
    Running,
    Cancelling,
    WaitingPermission,
    WaitingInput,
    Interrupted,
    Failed,
    Completed,
}

/// Typed transcript card kinds. The TUI never needs to parse debug strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptKind {
    User,
    Assistant,
    ToolCall,
    ToolResult,
    Permission,
    Input,
    Failure,
    Completion,
    System,
    /// Durable compaction marker: `text` is the provider-generated summary of
    /// every older transcript entry, which the summary supersedes. Window
    /// construction treats this card as a boundary — entries older than the
    /// newest `CompactSummary` never re-enter a provider request, and the
    /// summary itself travels as an ordinary user-segment message.
    CompactSummary,
    /// Durable deterministic-elision marker for the
    /// `ElideToolResultsThenSummarize` strategy: the card itself never
    /// becomes a provider message; its payload `tool_result_sequences` lists
    /// the `ToolResult` cards whose verbose results window construction
    /// replaces with a secret-free skeleton (tool name, original byte size,
    /// status). The full results stay in the transcript — the card only
    /// records the projection boundary, so elision is append-only.
    ToolResultElision,
}

/// A redacted durable transcript card. `payload` is useful for structured
/// tool summaries, but is always passed through the protocol redactor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub entry_id: TranscriptEntryId,
    pub sequence: u64,
    #[serde(default, alias = "run_id")]
    pub turn_id: Option<TurnId>,
    pub kind: TranscriptKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    pub source_key: String,
    pub created_at_ms: u64,
}

/// A bounded transcript page. `next_after` is the last sequence returned.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TranscriptPage {
    pub entries: Vec<TranscriptEntry>,
    pub next_after: Option<u64>,
    pub has_more: bool,
}

/// Authoritative read projection for a conversation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    // Read-compat for durable rows written before the Thread→Session rename
    // (schema <13 serialized this as `thread_id`). Wire commands stay a hard
    // break; this only deserializes persisted snapshots/results.
    #[serde(alias = "thread_id")]
    pub session_id: SessionId,
    #[serde(rename = "revision", alias = "session_revision")]
    pub session_revision: u64,
    pub sequence: u64,
    pub lifecycle: SessionLifecycle,
    #[serde(default)]
    pub permission_mode: PermissionMode,
    #[serde(default)]
    pub permission_mode_version: u64,
    pub binding: SessionProviderBinding,
    // Always serialized (null when absent): this is a hard key rename only,
    // the wire shape must not change beyond the field name.
    #[serde(alias = "latest_run_id")]
    pub latest_turn_id: Option<TurnId>,
    #[serde(alias = "active_run_id")]
    pub active_turn_id: Option<TurnId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<SessionPendingRequest>,
    #[serde(alias = "runs")]
    pub turns: Vec<SessionTurnSummary>,
    pub transcript: TranscriptPage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
}

/// Returns true when a `Failed` session ended only because the user explicitly
/// acknowledged an unknown started-effect outcome (`ReconcileUnknownEffect`),
/// so the conversation itself may continue with a new user turn.
#[must_use]
pub fn snapshot_is_reconciled_turn(snapshot: &SessionSnapshot) -> bool {
    if snapshot.lifecycle != SessionLifecycle::Failed
        || snapshot.active_turn_id.is_some()
        || snapshot.pending.is_some()
    {
        return false;
    }
    let latest_turn_id = snapshot.latest_turn_id.or_else(|| {
        snapshot
            .turns
            .iter()
            .max_by_key(|turn| turn.turn_ordinal)
            .map(|turn| turn.turn_id)
    });
    snapshot
        .transcript
        .entries
        .iter()
        .rev()
        .filter(|entry| latest_turn_id.is_none() || entry.turn_id == latest_turn_id)
        .any(|entry| {
            entry.kind == TranscriptKind::Failure
                && (entry
                    .payload
                    .as_ref()
                    .and_then(|payload| payload.get("status"))
                    .and_then(Value::as_str)
                    == Some("reconciled")
                    || entry.text == "unknown effect acknowledged failed; turn aborted")
        })
}

/// Returns true when an idle session accepts a new explicit user follow-up turn
/// or an in-session `/model` switch (`Ready`, `Interrupted`, user-`Cancelled`,
/// or explicitly `Reconciled` after an interrupted started tool).
#[must_use]
pub fn snapshot_accepts_idle_follow_up(snapshot: &SessionSnapshot) -> bool {
    if snapshot.active_turn_id.is_some() || snapshot.pending.is_some() {
        return false;
    }
    if matches!(
        snapshot.lifecycle,
        SessionLifecycle::Ready | SessionLifecycle::Interrupted
    ) {
        return true;
    }
    if snapshot.lifecycle == SessionLifecycle::Failed {
        let latest = snapshot
            .latest_turn_id
            .and_then(|id| snapshot.turns.iter().find(|turn| turn.turn_id == id))
            .or_else(|| snapshot.turns.iter().max_by_key(|turn| turn.turn_ordinal));
        let cancelled = latest.is_some_and(|turn| {
            turn.status == SessionTurnStatus::Failed
                && turn.failure_code == Some(crate::protocol::FailureCode::Cancelled)
        });
        return cancelled || snapshot_is_reconciled_turn(snapshot);
    }
    false
}

/// Logical repository catalog record grouping linked Git worktrees.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub project_key: ProjectKey,
    pub vcs_identity: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Bounded, transcript-free metadata used by Session catalog discovery.
/// Provider credentials and executable effect data are intentionally absent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    #[serde(alias = "thread_id")]
    pub session_id: SessionId,
    pub title: String,
    pub workspace_root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_key: Option<ProjectKey>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "parent_thread_id"
    )]
    pub parent_session_id: Option<SessionId>,
    pub lifecycle: SessionLifecycle,
    pub provider_name: String,
    pub model: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// One page of a cursor-paged query. `next_cursor` is an opaque token supplied
/// by the server; clients must not parse or construct it. A `None` cursor means
/// no further pages exist.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Paged<T> {
    pub items: Vec<T>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// The active request needed for explicit in-session UI actions. Secret values
/// are never representable here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionPendingRequest {
    Permission {
        #[serde(alias = "run_id")]
        turn_id: TurnId,
        request_id: String,
        description: String,
        #[serde(alias = "run_revision")]
        expected_turn_revision: u64,
    },
    Input {
        #[serde(alias = "run_id")]
        turn_id: TurnId,
        request_id: String,
        prompt: String,
        #[serde(alias = "run_revision")]
        expected_turn_revision: u64,
    },
}

/// A versioned v2 session command envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCommandEnvelope {
    pub protocol_version: u16,
    pub command_id: SessionCommandId,
    pub command: SessionCommand,
}

#[cfg(test)]
impl SessionCommandEnvelope {
    #[must_use]
    pub const fn new(command_id: SessionCommandId, command: SessionCommand) -> Self {
        Self {
            protocol_version: SESSION_PROTOCOL_VERSION,
            command_id,
            command,
        }
    }
}

/// Commands accepted only by the session composition boundary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionCommand {
    Start {
        session_id: SessionId,
        prompt: String,
        binding: SessionProviderBinding,
        #[serde(default)]
        focus: Option<String>,
    },
    FollowUp {
        session_id: SessionId,
        expected_session_revision: u64,
        prompt: String,
    },
    SwitchModel {
        session_id: SessionId,
        expected_session_revision: u64,
        binding: SessionProviderBinding,
    },
    Cancel {
        session_id: SessionId,
        expected_session_revision: u64,
        expected_turn_revision: u64,
    },
    ResolvePermission {
        session_id: SessionId,
        request_id: String,
        expected_session_revision: u64,
        expected_turn_revision: u64,
        allow: bool,
    },
    ProvideInput {
        session_id: SessionId,
        request_id: String,
        expected_session_revision: u64,
        expected_turn_revision: u64,
        value: String,
    },
}

/// A durable session event, sequenced independently from v1 run events.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionEventEnvelope {
    pub protocol_version: u16,
    pub event_id: SessionEventId,
    #[serde(alias = "thread_id")]
    pub session_id: SessionId,
    #[serde(rename = "revision", alias = "session_revision")]
    pub session_revision: u64,
    pub sequence: u64,
    pub event: SessionEvent,
}

/// Events are typed wake-ups. Snapshots remain authoritative after a gap.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    LifecycleChanged {
        lifecycle: SessionLifecycle,
        #[serde(default, alias = "run_id")]
        turn_id: Option<TurnId>,
    },
    TranscriptAppended {
        entry: TranscriptEntry,
    },
    TurnLinked {
        #[serde(alias = "run")]
        turn: SessionTurnSummary,
    },
    BindingChanged {
        provider_name: String,
        model: String,
    },
    ReconciliationRequired {
        #[serde(alias = "run_id")]
        turn_id: TurnId,
        effect_id: EffectId,
    },
}

/// Ephemeral progress shown only while connected. It is expressly not a
/// durable assistant message and must be cleared on snapshot/gap/reconnect.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum SessionTransientProgress {
    ProviderAttempt {
        #[serde(alias = "run_id")]
        turn_id: TurnId,
        number: u32,
    },
    ThinkingDelta {
        #[serde(alias = "run_id")]
        turn_id: TurnId,
        text: String,
    },
    AssistantDelta {
        #[serde(alias = "run_id")]
        turn_id: TurnId,
        text: String,
    },
    ToolProgress {
        #[serde(alias = "run_id")]
        turn_id: TurnId,
        name: String,
        detail: String,
    },
}

/// Sanitizes control/ANSI text and caps it at a valid UTF-8 boundary.
#[must_use]
pub fn redact_session_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len().min(SESSION_TEXT_CAP_BYTES));
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        // Drop the whole CSI sequence rather than rendering terminal controls.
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
        if out.len() + ch.len_utf8() > SESSION_TEXT_CAP_BYTES {
            out.push_str("…[truncated]");
            break;
        }
        out.push(ch);
    }
    redact_token_like_values(&out)
}

/// Recursively sanitizes untrusted structured data before persistence/UI use.
#[must_use]
pub fn redact_session_value(value: Value) -> Value {
    match value {
        Value::Object(values) => Value::Object(
            values
                .into_iter()
                .map(|(key, value)| {
                    let lower = key.to_ascii_lowercase();
                    let secret = [
                        "secret",
                        "token",
                        "password",
                        "api_key",
                        "authorization",
                        "credential",
                    ]
                    .iter()
                    .any(|needle| lower.contains(needle));
                    (
                        redact_session_text(&key),
                        if secret {
                            Value::String("[REDACTED]".into())
                        } else {
                            redact_session_value(value)
                        },
                    )
                })
                .collect(),
        ),
        Value::Array(values) => {
            Value::Array(values.into_iter().map(redact_session_value).collect())
        }
        Value::String(value) => Value::String(redact_session_text(&value)),
        other => other,
    }
}

fn redact_token_like_values(value: &str) -> String {
    // This runs after control filtering.  Prefer conservative redaction over
    // preserving a potentially reusable credential in a durable transcript
    // or a provider history replay. Assignments deliberately retain their
    // key/shape so the surrounding tool output stays intelligible.
    static NAMED_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            // The `[REDACTED]` alternative keeps repeated passes idempotent:
            // the generic value class stops before `]`, so without it a
            // second pass matched `[REDACTED` and appended one `]` per pass
            // (redaction must never corrupt on re-application, or any
            // defense-in-depth double-redaction becomes data damage). Two
            // details are load-bearing and independently failable:
            // - the alternative must sit BEFORE the generic class: regex
            //   alternation is leftmost-first, so a later branch is never
            //   reached once the generic class bites off `[REDACTED`;
            // - the trailing `[^\s,;\)\}]*` tail-eater must stay: a bare
            //   literal match stops after the marker and would leave a
            //   secret glued to it (`api_key=[REDACTED]<real-secret>`)
            //   verbatim in the output. The tail class deliberately still
            //   allows `]` so glued residue is swallowed into the
            //   replacement.
            r#"(?ix)\b(?P<name>(?:[a-z][a-z0-9_-]*?)?(?:api[_-]?key|access[_-]?token|auth[_-]?token|secret|token|password|credential)[a-z0-9_-]*)\s*(?P<separator>[:=])\s*(?:\"(?:\\.|[^\"])*\"|'(?:\\.|[^'])*'|\[REDACTED\][^\s,;\)\}]*|[^\s,;\)\}\]]+)"#,
        )
        .expect("named secret assignment regex is valid")
    });
    static BEARER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)\bbearer\s+(?:\"(?:\\.|[^\"])*\"|'(?:\\.|[^'])*'|[A-Za-z0-9._~+/=-]+)"#)
            .expect("bearer token regex is valid")
    });
    static OPENAI_KEY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\bsk-[A-Za-z0-9_-]{6,}\b").expect("OpenAI key regex is valid")
    });
    let named = NAMED_ASSIGNMENT.replace_all(value, |captures: &regex::Captures<'_>| {
        format!("{}{}[REDACTED]", &captures["name"], &captures["separator"])
    });
    let bearer = BEARER.replace_all(&named, "Bearer [REDACTED]");
    OPENAI_KEY.replace_all(&bearer, "[REDACTED]").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IdSource, SystemIdSource};

    #[test]
    fn redactor_never_keeps_controls_or_obvious_secrets() {
        let text = redact_session_text("ok\u{1b}[31m sk-this-should-not-survive-1234567890\u{7}");
        assert!(!text.contains('\u{1b}'));
        assert!(!text.contains("sk-this"));
        let value =
            redact_session_value(serde_json::json!({"api_key":"very-secret","ok":"\u{1b}[mtext"}));
        assert_eq!(value["api_key"], "[REDACTED]");
        assert_eq!(value["ok"], "text");
    }

    #[test]
    fn redactor_covers_assignment_quoted_bearer_and_provider_key_forms() {
        let secret = "sk-proj-0123456789abcdefghijklmnopqrstuvwxyz";
        let samples = [
            format!("OPENAI_API_KEY={secret}"),
            format!("anthropic_api_key = '{secret}'"),
            format!(r#"{{"apiKey": "{secret}"}}"#),
            format!("Authorization: Bearer {secret}"),
            format!(r#"Bearer "{secret}""#),
        ];
        for sample in samples {
            let redacted = redact_session_text(&sample);
            assert!(!redacted.contains(secret), "{redacted}");
            assert!(redacted.contains("[REDACTED]"), "{redacted}");
        }

        // The named-assignment path also covers opaque provider values that
        // do not have a recognizable `sk-` or bearer shape.
        let named = redact_session_text("GEMINI_API_KEY='short-provider-secret'");
        assert!(!named.contains("short-provider-secret"));
        assert!(named.contains("[REDACTED]"));
        let bare = redact_session_text("token=short-provider-secret api_key=other-secret");
        assert!(!bare.contains("short-provider-secret"));
        assert!(!bare.contains("other-secret"));
        assert_eq!(bare.matches("[REDACTED]").count(), 2);

        let control = redact_session_text(&format!("\u{1b}[31mOPENAI_API_KEY={secret}\u{7}"));
        assert!(!control.contains('\u{1b}'));
        assert!(!control.contains('\u{7}'));
        assert!(!control.contains(secret));
    }

    /// Redaction must be idempotent: re-running it over already-redacted
    /// text must be a fixed point. The generic value class stops before `]`,
    /// so without the explicit `[REDACTED]` alternative each pass consumed
    /// `[REDACTED` and appended one `]` — every defense-in-depth
    /// double-redaction would then corrupt the transcript. The alternative
    /// is `\[REDACTED\][^\s,;\)\}]*`, and both of its parts are
    /// independently failable (mutation anchors below):
    /// - dropping the tail-eater (bare `\[REDACTED\]`) reopens a bypass:
    ///   `api_key=[REDACTED]<secret>` keeps the glued secret verbatim while
    ///   looking redacted — killed by the glued-residue case, which uses a
    ///   deliberately non-`sk-` shape so only the named-assignment net can
    ///   catch it;
    /// - moving the alternative after the generic class reintroduces the
    ///   `]` growth (leftmost-first alternation lets the generic class win
    ///   the race) — killed by the bare-marker cases above.
    #[test]
    fn redaction_is_idempotent_over_already_redacted_text() {
        let cases = [
            // Review repro: a named assignment whose value is the marker.
            "config loaded: api_key=sk-live-9f8e7d6c5b4a3210 endpoint=https://x",
            "token: [REDACTED]",
            "Authorization: Bearer [REDACTED]",
            "password = [REDACTED] ;",
        ];
        for case in cases {
            let once = redact_session_text(case);
            let twice = redact_session_text(&once);
            assert_eq!(twice, once, "second pass diverged for {case:?}");
            let thrice = redact_session_text(&twice);
            assert_eq!(thrice, twice, "third pass diverged for {case:?}");
        }

        // A secret survives pass one and the result is a fixed point.
        let secret = "sk-live-9f8e7d6c5b4a3210";
        let once = redact_session_text(&format!(
            "config loaded: api_key={secret} endpoint=https://x"
        ));
        assert!(!once.contains(secret), "{once}");
        assert_eq!(redact_session_text(&once), once);

        // Glued-residue bypass: residue pasted straight after the marker
        // must be swallowed by the same match, not left behind intact.
        let glued_secret = "ghp_0123456789abcdefgh";
        let glued = redact_session_text(&format!("api_key=[REDACTED]{glued_secret}"));
        assert!(!glued.contains(glued_secret), "{glued}");
        assert_eq!(redact_session_text(&glued), glued);

        // Quoted marker form converges, and a marker next to a fresh
        // secret leaves the fresh secret redacted.
        let quoted = redact_session_text(r#"api_key="[REDACTED]""#);
        assert_eq!(redact_session_text(&quoted), quoted);
        let fresh = redact_session_text("token=[REDACTED]\napi_key=sk-live-9f8e7d6c5b4a3210");
        assert!(!fresh.contains("sk-live-9f8e7d6c5b4a3210"), "{fresh}");
        assert_eq!(redact_session_text(&fresh), fresh);
    }

    #[test]
    fn provider_tool_call_id_grammar_is_safe_without_reclassifying_code_input() {
        for id in ["call_abc123", "call_safe-opaque_42", "compatible-backend-1"] {
            assert!(valid_openai_chat_tool_call_id(id), "{id}");
        }
        for id in [
            "",
            "token=value",
            "call unsafe",
            "call:unsafe",
            "call/unsafe",
            "call\nunsafe",
            "call_✓",
            &"x".repeat(OPENAI_CHAT_TOOL_CALL_ID_MAX_BYTES + 1),
        ] {
            assert!(!valid_openai_chat_tool_call_id(id), "{id:?}");
        }

        // This is a protocol-ID boundary only. Tool input containing source
        // code remains valid and is handled by the normal redaction policy.
        assert_eq!(
            redact_session_text("const token=value;"),
            "const token=[REDACTED];"
        );
    }

    #[test]
    fn session_protocol_rejects_invalid_binding_and_keeps_commands_versioned() {
        let binding = SessionProviderBinding {
            binding_version: 1,
            provider_name: "provider".into(),
            provider_type: "openai-chat".into(),
            protocol: "chat".into(),
            model: "model".into(),
            config_fingerprint: "config".into(),
            tools_fingerprint: "tools".into(),
            aliases: BTreeMap::from([("read_file".into(), "rf".into())]),
            credential_ref_id: "keychain://main".into(),
            data_scope_id: "workspace".into(),
            credential_generation: 1,
        };
        assert!(binding.validate().is_ok());
        // Read-only compatibility: persisted pre-Batch-3 bindings keyed `"version"`.
        let legacy_binding = serde_json::json!({
            "version": 1,
            "provider_name": "provider",
            "provider_type": "openai-chat",
            "protocol": "chat",
            "model": "model",
            "config_fingerprint": "config",
            "tools_fingerprint": "tools",
            "aliases": {"read_file": "rf"},
            "credential_ref_id": "keychain://main",
            "data_scope_id": "workspace",
            "credential_generation": 1
        });
        assert_eq!(
            serde_json::from_value::<SessionProviderBinding>(legacy_binding).unwrap(),
            binding
        );
        let mut invalid = binding.clone();
        invalid.model = "\n".into();
        assert!(invalid.validate().is_err());
        invalid = binding.clone();
        invalid.aliases = BTreeMap::from([("bad\nkey".into(), "rf".into())]);
        assert!(invalid.validate().is_err());

        let ids = SystemIdSource::default();
        let command = SessionCommandEnvelope::new(
            SessionCommandId::from_uuid(ids.next_uuid_v7()),
            SessionCommand::Start {
                session_id: SessionId::from_uuid(ids.next_uuid_v7()),
                prompt: "hello".into(),
                binding,
                focus: None,
            },
        );
        assert_eq!(command.protocol_version, SESSION_PROTOCOL_VERSION);
        let json = serde_json::to_value(&command).unwrap();
        assert_eq!(json["command"]["type"], "start");
        assert_eq!(
            serde_json::from_value::<SessionCommandEnvelope>(json).unwrap(),
            command
        );
        assert!(SessionLifecycle::Ready.accepts_follow_up());
        for lifecycle in [
            SessionLifecycle::Running,
            SessionLifecycle::WaitingPermission,
            SessionLifecycle::WaitingInput,
            SessionLifecycle::Interrupted,
            SessionLifecycle::Failed,
            SessionLifecycle::ReconciliationRequired,
        ] {
            assert!(!lifecycle.accepts_follow_up());
        }
    }

    #[test]
    fn recursive_redaction_caps_text_and_preserves_safe_structure() {
        let long = "x".repeat(SESSION_TEXT_CAP_BYTES + 16);
        let redacted = redact_session_text(&long);
        assert!(redacted.ends_with("…[truncated]"));
        assert!(redacted.len() > SESSION_TEXT_CAP_BYTES);
        let value = redact_session_value(serde_json::json!({
            "nested": ["Bearer short", {"credential_id":"hidden", "safe":"ok"}],
            "authorization": "also hidden",
        }));
        assert_eq!(value["authorization"], "[REDACTED]");
        assert_eq!(value["nested"][1]["credential_id"], "[REDACTED]");
        assert_eq!(value["nested"][1]["safe"], "ok");
    }

    #[test]
    fn permission_mode_cycles_parses_aliases_and_round_trips_serde() {
        assert_eq!(PermissionMode::default(), PermissionMode::Ask);
        assert_eq!(PermissionMode::Ask.next(), PermissionMode::AutoEdit);
        assert_eq!(PermissionMode::AutoEdit.next(), PermissionMode::FullAuto);
        assert_eq!(PermissionMode::FullAuto.next(), PermissionMode::Ask);

        assert_eq!(PermissionMode::Ask.as_str(), "ask");
        assert_eq!(PermissionMode::AutoEdit.as_str(), "auto_edit");
        assert_eq!(PermissionMode::FullAuto.as_str(), "full_auto");

        assert_eq!(PermissionMode::Ask.label(), "Ask");
        assert_eq!(PermissionMode::AutoEdit.label(), "Auto-edit");
        assert_eq!(PermissionMode::FullAuto.label(), "Full-auto");

        assert_eq!(PermissionMode::Ask.card_label(), "Ask mode");
        assert_eq!(PermissionMode::AutoEdit.card_label(), "Auto-edit mode");
        assert_eq!(PermissionMode::FullAuto.card_label(), "Full-auto mode");

        for (raw, expected) in [
            ("ask", PermissionMode::Ask),
            ("ASK", PermissionMode::Ask),
            ("auto-edit", PermissionMode::AutoEdit),
            ("auto_edit", PermissionMode::AutoEdit),
            ("autoedit", PermissionMode::AutoEdit),
            ("full-auto", PermissionMode::FullAuto),
            ("full_auto", PermissionMode::FullAuto),
            ("fullauto", PermissionMode::FullAuto),
            ("auto", PermissionMode::FullAuto),
        ] {
            assert_eq!(PermissionMode::parse_mode(raw).unwrap(), expected);
        }
        assert!(PermissionMode::parse_mode("yolo").is_err());

        for mode in [
            PermissionMode::Ask,
            PermissionMode::AutoEdit,
            PermissionMode::FullAuto,
        ] {
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(serde_json::from_str::<PermissionMode>(&json).unwrap(), mode);
        }
        assert_eq!(
            serde_json::from_str::<PermissionMode>("\"auto-edit\"").unwrap(),
            PermissionMode::AutoEdit
        );
        assert_eq!(
            serde_json::from_str::<PermissionMode>("\"full-auto\"").unwrap(),
            PermissionMode::FullAuto
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn reconciled_and_idle_follow_up_predicates_cover_every_lifecycle_and_failure_boundary() {
        use crate::FailureCode;
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let binding = SessionProviderBinding {
            binding_version: 1,
            provider_name: "p".into(),
            provider_type: "openai-chat".into(),
            protocol: "openai-chat".into(),
            model: "m".into(),
            config_fingerprint: "cfg".into(),
            tools_fingerprint: "tools".into(),
            aliases: BTreeMap::new(),
            credential_ref_id: "env:K".into(),
            data_scope_id: "p/m".into(),
            credential_generation: 0,
        };
        let make_snap = |lifecycle: SessionLifecycle,
                         failure_code: Option<FailureCode>,
                         entries: Vec<TranscriptEntry>| SessionSnapshot {
            session_id,
            session_revision: 3,
            sequence: u64::try_from(entries.len()).unwrap_or(0),
            lifecycle,
            permission_mode: PermissionMode::Ask,
            permission_mode_version: 0,
            binding: binding.clone(),
            latest_turn_id: Some(turn_id),
            active_turn_id: None,
            pending: None,
            turns: vec![SessionTurnSummary {
                turn_id,
                parent_turn_id: None,
                turn_ordinal: 1,
                status: SessionTurnStatus::Failed,
                turn_revision: 2,
                completed_at_ms: Some(10),
                failure_code,
            }],
            transcript: TranscriptPage {
                entries,
                next_after: None,
                has_more: false,
            },
            focus: None,
        };

        assert!(snapshot_accepts_idle_follow_up(&make_snap(
            SessionLifecycle::Ready,
            None,
            vec![],
        )));
        assert!(snapshot_accepts_idle_follow_up(&make_snap(
            SessionLifecycle::Interrupted,
            None,
            vec![],
        )));
        assert!(snapshot_accepts_idle_follow_up(&make_snap(
            SessionLifecycle::Failed,
            Some(FailureCode::Cancelled),
            vec![],
        )));

        let unrecoverable = make_snap(
            SessionLifecycle::Failed,
            Some(FailureCode::RuntimeFailed),
            vec![TranscriptEntry {
                entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
                turn_id: Some(turn_id),
                sequence: 1,
                source_key: "fail".into(),
                kind: TranscriptKind::Failure,
                text: "credential rejected".into(),
                payload: None,
                created_at_ms: 5,
            }],
        );
        assert!(!snapshot_is_reconciled_turn(&unrecoverable));
        assert!(!snapshot_accepts_idle_follow_up(&unrecoverable));

        let reconciled = make_snap(
            SessionLifecycle::Failed,
            Some(FailureCode::RuntimeFailed),
            vec![TranscriptEntry {
                entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
                turn_id: Some(turn_id),
                sequence: 1,
                source_key: "reconcile".into(),
                kind: TranscriptKind::Failure,
                text: "unknown effect acknowledged failed; turn aborted".into(),
                payload: None,
                created_at_ms: 5,
            }],
        );
        assert!(snapshot_is_reconciled_turn(&reconciled));
        assert!(snapshot_accepts_idle_follow_up(&reconciled));

        let mut active_reconciled = reconciled.clone();
        active_reconciled.active_turn_id = Some(turn_id);
        assert!(!snapshot_accepts_idle_follow_up(&active_reconciled));

        let mut pending_ready = make_snap(SessionLifecycle::Ready, None, vec![]);
        pending_ready.pending = Some(SessionPendingRequest::Input {
            turn_id,
            request_id: "r1".into(),
            prompt: "ask".into(),
            expected_turn_revision: 1,
        });
        assert!(!snapshot_accepts_idle_follow_up(&pending_ready));

        for busy in [
            SessionLifecycle::Running,
            SessionLifecycle::WaitingPermission,
            SessionLifecycle::WaitingInput,
            SessionLifecycle::ReconciliationRequired,
        ] {
            assert!(!snapshot_accepts_idle_follow_up(&make_snap(
                busy,
                None,
                vec![]
            )));
        }
    }
}
