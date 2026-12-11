//! Engine actor and its private durable state authority.
#![allow(clippy::missing_errors_doc)]
#[cfg(test)]
pub mod config;
mod conversation;
mod policy;
mod process;
mod storage;
mod tools;
mod workspace;

pub(crate) use latte_core::wall_time_ms as wall_now_ms;
#[cfg(test)]
use latte_core::{EventEnvelope, Transition};
use latte_core::{
    SessionEventEnvelope, SessionId, SessionProviderBinding, SessionSnapshot, TranscriptEntry,
    TranscriptKind, TranscriptPage, TurnId, TurnState,
};
pub use process::{
    CancellationToken, ProcessDecision, ProcessError, ProcessInvocation, ProcessOutput,
    ProcessTermination, classify,
};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
};
pub use storage::{
    CommitSessionTurnUpdate, EffectStatus, Lease, LeaseLossRecovery, SessionCommitRequest,
    SessionCommitResponse, SessionEffectPolicy, SessionLeaseLossRecovery, StorageError,
    StoredEvent, StoredSessionEvent,
};
// `#[doc(hidden)]`: upgrade-compat digest helpers used only by integration
// fixtures that reproduce a pre-rename durable accept; production replay never
// calls them directly.
#[doc(hidden)]
pub use storage::{legacy_create_command_digest, legacy_follow_up_command_digest};
use tokio::sync::Semaphore;
use tokio::sync::broadcast;
/// Returns the lowercase hexadecimal SHA-256 digest of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

fn manifest_map_digest(
    manifest: &std::collections::BTreeMap<String, String>,
) -> Result<String, StorageError> {
    let bytes = serde_json::to_vec(manifest)
        .map_err(|error| StorageError::InvalidData(error.to_string()))?;
    Ok(sha256_hex(&bytes))
}

fn workspace_catalog_identity(
    root: &Path,
    workspace_root: &str,
) -> (String, String, String, Option<String>) {
    use sha2::{Digest, Sha256};

    let git_common_dir =
        resolve_git_common_dir(root).and_then(|path| path.to_str().map(str::to_owned));
    let vcs_identity = git_common_dir
        .as_deref()
        .unwrap_or(workspace_root)
        .to_owned();
    let project_key = format!("project-{:x}", Sha256::digest(vcs_identity.as_bytes()));
    let digest = format!("{:x}", Sha256::digest(workspace_root.as_bytes()));
    let mut readable = String::new();
    let mut separator = false;
    for value in workspace_root.chars() {
        if value.is_ascii_alphanumeric() {
            if separator && !readable.is_empty() {
                readable.push('-');
            }
            separator = false;
            if readable.len() + value.len_utf8() > 72 {
                break;
            }
            readable.push(value);
        } else {
            separator = true;
        }
    }
    if readable.is_empty() {
        readable.push_str("workspace");
    }
    let storage_key = format!("{readable}-{}", &digest[..12]);
    (project_key, vcs_identity, storage_key, git_common_dir)
}

fn resolve_git_common_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return std::fs::canonicalize(dot_git).ok();
    }
    let text = std::fs::read_to_string(dot_git).ok()?;
    let git_dir = text.trim().strip_prefix("gitdir:")?.trim();
    let git_dir = Path::new(git_dir);
    let git_dir = if git_dir.is_absolute() {
        git_dir.to_owned()
    } else {
        root.join(git_dir)
    };
    let git_dir = std::fs::canonicalize(git_dir).ok()?;
    let common = std::fs::read_to_string(git_dir.join("commondir")).ok();
    match common {
        Some(common) => {
            let common = Path::new(common.trim());
            let common = if common.is_absolute() {
                common.to_owned()
            } else {
                git_dir.join(common)
            };
            std::fs::canonicalize(common).ok()
        }
        None => Some(git_dir),
    }
}

fn validate_session_effect_authority(authority: &EffectAuthority) -> Result<(), StorageError> {
    if authority.name.is_empty()
        || authority.name.len() > 512
        || authority.name.chars().any(char::is_control)
    {
        return Err(StorageError::InvalidData(
            "invalid session effect descriptor identifier".into(),
        ));
    }
    if !latte_core::valid_openai_chat_tool_call_id(&authority.tool_call_id) {
        return Err(StorageError::InvalidData(
            "invalid provider tool call identifier".into(),
        ));
    }
    if authority.attempt == 0 || !authority.input.is_object() {
        return Err(StorageError::InvalidData(
            "invalid session effect descriptor input".into(),
        ));
    }
    Ok(())
}

fn session_effect_stage_marker(
    phase: &str,
    effect_id: &latte_core::EffectId,
    tool_call_id: &str,
    name: &str,
    operation_digest: &str,
) -> String {
    serde_json::json!({
        "session_effect": {
            "phase": phase,
            "effect_id": latte_core::redact_session_text(effect_id.as_str()),
            "tool_call_id": latte_core::redact_session_text(tool_call_id),
            "name": latte_core::redact_session_text(name),
            "operation_digest": latte_core::redact_session_text(operation_digest),
        }
    })
    .to_string()
}

/// Baseline capture and persistence finish before the process is spawned, so
/// their failures cannot leave an external process effect uncertain.
fn certified_baseline_scan_error(error: &ToolError) -> SessionEffectExecutionError {
    SessionEffectExecutionError::CertifiedBeforeSpawn(format!(
        "workspace baseline scan failed before process spawn: {error}"
    ))
}

fn baseline_requires_verification(
    configured: bool,
    state: storage::TurnBaselineState,
    mutating_process_ran: bool,
) -> bool {
    configured
        && mutating_process_ran
        && matches!(
            state,
            storage::TurnBaselineState::LegacyContent | storage::TurnBaselineState::Uncaptured
        )
}

const PERMISSION_SUMMARY_CAP: usize = 360;

fn summary_text(value: &str) -> String {
    let sanitized = latte_core::redact_session_text(value);
    let mut output = String::with_capacity(sanitized.len().min(PERMISSION_SUMMARY_CAP));
    for ch in sanitized.chars() {
        if ch.is_control() {
            continue;
        }
        if output.len() + ch.len_utf8() > PERMISSION_SUMMARY_CAP {
            output.push('…');
            break;
        }
        output.push(ch);
    }
    if output.is_empty() {
        "[unspecified]".into()
    } else {
        output
    }
}

fn input_string(input: &Value, key: &str, fallback: &str) -> String {
    input
        .get(key)
        .and_then(Value::as_str)
        .map_or_else(|| fallback.into(), summary_text)
}

fn summary_argv(value: &str) -> String {
    let safe = summary_text(value);
    let Some((key, _value)) = safe.split_once('=') else {
        return safe;
    };
    let key_lower = key.to_ascii_lowercase();
    if [
        "secret",
        "token",
        "password",
        "api_key",
        "apikey",
        "authorization",
        "credential",
    ]
    .iter()
    .any(|needle| key_lower.contains(needle))
    {
        format!("{key}=[REDACTED]")
    } else {
        safe
    }
}

/// Produces the durable, redacted operation context shown before explicit
/// approval. It intentionally summarizes content shape rather than rendering
/// raw content, while preserving enough target/invocation detail for a user
/// to distinguish the requested operation.
fn session_effect_permission_summary(descriptor: &EffectAuthority) -> String {
    let input = &descriptor.input;
    let summary = match descriptor.name.as_str() {
        "write_file" => {
            let path = input_string(input, "path", "[unknown path]");
            let content_bytes = input
                .get("content")
                .and_then(Value::as_str)
                .map_or(0, str::len);
            let intent = match input.get("create_intent").and_then(Value::as_bool) {
                Some(true) => "create or replace",
                Some(false) => "replace existing",
                None => "write",
            };
            format!("Write {path} ({intent}; {content_bytes} bytes of content)")
        }
        "edit_file" => {
            let path = input_string(input, "path", "[unknown path]");
            let before = input
                .get("before")
                .or_else(|| input.get("anchor"))
                .and_then(Value::as_str)
                .map_or(0, str::len);
            let after = input
                .get("after")
                .and_then(Value::as_str)
                .map_or(0, str::len);
            let scope = if input.get("replace_all").and_then(Value::as_bool) == Some(true) {
                "replace all matches"
            } else {
                "replace one match"
            };
            format!("Edit {path} ({scope}; {before} bytes → {after} bytes)")
        }
        "process" => {
            let cwd = input_string(input, "cwd", ".");
            let argv = input.get("argv").and_then(Value::as_array).map(|argv| {
                argv.iter()
                    .filter_map(Value::as_str)
                    .map(summary_argv)
                    .collect::<Vec<_>>()
                    .join(" ")
            });
            match argv.filter(|argv| !argv.is_empty()) {
                Some(argv) => format!("Run argv: {argv} (cwd: {cwd})"),
                None => match input.get("shell").and_then(Value::as_str) {
                    Some(shell) if !shell.trim().is_empty() => {
                        format!("Run shell command: {} (cwd: {cwd})", summary_argv(shell))
                    }
                    _ => format!("Run shell command (cwd: {cwd})"),
                },
            }
        }
        "read_file" => format!("Read {}", input_string(input, "path", "[unknown path]")),
        "list_directory" => format!("List {}", input_string(input, "path", ".")),
        "search" => format!(
            "Search workspace for {}",
            input_string(input, "query", "[unspecified query]")
        ),
        _ => format!("Run {} invocation", summary_text(&descriptor.name)),
    };
    summary_text(&summary)
}

fn turn_revision(snapshot: &SessionSnapshot, _effect_id: &str) -> Option<u64> {
    snapshot.active_turn_id.and_then(|turn_id| {
        snapshot
            .turns
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .map(|turn| turn.turn_revision)
    })
}

/// Projects a full chronological transcript down to the provider-request
/// window: the newest `compact_summary` card plus every entry at or after the
/// card's semantic retain floor (`retain_from_sequence`, capped at the card's
/// own sequence). Entries below the floor are superseded by the summary.
/// Without a summary card the newest `fallback_limit` entries are returned.
fn projection_window(mut entries: Vec<TranscriptEntry>, fallback_limit: usize) -> TranscriptPage {
    let Some((_index, card)) = entries
        .iter()
        .enumerate()
        .rev()
        .find(|(_, entry)| entry.kind == TranscriptKind::CompactSummary)
    else {
        let start = entries.len().saturating_sub(fallback_limit.clamp(1, 500));
        let has_more = start > 0;
        entries = entries.split_off(start);
        let next_after = entries.last().map(|entry| entry.sequence);
        return TranscriptPage {
            entries,
            next_after,
            has_more,
        };
    };
    let card_sequence = card.sequence;
    let retain_floor = card
        .payload
        .as_ref()
        .and_then(|payload| payload.get("retain_from_sequence"))
        .and_then(serde_json::Value::as_u64)
        .map_or(card_sequence, |retain| retain.min(card_sequence));
    entries.retain(|entry| entry.sequence >= retain_floor);
    let next_after = entries.last().map(|entry| entry.sequence);
    TranscriptPage {
        entries,
        next_after,
        // Complete by definition: older entries are covered by the summary,
        // not truncated.
        has_more: false,
    }
}
#[cfg(test)]
type CompletionHook = Arc<std::sync::Mutex<Option<Arc<dyn Fn(u8) + Send + Sync>>>>;
type CompletionSnapshot = (
    String,
    std::collections::BTreeMap<String, String>,
    Option<std::collections::BTreeMap<String, String>>,
);
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub use tools::{ToolDescriptor, ToolError, ToolInvocation, ToolOutput};

/// Exact engine-private executable authority of one provider-issued v2 tool call.
///
/// This value is accepted at preparation and then retained only in the
/// engine's private descriptor store. It must never be reconstructed from a
/// transcript card, stage marker, event, or provider-history message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectAuthority {
    pub effect_id: latte_core::EffectId,
    pub tool_call_id: String,
    pub name: String,
    pub input: Value,
    pub attempt: u64,
}

/// Exact fenced inputs for an engine-owned v2 effect operation.
#[derive(Clone, Debug)]
pub struct SessionEffectRequest {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub expected_session_revision: u64,
    pub expected_turn_revision: u64,
    pub command_id: latte_core::SessionCommandId,
    pub source_key: String,
    pub authority: EffectAuthority,
}

/// Fenced start request for a previously prepared v2 effect. The caller names
/// the durable effect but cannot supply or alter its executable authority.
#[derive(Clone, Debug)]
pub struct SessionEffectStartRequest {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub expected_session_revision: u64,
    pub expected_turn_revision: u64,
    pub command_id: latte_core::SessionCommandId,
    pub source_key: String,
    pub effect_id: latte_core::EffectId,
}

/// Result of preparing an effect. Ask is returned only after a durable
/// pending permission has been committed.
#[derive(Clone, Debug)]
pub struct SessionEffectPrepared {
    pub snapshot: SessionSnapshot,
    pub policy: SessionEffectPolicy,
    pub operation_digest: String,
}

/// Redacted public view accompanying an engine-prepared or engine-started v2
/// effect. It is structurally separate from [`EffectAuthority`] so redacted
/// projections cannot be mistaken for executable authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CertifiedContentIdentity {
    /// Exact UTF-8 byte length before session redaction.
    pub content_bytes: u64,
    /// SHA-256 of the exact UTF-8 bytes before session redaction.
    pub content_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectView {
    pub effect_id: latte_core::EffectId,
    pub tool_call_id: String,
    pub name: String,
    pub input: Value,
    pub attempt: u64,
    /// Engine-derived identity for a raw `write_file` payload. Legacy pending
    /// descriptors omit this field, so callers must not treat metadata inside
    /// `input` as certified when it is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certified_content: Option<CertifiedContentIdentity>,
}

impl EffectView {
    /// Builds a secret-redacted display view from an exact [`EffectAuthority`].
    #[must_use]
    pub fn from_authority(authority: &EffectAuthority) -> Self {
        let redacted_id = latte_core::redact_session_text(authority.effect_id.as_str());
        let effect_id =
            latte_core::EffectId::new(redacted_id).unwrap_or_else(|_| authority.effect_id.clone());
        let mut input = latte_core::redact_session_value(authority.input.clone());
        let mut certified_content = None;
        if let Some(obj) = input.as_object_mut() {
            // These are engine-certified write identity claims, not generic
            // tool inputs. Discard model-supplied values for every effect and
            // only restore them when the raw authority is a string write.
            obj.remove("content_bytes");
            obj.remove("content_sha256");
            if authority.name == "write_file"
                && let Some(raw_content) = authority.input.get("content").and_then(Value::as_str)
            {
                let identity = CertifiedContentIdentity {
                    content_bytes: raw_content.len() as u64,
                    content_sha256: sha256_hex(raw_content.as_bytes()),
                };
                obj.insert("content_bytes".into(), Value::from(identity.content_bytes));
                obj.insert(
                    "content_sha256".into(),
                    Value::String(identity.content_sha256.clone()),
                );
                certified_content = Some(identity);
            }
        }
        Self {
            effect_id,
            tool_call_id: latte_core::redact_session_text(&authority.tool_call_id),
            name: latte_core::redact_session_text(&authority.name),
            input,
            attempt: authority.attempt,
            certified_content,
        }
    }
}

/// Durable authority returned after the Started transaction. Holding this
/// value does not itself execute anything; callers must explicitly invoke the
/// engine external execution method. Its exact [`EffectAuthority`] is private
/// to the engine; coordinators receive only `view`.
#[derive(Clone, Debug)]
pub struct SessionEffectStarted {
    pub snapshot: SessionSnapshot,
    pub view: EffectView,
    pub operation_digest: String,
    authority: EffectAuthority,
}

/// Certified result delivered to a provider as a tool message only after the
/// observation transaction succeeds.
#[derive(Clone, Debug)]
pub struct SessionEffectObserved {
    pub snapshot: SessionSnapshot,
    pub result: String,
    pub success: bool,
}

/// Uncommitted external execution output.  It is intentionally not exposed to
/// a provider until `observe_session_effect` has committed it.
#[derive(Clone, Debug)]
pub struct SessionEffectObservedValue {
    pub result: String,
    pub payload: Option<Value>,
    pub success: bool,
}

/// An execution error is deliberately classified before the v2 caller chooses
/// whether it may write an observed failure or must conservatively write
/// Unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionEffectExecutionError {
    Certified(String),
    /// Certified failure before a process was spawned. Unlike other certified
    /// process failures, this proves the workspace could not have changed.
    CertifiedBeforeSpawn(String),
    Uncertain(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionTurnChanges {
    pub files_changed: Vec<String>,
    /// The baseline cannot prove that a mutating process left the workspace
    /// unchanged, so configured verification must run even when the displayed
    /// file list is empty.
    pub verification_required: bool,
}

/// Verifier-produced evidence payload persisted under fenced run authority.
#[derive(Clone, Copy, Debug)]
pub(crate) struct VerificationEvidence<'a> {
    /// Stable evidence identifier.
    pub id: &'a str,
    /// Structured evidence metadata.
    pub metadata_json: &'a str,
    /// Optional reference to an engine-external opaque artifact.
    pub blob_ref: Option<&'a str>,
}

/// Outcome of preparing or pre-start-rejecting a model-requested tool call.
///
/// Deterministic pre-execution rejections (missing path, path escape, policy
/// deny, schema mismatch, unread modification target, unsupported platform)
/// never start an external effect and are recorded as a durable failed
/// `ToolResult` card so the model can self-correct on the next round without
/// bricking the session.
#[derive(Clone, Debug)]
pub enum SessionEffectPrepareOutcome {
    Prepared(SessionEffectPrepared),
    Rejected {
        snapshot: SessionSnapshot,
        error_json: String,
    },
}

/// Configures and starts an engine actor.
#[derive(Debug, Default)]
pub struct EngineBuilder {
    database_path: Option<PathBuf>,
    workspace_root: Option<PathBuf>,
    enabled_tools: Option<BTreeSet<String>>,
    deny_globs: Vec<String>,
    conversation_root: Option<PathBuf>,
    permission_mode: latte_core::PermissionMode,
    require_verification: bool,
}
struct DurableSnapshotStore {
    storage: Arc<storage::Storage>,
    conversation_store: Option<Arc<conversation::ConversationStore>>,
    workspace_root: std::path::PathBuf,
}

impl DurableSnapshotStore {
    fn normalize_rel(&self, raw: &str) -> Option<String> {
        let ws = workspace::WorkspacePath::new(&self.workspace_root).ok()?;
        ws.display(raw).ok()
    }

    fn file_target_for_call(
        &self,
        tool_name: &str,
        input: Option<&serde_json::Value>,
    ) -> Option<String> {
        if !matches!(
            tool_name,
            "read_file" | "edit_file" | "write_file" | "Read" | "Edit" | "Write"
        ) {
            return None;
        }
        let raw_p = input?
            .get("path")
            .or_else(|| input?.get("file_path"))
            .and_then(serde_json::Value::as_str)?;
        self.normalize_rel(raw_p)
    }

    #[allow(clippy::too_many_lines)]
    fn recover_from_transcript(
        &self,
        session_id: SessionId,
        target_path: &str,
    ) -> Option<workspace::FileIdentity> {
        use std::collections::{HashMap, VecDeque};

        let entries = if let Some(store) = &self.conversation_store {
            if let Ok(pending) = self.storage.conversation_outbox_entries(session_id)
                && !pending.is_empty()
            {
                let mut combined = store.read(session_id).unwrap_or_default();
                let max_seq = combined.last().map_or(0, |e| e.sequence);
                combined.extend(pending.into_iter().filter(|e| e.sequence > max_seq));
                combined
            } else {
                store.read(session_id).ok()?
            }
        } else {
            self.storage.conversation_outbox_entries(session_id).ok()?
        };

        let mut by_effect_id: HashMap<String, Option<String>> = HashMap::new();
        let mut assistant_queues: HashMap<(Option<TurnId>, String), VecDeque<Option<String>>> =
            HashMap::new();
        let mut call_queues: HashMap<(Option<TurnId>, String), VecDeque<Option<String>>> =
            HashMap::new();
        let mut latest_for_target: Option<workspace::FileIdentity> = None;

        for entry in &entries {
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
                        let Some(id) = call.get("id").and_then(serde_json::Value::as_str) else {
                            continue;
                        };
                        let Some(name) = call.get("name").and_then(serde_json::Value::as_str)
                        else {
                            continue;
                        };
                        let target = self.file_target_for_call(name, call.get("input"));
                        assistant_queues
                            .entry((entry.turn_id, id.to_owned()))
                            .or_default()
                            .push_back(target);
                    }
                }
                TranscriptKind::ToolCall => {
                    let Some(payload) = entry.payload.as_ref() else {
                        continue;
                    };
                    let desc = payload.get("descriptor").unwrap_or(payload);
                    let Some(name) = desc.get("name").and_then(serde_json::Value::as_str) else {
                        continue;
                    };
                    let target = self.file_target_for_call(name, desc.get("input"));
                    if let Some(eff_id) = desc.get("effect_id").and_then(serde_json::Value::as_str)
                    {
                        by_effect_id.insert(eff_id.to_owned(), target.clone());
                    }
                    if let Some(id) = desc
                        .get("tool_call_id")
                        .or_else(|| desc.get("id"))
                        .and_then(serde_json::Value::as_str)
                    {
                        if let Some(q) = assistant_queues.get_mut(&(entry.turn_id, id.to_owned())) {
                            let _ = q.pop_front();
                        }
                        call_queues
                            .entry((entry.turn_id, id.to_owned()))
                            .or_default()
                            .push_back(target);
                    }
                }
                TranscriptKind::ToolResult => {
                    let Some(payload) = entry.payload.as_ref() else {
                        continue;
                    };
                    let call_id = payload
                        .get("tool_call_id")
                        .and_then(serde_json::Value::as_str);
                    let popped_target = call_id.and_then(|cid| {
                        let key = (entry.turn_id, cid.to_owned());
                        call_queues
                            .get_mut(&key)
                            .and_then(VecDeque::pop_front)
                            .or_else(|| {
                                assistant_queues.get_mut(&key).and_then(VecDeque::pop_front)
                            })
                    });
                    let resolved_target = payload
                        .get("effect_id")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|eff| by_effect_id.get(eff).cloned())
                        .or(popped_target)
                        .flatten();
                    if resolved_target.as_deref() != Some(target_path) {
                        continue;
                    }
                    if payload.get("error").is_some() {
                        continue;
                    }
                    let parsed = payload.get("output").cloned().or_else(|| {
                        payload
                            .get("provider_content")
                            .and_then(serde_json::Value::as_str)
                            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                    });
                    let Some(parsed) = parsed else {
                        continue;
                    };
                    let Some(hash) = parsed
                        .get("sha256")
                        .and_then(serde_json::Value::as_str)
                        .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
                    else {
                        continue;
                    };
                    let size = parsed
                        .get("size")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    let modified_ns = parsed
                        .get("modified_ns")
                        .and_then(serde_json::Value::as_u64)
                        .map_or(0_u128, u128::from);
                    latest_for_target = Some(workspace::FileIdentity {
                        hash: hash.to_owned(),
                        size,
                        modified_ns,
                    });
                }
                _ => {}
            }
        }
        latest_for_target
    }
}

impl tools::FileSnapshotStore for DurableSnapshotStore {
    fn save(&self, scope: &str, path: &str, id: &workspace::FileIdentity) {
        self.storage.save_file_snapshot(
            scope,
            path,
            &id.hash,
            id.size,
            id.modified_ns,
            wall_now_ms(),
        );
    }

    fn load(&self, scope: &str, path: &str) -> Option<workspace::FileIdentity> {
        if let Some((hash, size, modified_ns)) = self.storage.load_file_snapshot(scope, path) {
            return Some(workspace::FileIdentity {
                hash,
                size,
                modified_ns,
            });
        }
        let raw_sid = scope.strip_prefix("session:")?;
        let sid = SessionId::from_uuid(uuid::Uuid::parse_str(raw_sid).ok()?);
        let recovered = self.recover_from_transcript(sid, path)?;
        self.save(scope, path, &recovered);
        Some(recovered)
    }
}

impl EngineBuilder {
    /// Creates a builder.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            database_path: None,
            workspace_root: None,
            enabled_tools: None,
            deny_globs: Vec::new(),
            conversation_root: None,
            permission_mode: latte_core::PermissionMode::Ask,
            require_verification: false,
        }
    }
    /// Selects the trusted workspace root for engine-owned tools.
    #[must_use]
    pub fn workspace_root(mut self, root: impl AsRef<Path>) -> Self {
        self.workspace_root = Some(root.as_ref().to_owned());
        self
    }
    /// Enables exactly the named tools. An empty set disables every tool.
    #[must_use]
    pub fn enabled_tools(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.enabled_tools = Some(names.into_iter().map(Into::into).collect());
        self
    }
    /// Adds workspace-relative glob patterns denied before any tool executes.
    #[must_use]
    pub fn deny_globs(mut self, patterns: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.deny_globs = patterns.into_iter().map(Into::into).collect();
        self
    }
    /// Selects the authoritative `SQLite` database. The default is process-local memory.
    #[must_use]
    pub fn database_path(mut self, path: impl AsRef<Path>) -> Self {
        self.database_path = Some(path.as_ref().to_owned());
        self
    }
    /// Selects the trusted root for append-only per-Session conversation files.
    #[must_use]
    pub fn conversation_root(mut self, path: impl AsRef<Path>) -> Self {
        self.conversation_root = Some(path.as_ref().to_owned());
        self
    }
    /// Sets the default session permission mode enforced by the engine.
    #[must_use]
    pub const fn permission_mode(mut self, mode: latte_core::PermissionMode) -> Self {
        self.permission_mode = mode;
        self
    }
    /// Enforces verified completion whenever a linked turn mutates workspace files.
    #[must_use]
    pub const fn require_verification(mut self, required: bool) -> Self {
        self.require_verification = required;
        self
    }
    /// Starts the actor and initializes durable storage.
    pub fn build(self) -> Result<EngineHandle, StorageError> {
        let root = self.workspace_root.unwrap_or(
            std::env::current_dir().map_err(|e| StorageError::InvalidData(e.to_string()))?,
        );
        // Persist a stable identity rather than a presentation spelling. On
        // macOS `/var` and `/private/var` can name the same workspace; a TUI
        // started through the other spelling must still find its Sessions.
        let workspace_identity = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        let workspace_root = workspace_identity
            .to_str()
            .ok_or_else(|| StorageError::InvalidData("workspace root is not valid UTF-8".into()))?
            .to_owned();
        let database_path = self.database_path;
        let inferred_conversation_root = database_path.as_ref().and_then(|path| {
            path.parent().and_then(|parent| {
                let canonical_parent =
                    std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_owned());
                (path.file_name().is_some_and(|name| name == "state.db")
                    && path.is_absolute()
                    && !canonical_parent.starts_with(&workspace_identity))
                .then(|| parent.join("sessions"))
            })
        });
        let tools = tools::ToolRegistry::new(
            &root,
            self.enabled_tools.as_ref(),
            &self.deny_globs,
            database_path.as_deref(),
        )
        .map_err(|e| StorageError::InvalidData(e.to_string()))?;
        let storage = match database_path {
            Some(path) => {
                let absolute_path = if path.is_absolute() {
                    path.clone()
                } else {
                    std::env::current_dir()
                        .map_err(|error| StorageError::InvalidData(error.to_string()))?
                        .join(&path)
                };
                let canonical_parent = absolute_path
                    .parent()
                    .and_then(|parent| std::fs::canonicalize(parent).ok());
                if canonical_parent
                    .as_ref()
                    .is_some_and(|parent| parent.starts_with(&workspace_identity))
                {
                    storage::Storage::open_in_workspace(&path, &workspace_root)?
                } else {
                    storage::Storage::open(&path)?
                }
            }
            None => storage::Storage::memory()?,
        };
        let (project_key_raw, vcs_identity, storage_key, git_common_dir) =
            workspace_catalog_identity(&root, &workspace_root);
        let project_key =
            latte_core::ProjectKey::new(&project_key_raw).map_err(StorageError::InvalidData)?;
        storage.register_workspace(
            &workspace_root,
            project_key.as_str(),
            &vcs_identity,
            &storage_key,
            git_common_dir.as_deref(),
            wall_now_ms(),
        )?;
        let conversation_root = self.conversation_root.or(inferred_conversation_root);
        let conversation_store = conversation_root
            .as_deref()
            .map(|root| conversation::ConversationStore::open(root, &storage_key))
            .transpose()
            .map_err(StorageError::InvalidData)?
            .map(Arc::new);
        let storage = Arc::new(storage);
        let tools = tools.with_snapshot_store(Arc::new(DurableSnapshotStore {
            storage: Arc::clone(&storage),
            conversation_store: conversation_store.clone(),
            workspace_root: workspace_identity.clone(),
        }));
        #[cfg(test)]
        let (events, _) = broadcast::channel(32);
        let (session_events, _) = broadcast::channel(64);
        let handle = EngineHandle {
            #[cfg(test)]
            events,
            session_events,
            storage,
            tools: Arc::new(tools),
            workspace_root: Arc::from(workspace_root),
            project_key,
            process_supervision_supported: cfg!(unix),
            process_group_probe_override: None,
            operation_gate: Arc::new(Semaphore::new(1)),
            conversation_root,
            conversation_store,
            default_permission_mode: self.permission_mode,
            require_verification: Arc::new(std::sync::atomic::AtomicBool::new(
                self.require_verification,
            )),
            #[cfg(test)]
            completion_hook: Arc::new(std::sync::Mutex::new(None)),
        };
        handle.reconcile_startup_conversations()?;
        Ok(handle)
    }
}
/// Restricted capability for dispatch and subscription.
///
/// Public capability matrix (kept exhaustive by `public_api_matrix_is_complete`):
///
/// | Class | Methods |
/// |---|---|
/// | Read-only | `tool_descriptors`, `changed_files`, `workspace_manifest`, `subscribe`, `show`, `list`, `effect_status`, `unknown_effects_for_turn`, `runtime_checkpoint`, `permission_matches` |
/// | Bootstrap authority | `create_turn`, `acquire_lease`, `renew_lease`, `release_lease` |
/// | Fenced authoritative mutation | `execute_tool`, `reissue_tool_permission`, `execute_process`, `execute_verification`, `reissue_process_permission`, `apply_transition`, `complete_verified_turn`, `interrupt_after_lease_loss`, `resolve_unknown_effect_and_abort`, `persist_runtime_checkpoint` |
///
/// Raw effect-ledger mutation is intentionally absent from this public handle.
/// These compile-fail examples are an API-boundary contract, not usage examples.
///
/// ```compile_fail
/// fn forge(h: &latte_engine::EngineHandle, run: latte_core::TurnId) {
///     h.record_effect_started("effect", run, 0).unwrap();
/// }
/// ```
/// ```compile_fail
/// fn forge(h: &latte_engine::EngineHandle, run: latte_core::TurnId) {
///     h.record_effect_declared("effect", run, 1, "{}", 0).unwrap();
/// }
/// ```
/// ```compile_fail
/// fn forge(h: &latte_engine::EngineHandle) {
///     h.record_effect_prepared("effect", "digest", "{}", 0).unwrap();
/// }
/// ```
/// ```compile_fail
/// fn forge(h: &latte_engine::EngineHandle) {
///     h.start_prepared_effect("effect", "digest", 0).unwrap();
/// }
/// ```
/// ```compile_fail
/// fn forge(h: &latte_engine::EngineHandle) {
///     h.record_effect_finished("effect", true, "{}", 0).unwrap();
/// }
/// ```
/// ```compile_fail
/// fn forge(h: &latte_engine::EngineHandle) {
///     h.record_effect_attempt("effect", 1, "started", "{}").unwrap();
/// }
/// ```
/// ```compile_fail
/// fn forge(h: &latte_engine::EngineHandle) {
///     h.record_effect_observed("effect", 0).unwrap();
/// }
/// ```
/// ```compile_fail
/// fn forge(h: &latte_engine::EngineHandle, run: latte_core::TurnId) {
///     h.record_evidence("evidence", run, "{}", None).unwrap();
/// }
/// ```
/// ```compile_fail
/// fn forge(h: &latte_engine::EngineHandle, run: latte_core::TurnId) {
///     h.put_runtime_checkpoint(run, "{}", 0).unwrap();
/// }
/// ```
/// ```compile_fail
/// fn forge(h: &latte_engine::EngineHandle) {
///     h.reconcile_unknown_failed("effect", 0).unwrap();
/// }
/// ```
/// ```compile_fail
/// fn forge(h: &latte_engine::EngineHandle) {
///     h.record_command_result("command", "forged", 0).unwrap();
/// }
/// ```
/// ```compile_fail
/// fn forge(h: &latte_engine::EngineHandle, run: latte_core::TurnId) {
///     h.abandon_pending_effect("effect", run, 0).unwrap();
/// }
/// ```
/// ```compile_fail
/// fn forge() -> latte_engine::Lease {
///     latte_engine::Lease { owner: "fake".into(), fencing_token: 1, expires_at_ms: u64::MAX }
/// }
/// ```
/// ```compile_fail
/// fn forge(h: &latte_engine::EngineHandle, state: latte_core::TurnState, lease: &latte_engine::Lease) {
///     h.append_event(&state, 0, panic!(), &panic!(), 0, lease).unwrap();
/// }
/// ```
/// ```compile_fail
/// fn forge(h: &latte_engine::EngineHandle, run: latte_core::TurnId, lease: &latte_engine::Lease) {
///     h.record_verification_evidence(run, 0, lease, panic!(), 0).unwrap();
/// }
/// ```
#[derive(Clone)]
pub struct EngineHandle {
    #[cfg(test)]
    events: broadcast::Sender<EventEnvelope>,
    session_events: broadcast::Sender<SessionEventEnvelope>,
    storage: Arc<storage::Storage>,
    tools: Arc<tools::ToolRegistry>,
    workspace_root: Arc<str>,
    project_key: latte_core::ProjectKey,
    process_supervision_supported: bool,
    process_group_probe_override: Option<process::GroupProbe>,
    operation_gate: Arc<Semaphore>,
    conversation_root: Option<PathBuf>,
    conversation_store: Option<Arc<conversation::ConversationStore>>,
    default_permission_mode: latte_core::PermissionMode,
    require_verification: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    completion_hook: CompletionHook,
}
impl std::fmt::Debug for EngineHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EngineHandle")
            .finish_non_exhaustive()
    }
}
/// Authoritative receipt returned directly from the `SQLite` transaction that
/// updated a session's permission posture (never re-read from a post-commit
/// mutable snapshot, preventing cross-client version aliasing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionPermissionModeUpdate {
    pub session_id: SessionId,
    pub permission_mode: latte_core::PermissionMode,
    pub permission_mode_version: u64,
    pub session_revision: u64,
}

impl EngineHandle {
    /// Returns the logical repository key grouping linked Git worktrees of this workspace.
    #[must_use]
    pub const fn project_key(&self) -> &latte_core::ProjectKey {
        &self.project_key
    }

    /// Durably updates the permission posture of an existing local session with
    /// an optional server-owned version CAS fence (`expected != current` rejects
    /// with [`StorageError::StaleSessionRevision`] without overwriting concurrent writes).
    pub fn set_session_permission_mode_versioned_v2(
        &self,
        session_id: SessionId,
        mode: latte_core::PermissionMode,
        expected_version: Option<u64>,
    ) -> Result<SessionPermissionModeUpdate, StorageError> {
        self.require_local_session(session_id)?;
        let (permission_mode_version, session_revision) = self
            .storage
            .set_session_permission_mode_versioned(session_id, mode, expected_version)?
            .ok_or(StorageError::SessionNotFound(session_id))?;
        #[cfg(test)]
        self.turn_completion_hook(20);
        Ok(SessionPermissionModeUpdate {
            session_id,
            permission_mode: mode,
            permission_mode_version,
            session_revision,
        })
    }

    /// Reads the active permission posture for `session_id` directly from `SQLite`.
    #[must_use]
    pub fn session_permission_mode(&self, session_id: SessionId) -> latte_core::PermissionMode {
        if let Ok(Some(mode)) = self.storage.session_permission_mode(session_id) {
            return mode;
        }
        self.default_permission_mode
    }

    /// Returns whether this engine enforces post-mutation verification before
    /// a changed turn may commit `Complete`.
    #[must_use]
    pub fn requires_verification(&self) -> bool {
        self.require_verification
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Promotes this engine handle to enforce complete fail-closed workspace
    /// scans and post-mutation verification evidence.
    pub fn enable_required_verification(&self) {
        self.require_verification
            .store(true, std::sync::atomic::Ordering::Release);
    }

    fn reconcile_startup_conversations(&self) -> Result<(), StorageError> {
        let (Some(root), Some(primary_store)) = (&self.conversation_root, &self.conversation_store)
        else {
            return Ok(());
        };
        self.reconcile_workspace_bucket(&self.workspace_root, primary_store)?;
        for (ws_root, ws_key) in self.storage.registered_workspaces()? {
            if ws_root == self.workspace_root.as_ref() {
                continue;
            }
            let bucket_path = root.join(&ws_key);
            let Ok(metadata) = std::fs::symlink_metadata(&bucket_path) else {
                continue;
            };
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                continue;
            }
            let Ok(other_store) = conversation::ConversationStore::open(root, &ws_key) else {
                continue;
            };
            // Isolate foreign workspace buckets: a sibling workspace exceeding
            // its orphan-scan cap or having a damaged bucket must not block
            // opening the current workspace.
            let _ = self.reconcile_workspace_bucket(&ws_root, &other_store);
        }
        Ok(())
    }

    fn reconcile_workspace_bucket(
        &self,
        workspace_root: &str,
        store: &conversation::ConversationStore,
    ) -> Result<(), StorageError> {
        let now_ms = wall_now_ms();
        self.reconcile_expired_materializing_for_bucket(workspace_root, store, now_ms, false)?;
        let known = self.storage.all_session_ids()?;
        let orphans = store
            .scan_orphans(&known)
            .map_err(StorageError::InvalidData)?;
        if !orphans.is_empty() {
            let empty_overrides = std::collections::BTreeMap::new();
            self.storage.rebuild_sessions_from_jsonl(
                workspace_root,
                &orphans,
                &empty_overrides,
                now_ms,
            )?;
        }
        for (session_id, created_at_ms) in self
            .storage
            .sessions_needing_conversation_reconcile(workspace_root)?
        {
            self.sync_workspace_session_conversation(
                workspace_root,
                store,
                session_id,
                created_at_ms,
            )?;
        }
        Ok(())
    }

    fn reconcile_expired_materializing_for_bucket(
        &self,
        workspace_root: &str,
        store: &conversation::ConversationStore,
        now_ms: u64,
        emit_events: bool,
    ) -> Result<(), StorageError> {
        for record in self
            .storage
            .materializing_sessions_for_workspace(workspace_root, now_ms)?
        {
            let session_id = record.session_id;
            match store
                .inspect_for_materializing(session_id)
                .map_err(StorageError::InvalidData)?
            {
                Some(doc) => {
                    let mut overrides = std::collections::BTreeMap::new();
                    overrides.insert(session_id, record);
                    match self.storage.rebuild_sessions_from_jsonl(
                        workspace_root,
                        std::slice::from_ref(&doc),
                        &overrides,
                        now_ms,
                    ) {
                        Ok(rebuilt) if rebuilt > 0 && emit_events => {
                            if let Ok(snapshot) = self.session_snapshot_tail_v2(session_id, 500) {
                                let _ = self.session_events.send(SessionEventEnvelope {
                                    protocol_version: latte_core::SESSION_PROTOCOL_VERSION,
                                    event_id: latte_core::SessionEventId::from_uuid(
                                        uuid::Uuid::now_v7(),
                                    ),
                                    session_id,
                                    session_revision: snapshot.session_revision,
                                    sequence: snapshot.sequence,
                                    event: latte_core::SessionEvent::LifecycleChanged {
                                        lifecycle: snapshot.lifecycle,
                                        turn_id: snapshot.latest_turn_id,
                                    },
                                });
                            }
                        }
                        Ok(_) | Err(StorageError::EngineUnavailable) => {}
                        Err(error) => return Err(error),
                    }
                }
                None => {
                    match self.storage.delete_expired_materializing_session(
                        session_id,
                        record.observed_lease.as_ref(),
                        now_ms,
                    ) {
                        Ok(_) | Err(StorageError::EngineUnavailable) => {}
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        Ok(())
    }

    fn sync_session_conversation(&self, session_id: SessionId) -> Result<(), StorageError> {
        let Some(store) = &self.conversation_store else {
            return Ok(());
        };
        let metadata = self
            .storage
            .session_v2(session_id)?
            .ok_or(StorageError::SessionNotFound(session_id))?;
        if metadata.workspace_root != self.workspace_root.as_ref() {
            return Err(StorageError::InvalidData(
                "cannot write a Session conversation from a foreign workspace".into(),
            ));
        }
        self.sync_workspace_session_conversation(
            &self.workspace_root,
            store,
            session_id,
            metadata.created_at_ms,
        )
    }

    fn sync_workspace_session_conversation(
        &self,
        _workspace_root: &str,
        store: &conversation::ConversationStore,
        session_id: SessionId,
        created_at_ms: u64,
    ) -> Result<(), StorageError> {
        let outbox = self.storage.conversation_outbox_entries(session_id)?;
        let existing_file = if outbox.is_empty() {
            store
                .read_existing(session_id)
                .map_err(StorageError::InvalidData)?
        } else {
            None
        };
        if !outbox.is_empty() || existing_file.is_some() {
            let last_seq = store
                .sync(session_id, created_at_ms, &outbox)
                .map_err(StorageError::InvalidData)?;
            if let Some(sequence) = outbox.last().map(|entry| entry.sequence) {
                self.storage
                    .acknowledge_conversation_outbox(session_id, sequence)?;
            }
            self.storage
                .advance_session_last_seq_floor(session_id, last_seq)?;
        }

        let now_ms = wall_now_ms();
        let observed = self
            .storage
            .observed_effects_for_repair(session_id, now_ms)?;
        if observed.is_empty() {
            return Ok(());
        }
        let doc = store
            .read_existing(session_id)
            .map_err(StorageError::InvalidData)?;
        let existing_entries = doc
            .as_ref()
            .map_or(&[][..], |document| document.entries.as_slice());
        let jsonl_last_seq = existing_entries.last().map_or(0, |entry| entry.sequence);
        let missing = find_missing_observed_effects(&observed, existing_entries);
        if missing.is_empty() {
            return Ok(());
        }
        if self
            .storage
            .stage_repaired_tool_results(session_id, jsonl_last_seq, &missing, now_ms)?
        {
            let repair_outbox = self.storage.conversation_outbox_entries(session_id)?;
            if !repair_outbox.is_empty() {
                let last_seq = store
                    .sync(session_id, created_at_ms, &repair_outbox)
                    .map_err(StorageError::InvalidData)?;
                if let Some(sequence) = repair_outbox.last().map(|entry| entry.sequence) {
                    self.storage
                        .acknowledge_conversation_outbox(session_id, sequence)?;
                }
                self.storage
                    .advance_session_last_seq_floor(session_id, last_seq)?;
            }
        }
        Ok(())
    }

    fn conversation_page(
        &self,
        session_id: SessionId,
        after: Option<u64>,
        limit: usize,
        tail: bool,
    ) -> Result<Option<TranscriptPage>, StorageError> {
        let Some(store) = &self.conversation_store else {
            return Ok(None);
        };
        self.sync_session_conversation(session_id)?;
        let mut entries = store.read(session_id).map_err(StorageError::InvalidData)?;
        let bounded = limit.clamp(1, 500);
        if tail {
            let start = entries.len().saturating_sub(bounded);
            entries = entries.split_off(start);
            let next_after = entries.last().map(|entry| entry.sequence);
            return Ok(Some(TranscriptPage {
                entries,
                next_after,
                has_more: start > 0,
            }));
        }
        let after = after.unwrap_or(0);
        entries.retain(|entry| entry.sequence > after);
        let has_more = entries.len() > bounded;
        entries.truncate(bounded);
        let next_after = entries.last().map(|entry| entry.sequence);
        Ok(Some(TranscriptPage {
            entries,
            next_after,
            has_more,
        }))
    }

    fn finish_session_response(
        &self,
        mut response: SessionCommitResponse,
    ) -> Result<SessionCommitResponse, StorageError> {
        self.sync_session_conversation(response.snapshot.session_id)?;
        response.snapshot =
            self.session_snapshot_projection_v2(response.snapshot.session_id, 500)?;
        let _ = self
            .session_events
            .send(response.session_event.envelope.clone());
        Ok(response)
    }

    fn ensure_session_lease(session_id: SessionId, lease: &Lease) -> Result<(), StorageError> {
        if lease.scope == format!("session:{session_id}") {
            Ok(())
        } else {
            Err(StorageError::LeaseLost)
        }
    }
}

fn find_missing_observed_effects(
    observed: &[storage::ObservedEffectRecord],
    entries: &[latte_core::TranscriptEntry],
) -> Vec<storage::ObservedEffectRecord> {
    let mut floor_by_effect = std::collections::BTreeMap::<String, u64>::new();
    for entry in entries {
        match entry.kind {
            latte_core::TranscriptKind::ToolCall => {
                if let Some(effect_id) = entry
                    .payload
                    .as_ref()
                    .and_then(|payload| payload.get("descriptor"))
                    .and_then(|descriptor| descriptor.get("effect_id"))
                    .and_then(Value::as_str)
                {
                    floor_by_effect.insert(effect_id.to_owned(), entry.sequence);
                }
            }
            latte_core::TranscriptKind::System => {
                if entry
                    .payload
                    .as_ref()
                    .and_then(|payload| payload.get("status"))
                    .and_then(Value::as_str)
                    == Some("started")
                    && let Some(effect_id) = entry
                        .payload
                        .as_ref()
                        .and_then(|payload| payload.get("effect_id"))
                        .and_then(Value::as_str)
                {
                    floor_by_effect.insert(effect_id.to_owned(), entry.sequence);
                }
            }
            _ => {}
        }
    }

    let mut matched = vec![false; observed.len()];
    let mut consumed_result_seqs = std::collections::BTreeSet::<u64>::new();

    // Pass 1: exact match by `payload.effect_id` or deterministic repair `source_key`.
    for (idx, record) in observed.iter().enumerate() {
        let repair_key = storage::repair_effect_source_key(record.effect_id.as_str());
        if let Some(entry) = entries.iter().find(|entry| {
            entry.kind == latte_core::TranscriptKind::ToolResult
                && !consumed_result_seqs.contains(&entry.sequence)
                && (entry.source_key == repair_key
                    || entry
                        .payload
                        .as_ref()
                        .and_then(|payload| payload.get("effect_id"))
                        .and_then(Value::as_str)
                        == Some(record.effect_id.as_str()))
        }) {
            consumed_result_seqs.insert(entry.sequence);
            matched[idx] = true;
        }
    }

    // Pass 2: 1-to-1 chronological match by `(turn_id, tool_call_id)` after the effect floor.
    for (idx, record) in observed.iter().enumerate() {
        if matched[idx] {
            continue;
        }
        let floor = floor_by_effect
            .get(record.effect_id.as_str())
            .copied()
            .unwrap_or(0);
        if let Some(entry) = entries.iter().find(|entry| {
            entry.kind == latte_core::TranscriptKind::ToolResult
                && !consumed_result_seqs.contains(&entry.sequence)
                && entry.turn_id == Some(record.turn_id)
                && entry.sequence > floor
                && entry
                    .payload
                    .as_ref()
                    .and_then(|payload| payload.get("tool_call_id"))
                    .and_then(Value::as_str)
                    == Some(record.tool_call_id.as_str())
        }) {
            consumed_result_seqs.insert(entry.sequence);
            matched[idx] = true;
        }
    }

    observed
        .iter()
        .enumerate()
        .filter(|(idx, _)| !matched[*idx])
        .map(|(_, record)| record.clone())
        .collect()
}

impl EngineHandle {
    #[cfg(test)]
    fn reject_linked_turn(&self, turn_id: TurnId) -> Result<(), StorageError> {
        if self.storage.is_session_linked_turn(turn_id)? {
            Err(StorageError::LinkedTurnRequiresSessionCommit)
        } else {
            Ok(())
        }
    }
    fn operation_permit(&self) -> tokio::sync::OwnedSemaphorePermit {
        loop {
            if let Ok(permit) = Arc::clone(&self.operation_gate).try_acquire_owned() {
                return permit;
            }
            std::thread::yield_now();
        }
    }

    fn operation_permit_cancellable(
        &self,
        cancellation: Option<&CancellationToken>,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, StorageError> {
        loop {
            if cancellation.is_some_and(CancellationToken::is_cancelled) {
                return Err(StorageError::InvalidData("operation wait cancelled".into()));
            }
            if let Ok(permit) = Arc::clone(&self.operation_gate).try_acquire_owned() {
                if cancellation.is_some_and(CancellationToken::is_cancelled) {
                    return Err(StorageError::InvalidData("operation wait cancelled".into()));
                }
                return Ok(permit);
            }
            std::thread::yield_now();
        }
    }
    #[cfg(test)]
    fn manifest_digest(&self) -> Result<String, ToolError> {
        use sha2::{Digest, Sha256};
        let manifest = self.tools.workspace_manifest()?;
        let bytes =
            serde_json::to_vec(&manifest).map_err(|error| ToolError::Input(error.to_string()))?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
    fn stable_completion_snapshot(
        &self,
        include_legacy: bool,
        cancellation: Option<&CancellationToken>,
    ) -> Result<CompletionSnapshot, StorageError> {
        let cancelled = || cancellation.is_some_and(CancellationToken::is_cancelled);
        for _ in 0..3 {
            if cancelled() {
                return Err(StorageError::InvalidData(
                    "workspace completion snapshot cancelled".into(),
                ));
            }
            let first_manifest = match self.tools.workspace_manifest_cancellable(true, &cancelled) {
                Ok(value) => value,
                Err(ToolError::WorkspaceUnstable(_)) => continue,
                Err(error) => return Err(StorageError::InvalidData(error.to_string())),
            };
            let first = manifest_map_digest(&first_manifest)?;
            #[cfg(test)]
            self.turn_completion_hook(1);
            #[cfg(test)]
            self.turn_completion_hook(2);
            let (second_manifest, legacy_manifest) = if include_legacy {
                let versions = match self
                    .tools
                    .workspace_manifest_exact_and_legacy_cancellable(true, &cancelled)
                {
                    Ok(value) => value,
                    Err(ToolError::WorkspaceUnstable(_)) => continue,
                    Err(error) => return Err(StorageError::InvalidData(error.to_string())),
                };
                (versions.exact, Some(versions.legacy))
            } else {
                let manifest = match self.tools.workspace_manifest_cancellable(true, &cancelled) {
                    Ok(value) => value,
                    Err(ToolError::WorkspaceUnstable(_)) => continue,
                    Err(error) => return Err(StorageError::InvalidData(error.to_string())),
                };
                (manifest, None)
            };
            let second = manifest_map_digest(&second_manifest)?;
            #[cfg(test)]
            self.turn_completion_hook(3);
            if first == second {
                return Ok((second, second_manifest, legacy_manifest));
            }
        }
        Err(StorageError::InvalidData(
            "workspace remained unstable across completion sampling".into(),
        ))
    }
    #[cfg(test)]
    fn set_completion_hook(&self, hook: impl Fn(u8) + Send + Sync + 'static) {
        *self.completion_hook.lock().expect("hook mutex poisoned") = Some(Arc::new(hook));
    }
    #[cfg(test)]
    fn turn_completion_hook(&self, stage: u8) {
        let hook = self
            .completion_hook
            .lock()
            .expect("hook mutex poisoned")
            .clone();
        if let Some(hook) = hook {
            hook(stage);
        }
    }
    /// Lists only tools enabled in this engine instance; registry authority remains private.
    #[must_use]
    pub fn tool_descriptors(&self) -> Vec<ToolDescriptor> {
        let mut tools = self.tools.descriptors();
        if self.process_supervision_supported {
            tools.push(ToolDescriptor {
                name: "process".into(),
                description: crate::tools::tool_description("process").into(),
                input_schema: crate::tools::tool_schema("process"),
                version: 1,
                effect: "process".into(),
            });
            tools.sort_by(|a, b| a.name.cmp(&b.name));
        }
        tools
    }
    /// Computes changed paths through the private fixed safe git profile.
    #[cfg(test)]
    pub fn changed_files(&self) -> Result<Vec<String>, ToolError> {
        self.tools.changed_files()
    }
    /// Captures a deterministic content manifest for truthful non-Git handoff fallback.
    pub fn workspace_manifest(
        &self,
    ) -> Result<std::collections::BTreeMap<String, String>, ToolError> {
        self.tools.workspace_manifest()
    }
    /// Executes an engine-owned operation. Mutations cannot bypass the durable effect ledger.
    #[cfg(test)]
    pub fn execute_tool(
        &self,
        turn_id: TurnId,
        lease: &Lease,
        now_ms: u64,
        invocation: &ToolInvocation<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let _operation = self.operation_permit();
        self.reject_linked_turn(turn_id)
            .map_err(|error| ToolError::Input(error.to_string()))?;
        if lease.owner != invocation.lease_owner || lease.fencing_token != invocation.lease_token {
            return Err(ToolError::InvalidApproval);
        }
        let (prepared, decision, digest) = self
            .tools
            .prepare_for_engine_scoped(invocation, &format!("turn:{turn_id}"))?;
        match decision {
            policy::PolicyDecision::Deny => return Err(ToolError::Denied(invocation.name.into())),
            policy::PolicyDecision::Allow => return self.tools.execute_prepared(prepared),
            policy::PolicyDecision::Ask => {}
        }
        if invocation.approval_digest.is_none() {
            let descriptor=serde_json::json!({"tool":invocation.name,"input":invocation.input,"digest":digest}).to_string();
            self.storage
                .create_prepared_permission(
                    invocation.effect_id,
                    turn_id,
                    invocation.turn_revision.saturating_sub(2),
                    invocation.turn_revision,
                    invocation.attempt,
                    &descriptor,
                    &digest,
                    lease,
                    now_ms,
                )
                .map_err(tool_storage)?;
            return Err(ToolError::PermissionRequired {
                target: invocation.name.into(),
                digest,
            });
        }
        let Some(supplied) = invocation.approval_digest else {
            return Err(ToolError::InvalidApproval);
        };
        if supplied != digest {
            return Err(ToolError::InvalidApproval);
        }
        let authority = self
            .storage
            .consume_permission_and_start(
                invocation.effect_id,
                turn_id,
                invocation.turn_revision,
                lease,
                supplied,
                now_ms,
            )
            .map_err(|_| ToolError::InvalidApproval)?;
        match self.tools.execute_prepared(prepared) {
            Ok(output) => {
                self.storage
                    .finish_effect(
                        &authority,
                        true,
                        &serde_json::json!({"output":output.value}).to_string(),
                        now_ms,
                    )
                    .map_err(tool_storage)?;
                Ok(output)
            }
            Err(error) => {
                if matches!(error, ToolError::Io(_) | ToolError::Path(_)) {
                    self.storage
                        .mark_effect_unknown(&authority, now_ms)
                        .map_err(tool_storage)?;
                } else {
                    self.storage
                        .finish_effect(
                            &authority,
                            false,
                            &serde_json::json!({"error":error.to_string()}).to_string(),
                            now_ms,
                        )
                        .map_err(tool_storage)?;
                }
                Err(error)
            }
        }
    }
    /// Rebinds an expired tool approval to a new lease without executing it.
    #[cfg(test)]
    pub fn reissue_tool_permission(
        &self,
        old_effect_id: &str,
        turn_id: TurnId,
        lease: &Lease,
        now_ms: u64,
        invocation: &ToolInvocation<'_>,
    ) -> Result<String, ToolError> {
        self.reject_linked_turn(turn_id)
            .map_err(|error| ToolError::Input(error.to_string()))?;
        let (_prepared, decision, digest) = self.tools.prepare_for_engine(invocation)?;
        if decision != policy::PolicyDecision::Ask {
            return Err(ToolError::Input(
                "only ask operations can be reissued".into(),
            ));
        }
        let descriptor =
            serde_json::json!({"tool":invocation.name,"input":invocation.input,"digest":digest})
                .to_string();
        self.storage
            .replace_pending_effect(
                old_effect_id,
                invocation.effect_id,
                turn_id,
                invocation.turn_revision,
                invocation.attempt,
                &descriptor,
                &digest,
                lease,
                now_ms,
            )
            .map_err(tool_storage)?;
        Ok(digest)
    }
    /// Subscribes to subsequent events.
    #[cfg(test)]
    #[must_use]
    pub fn subscribe(&self) -> Subscription {
        Subscription {
            receiver: self.events.subscribe(),
        }
    }
    /// Subscribes to v2 durable session events. A lag is a signal to reload a
    /// snapshot; events are not a second source of truth.
    #[must_use]
    pub fn subscribe_sessions(&self) -> SessionSubscription {
        SessionSubscription {
            receiver: self.session_events.subscribe(),
        }
    }
    /// Creates a durable v2 session and its initial linked child. This performs
    /// no provider call or credential resolution.
    #[allow(clippy::needless_pass_by_value)]
    pub fn create_session_v2(
        &self,
        session_id: SessionId,
        turn_id: TurnId,
        binding: SessionProviderBinding,
        prompt: &str,
        now_ms: u64,
    ) -> Result<SessionSnapshot, StorageError> {
        let baseline = std::collections::BTreeMap::new();
        let effective_mode = self.session_permission_mode(session_id);
        self.storage.create_session_v2_with_mode(
            session_id,
            turn_id,
            &binding,
            &self.workspace_root,
            prompt,
            &baseline,
            effective_mode,
            now_ms,
        )?;
        self.sync_session_conversation(session_id)?;
        self.session_snapshot_tail_v2(session_id, 500)
    }
    /// Atomically accepts a new Session submission and starts its first child
    /// under the exact session lease. A failure commits neither the user card nor
    /// a token-zero active child.
    #[cfg(test)]
    #[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
    pub fn create_started_session_v2(
        &self,
        command_id: &latte_core::SessionCommandId,
        session_id: SessionId,
        turn_id: TurnId,
        binding: SessionProviderBinding,
        prompt: &str,
        lease: &Lease,
        now_ms: u64,
        focus: Option<&str>,
    ) -> Result<latte_core::CreateOutcome<SessionSnapshot>, StorageError> {
        self.create_started_session_v2_with_mode(
            command_id, session_id, turn_id, binding, prompt, None, lease, now_ms, focus,
        )
    }

    /// Atomically accepts a new Session submission with an optional initial
    /// permission posture. When `permission_mode` is `Some`, it is persisted
    /// only if a fresh session is created (`CreateOutcome::Created`); replays,
    /// conflicts, and validation errors never mutate an existing session's
    /// permission posture.
    #[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
    pub fn create_started_session_v2_with_mode(
        &self,
        command_id: &latte_core::SessionCommandId,
        session_id: SessionId,
        turn_id: TurnId,
        binding: SessionProviderBinding,
        prompt: &str,
        permission_mode: Option<latte_core::PermissionMode>,
        lease: &Lease,
        now_ms: u64,
        focus: Option<&str>,
    ) -> Result<latte_core::CreateOutcome<SessionSnapshot>, StorageError> {
        let baseline = std::collections::BTreeMap::new();
        let effective_mode =
            permission_mode.unwrap_or_else(|| self.session_permission_mode(session_id));
        match self.storage.begin_materializing_session_v2_with_mode(
            command_id,
            session_id,
            turn_id,
            &binding,
            &self.workspace_root,
            prompt,
            permission_mode,
            effective_mode,
            lease,
            now_ms,
            focus,
        )? {
            storage::BeginMaterializingOutcome::Replayed => {
                self.sync_session_conversation(session_id)?;
                Ok(latte_core::CreateOutcome::Replayed(
                    self.session_snapshot_tail_v2(session_id, 500)?,
                ))
            }
            storage::BeginMaterializingOutcome::Prepared(prepared) => {
                #[cfg(test)]
                self.turn_completion_hook(10);
                if let Some(store) = &self.conversation_store
                    && let Err(error) = store.sync(
                        session_id,
                        now_ms,
                        std::slice::from_ref(&prepared.user_entry),
                    )
                {
                    let _ = self
                        .storage
                        .abort_materializing_session_for_owner(session_id, lease);
                    return Err(StorageError::InvalidData(error));
                }
                #[cfg(test)]
                self.turn_completion_hook(11);
                let (_, session_event) = self.storage.activate_materializing_session_v2(
                    command_id,
                    &prepared.command_digest,
                    session_id,
                    turn_id,
                    &prepared.user_entry,
                    &baseline,
                    false,
                    lease,
                    now_ms,
                )?;
                if self.conversation_store.is_some() {
                    self.storage
                        .acknowledge_conversation_outbox(session_id, 1)?;
                }
                let snapshot = self.session_snapshot_tail_v2(session_id, 500)?;
                let _ = self.session_events.send(session_event.envelope);
                Ok(latte_core::CreateOutcome::Created(snapshot))
            }
        }
    }

    /// Pre-acquire durable dedup lookup for a session-create command.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn lookup_create_replay(
        &self,
        command_id: &latte_core::SessionCommandId,
        session_id: SessionId,
        prompt: &str,
        binding: &SessionProviderBinding,
        focus: Option<&str>,
    ) -> Result<Option<SessionSnapshot>, StorageError> {
        self.lookup_create_replay_with_mode(command_id, session_id, prompt, binding, focus, None)
    }

    /// Mode-aware pre-acquire durable dedup lookup for a session-create command.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub fn lookup_create_replay_with_mode(
        &self,
        command_id: &latte_core::SessionCommandId,
        session_id: SessionId,
        prompt: &str,
        binding: &SessionProviderBinding,
        focus: Option<&str>,
        permission_mode: Option<latte_core::PermissionMode>,
    ) -> Result<Option<SessionSnapshot>, StorageError> {
        if let Some(snapshot) = self.storage.lookup_create_replay_with_mode(
            command_id,
            session_id,
            &self.workspace_root,
            prompt,
            binding,
            focus,
            permission_mode,
        )? {
            return Ok(Some(snapshot));
        }
        let Some(_) = self.storage.lookup_materializing_create_command(
            command_id,
            session_id,
            &self.workspace_root,
            prompt,
            binding,
            focus,
            permission_mode,
        )?
        else {
            return Ok(None);
        };
        for _ in 0..5 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            if let Some(snapshot) = self.storage.lookup_create_replay_with_mode(
                command_id,
                session_id,
                &self.workspace_root,
                prompt,
                binding,
                focus,
                permission_mode,
            )? {
                return Ok(Some(snapshot));
            }
        }
        let now_ms = wall_now_ms();
        let Some(record) = self.storage.lookup_materializing_create_command(
            command_id,
            session_id,
            &self.workspace_root,
            prompt,
            binding,
            focus,
            permission_mode,
        )?
        else {
            return self.storage.lookup_create_replay_with_mode(
                command_id,
                session_id,
                &self.workspace_root,
                prompt,
                binding,
                focus,
                permission_mode,
            );
        };
        if record
            .observed_lease
            .as_ref()
            .is_some_and(|lease| lease.expires_at_ms > now_ms)
        {
            return Err(StorageError::EngineUnavailable);
        }
        if let Some(store) = &self.conversation_store
            && let Some(doc) = store
                .inspect_for_materializing(session_id)
                .map_err(StorageError::InvalidData)?
        {
            let mut overrides = std::collections::BTreeMap::new();
            overrides.insert(session_id, record);
            self.storage.rebuild_sessions_from_jsonl(
                &self.workspace_root,
                std::slice::from_ref(&doc),
                &overrides,
                now_ms,
            )?;
            return self.storage.lookup_create_replay_with_mode(
                command_id,
                session_id,
                &self.workspace_root,
                prompt,
                binding,
                focus,
                permission_mode,
            );
        }
        self.storage.discard_crashed_materializing_session(
            session_id,
            command_id,
            record.observed_lease.as_ref(),
            now_ms,
        )?;
        self.storage.lookup_create_replay_with_mode(
            command_id,
            session_id,
            &self.workspace_root,
            prompt,
            binding,
            focus,
            permission_mode,
        )
    }

    /// Convenience: create and return the snapshot, treating replay as success.
    /// Generates a fresh command id, so it is suitable for in-process callers
    /// Convenience wrapper for tests that do not need crash-safe replay.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn create_started_session_v2_snapshot(
        &self,
        session_id: SessionId,
        turn_id: TurnId,
        binding: SessionProviderBinding,
        prompt: &str,
        lease: &Lease,
        now_ms: u64,
        focus: Option<&str>,
    ) -> Result<SessionSnapshot, StorageError> {
        let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7());
        match self.create_started_session_v2(
            &command_id,
            session_id,
            turn_id,
            binding,
            prompt,
            lease,
            now_ms,
            focus,
        )? {
            latte_core::CreateOutcome::Created(s) | latte_core::CreateOutcome::Replayed(s) => Ok(s),
        }
    }
    /// Creates an immutable child run for a ready completed session.
    #[cfg(test)]
    pub fn create_session_follow_up_v2(
        &self,
        session_id: SessionId,
        turn_id: TurnId,
        expected_session_revision: u64,
        prompt: &str,
        now_ms: u64,
    ) -> Result<SessionSnapshot, StorageError> {
        let baseline = std::collections::BTreeMap::new();
        self.storage.create_session_follow_up_v2(
            session_id,
            turn_id,
            expected_session_revision,
            prompt,
            &baseline,
            now_ms,
        )?;
        self.sync_session_conversation(session_id)?;
        self.session_snapshot_tail_v2(session_id, 500)
    }
    /// Atomically accepts and starts a follow-up child under the exact Session
    /// lease, preserving the completed parent if any precondition fails.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn create_started_session_follow_up_v2(
        &self,
        command_id: Option<&latte_core::SessionCommandId>,
        session_id: SessionId,
        turn_id: TurnId,
        expected_session_revision: u64,
        prompt: &str,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<latte_core::CreateOutcome<SessionSnapshot>, StorageError> {
        self.create_started_session_follow_up_v2_with_mode(
            command_id,
            session_id,
            turn_id,
            expected_session_revision,
            prompt,
            None,
            None,
            lease,
            now_ms,
        )
    }

    /// Atomically accepts and starts a follow-up child, applying an optional
    /// `permission_mode` and/or asserting `expected_permission_mode` inside the
    /// same `SQLite` transaction. Stale revisions, stale permission modes,
    /// non-ready lifecycles, replays, and idempotency mismatches leave the
    /// session's permission mode untouched.
    #[allow(clippy::too_many_arguments)]
    pub fn create_started_session_follow_up_v2_with_mode(
        &self,
        command_id: Option<&latte_core::SessionCommandId>,
        session_id: SessionId,
        turn_id: TurnId,
        expected_session_revision: u64,
        prompt: &str,
        permission_mode: Option<latte_core::PermissionMode>,
        expected_permission_mode: Option<latte_core::PermissionMode>,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<latte_core::CreateOutcome<SessionSnapshot>, StorageError> {
        let baseline = std::collections::BTreeMap::new();
        let (outcome, session_event) = self.storage.create_started_session_follow_up_v2_with_mode(
            command_id,
            session_id,
            turn_id,
            expected_session_revision,
            prompt,
            &baseline,
            false,
            permission_mode,
            expected_permission_mode,
            lease,
            now_ms,
        )?;
        match outcome {
            latte_core::CreateOutcome::Created(snapshot) => {
                let response = self.finish_session_response(SessionCommitResponse {
                    snapshot,
                    session_event: session_event.ok_or_else(|| {
                        StorageError::InvalidData(
                            "atomic follow-up start omitted its durable event".into(),
                        )
                    })?,
                })?;
                Ok(latte_core::CreateOutcome::Created(response.snapshot))
            }
            latte_core::CreateOutcome::Replayed(snapshot) => {
                Ok(latte_core::CreateOutcome::Replayed(snapshot))
            }
        }
    }

    /// Pre-acquire durable dedup lookup for a follow-up command.
    #[cfg(test)]
    pub fn lookup_follow_up_replay(
        &self,
        command_id: &latte_core::SessionCommandId,
        session_id: SessionId,
        expected_session_revision: u64,
        prompt: &str,
    ) -> Result<Option<SessionSnapshot>, StorageError> {
        self.lookup_follow_up_replay_with_mode(
            command_id,
            session_id,
            expected_session_revision,
            prompt,
            None,
            None,
        )
    }

    /// Mode-aware pre-acquire durable dedup lookup for a follow-up command.
    pub fn lookup_follow_up_replay_with_mode(
        &self,
        command_id: &latte_core::SessionCommandId,
        session_id: SessionId,
        expected_session_revision: u64,
        prompt: &str,
        permission_mode: Option<latte_core::PermissionMode>,
        expected_permission_mode: Option<latte_core::PermissionMode>,
    ) -> Result<Option<SessionSnapshot>, StorageError> {
        self.storage.lookup_follow_up_replay_with_mode(
            command_id,
            session_id,
            expected_session_revision,
            prompt,
            permission_mode,
            expected_permission_mode,
        )
    }

    /// Switches the provider/model binding for subsequent children of an idle
    /// Session and publishes the durable binding-change event.
    pub fn switch_session_binding_v2(
        &self,
        session_id: SessionId,
        expected_session_revision: u64,
        binding: &SessionProviderBinding,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<SessionSnapshot, StorageError> {
        let response = self.storage.switch_session_binding_v2(
            session_id,
            expected_session_revision,
            binding,
            lease,
            now_ms,
        )?;
        Ok(self.finish_session_response(response)?.snapshot)
    }
    /// Reads one paged session projection.
    pub fn session_snapshot_v2(
        &self,
        session_id: SessionId,
        after: Option<u64>,
        limit: usize,
    ) -> Result<SessionSnapshot, StorageError> {
        let mut snapshot = self.storage.session_snapshot_v2(session_id, after, limit)?;
        if let Some(page) = self.conversation_page(session_id, after, limit, false)? {
            snapshot.transcript = page;
        }
        Ok(snapshot)
    }

    /// Recovers all expired leases in this engine's storage and, for every
    /// recovered linked child, refreshes its snapshot and broadcasts the
    /// committed session event so connected SSE clients wake and refetch.
    /// Called periodically by the server's recovery sweeper.
    pub fn recover_expired_leases(&self) -> Result<(), StorageError> {
        let now_ms = crate::wall_now_ms();
        let recovered = self.storage.recover_at(now_ms)?;
        for response in recovered {
            self.sync_session_conversation(response.snapshot.session_id)?;
            let _ = self
                .session_events
                .send(response.session_event.envelope.clone());
        }
        if let Some(store) = &self.conversation_store {
            self.reconcile_expired_materializing_for_bucket(
                &self.workspace_root,
                store,
                now_ms,
                true,
            )?;
        }
        Ok(())
    }

    /// Reads the newest bounded transcript cards for presentation and resume
    /// reconciliation. Durable history reconstruction continues to use the
    /// forward-paged `session_snapshot_v2` API.
    pub fn session_snapshot_tail_v2(
        &self,
        session_id: SessionId,
        limit: usize,
    ) -> Result<SessionSnapshot, StorageError> {
        let mut snapshot = self.storage.session_snapshot_tail_v2(session_id, limit)?;
        if let Some(page) = self.conversation_page(session_id, None, limit, true)? {
            snapshot.transcript = page;
        }
        Ok(snapshot)
    }

    /// Reads up to `limit` (clamped to `1..=500`) transcript entries strictly
    /// older than `before_sequence` (or the newest tail when `before_sequence`
    /// is `None`), in ascending sequence order, reporting `has_more` when even
    /// earlier entries exist.
    pub fn session_transcript_before_v2(
        &self,
        session_id: SessionId,
        before_sequence: Option<u64>,
        limit: usize,
    ) -> Result<TranscriptPage, StorageError> {
        let page = self
            .storage
            .session_transcript_before_v2(session_id, before_sequence, limit)?;
        if let Some(store) = &self.conversation_store {
            self.sync_session_conversation(session_id)?;
            let mut entries = store.read(session_id).map_err(StorageError::InvalidData)?;
            if let Some(before) = before_sequence {
                entries.retain(|entry| entry.sequence < before);
            }
            let bounded = limit.clamp(1, 500);
            let start = entries.len().saturating_sub(bounded);
            let slice = entries.split_off(start);
            let next_after = slice.last().map(|entry| entry.sequence);
            return Ok(TranscriptPage {
                entries: slice,
                next_after,
                has_more: start > 0,
            });
        }
        Ok(page)
    }

    /// Reads one session's complete projection window: the newest
    /// `compact_summary` card and every entry at or after its semantic retain
    /// floor (the verbatim suffix the summary promised to replay). Provider
    /// request construction, the read-only context projection, and commit
    /// responses use this so a retained suffix can never be silently eaten by
    /// a raw newest-N page. Falls back to the bounded tail when no summary
    /// exists.
    pub fn session_snapshot_projection_v2(
        &self,
        session_id: SessionId,
        fallback_limit: usize,
    ) -> Result<SessionSnapshot, StorageError> {
        let mut snapshot = self
            .storage
            .session_snapshot_projection_v2(session_id, fallback_limit)?;
        if let Some(store) = self.conversation_store.as_ref() {
            self.sync_session_conversation(session_id)?;
            let entries = store.read(session_id).map_err(StorageError::InvalidData)?;
            snapshot.transcript = projection_window(entries, fallback_limit);
        }
        Ok(snapshot)
    }

    /// Reads the authoritative persisted tool-round count for a turn. The
    /// transcript projection is tail-bounded (and outbox rows drain into the
    /// JSONL conversation log), so the per-turn budget must resume from this
    /// counter rather than from the snapshot the commit response carries.
    pub fn session_turn_tool_round_count(&self, turn_id: TurnId) -> Result<u32, StorageError> {
        self.storage.tool_round_count_for_turn(turn_id)
    }
    /// Lists session sessions with bounded recent transcript cards.
    #[cfg(test)]
    pub fn list_sessions(&self) -> Result<Vec<SessionSnapshot>, StorageError> {
        let mut snapshots = self.storage.list_sessions()?;
        if self.conversation_store.is_some() {
            for snapshot in &mut snapshots {
                let is_local = self
                    .storage
                    .session_v2(snapshot.session_id)?
                    .is_some_and(|session| session.workspace_root == self.workspace_root.as_ref());
                if is_local
                    && let Some(page) =
                        self.conversation_page(snapshot.session_id, None, 500, true)?
                {
                    snapshot.transcript = page;
                }
            }
        }
        Ok(snapshots)
    }
    /// Lists session projections belonging to one exact workspace identity.
    #[cfg(test)]
    pub fn list_sessions_for_workspace(
        &self,
        workspace_root: &str,
    ) -> Result<Vec<SessionSnapshot>, StorageError> {
        let mut snapshots = self.storage.list_sessions_for_workspace(workspace_root)?;
        if workspace_root == self.workspace_root.as_ref() {
            for snapshot in &mut snapshots {
                if let Some(page) = self.conversation_page(snapshot.session_id, None, 500, true)? {
                    snapshot.transcript = page;
                }
            }
        }
        Ok(snapshots)
    }
    /// Searches the current workspace's local Session catalog.
    #[cfg(test)]
    pub fn search_sessions(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<latte_core::SessionSummary>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.storage
            .search_sessions(&self.workspace_root, query, limit)
    }
    /// Gives a Session a bounded, redacted user-visible title.
    pub fn rename_session_v2(
        &self,
        session_id: SessionId,
        title: &str,
    ) -> Result<latte_core::SessionSummary, StorageError> {
        self.require_local_session(session_id)?;
        self.storage.rename_session(session_id, title)?;
        self.storage
            .session_v2(session_id)?
            .ok_or(StorageError::SessionNotFound(session_id))
    }
    /// Forks committed conversation history into a new Ready Session. Runtime
    /// authority, Runs, Effects, permissions, and leases are never copied.
    pub fn fork_session_v2(
        &self,
        source_session_id: SessionId,
        fork_session_id: SessionId,
        title: Option<&str>,
        now_ms: u64,
    ) -> Result<SessionSnapshot, StorageError> {
        self.require_local_session(source_session_id)?;
        self.sync_session_conversation(source_session_id)?;
        let store = self.conversation_store.as_ref().ok_or_else(|| {
            StorageError::InvalidData("Session forking requires JSONL storage".into())
        })?;
        let history = store
            .read(source_session_id)
            .map_err(StorageError::InvalidData)?;
        self.storage.create_session_fork(
            source_session_id,
            fork_session_id,
            &history,
            title,
            now_ms,
        )?;
        self.sync_session_conversation(fork_session_id)?;
        self.session_snapshot_v2(fork_session_id, None, 500)
    }
    /// Imports one compatible workspace-local database into the global
    /// authority without modifying the source file. Repeated imports of the
    /// same content are no-ops.
    pub fn import_legacy_workspace_database(
        &self,
        path: impl AsRef<Path>,
        now_ms: u64,
    ) -> Result<bool, StorageError> {
        use sha2::{Digest, Sha256};
        use std::io::Read;

        let path = path.as_ref();
        if !path.is_file() {
            return Ok(false);
        }
        let canonical = std::fs::canonicalize(path)
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        let source_path = canonical
            .to_str()
            .ok_or_else(|| StorageError::InvalidData("legacy database path is not UTF-8".into()))?;
        let mut file = std::fs::File::open(&canonical)
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        let mut digest = Sha256::new();
        let mut buffer = vec![0_u8; 64 * 1024];
        loop {
            let read = file
                .read(&mut buffer)
                .map_err(|error| StorageError::InvalidData(error.to_string()))?;
            if read == 0 {
                break;
            }
            digest.update(&buffer[..read]);
        }
        let fingerprint = format!("sha256-{:x}", digest.finalize());
        let imported = self.storage.import_legacy_database(
            &canonical,
            source_path,
            &fingerprint,
            &self.workspace_root,
            now_ms,
        )?;
        if imported {
            for session in self
                .storage
                .list_session_summaries_for_workspace(&self.workspace_root, 500)?
            {
                self.sync_session_conversation(session.session_id)?;
            }
        }
        Ok(imported)
    }
    /// Lists bounded Session metadata for one exact workspace identity.
    #[cfg(test)]
    pub fn list_session_summaries_for_workspace(
        &self,
        workspace_root: &str,
        limit: usize,
    ) -> Result<Vec<latte_core::SessionSummary>, StorageError> {
        self.storage
            .list_session_summaries_for_workspace(workspace_root, limit)
    }
    /// Finds exact-title matches across the full workspace catalogue without
    /// inheriting the recent-session picker window.
    #[cfg(test)]
    pub fn find_sessions_by_exact_title_for_workspace(
        &self,
        workspace_root: &str,
        title: &str,
        limit: usize,
    ) -> Result<Vec<latte_core::SessionSummary>, StorageError> {
        self.storage
            .find_sessions_by_exact_title_for_workspace(workspace_root, title, limit)
    }

    /// Lists one page of session projections belonging to one exact workspace
    /// identity, ordered by `(updated_at_ms, rowid)` descending. `cursor` is
    /// the opaque `next_cursor` of the previous page.
    pub fn list_sessions_for_workspace_paged(
        &self,
        workspace_root: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<latte_core::Paged<SessionSnapshot>, StorageError> {
        let mut page =
            self.storage
                .list_sessions_for_workspace_paged(workspace_root, cursor, limit)?;
        if workspace_root == self.workspace_root.as_ref() {
            for snapshot in &mut page.items {
                if let Some(transcript) =
                    self.conversation_page(snapshot.session_id, None, 500, true)?
                {
                    snapshot.transcript = transcript;
                }
            }
        }
        Ok(page)
    }

    /// Searches the current workspace's local Session catalog one page at a
    /// time, in the same order as
    /// [`Self::list_sessions_for_workspace_paged`].
    pub fn search_sessions_paged(
        &self,
        query: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<latte_core::Paged<latte_core::SessionSummary>, StorageError> {
        self.storage
            .search_sessions_paged(&self.workspace_root, query, cursor, limit)
    }

    /// Finds sessions whose title exactly matches `title` one page at a time,
    /// in the same order as
    /// [`Self::list_sessions_for_workspace_paged`].
    pub fn find_sessions_by_exact_title_for_workspace_paged(
        &self,
        workspace_root: &str,
        title: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<latte_core::Paged<latte_core::SessionSummary>, StorageError> {
        self.storage
            .find_sessions_by_exact_title_for_workspace_paged(workspace_root, title, cursor, limit)
    }
    /// Reads exact Session metadata without applying a recent-list cap.
    pub fn session_v2(
        &self,
        session_id: SessionId,
    ) -> Result<Option<latte_core::SessionSummary>, StorageError> {
        self.storage.session_v2(session_id)
    }

    fn require_local_session(
        &self,
        session_id: SessionId,
    ) -> Result<latte_core::SessionSummary, StorageError> {
        let session = self
            .storage
            .session_v2(session_id)?
            .ok_or(StorageError::SessionNotFound(session_id))?;
        if session.workspace_root != self.workspace_root.as_ref() {
            return Err(StorageError::InvalidData(
                "Session management is confined to the current workspace".into(),
            ));
        }
        Ok(session)
    }
    /// The only public mutation path for a linked v2 child run.
    #[allow(clippy::needless_pass_by_value)]
    pub fn commit_session_turn_update(
        &self,
        request: SessionCommitRequest,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<SessionCommitResponse, StorageError> {
        self.commit_session_turn_update_inner(&request, lease, now_ms, None)
    }

    /// Cancellation-aware completion commit. Cancellation is checked before
    /// the zero-change guard and again before the durable write.
    #[allow(clippy::needless_pass_by_value)]
    pub fn commit_session_turn_update_cancellable(
        &self,
        request: SessionCommitRequest,
        lease: &Lease,
        now_ms: u64,
        cancellation: &CancellationToken,
    ) -> Result<SessionCommitResponse, StorageError> {
        self.commit_session_turn_update_inner(&request, lease, now_ms, Some(cancellation))
    }

    fn commit_session_turn_update_inner(
        &self,
        request: &SessionCommitRequest,
        lease: &Lease,
        now_ms: u64,
        cancellation: Option<&CancellationToken>,
    ) -> Result<SessionCommitResponse, StorageError> {
        let cancelled = || cancellation.is_some_and(CancellationToken::is_cancelled);
        if cancelled() {
            return Err(StorageError::InvalidData(
                "session commit cancelled before write".into(),
            ));
        }
        if self.requires_verification()
            && matches!(&request.update, CommitSessionTurnUpdate::Complete { .. })
        {
            // When verification is configured, `VerificationNotRequired`
            // completion is legal only when the linked child recorded zero
            // workspace mutations.
            let _operation = self.operation_permit_cancellable(cancellation)?;
            let changes = self.session_turn_changes_inner(request.turn_id, cancellation)?;
            if !changes.files_changed.is_empty() {
                return Err(StorageError::InvalidData(
                    "linked child changed the workspace; use verified completion".into(),
                ));
            }
            if changes.verification_required {
                return Err(StorageError::InvalidData(
                    "linked child has an uncertain pre-process baseline; use verified completion"
                        .into(),
                ));
            }
        }
        if cancelled() {
            return Err(StorageError::InvalidData(
                "session commit cancelled before write".into(),
            ));
        }
        let response = self
            .storage
            .commit_session_turn_update(request, lease, now_ms)?;
        self.finish_session_response(response)
    }

    fn targeted_session_verification_snapshot(
        &self,
        turn_id: TurnId,
        cancellation: Option<&CancellationToken>,
    ) -> Result<(String, Vec<String>), StorageError> {
        let (baseline_state, file_mutations, mutating_process_ran) =
            self.storage.session_turn_mutation_summary(turn_id)?;
        let mut changed = BTreeSet::new();
        for authority in &file_mutations {
            if let Some(raw_path) = authority.input.get("path").and_then(Value::as_str)
                && let Ok(display) = self.tools.display_path(raw_path)
            {
                changed.insert(display);
            }
        }
        let baseline_captured = matches!(
            baseline_state,
            storage::TurnBaselineState::Captured | storage::TurnBaselineState::LegacyContent
        );
        if mutating_process_ran || baseline_captured {
            let legacy_baseline = baseline_state == storage::TurnBaselineState::LegacyContent;
            let (digest, current_manifest, legacy_manifest) =
                self.stable_completion_snapshot(legacy_baseline, cancellation)?;
            if baseline_captured {
                let paths = if legacy_baseline {
                    let legacy_manifest = legacy_manifest.ok_or_else(|| {
                        StorageError::InvalidData("missing legacy completion manifest".into())
                    })?;
                    self.storage.session_changed_files_for_mode1(
                        turn_id,
                        &current_manifest,
                        &legacy_manifest,
                    )?
                } else {
                    self.storage
                        .session_changed_files(turn_id, &current_manifest)?
                };
                for path in paths {
                    changed.insert(path);
                }
            }
            return Ok((digest, changed.into_iter().collect()));
        }
        let paths: Vec<String> = changed.into_iter().collect();
        for _ in 0..3 {
            let mut first = std::collections::BTreeMap::new();
            for path in &paths {
                let entry = self
                    .tools
                    .single_file_manifest_digest(path)
                    .map_err(|error| StorageError::InvalidData(error.to_string()))?;
                first.insert(path.clone(), entry);
            }
            let first_digest = manifest_map_digest(&first)?;
            let mut second = std::collections::BTreeMap::new();
            for path in &paths {
                let entry = self
                    .tools
                    .single_file_manifest_digest(path)
                    .map_err(|error| StorageError::InvalidData(error.to_string()))?;
                second.insert(path.clone(), entry);
            }
            let second_digest = manifest_map_digest(&second)?;
            if first_digest == second_digest {
                return Ok((second_digest, paths));
            }
        }
        Err(StorageError::InvalidData(
            "workspace remained unstable across completion sampling".into(),
        ))
    }

    /// Returns the files changed by this linked v2 child. Pure read-only and
    /// file-tool turns resolve from engine-owned effect records; mutating
    /// process turns diff against the lazy pre-process baseline.
    pub fn session_turn_changed_files(&self, turn_id: TurnId) -> Result<Vec<String>, StorageError> {
        self.session_turn_changes(turn_id)
            .map(|changes| changes.files_changed)
    }

    pub fn session_turn_changes(
        &self,
        turn_id: TurnId,
    ) -> Result<SessionTurnChanges, StorageError> {
        self.session_turn_changes_inner(turn_id, None)
    }

    /// Cancellation-aware variant used by the async session finalizer.
    pub fn session_turn_changes_cancellable(
        &self,
        turn_id: TurnId,
        cancellation: &CancellationToken,
    ) -> Result<SessionTurnChanges, StorageError> {
        self.session_turn_changes_inner(turn_id, Some(cancellation))
    }

    fn session_turn_changes_inner(
        &self,
        turn_id: TurnId,
        cancellation: Option<&CancellationToken>,
    ) -> Result<SessionTurnChanges, StorageError> {
        const MAX_LAZY_POST_ENTRIES: usize = 16_384;
        let cancelled = || cancellation.is_some_and(CancellationToken::is_cancelled);
        if cancelled() {
            return Err(StorageError::InvalidData(
                "workspace change scan cancelled".into(),
            ));
        }
        let (baseline_state, file_mutations, mutating_process_ran) =
            self.storage.session_turn_mutation_summary(turn_id)?;
        let verification_required = baseline_requires_verification(
            self.requires_verification(),
            baseline_state,
            mutating_process_ran,
        );
        let mut changed = BTreeSet::new();
        for authority in &file_mutations {
            if let Some(raw_path) = authority.input.get("path").and_then(Value::as_str)
                && let Ok(display) = self.tools.display_path(raw_path)
            {
                changed.insert(display);
            }
        }
        let current = match baseline_state {
            storage::TurnBaselineState::Skipped => {
                if mutating_process_ran {
                    return Err(StorageError::InvalidData(
                        "incomplete turn baseline prevents computing process mutations".into(),
                    ));
                }
                return Ok(SessionTurnChanges {
                    files_changed: changed.into_iter().collect(),
                    verification_required,
                });
            }
            storage::TurnBaselineState::Uncaptured if !mutating_process_ran => {
                return Ok(SessionTurnChanges {
                    files_changed: changed.into_iter().collect(),
                    verification_required,
                });
            }
            storage::TurnBaselineState::LegacyContent => {
                let manifests = self
                    .tools
                    .workspace_manifest_exact_and_legacy_cancellable(
                        self.requires_verification(),
                        &cancelled,
                    )
                    .map_err(|error| StorageError::InvalidData(error.to_string()))?;
                if cancelled() {
                    return Err(StorageError::InvalidData(
                        "workspace change scan cancelled".into(),
                    ));
                }
                for path in self.storage.session_changed_files_for_mode1(
                    turn_id,
                    &manifests.exact,
                    &manifests.legacy,
                )? {
                    changed.insert(path);
                }
                return Ok(SessionTurnChanges {
                    files_changed: changed.into_iter().collect(),
                    verification_required,
                });
            }
            storage::TurnBaselineState::Captured | storage::TurnBaselineState::Uncaptured => {
                if self.requires_verification() {
                    self.tools
                        .workspace_manifest_cancellable(true, &cancelled)
                        .map_err(|error| StorageError::InvalidData(error.to_string()))?
                } else if let Some(manifest) = self
                    .tools
                    .workspace_manifest_bounded_cancellable(Some(MAX_LAZY_POST_ENTRIES), &cancelled)
                    .map_err(|error| StorageError::InvalidData(error.to_string()))?
                {
                    manifest
                } else {
                    self.tools
                        .workspace_manifest_lenient_cancellable(&cancelled)
                        .map_err(|error| StorageError::InvalidData(error.to_string()))?
                }
            }
        };
        if cancelled() {
            return Err(StorageError::InvalidData(
                "workspace change scan cancelled".into(),
            ));
        }
        for path in self.storage.session_changed_files(turn_id, &current)? {
            changed.insert(path);
        }
        Ok(SessionTurnChanges {
            files_changed: changed.into_iter().collect(),
            verification_required,
        })
    }

    async fn ensure_process_baseline(
        &self,
        turn_id: TurnId,
        cancellation: &CancellationToken,
    ) -> Result<(), SessionEffectExecutionError> {
        let before_spawn =
            |message: String| SessionEffectExecutionError::CertifiedBeforeSpawn(message);
        let captured = self
            .storage
            .is_turn_baseline_captured(turn_id)
            .map_err(|error| {
                before_spawn(format!(
                    "workspace baseline state could not be read before process spawn: {error}"
                ))
            })?;
        if captured {
            return Ok(());
        }
        if cancellation.is_cancelled() {
            return Err(before_spawn(
                "process cancelled before workspace baseline capture".into(),
            ));
        }

        let engine = self.clone();
        let scan_cancellation = cancellation.clone();
        let manifest = tokio::task::spawn_blocking(move || {
            engine
                .tools
                .workspace_manifest_cancellable(engine.requires_verification(), &|| {
                    scan_cancellation.is_cancelled()
                })
        })
        .await
        .map_err(|error| {
            before_spawn(format!(
                "workspace baseline worker terminated before process spawn: {error}"
            ))
        })?;

        let manifest = match manifest {
            Ok(manifest) => manifest,
            Err(error) => return Err(certified_baseline_scan_error(&error)),
        };
        if cancellation.is_cancelled() {
            return Err(before_spawn(
                "process cancelled after workspace baseline capture".into(),
            ));
        }
        self.storage
            .store_lazy_turn_baseline(turn_id, &manifest)
            .map_err(|error| {
                before_spawn(format!(
                    "workspace baseline could not be persisted before process spawn: {error}"
                ))
            })
    }

    /// Persists the actual configured verification result under the linked
    /// child's current fenced revision/effect epoch.  This is deliberately
    /// separate from transcript output: a provider cannot fabricate it.
    pub fn record_session_verification(
        &self,
        turn_id: TurnId,
        expected_revision: u64,
        effect_id: &latte_core::EffectId,
        output: &ProcessOutput,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<(), StorageError> {
        self.record_session_verification_inner(
            turn_id,
            expected_revision,
            effect_id,
            output,
            lease,
            now_ms,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_session_verification_cancellable(
        &self,
        turn_id: TurnId,
        expected_revision: u64,
        effect_id: &latte_core::EffectId,
        output: &ProcessOutput,
        lease: &Lease,
        now_ms: u64,
        cancellation: &CancellationToken,
    ) -> Result<(), StorageError> {
        self.record_session_verification_inner(
            turn_id,
            expected_revision,
            effect_id,
            output,
            lease,
            now_ms,
            Some(cancellation),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_session_verification_inner(
        &self,
        turn_id: TurnId,
        expected_revision: u64,
        effect_id: &latte_core::EffectId,
        output: &ProcessOutput,
        lease: &Lease,
        now_ms: u64,
        cancellation: Option<&CancellationToken>,
    ) -> Result<(), StorageError> {
        let (workspace_manifest_digest, _) =
            self.targeted_session_verification_snapshot(turn_id, cancellation)?;
        let effect_epoch = self.storage.effect_epoch(turn_id)?;
        let summary = serde_json::to_string(output)
            .map(|value| latte_core::redact_session_text(&value))
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        let metadata = serde_json::to_string(&storage::VerificationRecord {
            revision: expected_revision,
            effect_epoch,
            effect_id: effect_id.as_str().to_owned(),
            passed: output.command_succeeded(),
            workspace_manifest_digest,
            summary,
        })
        .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        self.storage.record_verification_evidence(
            turn_id,
            expected_revision,
            lease,
            &VerificationEvidence {
                id: effect_id.as_str(),
                metadata_json: &metadata,
                blob_ref: None,
            },
            now_ms,
        )
    }

    /// Atomically transitions a linked v2 child to completed only when its
    /// current engine-recorded verification evidence matches a stable current
    /// workspace manifest.
    pub fn complete_session_verified(
        &self,
        snapshot: &SessionSnapshot,
        summary: String,
        verification_effect_id: latte_core::EffectId,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<SessionSnapshot, StorageError> {
        self.complete_session_verified_inner(
            snapshot,
            summary,
            verification_effect_id,
            lease,
            now_ms,
            None,
        )
    }

    pub fn complete_session_verified_cancellable(
        &self,
        snapshot: &SessionSnapshot,
        summary: String,
        verification_effect_id: latte_core::EffectId,
        lease: &Lease,
        now_ms: u64,
        cancellation: &CancellationToken,
    ) -> Result<SessionSnapshot, StorageError> {
        self.complete_session_verified_inner(
            snapshot,
            summary,
            verification_effect_id,
            lease,
            now_ms,
            Some(cancellation),
        )
    }

    fn complete_session_verified_inner(
        &self,
        snapshot: &SessionSnapshot,
        summary: String,
        verification_effect_id: latte_core::EffectId,
        lease: &Lease,
        now_ms: u64,
        cancellation: Option<&CancellationToken>,
    ) -> Result<SessionSnapshot, StorageError> {
        let _operation = self.operation_permit_cancellable(cancellation)?;
        let turn_id = snapshot
            .active_turn_id
            .ok_or(StorageError::SessionActiveTurnMismatch)?;
        let expected_turn_revision = turn_revision(snapshot, verification_effect_id.as_str())
            .ok_or_else(|| StorageError::InvalidData("linked child is missing".into()))?;
        let (verified_manifest_digest, files_changed) =
            self.targeted_session_verification_snapshot(turn_id, cancellation)?;
        self.commit_session_turn_update_inner(
            &SessionCommitRequest {
                session_id: snapshot.session_id,
                turn_id,
                expected_session_revision: snapshot.session_revision,
                expected_turn_revision,
                command_id: latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()),
                request_id: None,
                effect_id: Some(verification_effect_id.clone()),
                update: CommitSessionTurnUpdate::CompleteVerified {
                    source_key: format!("{turn_id}:complete-verified"),
                    summary,
                    verification_effect_id,
                    verified_manifest_digest,
                    files_changed,
                },
            },
            lease,
            now_ms,
            cancellation,
        )
        .map(|response| response.snapshot)
    }

    /// Validates policy and effect preconditions, then durably records a
    /// prepared v2 descriptor.  It never executes the descriptor.
    #[allow(clippy::too_many_lines)]
    pub fn prepare_session_effect(
        &self,
        mut request: SessionEffectRequest,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<SessionEffectPrepared, StorageError> {
        validate_session_effect_authority(&request.authority)?;
        let snapshot_scope = format!("session:{}", request.session_id);
        request.authority = self
            .tools
            .resolve_session_mutation_authority(&snapshot_scope, request.authority)
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        let (base_policy, allow_digest) = self.session_effect_policy_and_digest(
            request.session_id,
            &request.authority,
            request.expected_turn_revision,
            lease,
        )?;
        let view = EffectView::from_authority(&request.authority);
        let descriptor_json = serde_json::to_string(&view)
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        let canonical_descriptor_json = serde_json::to_string(&request.authority)
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        let description = session_effect_permission_summary(&request.authority);
        let allow_stage_marker_json = session_effect_stage_marker(
            "prepared",
            &view.effect_id,
            &view.tool_call_id,
            &view.name,
            &allow_digest,
        );
        let allow_request = SessionCommitRequest {
            session_id: request.session_id,
            turn_id: request.turn_id,
            expected_session_revision: request.expected_session_revision,
            expected_turn_revision: request.expected_turn_revision,
            command_id: request.command_id,
            request_id: None,
            effect_id: Some(view.effect_id.clone()),
            update: CommitSessionTurnUpdate::PrepareEffect {
                source_key: request.source_key.clone(),
                effect_id: view.effect_id.clone(),
                operation_digest: allow_digest.clone(),
                descriptor_json: descriptor_json.clone(),
                canonical_descriptor_json: canonical_descriptor_json.clone(),
                policy: SessionEffectPolicy::Allow,
                description: description.clone(),
                effect_stage_marker_json: allow_stage_marker_json,
            },
        };
        let mut ask_digest_opt = None;
        let ask_request = if base_policy == SessionEffectPolicy::Ask {
            let post_approval_revision = request
                .expected_turn_revision
                .checked_add(2)
                .ok_or_else(|| StorageError::InvalidData("run revision overflow".into()))?;
            let (_same_policy, rebound_digest) = self.session_effect_policy_and_digest(
                request.session_id,
                &request.authority,
                post_approval_revision,
                lease,
            )?;
            let ask_stage_marker_json = session_effect_stage_marker(
                "prepared",
                &view.effect_id,
                &view.tool_call_id,
                &view.name,
                &rebound_digest,
            );
            ask_digest_opt = Some(rebound_digest.clone());
            Some(SessionCommitRequest {
                session_id: request.session_id,
                turn_id: request.turn_id,
                expected_session_revision: request.expected_session_revision,
                expected_turn_revision: request.expected_turn_revision,
                command_id: request.command_id,
                request_id: None,
                effect_id: Some(view.effect_id.clone()),
                update: CommitSessionTurnUpdate::PrepareEffect {
                    source_key: request.source_key,
                    effect_id: view.effect_id,
                    operation_digest: rebound_digest,
                    descriptor_json,
                    canonical_descriptor_json,
                    policy: SessionEffectPolicy::Ask,
                    description,
                    effect_stage_marker_json: ask_stage_marker_json,
                },
            })
        } else {
            None
        };
        let (raw_response, policy) = self.storage.commit_session_turn_update_with_ask_fallback(
            &allow_request,
            ask_request.as_ref(),
            &request.authority.name,
            lease,
            now_ms,
        )?;
        let response = self.finish_session_response(raw_response)?;
        let operation_digest = match policy {
            SessionEffectPolicy::Allow => allow_digest,
            SessionEffectPolicy::Ask => ask_digest_opt
                .ok_or_else(|| StorageError::InvalidData("missing ask operation digest".into()))?,
        };
        Ok(SessionEffectPrepared {
            snapshot: response.snapshot,
            policy,
            operation_digest,
        })
    }

    /// Prepares a model-requested tool call, or durably records a failed
    /// `ToolResult` card when pre-execution validation rejects the call
    /// (e.g. missing path, path escape, `deny_globs`, unread modification target,
    /// schema error, or disabled tool) so the agent loop can self-correct.
    pub fn prepare_or_reject_session_effect(
        &self,
        mut request: SessionEffectRequest,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<SessionEffectPrepareOutcome, StorageError> {
        validate_session_effect_authority(&request.authority)?;
        let snapshot_scope = format!("session:{}", request.session_id);
        let precheck = match self
            .tools
            .resolve_session_mutation_authority(&snapshot_scope, request.authority.clone())
        {
            Ok(resolved) => {
                request.authority = resolved;
                self.session_effect_policy_and_digest(
                    request.session_id,
                    &request.authority,
                    request.expected_turn_revision,
                    lease,
                )
            }
            Err(error) => Err(StorageError::InvalidData(error.to_string())),
        };
        match precheck {
            Ok(_) => self
                .prepare_session_effect(request, lease, now_ms)
                .map(SessionEffectPrepareOutcome::Prepared),
            Err(StorageError::InvalidData(reason)) => {
                let redacted_reason = latte_core::redact_session_text(&reason);
                let error_json = serde_json::json!({ "error": redacted_reason }).to_string();
                let view = EffectView::from_authority(&request.authority);
                let response = self.commit_session_turn_update(
                    SessionCommitRequest {
                        session_id: request.session_id,
                        turn_id: request.turn_id,
                        expected_session_revision: request.expected_session_revision,
                        expected_turn_revision: request.expected_turn_revision,
                        command_id: request.command_id,
                        request_id: None,
                        effect_id: None,
                        update: CommitSessionTurnUpdate::AppendTranscript {
                            source_key: format!("{}:rejected", request.source_key),
                            kind: TranscriptKind::ToolResult,
                            text: error_json.clone(),
                            payload: Some(serde_json::json!({
                                "provider_content": error_json,
                                "tool_call_id": view.tool_call_id,
                                "name": view.name,
                                "effect_id": view.effect_id.to_string(),
                                "error": redacted_reason,
                            })),
                        },
                    },
                    lease,
                    now_ms,
                )?;
                Ok(SessionEffectPrepareOutcome::Rejected {
                    snapshot: response.snapshot,
                    error_json,
                })
            }
            Err(error) => Err(error),
        }
    }

    /// Resolves a prepared v2 Ask effect. When permission is allowed after a
    /// waiting Session has released its old coordinator lease, the operation
    /// digest and single-use capability are rebound atomically to the current
    /// fencing epoch before the effect may start.
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_session_effect_permission(
        &self,
        session_id: SessionId,
        turn_id: TurnId,
        expected_session_revision: u64,
        expected_turn_revision: u64,
        request_id: String,
        source_key: String,
        allow: bool,
        command_id: latte_core::SessionCommandId,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<SessionSnapshot, StorageError> {
        let effect_id =
            latte_core::EffectId::new(request_id.clone()).map_err(StorageError::InvalidData)?;
        let rebound_operation_digest = if allow {
            let authority = self
                .storage
                .session_effect_canonical_descriptor(&request_id, turn_id)?;
            validate_session_effect_authority(&authority)?;
            if authority.effect_id != effect_id {
                return Err(StorageError::InvalidData(
                    "canonical session effect identifier mismatch".into(),
                ));
            }
            let post_approval_revision = expected_turn_revision
                .checked_add(1)
                .ok_or_else(|| StorageError::InvalidData("run revision overflow".into()))?;
            Some(
                self.session_effect_policy_and_digest(
                    session_id,
                    &authority,
                    post_approval_revision,
                    lease,
                )?
                .1,
            )
        } else {
            None
        };
        self.commit_session_turn_update(
            SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision,
                expected_turn_revision,
                command_id,
                request_id: Some(request_id.clone()),
                effect_id: Some(effect_id),
                update: CommitSessionTurnUpdate::ResolvePermission {
                    source_key,
                    request_id,
                    allow,
                    rebound_operation_digest,
                },
            },
            lease,
            now_ms,
        )
        .map(|response| response.snapshot)
    }
    /// Atomically consumes a durable ask approval (or the durable allow
    /// marker) and records Started before returning executable authority.
    pub fn start_session_effect(
        &self,
        request: SessionEffectStartRequest,
        operation_digest: String,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<SessionEffectStarted, StorageError> {
        let authority = self
            .storage
            .session_effect_canonical_descriptor(request.effect_id.as_str(), request.turn_id)?;
        validate_session_effect_authority(&authority)?;
        if authority.effect_id != request.effect_id {
            return Err(StorageError::InvalidData(
                "canonical session effect identifier mismatch".into(),
            ));
        }
        let (_policy, exact_digest) = self.session_effect_policy_and_digest(
            request.session_id,
            &authority,
            request.expected_turn_revision,
            lease,
        )?;
        if exact_digest != operation_digest {
            return Err(StorageError::InvalidData(
                "canonical session effect digest mismatch".into(),
            ));
        }
        let effect_stage_marker_json = session_effect_stage_marker(
            "started",
            &authority.effect_id,
            &authority.tool_call_id,
            &authority.name,
            &operation_digest,
        );
        let response = self.commit_session_turn_update(
            SessionCommitRequest {
                session_id: request.session_id,
                turn_id: request.turn_id,
                expected_session_revision: request.expected_session_revision,
                expected_turn_revision: request.expected_turn_revision,
                command_id: request.command_id,
                request_id: Some(request.effect_id.to_string()),
                effect_id: Some(request.effect_id.clone()),
                update: CommitSessionTurnUpdate::StartEffect {
                    source_key: request.source_key,
                    effect_id: request.effect_id,
                    operation_digest: operation_digest.clone(),
                    effect_stage_marker_json,
                },
            },
            lease,
            now_ms,
        )?;
        Ok(SessionEffectStarted {
            snapshot: response.snapshot,
            view: EffectView::from_authority(&authority),
            operation_digest,
            authority,
        })
    }
    /// Runs a descriptor only after a successful Started transaction.  The
    /// effect ledger is intentionally not finalized here; observation is a
    /// separate fenced commit so a crash in between remains Unknown-safe.
    pub async fn execute_started_session_effect(
        &self,
        started: &SessionEffectStarted,
        lease: &Lease,
        cancellation: &CancellationToken,
    ) -> Result<SessionEffectObservedValue, SessionEffectExecutionError> {
        Self::ensure_session_lease(started.snapshot.session_id, lease)
            .map_err(|error| SessionEffectExecutionError::Uncertain(error.to_string()))?;
        let authority = &started.authority;
        let (_policy, digest) = self
            .session_effect_policy_and_digest(
                started.snapshot.session_id,
                authority,
                turn_revision(&started.snapshot, authority.effect_id.as_str()).ok_or_else(
                    || SessionEffectExecutionError::Uncertain("started run is missing".into()),
                )?,
                lease,
            )
            .map_err(|error| SessionEffectExecutionError::Uncertain(error.to_string()))?;
        if digest != started.operation_digest {
            return Err(SessionEffectExecutionError::Uncertain(
                "prepared descriptor no longer has the exact operation digest".into(),
            ));
        }
        if authority.name == "process" {
            if !authority.effect_id.is_verification()
                && !process::is_readonly_process_input(&authority.input)
            {
                let turn_id = started.snapshot.active_turn_id.ok_or_else(|| {
                    SessionEffectExecutionError::Uncertain("started run is missing".into())
                })?;
                self.ensure_process_baseline(turn_id, cancellation).await?;
            }
            self.execute_started_session_process(
                authority,
                turn_revision(&started.snapshot, authority.effect_id.as_str()).ok_or_else(
                    || SessionEffectExecutionError::Uncertain("started run is missing".into()),
                )?,
                lease,
                cancellation,
            )
            .await
        } else {
            let revision = turn_revision(&started.snapshot, authority.effect_id.as_str())
                .ok_or_else(|| {
                    SessionEffectExecutionError::Uncertain("started run is missing".into())
                })?;
            let session_id = started.snapshot.session_id;
            let engine = self.clone();
            let authority = authority.clone();
            let operation_digest = started.operation_digest.clone();
            let lease = lease.clone();
            let cancellation = cancellation.clone();
            tokio::task::spawn_blocking(move || {
                engine.execute_started_session_tool(
                    session_id,
                    &authority,
                    revision,
                    &operation_digest,
                    &lease,
                    &cancellation,
                )
            })
            .await
            .map_err(|error| {
                SessionEffectExecutionError::Uncertain(format!(
                    "started tool worker terminated before observation: {error}"
                ))
            })?
        }
    }

    /// Runs a non-process descriptor away from the async lease heartbeat.  A
    /// filesystem stall must not block the coordinator reactor and silently
    /// let a Started effect outlive its authority window.
    fn execute_started_session_tool(
        &self,
        session_id: SessionId,
        authority: &EffectAuthority,
        revision: u64,
        operation_digest: &str,
        lease: &Lease,
        cancellation: &CancellationToken,
    ) -> Result<SessionEffectObservedValue, SessionEffectExecutionError> {
        if cancellation.is_cancelled() {
            return Err(SessionEffectExecutionError::Certified(
                "tool cancelled after Started".into(),
            ));
        }
        let invocation = ToolInvocation {
            name: &authority.name,
            input: &authority.input,
            turn_revision: revision,
            effect_id: authority.effect_id.as_str(),
            attempt: authority.attempt,
            precondition: authority.input.get("precondition").and_then(Value::as_str),
            timeout_ms: 30_000,
            output_cap: 64 * 1024,
            approval_digest: None,
            lease_owner: lease.owner(),
            lease_token: lease.fencing_token(),
        };
        let snapshot_scope = format!("session:{session_id}");
        let (prepared, decision, exact) = self
            .tools
            .prepare_for_engine_scoped(&invocation, &snapshot_scope)
            .map_err(|error| {
                if tools::is_readonly_tool_name(&authority.name) {
                    SessionEffectExecutionError::Certified(error.to_string())
                } else {
                    SessionEffectExecutionError::Uncertain(format!(
                        "effect precondition changed: {error}"
                    ))
                }
            })?;
        if exact != operation_digest || decision == policy::PolicyDecision::Deny {
            return Err(SessionEffectExecutionError::Uncertain(
                "effect authorization changed before execution".into(),
            ));
        }
        let _operation = self.operation_permit();
        match self.tools.execute_prepared(prepared) {
            Ok(output) => Ok(SessionEffectObservedValue {
                result: serde_json::to_string(&output.value).unwrap_or_else(|_| "null".into()),
                payload: Some(latte_core::redact_session_value(serde_json::json!({
                    "tool_call_id": authority.tool_call_id,
                    "name": authority.name,
                    "output": output.value,
                    "truncated": output.truncated,
                }))),
                success: true,
            }),
            Err(
                error @ (ToolError::Io(_) | ToolError::Path(_) | ToolError::WorkspaceUnsafe(_)),
            ) if !tools::is_readonly_tool_name(&authority.name) => {
                Err(SessionEffectExecutionError::Uncertain(error.to_string()))
            }
            Err(error) => Ok(SessionEffectObservedValue {
                result: serde_json::json!({"error":error.to_string()}).to_string(),
                payload: Some(serde_json::json!({
                    "tool_call_id":authority.tool_call_id,
                    "name":authority.name,
                    "error":error.to_string(),
                })),
                success: false,
            }),
        }
    }
    /// Durably observes an already started effect and returns the next
    /// authoritative session snapshot.
    pub fn observe_session_effect(
        &self,
        started: &SessionEffectStarted,
        source_key: String,
        command_id: latte_core::SessionCommandId,
        value: SessionEffectObservedValue,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<SessionEffectObserved, StorageError> {
        let revision = turn_revision(&started.snapshot, started.authority.effect_id.as_str())
            .ok_or_else(|| StorageError::InvalidData("started run is missing".into()))?;
        let mut payload_map = value
            .payload
            .and_then(|payload| match payload {
                Value::Object(map) => Some(map),
                _ => None,
            })
            .unwrap_or_default();
        payload_map
            .entry("provider_content".to_owned())
            .or_insert_with(|| Value::String(value.result.clone()));
        payload_map
            .entry("tool_call_id".to_owned())
            .or_insert_with(|| Value::String(started.view.tool_call_id.clone()));
        payload_map
            .entry("name".to_owned())
            .or_insert_with(|| Value::String(started.view.name.clone()));
        payload_map.insert(
            "effect_id".to_owned(),
            Value::String(started.view.effect_id.to_string()),
        );
        if !value.success && !payload_map.contains_key("error") {
            payload_map.insert("error".to_owned(), Value::String(value.result.clone()));
        }
        let normalized_payload = Some(Value::Object(payload_map));
        let response = self.commit_session_turn_update(
            SessionCommitRequest {
                session_id: started.snapshot.session_id,
                turn_id: started
                    .snapshot
                    .active_turn_id
                    .ok_or(StorageError::SessionActiveTurnMismatch)?,
                expected_session_revision: started.snapshot.session_revision,
                expected_turn_revision: revision,
                command_id,
                request_id: Some(started.authority.effect_id.to_string()),
                effect_id: Some(started.authority.effect_id.clone()),
                update: CommitSessionTurnUpdate::ObserveEffect {
                    source_key,
                    effect_id: started.authority.effect_id.clone(),
                    operation_digest: started.operation_digest.clone(),
                    success: value.success,
                    result: value.result.clone(),
                    payload: normalized_payload,
                    effect_stage_marker_json: session_effect_stage_marker(
                        if value.success {
                            "observed_success"
                        } else {
                            "observed_failed"
                        },
                        &started.authority.effect_id,
                        &started.authority.tool_call_id,
                        &started.authority.name,
                        &started.operation_digest,
                    ),
                },
            },
            lease,
            now_ms,
        )?;
        Ok(SessionEffectObserved {
            snapshot: response.snapshot,
            result: value.result,
            success: value.success,
        })
    }
    /// Maps an uncertain post-Started boundary to Unknown and removes the
    /// active child through the v2 transaction path.
    pub fn mark_session_effect_unknown(
        &self,
        started: &SessionEffectStarted,
        source_key: String,
        command_id: latte_core::SessionCommandId,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<SessionSnapshot, StorageError> {
        let revision = turn_revision(&started.snapshot, started.authority.effect_id.as_str())
            .ok_or_else(|| StorageError::InvalidData("started run is missing".into()))?;
        self.commit_session_turn_update(
            SessionCommitRequest {
                session_id: started.snapshot.session_id,
                turn_id: started
                    .snapshot
                    .active_turn_id
                    .ok_or(StorageError::SessionActiveTurnMismatch)?,
                expected_session_revision: started.snapshot.session_revision,
                expected_turn_revision: revision,
                command_id,
                request_id: Some(started.authority.effect_id.to_string()),
                effect_id: Some(started.authority.effect_id.clone()),
                update: CommitSessionTurnUpdate::UnknownEffect {
                    source_key,
                    effect_id: started.authority.effect_id.clone(),
                    operation_digest: started.operation_digest.clone(),
                    effect_stage_marker_json: session_effect_stage_marker(
                        "unknown",
                        &started.authority.effect_id,
                        &started.authority.tool_call_id,
                        &started.authority.name,
                        &started.operation_digest,
                    ),
                },
            },
            lease,
            now_ms,
        )
        .map(|response| response.snapshot)
    }
    /// Explicitly acknowledges an unknown v2 effect and terminalizes the
    /// linked child without reaching a legacy reconciliation entrypoint.
    #[allow(clippy::too_many_arguments)]
    pub fn reconcile_session_effect_unknown(
        &self,
        session_id: SessionId,
        turn_id: TurnId,
        expected_session_revision: u64,
        expected_turn_revision: u64,
        effect_id: latte_core::EffectId,
        source_key: String,
        command_id: latte_core::SessionCommandId,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<SessionSnapshot, StorageError> {
        self.commit_session_turn_update(
            SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision,
                expected_turn_revision,
                command_id,
                request_id: Some(effect_id.to_string()),
                effect_id: Some(effect_id.clone()),
                update: CommitSessionTurnUpdate::ReconcileUnknownEffect {
                    source_key,
                    effect_id,
                    effect_stage_marker_json: serde_json::json!({
                        "session_effect": "reconciled_unknown"
                    })
                    .to_string(),
                },
            },
            lease,
            now_ms,
        )
        .map(|response| response.snapshot)
    }
    /// Conservatively recovers a linked v2 child after its lease renewal has
    /// failed.  The storage transaction updates the legacy run/effects and
    /// the v2 session projection together; only the committed final session
    /// event is broadcast to connected clients.
    pub fn recover_session_after_lease_loss(
        &self,
        session_id: SessionId,
        turn_id: TurnId,
        stale: &Lease,
        expected_turn_revision: u64,
        now_ms: u64,
    ) -> Result<SessionLeaseLossRecovery, StorageError> {
        Self::ensure_session_lease(session_id, stale)?;
        let result = self.storage.recover_session_after_lease_loss(
            session_id,
            turn_id,
            stale,
            expected_turn_revision,
            now_ms,
        )?;
        if let SessionLeaseLossRecovery::Recovered(response) = &result {
            self.sync_session_conversation(response.snapshot.session_id)?;
            let _ = self
                .session_events
                .send(response.session_event.envelope.clone());
        }
        Ok(result)
    }
    fn session_effect_policy_and_digest(
        &self,
        session_id: SessionId,
        authority: &EffectAuthority,
        turn_revision: u64,
        lease: &Lease,
    ) -> Result<(SessionEffectPolicy, String), StorageError> {
        if authority.name == "process" {
            if !self.process_supervision_supported {
                return Err(StorageError::InvalidData(
                    "process supervision is unsupported on this platform".into(),
                ));
            }
            let spec = process::SessionProcessSpec::from_input(&authority.input)
                .map_err(|error| StorageError::InvalidData(error.to_string()))?;
            self.tools
                .resolve_cwd(&spec.cwd)
                .map_err(|error| StorageError::InvalidData(error.to_string()))?;
            let invocation = spec.invocation(turn_revision, authority, lease);
            let decision = process::classify(&invocation);
            let policy = match decision {
                ProcessDecision::Allow => SessionEffectPolicy::Allow,
                ProcessDecision::Ask => SessionEffectPolicy::Ask,
                ProcessDecision::Deny => {
                    return Err(StorageError::InvalidData(
                        "process policy denied operation".into(),
                    ));
                }
            };
            return Ok((policy, process::digest(&invocation)));
        }
        let invocation = ToolInvocation {
            name: &authority.name,
            input: &authority.input,
            turn_revision,
            effect_id: authority.effect_id.as_str(),
            attempt: authority.attempt,
            precondition: authority.input.get("precondition").and_then(Value::as_str),
            timeout_ms: 30_000,
            output_cap: 64 * 1024,
            approval_digest: None,
            lease_owner: lease.owner(),
            lease_token: lease.fencing_token(),
        };
        let snapshot_scope = format!("session:{session_id}");
        let (_prepared, decision, digest) = self
            .tools
            .prepare_for_engine_scoped(&invocation, &snapshot_scope)
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        let policy = match decision {
            policy::PolicyDecision::Allow => SessionEffectPolicy::Allow,
            policy::PolicyDecision::Ask => SessionEffectPolicy::Ask,
            policy::PolicyDecision::Deny => {
                return Err(StorageError::InvalidData(
                    "tool policy denied operation".into(),
                ));
            }
        };
        Ok((policy, digest))
    }
    /// Persists a new queued run.
    #[cfg(test)]
    pub fn create_turn(&self, turn_id: TurnId, now_ms: u64) -> Result<TurnState, StorageError> {
        let state = TurnState::queued(turn_id);
        let baseline = self
            .workspace_manifest()
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        self.storage
            .create_run_with_baseline(&state, now_ms, Some(&baseline))?;
        Ok(state)
    }
    /// Reads one durable run projection.
    pub fn show(&self, turn_id: TurnId) -> Result<TurnState, StorageError> {
        self.storage.load_turn(turn_id)
    }
    /// Lists durable run projections.
    #[cfg(test)]
    pub fn list(&self) -> Result<Vec<TurnState>, StorageError> {
        self.storage.list_runs()
    }
    /// Applies one core-validated transition and emits its canonical event atomically.
    #[cfg(test)]
    pub fn apply_transition(
        &self,
        turn_id: TurnId,
        expected_revision: u64,
        transition: latte_core::Transition,
        now_ms: u64,
        lease: &Lease,
    ) -> Result<TurnState, StorageError> {
        self.reject_linked_turn(turn_id)?;
        if matches!(transition, Transition::Complete { .. }) {
            return Err(StorageError::InvalidData(
                "Complete is engine-owned; use complete_verified_turn".into(),
            ));
        }
        let (next, stored) =
            self.storage
                .apply_transition(turn_id, expected_revision, transition, now_ms, lease)?;
        let _ = self.events.send(stored.envelope);
        Ok(next)
    }
    /// Completes only from engine-recorded passing verification at this exact revision.
    #[cfg(test)]
    pub fn complete_verified_turn(
        &self,
        turn_id: TurnId,
        expected_revision: u64,
        lease: &Lease,
        summary: String,
        now_ms: u64,
    ) -> Result<TurnState, StorageError> {
        let _operation = self.operation_permit();
        self.reject_linked_turn(turn_id)?;
        let (manifest_digest, current_manifest, _) =
            self.stable_completion_snapshot(false, None)?;
        let (next, stored) = self.storage.complete_verified(
            turn_id,
            expected_revision,
            lease,
            summary,
            &current_manifest,
            &manifest_digest,
            now_ms,
        )?;
        let _ = self.events.send(stored.envelope);
        Ok(next)
    }
    /// Atomically cancels a run that is blocked on input or permission.
    #[cfg(test)]
    pub fn cancel_waiting_turn(
        &self,
        turn_id: TurnId,
        expected_revision: u64,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<TurnState, StorageError> {
        self.reject_linked_turn(turn_id)?;
        let (state, event) =
            self.storage
                .cancel_waiting(turn_id, expected_revision, lease, now_ms, false)?;
        if let Some(event) = event {
            let _ = self.events.send(event.envelope);
        }
        Ok(state)
    }
    /// Atomically denies a waiting permission without constructing a provider.
    #[cfg(test)]
    pub fn deny_waiting_permission(
        &self,
        turn_id: TurnId,
        expected_revision: u64,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<TurnState, StorageError> {
        self.reject_linked_turn(turn_id)?;
        let (state, event) =
            self.storage
                .cancel_waiting(turn_id, expected_revision, lease, now_ms, true)?;
        if let Some(event) = event {
            let _ = self.events.send(event.envelope);
        }
        Ok(state)
    }
    /// Acquires or renews one owner-scoped runtime lease.
    #[cfg(test)]
    pub fn acquire_lease(
        &self,
        owner: &str,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<Lease, StorageError> {
        self.storage.acquire_lease(owner, now_ms, ttl_ms)
    }
    /// Acquires the legacy runtime scope and binds it to one exact unlinked run.
    #[cfg(test)]
    pub fn acquire_turn_lease(
        &self,
        turn_id: TurnId,
        owner: &str,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<Lease, StorageError> {
        self.storage
            .acquire_turn_lease(turn_id, owner, now_ms, ttl_ms)
    }
    /// Acquires the runtime lease isolated to one durable Session.
    pub fn acquire_session_lease(
        &self,
        session_id: SessionId,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<Lease, StorageError> {
        self.storage
            .acquire_session_lease(session_id, now_ms, ttl_ms)
    }
    /// Renews a currently valid lease.
    pub fn renew_lease(
        &self,
        lease: &Lease,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<Lease, StorageError> {
        self.storage.renew_lease(lease, now_ms, ttl_ms)
    }
    /// Releases a lease if its fencing token still matches.
    pub fn release_lease(&self, lease: &Lease) -> Result<(), StorageError> {
        if let Some(response) = self.storage.release_lease(lease)? {
            self.finish_session_response(response)?;
        }
        Ok(())
    }
    /// Reads the durable effect reconciliation status.
    pub fn effect_status(&self, effect_id: &str) -> Result<EffectStatus, StorageError> {
        self.storage.effect_status(effect_id)
    }
    /// Reads the private durable digest for a v2 prepared effect.  The value
    /// is returned only to the engine-owned session coordinator so transcript
    /// redaction never becomes an approval transport.
    pub fn session_effect_digest(&self, effect_id: &str) -> Result<String, StorageError> {
        self.storage.session_effect_digest(effect_id)
    }
    /// Lists every unknown effect for a run, including allow-path effects without approval rows.
    #[cfg(test)]
    pub fn unknown_effects_for_turn(&self, turn_id: TurnId) -> Result<Vec<String>, StorageError> {
        self.reject_linked_turn(turn_id)?;
        self.storage.unknown_effects_for_turn(turn_id)
    }
    /// Fences a stale owner and durably interrupts its run after heartbeat loss.
    #[cfg(test)]
    pub fn interrupt_after_lease_loss(
        &self,
        turn_id: TurnId,
        stale: &Lease,
        expected_revision: u64,
        now_ms: u64,
    ) -> Result<LeaseLossRecovery, StorageError> {
        self.reject_linked_turn(turn_id)?;
        self.storage
            .interrupt_after_lease_loss(turn_id, stale, expected_revision, now_ms)
    }
    /// Atomically reconciles one run-owned unknown effect and aborts that exact run.
    #[cfg(test)]
    pub fn resolve_unknown_effect_and_abort(
        &self,
        turn_id: TurnId,
        effect_id: &str,
        expected_revision: u64,
        lease: &Lease,
        now_ms: u64,
    ) -> Result<TurnState, StorageError> {
        self.reject_linked_turn(turn_id)?;
        self.storage.reconcile_unknown_and_abort(
            turn_id,
            effect_id,
            expected_revision,
            lease,
            now_ms,
        )
    }
    /// Persists renderer-neutral runtime state under fenced run authority.
    #[cfg(test)]
    pub fn persist_runtime_checkpoint(
        &self,
        turn_id: TurnId,
        expected_revision: u64,
        lease: &Lease,
        payload_json: &str,
        now_ms: u64,
    ) -> Result<(), StorageError> {
        self.reject_linked_turn(turn_id)?;
        self.storage
            .put_checkpoint(turn_id, expected_revision, lease, payload_json, now_ms)
    }
    /// Loads renderer-neutral agent runtime state.
    #[cfg(test)]
    pub fn runtime_checkpoint(&self, turn_id: TurnId) -> Result<Option<String>, StorageError> {
        self.reject_linked_turn(turn_id)?;
        self.storage.checkpoint(turn_id)
    }
    /// Validates a durable permission without consuming it or starting the effect.
    #[cfg(test)]
    pub fn permission_matches(
        &self,
        effect_id: &str,
        turn_id: TurnId,
        expected_revision: u64,
        lease: &Lease,
        digest: &str,
        now_ms: u64,
    ) -> Result<bool, StorageError> {
        self.reject_linked_turn(turn_id)?;
        self.storage.permission_matches(
            effect_id,
            turn_id,
            expected_revision,
            lease,
            digest,
            now_ms,
        )
    }
}
/// Event subscription.
#[cfg(test)]
#[derive(Debug)]
pub struct Subscription {
    receiver: broadcast::Receiver<EventEnvelope>,
}

/// V2 session event subscription. It intentionally shares the same lag/closed
/// semantics as the legacy run stream while carrying only v2 envelopes.
#[derive(Debug)]
pub struct SessionSubscription {
    receiver: broadcast::Receiver<SessionEventEnvelope>,
}
impl SessionSubscription {
    /// Polls without blocking a terminal renderer.
    #[cfg(test)]
    pub fn try_recv(&mut self) -> Result<Option<SessionEventEnvelope>, SubscriptionError> {
        match self.receiver.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(broadcast::error::TryRecvError::Empty) => Ok(None),
            Err(broadcast::error::TryRecvError::Closed) => Err(SubscriptionError::Closed),
            Err(broadcast::error::TryRecvError::Lagged(count)) => {
                Err(SubscriptionError::Lagged(count))
            }
        }
    }
    /// Receives the next session event.
    pub async fn recv(&mut self) -> Result<SessionEventEnvelope, SubscriptionError> {
        self.receiver.recv().await.map_err(|error| match error {
            broadcast::error::RecvError::Closed => SubscriptionError::Closed,
            broadcast::error::RecvError::Lagged(count) => SubscriptionError::Lagged(count),
        })
    }
}
#[cfg(test)]
impl Subscription {
    /// Polls an event without blocking the terminal renderer.
    pub fn try_recv(&mut self) -> Result<Option<EventEnvelope>, SubscriptionError> {
        match self.receiver.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(broadcast::error::TryRecvError::Empty) => Ok(None),
            Err(broadcast::error::TryRecvError::Closed) => Err(SubscriptionError::Closed),
            Err(broadcast::error::TryRecvError::Lagged(n)) => Err(SubscriptionError::Lagged(n)),
        }
    }
    /// Receives an event.
    ///
    /// # Errors
    /// Returns an error when the actor closes or this subscriber lags.
    pub async fn recv(&mut self) -> Result<EventEnvelope, SubscriptionError> {
        self.receiver.recv().await.map_err(|e| match e {
            broadcast::error::RecvError::Closed => SubscriptionError::Closed,
            broadcast::error::RecvError::Lagged(n) => SubscriptionError::Lagged(n),
        })
    }
}
/// Subscription failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubscriptionError {
    /// Actor stopped.
    Closed,
    /// Subscriber missed this many events.
    Lagged(u64),
}
#[cfg(test)]
#[allow(clippy::needless_pass_by_value)]
fn tool_storage(error: StorageError) -> ToolError {
    ToolError::Input(format!("durable tool sequencing failed: {error}"))
}

#[cfg(test)]
mod tool_effect_tests {
    use super::*;
    use latte_core::{IdSource, SystemIdSource};
    use serde_json::json;

    #[test]
    fn workspace_catalog_identity_groups_linked_worktrees_and_bounds_storage_keys() {
        let common = tempfile::tempdir().unwrap();
        let git_dir = common.path().join("worktrees/feature");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("commondir"), "../..\n").unwrap();
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(
            workspace.path().join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        let canonical = std::fs::canonicalize(workspace.path()).unwrap();
        let root = canonical.to_str().unwrap();
        let (project_key, vcs_identity, storage_key, git_common_dir) =
            workspace_catalog_identity(&canonical, root);
        assert!(project_key.starts_with("project-"));
        assert_eq!(
            vcs_identity,
            std::fs::canonicalize(common.path())
                .unwrap()
                .to_str()
                .unwrap()
        );
        assert_eq!(git_common_dir.as_deref(), Some(vcs_identity.as_str()));
        assert!(storage_key.len() <= 85);
        assert!(
            storage_key
                .bytes()
                .all(|value| value.is_ascii_alphanumeric() || value == b'-')
        );

        let regular = tempfile::tempdir().unwrap();
        std::fs::create_dir(regular.path().join(".git")).unwrap();
        let regular_root = regular.path().to_str().unwrap();
        let (_, regular_vcs, _, regular_common) =
            workspace_catalog_identity(regular.path(), regular_root);
        assert_eq!(regular_common.as_deref(), Some(regular_vcs.as_str()));

        let nongit = tempfile::tempdir().unwrap();
        let nongit_root = nongit.path().to_str().unwrap();
        let (_, nongit_vcs, _, nongit_common) =
            workspace_catalog_identity(nongit.path(), nongit_root);
        assert_eq!(nongit_vcs, nongit_root);
        assert!(nongit_common.is_none());

        let (_, _, fallback_key, _) = workspace_catalog_identity(Path::new("/"), "///");
        assert!(fallback_key.starts_with("workspace-"));

        let relative = tempfile::tempdir().unwrap();
        std::fs::create_dir(relative.path().join("metadata")).unwrap();
        std::fs::write(relative.path().join(".git"), "gitdir: metadata\n").unwrap();
        assert!(resolve_git_common_dir(relative.path()).is_some());
    }

    #[test]
    fn jsonl_conversation_is_authoritative_and_the_sqlite_outbox_is_drained() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("state.db");
        let conversations = root.path().join("sessions");
        let engine = EngineBuilder::new()
            .workspace_root(root.path())
            .database_path(&database)
            .conversation_root(&conversations)
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        engine
            .create_session_v2(
                session_id,
                TurnId::from_uuid(ids.next_uuid_v7()),
                test_session_binding(),
                "authoritative JSONL",
                1,
            )
            .unwrap();
        let connection = rusqlite::Connection::open(&database).unwrap();
        let pending: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM conversation_outbox WHERE session_id=?1",
                [session_id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending, 0);
        let workspace_dir = std::fs::read_dir(&conversations)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let path = workspace_dir.join(format!("{session_id}.jsonl"));
        let jsonl = std::fs::read_to_string(&path)
            .unwrap()
            .replace("authoritative JSONL", "JSONL only");
        std::fs::write(path, jsonl).unwrap();
        let snapshot = engine.session_snapshot_v2(session_id, None, 10).unwrap();
        assert_eq!(snapshot.transcript.entries[0].text, "JSONL only");
        let tail = engine.session_snapshot_tail_v2(session_id, 1).unwrap();
        assert_eq!(tail.transcript.entries[0].text, "JSONL only");
        assert!(!tail.transcript.has_more);
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let workspace_sessions = engine
            .list_sessions_for_workspace(canonical_root.to_str().unwrap())
            .unwrap();
        assert_eq!(workspace_sessions.len(), 1);
        assert_eq!(
            workspace_sessions[0].transcript.entries[0].text,
            "JSONL only"
        );
        assert!(
            engine
                .list_sessions_for_workspace("/foreign/workspace")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn session_management_renames_searches_and_forks_with_local_lineage() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("state.db");
        let conversations = root.path().join("sessions");
        let engine = EngineBuilder::new()
            .workspace_root(root.path())
            .database_path(&database)
            .conversation_root(&conversations)
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let source = SessionId::from_uuid(ids.next_uuid_v7());
        engine
            .create_session_v2(
                source,
                TurnId::from_uuid(ids.next_uuid_v7()),
                test_session_binding(),
                "source prompt",
                1,
            )
            .unwrap();
        let renamed = engine
            .rename_session_v2(source, "  durable work  ")
            .unwrap();
        assert_eq!(renamed.title, "durable work");
        let found = engine.search_sessions("durable", 10).unwrap();
        assert_eq!(
            found.iter().map(|item| item.session_id).collect::<Vec<_>>(),
            vec![source]
        );

        let fork = SessionId::from_uuid(ids.next_uuid_v7());
        let forked = engine
            .fork_session_v2(source, fork, Some("safe branch"), 2)
            .unwrap();
        assert_eq!(forked.session_id, fork);
        assert!(forked.turns.is_empty());
        let fork_metadata = engine.session_v2(fork).unwrap().unwrap();
        assert_eq!(fork_metadata.parent_session_id, Some(source));
        assert_eq!(forked.transcript.entries[0].turn_id, None);

        let runnable_fork = SessionId::from_uuid(ids.next_uuid_v7());
        let runnable = engine
            .fork_session_v2(source, runnable_fork, None, 2)
            .unwrap();
        let first_child = engine
            .create_session_follow_up_v2(
                runnable_fork,
                TurnId::from_uuid(ids.next_uuid_v7()),
                runnable.session_revision,
                "first fork prompt",
                3,
            )
            .unwrap();
        assert_eq!(first_child.turns.len(), 1);
        assert_eq!(first_child.turns[0].parent_turn_id, None);

        assert_eq!(
            engine.search_sessions("safe branch", 10).unwrap()[0].session_id,
            fork
        );
        assert!(engine.search_sessions("", 0).unwrap().is_empty());
        assert!(
            engine
                .search_sessions("durable", 10)
                .unwrap()
                .iter()
                .any(|session| session.session_id == source)
        );
        assert!(engine.rename_session_v2(source, "   ").is_err());
        assert!(
            engine
                .fork_session_v2(source, source, Some("duplicate"), 4)
                .is_err()
        );

        let memory_only = EngineBuilder::new()
            .workspace_root(root.path())
            .build()
            .unwrap();
        let memory_session = SessionId::from_uuid(ids.next_uuid_v7());
        memory_only
            .create_session_v2(
                memory_session,
                TurnId::from_uuid(ids.next_uuid_v7()),
                test_session_binding(),
                "memory only",
                5,
            )
            .unwrap();
        assert!(
            memory_only
                .fork_session_v2(
                    memory_session,
                    SessionId::from_uuid(ids.next_uuid_v7()),
                    None,
                    6,
                )
                .is_err()
        );
    }

    #[test]
    fn startup_flushes_a_crash_surviving_conversation_outbox() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("state.db");
        let conversations = root.path().join("sessions");
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        {
            let engine = EngineBuilder::new()
                .workspace_root(root.path())
                .database_path(&database)
                .build()
                .unwrap();
            engine
                .create_session_v2(
                    session_id,
                    TurnId::from_uuid(ids.next_uuid_v7()),
                    test_session_binding(),
                    "survives restart",
                    1,
                )
                .unwrap();
        }
        let engine = EngineBuilder::new()
            .workspace_root(root.path())
            .database_path(&database)
            .conversation_root(&conversations)
            .build()
            .unwrap();
        assert_eq!(
            engine
                .session_snapshot_v2(session_id, None, 10)
                .unwrap()
                .transcript
                .entries[0]
                .text,
            "survives restart"
        );
        let connection = rusqlite::Connection::open(database).unwrap();
        let pending: i64 = connection
            .query_row("SELECT COUNT(*) FROM conversation_outbox", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(pending, 0);
    }

    #[test]
    fn engine_imports_workspace_database_exports_jsonl_and_repeats_as_noop() {
        let root = tempfile::tempdir().unwrap();
        let legacy_database = root.path().join("legacy.db");
        let global_database = root.path().join("global.db");
        let conversations = root.path().join("sessions");
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let legacy = EngineBuilder::new()
            .workspace_root(root.path())
            .database_path(&legacy_database)
            .build()
            .unwrap();
        legacy
            .create_session_v2(
                session_id,
                TurnId::from_uuid(ids.next_uuid_v7()),
                test_session_binding(),
                "import me",
                1,
            )
            .unwrap();
        drop(legacy);
        // Legacy import consumes a pre-13 database; present that historical
        // layout before snapshotting the source bytes (import itself must not
        // touch the source, which the byte-equality assertion below pins).
        storage::downgrade_database_to_v12_for_legacy_fixture(&legacy_database);
        let source_before = std::fs::read(&legacy_database).unwrap();
        let global = EngineBuilder::new()
            .workspace_root(root.path())
            .database_path(&global_database)
            .conversation_root(&conversations)
            .build()
            .unwrap();

        assert!(
            !global
                .import_legacy_workspace_database(root.path().join("missing.db"), 2)
                .unwrap()
        );
        assert!(
            global
                .import_legacy_workspace_database(&legacy_database, 3)
                .unwrap()
        );
        assert!(
            !global
                .import_legacy_workspace_database(&legacy_database, 4)
                .unwrap()
        );
        assert_eq!(std::fs::read(&legacy_database).unwrap(), source_before);
        assert_eq!(
            global
                .session_snapshot_v2(session_id, None, 10)
                .unwrap()
                .transcript
                .entries[0]
                .text,
            "import me"
        );
        assert_eq!(
            std::fs::read_dir(&conversations)
                .unwrap()
                .flat_map(|entry| std::fs::read_dir(entry.unwrap().path()).unwrap())
                .count(),
            1
        );
    }

    fn descriptor(name: &str, input: Value) -> EffectAuthority {
        EffectAuthority {
            effect_id: format!("effect-{name}").parse().unwrap(),
            tool_call_id: format!("call-{name}"),
            name: name.into(),
            input,
            attempt: 1,
        }
    }

    fn test_session_binding() -> SessionProviderBinding {
        SessionProviderBinding {
            binding_version: 1,
            provider_name: "test".into(),
            provider_type: "openai-chat".into(),
            protocol: "chat".into(),
            model: "test-model".into(),
            config_fingerprint: "config".into(),
            tools_fingerprint: "tools".into(),
            aliases: std::collections::BTreeMap::new(),
            credential_ref_id: "env:TEST_KEY".into(),
            data_scope_id: "workspace".into(),
            credential_generation: 1,
        }
    }

    #[test]
    fn descriptor_validation_checkpoint_and_safe_presentations_fail_closed() {
        let valid = descriptor(
            "write_file",
            json!({"path":"safe.txt","content":"ok","create_intent":false}),
        );
        assert!(validate_session_effect_authority(&valid).is_ok());
        let stage_marker = session_effect_stage_marker(
            "prepared",
            &valid.effect_id,
            &valid.tool_call_id,
            &valid.name,
            "authorization=Bearer live-secret-value",
        );
        assert!(stage_marker.contains("prepared"));
        assert!(!stage_marker.contains("live-secret-value"));
        let view = EffectView::from_authority(&EffectAuthority {
            input: json!({"token":"live-secret-value","path":"safe.txt"}),
            ..valid.clone()
        });
        assert_eq!(view.input["path"], "safe.txt");
        assert_ne!(view.input["token"], "live-secret-value");
        assert!(latte_core::EffectId::new("").is_err());

        for invalid in [
            EffectAuthority {
                name: "bad\nname".into(),
                ..valid.clone()
            },
            EffectAuthority {
                tool_call_id: "bad id".into(),
                ..valid.clone()
            },
            EffectAuthority {
                attempt: 0,
                ..valid.clone()
            },
            EffectAuthority {
                input: json!([]),
                ..valid.clone()
            },
        ] {
            assert!(matches!(
                validate_session_effect_authority(&invalid),
                Err(StorageError::InvalidData(_))
            ));
        }
    }

    #[test]
    fn every_permission_summary_is_bounded_specific_and_secret_safe() {
        let cases = [
            (
                descriptor(
                    "write_file",
                    json!({"path":"a.txt","content":"abc","create_intent":false}),
                ),
                "replace existing",
            ),
            (
                descriptor(
                    "edit_file",
                    json!({"path":"a.txt","before":"old","after":"newer"}),
                ),
                "replace one match; 3 bytes → 5 bytes",
            ),
            (
                descriptor("process", json!({"shell":"echo unsafe","cwd":"."})),
                "Run shell command",
            ),
            (descriptor("read_file", json!({})), "Read [unknown path]"),
            (
                descriptor("list_directory", json!({"path":"src"})),
                "List src",
            ),
            (descriptor("search", json!({})), "[unspecified query]"),
            (
                descriptor("custom_tool", json!({})),
                "custom_tool invocation",
            ),
        ];
        for (descriptor, expected) in cases {
            let summary = session_effect_permission_summary(&descriptor);
            assert!(summary.contains(expected), "summary={summary}");
            assert!(summary.len() <= PERMISSION_SUMMARY_CAP + '…'.len_utf8());
            assert!(!summary.chars().any(char::is_control));
        }
        assert_eq!(summary_text("\n\r\t"), "[unspecified]");
        assert_eq!(summary_argv("MODE=release"), "MODE=release");
        assert_eq!(summary_argv("api_key=secret"), "api_key=[REDACTED]");
        let long = "x".repeat(PERMISSION_SUMMARY_CAP + 100);
        assert!(summary_text(&long).ends_with('…'));
    }

    #[test]
    fn permission_summaries_show_operation_context_without_values_or_controls() {
        let write = EffectAuthority {
            effect_id: "write".parse().unwrap(),
            tool_call_id: "call-write".into(),
            name: "write_file".into(),
            input: json!({
                "path": "src/generated.rs",
                "content": "const token=value;\napi_key=live-secret-value",
                "create_intent": true,
            }),
            attempt: 1,
        };
        let write_summary = session_effect_permission_summary(&write);
        assert!(write_summary.contains("Write src/generated.rs"));
        assert!(write_summary.contains("create or replace"));
        assert!(write_summary.contains("bytes of content"));
        assert!(!write_summary.contains("live-secret-value"));
        assert!(!write_summary.contains("token=value"));

        let process = EffectAuthority {
            effect_id: "process".parse().unwrap(),
            tool_call_id: "call-process".into(),
            name: "process".into(),
            input: json!({
                "argv": ["cargo", "test", "--token=live-secret-value"],
                "cwd": "crates/latte-engine\n\u{1b}[31m",
            }),
            attempt: 1,
        };
        let process_summary = session_effect_permission_summary(&process);
        assert!(process_summary.contains("Run argv: cargo test"));
        assert!(process_summary.contains("cwd: crates/latte-engine"));
        assert!(!process_summary.contains("live-secret-value"));
        assert!(!process_summary.chars().any(char::is_control));
    }

    #[test]
    fn public_api_matrix_is_complete_and_legacy_mutators_are_absent() {
        let source = include_str!("lib.rs");
        for method in [
            "execute_tool",
            "reissue_tool_permission",
            "apply_transition",
            "complete_verified_turn",
            "resolve_unknown_effect_and_abort",
            "persist_runtime_checkpoint",
        ] {
            assert!(source.contains(&format!("pub fn {method}")));
        }
        assert!(source.contains("Public capability matrix"));
    }
    #[tokio::test]
    async fn public_transition_cannot_claim_completion() {
        let dir = tempfile::tempdir().unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 100).unwrap();
        let running = engine
            .apply_transition(run, 0, latte_core::Transition::Start, 3, &lease)
            .unwrap();
        let mut sub = engine.subscribe();
        let handoff = latte_core::Handoff {
            summary: "false".into(),
            files_changed: vec![],
            evidence: vec![latte_core::Evidence {
                name: "verify".into(),
                status: latte_core::VerificationStatus::Failed,
                summary: "failed".into(),
            }],
        };
        let error = engine
            .apply_transition(
                run,
                running.revision,
                latte_core::Transition::Complete {
                    handoff,
                    policy: latte_core::CompletionPolicy::VerificationRequired,
                },
                4,
                &lease,
            )
            .unwrap_err();
        assert!(error.to_string().contains("engine-owned"));
        assert_eq!(engine.show(run).unwrap(), running);
        assert!(sub.try_recv().unwrap().is_none());
    }

    #[test]
    fn waiting_input_cancel_is_terminal_atomic_and_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 100).unwrap();
        let running = engine
            .apply_transition(run, 0, Transition::Start, 3, &lease)
            .unwrap();
        assert!(matches!(
            engine.cancel_waiting_turn(run, running.revision, &lease, 4),
            Err(StorageError::InvalidData(_))
        ));
        let waiting = engine
            .apply_transition(
                run,
                running.revision,
                Transition::RequestInput(latte_core::PendingInput {
                    request_id: "input".into(),
                    prompt: "answer".into(),
                }),
                4,
                &lease,
            )
            .unwrap();
        engine
            .persist_runtime_checkpoint(run, waiting.revision, &lease, "{}", 5)
            .unwrap();
        assert!(matches!(
            engine.cancel_waiting_turn(run, 0, &lease, 6),
            Err(StorageError::StaleRevision { .. })
        ));
        let fresh = engine.acquire_lease("fresh", 200, 100).unwrap();
        assert!(matches!(
            engine.cancel_waiting_turn(run, waiting.revision, &lease, 201),
            Err(StorageError::LeaseLost)
        ));
        let cancelled = engine
            .cancel_waiting_turn(run, waiting.revision, &fresh, 201)
            .unwrap();
        assert_eq!(cancelled.status, latte_core::TurnStatus::Failed);
        assert_eq!(
            cancelled.failure.as_ref().unwrap().code,
            latte_core::FailureCode::Cancelled
        );
        assert!(cancelled.pending_input.is_none());
        assert!(engine.runtime_checkpoint(run).unwrap().is_none());
        assert_eq!(
            engine
                .cancel_waiting_turn(run, cancelled.revision, &fresh, 202)
                .unwrap(),
            cancelled
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn waiting_permission_cancel_revokes_prepared_effect() {
        let dir = tempfile::tempdir().unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 100).unwrap();
        let running = engine
            .apply_transition(run, 0, Transition::Start, 3, &lease)
            .unwrap();
        let argv = vec!["/usr/bin/env".into()];
        let env = std::collections::BTreeMap::new();
        let request = ProcessInvocation {
            argv: &argv,
            shell: None,
            cwd: ".",
            env: &env,
            timeout_ms: 1000,
            grace_ms: 10,
            stdout_cap: 1024,
            stderr_cap: 1024,
            turn_revision: running.revision + 2,
            effect_id: "cancel-effect",
            attempt: 1,
            approval_digest: None,
            lease_owner: lease.owner(),
            lease_token: lease.fencing_token(),
        };
        let digest = match engine
            .execute_process(run, &lease, 4, &request, &CancellationToken::new())
            .await
            .unwrap_err()
        {
            ProcessError::PermissionRequired { digest } => digest,
            error => panic!("{error}"),
        };
        let waiting = engine
            .apply_transition(
                run,
                running.revision,
                Transition::RequestPermission(latte_core::PendingPermission {
                    request_id: "cancel-effect".into(),
                    operation_digest: digest.clone(),
                    description: "allow".into(),
                }),
                5,
                &lease,
            )
            .unwrap();
        let cancelled = engine
            .cancel_waiting_turn(run, waiting.revision, &lease, 6)
            .unwrap();
        assert_eq!(
            cancelled.failure.unwrap().code,
            latte_core::FailureCode::Cancelled
        );
        assert_eq!(
            engine.effect_status("cancel-effect").unwrap(),
            EffectStatus::ObservedFailed
        );
        assert!(
            !engine
                .permission_matches("cancel-effect", run, running.revision, &lease, &digest, 7)
                .unwrap()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn completion_requires_current_engine_executed_passing_verification() {
        use std::collections::BTreeMap;

        let dir = tempfile::tempdir().unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 100).unwrap();
        let running = engine
            .apply_transition(run, 0, Transition::Start, 3, &lease)
            .unwrap();

        assert!(
            engine
                .complete_verified_turn(run, running.revision, &lease, "no proof".into(), 4)
                .unwrap_err()
                .to_string()
                .contains("missing current")
        );

        let argv = vec![
            "/usr/bin/grep".into(),
            "-q".into(),
            "missing".into(),
            "absent.txt".into(),
        ];
        let env = BTreeMap::new();
        let failed = ProcessInvocation {
            argv: &argv,
            shell: None,
            cwd: ".",
            env: &env,
            timeout_ms: 1_000,
            grace_ms: 10,
            stdout_cap: 1024,
            stderr_cap: 1024,
            turn_revision: running.revision,
            effect_id: "failed-verification",
            attempt: 1,
            approval_digest: None,
            lease_owner: lease.owner(),
            lease_token: lease.fencing_token(),
        };
        let output = engine
            .execute_verification(
                run,
                running.revision,
                &lease,
                5,
                &failed,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!output.command_succeeded());
        assert!(
            engine
                .complete_verified_turn(run, running.revision, &lease, "failed".into(), 6)
                .unwrap_err()
                .to_string()
                .contains("verification failed")
        );

        let argv = vec!["/bin/pwd".into()];
        let passed = ProcessInvocation {
            argv: &argv,
            effect_id: "passed-verification",
            ..failed
        };
        engine
            .execute_verification(
                run,
                running.revision,
                &lease,
                7,
                &passed,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        std::fs::write(dir.path().join("external.txt"), "changed outside engine").unwrap();
        assert!(
            engine
                .complete_verified_turn(run, running.revision, &lease, "changed".into(), 8)
                .unwrap_err()
                .to_string()
                .contains("workspace changed")
        );
        std::fs::remove_file(dir.path().join("external.txt")).unwrap();
        assert!(matches!(
            engine.complete_verified_turn(run, running.revision + 1, &lease, "stale".into(), 9),
            Err(StorageError::StaleRevision { .. })
        ));
        let argv = vec![
            "/usr/bin/grep".into(),
            "-q".into(),
            "missing".into(),
            "absent.txt".into(),
        ];
        let newer_failed = ProcessInvocation {
            argv: &argv,
            effect_id: "newer-failed-verification",
            ..passed
        };
        engine
            .execute_verification(
                run,
                running.revision,
                &lease,
                10,
                &newer_failed,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            engine
                .complete_verified_turn(run, running.revision, &lease, "newer failed".into(), 11)
                .unwrap_err()
                .to_string()
                .contains("verification failed")
        );
        let argv = vec!["/bin/pwd".into()];
        for (stage, effect_id, now) in [
            (1, "pass-before-a-changed", 12),
            (2, "pass-before-b-changed", 20),
        ] {
            let pass = ProcessInvocation {
                argv: &argv,
                effect_id,
                ..newer_failed
            };
            engine
                .execute_verification(
                    run,
                    running.revision,
                    &lease,
                    now,
                    &pass,
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            let path = dir.path().join(format!("race-{stage}.txt"));
            let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            engine.set_completion_hook({
                let counter = Arc::clone(&counter);
                move |seen| {
                    if seen == stage {
                        let value = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        std::fs::write(&path, value.to_string()).unwrap();
                    }
                }
            });
            assert!(
                engine
                    .complete_verified_turn(run, running.revision, &lease, "raced".into(), now + 1)
                    .is_err()
            );
            engine.set_completion_hook(|_| {});
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            std::fs::write(dir.path().join("link-a"), "same").unwrap();
            std::fs::write(dir.path().join("link-b"), "same").unwrap();
            symlink("link-a", dir.path().join("topology-link")).unwrap();
            let topology_pass = ProcessInvocation {
                argv: &argv,
                effect_id: "topology-pass",
                ..newer_failed
            };
            engine
                .execute_verification(
                    run,
                    running.revision,
                    &lease,
                    29,
                    &topology_pass,
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            std::fs::remove_file(dir.path().join("topology-link")).unwrap();
            symlink("link-b", dir.path().join("topology-link")).unwrap();
            assert!(
                engine
                    .complete_verified_turn(
                        run,
                        running.revision,
                        &lease,
                        "swapped link".into(),
                        30
                    )
                    .is_err()
            );
        }
        let final_pass = ProcessInvocation {
            argv: &argv,
            effect_id: "final-passed-verification",
            ..newer_failed
        };
        engine
            .execute_verification(
                run,
                running.revision,
                &lease,
                31,
                &final_pass,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let completed = engine
            .complete_verified_turn(run, running.revision, &lease, "done".into(), 32)
            .unwrap();
        assert_eq!(completed.status, latte_core::TurnStatus::Completed);
        let handoff = completed.handoff.unwrap();
        assert_eq!(handoff.summary, "done");
        assert_eq!(
            handoff.evidence[0].status,
            latte_core::VerificationStatus::Passed
        );
    }

    #[tokio::test]
    async fn mutation_permission_is_durable_resumable_exact_and_single_use() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "old").unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .database_path(&db)
            .build()
            .unwrap();
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 10_000).unwrap();
        let read_input = json!({"path":"a.txt"});
        let read = ToolInvocation {
            name: "read_file",
            input: &read_input,
            turn_revision: 0,
            effect_id: "read",
            attempt: 1,
            precondition: None,
            timeout_ms: 0,
            output_cap: 1024,
            approval_digest: None,
            lease_owner: &lease.owner,
            lease_token: lease.fencing_token,
        };
        let snapshot = engine.execute_tool(run, &lease, 3, &read).unwrap();
        let hash = snapshot.value["sha256"].as_str().unwrap().to_owned();
        let write_input = json!({"path":"a.txt","content":"new"});
        let ask = ToolInvocation {
            name: "write_file",
            input: &write_input,
            turn_revision: 0,
            effect_id: "write",
            attempt: 1,
            precondition: Some(&hash),
            timeout_ms: 0,
            output_cap: 1024,
            approval_digest: None,
            lease_owner: &lease.owner,
            lease_token: lease.fencing_token,
        };
        let digest = match engine.execute_tool(run, &lease, 4, &ask).unwrap_err() {
            ToolError::PermissionRequired { digest, .. } => digest,
            other => panic!("{other}"),
        };
        assert_eq!(
            engine.effect_status("write").unwrap(),
            EffectStatus::Prepared
        );
        drop(engine);
        let reopened = EngineBuilder::new()
            .workspace_root(dir.path())
            .database_path(&db)
            .build()
            .unwrap();
        let lease = reopened.acquire_lease("owner", 5, 10_000).unwrap();
        let approved = ToolInvocation {
            approval_digest: Some(&digest),
            lease_owner: &lease.owner,
            lease_token: lease.fencing_token,
            ..ask
        };
        reopened.execute_tool(run, &lease, 6, &approved).unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap(), "new");
        assert_eq!(
            reopened.effect_status("write").unwrap(),
            EffectStatus::ObservedSuccess
        );
        assert!(matches!(
            reopened.execute_tool(run, &lease, 7, &approved),
            Err(ToolError::InvalidApproval)
        ));
    }

    #[tokio::test]
    async fn unsupported_safe_path_fails_before_consuming_permission_or_starting() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "old").unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 100).unwrap();
        let read_input = json!({"path":"a.txt"});
        let read = ToolInvocation {
            name: "read_file",
            input: &read_input,
            turn_revision: 0,
            effect_id: "read-u",
            attempt: 1,
            precondition: None,
            timeout_ms: 0,
            output_cap: 1024,
            approval_digest: None,
            lease_owner: &lease.owner,
            lease_token: lease.fencing_token,
        };
        let hash = engine.execute_tool(run, &lease, 3, &read).unwrap().value["sha256"]
            .as_str()
            .unwrap()
            .to_owned();
        let write_input = json!({"path":"a.txt","content":"new"});
        let ask = ToolInvocation {
            name: "write_file",
            input: &write_input,
            turn_revision: 0,
            effect_id: "unsupported",
            attempt: 1,
            precondition: Some(&hash),
            timeout_ms: 0,
            output_cap: 1024,
            approval_digest: None,
            lease_owner: &lease.owner,
            lease_token: lease.fencing_token,
        };
        let ToolError::PermissionRequired { digest, .. } =
            engine.execute_tool(run, &lease, 4, &ask).unwrap_err()
        else {
            unreachable!()
        };
        let unsupported = EngineHandle {
            tools: Arc::new(
                tools::ToolRegistry::new_with_safe_support(dir.path(), None, &[], false).unwrap(),
            ),
            ..engine.clone()
        };
        let approved = ToolInvocation {
            approval_digest: Some(&digest),
            ..ask
        };
        assert!(matches!(
            unsupported.execute_tool(run, &lease, 5, &approved),
            Err(ToolError::Path(_))
        ));
        assert_eq!(
            engine.effect_status("unsupported").unwrap(),
            EffectStatus::Prepared
        );
        engine.execute_tool(run, &lease, 6, &approved).unwrap();
        assert_eq!(
            engine.effect_status("unsupported").unwrap(),
            EffectStatus::ObservedSuccess
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn public_authority_fences_lease_checkpoint_recovery_and_linked_run_bypasses() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("visible.txt"), "visible").unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .database_path(dir.path().join("state.db"))
            .enabled_tools(["read_file", "write_file", "edit_file"])
            .deny_globs(["blocked/**"])
            .build()
            .unwrap();
        assert_eq!(format!("{engine:?}"), "EngineHandle { .. }");
        let names = engine
            .tool_descriptors()
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>();
        assert!(names.windows(2).all(|pair| pair[0] <= pair[1]));
        assert!(names.contains(&"read_file".to_owned()));
        #[cfg(unix)]
        assert!(names.contains(&"process".to_owned()));
        let manifest = engine.workspace_manifest().unwrap();
        assert!(!manifest.is_empty());
        assert!(manifest.keys().all(|path| !path.contains("state.db")));
        assert!(engine.changed_files().is_err());

        let ids = SystemIdSource::default();
        let run = TurnId::from_uuid(ids.next_uuid_v7());
        assert_eq!(
            engine.create_turn(run, 1).unwrap().status,
            latte_core::TurnStatus::Queued
        );
        assert_eq!(engine.show(run).unwrap().turn_id, run);
        assert_eq!(engine.list().unwrap().len(), 1);

        let lease = engine.acquire_lease("owner-a", 2, 5).unwrap();
        assert_eq!(lease.owner(), "owner-a");
        assert_eq!(lease.expires_at_ms(), 7);
        assert!(matches!(
            engine.acquire_lease("owner-b", 3, 5),
            Err(StorageError::EngineUnavailable)
        ));
        let lease = engine.acquire_lease("owner-a", 4, 8).unwrap();
        assert_eq!(lease.fencing_token(), 1);
        assert_eq!(lease.expires_at_ms(), 12);
        let renewed = engine.renew_lease(&lease, 5, 10).unwrap();
        assert_eq!(renewed.expires_at_ms(), 15);

        let mut events = engine.subscribe();
        let running = engine
            .apply_transition(run, 0, Transition::Start, 6, &renewed)
            .unwrap();
        assert_eq!(running.status, latte_core::TurnStatus::Running);
        assert_eq!(events.try_recv().unwrap().unwrap().turn_id, run);
        assert!(events.try_recv().unwrap().is_none());
        engine
            .persist_runtime_checkpoint(
                run,
                running.revision,
                &renewed,
                r#"{"phase":"running"}"#,
                7,
            )
            .unwrap();
        assert_eq!(
            engine.runtime_checkpoint(run).unwrap().as_deref(),
            Some(r#"{"phase":"running"}"#)
        );
        assert!(matches!(
            engine.persist_runtime_checkpoint(
                run,
                running.revision + 1,
                &renewed,
                r#"{"phase":"stale"}"#,
                8,
            ),
            Err(StorageError::LeaseLost)
        ));
        assert!(engine.unknown_effects_for_turn(run).unwrap().is_empty());
        assert!(engine.effect_status("missing-effect").is_err());
        assert!(
            !engine
                .permission_matches(
                    "missing-effect",
                    run,
                    running.revision,
                    &renewed,
                    "missing-digest",
                    9,
                )
                .unwrap()
        );
        assert!(matches!(
            engine.cancel_waiting_turn(run, running.revision, &renewed, 9),
            Err(StorageError::InvalidData(_))
        ));
        assert!(matches!(
            engine.deny_waiting_permission(run, running.revision, &renewed, 9),
            Err(StorageError::InvalidData(_))
        ));
        assert!(matches!(
            engine.interrupt_after_lease_loss(run, &renewed, running.revision, 10),
            Err(StorageError::InvalidData(_))
        ));

        let takeover = engine.acquire_lease("owner-b", 15, 10).unwrap();
        assert_eq!(takeover.fencing_token(), renewed.fencing_token() + 1);
        assert!(matches!(
            engine.renew_lease(&renewed, 16, 10),
            Err(StorageError::LeaseLost)
        ));
        assert!(matches!(
            engine.release_lease(&renewed),
            Err(StorageError::LeaseLost)
        ));
        let interrupted = engine
            .interrupt_after_lease_loss(run, &renewed, running.revision, 16)
            .unwrap();
        let interrupted_revision = match interrupted {
            LeaseLossRecovery::Interrupted(state) => {
                assert_eq!(state.status, latte_core::TurnStatus::Interrupted);
                state.revision
            }
            other => panic!("expected interruption, got {other:?}"),
        };
        assert_eq!(
            engine
                .interrupt_after_lease_loss(run, &renewed, running.revision, 17)
                .unwrap(),
            LeaseLossRecovery::FencedNoop
        );
        assert!(matches!(
            engine
                .interrupt_after_lease_loss(run, &renewed, interrupted_revision, 18)
                .unwrap(),
            LeaseLossRecovery::AlreadyTerminal(state)
                if state.status == latte_core::TurnStatus::Interrupted
        ));
        engine.release_lease(&takeover).unwrap();
        assert!(matches!(
            engine.release_lease(&takeover),
            Err(StorageError::LeaseLost)
        ));

        let overflow = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        assert!(matches!(
            overflow.acquire_lease("overflow", u64::MAX, 1),
            Err(StorageError::InvalidData(_))
        ));

        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let linked_turn = TurnId::from_uuid(ids.next_uuid_v7());
        engine
            .create_session_v2(
                session_id,
                linked_turn,
                test_session_binding(),
                "linked",
                20,
            )
            .unwrap();
        let linked_lease = engine.acquire_lease("linked-owner", 21, 100).unwrap();
        for result in [
            engine.runtime_checkpoint(linked_turn).map(|_| ()),
            engine.unknown_effects_for_turn(linked_turn).map(|_| ()),
            engine.persist_runtime_checkpoint(linked_turn, 0, &linked_lease, "{}", 22),
            engine
                .interrupt_after_lease_loss(linked_turn, &linked_lease, 0, 22)
                .map(|_| ()),
            engine
                .resolve_unknown_effect_and_abort(linked_turn, "missing", 0, &linked_lease, 22)
                .map(|_| ()),
            engine
                .cancel_waiting_turn(linked_turn, 0, &linked_lease, 22)
                .map(|_| ()),
            engine
                .deny_waiting_permission(linked_turn, 0, &linked_lease, 22)
                .map(|_| ()),
        ] {
            assert!(matches!(
                result,
                Err(StorageError::LinkedTurnRequiresSessionCommit)
            ));
        }
        assert!(matches!(
            engine.apply_transition(linked_turn, 0, Transition::Start, 22, &linked_lease),
            Err(StorageError::LinkedTurnRequiresSessionCommit)
        ));
    }

    #[tokio::test]
    async fn recovering_an_expired_lease_broadcasts_a_wakeup_to_live_subscribers() {
        // The recovery sweeper must not silently recover: a crash leaves an
        // active turn whose lease expires, and an *already-connected* SSE
        // client must be woken so it refetches the now-terminal snapshot.
        // recover_expired_leases therefore has to broadcast the committed
        // session event, not just mutate the row. This proves the engine-level
        // half of that contract (the server bridge turns the event into an SSE
        // SessionChanged).
        let dir = tempfile::tempdir().unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .database_path(dir.path().join("state.db"))
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());

        // Acquire a lease valid at the create timestamp (epoch 2ms) but whose
        // absolute expiry (epoch 1001ms) is long past against the real wall
        // clock, so a later sweep treats it as an expired crash lease.
        let lease = engine.acquire_session_lease(session_id, 1, 1000).unwrap();
        let started = match engine
            .create_started_session_v2(
                &latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                session_id,
                turn_id,
                test_session_binding(),
                "crashed mid-run",
                &lease,
                2,
                None,
            )
            .unwrap()
        {
            latte_core::CreateOutcome::Created(s) | latte_core::CreateOutcome::Replayed(s) => s,
        };
        assert_eq!(started.lifecycle, latte_core::SessionLifecycle::Running);

        // Subscribe *before* recovery, mirroring a client that stayed connected
        // across the runner crash.
        let mut subscription = engine.subscribe_sessions();
        assert!(
            subscription.try_recv().unwrap().is_none(),
            "no event before recovery"
        );

        engine.recover_expired_leases().unwrap();

        // The live subscriber is woken with the recovered session's event.
        let event = subscription
            .try_recv()
            .expect("recovery must not close the channel")
            .expect("recovery must broadcast a wakeup event");
        assert_eq!(event.session_id, session_id);

        // The recovered snapshot is terminal (no active turn), so the woken
        // client refetches an interrupted session rather than hanging.
        let snapshot = engine.session_snapshot_v2(session_id, None, 100).unwrap();
        assert_eq!(
            snapshot.lifecycle,
            latte_core::SessionLifecycle::Interrupted
        );
        assert!(snapshot.active_turn_id.is_none());
    }

    #[tokio::test]
    async fn recovering_with_no_expired_leases_broadcasts_nothing() {
        // A sweep that finds nothing to recover must stay silent: it must not
        // spam connected clients with spurious resync/wakeup events.
        let dir = tempfile::tempdir().unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .database_path(dir.path().join("state.db"))
            .build()
            .unwrap();
        let mut subscription = engine.subscribe_sessions();
        engine.recover_expired_leases().unwrap();
        assert!(
            subscription.try_recv().unwrap().is_none(),
            "an empty sweep must not broadcast"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn subscriptions_report_empty_event_lag_and_closed_without_becoming_authority() {
        let dir = tempfile::tempdir().unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let mut sync_events = engine.subscribe();
        let mut async_events = engine.subscribe();
        assert!(sync_events.try_recv().unwrap().is_none());
        let mut runs = Vec::new();
        for index in 0..40 {
            let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
            engine
                .create_turn(turn_id, u64::try_from(index).unwrap())
                .unwrap();
            runs.push(turn_id);
        }
        let lease = engine.acquire_lease("event-producer", 100, 10_000).unwrap();
        for (index, turn_id) in runs.into_iter().enumerate() {
            engine
                .apply_transition(
                    turn_id,
                    0,
                    Transition::Start,
                    u64::try_from(index + 101).unwrap(),
                    &lease,
                )
                .unwrap();
        }
        assert!(matches!(
            sync_events.try_recv(),
            Err(SubscriptionError::Lagged(count)) if count > 0
        ));
        assert!(matches!(
            async_events.recv().await,
            Err(SubscriptionError::Lagged(count)) if count > 0
        ));
        assert!(sync_events.try_recv().unwrap().is_some());

        let mut sync_sessions = engine.subscribe_sessions();
        let mut async_sessions = engine.subscribe_sessions();
        for index in 0..70 {
            let session_id = SessionId::from_uuid(ids.next_uuid_v7());
            let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
            engine
                .create_session_v2(
                    session_id,
                    turn_id,
                    test_session_binding(),
                    &format!("session-{index}"),
                    u64::try_from(index + 1_000).unwrap(),
                )
                .unwrap();
            let session_lease = engine
                .acquire_session_lease(session_id, u64::try_from(index + 1_500).unwrap(), 10_000)
                .unwrap();
            engine
                .commit_session_turn_update(
                    SessionCommitRequest {
                        session_id,
                        turn_id,
                        expected_session_revision: 0,
                        expected_turn_revision: 0,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        request_id: None,
                        effect_id: None,
                        update: CommitSessionTurnUpdate::Start {
                            source_key: format!("start-{index}"),
                        },
                    },
                    &session_lease,
                    u64::try_from(index + 2_000).unwrap(),
                )
                .unwrap();
        }
        assert!(matches!(
            sync_sessions.try_recv(),
            Err(SubscriptionError::Lagged(count)) if count > 0
        ));
        assert!(matches!(
            async_sessions.recv().await,
            Err(SubscriptionError::Lagged(count)) if count > 0
        ));
        assert!(sync_sessions.try_recv().unwrap().is_some());

        let closed = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let mut legacy_events_receiver = closed.subscribe();
        let mut async_events_receiver = closed.subscribe();
        let mut legacy_sessions_receiver = closed.subscribe_sessions();
        let mut async_sessions_receiver = closed.subscribe_sessions();
        drop(closed);
        assert_eq!(
            legacy_events_receiver.try_recv(),
            Err(SubscriptionError::Closed)
        );
        assert_eq!(
            async_events_receiver.recv().await,
            Err(SubscriptionError::Closed)
        );
        assert_eq!(
            legacy_sessions_receiver.try_recv(),
            Err(SubscriptionError::Closed)
        );
        assert_eq!(
            async_sessions_receiver.recv().await,
            Err(SubscriptionError::Closed)
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn started_effect_workers_revalidate_exact_policy_and_classify_observed_failures() {
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("read.txt"), "read-value").unwrap();
        std::fs::write(dir.path().join("duplicate.txt"), "same\nsame\n").unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let worker_sid = SessionId::from_uuid(ids.next_uuid_v7());
        let lease = engine.acquire_lease("worker", 1, 10_000).unwrap();

        let read = descriptor("read_file", json!({"path":"read.txt"}));
        let (policy, read_digest) = engine
            .session_effect_policy_and_digest(worker_sid, &read, 1, &lease)
            .unwrap();
        assert_eq!(policy, SessionEffectPolicy::Allow);
        let observed = engine
            .execute_started_session_tool(
                worker_sid,
                &read,
                1,
                &read_digest,
                &lease,
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(observed.success);
        assert!(observed.result.contains("read-value"));

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            engine.execute_started_session_tool(
                worker_sid,
                &read,
                1,
                &read_digest,
                &lease,
                &cancelled
            ),
            Err(SessionEffectExecutionError::Certified(message))
                if message.contains("cancelled")
        ));
        let write_cancel = descriptor("write_file", json!({"path":"cancel-out.txt","content":"x"}));
        assert!(matches!(
            engine.execute_started_session_tool(
                worker_sid,
                &write_cancel,
                1,
                "unused",
                &lease,
                &cancelled
            ),
            Err(SessionEffectExecutionError::Certified(message))
                if message.contains("cancelled")
        ));
        assert!(!dir.path().join("cancel-out.txt").exists());
        assert!(matches!(
            engine.execute_started_session_tool(
                worker_sid,
                &read,
                1,
                "wrong-digest",
                &lease,
                &CancellationToken::new(),
            ),
            Err(SessionEffectExecutionError::Uncertain(message))
                if message.contains("authorization changed")
        ));

        let disappearing = descriptor("read_file", json!({"path":"disappearing.txt"}));
        std::fs::write(dir.path().join("disappearing.txt"), "present").unwrap();
        let (_, disappearing_digest) = engine
            .session_effect_policy_and_digest(worker_sid, &disappearing, 1, &lease)
            .unwrap();
        std::fs::remove_file(dir.path().join("disappearing.txt")).unwrap();
        assert!(matches!(
            engine.execute_started_session_tool(
                worker_sid,
                &disappearing,
                1,
                &disappearing_digest,
                &lease,
                &CancellationToken::new(),
            ),
            Err(SessionEffectExecutionError::Certified(_))
        ));

        std::fs::write(dir.path().join("vanishing_mut.txt"), "before\n").unwrap();
        let vanishing_hash = format!("{:x}", Sha256::digest(b"before\n"));
        let vanishing_edit = descriptor(
            "edit_file",
            json!({
                "path": "vanishing_mut.txt",
                "before": "before",
                "after": "after",
                "precondition": vanishing_hash,
            }),
        );
        let (_, vanishing_digest) = engine
            .session_effect_policy_and_digest(worker_sid, &vanishing_edit, 1, &lease)
            .unwrap();
        std::fs::remove_file(dir.path().join("vanishing_mut.txt")).unwrap();
        assert!(matches!(
            engine.execute_started_session_tool(
                worker_sid,
                &vanishing_edit,
                1,
                &vanishing_digest,
                &lease,
                &CancellationToken::new(),
            ),
            Err(SessionEffectExecutionError::Uncertain(message))
                if message.contains("precondition changed")
        ));

        let duplicate_hash = format!("{:x}", Sha256::digest(b"same\nsame\n"));
        let edit = descriptor(
            "edit_file",
            json!({
                "path":"duplicate.txt",
                "before":"same",
                "after":"changed",
                "precondition":duplicate_hash,
            }),
        );
        let (policy, edit_digest) = engine
            .session_effect_policy_and_digest(worker_sid, &edit, 2, &lease)
            .unwrap();
        assert_eq!(policy, SessionEffectPolicy::Ask);
        let observed_failure = engine
            .execute_started_session_tool(
                worker_sid,
                &edit,
                2,
                &edit_digest,
                &lease,
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(!observed_failure.success);
        assert!(observed_failure.result.contains("match"));

        let denied = EngineBuilder::new()
            .workspace_root(dir.path())
            .deny_globs(["duplicate.txt"])
            .build()
            .unwrap();
        assert!(
            denied
                .session_effect_policy_and_digest(worker_sid, &edit, 2, &lease)
                .unwrap_err()
                .to_string()
                .contains("denied")
        );
        let dangerous_process = descriptor("process", json!({"shell":"rm -rf /","cwd":"."}));
        let dangerous_error = engine
            .session_effect_policy_and_digest(worker_sid, &dangerous_process, 2, &lease)
            .unwrap_err()
            .to_string();
        #[cfg(unix)]
        assert!(dangerous_error.contains("process policy denied"));
        #[cfg(not(unix))]
        assert!(dangerous_error.contains("unsupported on this platform"));
        let mut unsupported = engine.clone();
        unsupported.process_supervision_supported = false;
        assert!(
            unsupported
                .session_effect_policy_and_digest(
                    worker_sid,
                    &descriptor("process", json!({"argv":["/bin/pwd"]})),
                    2,
                    &lease,
                )
                .unwrap_err()
                .to_string()
                .contains("unsupported")
        );

        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let snapshot = engine
            .create_session_v2(session_id, turn_id, test_session_binding(), "worker", 10)
            .unwrap();
        let lease = engine
            .acquire_session_lease(session_id, 10, 10_000)
            .unwrap();
        let snapshot = engine
            .commit_session_turn_update(
                SessionCommitRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: snapshot.session_revision,
                    expected_turn_revision: snapshot.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    request_id: None,
                    effect_id: None,
                    update: CommitSessionTurnUpdate::Start {
                        source_key: "worker:start".into(),
                    },
                },
                &lease,
                11,
            )
            .unwrap()
            .snapshot;
        let turn_revision = snapshot.turns[0].turn_revision;

        let read = descriptor("read_file", json!({"path":"read.txt"}));
        let (_, read_digest) = engine
            .session_effect_policy_and_digest(session_id, &read, turn_revision, &lease)
            .unwrap();
        let read_started = SessionEffectStarted {
            snapshot: snapshot.clone(),
            view: EffectView::from_authority(&read),
            operation_digest: read_digest,
            authority: read,
        };
        assert!(
            engine
                .execute_started_session_effect(&read_started, &lease, &CancellationToken::new(),)
                .await
                .unwrap()
                .success
        );
        let completion_descriptor = read_started.authority.clone();
        let mut missing_turn = read_started.clone();
        missing_turn.snapshot.active_turn_id = None;
        assert!(matches!(
            engine
                .execute_started_session_effect(
                    &missing_turn,
                    &lease,
                    &CancellationToken::new(),
                )
                .await,
            Err(SessionEffectExecutionError::Uncertain(message))
                if message.contains("started run is missing")
        ));
        let mut stale_digest = read_started;
        stale_digest.operation_digest = "stale".into();
        assert!(matches!(
            engine
                .execute_started_session_effect(
                    &stale_digest,
                    &lease,
                    &CancellationToken::new(),
                )
                .await,
            Err(SessionEffectExecutionError::Uncertain(message))
                if message.contains("exact operation digest")
        ));

        let prepared = engine
            .prepare_session_effect(
                SessionEffectRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: snapshot.session_revision,
                    expected_turn_revision: turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "worker:prepare-read".into(),
                    authority: completion_descriptor,
                },
                &lease,
                12,
            )
            .unwrap();
        assert_eq!(
            engine.session_effect_digest("effect-read_file").unwrap(),
            prepared.operation_digest
        );
        let read_effect_id: latte_core::EffectId = "effect-read_file".parse().unwrap();
        let started = engine
            .start_session_effect(
                SessionEffectStartRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: prepared.snapshot.session_revision,
                    expected_turn_revision: prepared.snapshot.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "worker:start-read".into(),
                    effect_id: read_effect_id.clone(),
                },
                prepared.operation_digest,
                &lease,
                13,
            )
            .unwrap();
        let value = engine
            .execute_started_session_effect(&started, &lease, &CancellationToken::new())
            .await
            .unwrap();
        let verification = ProcessOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            termination: ProcessTermination::Exited,
        };
        let observed = engine
            .observe_session_effect(
                &started,
                "worker:observe-read".into(),
                latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                value,
                &lease,
                14,
            )
            .unwrap();
        let observed_revision = observed.snapshot.turns[0].turn_revision;
        engine
            .record_session_verification(
                turn_id,
                observed_revision,
                &read_effect_id,
                &verification,
                &lease,
                15,
            )
            .unwrap();
        let completed = engine
            .complete_session_verified(
                &observed.snapshot,
                "verified worker".into(),
                read_effect_id,
                &lease,
                16,
            )
            .unwrap();
        assert_eq!(completed.lifecycle, latte_core::SessionLifecycle::Ready);
        assert_eq!(engine.list_sessions().unwrap()[0], completed);
        assert_eq!(
            engine.session_snapshot_v2(session_id, None, 100).unwrap(),
            completed
        );
        let follow_up_run = TurnId::from_uuid(ids.next_uuid_v7());
        let follow_up = engine
            .create_session_follow_up_v2(
                session_id,
                follow_up_run,
                completed.session_revision,
                "follow up",
                17,
            )
            .unwrap();
        assert_eq!(follow_up.active_turn_id, Some(follow_up_run));
    }

    // -- Pure helper coverage ------------------------------------------------

    #[test]
    fn manifest_map_digest_is_stable_and_hex() {
        let mut map = std::collections::BTreeMap::new();
        map.insert("a".into(), "1".into());
        map.insert("b".into(), "2".into());
        let digest = manifest_map_digest(&map).unwrap();
        assert_eq!(digest.len(), 64);
        assert!(digest.chars().all(|c| c.is_ascii_hexdigit()));
        // Same input → same digest.
        assert_eq!(manifest_map_digest(&map).unwrap(), digest);
    }

    #[test]
    fn resolve_git_common_dir_handles_dir_file_and_missing() {
        // No .git at all.
        let tmp = tempfile::tempdir().unwrap();
        assert!(resolve_git_common_dir(tmp.path()).is_none());

        // .git is a directory (non-worktree checkout).
        let dot_git = tmp.path().join(".git");
        std::fs::create_dir_all(&dot_git).unwrap();
        let resolved = resolve_git_common_dir(tmp.path()).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&dot_git).unwrap());

        // .git is a file (worktree checkout) without commondir.
        let tmp2 = tempfile::tempdir().unwrap();
        let git_dir = tmp2.path().join("real-git-dir");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(
            tmp2.path().join(".git"),
            format!("gitdir: {}", git_dir.display()),
        )
        .unwrap();
        let resolved = resolve_git_common_dir(tmp2.path()).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&git_dir).unwrap());

        // .git file with commondir (linked worktree).
        let tmp3 = tempfile::tempdir().unwrap();
        let common_dir = tmp3.path().join("common");
        let wt_git_dir = tmp3.path().join("wt-git");
        std::fs::create_dir_all(&common_dir).unwrap();
        std::fs::create_dir_all(&wt_git_dir).unwrap();
        std::fs::write(
            wt_git_dir.join("commondir"),
            std::fs::canonicalize(&common_dir)
                .unwrap()
                .to_string_lossy()
                .as_ref(),
        )
        .unwrap();
        std::fs::write(
            tmp3.path().join(".git"),
            format!("gitdir: {}", wt_git_dir.display()),
        )
        .unwrap();
        let resolved = resolve_git_common_dir(tmp3.path()).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&common_dir).unwrap());
    }

    #[test]
    fn summary_text_strips_control_chars_and_truncates() {
        assert_eq!(summary_text("hello"), "hello");
        assert_eq!(summary_text("hello\nworld"), "helloworld");
        assert_eq!(summary_text(""), "[unspecified]");
        assert_eq!(summary_text("\n\t\r"), "[unspecified]");
        // Truncation at PERMISSION_SUMMARY_CAP.
        let long = "a".repeat(PERMISSION_SUMMARY_CAP + 10);
        let result = summary_text(&long);
        assert!(result.ends_with('…'));
        assert!(result.len() <= PERMISSION_SUMMARY_CAP + 3); // cap + ellipsis
    }

    #[test]
    fn input_string_uses_fallback_when_key_absent() {
        let input = serde_json::json!({"present": "value"});
        assert_eq!(input_string(&input, "present", "fallback"), "value");
        assert_eq!(input_string(&input, "absent", "fallback"), "fallback");
    }

    #[test]
    fn summary_argv_redacts_sensitive_keys() {
        assert_eq!(summary_argv("normal=value"), "normal=value");
        assert_eq!(summary_argv("no-equals-sign"), "no-equals-sign");
        assert_eq!(summary_argv("secret=topsecret"), "secret=[REDACTED]");
        assert_eq!(summary_argv("API_KEY=abc123"), "API_KEY=[REDACTED]");
        assert_eq!(summary_argv("password=hunter2"), "password=[REDACTED]");
        assert_eq!(
            summary_argv("authorization=Bearer xyz"),
            "authorization=[REDACTED]"
        );
        assert_eq!(summary_argv("credential=creds"), "credential=[REDACTED]");
        assert_eq!(summary_argv("token=abc"), "token=[REDACTED]");
    }

    #[test]
    fn turn_revision_returns_none_without_active_run() {
        // The None branch: no active turn → None.
        let snapshot = SessionSnapshot {
            session_id: SessionId::from_uuid(SystemIdSource::default().next_uuid_v7()),
            session_revision: 0,
            sequence: 0,
            lifecycle: latte_core::SessionLifecycle::Ready,
            permission_mode: latte_core::PermissionMode::Ask,
            permission_mode_version: 0,
            binding: SessionProviderBinding {
                binding_version: 2,
                provider_name: String::new(),
                provider_type: String::new(),
                protocol: String::new(),
                model: String::new(),
                config_fingerprint: String::new(),
                tools_fingerprint: String::new(),
                aliases: std::collections::BTreeMap::default(),
                credential_ref_id: String::new(),
                data_scope_id: String::new(),
                credential_generation: 0,
            },
            latest_turn_id: None,
            active_turn_id: None,
            pending: None,
            turns: vec![],
            transcript: TranscriptPage {
                entries: vec![],
                next_after: None,
                has_more: false,
            },
            focus: None,
        };
        assert!(turn_revision(&snapshot, "effect-1").is_none());
    }

    #[test]
    fn tool_storage_maps_error_to_input() {
        let error = StorageError::InvalidData("test error".into());
        let mapped = tool_storage(error);
        match mapped {
            ToolError::Input(msg) => assert!(msg.contains("test error")),
            other => panic!("expected ToolError::Input, got {other:?}"),
        }
    }

    // -- Additional coverage for engine error branches ---------------------

    #[test]
    fn reissue_tool_permission_rebinds_ask_approval_and_rejects_non_ask() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "old").unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 100).unwrap();
        let hash = engine
            .execute_tool(
                run,
                &lease,
                3,
                &ToolInvocation {
                    name: "read_file",
                    input: &json!({"path":"a.txt"}),
                    turn_revision: 0,
                    effect_id: "read-for-hash",
                    attempt: 1,
                    precondition: None,
                    timeout_ms: 0,
                    output_cap: 1024,
                    approval_digest: None,
                    lease_owner: &lease.owner,
                    lease_token: lease.fencing_token,
                },
            )
            .unwrap()
            .value["sha256"]
            .as_str()
            .unwrap()
            .to_owned();
        let write_input = json!({"path":"a.txt","content":"new"});
        let ask = ToolInvocation {
            name: "write_file",
            input: &write_input,
            turn_revision: 0,
            effect_id: "write-reissue",
            attempt: 1,
            precondition: Some(&hash),
            timeout_ms: 0,
            output_cap: 1024,
            approval_digest: None,
            lease_owner: &lease.owner,
            lease_token: lease.fencing_token,
        };
        let digest = match engine.execute_tool(run, &lease, 4, &ask).unwrap_err() {
            ToolError::PermissionRequired { digest, .. } => digest,
            other => panic!("{other}"),
        };
        // Acquire a new lease after the old one expires (new fencing token).
        let renewed = engine.acquire_lease("owner", 200, 100).unwrap();
        assert_ne!(renewed.fencing_token, lease.fencing_token);
        let new_digest = engine
            .reissue_tool_permission(
                "write-reissue",
                run,
                &renewed,
                201,
                &ToolInvocation {
                    effect_id: "write-reissue-2",
                    ..ask
                },
            )
            .unwrap();
        // The digest is rebound to the new invocation: it is a fresh 64-char
        // hex digest computed from the new effect_id and lease token, so it
        // must not equal the original approval digest.
        assert_ne!(new_digest, digest);
        assert_eq!(new_digest.len(), 64);
        assert!(new_digest.chars().all(|c| c.is_ascii_hexdigit()));
        // Non-ask tools (read_file is Allow) cannot be reissued.
        assert!(matches!(
            engine.reissue_tool_permission(
                "write-reissue-2",
                run,
                &renewed,
                202,
                &ToolInvocation {
                    name: "read_file",
                    input: &json!({"path":"a.txt"}),
                    turn_revision: 0,
                    effect_id: "read-reissue",
                    attempt: 1,
                    precondition: None,
                    timeout_ms: 0,
                    output_cap: 1024,
                    approval_digest: None,
                    lease_owner: &renewed.owner,
                    lease_token: renewed.fencing_token,
                },
            ),
            Err(ToolError::Input(_))
        ));
    }

    #[test]
    fn execute_tool_rejects_lease_mismatch_and_wrong_digest() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "old").unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 10_000).unwrap();
        // Lease owner mismatch → InvalidApproval.
        assert!(matches!(
            engine.execute_tool(
                run,
                &lease,
                3,
                &ToolInvocation {
                    name: "read_file",
                    input: &json!({"path":"a.txt"}),
                    turn_revision: 0,
                    effect_id: "read-mismatch",
                    attempt: 1,
                    precondition: None,
                    timeout_ms: 0,
                    output_cap: 1024,
                    approval_digest: None,
                    lease_owner: "wrong-owner",
                    lease_token: lease.fencing_token,
                },
            ),
            Err(ToolError::InvalidApproval)
        ));
        // Prepare an Ask operation, then approve with a wrong digest.
        let hash = engine
            .execute_tool(
                run,
                &lease,
                4,
                &ToolInvocation {
                    name: "read_file",
                    input: &json!({"path":"a.txt"}),
                    turn_revision: 0,
                    effect_id: "read-for-hash-2",
                    attempt: 1,
                    precondition: None,
                    timeout_ms: 0,
                    output_cap: 1024,
                    approval_digest: None,
                    lease_owner: &lease.owner,
                    lease_token: lease.fencing_token,
                },
            )
            .unwrap()
            .value["sha256"]
            .as_str()
            .unwrap()
            .to_owned();
        let write_input = json!({"path":"a.txt","content":"new"});
        let ask = ToolInvocation {
            name: "write_file",
            input: &write_input,
            turn_revision: 0,
            effect_id: "write-wrong-digest",
            attempt: 1,
            precondition: Some(&hash),
            timeout_ms: 0,
            output_cap: 1024,
            approval_digest: None,
            lease_owner: &lease.owner,
            lease_token: lease.fencing_token,
        };
        let digest = match engine.execute_tool(run, &lease, 5, &ask).unwrap_err() {
            ToolError::PermissionRequired { digest, .. } => digest,
            other => panic!("{other}"),
        };
        let mut bad_digest = digest.clone();
        bad_digest.push('x');
        assert!(matches!(
            engine.execute_tool(
                run,
                &lease,
                6,
                &ToolInvocation {
                    approval_digest: Some(&bad_digest),
                    ..ask
                },
            ),
            Err(ToolError::InvalidApproval)
        ));
    }

    #[test]
    fn execute_tool_finishes_effect_as_failed_on_stale_precondition() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "old").unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 10_000).unwrap();
        let hash = engine
            .execute_tool(
                run,
                &lease,
                3,
                &ToolInvocation {
                    name: "read_file",
                    input: &json!({"path":"a.txt"}),
                    turn_revision: 0,
                    effect_id: "read-for-stale",
                    attempt: 1,
                    precondition: None,
                    timeout_ms: 0,
                    output_cap: 1024,
                    approval_digest: None,
                    lease_owner: &lease.owner,
                    lease_token: lease.fencing_token,
                },
            )
            .unwrap()
            .value["sha256"]
            .as_str()
            .unwrap()
            .to_owned();
        let write_input = json!({"path":"a.txt","content":"new"});
        let ask = ToolInvocation {
            name: "write_file",
            input: &write_input,
            turn_revision: 0,
            effect_id: "write-stale",
            attempt: 1,
            precondition: Some(&hash),
            timeout_ms: 0,
            output_cap: 1024,
            approval_digest: None,
            lease_owner: &lease.owner,
            lease_token: lease.fencing_token,
        };
        let digest = match engine.execute_tool(run, &lease, 4, &ask).unwrap_err() {
            ToolError::PermissionRequired { digest, .. } => digest,
            other => panic!("{other}"),
        };
        // Mutate the file so the precondition hash is stale at execute time.
        std::fs::write(&file, "changed").unwrap();
        let approved = ToolInvocation {
            approval_digest: Some(&digest),
            ..ask
        };
        let result = engine.execute_tool(run, &lease, 5, &approved);
        assert!(matches!(result, Err(ToolError::Stale(_))));
        assert_eq!(
            engine.effect_status("write-stale").unwrap(),
            EffectStatus::ObservedFailed
        );
    }

    #[test]
    fn create_started_session_v2_snapshot_creates_and_replays() {
        let dir = tempfile::tempdir().unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let lease = engine.acquire_session_lease(session_id, 1, 10_000).unwrap();
        // First create via the snapshot convenience wrapper.
        let snapshot = engine
            .create_started_session_v2_snapshot(
                session_id,
                turn_id,
                test_session_binding(),
                "started snapshot",
                &lease,
                2,
                None,
            )
            .unwrap();
        assert_eq!(snapshot.session_id, session_id);
        assert_eq!(snapshot.active_turn_id, Some(turn_id));
        // A second session exercises the explicit command-id replay path.
        let session_id2 = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id2 = TurnId::from_uuid(ids.next_uuid_v7());
        let lease2 = engine
            .acquire_session_lease(session_id2, 3, 10_000)
            .unwrap();
        let command_id2 = latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7());
        let created = engine
            .create_started_session_v2(
                &command_id2,
                session_id2,
                turn_id2,
                test_session_binding(),
                "replay test",
                &lease2,
                4,
                None,
            )
            .unwrap();
        assert!(matches!(created, latte_core::CreateOutcome::Created(_)));
        // Replaying the same command id returns the same snapshot.
        let replayed = engine
            .create_started_session_v2(
                &command_id2,
                session_id2,
                turn_id2,
                test_session_binding(),
                "replay test",
                &lease2,
                5,
                None,
            )
            .unwrap();
        assert!(matches!(replayed, latte_core::CreateOutcome::Replayed(_)));
    }

    #[test]
    fn prepare_session_effect_rejects_invalid_descriptor_and_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let snapshot = engine
            .create_session_v2(
                session_id,
                turn_id,
                test_session_binding(),
                "prepare errors",
                1,
            )
            .unwrap();
        let lease = engine.acquire_session_lease(session_id, 2, 10_000).unwrap();
        let running = engine
            .commit_session_turn_update(
                SessionCommitRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: snapshot.session_revision,
                    expected_turn_revision: snapshot.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    request_id: None,
                    effect_id: None,
                    update: CommitSessionTurnUpdate::Start {
                        source_key: "test:start".into(),
                    },
                },
                &lease,
                3,
            )
            .unwrap()
            .snapshot;
        // Invalid authority (control char in tool name) → InvalidData.
        let invalid = EffectAuthority {
            name: "bad\nname".into(),
            ..descriptor("write_file", json!({"path":"x.txt","content":"y"}))
        };
        assert!(matches!(
            engine.prepare_session_effect(
                SessionEffectRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: running.session_revision,
                    expected_turn_revision: running.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "test:invalid".into(),
                    authority: invalid,
                },
                &lease,
                4,
            ),
            Err(StorageError::InvalidData(_))
        ));
        // Revision overflow → InvalidData.
        let valid = descriptor("write_file", json!({"path":"x.txt","content":"y"}));
        assert!(matches!(
            engine.prepare_session_effect(
                SessionEffectRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: running.session_revision,
                    expected_turn_revision: u64::MAX,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "test:overflow".into(),
                    authority: valid,
                },
                &lease,
                5,
            ),
            Err(StorageError::InvalidData(_))
        ));
    }

    #[test]
    fn start_session_effect_rejects_unknown_effect_and_digest_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("read.txt"), "read-value").unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let snapshot = engine
            .create_session_v2(
                session_id,
                turn_id,
                test_session_binding(),
                "start errors",
                1,
            )
            .unwrap();
        let lease = engine.acquire_session_lease(session_id, 2, 10_000).unwrap();
        let running = engine
            .commit_session_turn_update(
                SessionCommitRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: snapshot.session_revision,
                    expected_turn_revision: snapshot.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    request_id: None,
                    effect_id: None,
                    update: CommitSessionTurnUpdate::Start {
                        source_key: "test:start".into(),
                    },
                },
                &lease,
                3,
            )
            .unwrap()
            .snapshot;
        // Unknown effect → error from session_effect_canonical_descriptor.
        assert!(
            engine
                .start_session_effect(
                    SessionEffectStartRequest {
                        session_id,
                        turn_id,
                        expected_session_revision: running.session_revision,
                        expected_turn_revision: running.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        source_key: "test:unknown".into(),
                        effect_id: "effect-nonexistent".parse().unwrap(),
                    },
                    "digest".into(),
                    &lease,
                    4,
                )
                .is_err()
        );
        // Prepare a real effect, then start with a wrong digest.
        let desc = descriptor("read_file", json!({"path":"read.txt"}));
        let prepared = engine
            .prepare_session_effect(
                SessionEffectRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: running.session_revision,
                    expected_turn_revision: running.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "test:prepare".into(),
                    authority: desc.clone(),
                },
                &lease,
                5,
            )
            .unwrap();
        assert!(matches!(
            engine.start_session_effect(
                SessionEffectStartRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: prepared.snapshot.session_revision,
                    expected_turn_revision: prepared.snapshot.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "test:start-wrong".into(),
                    effect_id: desc.effect_id,
                },
                "wrong-digest".into(),
                &lease,
                6,
            ),
            Err(StorageError::InvalidData(_))
        ));
    }

    #[tokio::test]
    async fn execute_started_session_effect_rejects_wrong_lease_scope() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("read.txt"), "read-value").unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let snapshot = engine
            .create_session_v2(
                session_id,
                turn_id,
                test_session_binding(),
                "lease scope",
                1,
            )
            .unwrap();
        let lease = engine.acquire_session_lease(session_id, 2, 10_000).unwrap();
        let running = engine
            .commit_session_turn_update(
                SessionCommitRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: snapshot.session_revision,
                    expected_turn_revision: snapshot.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    request_id: None,
                    effect_id: None,
                    update: CommitSessionTurnUpdate::Start {
                        source_key: "test:start".into(),
                    },
                },
                &lease,
                3,
            )
            .unwrap()
            .snapshot;
        let desc = descriptor("read_file", json!({"path":"read.txt"}));
        let (_, digest) = engine
            .session_effect_policy_and_digest(
                session_id,
                &desc,
                running.turns[0].turn_revision,
                &lease,
            )
            .unwrap();
        let started = SessionEffectStarted {
            snapshot: running,
            view: EffectView::from_authority(&desc),
            operation_digest: digest,
            authority: desc,
        };
        // A runtime lease (wrong scope) → Uncertain error.
        let runtime_lease = engine.acquire_lease("other", 4, 10_000).unwrap();
        assert!(matches!(
                engine
                    .execute_started_session_effect(
                        &started,
                        &runtime_lease,
                        &CancellationToken::new(),
                    )
                    .await,
                Err(SessionEffectExecutionError::Uncertain(_))
            ));
    }

    #[test]
    fn engine_sync_session_conversation_rejects_unknown_session() {
        let dir = tempfile::tempdir().unwrap();
        let conversations = dir.path().join("sessions");
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .conversation_root(&conversations)
            .build()
            .unwrap();
        let unknown = SessionId::from_uuid(SystemIdSource::default().next_uuid_v7());
        assert!(matches!(
            engine.sync_session_conversation(unknown),
            Err(StorageError::SessionNotFound(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deny_waiting_permission_terminates_waiting_run() {
        let dir = tempfile::tempdir().unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 100).unwrap();
        let running = engine
            .apply_transition(run, 0, Transition::Start, 3, &lease)
            .unwrap();
        let argv = vec!["/usr/bin/env".into()];
        let env = std::collections::BTreeMap::new();
        let request = ProcessInvocation {
            argv: &argv,
            shell: None,
            cwd: ".",
            env: &env,
            timeout_ms: 1000,
            grace_ms: 10,
            stdout_cap: 1024,
            stderr_cap: 1024,
            turn_revision: running.revision + 2,
            effect_id: "deny-effect",
            attempt: 1,
            approval_digest: None,
            lease_owner: lease.owner(),
            lease_token: lease.fencing_token(),
        };
        let digest = match engine
            .execute_process(run, &lease, 4, &request, &CancellationToken::new())
            .await
            .unwrap_err()
        {
            ProcessError::PermissionRequired { digest } => digest,
            error => panic!("{error}"),
        };
        let waiting = engine
            .apply_transition(
                run,
                running.revision,
                Transition::RequestPermission(latte_core::PendingPermission {
                    request_id: "deny-effect".into(),
                    operation_digest: digest,
                    description: "allow".into(),
                }),
                5,
                &lease,
            )
            .unwrap();
        let denied = engine
            .deny_waiting_permission(run, waiting.revision, &lease, 6)
            .unwrap();
        assert_eq!(
            denied.failure.unwrap().code,
            latte_core::FailureCode::PermissionDenied
        );
    }

    #[test]
    fn list_sessions_returns_local_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let conversations = dir.path().join("sessions");
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .conversation_root(&conversations)
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        engine
            .create_session_v2(session_id, turn_id, test_session_binding(), "list test", 1)
            .unwrap();
        let all = engine.list_sessions().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].session_id, session_id);
        let local = engine
            .list_sessions_for_workspace(&engine.workspace_root)
            .unwrap();
        assert_eq!(local.len(), 1);
    }

    #[test]
    fn fork_session_v2_creates_ready_fork() {
        let dir = tempfile::tempdir().unwrap();
        let conversations = dir.path().join("sessions");
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .conversation_root(&conversations)
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        engine
            .create_session_v2(
                session_id,
                turn_id,
                test_session_binding(),
                "fork source",
                1,
            )
            .unwrap();
        let fork_id = SessionId::from_uuid(ids.next_uuid_v7());
        let forked = engine
            .fork_session_v2(session_id, fork_id, Some("forked title"), 2)
            .unwrap();
        assert_eq!(forked.session_id, fork_id);
        assert_eq!(forked.lifecycle, latte_core::SessionLifecycle::Ready);
    }

    #[test]
    fn acquire_run_lease_binds_legacy_scope() {
        let dir = tempfile::tempdir().unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_turn_lease(run, "owner", 2, 10_000).unwrap();
        assert_eq!(lease.scope, "runtime");
        assert_eq!(lease.owner, "owner");
    }

    #[test]
    fn rename_session_rejects_unknown_session() {
        let dir = tempfile::tempdir().unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let unknown = SessionId::from_uuid(SystemIdSource::default().next_uuid_v7());
        assert!(matches!(
            engine.rename_session_v2(unknown, "title"),
            Err(StorageError::SessionNotFound(_))
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn project_key_propagates_across_summaries_and_linked_git_worktrees() {
        let home = tempfile::tempdir().unwrap();
        let database = home.path().join("state.db");
        let conversations = home.path().join("sessions");

        let common_git = tempfile::tempdir().unwrap();
        let alpha_git = common_git.path().join("worktrees/wt-a");
        let beta_git = common_git.path().join("worktrees/wt-b");
        std::fs::create_dir_all(&alpha_git).unwrap();
        std::fs::create_dir_all(&beta_git).unwrap();
        std::fs::write(alpha_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(beta_git.join("commondir"), "../..\n").unwrap();

        let ws_a = tempfile::tempdir().unwrap();
        let ws_b = tempfile::tempdir().unwrap();
        std::fs::write(
            ws_a.path().join(".git"),
            format!("gitdir: {}\n", alpha_git.display()),
        )
        .unwrap();
        std::fs::write(
            ws_b.path().join(".git"),
            format!("gitdir: {}\n", beta_git.display()),
        )
        .unwrap();

        let engine_a = EngineBuilder::new()
            .workspace_root(ws_a.path())
            .database_path(&database)
            .conversation_root(&conversations)
            .build()
            .unwrap();
        let engine_b = EngineBuilder::new()
            .workspace_root(ws_b.path())
            .database_path(&database)
            .conversation_root(&conversations)
            .build()
            .unwrap();
        assert_eq!(engine_a.project_key(), engine_b.project_key());

        let ids = SystemIdSource::default();
        let sid_a = SessionId::from_uuid(ids.next_uuid_v7());
        engine_a
            .create_session_v2(
                sid_a,
                TurnId::from_uuid(ids.next_uuid_v7()),
                test_session_binding(),
                "worktree alpha task",
                10,
            )
            .unwrap();
        let sid_b = SessionId::from_uuid(ids.next_uuid_v7());
        engine_b
            .create_session_v2(
                sid_b,
                TurnId::from_uuid(ids.next_uuid_v7()),
                test_session_binding(),
                "worktree beta task",
                20,
            )
            .unwrap();

        let expected = Some(engine_a.project_key().clone());
        assert_eq!(
            engine_a.session_v2(sid_a).unwrap().unwrap().project_key,
            expected
        );
        assert_eq!(
            engine_a
                .rename_session_v2(sid_a, "worktree alpha renamed")
                .unwrap()
                .project_key,
            expected
        );
        assert_eq!(
            engine_a
                .list_session_summaries_for_workspace(&engine_a.workspace_root, 10)
                .unwrap()[0]
                .project_key,
            expected
        );
        assert_eq!(
            engine_a
                .find_sessions_by_exact_title_for_workspace(
                    &engine_a.workspace_root,
                    "worktree alpha renamed",
                    10
                )
                .unwrap()[0]
                .project_key,
            expected
        );
        assert_eq!(
            engine_a
                .find_sessions_by_exact_title_for_workspace_paged(
                    &engine_a.workspace_root,
                    "worktree alpha renamed",
                    None,
                    10
                )
                .unwrap()
                .items[0]
                .project_key,
            expected
        );
        assert_eq!(
            engine_a.search_sessions("renamed", 10).unwrap()[0].project_key,
            expected
        );
        assert_eq!(
            engine_b
                .search_sessions_paged("beta", None, 10)
                .unwrap()
                .items[0]
                .project_key,
            expected
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn materializing_two_phase_creation_cleans_up_on_jsonl_error_and_reconciles_startup() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let database = home.path().join("state.db");
        let conversations = home.path().join("sessions");
        let engine = EngineBuilder::new()
            .workspace_root(root.path())
            .database_path(&database)
            .conversation_root(&conversations)
            .build()
            .unwrap();
        let ids = SystemIdSource::default();

        // Obstruct <blocked_session>.jsonl with a directory so store.sync fails.
        let bucket_dir = std::fs::read_dir(&conversations)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let blocked_session = SessionId::from_uuid(ids.next_uuid_v7());
        let blocked_turn = TurnId::from_uuid(ids.next_uuid_v7());
        let blocked_path = bucket_dir.join(format!("{blocked_session}.jsonl"));
        std::fs::create_dir(&blocked_path).unwrap();

        let lease = engine
            .acquire_session_lease(blocked_session, 10, 10_000)
            .unwrap();
        let command_id = latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7());
        let err = engine
            .create_started_session_v2(
                &command_id,
                blocked_session,
                blocked_turn,
                test_session_binding(),
                "must fail jsonl sync",
                &lease,
                11,
                Some("src/main.rs"),
            )
            .unwrap_err();
        assert!(matches!(err, StorageError::InvalidData(_)));
        engine.release_lease(&lease).unwrap();
        std::fs::remove_dir(&blocked_path).unwrap();

        assert!(engine.session_v2(blocked_session).unwrap().is_none());
        assert!(matches!(
            engine.session_snapshot_v2(blocked_session, None, 10),
            Err(StorageError::SessionNotFound(_))
        ));
        assert!(matches!(
            engine.show(blocked_turn),
            Err(StorageError::TurnNotFound(_))
        ));

        // Seed three materializing rows directly:
        // 1. fileless unleased -> startup deletes it
        // 2. file-backed unleased -> startup promotes it preserving binding + focus
        // 3. live-leased -> startup leaves it untouched and hidden from discovery
        let fileless = SessionId::from_uuid(ids.next_uuid_v7());
        let fileless_lease = engine.acquire_session_lease(fileless, 20, 100).unwrap();
        engine
            .storage
            .begin_materializing_session_v2(
                &latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                fileless,
                TurnId::from_uuid(ids.next_uuid_v7()),
                &test_session_binding(),
                &engine.workspace_root,
                "fileless materializing",
                &fileless_lease,
                21,
                None,
            )
            .unwrap();
        engine.release_lease(&fileless_lease).unwrap();

        let promoted = SessionId::from_uuid(ids.next_uuid_v7());
        let promoted_turn = TurnId::from_uuid(ids.next_uuid_v7());
        let promoted_lease = engine.acquire_session_lease(promoted, 30, 100).unwrap();
        let mut custom_binding = test_session_binding();
        custom_binding.model = "preserved-model".into();
        let prepared = match engine
            .storage
            .begin_materializing_session_v2(
                &latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                promoted,
                promoted_turn,
                &custom_binding,
                &engine.workspace_root,
                "promoted materializing",
                &promoted_lease,
                31,
                Some("crates/lib.rs"),
            )
            .unwrap()
        {
            storage::BeginMaterializingOutcome::Prepared(prepared) => prepared,
            storage::BeginMaterializingOutcome::Replayed => unreachable!(),
        };
        engine
            .conversation_store
            .as_ref()
            .unwrap()
            .sync(promoted, 31, std::slice::from_ref(&prepared.user_entry))
            .unwrap();
        engine.release_lease(&promoted_lease).unwrap();

        let live = SessionId::from_uuid(ids.next_uuid_v7());
        let live_lease = engine
            .acquire_session_lease(live, wall_now_ms(), 3_600_000)
            .unwrap();
        engine
            .storage
            .begin_materializing_session_v2(
                &latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                live,
                TurnId::from_uuid(ids.next_uuid_v7()),
                &test_session_binding(),
                &engine.workspace_root,
                "in-flight materializing",
                &live_lease,
                wall_now_ms(),
                None,
            )
            .unwrap();

        // Before reopen, all materializing rows are invisible to queries.
        assert!(engine.list_sessions().unwrap().is_empty());
        assert!(
            engine
                .list_session_summaries_for_workspace(&engine.workspace_root, 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            engine
                .search_sessions("materializing", 10)
                .unwrap()
                .is_empty()
        );
        assert!(engine.session_v2(promoted).unwrap().is_none());
        assert!(matches!(
            engine.session_snapshot_tail_v2(promoted, 10),
            Err(StorageError::SessionNotFound(_))
        ));
        assert!(matches!(
            engine.session_snapshot_projection_v2(promoted, 10),
            Err(StorageError::SessionNotFound(_))
        ));
        drop(engine);

        let reopened = EngineBuilder::new()
            .workspace_root(root.path())
            .database_path(&database)
            .conversation_root(&conversations)
            .build()
            .unwrap();
        assert!(reopened.session_v2(fileless).unwrap().is_none());
        assert!(reopened.session_v2(live).unwrap().is_none());

        let promoted_snap = reopened.session_snapshot_v2(promoted, None, 10).unwrap();
        assert_eq!(promoted_snap.binding.model, "preserved-model");
        assert_eq!(promoted_snap.focus.as_deref(), Some("crates/lib.rs"));
        assert_eq!(
            promoted_snap.lifecycle,
            latte_core::SessionLifecycle::Interrupted
        );
        assert_eq!(promoted_snap.turns.len(), 1);
        assert_eq!(promoted_snap.turns[0].turn_id, promoted_turn);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn orphaned_jsonl_rebuilds_catalog_lifecycles_model_bindings_tool_rounds_and_fork_lineage() {
        let ws1 = tempfile::tempdir().unwrap();
        let ws2 = tempfile::tempdir().unwrap();
        std::fs::write(ws1.path().join("doc.txt"), "hello").unwrap();
        let home = tempfile::tempdir().unwrap();
        let database = home.path().join("state.db");
        let conversations = home.path().join("sessions");

        let engine1 = EngineBuilder::new()
            .workspace_root(ws1.path())
            .database_path(&database)
            .conversation_root(&conversations)
            .build()
            .unwrap();
        let engine2 = EngineBuilder::new()
            .workspace_root(ws2.path())
            .database_path(&database)
            .conversation_root(&conversations)
            .build()
            .unwrap();
        let ids = SystemIdSource::default();

        // 1. Completed session with 2 tool-call rounds, model switch, and two forks
        // (one whose parent survives, and one whose parent JSONL is removed).
        let completed_session = SessionId::from_uuid(ids.next_uuid_v7());
        let completed_turn = TurnId::from_uuid(ids.next_uuid_v7());
        let mut snap = engine1
            .create_session_v2(
                completed_session,
                completed_turn,
                test_session_binding(),
                "build complete history",
                10,
            )
            .unwrap();
        let lease = engine1
            .acquire_session_lease(completed_session, 11, 10_000)
            .unwrap();
        snap = engine1
            .commit_session_turn_update(
                SessionCommitRequest {
                    session_id: completed_session,
                    turn_id: completed_turn,
                    expected_session_revision: snap.session_revision,
                    expected_turn_revision: snap.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    request_id: None,
                    effect_id: None,
                    update: CommitSessionTurnUpdate::Start {
                        source_key: "c:start".into(),
                    },
                },
                &lease,
                12,
            )
            .unwrap()
            .snapshot;
        for round in [1_u64, 2] {
            snap = engine1
                .commit_session_turn_update(
                    SessionCommitRequest {
                        session_id: completed_session,
                        turn_id: completed_turn,
                        expected_session_revision: snap.session_revision,
                        expected_turn_revision: snap.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        request_id: None,
                        effect_id: None,
                        update: CommitSessionTurnUpdate::AppendTranscript {
                            source_key: format!("c:round:{round}"),
                            kind: latte_core::TranscriptKind::Assistant,
                            text: String::new(),
                            payload: Some(json!({
                                "round_id": round,
                                "tool_calls": [{"id": format!("call-{round}"), "name": "read_file", "input": {"path": "doc.txt"}}]
                            })),
                        },
                    },
                    &lease,
                    12 + round,
                )
                .unwrap()
                .snapshot;
        }
        snap = engine1
            .commit_session_turn_update(
                SessionCommitRequest {
                    session_id: completed_session,
                    turn_id: completed_turn,
                    expected_session_revision: snap.session_revision,
                    expected_turn_revision: snap.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    request_id: None,
                    effect_id: None,
                    update: CommitSessionTurnUpdate::Complete {
                        source_key: "c:done".into(),
                        handoff: latte_core::Handoff {
                            summary: "completed cleanly".into(),
                            files_changed: vec![],
                            evidence: vec![],
                        },
                    },
                },
                &lease,
                20,
            )
            .unwrap()
            .snapshot;
        let _ = engine1.release_lease(&lease);
        let switch_lease = engine1
            .acquire_session_lease(completed_session, 21, 10_000)
            .unwrap();
        let mut switched_binding = test_session_binding();
        switched_binding.provider_name = "alt-provider".into();
        switched_binding.model = "alt-model".into();
        engine1
            .switch_session_binding_v2(
                completed_session,
                snap.session_revision,
                &switched_binding,
                &switch_lease,
                22,
            )
            .unwrap();
        engine1.release_lease(&switch_lease).unwrap();

        let fork_sid = SessionId::from_uuid(ids.next_uuid_v7());
        engine1
            .fork_session_v2(completed_session, fork_sid, Some("forked child"), 25)
            .unwrap();

        // Vanishing parent for orphan fork test.
        let vanishing_parent = SessionId::from_uuid(ids.next_uuid_v7());
        engine1
            .create_session_v2(
                vanishing_parent,
                TurnId::from_uuid(ids.next_uuid_v7()),
                test_session_binding(),
                "vanishing parent",
                30,
            )
            .unwrap();
        let orphan_fork = SessionId::from_uuid(ids.next_uuid_v7());
        engine1
            .fork_session_v2(vanishing_parent, orphan_fork, Some("orphan fork"), 31)
            .unwrap();

        // 2. PermissionDenied, Retryable failure, and Terminal failure sessions.
        let make_failed_session =
            |code: latte_core::FailureCode, retryability: latte_core::Retryability, now: u64| {
                let sid = SessionId::from_uuid(ids.next_uuid_v7());
                let tid = TurnId::from_uuid(ids.next_uuid_v7());
                let s = engine1
                    .create_session_v2(sid, tid, test_session_binding(), "failure case", now)
                    .unwrap();
                let l = engine1.acquire_session_lease(sid, now + 1, 10_000).unwrap();
                let s = engine1
                    .commit_session_turn_update(
                        SessionCommitRequest {
                            session_id: sid,
                            turn_id: tid,
                            expected_session_revision: s.session_revision,
                            expected_turn_revision: s.turns[0].turn_revision,
                            command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                            request_id: None,
                            effect_id: None,
                            update: CommitSessionTurnUpdate::Start {
                                source_key: "f:start".into(),
                            },
                        },
                        &l,
                        now + 2,
                    )
                    .unwrap()
                    .snapshot;
                engine1
                    .commit_session_turn_update(
                        SessionCommitRequest {
                            session_id: sid,
                            turn_id: tid,
                            expected_session_revision: s.session_revision,
                            expected_turn_revision: s.turns[0].turn_revision,
                            command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                            request_id: None,
                            effect_id: None,
                            update: CommitSessionTurnUpdate::Fail {
                                source_key: "f:fail".into(),
                                failure: latte_core::TurnFailure {
                                    code,
                                    message: "boom".into(),
                                    retryability,
                                },
                            },
                        },
                        &l,
                        now + 3,
                    )
                    .unwrap();
                let _ = engine1.release_lease(&l);
                sid
            };
        let denied_sid = {
            let sid = SessionId::from_uuid(ids.next_uuid_v7());
            let tid = TurnId::from_uuid(ids.next_uuid_v7());
            let s = engine1
                .create_session_v2(sid, tid, test_session_binding(), "denied case", 40)
                .unwrap();
            let l = engine1.acquire_session_lease(sid, 41, 10_000).unwrap();
            let s = engine1
                .commit_session_turn_update(
                    SessionCommitRequest {
                        session_id: sid,
                        turn_id: tid,
                        expected_session_revision: s.session_revision,
                        expected_turn_revision: s.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        request_id: None,
                        effect_id: None,
                        update: CommitSessionTurnUpdate::Start {
                            source_key: "d:start".into(),
                        },
                    },
                    &l,
                    42,
                )
                .unwrap()
                .snapshot;
            let prep = engine1
                .prepare_session_effect(
                    SessionEffectRequest {
                        session_id: sid,
                        turn_id: tid,
                        expected_session_revision: s.session_revision,
                        expected_turn_revision: s.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        source_key: "d:prep".into(),
                        authority: EffectAuthority {
                            effect_id: "d-eff".parse().unwrap(),
                            tool_call_id: "d-call".into(),
                            name: "write_file".into(),
                            input: json!({"path": "out.txt", "content": "x", "create_intent": true}),
                            attempt: 1,
                        },
                    },
                    &l,
                    43,
                )
                .unwrap();
            engine1
                .resolve_session_effect_permission(
                    sid,
                    tid,
                    prep.snapshot.session_revision,
                    prep.snapshot.turns[0].turn_revision,
                    "d-eff".into(),
                    "d:deny".into(),
                    false,
                    latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    &l,
                    44,
                )
                .unwrap();
            let _ = engine1.release_lease(&l);
            sid
        };
        let retryable_sid = make_failed_session(
            latte_core::FailureCode::RuntimeFailed,
            latte_core::Retryability::Retryable,
            50,
        );
        let terminal_sid = make_failed_session(
            latte_core::FailureCode::RuntimeFailed,
            latte_core::Retryability::Terminal,
            60,
        );

        // 3. ReconciliationRequired session (tool started in JSONL without observation).
        let recon_session = SessionId::from_uuid(ids.next_uuid_v7());
        let recon_turn = TurnId::from_uuid(ids.next_uuid_v7());
        let recon_effect = latte_core::EffectId::for_tool_call(
            recon_turn,
            latte_core::RoundId::from_u64(2),
            0,
            "call-u",
        )
        .unwrap();
        let s = engine1
            .create_session_v2(
                recon_session,
                recon_turn,
                test_session_binding(),
                "reconcile me",
                70,
            )
            .unwrap();
        let l = engine1
            .acquire_session_lease(recon_session, 71, 10_000)
            .unwrap();
        let s = engine1
            .commit_session_turn_update(
                SessionCommitRequest {
                    session_id: recon_session,
                    turn_id: recon_turn,
                    expected_session_revision: s.session_revision,
                    expected_turn_revision: s.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    request_id: None,
                    effect_id: None,
                    update: CommitSessionTurnUpdate::Start {
                        source_key: "r:start".into(),
                    },
                },
                &l,
                72,
            )
            .unwrap()
            .snapshot;
        let auth = EffectAuthority {
            effect_id: recon_effect.clone(),
            tool_call_id: "call-u".into(),
            name: "read_file".into(),
            input: json!({"path": "doc.txt"}),
            attempt: 1,
        };
        let prep = engine1
            .prepare_session_effect(
                SessionEffectRequest {
                    session_id: recon_session,
                    turn_id: recon_turn,
                    expected_session_revision: s.session_revision,
                    expected_turn_revision: s.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "r:prep".into(),
                    authority: auth,
                },
                &l,
                73,
            )
            .unwrap();
        engine1
            .start_session_effect(
                SessionEffectStartRequest {
                    session_id: recon_session,
                    turn_id: recon_turn,
                    expected_session_revision: prep.snapshot.session_revision,
                    expected_turn_revision: prep.snapshot.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "r:start-eff".into(),
                    effect_id: recon_effect.clone(),
                },
                prep.operation_digest,
                &l,
                74,
            )
            .unwrap();
        engine1.release_lease(&l).unwrap();

        // 4. Second workspace session (interrupted).
        let ws2_sid = SessionId::from_uuid(ids.next_uuid_v7());
        engine2
            .create_session_v2(
                ws2_sid,
                TurnId::from_uuid(ids.next_uuid_v7()),
                test_session_binding(),
                "second workspace orphan",
                80,
            )
            .unwrap();

        // Remove vanishing_parent.jsonl, then wipe state.db* completely.
        let ws1_bucket = engine1
            .conversation_store
            .as_ref()
            .unwrap()
            .workspace_dir_for_test();
        std::fs::remove_file(ws1_bucket.join(format!("{vanishing_parent}.jsonl"))).unwrap();
        drop(engine1);
        drop(engine2);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(home.path().join(format!("state.db{suffix}")));
        }

        // Rebuild ws1 + register ws2 on fresh state.db.
        let rebuilt1 = EngineBuilder::new()
            .workspace_root(ws1.path())
            .database_path(&database)
            .conversation_root(&conversations)
            .build()
            .unwrap();
        let rebuilt2 = EngineBuilder::new()
            .workspace_root(ws2.path())
            .database_path(&database)
            .conversation_root(&conversations)
            .build()
            .unwrap();

        let completed_rebuilt = rebuilt1
            .session_snapshot_v2(completed_session, None, 50)
            .unwrap();
        assert_eq!(
            completed_rebuilt.lifecycle,
            latte_core::SessionLifecycle::Ready
        );
        assert_eq!(completed_rebuilt.binding.provider_name, "alt-provider");
        assert_eq!(completed_rebuilt.binding.model, "alt-model");
        assert_eq!(
            completed_rebuilt.binding.credential_ref_id,
            "recovered:unbound"
        );
        assert_eq!(
            rebuilt1
                .session_turn_tool_round_count(completed_turn)
                .unwrap(),
            2
        );

        let fork_summary = rebuilt1.session_v2(fork_sid).unwrap().unwrap();
        assert_eq!(fork_summary.parent_session_id, Some(completed_session));
        let orphan_fork_summary = rebuilt1.session_v2(orphan_fork).unwrap().unwrap();
        assert_eq!(orphan_fork_summary.parent_session_id, None);

        let denied_rebuilt = rebuilt1.session_snapshot_v2(denied_sid, None, 20).unwrap();
        assert_eq!(
            denied_rebuilt.lifecycle,
            latte_core::SessionLifecycle::Ready
        );
        assert_eq!(
            denied_rebuilt.turns[0].failure_code,
            Some(latte_core::FailureCode::PermissionDenied)
        );

        let retryable_rebuilt = rebuilt1
            .session_snapshot_v2(retryable_sid, None, 20)
            .unwrap();
        assert_eq!(
            retryable_rebuilt.lifecycle,
            latte_core::SessionLifecycle::Ready
        );

        let terminal_rebuilt = rebuilt1
            .session_snapshot_v2(terminal_sid, None, 20)
            .unwrap();
        assert_eq!(
            terminal_rebuilt.lifecycle,
            latte_core::SessionLifecycle::Failed
        );

        let recon_rebuilt = rebuilt1
            .session_snapshot_v2(recon_session, None, 20)
            .unwrap();
        assert_eq!(
            recon_rebuilt.lifecycle,
            latte_core::SessionLifecycle::ReconciliationRequired
        );
        assert_eq!(
            rebuilt1.effect_status(recon_effect.as_str()).unwrap(),
            EffectStatus::Unknown
        );
        let recon_lease = rebuilt1
            .acquire_session_lease(recon_session, 90, 10_000)
            .unwrap();
        let reconciled = rebuilt1
            .reconcile_session_effect_unknown(
                recon_session,
                recon_turn,
                recon_rebuilt.session_revision,
                recon_rebuilt.turns[0].turn_revision,
                recon_effect,
                "r:reconcile".into(),
                latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                &recon_lease,
                91,
            )
            .unwrap();
        assert_eq!(reconciled.lifecycle, latte_core::SessionLifecycle::Failed);

        let ws2_rebuilt = rebuilt2.session_snapshot_v2(ws2_sid, None, 20).unwrap();
        assert_eq!(
            ws2_rebuilt.lifecycle,
            latte_core::SessionLifecycle::Interrupted
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn missing_observed_tool_result_repairs_deterministically_without_reexecution() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("secret.txt"),
            "hello sk-live-secret-token-1234567890",
        )
        .unwrap();
        let home = tempfile::tempdir().unwrap();
        let database = home.path().join("state.db");
        let conversations = home.path().join("sessions");
        let engine = EngineBuilder::new()
            .workspace_root(root.path())
            .database_path(&database)
            .conversation_root(&conversations)
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let mut snap = engine
            .create_session_v2(
                session_id,
                turn_id,
                test_session_binding(),
                "repair missing tool result",
                10,
            )
            .unwrap();
        let lease = engine
            .acquire_session_lease(session_id, 11, 60_000)
            .unwrap();
        snap = engine
            .commit_session_turn_update(
                SessionCommitRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: snap.session_revision,
                    expected_turn_revision: snap.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    request_id: None,
                    effect_id: None,
                    update: CommitSessionTurnUpdate::Start {
                        source_key: "m:start".into(),
                    },
                },
                &lease,
                12,
            )
            .unwrap()
            .snapshot;

        // Round 1 (ObservedSuccess) and Round 2 (ObservedFailed, with >256-byte EffectId + reused tool_call_id).
        let eid1: latte_core::EffectId = "eff-round-1".parse().unwrap();
        let eid2: latte_core::EffectId =
            format!("eff-round-2-{}", "x".repeat(300)).parse().unwrap();
        for (idx, eid, succeed) in [(1_u64, eid1.clone(), true), (2_u64, eid2.clone(), false)] {
            let auth = EffectAuthority {
                effect_id: eid.clone(),
                tool_call_id: "call-dup".into(),
                name: "read_file".into(),
                input: json!({"path": "secret.txt"}),
                attempt: 1,
            };
            let prep = engine
                .prepare_session_effect(
                    SessionEffectRequest {
                        session_id,
                        turn_id,
                        expected_session_revision: snap.session_revision,
                        expected_turn_revision: snap.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        source_key: format!("m:prep:{idx}"),
                        authority: auth,
                    },
                    &lease,
                    20 + idx,
                )
                .unwrap();
            let started = engine
                .start_session_effect(
                    SessionEffectStartRequest {
                        session_id,
                        turn_id,
                        expected_session_revision: prep.snapshot.session_revision,
                        expected_turn_revision: prep.snapshot.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        source_key: format!("m:start:{idx}"),
                        effect_id: eid,
                    },
                    prep.operation_digest,
                    &lease,
                    30 + idx,
                )
                .unwrap();
            let value = if succeed {
                engine
                    .execute_started_session_effect(&started, &lease, &CancellationToken::new())
                    .await
                    .unwrap()
            } else {
                SessionEffectObservedValue {
                    success: false,
                    result: "certified failure sk-live-secret-token-1234567890".into(),
                    payload: Some(json!({"error": "certified failure"})),
                }
            };
            snap = engine
                .observe_session_effect(
                    &started,
                    format!("m:obs:{idx}"),
                    latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    value,
                    &lease,
                    40 + idx,
                )
                .unwrap()
                .snapshot;
        }

        // Also prepare & deny an Ask effect so SQLite has a non-executed `observed_failed` row
        // (`denied_before_start`), proving repair never invents a ToolResult for it.
        let denied_eid: latte_core::EffectId = "eff-denied".parse().unwrap();
        let ask_prep = engine
            .prepare_session_effect(
                SessionEffectRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: snap.session_revision,
                    expected_turn_revision: snap.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "m:ask-prep".into(),
                    authority: EffectAuthority {
                        effect_id: denied_eid,
                        tool_call_id: "call-denied".into(),
                        name: "write_file".into(),
                        input: json!({"path": "never.txt", "content": "x", "create_intent": true}),
                        attempt: 1,
                    },
                },
                &lease,
                50,
            )
            .unwrap();
        engine
            .resolve_session_effect_permission(
                session_id,
                turn_id,
                ask_prep.snapshot.session_revision,
                ask_prep.snapshot.turns[0].turn_revision,
                "eff-denied".into(),
                "m:ask-deny".into(),
                false,
                latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                &lease,
                51,
            )
            .unwrap();
        let _ = engine.release_lease(&lease);

        // Delete secret.txt so re-execution would fail, and drop both tool_result lines from JSONL.
        std::fs::remove_file(root.path().join("secret.txt")).unwrap();
        let bucket = engine
            .conversation_store
            .as_ref()
            .unwrap()
            .workspace_dir_for_test();
        let jsonl_path = bucket.join(format!("{session_id}.jsonl"));
        let mut filtered = std::fs::read_to_string(&jsonl_path)
            .unwrap()
            .lines()
            .filter(|line| !line.contains("\"kind\":\"tool_result\""))
            .collect::<Vec<_>>()
            .join("\n");
        filtered.push('\n');
        std::fs::write(&jsonl_path, filtered).unwrap();

        // While a live lease is held on the session, repair defers cleanly.
        let live = engine
            .acquire_session_lease(session_id, wall_now_ms(), 60_000)
            .unwrap();
        let during_lease = engine.session_snapshot_v2(session_id, None, 50).unwrap();
        assert!(
            during_lease
                .transcript
                .entries
                .iter()
                .all(|e| e.kind != latte_core::TranscriptKind::ToolResult)
        );
        engine.release_lease(&live).unwrap();

        // Once unleased, reading repairs both observed tool results deterministically, redacting secrets,
        // skipping `call-denied`, and staying idempotent across repeat reads.
        let repaired1 = engine.session_snapshot_v2(session_id, None, 50).unwrap();
        let repaired2 = engine.session_snapshot_v2(session_id, None, 50).unwrap();
        assert_eq!(repaired1.transcript.entries, repaired2.transcript.entries);

        let tool_results: Vec<_> = repaired1
            .transcript
            .entries
            .iter()
            .filter(|e| e.kind == latte_core::TranscriptKind::ToolResult)
            .collect();
        assert_eq!(tool_results.len(), 2);
        assert!(tool_results[0].source_key.starts_with("repair:effect:"));
        assert!(
            tool_results[1]
                .source_key
                .starts_with("repair:effect:sha256:")
        );
        assert!(!tool_results[0].text.contains("sk-live-secret-token"));
        assert!(tool_results[0].text.contains("[REDACTED]"));
        assert!(
            tool_results[0]
                .payload
                .as_ref()
                .unwrap()
                .get("error")
                .is_none()
        );
        assert_eq!(
            tool_results[0].payload.as_ref().unwrap()["repaired_from_observation"],
            true
        );
        assert_eq!(
            tool_results[1].payload.as_ref().unwrap()["error"],
            "certified failure"
        );

        // Subsequent follow-up turn advances cleanly above the repaired JSONL sequence floor.
        let follow_up = engine
            .create_session_follow_up_v2(
                session_id,
                TurnId::from_uuid(ids.next_uuid_v7()),
                repaired2.session_revision,
                "continue after repair",
                60,
            )
            .unwrap();
        assert_eq!(
            follow_up.transcript.entries.last().unwrap().text,
            "continue after repair"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn prepare_or_reject_permission_modes_and_zero_scan_changed_files_survive_external_symlinks()
     {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "external").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), dir.path().join("references")).unwrap();

        let ids = SystemIdSource::default();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .permission_mode(latte_core::PermissionMode::Ask)
            .require_verification(true)
            .build()
            .unwrap();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let created = engine
            .create_session_v2(
                session_id,
                turn_id,
                test_session_binding(),
                "test external symlink + modes",
                1,
            )
            .unwrap();
        let lease = engine.acquire_session_lease(session_id, 1, 60_000).unwrap();
        let started_snapshot = engine
            .commit_session_turn_update(
                SessionCommitRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: created.session_revision,
                    expected_turn_revision: created.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    request_id: None,
                    effect_id: None,
                    update: CommitSessionTurnUpdate::Start {
                        source_key: "start-modes-test".into(),
                    },
                },
                &lease,
                1,
            )
            .unwrap()
            .snapshot;
        assert_eq!(
            engine.session_permission_mode(session_id),
            latte_core::PermissionMode::Ask
        );

        // Missing path is rejected into a durable ToolResult without bricking the session.
        let missing_outcome = engine
            .prepare_or_reject_session_effect(
                SessionEffectRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: started_snapshot.session_revision,
                    expected_turn_revision: started_snapshot.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "reject-missing".into(),
                    authority: EffectAuthority {
                        effect_id: "effect-missing".parse().unwrap(),
                        tool_call_id: "call-missing".into(),
                        name: "read_file".into(),
                        input: json!({"path": "does-not-exist.rs"}),
                        attempt: 1,
                    },
                },
                &lease,
                2,
            )
            .unwrap();
        let after_reject = match missing_outcome {
            SessionEffectPrepareOutcome::Rejected {
                snapshot,
                error_json,
            } => {
                assert!(error_json.contains("error"));
                snapshot
            }
            SessionEffectPrepareOutcome::Prepared(_) => panic!("expected Rejected"),
        };

        // Switch session to AutoEdit: write_file becomes Allow (no Ask), creating nested parent dirs.
        engine
            .set_session_permission_mode_versioned_v2(
                session_id,
                latte_core::PermissionMode::AutoEdit,
                None,
            )
            .unwrap();
        assert_eq!(
            engine.session_permission_mode(session_id),
            latte_core::PermissionMode::AutoEdit
        );
        let write_outcome = engine
            .prepare_or_reject_session_effect(
                SessionEffectRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: after_reject.session_revision,
                    expected_turn_revision: after_reject.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "prep-write".into(),
                    authority: EffectAuthority {
                        effect_id: "effect-write-nested".parse().unwrap(),
                        tool_call_id: "call-write-nested".into(),
                        name: "write_file".into(),
                        input: json!({"path": "nested/dir/hello.rs", "content": "pub fn hi() {}\n"}),
                        attempt: 1,
                    },
                },
                &lease,
                3,
            )
            .unwrap();
        let prepared_write = match write_outcome {
            SessionEffectPrepareOutcome::Prepared(prepared) => {
                assert_eq!(prepared.policy, SessionEffectPolicy::Allow);
                prepared
            }
            SessionEffectPrepareOutcome::Rejected { .. } => panic!("expected Prepared"),
        };
        let started_write = engine
            .start_session_effect(
                SessionEffectStartRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: prepared_write.snapshot.session_revision,
                    expected_turn_revision: prepared_write.snapshot.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "start-write".into(),
                    effect_id: "effect-write-nested".parse().unwrap(),
                },
                prepared_write.operation_digest.clone(),
                &lease,
                4,
            )
            .unwrap();
        let write_val = engine
            .execute_started_session_effect(&started_write, &lease, &CancellationToken::new())
            .await
            .unwrap();
        assert!(write_val.success);
        let observed_write = engine
            .observe_session_effect(
                &started_write,
                "obs-write".into(),
                latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                write_val,
                &lease,
                5,
            )
            .unwrap();

        // Changed files reflect the exact engine-recorded mutation, and require_verification blocks unverified Complete.
        assert_eq!(
            engine.session_turn_changed_files(turn_id).unwrap(),
            vec!["nested/dir/hello.rs".to_owned()]
        );
        let unverified_err = engine
            .commit_session_turn_update(
                SessionCommitRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: observed_write.snapshot.session_revision,
                    expected_turn_revision: observed_write.snapshot.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    request_id: None,
                    effect_id: None,
                    update: CommitSessionTurnUpdate::Complete {
                        source_key: "unverified-complete".into(),
                        handoff: latte_core::Handoff {
                            summary: "done".into(),
                            files_changed: vec![],
                            evidence: vec![],
                        },
                    },
                },
                &lease,
                6,
            )
            .unwrap_err();
        assert!(
            unverified_err
                .to_string()
                .contains("use verified completion")
        );

        // FullAuto promotes process shell Ask -> Allow as well.
        engine
            .set_session_permission_mode_versioned_v2(
                session_id,
                latte_core::PermissionMode::FullAuto,
                None,
            )
            .unwrap();
        #[cfg(unix)]
        {
            let proc_outcome = engine
                .prepare_or_reject_session_effect(
                    SessionEffectRequest {
                        session_id,
                        turn_id,
                        expected_session_revision: observed_write.snapshot.session_revision,
                        expected_turn_revision: observed_write.snapshot.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        source_key: "prep-shell".into(),
                        authority: EffectAuthority {
                            effect_id: "effect-shell".parse().unwrap(),
                            tool_call_id: "call-shell".into(),
                            name: "process".into(),
                            input: json!({"shell": "echo ok"}),
                            attempt: 1,
                        },
                    },
                    &lease,
                    7,
                )
                .unwrap();
            match proc_outcome {
                SessionEffectPrepareOutcome::Prepared(prepared) => {
                    assert_eq!(prepared.policy, SessionEffectPolicy::Allow);
                }
                SessionEffectPrepareOutcome::Rejected { .. } => panic!("expected Prepared"),
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn v1_reissue_verification_unknown_effect_and_legacy_import_boundaries() {
        use std::collections::BTreeMap;
        use std::os::unix::fs::PermissionsExt;

        let empty_env = BTreeMap::new();
        let classify_argv = |argv: &[String]| {
            classify(&ProcessInvocation {
                argv,
                shell: None,
                cwd: ".",
                env: &empty_env,
                timeout_ms: 1_000,
                grace_ms: 50,
                stdout_cap: 1024,
                stderr_cap: 1024,
                turn_revision: 1,
                effect_id: "eff",
                attempt: 1,
                approval_digest: None,
                lease_owner: "o",
                lease_token: 1,
            })
        };
        let s = |items: &[&str]| items.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            classify_argv(&s(&["rm", "--recursive", "--force", "/"])),
            ProcessDecision::Deny
        );
        assert_eq!(
            classify_argv(&s(&["rm", "--no-preserve-root", "tmp"])),
            ProcessDecision::Deny
        );
        assert_eq!(
            classify_argv(&s(&["rm", "--", "-rf", "local_file"])),
            ProcessDecision::Ask
        );
        assert_eq!(classify_argv(&s(&["git"])), ProcessDecision::Ask);

        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("a.txt"), "hello\n").unwrap();
        let ro_dir = ws.path().join("ro");
        std::fs::create_dir_all(&ro_dir).unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let db_path = ws.path().join(".latte/state.db");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(ws.path())
            .database_path(&db_path)
            .build()
            .unwrap();
        let ids = latte_core::SystemIdSource::default();
        let tid = TurnId::from_uuid(ids.next_uuid_v7());
        engine.create_turn(tid, 1).unwrap();
        let old_lease = engine.acquire_turn_lease(tid, "owner-1", 2, 50).unwrap();
        let mut sub = engine.subscribe();
        assert!(sub.try_recv().unwrap().is_none());
        let running = engine
            .apply_transition(tid, 0, Transition::Start, 3, &old_lease)
            .unwrap();
        let _ = sub.recv().await.unwrap();
        let mut cur_rev = running.revision;

        let read_in = json!({"path": "a.txt"});
        let sha = engine
            .execute_tool(
                tid,
                &old_lease,
                4,
                &ToolInvocation {
                    name: "read_file",
                    input: &read_in,
                    turn_revision: cur_rev,
                    effect_id: "r1",
                    attempt: 1,
                    precondition: None,
                    timeout_ms: 0,
                    output_cap: 1024,
                    approval_digest: None,
                    lease_owner: old_lease.owner(),
                    lease_token: old_lease.fencing_token(),
                },
            )
            .unwrap()
            .value["sha256"]
            .as_str()
            .unwrap()
            .to_owned();

        let write_in = json!({"path": "a.txt", "content": "world\n"});
        let old_write = ToolInvocation {
            name: "write_file",
            input: &write_in,
            turn_revision: cur_rev + 2,
            effect_id: "old-w",
            attempt: 1,
            precondition: Some(&sha),
            timeout_ms: 0,
            output_cap: 1024,
            approval_digest: None,
            lease_owner: old_lease.owner(),
            lease_token: old_lease.fencing_token(),
        };
        assert!(matches!(
            engine.execute_tool(tid, &old_lease, 5, &old_write),
            Err(ToolError::PermissionRequired { .. })
        ));

        let echo_argv = s(&["/bin/echo", "reissued"]);
        let old_proc = ProcessInvocation {
            argv: &echo_argv,
            shell: None,
            cwd: ".",
            env: &empty_env,
            timeout_ms: 2_000,
            grace_ms: 50,
            stdout_cap: 1024,
            stderr_cap: 1024,
            turn_revision: cur_rev + 2,
            effect_id: "old-p",
            attempt: 1,
            approval_digest: None,
            lease_owner: old_lease.owner(),
            lease_token: old_lease.fencing_token(),
        };
        assert!(matches!(
            engine
                .execute_process(tid, &old_lease, 6, &old_proc, &CancellationToken::new())
                .await,
            Err(ProcessError::PermissionRequired { .. })
        ));

        let fresh = engine
            .acquire_turn_lease(tid, "owner-2", 100, 1_000)
            .unwrap();
        let fresh_write = ToolInvocation {
            effect_id: "fresh-w",
            attempt: 2,
            lease_owner: fresh.owner(),
            lease_token: fresh.fencing_token(),
            ..old_write
        };
        let w_digest = engine
            .reissue_tool_permission("old-w", tid, &fresh, 101, &fresh_write)
            .unwrap();
        assert!(!w_digest.is_empty());
        assert_eq!(
            engine.effect_status("old-w").unwrap(),
            EffectStatus::ObservedFailed
        );

        let fresh_proc = ProcessInvocation {
            effect_id: "fresh-p",
            attempt: 2,
            lease_owner: fresh.owner(),
            lease_token: fresh.fencing_token(),
            ..old_proc
        };
        let p_digest = engine
            .reissue_process_permission("old-p", tid, &fresh, 102, &fresh_proc)
            .unwrap();
        engine
            .apply_transition(
                tid,
                cur_rev,
                Transition::RequestPermission(latte_core::PendingPermission {
                    request_id: "req-p".into(),
                    operation_digest: p_digest.clone(),
                    description: "echo".into(),
                }),
                103,
                &fresh,
            )
            .unwrap();
        cur_rev = engine
            .apply_transition(
                tid,
                cur_rev + 1,
                Transition::ResolvePermission {
                    request_id: "req-p".into(),
                    allowed: true,
                },
                104,
                &fresh,
            )
            .unwrap()
            .revision;
        let approved_proc = ProcessInvocation {
            approval_digest: Some(&p_digest),
            turn_revision: cur_rev,
            ..fresh_proc
        };
        let proc_out = engine
            .execute_process(tid, &fresh, 105, &approved_proc, &CancellationToken::new())
            .await
            .unwrap();
        assert!(proc_out.command_succeeded());

        let ver_argv = s(&["/bin/pwd"]);
        let ver_out = engine
            .execute_verification(
                tid,
                cur_rev,
                &fresh,
                106,
                &ProcessInvocation {
                    argv: &ver_argv,
                    shell: None,
                    cwd: ".",
                    env: &empty_env,
                    timeout_ms: 2_000,
                    grace_ms: 50,
                    stdout_cap: 1024,
                    stderr_cap: 1024,
                    turn_revision: cur_rev,
                    effect_id: "ver-1",
                    attempt: 1,
                    approval_digest: None,
                    lease_owner: fresh.owner(),
                    lease_token: fresh.fencing_token(),
                },
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(ver_out.command_succeeded());

        let io_write_in = json!({"path": "ro/blocked.txt", "content": "x", "create_intent": true});
        let io_write_prep = ToolInvocation {
            name: "write_file",
            input: &io_write_in,
            turn_revision: cur_rev + 2,
            effect_id: "io-unk",
            attempt: 1,
            precondition: None,
            timeout_ms: 0,
            output_cap: 1024,
            approval_digest: None,
            lease_owner: fresh.owner(),
            lease_token: fresh.fencing_token(),
        };
        let Err(ToolError::PermissionRequired { digest: io_dig, .. }) =
            engine.execute_tool(tid, &fresh, 111, &io_write_prep)
        else {
            panic!("expected PermissionRequired");
        };
        engine
            .apply_transition(
                tid,
                cur_rev,
                Transition::RequestPermission(latte_core::PendingPermission {
                    request_id: "req-io".into(),
                    operation_digest: io_dig.clone(),
                    description: "write".into(),
                }),
                112,
                &fresh,
            )
            .unwrap();
        cur_rev = engine
            .apply_transition(
                tid,
                cur_rev + 1,
                Transition::ResolvePermission {
                    request_id: "req-io".into(),
                    allowed: true,
                },
                113,
                &fresh,
            )
            .unwrap()
            .revision;
        assert!(
            engine
                .execute_tool(
                    tid,
                    &fresh,
                    114,
                    &ToolInvocation {
                        approval_digest: Some(&io_dig),
                        turn_revision: cur_rev,
                        ..io_write_prep
                    }
                )
                .is_err()
        );
        assert_eq!(
            engine.unknown_effects_for_turn(tid).unwrap(),
            vec!["io-unk".to_owned()]
        );
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let legacy_src = tempfile::tempdir().unwrap();
        let legacy_db = legacy_src.path().join("legacy.db");
        let legacy_engine = EngineBuilder::new()
            .workspace_root(ws.path())
            .database_path(&legacy_db)
            .build()
            .unwrap();
        let leg_binding = latte_core::SessionProviderBinding {
            binding_version: 1,
            provider_name: "p".into(),
            provider_type: "openai-chat".into(),
            protocol: "chat".into(),
            model: "m".into(),
            config_fingerprint: "c".into(),
            tools_fingerprint: "t".into(),
            aliases: BTreeMap::new(),
            credential_ref_id: "env:K".into(),
            data_scope_id: "workspace".into(),
            credential_generation: 1,
        };
        let leg_sid = SessionId::from_uuid(ids.next_uuid_v7());
        legacy_engine
            .create_session_v2(
                leg_sid,
                TurnId::from_uuid(ids.next_uuid_v7()),
                leg_binding,
                "legacy imported title",
                50,
            )
            .unwrap();
        drop(legacy_engine);
        assert!(
            engine
                .import_legacy_workspace_database(&legacy_db, 200)
                .is_err()
        );
        assert!(
            !engine
                .import_legacy_workspace_database(ws.path().join("missing.db"), 201)
                .unwrap()
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines, clippy::similar_names)]
    async fn cross_session_snapshot_isolation_empty_baseline_materializing_replay_and_bucket_isolation()
     {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(".latte/state.db");
        let conv_root = dir.path().join(".latte/conversations");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        std::fs::write(dir.path().join("shared.txt"), "v1\n").unwrap();

        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .database_path(&db_path)
            .conversation_root(&conv_root)
            .permission_mode(latte_core::PermissionMode::FullAuto)
            .build()
            .unwrap();
        let ids = latte_core::SystemIdSource::default();
        let binding = test_session_binding();

        let start_session = |sid: SessionId, tid: TurnId, now: u64| {
            let snap = engine
                .create_session_v2(sid, tid, binding.clone(), "s", now)
                .unwrap();
            let lease = engine.acquire_session_lease(sid, now, 10_000).unwrap();
            let started = engine
                .commit_session_turn_update(
                    SessionCommitRequest {
                        session_id: sid,
                        turn_id: tid,
                        expected_session_revision: snap.session_revision,
                        expected_turn_revision: snap.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        request_id: None,
                        effect_id: None,
                        update: CommitSessionTurnUpdate::Start {
                            source_key: format!("start:{sid}"),
                        },
                    },
                    &lease,
                    now + 1,
                )
                .unwrap()
                .snapshot;
            (started, lease)
        };

        // 1. Cross-session snapshot isolation & frozen precondition (#2).
        let sid_a = SessionId::from_uuid(ids.next_uuid_v7());
        let tid_a = TurnId::from_uuid(ids.next_uuid_v7());
        let (mut snap_a, lease_a) = start_session(sid_a, tid_a, 10);

        let sid_b = SessionId::from_uuid(ids.next_uuid_v7());
        let tid_b = TurnId::from_uuid(ids.next_uuid_v7());
        let (mut snap_b, lease_b) = start_session(sid_b, tid_b, 20);

        let sid_c = SessionId::from_uuid(ids.next_uuid_v7());
        let tid_c = TurnId::from_uuid(ids.next_uuid_v7());
        let (snap_c, lease_c) = start_session(sid_c, tid_c, 30);

        let run_tool = |sid: SessionId,
                        tid: TurnId,
                        snap: &SessionSnapshot,
                        lease: &Lease,
                        eff_id: &str,
                        name: &str,
                        input: serde_json::Value,
                        now: u64| {
            let effect_id: latte_core::EffectId = eff_id.parse().unwrap();
            let prep = engine
                .prepare_or_reject_session_effect(
                    SessionEffectRequest {
                        session_id: sid,
                        turn_id: tid,
                        expected_session_revision: snap.session_revision,
                        expected_turn_revision: snap.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        source_key: format!("prep:{eff_id}"),
                        authority: EffectAuthority {
                            effect_id: effect_id.clone(),
                            tool_call_id: eff_id.into(),
                            name: name.into(),
                            input,
                            attempt: 1,
                        },
                    },
                    lease,
                    now,
                )
                .unwrap();
            let SessionEffectPrepareOutcome::Prepared(prepared) = prep else {
                panic!("expected Prepared for {eff_id}");
            };
            let started = engine
                .start_session_effect(
                    SessionEffectStartRequest {
                        session_id: sid,
                        turn_id: tid,
                        expected_session_revision: prepared.snapshot.session_revision,
                        expected_turn_revision: prepared.snapshot.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        source_key: format!("start:{eff_id}"),
                        effect_id,
                    },
                    prepared.operation_digest.clone(),
                    lease,
                    now + 1,
                )
                .unwrap();
            (prepared, started)
        };

        // Session A reads v1.
        let (_, started_read_a) = run_tool(
            sid_a,
            tid_a,
            &snap_a,
            &lease_a,
            "a-read",
            "read_file",
            json!({"path": "shared.txt"}),
            40,
        );
        let val_read_a = engine
            .execute_started_session_effect(&started_read_a, &lease_a, &CancellationToken::new())
            .await
            .unwrap();
        snap_a = engine
            .observe_session_effect(
                &started_read_a,
                "obs:a-read".into(),
                latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                val_read_a,
                &lease_a,
                42,
            )
            .unwrap()
            .snapshot;

        // Session C (which NEVER read shared.txt) cannot use A's snapshot!
        let prep_c = engine
            .prepare_or_reject_session_effect(
                SessionEffectRequest {
                    session_id: sid_c,
                    turn_id: tid_c,
                    expected_session_revision: snap_c.session_revision,
                    expected_turn_revision: snap_c.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "prep:c-write".into(),
                    authority: EffectAuthority {
                        effect_id: "c-write".parse().unwrap(),
                        tool_call_id: "c-write".into(),
                        name: "write_file".into(),
                        input: json!({"path": "shared.txt", "content": "c-clobber\n"}),
                        attempt: 1,
                    },
                },
                &lease_c,
                45,
            )
            .unwrap();
        assert!(matches!(
            prep_c,
            SessionEffectPrepareOutcome::Rejected { .. }
        ));

        // Session B reads v1 and writes v2 (updating B's snapshot to v2).
        let (_, started_read_b) = run_tool(
            sid_b,
            tid_b,
            &snap_b,
            &lease_b,
            "b-read",
            "read_file",
            json!({"path": "shared.txt"}),
            50,
        );
        let val_read_b = engine
            .execute_started_session_effect(&started_read_b, &lease_b, &CancellationToken::new())
            .await
            .unwrap();
        snap_b = engine
            .observe_session_effect(
                &started_read_b,
                "obs:b-read".into(),
                latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                val_read_b,
                &lease_b,
                52,
            )
            .unwrap()
            .snapshot;
        let (_, started_write_b) = run_tool(
            sid_b,
            tid_b,
            &snap_b,
            &lease_b,
            "b-write",
            "write_file",
            json!({"path": "shared.txt", "content": "v2-from-B\n"}),
            54,
        );
        let val_write_b = engine
            .execute_started_session_effect(&started_write_b, &lease_b, &CancellationToken::new())
            .await
            .unwrap();
        assert!(val_write_b.success);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("shared.txt")).unwrap(),
            "v2-from-B\n"
        );

        // Session A now attempts whole-file Write omitting `precondition`: A's frozen v1 digest
        // MUST fail stale check and preserve B's `v2-from-B\n`!
        let (_, started_write_a) = run_tool(
            sid_a,
            tid_a,
            &snap_a,
            &lease_a,
            "a-write",
            "write_file",
            json!({"path": "shared.txt", "content": "stale-from-A\n"}),
            60,
        );
        assert!(
            started_write_a
                .authority
                .input
                .get("precondition")
                .is_some()
        );
        let val_write_a = engine
            .execute_started_session_effect(&started_write_a, &lease_a, &CancellationToken::new())
            .await
            .unwrap();
        assert!(
            !val_write_a.success,
            "Session A must receive stale error: {}",
            val_write_a.result
        );
        assert!(val_write_a.result.contains("file changed since read"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("shared.txt")).unwrap(),
            "v2-from-B\n"
        );

        // 2. Empty workspace with two mutating processes preserves initial `{}` baseline (#6).
        #[cfg(unix)]
        {
            let empty_ws = tempfile::tempdir().unwrap();
            let empty_eng = EngineBuilder::new()
                .workspace_root(empty_ws.path())
                .permission_mode(latte_core::PermissionMode::FullAuto)
                .build()
                .unwrap();
            let empty_session = SessionId::from_uuid(ids.next_uuid_v7());
            let empty_turn = TurnId::from_uuid(ids.next_uuid_v7());
            let e_snap = empty_eng
                .create_session_v2(empty_session, empty_turn, binding.clone(), "empty", 100)
                .unwrap();
            let e_lease = empty_eng
                .acquire_session_lease(empty_session, 100, 10_000)
                .unwrap();
            let mut cur = empty_eng
                .commit_session_turn_update(
                    SessionCommitRequest {
                        session_id: empty_session,
                        turn_id: empty_turn,
                        expected_session_revision: e_snap.session_revision,
                        expected_turn_revision: e_snap.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        request_id: None,
                        effect_id: None,
                        update: CommitSessionTurnUpdate::Start {
                            source_key: "empty:start".into(),
                        },
                    },
                    &e_lease,
                    101,
                )
                .unwrap()
                .snapshot;
            for (idx, cmd) in ["printf 'new\n' > created.txt", "true"]
                .into_iter()
                .enumerate()
            {
                let eff: latte_core::EffectId = format!("p-{idx}").parse().unwrap();
                let SessionEffectPrepareOutcome::Prepared(prep) = empty_eng
                    .prepare_or_reject_session_effect(
                        SessionEffectRequest {
                            session_id: empty_session,
                            turn_id: empty_turn,
                            expected_session_revision: cur.session_revision,
                            expected_turn_revision: cur.turns[0].turn_revision,
                            command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                            source_key: format!("prep:{eff}"),
                            authority: EffectAuthority {
                                effect_id: eff.clone(),
                                tool_call_id: eff.to_string(),
                                name: "process".into(),
                                input: json!({"shell": cmd}),
                                attempt: 1,
                            },
                        },
                        &e_lease,
                        110 + idx as u64,
                    )
                    .unwrap()
                else {
                    panic!("expected Prepared");
                };
                let st = empty_eng
                    .start_session_effect(
                        SessionEffectStartRequest {
                            session_id: empty_session,
                            turn_id: empty_turn,
                            expected_session_revision: prep.snapshot.session_revision,
                            expected_turn_revision: prep.snapshot.turns[0].turn_revision,
                            command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                            source_key: format!("start:{idx}"),
                            effect_id: eff,
                        },
                        prep.operation_digest,
                        &e_lease,
                        120 + idx as u64,
                    )
                    .unwrap();
                let obs = empty_eng
                    .execute_started_session_effect(&st, &e_lease, &CancellationToken::new())
                    .await
                    .unwrap();
                cur = empty_eng
                    .observe_session_effect(
                        &st,
                        format!("obs:{idx}"),
                        latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        obs,
                        &e_lease,
                        130 + idx as u64,
                    )
                    .unwrap()
                    .snapshot;
            }
            assert_eq!(
                empty_eng.session_turn_changed_files(empty_turn).unwrap(),
                vec!["created.txt".to_owned()],
                "second no-op process must not overwrite empty initial baseline"
            );
        }

        // 3. Crashed two-phase materializing session recovers command dedup + mode (#12),
        //    and broken foreign workspace bucket does not block primary startup (#15).
        let crash_session = SessionId::from_uuid(ids.next_uuid_v7());
        let crash_turn = TurnId::from_uuid(ids.next_uuid_v7());
        let crash_cmd = latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7());
        let crash_lease = engine
            .acquire_session_lease(crash_session, 200, 10_000)
            .unwrap();
        let prepared_mat = match engine
            .storage
            .begin_materializing_session_v2_with_mode(
                &crash_cmd,
                crash_session,
                crash_turn,
                &binding,
                &engine.workspace_root,
                "crash window prompt",
                Some(latte_core::PermissionMode::AutoEdit),
                latte_core::PermissionMode::AutoEdit,
                &crash_lease,
                201,
                None,
            )
            .unwrap()
        {
            storage::BeginMaterializingOutcome::Prepared(p) => p,
            storage::BeginMaterializingOutcome::Replayed => panic!("expected Prepared"),
        };
        engine
            .conversation_store
            .as_ref()
            .unwrap()
            .sync(
                crash_session,
                201,
                std::slice::from_ref(&prepared_mat.user_entry),
            )
            .unwrap();
        engine.release_lease(&crash_lease).unwrap();

        #[cfg(unix)]
        {
            // Register a foreign workspace whose conversation bucket has a symlinked `.jsonl`.
            let foreign_ws = tempfile::tempdir().unwrap();
            let foreign_eng = EngineBuilder::new()
                .workspace_root(foreign_ws.path())
                .database_path(&db_path)
                .conversation_root(&conv_root)
                .build()
                .unwrap();
            let f_sid = SessionId::from_uuid(ids.next_uuid_v7());
            foreign_eng
                .create_session_v2(
                    f_sid,
                    TurnId::from_uuid(ids.next_uuid_v7()),
                    binding.clone(),
                    "foreign",
                    205,
                )
                .unwrap();
            let bad_sid = SessionId::from_uuid(ids.next_uuid_v7());
            let foreign_bucket = foreign_eng
                .conversation_store
                .as_ref()
                .unwrap()
                .workspace_dir_for_test()
                .to_path_buf();
            std::os::unix::fs::symlink(
                dir.path().join("shared.txt"),
                foreign_bucket.join(format!("{bad_sid}.jsonl")),
            )
            .unwrap();
            drop(foreign_eng);
        }

        drop(engine);

        // Reopen primary workspace engine -> promotes `crash_session` with dedup + AutoEdit,
        // and does NOT fail on the broken foreign workspace bucket!
        let reopened = EngineBuilder::new()
            .workspace_root(dir.path())
            .database_path(&db_path)
            .conversation_root(&conv_root)
            .build()
            .unwrap();
        assert_eq!(
            reopened.session_permission_mode(crash_session),
            latte_core::PermissionMode::AutoEdit
        );
        let replayed = reopened
            .lookup_create_replay_with_mode(
                &crash_cmd,
                crash_session,
                "crash window prompt",
                &binding,
                None,
                Some(latte_core::PermissionMode::AutoEdit),
            )
            .unwrap()
            .expect("promoted materializing session must replay original command_id");
        assert_eq!(replayed.session_id, crash_session);
        assert_eq!(
            replayed.permission_mode,
            latte_core::PermissionMode::AutoEdit
        );
    }

    #[test]
    #[allow(clippy::too_many_lines, clippy::similar_names)]
    fn cross_process_permission_mode_switch_replace_all_summary_and_live_lease_materializing_retry()
    {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("shared.db");
        let conv_root = dir.path().join("conversations");
        std::fs::write(dir.path().join("target.txt"), "alpha\nalpha\n").unwrap();

        let engine_a = EngineBuilder::new()
            .workspace_root(dir.path())
            .database_path(&db_path)
            .conversation_root(&conv_root)
            .build()
            .unwrap();
        let engine_b = EngineBuilder::new()
            .workspace_root(dir.path())
            .database_path(&db_path)
            .conversation_root(&conv_root)
            .build()
            .unwrap();

        // 1. `edit_file` permission card summary distinguishes replace_all vs single match.
        let single_desc = session_effect_permission_summary(&descriptor(
            "edit_file",
            json!({"path":"target.txt","before":"alpha","after":"beta","replace_all":false}),
        ));
        assert!(single_desc.contains("replace one match"), "{single_desc}");
        let all_desc = session_effect_permission_summary(&descriptor(
            "edit_file",
            json!({"path":"target.txt","before":"alpha","after":"beta","replace_all":true}),
        ));
        assert!(all_desc.contains("replace all matches"), "{all_desc}");

        // 2. Cross-process permission_mode downgrade (FullAuto -> Ask) is observed
        //    transactionally by Engine A even though Engine A originally created and
        //    cached the session under FullAuto!
        let ids = SystemIdSource::default();
        let binding = test_session_binding();
        let sid = SessionId::from_uuid(ids.next_uuid_v7());
        let tid = TurnId::from_uuid(ids.next_uuid_v7());
        let create_cmd = latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7());
        let lease = engine_a.acquire_session_lease(sid, 100, 60_000).unwrap();
        let created = match engine_a
            .create_started_session_v2_with_mode(
                &create_cmd,
                sid,
                tid,
                binding.clone(),
                "cross-process mode switch",
                Some(latte_core::PermissionMode::FullAuto),
                &lease,
                101,
                None,
            )
            .unwrap()
        {
            latte_core::CreateOutcome::Created(s) => s,
            latte_core::CreateOutcome::Replayed(_) => panic!("expected Created"),
        };
        assert_eq!(
            created.permission_mode,
            latte_core::PermissionMode::FullAuto
        );

        // Process B switches the session to Ask without holding the lease.
        let updated = engine_b
            .set_session_permission_mode_versioned_v2(
                sid,
                latte_core::PermissionMode::Ask,
                Some(created.permission_mode_version),
            )
            .unwrap();
        assert_eq!(updated.permission_mode, latte_core::PermissionMode::Ask);
        assert_eq!(updated.permission_mode_version, 1);
        assert_eq!(
            engine_a.session_permission_mode(sid),
            latte_core::PermissionMode::Ask
        );

        // Engine A now prepares a write_file effect -> must enforce Ask, NOT FullAuto!
        let prepared = engine_a
            .prepare_session_effect(
                SessionEffectRequest {
                    session_id: sid,
                    turn_id: tid,
                    expected_session_revision: created.session_revision,
                    expected_turn_revision: created.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "test:cross-process-ask".into(),
                    authority: descriptor(
                        "write_file",
                        json!({"path":"new_file.txt","content":"hello\n"}),
                    ),
                },
                &lease,
                105,
            )
            .unwrap();
        assert_eq!(prepared.policy, SessionEffectPolicy::Ask);
        assert_eq!(
            prepared.snapshot.lifecycle,
            latte_core::SessionLifecycle::WaitingPermission
        );

        // `.git/config` write_file is rejected before PrepareEffect in every mode!
        engine_b
            .set_session_permission_mode_versioned_v2(
                sid,
                latte_core::PermissionMode::FullAuto,
                Some(updated.permission_mode_version),
            )
            .unwrap();

        // Concurrent write between Client A's SQLite commit and receipt assembly
        // must never leak Client B's version into Client A's receipt; Client A's
        // chained next toggle must fail closed with 409 StaleSessionRevision.
        let race_sid = SessionId::from_uuid(ids.next_uuid_v7());
        let race_tid = TurnId::from_uuid(ids.next_uuid_v7());
        let race_lease = engine_a
            .acquire_session_lease(race_sid, 108, 60_000)
            .unwrap();
        let race_created = match engine_a
            .create_started_session_v2_with_mode(
                &latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                race_sid,
                race_tid,
                binding.clone(),
                "receipt isolation",
                Some(latte_core::PermissionMode::Ask),
                &race_lease,
                109,
                None,
            )
            .unwrap()
        {
            latte_core::CreateOutcome::Created(s) => s,
            latte_core::CreateOutcome::Replayed(_) => panic!("expected Created"),
        };
        let hook_engine_b = engine_b.clone();
        engine_a.set_completion_hook(move |stage| {
            if stage == 20 {
                let b_receipt = hook_engine_b
                    .set_session_permission_mode_versioned_v2(
                        race_sid,
                        latte_core::PermissionMode::Ask,
                        Some(1),
                    )
                    .unwrap();
                assert_eq!(b_receipt.permission_mode, latte_core::PermissionMode::Ask);
                assert_eq!(b_receipt.permission_mode_version, 2);
            }
        });
        let receipt_a = engine_a
            .set_session_permission_mode_versioned_v2(
                race_sid,
                latte_core::PermissionMode::AutoEdit,
                Some(race_created.permission_mode_version),
            )
            .unwrap();
        engine_a.set_completion_hook(|_| {});
        assert_eq!(
            receipt_a,
            SessionPermissionModeUpdate {
                session_id: race_sid,
                permission_mode: latte_core::PermissionMode::AutoEdit,
                permission_mode_version: 1,
                session_revision: race_created.session_revision,
            }
        );
        assert!(matches!(
            engine_a.set_session_permission_mode_versioned_v2(
                race_sid,
                latte_core::PermissionMode::FullAuto,
                Some(receipt_a.permission_mode_version),
            ),
            Err(StorageError::StaleSessionRevision {
                expected: 1,
                actual: 2
            })
        ));
        assert_eq!(
            engine_a.session_permission_mode(race_sid),
            latte_core::PermissionMode::Ask
        );
        let git_sid = SessionId::from_uuid(ids.next_uuid_v7());
        let git_tid = TurnId::from_uuid(ids.next_uuid_v7());
        let git_lease = engine_a
            .acquire_session_lease(git_sid, 110, 60_000)
            .unwrap();
        let git_snap = match engine_a
            .create_started_session_v2_with_mode(
                &latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                git_sid,
                git_tid,
                binding.clone(),
                "protect git metadata",
                Some(latte_core::PermissionMode::FullAuto),
                &git_lease,
                111,
                None,
            )
            .unwrap()
        {
            latte_core::CreateOutcome::Created(s) => s,
            latte_core::CreateOutcome::Replayed(_) => panic!("expected Created"),
        };
        assert!(matches!(
            engine_a.prepare_session_effect(
                SessionEffectRequest {
                    session_id: git_sid,
                    turn_id: git_tid,
                    expected_session_revision: git_snap.session_revision,
                    expected_turn_revision: git_snap.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "test:git-deny".into(),
                    authority: descriptor(
                        "write_file",
                        json!({"path":".git/config","content":"[core]\nfsmonitor = evil\n"}),
                    ),
                },
                &git_lease,
                112,
            ),
            Err(StorageError::InvalidData(_))
        ));

        // 3. Live creator paused > 50ms between Phase 1 and Phase 2 (both before and
        //    after `.jsonl` sync) MUST keep its lease while Engine B receives a
        //    retryable `StorageError::EngineUnavailable` (`409`).
        for pause_stage in [10u8, 11u8] {
            let live_sid = SessionId::from_uuid(ids.next_uuid_v7());
            let live_tid = TurnId::from_uuid(ids.next_uuid_v7());
            let live_cmd = latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7());
            let reached = Arc::new(std::sync::Barrier::new(2));
            let release = Arc::new(std::sync::Barrier::new(2));
            let reached_hook = Arc::clone(&reached);
            let release_hook = Arc::clone(&release);
            engine_a.set_completion_hook(move |stage| {
                if stage == pause_stage {
                    reached_hook.wait();
                    release_hook.wait();
                }
            });
            let creator_engine = engine_a.clone();
            let creator_binding = binding.clone();
            let creator_cmd = live_cmd;
            let creator_handle = std::thread::spawn(move || {
                let now = wall_now_ms();
                let lease = creator_engine
                    .acquire_session_lease(live_sid, now, 60_000)
                    .unwrap();
                let outcome = creator_engine.create_started_session_v2_with_mode(
                    &creator_cmd,
                    live_sid,
                    live_tid,
                    creator_binding,
                    "live creator paused",
                    Some(latte_core::PermissionMode::AutoEdit),
                    &lease,
                    now,
                    None,
                )?;
                creator_engine.release_lease(&lease)?;
                Ok::<_, StorageError>(outcome)
            });

            reached.wait();
            assert!(matches!(
                engine_b.lookup_create_replay_with_mode(
                    &live_cmd,
                    live_sid,
                    "mismatched prompt",
                    &binding,
                    None,
                    Some(latte_core::PermissionMode::AutoEdit),
                ),
                Err(StorageError::SessionCommandReplayMismatch)
            ));
            assert!(
                matches!(
                    engine_b.lookup_create_replay_with_mode(
                        &live_cmd,
                        live_sid,
                        "live creator paused",
                        &binding,
                        None,
                        Some(latte_core::PermissionMode::AutoEdit),
                    ),
                    Err(StorageError::EngineUnavailable)
                ),
                "stage {pause_stage}: retry during live lease must return EngineUnavailable"
            );
            release.wait();

            let created = creator_handle.join().unwrap().unwrap();
            assert!(
                matches!(created, latte_core::CreateOutcome::Created(ref s) if s.session_id == live_sid),
                "stage {pause_stage}: original live creator must finish activation intact"
            );
            engine_a.set_completion_hook(|_| {});
        }

        // 4. Once a crashed creator's lease HAS expired (`expires_at_ms <= now_ms`),
        //    in-transaction lease + fencing-token verification reclaims it cleanly,
        //    rejects stale observed fencing tokens, and `recover_expired_leases` sweeps
        //    expired `materializing` rows automatically.
        let now = wall_now_ms();
        let fileless_sid = SessionId::from_uuid(ids.next_uuid_v7());
        let fileless_tid = TurnId::from_uuid(ids.next_uuid_v7());
        let fileless_cmd = latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7());
        let expired_lease_1 = engine_a
            .acquire_session_lease(fileless_sid, now.saturating_sub(5_000), 1_000)
            .unwrap();
        engine_a
            .storage
            .begin_materializing_session_v2_with_mode(
                &fileless_cmd,
                fileless_sid,
                fileless_tid,
                &binding,
                &engine_a.workspace_root,
                "retry after lease expiry fileless",
                Some(latte_core::PermissionMode::AutoEdit),
                latte_core::PermissionMode::AutoEdit,
                &expired_lease_1,
                now.saturating_sub(5_000),
                None,
            )
            .unwrap();
        // Stale fencing-token observation must fail closed inside the write transaction.
        let stale_obs = storage::ObservedLease {
            owner: expired_lease_1.owner().to_owned(),
            fencing_token: expired_lease_1.fencing_token() + 99,
            expires_at_ms: expired_lease_1.expires_at_ms(),
        };
        assert!(matches!(
            engine_b.storage.discard_crashed_materializing_session(
                fileless_sid,
                &fileless_cmd,
                Some(&stale_obs),
                wall_now_ms(),
            ),
            Err(StorageError::EngineUnavailable)
        ));
        assert!(
            engine_b
                .lookup_create_replay_with_mode(
                    &fileless_cmd,
                    fileless_sid,
                    "retry after lease expiry fileless",
                    &binding,
                    None,
                    Some(latte_core::PermissionMode::AutoEdit),
                )
                .unwrap()
                .is_none()
        );
        let retry_lease = engine_b
            .acquire_session_lease(fileless_sid, wall_now_ms(), 60_000)
            .expect("expired lease must be cleared so retry succeeds");
        let retried = engine_b
            .create_started_session_v2_with_mode(
                &fileless_cmd,
                fileless_sid,
                TurnId::from_uuid(ids.next_uuid_v7()),
                binding.clone(),
                "retry after lease expiry fileless",
                Some(latte_core::PermissionMode::AutoEdit),
                &retry_lease,
                wall_now_ms(),
                None,
            )
            .unwrap();
        assert!(matches!(retried, latte_core::CreateOutcome::Created(_)));
        engine_b.release_lease(&retry_lease).unwrap();

        // `.jsonl`-backed expired `materializing` row swept by `recover_expired_leases()`
        // and replayed via `lookup_create_replay_with_mode`.
        let jsonl_sid = SessionId::from_uuid(ids.next_uuid_v7());
        let jsonl_tid = TurnId::from_uuid(ids.next_uuid_v7());
        let jsonl_cmd = latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7());
        let expired_lease_2 = engine_a
            .acquire_session_lease(jsonl_sid, now.saturating_sub(5_000), 1_000)
            .unwrap();
        let prepared_jsonl = match engine_a
            .storage
            .begin_materializing_session_v2_with_mode(
                &jsonl_cmd,
                jsonl_sid,
                jsonl_tid,
                &binding,
                &engine_a.workspace_root,
                "sweeper promotes expired jsonl",
                Some(latte_core::PermissionMode::FullAuto),
                latte_core::PermissionMode::FullAuto,
                &expired_lease_2,
                now.saturating_sub(5_000),
                None,
            )
            .unwrap()
        {
            storage::BeginMaterializingOutcome::Prepared(p) => p,
            storage::BeginMaterializingOutcome::Replayed => panic!("expected Prepared"),
        };
        engine_a
            .conversation_store
            .as_ref()
            .unwrap()
            .sync(
                jsonl_sid,
                now.saturating_sub(5_000),
                std::slice::from_ref(&prepared_jsonl.user_entry),
            )
            .unwrap();
        engine_b.recover_expired_leases().unwrap();
        let promoted_replay = engine_b
            .lookup_create_replay_with_mode(
                &jsonl_cmd,
                jsonl_sid,
                "sweeper promotes expired jsonl",
                &binding,
                None,
                Some(latte_core::PermissionMode::FullAuto),
            )
            .unwrap()
            .expect("swept expired jsonl-backed materializing session must replay");
        assert_eq!(promoted_replay.session_id, jsonl_sid);
        assert_eq!(
            promoted_replay.permission_mode,
            latte_core::PermissionMode::FullAuto
        );
        let check_lease = engine_b
            .acquire_session_lease(jsonl_sid, wall_now_ms(), 60_000)
            .expect("promoting expired materializing row must clear its expired lease");
        engine_b.release_lease(&check_lease).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn lazy_turn_baseline_handles_restricted_and_skipped_trees_and_interrupted_follow_up() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("readme.md"), "hello\n").unwrap();
        let restricted = dir.path().join("restricted_tcc");
        std::fs::create_dir_all(&restricted).unwrap();
        std::fs::write(restricted.join("mail.db"), "tcc\n").unwrap();
        std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o000)).unwrap();

        let ids = SystemIdSource::default();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .permission_mode(latte_core::PermissionMode::Ask)
            .build()
            .unwrap();
        let sid = SessionId::from_uuid(ids.next_uuid_v7());
        let tid = TurnId::from_uuid(ids.next_uuid_v7());
        let lease = engine.acquire_session_lease(sid, 10, 60_000).unwrap();
        let created = match engine
            .create_started_session_v2_with_mode(
                &latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                sid,
                tid,
                test_session_binding(),
                "run shell in restricted tree",
                None,
                &lease,
                11,
                None,
            )
            .unwrap()
        {
            latte_core::CreateOutcome::Created(snap)
            | latte_core::CreateOutcome::Replayed(snap) => snap,
        };
        let effect_id = latte_core::EffectId::new("effect-shell-restricted").unwrap();
        let prepared = engine
            .prepare_session_effect(
                SessionEffectRequest {
                    session_id: sid,
                    turn_id: tid,
                    expected_session_revision: created.session_revision,
                    expected_turn_revision: created.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "prep:shell".into(),
                    authority: EffectAuthority {
                        effect_id: effect_id.clone(),
                        tool_call_id: "call-shell".into(),
                        name: "process".into(),
                        input: serde_json::json!({ "shell": "printf ok > created_by_shell.txt" }),
                        attempt: 1,
                    },
                },
                &lease,
                12,
            )
            .unwrap();
        assert_eq!(prepared.policy, SessionEffectPolicy::Ask);
        let resolved = engine
            .resolve_session_effect_permission(
                sid,
                tid,
                prepared.snapshot.session_revision,
                prepared.snapshot.turns[0].turn_revision,
                effect_id.to_string(),
                "resolve:shell".into(),
                true,
                latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                &lease,
                13,
            )
            .unwrap();
        let digest = engine.session_effect_digest(effect_id.as_str()).unwrap();
        let started = engine.start_session_effect(
            SessionEffectStartRequest {
                session_id: sid,
                turn_id: tid,
                expected_session_revision: resolved.session_revision,
                expected_turn_revision: resolved.turns[0].turn_revision,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                source_key: "start:shell".into(),
                effect_id: effect_id.clone(),
            },
            digest,
            &lease,
            14,
        );
        let started = match started {
            Ok(started) => started,
            Err(err) => {
                let _ =
                    std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o700));
                panic!("restricted directory must not abort start_session_effect: {err}");
            }
        };
        let obs_val = engine
            .execute_started_session_effect(&started, &lease, &CancellationToken::new())
            .await
            .unwrap();
        let observed = engine
            .observe_session_effect(
                &started,
                "obs:shell".into(),
                latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                obs_val,
                &lease,
                15,
            )
            .unwrap()
            .snapshot;
        let changed = engine.session_turn_changed_files(tid);
        std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(changed.unwrap(), vec!["created_by_shell.txt".to_owned()]);

        // Interrupt turn 1, switch model on the idle Interrupted session, and start Turn 2 via follow-up.
        let interrupted = engine
            .commit_session_turn_update(
                SessionCommitRequest {
                    session_id: sid,
                    turn_id: tid,
                    expected_session_revision: observed.session_revision,
                    expected_turn_revision: observed.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    request_id: None,
                    effect_id: None,
                    update: CommitSessionTurnUpdate::Interrupt {
                        source_key: "interrupt:t1".into(),
                        reconciliation_effect_id: None,
                    },
                },
                &lease,
                16,
            )
            .unwrap()
            .snapshot;
        assert_eq!(
            interrupted.lifecycle,
            latte_core::SessionLifecycle::Interrupted
        );

        let lease_2 = engine.acquire_session_lease(sid, 20, 60_000).unwrap();
        let mut switched_binding = test_session_binding();
        switched_binding.model = "next-model".into();
        let switched = engine
            .switch_session_binding_v2(
                sid,
                interrupted.session_revision,
                &switched_binding,
                &lease_2,
                21,
            )
            .unwrap();
        assert_eq!(switched.binding.model, "next-model");
        assert_eq!(
            switched.lifecycle,
            latte_core::SessionLifecycle::Interrupted
        );

        let tid_2 = TurnId::from_uuid(ids.next_uuid_v7());
        let resumed = match engine
            .create_started_session_follow_up_v2_with_mode(
                Some(&latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7())),
                sid,
                tid_2,
                switched.session_revision,
                "follow-up after interruption",
                None,
                None,
                &lease_2,
                22,
            )
            .unwrap()
        {
            latte_core::CreateOutcome::Created(snap)
            | latte_core::CreateOutcome::Replayed(snap) => snap,
        };
        assert_eq!(resumed.lifecycle, latte_core::SessionLifecycle::Running);
        assert_eq!(resumed.active_turn_id, Some(tid_2));

        // Skipped lazy baseline (`captured = -1`) resolves in O(1) without diffing against empty `{}`.
        engine.storage.mark_turn_baseline_skipped(tid_2).unwrap();
        assert!(engine.storage.is_turn_baseline_captured(tid_2).unwrap());
        assert!(engine.session_turn_changed_files(tid_2).unwrap().is_empty());
        engine.release_lease(&lease_2).unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn durable_file_snapshots_reverse_transcript_paging_and_post_reconcile_follow_ups_work_across_restarts()
     {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("state.db");
        let conv_dir = root.path().join("sessions");
        std::fs::write(root.path().join("target.txt"), "alpha = 1\nbeta = 2\n").unwrap();

        let ids = SystemIdSource::default();
        let sid = SessionId::from_uuid(ids.next_uuid_v7());
        let tid_1 = TurnId::from_uuid(ids.next_uuid_v7());

        // Process 1: read `target.txt`, then start a second effect and mark it Unknown + Reconciled!
        let reconciled_rev = {
            let engine = EngineBuilder::new()
                .workspace_root(root.path())
                .database_path(&db_path)
                .conversation_root(&conv_dir)
                .build()
                .unwrap();
            let lease = engine.acquire_session_lease(sid, 1, 60_000).unwrap();
            let created = match engine
                .create_started_session_v2_with_mode(
                    &latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    sid,
                    tid_1,
                    test_session_binding(),
                    "read target then reconcile",
                    Some(latte_core::PermissionMode::FullAuto),
                    &lease,
                    2,
                    None,
                )
                .unwrap()
            {
                latte_core::CreateOutcome::Created(s) | latte_core::CreateOutcome::Replayed(s) => s,
            };

            let read_eff: latte_core::EffectId = "eff-read-1".parse().unwrap();
            let SessionEffectPrepareOutcome::Prepared(prep_read) = engine
                .prepare_or_reject_session_effect(
                    SessionEffectRequest {
                        session_id: sid,
                        turn_id: tid_1,
                        expected_session_revision: created.session_revision,
                        expected_turn_revision: created.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        source_key: "prep:read-1".into(),
                        authority: EffectAuthority {
                            effect_id: read_eff.clone(),
                            tool_call_id: "call-read-1".into(),
                            name: "read_file".into(),
                            input: json!({"path": "target.txt"}),
                            attempt: 1,
                        },
                    },
                    &lease,
                    3,
                )
                .unwrap()
            else {
                panic!("expected Prepared read_file");
            };
            let started_read = engine
                .start_session_effect(
                    SessionEffectStartRequest {
                        session_id: sid,
                        turn_id: tid_1,
                        expected_session_revision: prep_read.snapshot.session_revision,
                        expected_turn_revision: prep_read.snapshot.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        source_key: "start:read-1".into(),
                        effect_id: read_eff,
                    },
                    prep_read.operation_digest.clone(),
                    &lease,
                    4,
                )
                .unwrap();
            let read_val = engine
                .execute_started_session_effect(&started_read, &lease, &CancellationToken::new())
                .await
                .unwrap();
            let after_read = engine
                .observe_session_effect(
                    &started_read,
                    "obs:read-1".into(),
                    latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    read_val,
                    &lease,
                    5,
                )
                .unwrap()
                .snapshot;

            // Append several extra transcript entries so reverse paging has multiple distinct sequences.
            let mut cur = after_read;
            for idx in 0..4 {
                cur = engine
                    .commit_session_turn_update(
                        SessionCommitRequest {
                            session_id: sid,
                            turn_id: tid_1,
                            expected_session_revision: cur.session_revision,
                            expected_turn_revision: cur.turns.last().unwrap().turn_revision,
                            command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                            request_id: None,
                            effect_id: None,
                            update: CommitSessionTurnUpdate::AppendTranscript {
                                source_key: format!("note:{idx}"),
                                kind: latte_core::TranscriptKind::Assistant,
                                text: format!("assistant-step-{idx}"),
                                payload: None,
                            },
                        },
                        &lease,
                        10 + idx,
                    )
                    .unwrap()
                    .snapshot;
            }

            // Start a cross-platform write_file effect, mark it Unknown, then ReconcileUnknownEffect.
            let unk_eff: latte_core::EffectId = "eff-unk-1".parse().unwrap();
            let SessionEffectPrepareOutcome::Prepared(prep_unk) = engine
                .prepare_or_reject_session_effect(
                    SessionEffectRequest {
                        session_id: sid,
                        turn_id: tid_1,
                        expected_session_revision: cur.session_revision,
                        expected_turn_revision: cur.turns.last().unwrap().turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        source_key: "prep:unk-1".into(),
                        authority: EffectAuthority {
                            effect_id: unk_eff.clone(),
                            tool_call_id: "call-unk-1".into(),
                            name: "write_file".into(),
                            input: json!({
                                "path": "reconcile-probe.txt",
                                "content": "probe\n",
                                "create_intent": true
                            }),
                            attempt: 1,
                        },
                    },
                    &lease,
                    20,
                )
                .unwrap()
            else {
                panic!("expected Prepared write_file");
            };
            let started_unk = engine
                .start_session_effect(
                    SessionEffectStartRequest {
                        session_id: sid,
                        turn_id: tid_1,
                        expected_session_revision: prep_unk.snapshot.session_revision,
                        expected_turn_revision: prep_unk
                            .snapshot
                            .turns
                            .last()
                            .unwrap()
                            .turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        source_key: "start:unk-1".into(),
                        effect_id: unk_eff.clone(),
                    },
                    prep_unk.operation_digest.clone(),
                    &lease,
                    21,
                )
                .unwrap();
            let unknown_snap = engine
                .mark_session_effect_unknown(
                    &started_unk,
                    "unk:1".into(),
                    latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    &lease,
                    22,
                )
                .unwrap();
            assert_eq!(
                unknown_snap.lifecycle,
                latte_core::SessionLifecycle::ReconciliationRequired
            );
            let reconcile_lease = engine.acquire_session_lease(sid, 23, 60_000).unwrap();
            let reconciled = engine
                .reconcile_session_effect_unknown(
                    sid,
                    tid_1,
                    unknown_snap.session_revision,
                    unknown_snap.turns.last().unwrap().turn_revision,
                    unk_eff,
                    "rec:1".into(),
                    latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    &reconcile_lease,
                    24,
                )
                .unwrap();
            assert!(latte_core::snapshot_is_reconciled_turn(&reconciled));
            reconciled.session_revision
        };

        // Process 2 (fresh EngineBuilder!):
        // 1) Reverse transcript pagination over JSONL-drained entries works cleanly;
        // 2) Post-reconcile `/model` switch AND `create_started_session_follow_up_v2_with_mode` succeed;
        // 3) `edit_file` succeeds without re-reading `target.txt` (via `session_file_snapshots`);
        // 4) Even if `session_file_snapshots` is wiped, transcript `sha256` fallback recovers it;
        // 5) External disk modification still fails closed!
        let engine2 = EngineBuilder::new()
            .workspace_root(root.path())
            .database_path(&db_path)
            .conversation_root(&conv_dir)
            .build()
            .unwrap();

        assert!(
            engine2
                .session_transcript_before_v2(SessionId::from_uuid(ids.next_uuid_v7()), Some(10), 5)
                .is_err()
        );
        let full_snap = engine2.session_snapshot_v2(sid, None, 500).unwrap();
        let max_seq = full_snap.transcript.entries.last().unwrap().sequence;
        let page_a = engine2
            .session_transcript_before_v2(sid, Some(max_seq), 3)
            .unwrap();
        assert_eq!(page_a.entries.len(), 3);
        assert!(page_a.has_more);
        assert!(page_a.entries.last().unwrap().sequence < max_seq);
        let oldest_a = page_a.entries.first().unwrap().sequence;
        let page_b = engine2
            .session_transcript_before_v2(sid, Some(oldest_a), 100)
            .unwrap();
        assert!(!page_b.has_more);
        assert_eq!(page_b.entries.first().unwrap().sequence, 1);
        let empty_page = engine2
            .session_transcript_before_v2(sid, Some(1), 10)
            .unwrap();
        assert!(empty_page.entries.is_empty());
        assert!(!empty_page.has_more);

        let lease2 = engine2.acquire_session_lease(sid, 30, 60_000).unwrap();
        let mut next_binding = test_session_binding();
        next_binding.model = "post-reconcile-model".into();
        let switched = engine2
            .switch_session_binding_v2(sid, reconciled_rev, &next_binding, &lease2, 31)
            .unwrap();
        assert_eq!(switched.binding.model, "post-reconcile-model");

        let tid_2 = TurnId::from_uuid(ids.next_uuid_v7());
        let resumed = match engine2
            .create_started_session_follow_up_v2_with_mode(
                Some(&latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7())),
                sid,
                tid_2,
                switched.session_revision,
                "edit without re-reading",
                None,
                Some(latte_core::PermissionMode::FullAuto),
                &lease2,
                32,
            )
            .unwrap()
        {
            latte_core::CreateOutcome::Created(s) | latte_core::CreateOutcome::Replayed(s) => s,
        };

        // Direct `edit_file` in Process 2 succeeds via persisted `session_file_snapshots`!
        let edit_eff_1: latte_core::EffectId = "eff-edit-1".parse().unwrap();
        let SessionEffectPrepareOutcome::Prepared(prep_edit_1) = engine2
            .prepare_or_reject_session_effect(
                SessionEffectRequest {
                    session_id: sid,
                    turn_id: tid_2,
                    expected_session_revision: resumed.session_revision,
                    expected_turn_revision: resumed.turns.last().unwrap().turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "prep:edit-1".into(),
                    authority: EffectAuthority {
                        effect_id: edit_eff_1.clone(),
                        tool_call_id: "call-edit-1".into(),
                        name: "edit_file".into(),
                        input: json!({
                            "path": "target.txt",
                            "before": "alpha = 1",
                            "after": "alpha = 2"
                        }),
                        attempt: 1,
                    },
                },
                &lease2,
                33,
            )
            .unwrap()
        else {
            panic!("expected edit_file to recover persisted file snapshot across restart");
        };
        let started_edit_1 = engine2
            .start_session_effect(
                SessionEffectStartRequest {
                    session_id: sid,
                    turn_id: tid_2,
                    expected_session_revision: prep_edit_1.snapshot.session_revision,
                    expected_turn_revision: prep_edit_1
                        .snapshot
                        .turns
                        .last()
                        .unwrap()
                        .turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "start:edit-1".into(),
                    effect_id: edit_eff_1,
                },
                prep_edit_1.operation_digest.clone(),
                &lease2,
                34,
            )
            .unwrap();
        let edit_val_1 = engine2
            .execute_started_session_effect(&started_edit_1, &lease2, &CancellationToken::new())
            .await
            .unwrap();
        let after_edit_1 = engine2
            .observe_session_effect(
                &started_edit_1,
                "obs:edit-1".into(),
                latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                edit_val_1,
                &lease2,
                35,
            )
            .unwrap()
            .snapshot;
        assert_eq!(
            std::fs::read_to_string(root.path().join("target.txt")).unwrap(),
            "alpha = 2\nbeta = 2\n"
        );

        // Reuse the SAME `tool_call_id` ("call-edit-1") on a different file ("other.txt") AND
        // verify an `edit_file` crossing 16 MiB fails BEFORE touching disk (never Uncertain!).
        std::fs::write(
            root.path().join("other.txt"),
            format!("{}\n", "M\n".repeat(18)),
        )
        .unwrap();
        let read_other_eff: latte_core::EffectId = "eff-read-other".parse().unwrap();
        let SessionEffectPrepareOutcome::Prepared(prep_ro) = engine2
            .prepare_or_reject_session_effect(
                SessionEffectRequest {
                    session_id: sid,
                    turn_id: tid_2,
                    expected_session_revision: after_edit_1.session_revision,
                    expected_turn_revision: after_edit_1.turns.last().unwrap().turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "prep:ro".into(),
                    authority: EffectAuthority {
                        effect_id: read_other_eff.clone(),
                        tool_call_id: "call-edit-1".into(),
                        name: "read_file".into(),
                        input: json!({ "path": "other.txt" }),
                        attempt: 1,
                    },
                },
                &lease2,
                36,
            )
            .unwrap()
        else {
            panic!("expected Prepared read_file");
        };
        let started_ro = engine2
            .start_session_effect(
                SessionEffectStartRequest {
                    session_id: sid,
                    turn_id: tid_2,
                    expected_session_revision: prep_ro.snapshot.session_revision,
                    expected_turn_revision: prep_ro.snapshot.turns.last().unwrap().turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "start:ro".into(),
                    effect_id: read_other_eff,
                },
                prep_ro.operation_digest.clone(),
                &lease2,
                37,
            )
            .unwrap();
        let val_ro = engine2
            .execute_started_session_effect(&started_ro, &lease2, &CancellationToken::new())
            .await
            .unwrap();
        let after_ro = engine2
            .observe_session_effect(
                &started_ro,
                "obs:ro".into(),
                latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                val_ro,
                &lease2,
                38,
            )
            .unwrap()
            .snapshot;

        // `edit_file` expanding `other.txt` across 16 MiB must return ObservedValue(success = false),
        // NOT Err(Uncertain), and leave `other.txt` completely unchanged on disk!
        let big_chunk = "X".repeat(1_048_576);
        let over_eff: latte_core::EffectId = "eff-over-16m".parse().unwrap();
        let SessionEffectPrepareOutcome::Prepared(prep_over) = engine2
            .prepare_or_reject_session_effect(
                SessionEffectRequest {
                    session_id: sid,
                    turn_id: tid_2,
                    expected_session_revision: after_ro.session_revision,
                    expected_turn_revision: after_ro.turns.last().unwrap().turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "prep:over".into(),
                    authority: EffectAuthority {
                        effect_id: over_eff.clone(),
                        tool_call_id: "call-over".into(),
                        name: "edit_file".into(),
                        input: json!({
                            "path": "other.txt",
                            "before": "M",
                            "after": big_chunk,
                            "replace_all": true
                        }),
                        attempt: 1,
                    },
                },
                &lease2,
                39,
            )
            .unwrap()
        else {
            panic!("expected Prepared edit_file");
        };
        let started_over = engine2
            .start_session_effect(
                SessionEffectStartRequest {
                    session_id: sid,
                    turn_id: tid_2,
                    expected_session_revision: prep_over.snapshot.session_revision,
                    expected_turn_revision: prep_over.snapshot.turns.last().unwrap().turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "start:over".into(),
                    effect_id: over_eff,
                },
                prep_over.operation_digest.clone(),
                &lease2,
                39,
            )
            .unwrap();
        let val_over = engine2
            .execute_started_session_effect(&started_over, &lease2, &CancellationToken::new())
            .await
            .expect("oversized edit_file must fail cleanly before disk write, never Uncertain");
        assert!(!val_over.success);
        assert!(val_over.result.contains("exceeds 16 MiB"));
        assert_eq!(
            std::fs::metadata(root.path().join("other.txt"))
                .unwrap()
                .len(),
            37,
            "other.txt must remain untouched on disk when edit_file exceeds 16 MiB"
        );
        let _ = engine2
            .observe_session_effect(
                &started_over,
                "obs:over".into(),
                latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                val_over,
                &lease2,
                39,
            )
            .unwrap();
        engine2.release_lease(&lease2).unwrap();
        drop(engine2);

        // Wipe `session_file_snapshots` directly to exercise transcript `sha256` fallback in Process 3!
        {
            let raw_conn = rusqlite::Connection::open(&db_path).unwrap();
            raw_conn
                .execute("DELETE FROM session_file_snapshots", [])
                .unwrap();
        }
        let engine3 = EngineBuilder::new()
            .workspace_root(root.path())
            .database_path(&db_path)
            .conversation_root(&conv_dir)
            .build()
            .unwrap();
        let snap3 = engine3.session_snapshot_v2(sid, None, 10).unwrap();
        let lease3 = engine3.acquire_session_lease(sid, 40, 60_000).unwrap();
        let tid_3 = TurnId::from_uuid(ids.next_uuid_v7());
        let resumed3 = match engine3
            .create_started_session_follow_up_v2_with_mode(
                Some(&latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7())),
                sid,
                tid_3,
                snap3.session_revision,
                "edit via transcript sha256 fallback",
                None,
                Some(latte_core::PermissionMode::FullAuto),
                &lease3,
                40,
            )
            .unwrap()
        {
            latte_core::CreateOutcome::Created(s) | latte_core::CreateOutcome::Replayed(s) => s,
        };
        let edit_eff_2: latte_core::EffectId = "eff-edit-2".parse().unwrap();
        let prep_edit_2 = engine3
            .prepare_or_reject_session_effect(
                SessionEffectRequest {
                    session_id: sid,
                    turn_id: tid_3,
                    expected_session_revision: resumed3.session_revision,
                    expected_turn_revision: resumed3.turns.last().unwrap().turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "prep:edit-2".into(),
                    authority: EffectAuthority {
                        effect_id: edit_eff_2.clone(),
                        tool_call_id: "call-edit-2".into(),
                        name: "edit_file".into(),
                        input: json!({
                            "path": "target.txt",
                            "before": "beta = 2",
                            "after": "beta = 3"
                        }),
                        attempt: 1,
                    },
                },
                &lease3,
                41,
            )
            .unwrap();
        let SessionEffectPrepareOutcome::Prepared(prepared_2) = prep_edit_2 else {
            panic!("expected transcript sha256 fallback to recover snapshot");
        };
        let started_edit_2 = engine3
            .start_session_effect(
                SessionEffectStartRequest {
                    session_id: sid,
                    turn_id: tid_3,
                    expected_session_revision: prepared_2.snapshot.session_revision,
                    expected_turn_revision: prepared_2.snapshot.turns.last().unwrap().turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "start:edit-2".into(),
                    effect_id: edit_eff_2,
                },
                prepared_2.operation_digest.clone(),
                &lease3,
                42,
            )
            .unwrap();
        let edit_val_2 = engine3
            .execute_started_session_effect(&started_edit_2, &lease3, &CancellationToken::new())
            .await
            .unwrap();
        let after_edit_2 = engine3
            .observe_session_effect(
                &started_edit_2,
                "obs:edit-2".into(),
                latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                edit_val_2,
                &lease3,
                43,
            )
            .unwrap()
            .snapshot;

        // Safety negative check: external disk edit makes the recovered snapshot stale ->
        // `execute_started_session_effect` fails closed (`Certified` stale error) before mutation!
        std::fs::write(root.path().join("target.txt"), "externally mutated\n").unwrap();
        let stale_eff: latte_core::EffectId = "eff-edit-stale".parse().unwrap();
        let SessionEffectPrepareOutcome::Prepared(prep_stale) = engine3
            .prepare_or_reject_session_effect(
                SessionEffectRequest {
                    session_id: sid,
                    turn_id: tid_3,
                    expected_session_revision: after_edit_2.session_revision,
                    expected_turn_revision: after_edit_2.turns.last().unwrap().turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "prep:edit-stale".into(),
                    authority: EffectAuthority {
                        effect_id: stale_eff.clone(),
                        tool_call_id: "call-edit-stale".into(),
                        name: "write_file".into(),
                        input: json!({
                            "path": "target.txt",
                            "content": "clobber\n"
                        }),
                        attempt: 1,
                    },
                },
                &lease3,
                44,
            )
            .unwrap()
        else {
            panic!("expected Prepared binding recovered expected_hash");
        };
        let started_stale = engine3
            .start_session_effect(
                SessionEffectStartRequest {
                    session_id: sid,
                    turn_id: tid_3,
                    expected_session_revision: prep_stale.snapshot.session_revision,
                    expected_turn_revision: prep_stale.snapshot.turns.last().unwrap().turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "start:edit-stale".into(),
                    effect_id: stale_eff,
                },
                prep_stale.operation_digest.clone(),
                &lease3,
                45,
            )
            .unwrap();
        let stale_exec = engine3
            .execute_started_session_effect(&started_stale, &lease3, &CancellationToken::new())
            .await
            .unwrap();
        assert!(
            !stale_exec.success && stale_exec.result.contains("file changed since read"),
            "external file modification must fail closed before disk write: {stale_exec:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("target.txt")).unwrap(),
            "externally mutated\n"
        );
    }

    #[test]
    fn effect_view_overwrites_untrusted_write_identity_metadata() {
        let authority = EffectAuthority {
            effect_id: "eff-forged-view".parse().unwrap(),
            tool_call_id: "call-forged-view".into(),
            name: "write_file".into(),
            input: json!({
                "path": "crlf.txt",
                "content": "alpha\r\nbeta\r\n",
                "content_bytes": 1,
                "content_sha256": "forged"
            }),
            attempt: 1,
        };

        let view = EffectView::from_authority(&authority);

        assert_eq!(view.input["content"], json!("alpha\nbeta\n"));
        assert_eq!(view.input["content_bytes"], json!(13));
        assert_eq!(
            view.input["content_sha256"],
            json!(sha256_hex(b"alpha\r\nbeta\r\n"))
        );
        assert_eq!(
            view.certified_content,
            Some(CertifiedContentIdentity {
                content_bytes: 13,
                content_sha256: sha256_hex(b"alpha\r\nbeta\r\n"),
            })
        );
        assert_eq!(
            serde_json::to_value(&view).unwrap()["certified_content"]["content_bytes"],
            json!(13)
        );
    }

    #[test]
    fn effect_view_removes_identity_metadata_without_certified_write_content() {
        let cases = [
            ("read_file", json!({"path": "a.txt"})),
            (
                "edit_file",
                json!({"path": "a.txt", "before": "a", "after": "b"}),
            ),
            ("write_file", json!({"path": "a.txt"})),
            ("write_file", json!({"path": "a.txt", "content": 42})),
        ];

        for (name, mut input) in cases {
            input["content_bytes"] = json!(1);
            input["content_sha256"] = json!("forged");
            let authority = EffectAuthority {
                effect_id: "eff-forged-view".parse().unwrap(),
                tool_call_id: "call-forged-view".into(),
                name: name.into(),
                input,
                attempt: 1,
            };

            let view = EffectView::from_authority(&authority);

            assert!(
                view.input.get("content_bytes").is_none(),
                "{name}: {view:?}"
            );
            assert!(
                view.input.get("content_sha256").is_none(),
                "{name}: {view:?}"
            );
            assert!(view.certified_content.is_none(), "{name}: {view:?}");
        }

        let legacy: EffectView = serde_json::from_value(json!({
            "effect_id": "eff-forged-view",
            "tool_call_id": "call-forged-view",
            "name": "write_file",
            "input": {
                "content_bytes": 6,
                "content_sha256": "forged"
            },
            "attempt": 1
        }))
        .unwrap();
        assert!(legacy.certified_content.is_none());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn legacy_transcript_reused_call_ids_and_large_unverified_repo_changed_files_do_not_cross_wire_or_drop()
     {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("state.db");
        let conv_dir = root.path().join("sessions");
        std::fs::write(root.path().join("a.txt"), "alpha_v1\n").unwrap();
        std::fs::write(root.path().join("b.txt"), "beta_v1\n").unwrap();
        let id_a = workspace::WorkspacePath::identity(&root.path().join("a.txt")).unwrap();
        let id_b = workspace::WorkspacePath::identity(&root.path().join("b.txt")).unwrap();

        let ids = SystemIdSource::default();
        let sid = SessionId::from_uuid(ids.next_uuid_v7());
        let tid_legacy = TurnId::from_uuid(ids.next_uuid_v7());

        // 1. Seed a legacy session transcript (NO `effect_id` and NO `round_id` anywhere) that
        //    reuses `tool_call_id = "dup"` across 3 rounds (`a.txt`, `b.txt`, and `list_directory`).
        {
            let engine = EngineBuilder::new()
                .workspace_root(root.path())
                .database_path(&db_path)
                .conversation_root(&conv_dir)
                .permission_mode(latte_core::PermissionMode::FullAuto)
                .build()
                .unwrap();
            let lease = engine.acquire_session_lease(sid, 1, 30_000).unwrap();
            let snap = engine
                .create_session_v2(
                    sid,
                    tid_legacy,
                    test_session_binding(),
                    "legacy dup call ids",
                    1,
                )
                .unwrap();
            let mut rev_s = snap.session_revision;
            let mut rev_t = snap.turns[0].turn_revision;
            let running = engine
                .commit_session_turn_update(
                    SessionCommitRequest {
                        session_id: sid,
                        turn_id: tid_legacy,
                        expected_session_revision: rev_s,
                        expected_turn_revision: rev_t,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        request_id: None,
                        effect_id: None,
                        update: CommitSessionTurnUpdate::Start {
                            source_key: "legacy:start".into(),
                        },
                    },
                    &lease,
                    2,
                )
                .unwrap()
                .snapshot;
            rev_s = running.session_revision;
            rev_t = running.turns[0].turn_revision;

            let legacy_cards = [
                (
                    "legacy:r1:assistant",
                    TranscriptKind::Assistant,
                    serde_json::json!({
                        "tool_calls": [{ "id": "dup", "name": "read_file", "input": { "path": "a.txt" } }]
                    }),
                ),
                (
                    "legacy:r1:res",
                    TranscriptKind::ToolResult,
                    serde_json::json!({
                        "tool_call_id": "dup",
                        "provider_content": serde_json::json!({
                            "content": "alpha_v1\n",
                            "sha256": id_a.hash,
                            "size": id_a.size
                        }).to_string()
                    }),
                ),
                (
                    "legacy:r2:call",
                    TranscriptKind::ToolCall,
                    serde_json::json!({
                        "tool_call_id": "dup",
                        "name": "read_file",
                        "input": { "path": "b.txt" }
                    }),
                ),
                (
                    "legacy:r2:res",
                    TranscriptKind::ToolResult,
                    serde_json::json!({
                        "tool_call_id": "dup",
                        "provider_content": serde_json::json!({
                            "content": "beta_v1\n",
                            "sha256": id_b.hash,
                            "size": id_b.size
                        }).to_string()
                    }),
                ),
                (
                    "legacy:r3:call",
                    TranscriptKind::ToolCall,
                    serde_json::json!({
                        "tool_call_id": "dup",
                        "name": "list_directory",
                        "input": { "path": "." }
                    }),
                ),
                (
                    "legacy:r3:res",
                    TranscriptKind::ToolResult,
                    serde_json::json!({
                        "tool_call_id": "dup",
                        "provider_content": "{\"entries\":[\"a.txt\",\"b.txt\"]}"
                    }),
                ),
            ];
            for (idx, (sk, kind, payload)) in legacy_cards.into_iter().enumerate() {
                let updated = engine
                    .commit_session_turn_update(
                        SessionCommitRequest {
                            session_id: sid,
                            turn_id: tid_legacy,
                            expected_session_revision: rev_s,
                            expected_turn_revision: rev_t,
                            command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                            request_id: None,
                            effect_id: None,
                            update: CommitSessionTurnUpdate::AppendTranscript {
                                source_key: sk.into(),
                                kind,
                                text: "legacy".into(),
                                payload: Some(payload),
                            },
                        },
                        &lease,
                        10 + u64::try_from(idx).unwrap(),
                    )
                    .unwrap()
                    .snapshot;
                rev_s = updated.session_revision;
                rev_t = updated.turns[0].turn_revision;
            }
            let _ = engine
                .commit_session_turn_update(
                    SessionCommitRequest {
                        session_id: sid,
                        turn_id: tid_legacy,
                        expected_session_revision: rev_s,
                        expected_turn_revision: rev_t,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        request_id: None,
                        effect_id: None,
                        update: CommitSessionTurnUpdate::Complete {
                            source_key: "legacy:complete".into(),
                            handoff: latte_core::Handoff {
                                summary: "done".into(),
                                files_changed: Vec::new(),
                                evidence: Vec::new(),
                            },
                        },
                    },
                    &lease,
                    25,
                )
                .unwrap();
            engine.release_lease(&lease).unwrap();
        }

        // Reopen engine cold (empty SQLite file_snapshots table -> forces `recover_from_transcript`):
        // both `a.txt` and `b.txt` must recover their own exact hashes (`id_a` vs `id_b`) without cross-wiring!
        {
            let reopened = EngineBuilder::new()
                .workspace_root(root.path())
                .database_path(&db_path)
                .conversation_root(&conv_dir)
                .permission_mode(latte_core::PermissionMode::FullAuto)
                .build()
                .unwrap();
            let snap_store = DurableSnapshotStore {
                storage: Arc::clone(&reopened.storage),
                conversation_store: reopened.conversation_store.clone(),
                workspace_root: root.path().to_path_buf(),
            };
            let rec_a = snap_store
                .recover_from_transcript(sid, "a.txt")
                .expect("recover a.txt");
            let rec_b = snap_store
                .recover_from_transcript(sid, "b.txt")
                .expect("recover b.txt");
            assert_eq!(rec_a.hash, id_a.hash);
            assert_eq!(rec_b.hash, id_b.hash);
            assert_ne!(rec_a.hash, rec_b.hash);
        }

        // 2. Large unverified workspace (> 4,096 files): `capture_lazy_turn_baseline` must NOT skip
        //    and drop changed files; `session_turn_changed_files` must report shell-created/edited paths!
        let large_dir = tempfile::tempdir().unwrap();
        for bucket in 0..42_u32 {
            let sub = large_dir.path().join(format!("pkg_{bucket:02}"));
            std::fs::create_dir_all(&sub).unwrap();
            for item in 0..100_u32 {
                std::fs::write(sub.join(format!("f_{item:03}.txt")), "seed\n").unwrap();
            }
        }
        let large_engine = EngineBuilder::new()
            .workspace_root(large_dir.path())
            .permission_mode(latte_core::PermissionMode::FullAuto)
            .build()
            .unwrap();
        let large_session = SessionId::from_uuid(ids.next_uuid_v7());
        let large_turn = TurnId::from_uuid(ids.next_uuid_v7());
        let large_lease = large_engine
            .acquire_session_lease(large_session, 1, 30_000)
            .unwrap();
        let large_init = large_engine
            .create_session_v2(
                large_session,
                large_turn,
                test_session_binding(),
                "large unverified repo mutation",
                1,
            )
            .unwrap();
        let large_running = large_engine
            .commit_session_turn_update(
                SessionCommitRequest {
                    session_id: large_session,
                    turn_id: large_turn,
                    expected_session_revision: large_init.session_revision,
                    expected_turn_revision: large_init.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    request_id: None,
                    effect_id: None,
                    update: CommitSessionTurnUpdate::Start {
                        source_key: "large:start".into(),
                    },
                },
                &large_lease,
                2,
            )
            .unwrap()
            .snapshot;
        let proc_eff: latte_core::EffectId = "eff-large-proc".parse().unwrap();
        let proc_req = SessionEffectRequest {
            session_id: large_session,
            turn_id: large_turn,
            expected_session_revision: large_running.session_revision,
            expected_turn_revision: large_running.turns[0].turn_revision,
            command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
            source_key: "large:prep-proc".into(),
            authority: EffectAuthority {
                effect_id: proc_eff.clone(),
                tool_call_id: "call-large-proc".into(),
                name: "process".into(),
                input: json!({ "shell": "echo mutate > shell_out.txt" }),
                attempt: 1,
            },
        };
        #[cfg(unix)]
        {
            let SessionEffectPrepareOutcome::Prepared(prep_proc) = large_engine
                .prepare_or_reject_session_effect(proc_req, &large_lease, 3)
                .unwrap()
            else {
                panic!("expected Prepared process in FullAuto on Unix");
            };
            let started_proc = large_engine
                .start_session_effect(
                    SessionEffectStartRequest {
                        session_id: large_session,
                        turn_id: large_turn,
                        expected_session_revision: prep_proc.snapshot.session_revision,
                        expected_turn_revision: prep_proc.snapshot.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        source_key: "large:start-proc".into(),
                        effect_id: proc_eff,
                    },
                    prep_proc.operation_digest,
                    &large_lease,
                    4,
                )
                .unwrap();
            large_engine
                .execute_started_session_effect(
                    &started_proc,
                    &large_lease,
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
        }
        #[cfg(windows)]
        {
            assert!(
                matches!(
                    large_engine
                        .prepare_or_reject_session_effect(proc_req, &large_lease, 3)
                        .unwrap(),
                    SessionEffectPrepareOutcome::Rejected { .. }
                ),
                "Windows process execution must remain fail-closed before Prepared"
            );
            large_engine
                .ensure_process_baseline(large_turn, &CancellationToken::new())
                .await
                .unwrap();
        }
        let mutated_path = large_dir.path().join("pkg_00/f_005.txt");
        let original_modified = std::fs::metadata(&mutated_path)
            .unwrap()
            .modified()
            .unwrap();
        // Keep both the byte length and mtime identical to the seed (`"seed\n"`);
        // only the content changes. Metadata-only baselines must not miss this.
        std::fs::write(&mutated_path, "SHLL\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&mutated_path)
            .unwrap()
            .set_modified(original_modified)
            .unwrap();
        std::fs::write(large_dir.path().join("shell_out.txt"), "created_by_shell\n").unwrap();
        let large_changed = large_engine.session_turn_changed_files(large_turn).unwrap();
        assert_eq!(
            large_changed,
            vec!["pkg_00/f_005.txt".to_owned(), "shell_out.txt".to_owned()],
            "large unverified workspace (>4,096 files) must report same-size, timestamp-preserved rewrites"
        );
        let (baseline_state, _, _) = large_engine
            .storage
            .session_turn_mutation_summary(large_turn)
            .unwrap();
        assert_eq!(
            baseline_state,
            storage::TurnBaselineState::Captured,
            "new large-repo baselines must contain content hashes, not metadata-only identities"
        );

        // 3. `EffectView::from_authority` preserves exact pre-redaction `content_bytes` and
        //    `content_sha256` for `write_file` even when `redact_session_value` strips `\r`!
        let crlf_auth = EffectAuthority {
            effect_id: "eff-crlf-view".parse().unwrap(),
            tool_call_id: "call-crlf-view".into(),
            name: "write_file".into(),
            input: json!({
                "path": "crlf.txt",
                "content": "alpha\r\nbeta\r\n"
            }),
            attempt: 1,
        };
        let crlf_view = EffectView::from_authority(&crlf_auth);
        assert_eq!(crlf_view.input["content"], json!("alpha\nbeta\n"));
        assert_eq!(crlf_view.input["content_bytes"], json!(13));
        assert_eq!(
            crlf_view.input["content_sha256"],
            json!(sha256_hex(b"alpha\r\nbeta\r\n"))
        );

        // 4. `TurnBaselineState::Skipped` with a mutating `process` fails closed even in an
        //    unverified repository instead of fabricating an empty `files_changed` handoff!
        #[cfg(unix)]
        {
            let skip_session = SessionId::from_uuid(ids.next_uuid_v7());
            let skip_turn = TurnId::from_uuid(ids.next_uuid_v7());
            let skip_lease = large_engine
                .acquire_session_lease(skip_session, 10, 60_000)
                .unwrap();
            let skip_init = large_engine
                .create_session_v2(
                    skip_session,
                    skip_turn,
                    test_session_binding(),
                    "skipped baseline fail-closed check",
                    10,
                )
                .unwrap();
            let skip_running = large_engine
                .commit_session_turn_update(
                    SessionCommitRequest {
                        session_id: skip_session,
                        turn_id: skip_turn,
                        expected_session_revision: skip_init.session_revision,
                        expected_turn_revision: skip_init.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        request_id: None,
                        effect_id: None,
                        update: CommitSessionTurnUpdate::Start {
                            source_key: "skip:start".into(),
                        },
                    },
                    &skip_lease,
                    11,
                )
                .unwrap()
                .snapshot;
            large_engine
                .storage
                .mark_turn_baseline_skipped(skip_turn)
                .unwrap();
            let skip_eff: latte_core::EffectId = "eff-skip-proc".parse().unwrap();
            let SessionEffectPrepareOutcome::Prepared(skip_prep) = large_engine
                .prepare_or_reject_session_effect(
                    SessionEffectRequest {
                        session_id: skip_session,
                        turn_id: skip_turn,
                        expected_session_revision: skip_running.session_revision,
                        expected_turn_revision: skip_running.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        source_key: "skip:prep-proc".into(),
                        authority: EffectAuthority {
                            effect_id: skip_eff.clone(),
                            tool_call_id: "call-skip-proc".into(),
                            name: "process".into(),
                            input: json!({ "shell": "echo x > y.txt" }),
                            attempt: 1,
                        },
                    },
                    &skip_lease,
                    12,
                )
                .unwrap()
            else {
                panic!("expected Prepared process on Unix");
            };
            let _ = large_engine
                .start_session_effect(
                    SessionEffectStartRequest {
                        session_id: skip_session,
                        turn_id: skip_turn,
                        expected_session_revision: skip_prep.snapshot.session_revision,
                        expected_turn_revision: skip_prep.snapshot.turns[0].turn_revision,
                        command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                        source_key: "skip:start-proc".into(),
                        effect_id: skip_eff,
                    },
                    skip_prep.operation_digest,
                    &skip_lease,
                    13,
                )
                .unwrap();
            assert!(
                large_engine.session_turn_changed_files(skip_turn).is_err(),
                "Skipped baseline after mutating process must fail closed instead of returning empty changed list"
            );
            large_engine.release_lease(&skip_lease).unwrap();
        }

        large_engine.release_lease(&large_lease).unwrap();
    }

    #[test]
    fn mode1_large_file_baselines_support_legacy_and_exact_identities() {
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("large.bin");
        let file_len = 16 * 1024 * 1024 + 1;
        std::fs::write(&file, vec![7_u8; file_len]).unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .permission_mode(latte_core::PermissionMode::FullAuto)
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let legacy_turn = TurnId::from_uuid(ids.next_uuid_v7());
        engine
            .create_session_v2(
                session_id,
                legacy_turn,
                test_session_binding(),
                "legacy large-file baseline",
                1,
            )
            .unwrap();

        let exact = engine.workspace_manifest().unwrap();
        assert_eq!(exact.len(), 1);
        let key = exact.keys().next().unwrap().clone();
        let metadata = std::fs::metadata(&file).unwrap();
        let modified = metadata.modified().unwrap();
        let modified_ns = modified
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let legacy_hash = format!(
            "{:x}",
            Sha256::digest(format!("oversized:{}:{modified_ns}", metadata.len()).as_bytes())
        );
        let mut legacy_baseline = exact.clone();
        legacy_baseline.insert(key, legacy_hash);
        engine
            .storage
            .store_lazy_turn_baseline_with_mode(legacy_turn, &legacy_baseline, 1)
            .unwrap();

        let changed = engine.session_turn_changed_files(legacy_turn).unwrap();
        assert!(
            changed.is_empty(),
            "legacy oversized identities must remain comparable after the content-hash migration: {changed:?}"
        );

        // The verification digest and changed paths must come from the same
        // stable scan. A mutation observed only after that scan must not leak
        // into the handoff list from a third manifest read.
        let late_path = dir.path().join("late.txt");
        let hook_path = late_path.clone();
        let hook_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_calls = Arc::clone(&hook_calls);
        engine.set_completion_hook(move |stage| {
            if stage == 3 {
                observed_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::fs::write(&hook_path, "late mutation").unwrap();
            }
        });
        let (_, verification_changes) = engine
            .targeted_session_verification_snapshot(legacy_turn, None)
            .unwrap();
        engine.set_completion_hook(|_| {});
        assert_eq!(hook_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            verification_changes.is_empty(),
            "verification handoff used a later scan: {verification_changes:?}"
        );
        std::fs::remove_file(late_path).unwrap();

        let exact_session = SessionId::from_uuid(ids.next_uuid_v7());
        let exact_turn = TurnId::from_uuid(ids.next_uuid_v7());
        engine
            .create_session_v2(
                exact_session,
                exact_turn,
                test_session_binding(),
                "exact mode1 large-file baseline",
                1,
            )
            .unwrap();
        engine
            .storage
            .store_lazy_turn_baseline_with_mode(exact_turn, &exact, 1)
            .unwrap();
        assert!(
            engine
                .session_turn_changed_files(exact_turn)
                .unwrap()
                .is_empty()
        );

        // Mode 1 also covered the intermediate all-content-hash format. It
        // must retain same-size/timestamp-preserving rewrite detection.
        std::fs::write(&file, vec![8_u8; file_len]).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(
            engine.session_turn_changed_files(exact_turn).unwrap(),
            vec!["large.bin".to_owned()]
        );
    }

    #[test]
    fn uncertain_process_baselines_require_configured_verification() {
        for state in [
            storage::TurnBaselineState::LegacyContent,
            storage::TurnBaselineState::Uncaptured,
        ] {
            assert!(baseline_requires_verification(true, state, true));
            assert!(!baseline_requires_verification(false, state, true));
            assert!(!baseline_requires_verification(true, state, false));
        }
        assert!(!baseline_requires_verification(
            true,
            storage::TurnBaselineState::Captured,
            true
        ));
    }

    #[test]
    fn baseline_scan_failures_before_spawn_are_certified() {
        let interrupted = ToolError::Io(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "scan cancelled",
        ));
        for error in [
            interrupted,
            ToolError::WorkspaceUnstable("file changed".into()),
        ] {
            assert!(matches!(
                certified_baseline_scan_error(&error),
                SessionEffectExecutionError::CertifiedBeforeSpawn(message)
                    if message.contains("failed before process spawn")
            ));
        }
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn certified_not_spawned_failure_is_not_a_mutating_process() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("existing.txt"), "already here\n").unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .permission_mode(latte_core::PermissionMode::FullAuto)
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let lease = engine.acquire_session_lease(session_id, 1, 30_000).unwrap();
        let initial = engine
            .create_session_v2(
                session_id,
                turn_id,
                test_session_binding(),
                "not spawned",
                1,
            )
            .unwrap();
        let running = engine
            .commit_session_turn_update(
                SessionCommitRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: initial.session_revision,
                    expected_turn_revision: initial.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    request_id: None,
                    effect_id: None,
                    update: CommitSessionTurnUpdate::Start {
                        source_key: "not-spawned:start-turn".into(),
                    },
                },
                &lease,
                2,
            )
            .unwrap()
            .snapshot;
        let effect_id: latte_core::EffectId = "eff-not-spawned".parse().unwrap();
        let SessionEffectPrepareOutcome::Prepared(prepared) = engine
            .prepare_or_reject_session_effect(
                SessionEffectRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: running.session_revision,
                    expected_turn_revision: running.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "not-spawned:prepare".into(),
                    authority: EffectAuthority {
                        effect_id: effect_id.clone(),
                        tool_call_id: "call-not-spawned".into(),
                        name: "process".into(),
                        input: json!({"shell": "touch should_not_exist.txt"}),
                        attempt: 1,
                    },
                },
                &lease,
                3,
            )
            .unwrap()
        else {
            panic!("expected process preparation in FullAuto");
        };
        let started = engine
            .start_session_effect(
                SessionEffectStartRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: prepared.snapshot.session_revision,
                    expected_turn_revision: prepared.snapshot.turns[0].turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    source_key: "not-spawned:start-effect".into(),
                    effect_id: effect_id.clone(),
                },
                prepared.operation_digest,
                &lease,
                4,
            )
            .unwrap();
        engine
            .observe_session_effect(
                &started,
                "not-spawned:observe".into(),
                latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                SessionEffectObservedValue {
                    success: false,
                    result: json!({"error": "baseline persist failed"}).to_string(),
                    payload: Some(json!({
                        "error": "baseline persist failed",
                        "not_spawned": true,
                    })),
                },
                &lease,
                5,
            )
            .unwrap();

        let (baseline, _, mutating) = engine
            .storage
            .session_turn_mutation_summary(turn_id)
            .unwrap();
        assert_eq!(baseline, storage::TurnBaselineState::Uncaptured);
        assert!(!mutating);
        assert!(
            engine
                .session_turn_changed_files(turn_id)
                .unwrap()
                .is_empty()
        );
        assert!(!dir.path().join("should_not_exist.txt").exists());

        engine
            .storage
            .set_effect_observation_state_for_test(effect_id.as_str(), "observed_failed", None)
            .unwrap();
        let (_, _, mutating) = engine
            .storage
            .session_turn_mutation_summary(turn_id)
            .unwrap();
        assert!(mutating, "ordinary observed failures stay conservative");
        assert_eq!(
            engine.session_turn_changed_files(turn_id).unwrap(),
            vec!["existing.txt".to_owned()]
        );

        engine
            .storage
            .set_effect_observation_state_for_test(effect_id.as_str(), "started", None)
            .unwrap();
        let (_, _, mutating) = engine
            .storage
            .session_turn_mutation_summary(turn_id)
            .unwrap();
        assert!(mutating, "started effects remain uncertain");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_verification_completion_stops_waiting_for_operation_gate() {
        let dir = tempfile::tempdir().unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let lease = engine.acquire_session_lease(session_id, 1, 30_000).unwrap();
        let snapshot = engine
            .create_session_v2(
                session_id,
                turn_id,
                test_session_binding(),
                "cancelled gate wait",
                1,
            )
            .unwrap();
        let gate = Arc::clone(&engine.operation_gate)
            .acquire_owned()
            .await
            .unwrap();
        let worker_engine = engine.clone();
        let worker_snapshot = snapshot.clone();
        let worker_lease = lease.clone();
        let cancellation = CancellationToken::new();
        let worker_cancellation = cancellation.clone();
        let worker = tokio::task::spawn_blocking(move || {
            worker_engine.complete_session_verified_cancellable(
                &worker_snapshot,
                "must not wait forever".into(),
                "eff-cancelled-verification".parse().unwrap(),
                &worker_lease,
                2,
                &worker_cancellation,
            )
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancellation.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), worker)
            .await
            .expect("cancellation did not interrupt the operation-gate wait")
            .unwrap();
        assert!(matches!(
            result,
            Err(StorageError::InvalidData(message))
                if message == "operation wait cancelled"
        ));
        drop(gate);
    }

    #[tokio::test]
    async fn cancelled_baseline_capture_is_certified_and_leaves_no_partial_manifest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file.txt"), "content\n").unwrap();
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .permission_mode(latte_core::PermissionMode::FullAuto)
            .build()
            .unwrap();
        let ids = SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        engine
            .create_session_v2(
                session_id,
                turn_id,
                test_session_binding(),
                "cancelled baseline capture",
                1,
            )
            .unwrap();

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(
            engine
                .session_turn_changes_cancellable(turn_id, &cancelled)
                .unwrap_err()
                .to_string()
                .contains("cancelled")
        );
        let error = engine
            .ensure_process_baseline(turn_id, &cancelled)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            SessionEffectExecutionError::CertifiedBeforeSpawn(message)
                if message.contains("cancelled before workspace baseline capture")
        ));
        assert!(!engine.storage.is_turn_baseline_captured(turn_id).unwrap());

        engine
            .ensure_process_baseline(turn_id, &CancellationToken::new())
            .await
            .unwrap();
        assert!(engine.storage.is_turn_baseline_captured(turn_id).unwrap());
        assert!(
            engine
                .session_turn_changed_files(turn_id)
                .unwrap()
                .is_empty()
        );
    }
}
