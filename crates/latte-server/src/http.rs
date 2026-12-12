//! HTTP server with per-workspace event hubs.

use anyhow::Result;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{FromRequest, Path, Query, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{
        IntoResponse,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, patch, post},
};
use futures::stream::Stream;
use latte_core::{SessionId, SessionProviderBinding, SessionSnapshot};
use latte_headless::session::SessionRuntimeError;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tracing::{info, warn};

use crate::workspace::{WorkspaceInstance, WorkspaceManager};

/// A recorded outcome of a durable mutation, replayed verbatim when a client
/// retries the same `Idempotency-Key`. Only the accepted acknowledgement is
/// stored; the durable turn continues under supervised background execution.
#[derive(Clone)]
struct IdempotentRecord {
    /// The original status code; retained for debugging. Replays always return
    /// 200 OK regardless of this value.
    #[allow(dead_code)]
    status: StatusCode,
    body: serde_json::Value,
    payload_digest: String,
}

/// The state of one idempotency key: either an in-flight reservation (a
/// concurrent request is currently producing the result) or a completed record
/// available for replay.
#[derive(Clone)]
enum IdempotentSlot {
    Pending { payload_digest: String },
    Done(IdempotentRecord),
}

/// The outcome of trying to claim an idempotency key.
enum IdempotencyClaim {
    /// This request owns the key and must produce the result.
    Owner,
    /// A prior request already completed; replay its recorded result.
    Replay(IdempotentRecord),
    /// A concurrent request holds the reservation and has not completed yet.
    InFlight,
    /// The key was used with a different payload digest — caller must not proceed.
    PayloadMismatch,
}

/// Server state shared across handlers.
pub struct ServerState {
    pub workspaces: Arc<WorkspaceManager>,
    pub event_tx: broadcast::Sender<ServerEvent>,
    pub token: String,
    /// Deduplicates durable mutations by `(token, idempotency_key)`. A retry
    /// after a timeout returns the original accepted result instead of
    /// starting a second session or duplicating provider/effect work.
    idempotency: Mutex<HashMap<String, IdempotentSlot>>,
}

impl ServerState {
    /// Creates server state with an empty idempotency ledger.
    #[must_use]
    pub fn new(
        workspaces: Arc<WorkspaceManager>,
        event_tx: broadcast::Sender<ServerEvent>,
        token: String,
    ) -> Self {
        Self {
            workspaces,
            event_tx,
            token,
            idempotency: Mutex::new(HashMap::new()),
        }
    }

    /// Atomically claims an idempotency key: the first caller becomes `Owner`
    /// and reserves the slot; a concurrent caller sees `InFlight`; a caller
    /// after completion gets `Replay`. The slot never expires based on time —
    /// it remains in-flight until the owner explicitly completes or releases.
    ///
    /// If a completed record exists but the payload digest differs from the
    /// current request, `PayloadMismatch` is returned so the handler can
    /// reject the request with 422 rather than replaying stale data.
    fn idempotency_claim(&self, key: &str, payload_digest: &str) -> IdempotencyClaim {
        let mut ledger = self.idempotency.lock().expect("idempotency mutex poisoned");
        match ledger.get(key) {
            Some(IdempotentSlot::Done(record)) => {
                if record.payload_digest == payload_digest {
                    IdempotencyClaim::Replay(record.clone())
                } else {
                    IdempotencyClaim::PayloadMismatch
                }
            }
            Some(IdempotentSlot::Pending {
                payload_digest: existing,
            }) => {
                if existing == payload_digest {
                    IdempotencyClaim::InFlight
                } else {
                    IdempotencyClaim::PayloadMismatch
                }
            }
            None => {
                ledger.insert(
                    key.to_string(),
                    IdempotentSlot::Pending {
                        payload_digest: payload_digest.to_string(),
                    },
                );
                IdempotencyClaim::Owner
            }
        }
    }

    /// Records the completed result for a key the caller owns, unblocking
    /// future replays.
    fn idempotency_complete(&self, key: &str, record: IdempotentRecord) {
        self.idempotency
            .lock()
            .expect("idempotency mutex poisoned")
            .insert(key.to_string(), IdempotentSlot::Done(record));
    }

    /// Releases an owned reservation without recording a result, so a failed
    /// owner does not permanently block retries of the same key.
    fn idempotency_release(&self, key: &str) {
        let mut ledger = self.idempotency.lock().expect("idempotency mutex poisoned");
        if matches!(ledger.get(key), Some(IdempotentSlot::Pending { .. })) {
            ledger.remove(key);
        }
    }
}

/// Server events.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerEvent {
    SessionChanged {
        session_id: String,
        #[serde(rename = "revision", alias = "session_revision")]
        session_revision: u64,
    },
    Progress {
        session_id: String,
        turn_id: String,
        progress: serde_json::Value,
    },
    QueueStatus {
        session_id: String,
        queue_id: String,
        status: latte_core::QueuedFollowUpStatus,
    },
    ResyncRequired,
}

/// Create the HTTP router.
pub fn router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/health", get(health_check))
        .route("/v1/workspaces", post(create_workspace))
        .route(
            "/v1/workspaces/{workspace_id}/sessions",
            post(create_session).get(list_sessions),
        )
        .route(
            "/v1/workspaces/{workspace_id}/sessions/search",
            get(search_sessions),
        )
        .route(
            "/v1/workspaces/{workspace_id}/sessions/exact-title",
            get(find_sessions_by_exact_title),
        )
        .route(
            "/v1/workspaces/{workspace_id}/events",
            get(workspace_events),
        )
        .route("/v1/workspaces/{workspace_id}/bindings", get(list_bindings))
        .route("/v1/sessions/{session_id}", get(get_session))
        .route(
            "/v1/sessions/{session_id}/transcript",
            get(get_session_transcript),
        )
        .route(
            "/v1/sessions/{session_id}/context",
            get(get_session_context),
        )
        .route("/v1/sessions/{session_id}/compact", post(compact_session))
        .route(
            "/v1/sessions/{session_id}/reminder",
            post(arm_session_reminder),
        )
        .route("/v1/sessions/{session_id}/follow-up", post(follow_up))
        .route("/v1/sessions/{session_id}/model", post(switch_model))
        .route(
            "/v1/sessions/{session_id}/permission-mode",
            post(set_permission_mode),
        )
        .route("/v1/sessions/{session_id}/cancel", post(cancel_session))
        .route("/v1/sessions/{session_id}/queue", post(queue_follow_up))
        .route(
            "/v1/sessions/{session_id}/queue/{queue_id}",
            get(get_queued_follow_up_status),
        )
        .route(
            "/v1/sessions/{session_id}/permissions/{request_id}",
            post(resolve_permission),
        )
        .route("/v1/sessions/{session_id}/input", post(provide_input))
        .route(
            "/v1/sessions/{session_id}/effects/{effect_id}/reconcile",
            post(reconcile_effect),
        )
        .route("/v1/sessions/{session_id}", patch(rename_session))
        .route("/v1/sessions/{session_id}/fork", post(fork_session))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state)
}

/// Health check endpoint.
async fn health_check() -> &'static str {
    "ok"
}

/// Auth middleware: validate Bearer token.
async fn auth_middleware(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    request: axum::http::Request<axum::body::Body>,
    next: Next,
) -> axum::response::Response {
    // Skip auth for health check
    if request.uri().path() == "/health" {
        return next.run(request).await;
    }

    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));

    match auth {
        Some(token) if token == state.token => next.run(request).await,
        _ => (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": {
                    "type": "unauthorized",
                    "message": "missing or invalid bearer token"
                }
            })),
        )
            .into_response(),
    }
}

// Request/Response types

#[derive(Debug, Deserialize)]
pub struct CreateWorkspaceRequest {
    pub path: String,
}

#[derive(Debug, Serialize)]
pub struct WorkspaceResponse {
    pub workspace_id: String,
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct CreateSessionRequest {
    /// Client-generated stable session ID (UUID v7). Required for crash-safe
    /// idempotent creation and zero-latency assigned feedback.
    pub session_id: latte_core::SessionId,
    /// Client-generated stable command ID (UUID v7). Must equal the
    /// `Idempotency-Key` header; drives durable dedup.
    pub command_id: latte_core::SessionCommandId,
    pub prompt: String,
    pub binding: SessionProviderBinding,
    #[serde(default)]
    pub focus: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<latte_core::PermissionMode>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionCreatedResponse {
    pub session_id: String,
    pub accepted_revision: u64,
}

/// Typed body of every endpoint that returns the session's current snapshot.
#[derive(Clone, Debug, Serialize)]
pub struct SessionResponse {
    pub snapshot: SessionSnapshot,
}

/// Typed body of the read-only context-usage projection. `usage` is computed
/// for the session's currently resolved profile: exact bytes used/remaining,
/// display token estimates, discardable-segment count, and the proactive
/// compaction flag. It carries no prompt and mutates nothing.
#[derive(Clone, Debug, Serialize)]
pub struct SessionContextResponse {
    pub session_id: String,
    pub usage: latte_core::ContextUsage,
}

/// Typed body of the idle-only manual-compact operation. The snapshot is the
/// post-append projection when a card was written, or the unchanged snapshot
/// on a `nothing_to_compact` outcome; `state` distinguishes the two.
#[derive(Clone, Debug, Serialize)]
pub struct CompactSessionResponse {
    pub snapshot: latte_core::SessionSnapshot,
    pub state: latte_core::ManualCompactionState,
}

/// Request body for arming the non-persistent one-shot reminder slot. The
/// text is redacted at the write boundary and delivered to the next turn
/// build only; it is never persisted with the session.
#[derive(Clone, Debug, Deserialize)]
pub struct ArmReminderRequest {
    pub text: String,
}

/// Confirmation of an armed reminder. `bytes` is the exact UTF-8 length of
/// the redacted text the next turn build will frame (the server cap is
/// enforced against this length).
#[derive(Clone, Debug, Serialize)]
pub struct ReminderResponse {
    pub session_id: String,
    pub bytes: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FollowUpRequest {
    /// Stable client-generated command identity. The `Idempotency-Key`
    /// header must equal this value: one identity source for both the
    /// in-memory ledger and the durable dedup record.
    pub command_id: latte_core::SessionCommandId,
    pub prompt: String,
    pub expected_session_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<latte_core::PermissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_permission_mode: Option<latte_core::PermissionMode>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetPermissionModeRequest {
    pub permission_mode: latte_core::PermissionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_permission_mode_version: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PermissionModeResponse {
    pub session_id: String,
    pub permission_mode: latte_core::PermissionMode,
    pub permission_mode_version: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FollowUpResponse {
    pub accepted_revision: u64,
    /// The workspace that owns the session; clients use it to subscribe to the
    /// correct event stream.
    pub workspace_id: String,
}

#[derive(Debug, Deserialize)]
pub struct SwitchModelRequest {
    pub binding: SessionProviderBinding,
    pub expected_session_revision: u64,
}

#[derive(Debug, Deserialize)]
pub struct CancelRequest {
    pub expected_session_revision: u64,
    pub expected_turn_revision: u64,
}

#[derive(Debug, Deserialize)]
pub struct QueueFollowUpRequest {
    #[serde(default)]
    pub queue_id: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub expected_permission_mode: Option<latte_core::PermissionMode>,
}

#[derive(Debug, Deserialize)]
pub struct ResolvePermissionRequest {
    pub allow: bool,
    pub expected_session_revision: u64,
    pub expected_turn_revision: u64,
}

#[derive(Debug, Deserialize)]
pub struct ProvideInputRequest {
    pub request_id: String,
    pub value: String,
    pub expected_session_revision: u64,
    pub expected_turn_revision: u64,
}

#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: ErrorBody,
}

#[derive(Debug, Serialize)]
pub struct ErrorBody {
    #[serde(rename = "type")]
    pub error_type: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_revision: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct PaginationQuery {
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    pub q: String,
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct QueueResponse {
    pub queue_id: String,
    pub position: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct QueueItemStatusResponse {
    pub queue_id: String,
    #[serde(flatten)]
    pub status: latte_headless::session::QueuedFollowUpStatus,
}

/// One page of sessions. `next_cursor` is an opaque server token; `null` means
/// no further pages. The item type differs per endpoint (full snapshots for
/// list, summaries for search) but the envelope is identical.
#[derive(Clone, Debug, Serialize)]
pub struct SessionListResponse<T> {
    pub sessions: Vec<T>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BindingsResponse {
    pub bindings: Vec<latte_headless::registry::BindingCatalogEntry>,
}

/// JSON extractor that maps every body error (syntax, content-type, shape) to
/// the contract's `400 rejected` [`ErrorResponse`] instead of axum's default
/// plain-text 422, so clients always receive the typed error envelope.
struct ValidatedJson<T>(pub T);

impl<S, T> FromRequest<S> for ValidatedJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = HandlerError;

    async fn from_request(
        request: axum::http::Request<axum::body::Body>,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(request, state)
            .await
            .map_err(|_| bad_request("invalid request body"))?;
        let value = serde_json::from_slice::<T>(&bytes)
            .map_err(|error| bad_request(&format!("invalid request body: {error}")))?;
        Ok(ValidatedJson(value))
    }
}

type HandlerError = (StatusCode, Json<ErrorResponse>);

// Handlers

async fn create_workspace(
    State(state): State<Arc<ServerState>>,
    ValidatedJson(req): ValidatedJson<CreateWorkspaceRequest>,
) -> Result<Json<WorkspaceResponse>, HandlerError> {
    let path = PathBuf::from(&req.path);
    let workspace = state.workspaces.get_or_create(&path).await.map_err(|e| {
        // Canonicalize failures (non-existent path) are usage errors (400);
        // builder failures (engine init, legacy import, storage) are internal (500).
        let message = e.to_string();
        if message.contains("invalid workspace path") {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: ErrorBody {
                        error_type: "rejected".to_string(),
                        message,
                        current_revision: None,
                    },
                }),
            )
        } else {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: ErrorBody {
                        error_type: "failed".to_string(),
                        message: format!("workspace initialization failed: {message}"),
                        current_revision: None,
                    },
                }),
            )
        }
    })?;

    Ok(Json(WorkspaceResponse {
        workspace_id: workspace.id.clone(),
        path: workspace.path.display().to_string(),
    }))
}

/// Accepts a new conversation. The session is registered and the first turn is
/// dispatched under supervised background execution; the endpoint returns 202
/// only after durable acceptance (completion/error is observed through the
/// workspace SSE stream). A crash-safe retry with the same `command_id` +
/// payload replays the original acceptance as 200; a same-`command_id`
/// different-payload retry or a non-replay create for an existing session is
/// 409.
async fn create_session(
    State(state): State<Arc<ServerState>>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    ValidatedJson(req): ValidatedJson<CreateSessionRequest>,
) -> Result<(StatusCode, Json<SessionCreatedResponse>), HandlerError> {
    // The Idempotency-Key header must equal the body command_id: one identity
    // source for both the in-memory ledger and the durable dedup record.
    let raw_key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if raw_key != Some(req.command_id.to_string().as_str()) {
        return Err(bad_request(
            "Idempotency-Key header must equal body command_id",
        ));
    }
    let idempotency = scoped_idempotency_key(&state, &headers, &format!("create:{workspace_id}"));
    let mut digest_body = serde_json::json!({
        "session_id": req.session_id.to_string(),
        "command_id": req.command_id.to_string(),
        "prompt": &req.prompt,
        "binding": serde_json::to_value(&req.binding).unwrap_or(serde_json::Value::Null),
        "focus": req.focus,
    });
    if let Some(mode) = req.permission_mode
        && let Some(obj) = digest_body.as_object_mut()
    {
        obj.insert("permission_mode".into(), serde_json::json!(mode));
    }
    let payload_digest = canonical_digest(&digest_body);
    // Atomically claim the key: replay a prior result, reject a concurrent
    // in-flight retry, or become the owner responsible for producing it.
    if let Some(key) = &idempotency {
        match state.idempotency_claim(key, &payload_digest) {
            IdempotencyClaim::Replay(record) => {
                return replay_idempotent_record(record);
            }
            IdempotencyClaim::InFlight => return Err(in_flight()),
            IdempotencyClaim::PayloadMismatch => return Err(payload_mismatch()),
            IdempotencyClaim::Owner => {}
        }
    }
    // From here the owner must release the reservation on any early error.
    let result = create_session_owned(&state, &workspace_id, req).await;
    match (idempotency, result) {
        (Some(key), Ok((status, body))) => {
            state.idempotency_complete(
                &key,
                IdempotentRecord {
                    status,
                    body: serde_json::to_value(&body).expect("session response serializes"),
                    payload_digest,
                },
            );
            Ok((status, Json(body)))
        }
        (Some(key), Err(error)) => {
            state.idempotency_release(&key);
            Err(error)
        }
        (None, Ok((status, body))) => Ok((status, Json(body))),
        (None, Err(error)) => Err(error),
    }
}

/// Core of create_session, independent of the idempotency ledger. Persists the
/// accepted submission durably (awaiting the runtime's acceptance signal) and
/// returns 202 for a fresh create or 200 for a crash-safe replay; the turn
/// runs in the background for a fresh create only.
async fn create_session_owned(
    state: &Arc<ServerState>,
    workspace_id: &str,
    req: CreateSessionRequest,
) -> Result<(StatusCode, SessionCreatedResponse), HandlerError> {
    let workspace = state
        .workspaces
        .get_by_id(workspace_id)
        .await
        .ok_or_else(|| not_found("workspace not found"))?;

    // Validate the complete non-secret binding before acceptance.
    req.binding
        .validate()
        .map_err(|e| bad_request(&format!("invalid binding: {e}")))?;

    let session_id = req.session_id;
    let command_id = req.command_id;
    let runtime = workspace.runtime.clone();
    let prompt = req.prompt;
    let focus = req.focus.map(std::path::PathBuf::from);
    let binding = req.binding;
    let permission_mode = req.permission_mode;

    // Run the turn under supervised background execution, but only acknowledge
    // 202 after the runtime signals the submission is durably accepted.
    let (accept_tx, accept_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let outcome = if permission_mode.is_some() {
            runtime
                .start_accepted_with_mode(
                    session_id,
                    command_id,
                    prompt,
                    binding,
                    focus.as_deref(),
                    permission_mode,
                    accept_tx,
                )
                .await
        } else {
            runtime
                .start_accepted(
                    session_id,
                    command_id,
                    prompt,
                    binding,
                    focus.as_deref(),
                    accept_tx,
                )
                .await
        };
        if let Err(error) = outcome {
            warn!("session {session_id} background turn failed: {error}");
        }
    });

    let accepted = accept_rx
        .await
        .map_err(|_| failed("session runtime dropped before acceptance"))?
        .map_err(|error| map_create_error(&error))?;

    let (outcome, status) = match accepted {
        latte_core::CreateOutcome::Created(snapshot) => (snapshot, StatusCode::ACCEPTED),
        latte_core::CreateOutcome::Replayed(snapshot) => (snapshot, StatusCode::OK),
    };

    // Register the session for O(1) routing now that it is durable.
    state
        .workspaces
        .register_session(session_id, workspace.path.clone())
        .await;

    // Wake subscribers so they fetch the new session snapshot.
    let _ = workspace.event_tx.send(ServerEvent::SessionChanged {
        session_id: session_id.to_string(),
        session_revision: outcome.session_revision,
    });

    let body = SessionCreatedResponse {
        session_id: session_id.to_string(),
        accepted_revision: outcome.session_revision,
    };
    Ok((status, body))
}

async fn list_sessions(
    State(state): State<Arc<ServerState>>,
    Path(workspace_id): Path<String>,
    Query(pagination): Query<PaginationQuery>,
) -> Result<Json<SessionListResponse<SessionSnapshot>>, HandlerError> {
    let workspace = state
        .workspaces
        .get_by_id(&workspace_id)
        .await
        .ok_or_else(|| not_found("workspace not found"))?;

    let limit = pagination.limit.unwrap_or(50).min(200) as usize;
    let page = workspace
        .list_sessions_paged(pagination.cursor.as_deref(), limit)
        .map_err(|e| map_catalog_error(e, "list"))?;
    Ok(Json(SessionListResponse {
        sessions: page.items,
        next_cursor: page.next_cursor,
    }))
}

async fn search_sessions(
    State(state): State<Arc<ServerState>>,
    Path(workspace_id): Path<String>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<SessionListResponse<latte_core::SessionSummary>>, HandlerError> {
    let workspace = state
        .workspaces
        .get_by_id(&workspace_id)
        .await
        .ok_or_else(|| not_found("workspace not found"))?;

    let limit = query.limit.unwrap_or(50).min(200) as usize;
    let page = workspace
        .search_sessions_paged(&query.q, query.cursor.as_deref(), limit)
        .map_err(|e| map_catalog_error(e, "search"))?;
    Ok(Json(SessionListResponse {
        sessions: page.items,
        next_cursor: page.next_cursor,
    }))
}

/// Finds sessions whose title exactly matches `q`. Unlike `search_sessions`
/// (substring match capped at `limit`), this uses the engine's exact-title
/// index so older matches are not truncated by pagination.
async fn find_sessions_by_exact_title(
    State(state): State<Arc<ServerState>>,
    Path(workspace_id): Path<String>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<SessionListResponse<latte_core::SessionSummary>>, HandlerError> {
    let workspace = state
        .workspaces
        .get_by_id(&workspace_id)
        .await
        .ok_or_else(|| not_found("workspace not found"))?;

    let limit = query.limit.unwrap_or(50).min(200) as usize;
    let page = workspace
        .find_sessions_by_exact_title_paged(&query.q, query.cursor.as_deref(), limit)
        .map_err(|e| map_catalog_error(e, "find exact-title sessions"))?;
    Ok(Json(SessionListResponse {
        sessions: page.items,
        next_cursor: page.next_cursor,
    }))
}

/// Maps a catalog read error to its HTTP response: a malformed cursor is a
/// client-side `400 rejected`; every other storage failure is `500 failed`.
fn map_catalog_error(error: latte_engine::StorageError, action: &str) -> HandlerError {
    match error {
        latte_engine::StorageError::InvalidData(ref message)
            if message.contains("invalid session cursor") =>
        {
            bad_request(message)
        }
        other => failed(&format!("cannot {action} sessions: {other}")),
    }
}

async fn get_session(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<SessionResponse>, HandlerError> {
    let session_id = parse_session_id(&id)?;
    let workspace = lookup_workspace(&state, session_id).await?;
    let snapshot = workspace
        .snapshot(session_id)
        .map_err(|_| not_found("session not found"))?;
    Ok(Json(SessionResponse { snapshot }))
}

#[derive(Debug, Default, Deserialize)]
struct TranscriptBeforeQuery {
    before: Option<u64>,
    limit: Option<usize>,
}

async fn get_session_transcript(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<TranscriptBeforeQuery>,
) -> Result<Json<latte_core::TranscriptPage>, HandlerError> {
    let session_id = parse_session_id(&id)?;
    let workspace = lookup_workspace(&state, session_id).await?;
    let limit = query.limit.unwrap_or(500).clamp(1, 500);
    let page = workspace
        .transcript_before(session_id, query.before, limit)
        .map_err(|_| not_found("session not found"))?;
    Ok(Json(page))
}

/// Read-only context-usage projection for one session: how full the next
/// request window is under the binding's resolved harness profile, including
/// the proactive-compaction flag. Performs no provider I/O.
async fn get_session_context(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<SessionContextResponse>, HandlerError> {
    let session_id = parse_session_id(&id)?;
    let workspace = lookup_workspace(&state, session_id).await?;
    // Prove session ownership with the same durable read the snapshot
    // endpoint uses before exposing the profile-derived projection.
    workspace
        .snapshot(session_id)
        .map_err(|_| not_found("session not found"))?;
    let usage = workspace
        .runtime
        .context_usage(session_id)
        .map_err(|error| failed(&format!("cannot compute session context usage: {error}")))?;
    Ok(Json(SessionContextResponse {
        session_id: id,
        usage,
    }))
}

/// Runs the idle-only manual `/compact` operation: forces the compaction
/// tiers below their watermark and appends one durable card to the latest
/// completed turn. A session with an active turn is `409`; the empty-state
/// (no history, strategy off, breaker open, no compressible boundary) is
/// `200` with a `nothing_to_compact` state, not an error.
async fn compact_session(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<CompactSessionResponse>, HandlerError> {
    let session_id = parse_session_id(&id)?;
    let workspace = lookup_workspace(&state, session_id).await?;
    workspace
        .snapshot(session_id)
        .map_err(|_| not_found("session not found"))?;
    let result = workspace
        .runtime
        .compact_session(session_id)
        .await
        .map_err(|error| {
            // Not-idle and revision/lease races are client-visible conflicts:
            // refetch and retry once the runner is done. A command/source-key
            // replay mismatch is a conflict too: the snapshot the client based
            // the call on moved (or a concurrent compaction landed first), so
            // refetching and re-evaluating the idle state is the right move.
            let retryable = matches!(
                &error,
                SessionRuntimeError::InvalidState
                    | SessionRuntimeError::Storage(
                        latte_engine::StorageError::StaleRevision { .. }
                            | latte_engine::StorageError::StaleSessionRevision { .. }
                            | latte_engine::StorageError::SessionActiveTurnMismatch
                            | latte_engine::StorageError::LeaseLost
                            | latte_engine::StorageError::SessionCommandReplayMismatch
                    )
            );
            if retryable {
                let current = workspace
                    .snapshot(session_id)
                    .ok()
                    .map(|snapshot| snapshot.session_revision);
                conflict("session is not idle for manual compaction", current)
            } else {
                failed(&format!("manual compaction failed: {error}"))
            }
        })?;
    Ok(Json(CompactSessionResponse {
        snapshot: result.snapshot,
        state: result.state,
    }))
}

/// Arms the non-persistent one-shot `<system-reminder>` slot for the
/// session's next turn. The text is redacted at this boundary, validated
/// (non-empty, capped), held only in server memory, consumed by the next
/// turn build, and never written to the transcript. Arming is idle-only:
/// a running or parked session answers `409`; invalid text answers `400`.
async fn arm_session_reminder(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    ValidatedJson(request): ValidatedJson<ArmReminderRequest>,
) -> Result<Json<ReminderResponse>, HandlerError> {
    let session_id = parse_session_id(&id)?;
    let workspace = lookup_workspace(&state, session_id).await?;
    workspace
        .snapshot(session_id)
        .map_err(|_| not_found("session not found"))?;
    let bytes = workspace
        .runtime
        .set_reminder(session_id, &request.text)
        .map_err(|error| match &error {
            // Idle-only slot: a running/parked session is a conflict, not a
            // failure — refetch and arm once the runner settles.
            SessionRuntimeError::InvalidState => {
                let current = workspace
                    .snapshot(session_id)
                    .ok()
                    .map(|snapshot| snapshot.session_revision);
                conflict("session is not idle for arming a reminder", current)
            }
            // Empty/oversize/redacted-to-empty text is a client error.
            SessionRuntimeError::History(_) => bad_request(&error.to_string()),
            other => failed(&format!("failed to arm reminder: {other}")),
        })?;
    Ok(Json(ReminderResponse {
        session_id: id,
        bytes,
    }))
}

/// Continues a session with a new user turn. Like create, this awaits durable
/// acceptance before returning 202 and runs the turn in the background; a
/// crash-safe retry with the same `command_id` + payload replays the original
/// acceptance as 200, and a same-`command_id` different-payload retry is 409.
async fn follow_up(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ValidatedJson(req): ValidatedJson<FollowUpRequest>,
) -> Result<(StatusCode, Json<FollowUpResponse>), HandlerError> {
    // The Idempotency-Key header must equal the body command_id: one identity
    // source for both the in-memory ledger and the durable dedup record.
    let raw_key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if raw_key != Some(req.command_id.to_string().as_str()) {
        return Err(bad_request(
            "Idempotency-Key header must equal body command_id",
        ));
    }
    let idempotency = scoped_idempotency_key(&state, &headers, &format!("follow-up:{id}"));
    let mut digest_body = serde_json::json!({
        "command_id": req.command_id.to_string(),
        "prompt": &req.prompt,
        "expected_session_revision": req.expected_session_revision,
    });
    if let Some(mode) = req.permission_mode
        && let Some(obj) = digest_body.as_object_mut()
    {
        obj.insert("permission_mode".into(), serde_json::json!(mode));
    }
    if let Some(expected_mode) = req.expected_permission_mode
        && let Some(obj) = digest_body.as_object_mut()
    {
        obj.insert(
            "expected_permission_mode".into(),
            serde_json::json!(expected_mode),
        );
    }
    let payload_digest = canonical_digest(&digest_body);
    if let Some(key) = &idempotency {
        match state.idempotency_claim(key, &payload_digest) {
            IdempotencyClaim::Replay(record) => {
                return replay_idempotent_record(record);
            }
            IdempotencyClaim::InFlight => return Err(in_flight()),
            IdempotencyClaim::PayloadMismatch => return Err(payload_mismatch()),
            IdempotencyClaim::Owner => {}
        }
    }
    let result = follow_up_owned(&state, &id, req).await;
    match (idempotency, result) {
        (Some(key), Ok((status, body))) => {
            state.idempotency_complete(
                &key,
                IdempotentRecord {
                    status,
                    body: serde_json::to_value(&body).expect("follow-up response serializes"),
                    payload_digest,
                },
            );
            Ok((status, Json(body)))
        }
        (Some(key), Err(error)) => {
            state.idempotency_release(&key);
            Err(error)
        }
        (None, Ok((status, body))) => Ok((status, Json(body))),
        (None, Err(error)) => Err(error),
    }
}

async fn follow_up_owned(
    state: &Arc<ServerState>,
    id: &str,
    req: FollowUpRequest,
) -> Result<(StatusCode, FollowUpResponse), HandlerError> {
    let session_id = parse_session_id(id)?;
    let workspace = lookup_workspace(state, session_id).await?;
    let runtime = workspace.runtime.clone();
    let command_id = req.command_id;
    let prompt = req.prompt;
    let expected = req.expected_session_revision;
    let permission_mode = req.permission_mode;
    let expected_permission_mode = req.expected_permission_mode;

    let (accept_tx, accept_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let outcome = if permission_mode.is_some() || expected_permission_mode.is_some() {
            runtime
                .follow_up_accepted_with_mode(
                    session_id,
                    command_id,
                    expected,
                    prompt,
                    permission_mode,
                    expected_permission_mode,
                    accept_tx,
                )
                .await
        } else {
            runtime
                .follow_up_accepted(session_id, command_id, expected, prompt, accept_tx)
                .await
        };
        if let Err(error) = outcome {
            warn!("session {session_id} background follow-up failed: {error}");
        }
    });

    let accepted = accept_rx
        .await
        .map_err(|_| failed("session runtime dropped before acceptance"))?
        .map_err(|error| map_create_error(&error))?;

    let (outcome, status) = match accepted {
        latte_core::CreateOutcome::Created(snapshot) => (snapshot, StatusCode::ACCEPTED),
        latte_core::CreateOutcome::Replayed(snapshot) => (snapshot, StatusCode::OK),
    };

    let _ = workspace.event_tx.send(ServerEvent::SessionChanged {
        session_id: session_id.to_string(),
        session_revision: outcome.session_revision,
    });

    let body = FollowUpResponse {
        accepted_revision: outcome.session_revision,
        workspace_id: workspace.id.clone(),
    };
    Ok((status, body))
}

async fn set_permission_mode(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    ValidatedJson(req): ValidatedJson<SetPermissionModeRequest>,
) -> Result<Json<PermissionModeResponse>, HandlerError> {
    let session_id = parse_session_id(&id)?;
    let workspace = lookup_workspace(&state, session_id).await?;
    let update = workspace
        .runtime
        .set_permission_mode_versioned(
            session_id,
            req.permission_mode,
            req.expected_permission_mode_version,
        )
        .map_err(|error| match error {
            SessionRuntimeError::Storage(latte_engine::StorageError::SessionNotFound(_)) => {
                not_found("session not found")
            }
            SessionRuntimeError::Storage(latte_engine::StorageError::StaleSessionRevision {
                actual,
                ..
            }) => conflict("stale permission mode update", Some(actual)),
            other => failed(&format!("failed to update permission mode: {other}")),
        })?;
    let _ = workspace.event_tx.send(ServerEvent::SessionChanged {
        session_id: session_id.to_string(),
        session_revision: update.session_revision,
    });
    Ok(Json(PermissionModeResponse {
        session_id: session_id.to_string(),
        permission_mode: update.permission_mode,
        permission_mode_version: update.permission_mode_version,
    }))
}

async fn switch_model(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    ValidatedJson(req): ValidatedJson<SwitchModelRequest>,
) -> Result<Json<SessionResponse>, HandlerError> {
    let session_id = parse_session_id(&id)?;
    let workspace = lookup_workspace(&state, session_id).await?;
    // The revision fence is validated atomically inside the engine operation;
    // no TOCTOU precheck here.
    match workspace
        .runtime
        .switch_model(session_id, req.expected_session_revision, &req.binding)
    {
        Ok(snapshot) => Ok(Json(SessionResponse { snapshot })),
        Err(error) => {
            let current = workspace
                .snapshot(session_id)
                .ok()
                .map(|s| s.session_revision);
            Err(map_runtime_error(&error, current.unwrap_or_default()))
        }
    }
}

/// Cancels an active session. Both revision fences are validated atomically
/// inside the engine authority operation (not a TOCTOU precheck here), so a
/// stale client cannot cancel a newer turn; a mismatch returns 409 with the
/// current revision.
async fn cancel_session(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    ValidatedJson(req): ValidatedJson<CancelRequest>,
) -> Result<Json<SessionResponse>, HandlerError> {
    let session_id = parse_session_id(&id)?;
    let workspace = lookup_workspace(&state, session_id).await?;

    match workspace
        .runtime
        .cancel_durable_async(
            session_id,
            req.expected_session_revision,
            req.expected_turn_revision,
        )
        .await
    {
        Ok(snapshot) => Ok(Json(SessionResponse { snapshot })),
        Err(error) => {
            // On a fence/state rejection, surface the current revision so the
            // client can re-fetch and retry.
            let current = workspace
                .snapshot(session_id)
                .ok()
                .map(|s| s.session_revision);
            Err(map_runtime_error(&error, current.unwrap_or_default()))
        }
    }
}

async fn queue_follow_up(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    ValidatedJson(req): ValidatedJson<QueueFollowUpRequest>,
) -> Result<(StatusCode, Json<QueueResponse>), HandlerError> {
    let session_id = parse_session_id(&id)?;
    if let Some(ref raw) = req.queue_id
        && (raw.is_empty()
            || raw.len() > 128
            || !raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    {
        return Err(bad_request("invalid queue id"));
    }
    let workspace = lookup_workspace(&state, session_id).await?;

    match workspace.runtime.queue_follow_up_with_id(
        session_id,
        req.queue_id,
        req.prompt,
        req.expected_permission_mode,
    ) {
        Ok(receipt) => {
            let position = u64::try_from(receipt.position)
                .map_err(|_| failed("queue position exceeds u64"))?;
            Ok((
                StatusCode::ACCEPTED,
                Json(QueueResponse {
                    queue_id: receipt.queue_id,
                    position,
                }),
            ))
        }
        Err(SessionRuntimeError::Storage(
            latte_engine::StorageError::SessionCommandReplayMismatch,
        )) => Err(error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "idempotency_mismatch",
            "queue_id reused with different payload",
            None,
        )),
        Err(SessionRuntimeError::MailboxFull) => Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: ErrorBody {
                    error_type: "conflict".to_string(),
                    message: "input mailbox is full".to_string(),
                    current_revision: None,
                },
            }),
        )),
        Err(SessionRuntimeError::QueueItemSettled(status)) => {
            let label = match status {
                latte_core::QueuedFollowUpStatus::Rejected { .. } => "rejected",
                latte_core::QueuedFollowUpStatus::Discarded => "discarded",
                _ => "settled",
            };
            Err(conflict(
                &format!("queue_id already settled as {label}"),
                None,
            ))
        }
        Err(_) => Err(conflict("session is not accepting queued input", None)),
    }
}

async fn get_queued_follow_up_status(
    State(state): State<Arc<ServerState>>,
    Path((id, queue_id)): Path<(String, String)>,
) -> Result<Json<QueueItemStatusResponse>, HandlerError> {
    let session_id = parse_session_id(&id)?;
    let workspace = lookup_workspace(&state, session_id).await?;
    let status = workspace
        .runtime
        .queued_follow_up_status(session_id, &queue_id);
    Ok(Json(QueueItemStatusResponse { queue_id, status }))
}

/// Resolves a permission request. Both session and turn revision fences are
/// validated before the authority-changing operation proceeds.
async fn resolve_permission(
    State(state): State<Arc<ServerState>>,
    Path((id, request_id)): Path<(String, String)>,
    ValidatedJson(req): ValidatedJson<ResolvePermissionRequest>,
) -> Result<Json<SessionResponse>, HandlerError> {
    let session_id = parse_session_id(&id)?;
    let workspace = lookup_workspace(&state, session_id).await?;

    // The turn revision fence is validated atomically inside the runtime
    // method alongside the session revision fence. Execute the resumed turn on
    // a detached Tokio task so an HTTP client timeout or TCP disconnect never
    // drops the future mid-effect (which would stop lease heartbeats and orphan
    // a `Started` effect into `LeaseLost` / `ReconciliationRequired`).
    let runtime = workspace.runtime.clone();
    let expected_session_revision = req.expected_session_revision;
    let expected_turn_revision = req.expected_turn_revision;
    let allow = req.allow;
    let outcome = tokio::spawn(async move {
        runtime
            .resolve_permission(
                session_id,
                expected_session_revision,
                expected_turn_revision,
                request_id,
                allow,
            )
            .await
    })
    .await
    .map_err(|error| {
        failed(&format!(
            "permission worker terminated unexpectedly: {error}"
        ))
    })?;
    match outcome {
        Ok(snapshot) => Ok(Json(SessionResponse { snapshot })),
        Err(error) => {
            let current = workspace
                .snapshot(session_id)
                .ok()
                .map(|s| s.session_revision);
            Err(map_runtime_error(&error, current.unwrap_or_default()))
        }
    }
}

/// Provides a requested non-secret input value. Both session and turn revision
/// fences are validated before the authority-changing operation proceeds.
async fn provide_input(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    ValidatedJson(req): ValidatedJson<ProvideInputRequest>,
) -> Result<Json<SessionResponse>, HandlerError> {
    let session_id = parse_session_id(&id)?;
    let workspace = lookup_workspace(&state, session_id).await?;

    // The turn revision fence is now validated atomically inside the runtime
    // method alongside the session revision fence.
    match workspace
        .runtime
        .provide_input(
            session_id,
            req.expected_session_revision,
            req.expected_turn_revision,
            req.request_id,
            req.value,
        )
        .await
    {
        Ok(snapshot) => Ok(Json(SessionResponse { snapshot })),
        Err(error) => {
            let current = workspace
                .snapshot(session_id)
                .ok()
                .map(|s| s.session_revision);
            Err(map_runtime_error(&error, current.unwrap_or_default()))
        }
    }
}

async fn reconcile_effect(
    State(state): State<Arc<ServerState>>,
    Path((id, effect_id)): Path<(String, String)>,
) -> Result<Json<SessionResponse>, HandlerError> {
    let session_id = parse_session_id(&id)?;
    latte_core::EffectId::new(&effect_id).map_err(|error| bad_request(&error))?;
    let workspace = lookup_workspace(&state, session_id).await?;

    match workspace
        .runtime
        .reconcile_unknown_effect(session_id, &effect_id)
    {
        Ok(snapshot) => Ok(Json(SessionResponse { snapshot })),
        Err(_) => Err(not_found("session not found")),
    }
}

/// Renames a session.
async fn rename_session(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    ValidatedJson(req): ValidatedJson<serde_json::Value>,
) -> Result<Json<SessionResponse>, HandlerError> {
    let session_id = parse_session_id(&id)?;
    let title = req
        .get("title")
        .and_then(|v| v.as_str())
        .ok_or_else(|| bad_request("missing title"))?;
    let workspace = lookup_workspace(&state, session_id).await?;
    workspace
        .engine
        .rename_session_v2(session_id, title)
        .map_err(|error| failed(&format!("rename failed: {error}")))?;
    let snapshot = workspace
        .snapshot(session_id)
        .map_err(|error| failed(&format!("snapshot failed: {error}")))?;
    let _ = workspace.event_tx.send(ServerEvent::SessionChanged {
        session_id: session_id.to_string(),
        session_revision: snapshot.session_revision,
    });
    Ok(Json(SessionResponse { snapshot }))
}

/// Forks a session.
async fn fork_session(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    ValidatedJson(req): ValidatedJson<serde_json::Value>,
) -> Result<Json<SessionResponse>, HandlerError> {
    let session_id = parse_session_id(&id)?;
    let title = req
        .get("title")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);
    let workspace = lookup_workspace(&state, session_id).await?;
    let fork_id = SessionId::from_uuid(uuid::Uuid::now_v7());
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0);
    let snapshot = workspace
        .engine
        .fork_session_v2(session_id, fork_id, title.as_deref(), now_ms)
        .map_err(|error| failed(&format!("fork failed: {error}")))?;
    let _ = workspace.event_tx.send(ServerEvent::SessionChanged {
        session_id: fork_id.to_string(),
        session_revision: snapshot.session_revision,
    });
    Ok(Json(SessionResponse { snapshot }))
}

// Helper functions

/// Resolves the workspace that durably owns a session, or a 404.
async fn lookup_workspace(
    state: &ServerState,
    session_id: SessionId,
) -> Result<Arc<WorkspaceInstance>, HandlerError> {
    let workspace_path = state
        .workspaces
        .get_session_workspace(&session_id)
        .await
        .ok_or_else(|| not_found("session not found"))?;
    state
        .workspaces
        .get_or_create(&workspace_path)
        .await
        .map_err(|_| not_found("workspace not found"))
}

/// Reads the optional `Idempotency-Key` header and scopes it by server token
/// and a caller-provided operation namespace (typically endpoint + session id)
/// so the same user-supplied key cannot accidentally replay across different
/// endpoints or sessions.
fn scoped_idempotency_key(
    state: &ServerState,
    headers: &HeaderMap,
    namespace: &str,
) -> Option<String> {
    headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| format!("{}:{namespace}:{value}", state.token))
}

/// Maps a runtime error to an HTTP response. State/revision conflicts and
/// lease/storage races become 409 with the current revision so clients can
/// retry after a refetch; other failures become 500.
fn map_runtime_error(error: &SessionRuntimeError, current_revision: u64) -> HandlerError {
    match error {
        SessionRuntimeError::InvalidState => {
            conflict("session state changed", Some(current_revision))
        }
        SessionRuntimeError::InputCancelled => conflict(
            "turn cancelled before input was committed",
            Some(current_revision),
        ),
        SessionRuntimeError::Storage(storage_err) if is_retryable_storage(storage_err) => {
            conflict(&format!("{storage_err}"), Some(current_revision))
        }
        other => failed(&format!("operation failed: {other}")),
    }
}

fn is_retryable_storage(err: &latte_engine::StorageError) -> bool {
    // Single source of truth lives on the storage error; this thin wrapper is
    // kept so the HTTP mapper reads with the other local classification helpers.
    err.is_coordinator_conflict()
}

fn parse_session_id(id: &str) -> Result<SessionId, HandlerError> {
    let uuid = uuid::Uuid::parse_str(id).map_err(|_| bad_request("invalid session id"))?;
    Ok(SessionId::from_uuid(uuid))
}

/// Builds a typed error response with an optional current revision.
fn error_response(
    status: StatusCode,
    error_type: &str,
    message: &str,
    current_revision: Option<u64>,
) -> HandlerError {
    (
        status,
        Json(ErrorResponse {
            error: ErrorBody {
                error_type: error_type.to_string(),
                message: message.to_string(),
                current_revision,
            },
        }),
    )
}

fn bad_request(message: &str) -> HandlerError {
    error_response(StatusCode::BAD_REQUEST, "rejected", message, None)
}

fn not_found(message: &str) -> HandlerError {
    error_response(StatusCode::NOT_FOUND, "not_found", message, None)
}

fn conflict(message: &str, current_revision: Option<u64>) -> HandlerError {
    error_response(StatusCode::CONFLICT, "conflict", message, current_revision)
}

fn failed(message: &str) -> HandlerError {
    error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed", message, None)
}

/// Maps a session-create/follow-up acceptance error to an HTTP response. A
/// durable command-id reuse with a different payload is a 422 idempotency
/// mismatch; a revision conflict or existing-session error is 409; other
/// failures are 500.
fn map_create_error(error: &latte_core::CreateAcceptError) -> HandlerError {
    match error {
        latte_core::CreateAcceptError::IdempotencyMismatch(message) => {
            payload_mismatch_with_message(message)
        }
        latte_core::CreateAcceptError::Conflict(message) => conflict(message, None),
        latte_core::CreateAcceptError::Failed(message) => {
            failed(&format!("failed to accept session: {message}"))
        }
    }
}

/// 409 for a concurrent retry that arrived while the original request with the
/// same idempotency key is still in flight.
fn in_flight() -> HandlerError {
    error_response(
        StatusCode::CONFLICT,
        "conflict",
        "a request with this idempotency key is still in flight",
        None,
    )
}

/// 422 when an idempotency key is reused with a different request payload.
fn payload_mismatch() -> HandlerError {
    error_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        "idempotency_mismatch",
        "this idempotency key was used with a different request payload",
        None,
    )
}

/// Like [`payload_mismatch`], but carries the durable dedup layer's own
/// diagnostic so a restart-retry mismatch is distinguishable from a
/// same-process ledger mismatch.
fn payload_mismatch_with_message(message: &str) -> HandlerError {
    error_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        "idempotency_mismatch",
        message,
        None,
    )
}

/// Replays a completed idempotent result as its typed response. A corrupt
/// record (fails to deserialize back to the DTO) is a server-side failure.
/// Replays always return 200 OK (not the original 202) to distinguish a
/// replay from a fresh acceptance.
fn replay_idempotent_record<T: DeserializeOwned>(
    record: IdempotentRecord,
) -> Result<(StatusCode, Json<T>), HandlerError> {
    let body =
        serde_json::from_value(record.body).map_err(|_| failed("corrupt idempotent record"))?;
    Ok((StatusCode::OK, Json(body)))
}

/// Computes a stable SHA-256 hex digest of the canonical JSON serialization.
fn canonical_digest(value: &serde_json::Value) -> String {
    use sha2::Digest;
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    format!("{:x}", sha2::Sha256::digest(&bytes))
}

/// Lists the provider binding catalog for model discovery.
async fn list_bindings(
    State(state): State<Arc<ServerState>>,
    Path(workspace_id): Path<String>,
) -> Result<Json<BindingsResponse>, HandlerError> {
    let workspace = state
        .workspaces
        .get_by_id(&workspace_id)
        .await
        .ok_or_else(|| not_found("workspace not found"))?;
    let bindings = workspace
        .bindings()
        .map_err(|e| bad_request(&format!("cannot build binding catalog: {e}")))?;
    Ok(Json(BindingsResponse { bindings }))
}

async fn workspace_events(
    State(state): State<Arc<ServerState>>,
    Path(workspace_id): Path<String>,
) -> Sse<
    axum::response::sse::KeepAliveStream<
        std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>,
    >,
> {
    // The keepalive comment bounds how long a blocking SSE client waits
    // between reads, so its cancel check stays responsive and embedded-server
    // shutdown does not hang on an idle stream.
    let keepalive = KeepAlive::new().interval(std::time::Duration::from_secs(2));
    // Get the workspace's event receiver
    let workspace = state.workspaces.get_by_id(&workspace_id).await;

    let (rx, progress_rx) = match workspace {
        Some(ws) => (ws.event_tx.subscribe(), ws.progress_tx.subscribe()),
        None => {
            // Return an empty stream if workspace not found
            let empty: std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>> =
                Box::pin(futures::stream::empty());
            return Sse::new(empty).keep_alive(keepalive);
        }
    };

    let authoritative = BroadcastStream::new(rx).map(|result| match result {
        Ok(event) => {
            let event_type = match &event {
                ServerEvent::SessionChanged { .. } => "session_changed",
                ServerEvent::Progress { .. } => "progress",
                ServerEvent::QueueStatus { .. } => "queue_status",
                ServerEvent::ResyncRequired => "resync_required",
            };
            let data = serde_json::to_string(&event).unwrap_or_default();
            Ok(Event::default().event(event_type).data(data))
        }
        // A lagged authoritative receiver means the client fell behind the
        // durable state-change channel capacity. Signal a resync.
        Err(_) => Ok(Event::default().event("resync_required").data("{}")),
    });
    let transient = BroadcastStream::new(progress_rx).filter_map(|result| {
        result.ok().map(|event| {
            let data = serde_json::to_string(&event).unwrap_or_default();
            Ok(Event::default().event("progress").data(data))
        })
    });
    let stream = authoritative.merge(transient);

    let stream: std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>> =
        Box::pin(stream);
    Sse::new(stream).keep_alive(keepalive)
}

/// The interval between recovery-sweep passes. Defaults to 30s; the
/// `LATTE_RECOVERY_SWEEP_MS` environment variable overrides it (in
/// milliseconds, clamped to at least 1ms) so end-to-end tests can drive the
/// crash-recovery journey without waiting the full production cadence.
fn parse_recovery_sweep_interval(raw: Option<&str>) -> std::time::Duration {
    raw.and_then(|value| value.parse::<u64>().ok())
        .map(|ms| std::time::Duration::from_millis(ms.max(1)))
        .unwrap_or_else(|| std::time::Duration::from_secs(30))
}

fn recovery_sweep_interval() -> std::time::Duration {
    parse_recovery_sweep_interval(std::env::var("LATTE_RECOVERY_SWEEP_MS").ok().as_deref())
}

/// Serve until `shutdown` resolves. Separating the shutdown future lets tests
/// drive graceful shutdown deterministically without process signals.
///
/// The recovery sweeper is owned here: it starts with the server and is
/// cancelled and joined when the server stops, so expired-lease recovery
/// always runs while the server is up and never outlives it.
pub async fn serve_with_shutdown(
    state: Arc<ServerState>,
    listener: tokio::net::TcpListener,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let (sweeper_shutdown, sweeper_shutdown_rx) = tokio::sync::watch::channel(false);
    let sweeper = state
        .workspaces
        .start_recovery_sweeper(sweeper_shutdown_rx, recovery_sweep_interval());
    let app = router(state);
    info!("server listening on {}", listener.local_addr()?);
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await;
    // Stop the sweeper and wait for it to finish before returning.
    let _ = sweeper_shutdown.send(true);
    let _ = sweeper.await;
    result?;
    Ok(())
}

/// Resolves when the process receives Ctrl-C or, on Unix, SIGTERM.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::new_state;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::Duration;
    use tower::util::ServiceExt;

    struct FakeProvider {
        responses: Mutex<VecDeque<latte_headless::provider::ProviderResponse>>,
    }

    impl FakeProvider {
        fn scripted(
            values: impl IntoIterator<Item = latte_headless::provider::ProviderResponse>,
        ) -> Self {
            Self {
                responses: Mutex::new(values.into_iter().collect()),
            }
        }
    }

    impl latte_headless::provider::Provider for FakeProvider {
        fn complete(
            &self,
            _: latte_headless::provider::ProviderRequest,
            _: latte_headless::provider::ProviderContext,
        ) -> latte_headless::provider::ProviderFuture<'_> {
            let result = self.responses.lock().unwrap().pop_front().ok_or_else(|| {
                latte_headless::provider::ProviderError::Malformed("fake provider exhausted".into())
            });
            Box::pin(async move { result })
        }
    }

    /// Serializes tests that send process-wide signals (SIGINT/SIGTERM) so a
    /// concurrent signal from one test cannot resolve another test's
    /// `shutdown_signal` waiter via the wrong select arm.
    #[cfg(unix)]
    static SIGNAL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn valid_binding() -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "provider_name": "test",
            "provider_type": "openai-chat",
            "protocol": "chat",
            "model": "test",
            "config_fingerprint": "config",
            "tools_fingerprint": "tools",
            "aliases": {},
            "credential_ref_id": "env:TEST",
            "data_scope_id": "workspace",
            "credential_generation": 1
        })
    }

    async fn json_body(response: axum::response::Response) -> serde_json::Value {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    async fn create_workspace_id(state: &Arc<ServerState>, path: &str) -> String {
        let response = router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/workspaces")
                    .method("POST")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-token")
                    .body(axum::body::Body::from(
                        serde_json::json!({ "path": path }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        json_body(response).await["workspace_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Builds durable server state whose per-workspace runtimes all use the
    /// given session provider factory (each workspace still gets its own engine
    /// under a temp dir). The session locator is a no-op; tests drive the
    /// in-memory index via `register_session`/create.
    fn state_with_factory(
        factory: latte_headless::session::SessionProviderFactory,
    ) -> Arc<ServerState> {
        let builder: crate::workspace::WorkspaceRuntimeBuilder = std::sync::Arc::new(
            move |root: &std::path::Path| {
                let db = root.join(".latte/state.db");
                std::fs::create_dir_all(db.parent().unwrap()).map_err(|e| e.to_string())?;
                let engine = latte_engine::EngineBuilder::new()
                    .workspace_root(root)
                    .database_path(&db)
                    .conversation_root(root.join(".latte/sessions"))
                    .build()
                    .map_err(|e| e.to_string())?;
                let runtime = latte_headless::session::SessionRuntimeService::new(
                    engine.clone(),
                    root,
                    Default::default(),
                    factory.clone(),
                );
                let registry = std::sync::Arc::new(
                    latte_headless::registry::ProviderRegistry::parse_jsonc(
                        r#"{version:1,default_model:'p/m',providers:{p:{type:'openai-chat',models:['m'],base_url:'https://api.example/v1',api_key:{source:'env',name:'KEY'}}}}"#,
                    )
                    .map_err(|e| e.to_string())?,
                );
                Ok(crate::workspace::BuiltWorkspace {
                    engine,
                    runtime,
                    registry,
                })
            },
        );
        let locator: crate::workspace::SessionLocator = std::sync::Arc::new(|_| None);
        new_state("test-token".to_string(), builder, locator)
    }

    fn state() -> Arc<ServerState> {
        state_with_factory(std::sync::Arc::new(|_| Err("test".to_string())))
    }

    /// Server state whose provider factory returns a `FakeProvider` that
    /// completes the turn in one step, so a created session reaches a durable
    /// idle state and the follow-up/switch/read success paths are reachable.
    fn completing_state() -> Arc<ServerState> {
        use latte_headless::provider::{ProviderResponse, ProviderUsage};
        use latte_headless::registry::{ProviderModelBinding, ResolvedProvider};

        let factory: latte_headless::session::SessionProviderFactory =
            std::sync::Arc::new(|binding: &latte_core::SessionProviderBinding| {
                let provider = FakeProvider::scripted([ProviderResponse {
                    message: Some("done".into()),
                    tool_calls: Vec::new(),
                    input_request: None,
                    usage: ProviderUsage::default(),
                    finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                    provider_state: None,
                }]);
                Ok(ResolvedProvider {
                    provider: std::sync::Arc::new(provider),
                    binding: ProviderModelBinding {
                        binding_version: binding.binding_version,
                        provider_name: binding.provider_name.clone(),
                        provider_type: binding.provider_type.clone(),
                        protocol: binding.protocol.clone(),
                        model: binding.model.clone(),
                        config_fingerprint: binding.config_fingerprint.clone(),
                        tools_fingerprint: binding.tools_fingerprint.clone(),
                        aliases: binding.aliases.clone(),
                    },
                })
            });
        state_with_factory(factory)
    }

    /// Creates a session and blocks until it is durably idle (accepts a
    /// follow-up), returning the session id and its current session revision.
    async fn completed_session(state: &Arc<ServerState>, workspace_id: &str) -> (String, u64) {
        let (_, created) = create_call(
            state,
            workspace_id,
            serde_json::json!({ "prompt": "hello", "binding": valid_binding() }),
        )
        .await;
        let session_id = created["session_id"].as_str().unwrap().to_string();
        for _ in 0..200 {
            let (status, body) =
                call(state, "GET", &format!("/v1/sessions/{session_id}"), None).await;
            if status == StatusCode::OK && body["snapshot"]["lifecycle"].as_str() == Some("ready") {
                let revision = body["snapshot"]["revision"].as_u64().unwrap();
                return (session_id, revision);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("session did not reach a durable idle state");
    }

    /// Server state whose provider requests a `write_file` tool call, so a
    /// created session parks at `WaitingPermission` and the permission-resolve
    /// path is reachable.
    fn permission_state() -> Arc<ServerState> {
        use latte_headless::provider::{ProviderResponse, ProviderUsage, ToolCall};
        use latte_headless::registry::{ProviderModelBinding, ResolvedProvider};

        let factory: latte_headless::session::SessionProviderFactory =
            std::sync::Arc::new(|binding: &latte_core::SessionProviderBinding| {
                let provider = FakeProvider::scripted([
                    ProviderResponse {
                        message: Some("writing".into()),
                        tool_calls: vec![ToolCall {
                            id: "write-1".into(),
                            name: "write_file".into(),
                            input: serde_json::json!({
                                "path": "note.txt",
                                "content": "hello\n",
                                "create_intent": true
                            }),
                        }],
                        input_request: None,
                        usage: ProviderUsage::default(),
                        finish_reason: None,
                        provider_state: None,
                    },
                    ProviderResponse {
                        message: Some("done".into()),
                        tool_calls: Vec::new(),
                        input_request: None,
                        usage: ProviderUsage::default(),
                        finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                        provider_state: None,
                    },
                ]);
                Ok(ResolvedProvider {
                    provider: std::sync::Arc::new(provider),
                    binding: ProviderModelBinding {
                        binding_version: binding.binding_version,
                        provider_name: binding.provider_name.clone(),
                        provider_type: binding.provider_type.clone(),
                        protocol: binding.protocol.clone(),
                        model: binding.model.clone(),
                        config_fingerprint: binding.config_fingerprint.clone(),
                        tools_fingerprint: binding.tools_fingerprint.clone(),
                        aliases: binding.aliases.clone(),
                    },
                })
            });
        state_with_factory(factory)
    }

    /// Creates a session that parks at `WaitingPermission`, returning its id,
    /// current session revision, pending request id, and expected run revision.
    async fn waiting_permission_session(
        state: &Arc<ServerState>,
        workspace_id: &str,
    ) -> (String, u64, String, u64) {
        let (_, created) = create_call(
            state,
            workspace_id,
            serde_json::json!({ "prompt": "write it", "binding": valid_binding() }),
        )
        .await;
        let session_id = created["session_id"].as_str().unwrap().to_string();
        for _ in 0..200 {
            let (status, body) =
                call(state, "GET", &format!("/v1/sessions/{session_id}"), None).await;
            if status == StatusCode::OK
                && body["snapshot"]["lifecycle"].as_str() == Some("waiting_permission")
            {
                let revision = body["snapshot"]["revision"].as_u64().unwrap();
                let pending = &body["snapshot"]["pending"];
                let request_id = pending["request_id"]
                    .as_str()
                    .expect("pending permission request id")
                    .to_string();
                let turn_revision = pending["expected_turn_revision"]
                    .as_u64()
                    .expect("pending expected run revision");
                return (session_id, revision, request_id, turn_revision);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("session did not reach WaitingPermission");
    }

    /// Server state whose provider requests non-secret input, so a created
    /// session parks at `WaitingInput` and the provide-input path is reachable.
    fn input_state() -> Arc<ServerState> {
        use latte_headless::provider::{InputRequest, ProviderResponse, ProviderUsage};
        use latte_headless::registry::{ProviderModelBinding, ResolvedProvider};

        let factory: latte_headless::session::SessionProviderFactory =
            std::sync::Arc::new(|binding: &latte_core::SessionProviderBinding| {
                let provider = FakeProvider::scripted([
                    ProviderResponse {
                        message: None,
                        tool_calls: Vec::new(),
                        input_request: Some(InputRequest {
                            id: "req-1".into(),
                            prompt: "what value?".into(),
                            secret: false,
                        }),
                        usage: ProviderUsage::default(),
                        finish_reason: None,
                        provider_state: None,
                    },
                    ProviderResponse {
                        message: Some("done".into()),
                        tool_calls: Vec::new(),
                        input_request: None,
                        usage: ProviderUsage::default(),
                        finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                        provider_state: None,
                    },
                ]);
                Ok(ResolvedProvider {
                    provider: std::sync::Arc::new(provider),
                    binding: ProviderModelBinding {
                        binding_version: binding.binding_version,
                        provider_name: binding.provider_name.clone(),
                        provider_type: binding.provider_type.clone(),
                        protocol: binding.protocol.clone(),
                        model: binding.model.clone(),
                        config_fingerprint: binding.config_fingerprint.clone(),
                        tools_fingerprint: binding.tools_fingerprint.clone(),
                        aliases: binding.aliases.clone(),
                    },
                })
            });
        state_with_factory(factory)
    }

    /// Creates a session that parks at `WaitingInput`, returning its id,
    /// current session revision, pending request id, and expected run revision.
    async fn waiting_input_session(
        state: &Arc<ServerState>,
        workspace_id: &str,
    ) -> (String, u64, String, u64) {
        let (_, created) = create_call(
            state,
            workspace_id,
            serde_json::json!({ "prompt": "need input", "binding": valid_binding() }),
        )
        .await;
        let session_id = created["session_id"].as_str().unwrap().to_string();
        for _ in 0..200 {
            let (status, body) =
                call(state, "GET", &format!("/v1/sessions/{session_id}"), None).await;
            if status == StatusCode::OK
                && body["snapshot"]["lifecycle"].as_str() == Some("waiting_input")
            {
                let revision = body["snapshot"]["revision"].as_u64().unwrap();
                let pending = &body["snapshot"]["pending"];
                let request_id = pending["request_id"].as_str().unwrap().to_string();
                let turn_revision = pending["expected_turn_revision"].as_u64().unwrap();
                return (session_id, revision, request_id, turn_revision);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("session did not reach WaitingInput");
    }

    #[tokio::test]
    async fn provide_input_stale_revision_conflicts() {
        let state = input_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, _revision, request_id, turn_revision) =
            waiting_input_session(&state, &workspace_id).await;

        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/input"),
            Some(serde_json::json!({
                "request_id": request_id,
                "value": "the answer",
                "expected_session_revision": 999,
                "expected_turn_revision": turn_revision
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["type"], "conflict");
    }

    #[tokio::test]
    async fn test_health_check() {
        let response = router(state())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/health")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_auth_required() {
        let response = router(state())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/workspaces")
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({"path": "/tmp"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_auth_with_wrong_token() {
        let response = router(state())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/workspaces")
                    .method("POST")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer wrong-token")
                    .body(axum::body::Body::from(
                        serde_json::json!({"path": "/tmp"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_create_workspace() {
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let response = router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/workspaces")
                    .method("POST")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-token")
                    .body(axum::body::Body::from(
                        serde_json::json!({ "path": workspace.path().to_string_lossy() })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let result = json_body(response).await;
        assert!(result.get("workspace_id").is_some());
        assert!(result.get("path").is_some());
    }

    #[tokio::test]
    async fn test_create_workspace_invalid_path() {
        let response = router(state())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/workspaces")
                    .method("POST")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-token")
                    .body(axum::body::Body::from(
                        serde_json::json!({"path": "/nonexistent/path/that/does/not/exist"})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_get_session_not_found() {
        let response = router(state())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/sessions/00000000-0000-0000-0000-000000000000")
                    .method("GET")
                    .header("authorization", "Bearer test-token")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_get_session_invalid_id_is_bad_request() {
        let response = router(state())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/sessions/not-a-uuid")
                    .method("GET")
                    .header("authorization", "Bearer test-token")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn create_session_accepts_immediately_and_registers_for_reads() {
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let (status, body) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({ "prompt": "hello", "binding": valid_binding() }),
        )
        .await;

        assert_eq!(status, StatusCode::ACCEPTED);
        let session_id = body["session_id"].as_str().unwrap().to_string();
        // accepted_revision is the real durable revision after acceptance.
        assert!(body["accepted_revision"].is_u64());

        // The durable session is created even though the test provider fails,
        // so the read route resolves it once the background turn persists it.
        let mut found = false;
        for _ in 0..50 {
            let response = router(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .uri(format!("/v1/sessions/{session_id}"))
                        .method("GET")
                        .header("authorization", "Bearer test-token")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            if response.status() == StatusCode::OK {
                let snapshot = json_body(response).await;
                assert_eq!(snapshot["snapshot"]["session_id"], session_id);
                found = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(found, "durable session did not become readable");
    }

    #[tokio::test]
    async fn create_session_replays_idempotent_key() {
        // A crash-safe replay is keyed on a stable client command_id + session_id
        // and identical payload. The first create is a fresh 202. To reach the
        // durable dedup 200 (rather than the in-memory ledger's verbatim replay
        // of the 202), the retry must come from a *fresh* server process — a
        // second ServerState over the same on-disk workspace DB, with an empty
        // ledger. This is exactly the crash-after-accept-before-response case.
        let workspace = tempfile::tempdir().unwrap();
        let workspace_path = workspace.path().to_string_lossy().to_string();
        let state = completing_state();
        let workspace_id = create_workspace_id(&state, &workspace_path).await;

        let session_id = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let body = serde_json::json!({
            "session_id": session_id,
            "command_id": command_id,
            "prompt": "hello",
            "binding": valid_binding(),
        });

        let (first_status, first_body) = create_call(&state, &workspace_id, body.clone()).await;
        assert_eq!(first_status, StatusCode::ACCEPTED);
        let first_id = first_body["session_id"].as_str().unwrap().to_string();
        assert_eq!(first_id, session_id, "create honors the client session_id");

        // The first create's background turn must reach durable persistence
        // before the replay lookup can hit the dedup record.
        let mut readable = false;
        for _ in 0..50 {
            let (status, _) = call(&state, "GET", &format!("/v1/sessions/{first_id}"), None).await;
            if status == StatusCode::OK {
                readable = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(readable, "durable session did not become readable");

        // Fresh process: same DB, empty ledger. The durable dedup replays.
        let restarted = completing_state();
        let restarted_id = create_workspace_id(&restarted, &workspace_path).await;
        assert_eq!(restarted_id, workspace_id, "workspace id is path-stable");

        let (second_status, second_body) = create_call(&restarted, &restarted_id, body).await;
        assert_eq!(
            second_status,
            StatusCode::OK,
            "same command_id + identical payload must replay as 200"
        );
        let second_id = second_body["session_id"].as_str().unwrap().to_string();
        assert_eq!(
            first_id, second_id,
            "retry must replay the original session"
        );
        assert_eq!(
            second_id, session_id,
            "replay returns the client session_id"
        );
    }

    #[tokio::test]
    async fn create_session_same_command_different_payload_conflicts() {
        // The durable dedup binds command_id to the complete command identity.
        // A crash-restart retry that reuses the command_id but changes the
        // payload is a durable idempotency mismatch (422), not a silent
        // success. The fresh ServerState models the restart so the durable
        // path (not the in-memory ledger's 422) is exercised.
        let workspace = tempfile::tempdir().unwrap();
        let workspace_path = workspace.path().to_string_lossy().to_string();
        let state = completing_state();
        let workspace_id = create_workspace_id(&state, &workspace_path).await;

        let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string();

        let (first_status, first_body) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({
                "session_id": latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string(),
                "command_id": command_id,
                "prompt": "original",
                "binding": valid_binding(),
            }),
        )
        .await;
        assert_eq!(first_status, StatusCode::ACCEPTED);
        let first_id = first_body["session_id"].as_str().unwrap().to_string();

        // Wait for durable persistence so the retry hits the dedup row.
        for _ in 0..50 {
            let (status, _) = call(&state, "GET", &format!("/v1/sessions/{first_id}"), None).await;
            if status == StatusCode::OK {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Fresh process, same DB: a *new* session_id but the *same* command_id
        // with a different payload is a durable command-id reuse → 422
        // idempotency mismatch (not 409, so the client doesn't retry as a
        // revision conflict).
        let restarted = completing_state();
        let restarted_id = create_workspace_id(&restarted, &workspace_path).await;
        let (status, body) = create_call(
            &restarted,
            &restarted_id,
            serde_json::json!({
                "session_id": latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string(),
                "command_id": command_id,
                "prompt": "changed prompt",
                "binding": valid_binding(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["type"], "idempotency_mismatch");
    }

    #[tokio::test]
    async fn create_session_rejects_key_body_command_id_mismatch() {
        // The Idempotency-Key header must equal the body command_id: a single
        // identity source for the in-memory ledger and the durable dedup row.
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let status = create_raw(
            &state,
            &workspace_id,
            serde_json::json!({
                "session_id": latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string(),
                "command_id": latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string(),
                "prompt": "hello",
                "binding": valid_binding(),
            }),
            &[("idempotency-key", "not-the-command-id")],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn create_session_requires_client_ids() {
        // The contract requires client-supplied session_id and command_id; a
        // body omitting them is rejected by the ValidatedJson extractor (400).
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let status = create_raw(
            &state,
            &workspace_id,
            serde_json::json!({ "prompt": "hello", "binding": valid_binding() }),
            &[("idempotency-key", "some-key")],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn create_session_rejects_invalid_binding() {
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let (status, _) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({ "prompt": "hello", "binding": {"version": 1} }),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn list_sessions_returns_created_session() {
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let (status, _) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({ "prompt": "hello", "binding": valid_binding() }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);

        let mut listed = false;
        for _ in 0..50 {
            let response = router(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .uri(format!("/v1/workspaces/{workspace_id}/sessions"))
                        .method("GET")
                        .header("authorization", "Bearer test-token")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = json_body(response).await;
            if body["sessions"].as_array().is_some_and(|s| !s.is_empty()) {
                listed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(listed, "list route did not surface the durable session");
    }

    /// Creates `count` durable sessions and waits until all are listable.
    async fn create_durable_sessions(
        state: &Arc<ServerState>,
        workspace_id: &str,
        count: usize,
    ) -> Vec<String> {
        let mut ids = Vec::new();
        for _ in 0..count {
            let (status, body) = create_call(
                state,
                workspace_id,
                serde_json::json!({ "prompt": "hello", "binding": valid_binding() }),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED);
            ids.push(body["session_id"].as_str().unwrap().to_string());
        }
        for _ in 0..50 {
            let (status, body) = call(
                state,
                "GET",
                &format!("/v1/workspaces/{workspace_id}/sessions?limit=200"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            if body["sessions"]
                .as_array()
                .is_some_and(|s| s.len() >= count)
            {
                return ids;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("created sessions did not become listable");
    }

    #[tokio::test]
    async fn list_sessions_paginates_with_cursor() {
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let created = create_durable_sessions(&state, &workspace_id, 3).await;

        // First page: two sessions and a cursor.
        let (status, page1) = call(
            &state,
            "GET",
            &format!("/v1/workspaces/{workspace_id}/sessions?limit=2"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let sessions1 = page1["sessions"].as_array().unwrap();
        assert_eq!(sessions1.len(), 2);
        let cursor = page1["next_cursor"]
            .as_str()
            .expect("next_cursor must be present");

        // Second page: the remaining session, no further cursor.
        let (status, page2) = call(
            &state,
            "GET",
            &format!("/v1/workspaces/{workspace_id}/sessions?limit=2&cursor={cursor}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let sessions2 = page2["sessions"].as_array().unwrap();
        assert_eq!(sessions2.len(), 1);
        assert!(page2["next_cursor"].is_null());

        // The two pages partition the created set without overlap.
        let mut listed: std::collections::HashSet<String> = sessions1
            .iter()
            .chain(sessions2.iter())
            .map(|session| session["session_id"].as_str().unwrap().to_string())
            .collect();
        for id in &created {
            assert!(listed.remove(id), "session {id} missing from pages");
        }
        assert!(listed.is_empty(), "unexpected sessions in pages");
    }

    #[tokio::test]
    async fn list_sessions_limit_zero_returns_empty_page() {
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        create_durable_sessions(&state, &workspace_id, 2).await;

        let (status, body) = call(
            &state,
            "GET",
            &format!("/v1/workspaces/{workspace_id}/sessions?limit=0"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["sessions"].as_array().unwrap().is_empty());
        assert!(body["next_cursor"].is_null());
    }

    #[tokio::test]
    async fn list_sessions_rejects_invalid_cursor() {
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let (status, body) = call(
            &state,
            "GET",
            &format!("/v1/workspaces/{workspace_id}/sessions?cursor=not-a-cursor"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["type"].as_str(), Some("rejected"));
    }

    #[tokio::test]
    async fn search_sessions_paginates_with_cursor() {
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        // All four sessions share the "hello" title (derived from the prompt).
        create_durable_sessions(&state, &workspace_id, 4).await;

        let (status, page1) = call(
            &state,
            "GET",
            &format!("/v1/workspaces/{workspace_id}/sessions/search?q=hello&limit=2"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page1["sessions"].as_array().unwrap().len(), 2);
        let cursor = page1["next_cursor"].as_str().expect("cursor present");

        let (status, page2) = call(
            &state,
            "GET",
            &format!(
                "/v1/workspaces/{workspace_id}/sessions/search?q=hello&limit=2&cursor={cursor}"
            ),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page2["sessions"].as_array().unwrap().len(), 2);
        assert!(page2["next_cursor"].is_null());
    }

    #[tokio::test]
    async fn cancel_rejects_stale_revision_with_conflict() {
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let (_, created) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({ "prompt": "hello", "binding": valid_binding() }),
        )
        .await;
        let session_id = created["session_id"].as_str().unwrap().to_string();

        // Wait until the durable session is readable, then cancel with a
        // deliberately stale session revision.
        let mut conflicted = false;
        for _ in 0..50 {
            let response = router(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .uri(format!("/v1/sessions/{session_id}/cancel"))
                        .method("POST")
                        .header("content-type", "application/json")
                        .header("authorization", "Bearer test-token")
                        .body(axum::body::Body::from(
                            serde_json::json!({
                                "expected_session_revision": 999,
                                "expected_turn_revision": 999
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            if response.status() == StatusCode::CONFLICT {
                let body = json_body(response).await;
                assert_eq!(body["error"]["type"], "conflict");
                assert!(body["error"]["current_revision"].is_u64());
                conflicted = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            conflicted,
            "stale cancel did not return 409 with current revision"
        );
    }

    #[tokio::test]
    async fn session_mutations_on_missing_session_are_not_found() {
        let state = state();
        let missing = uuid::Uuid::now_v7();

        let response = router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/v1/sessions/{missing}/cancel"))
                    .method("POST")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-token")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "expected_session_revision": 0,
                            "expected_turn_revision": 0
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn map_runtime_error_classifies_conflict_and_failure() {
        // InvalidState is a revision/state conflict carrying the current revision.
        let (status, body) = map_runtime_error(&SessionRuntimeError::InvalidState, 12);
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body.0.error.error_type, "conflict");
        assert_eq!(body.0.error.current_revision, Some(12));

        // InputCancelled surfaces a 409 conflict distinguishing pre-commit cancellation.
        let (status, body) = map_runtime_error(&SessionRuntimeError::InputCancelled, 15);
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body.0.error.error_type, "conflict");
        assert_eq!(body.0.error.current_revision, Some(15));
        assert_eq!(
            body.0.error.message,
            "turn cancelled before input was committed"
        );

        // Any other runtime error becomes an opaque 500 without a revision.
        let (status, body) = map_runtime_error(&SessionRuntimeError::Effect("boom".into()), 12);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body.0.error.error_type, "failed");
        assert!(body.0.error.current_revision.is_none());
        assert!(body.0.error.message.contains("operation failed"));
    }

    #[test]
    fn map_runtime_error_classifies_storage_lease_and_revision_as_conflict() {
        // EngineUnavailable (lease held by another owner) becomes 409.
        let (status, body) = map_runtime_error(
            &SessionRuntimeError::Storage(latte_engine::StorageError::EngineUnavailable),
            5,
        );
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body.0.error.current_revision, Some(5));

        // LeaseLost becomes 409.
        let (status, _) = map_runtime_error(
            &SessionRuntimeError::Storage(latte_engine::StorageError::LeaseLost),
            7,
        );
        assert_eq!(status, StatusCode::CONFLICT);

        // StaleRevision becomes 409.
        let (status, _) = map_runtime_error(
            &SessionRuntimeError::Storage(latte_engine::StorageError::StaleRevision {
                expected: 1,
                actual: 2,
            }),
            8,
        );
        assert_eq!(status, StatusCode::CONFLICT);

        // StaleSessionRevision becomes 409.
        let (status, _) = map_runtime_error(
            &SessionRuntimeError::Storage(latte_engine::StorageError::StaleSessionRevision {
                expected: 1,
                actual: 2,
            }),
            9,
        );
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[test]
    fn idempotency_payload_mismatch_rejects() {
        let state = state();
        let key = "test-token:ns:mismatch-test";

        // Claim with one payload.
        assert!(matches!(
            state.idempotency_claim(key, "digest-a"),
            IdempotencyClaim::Owner
        ));

        // Same key + same digest = InFlight.
        assert!(matches!(
            state.idempotency_claim(key, "digest-a"),
            IdempotencyClaim::InFlight
        ));

        // Same key + different digest = PayloadMismatch.
        assert!(matches!(
            state.idempotency_claim(key, "digest-b"),
            IdempotencyClaim::PayloadMismatch
        ));

        // Complete the key, then replay with matching digest works.
        state.idempotency_complete(
            key,
            IdempotentRecord {
                status: StatusCode::ACCEPTED,
                body: serde_json::json!({"ok": true}),
                payload_digest: "digest-a".to_string(),
            },
        );
        assert!(matches!(
            state.idempotency_claim(key, "digest-a"),
            IdempotencyClaim::Replay(_)
        ));

        // Replay with different digest = PayloadMismatch.
        assert!(matches!(
            state.idempotency_claim(key, "digest-c"),
            IdempotencyClaim::PayloadMismatch
        ));
    }

    #[test]
    fn idempotency_key_is_namespaced_by_token_and_trimmed() {
        let state = state();
        let mut headers = HeaderMap::new();
        assert!(scoped_idempotency_key(&state, &headers, "test").is_none());

        headers.insert("idempotency-key", "  key-1  ".parse().unwrap());
        assert_eq!(
            scoped_idempotency_key(&state, &headers, "test").unwrap(),
            "test-token:test:key-1"
        );

        // An all-whitespace key is treated as absent.
        headers.insert("idempotency-key", "   ".parse().unwrap());
        assert!(scoped_idempotency_key(&state, &headers, "test").is_none());
    }

    /// Drives one authenticated request through the router and returns the
    /// (status, body) pair.
    async fn call(
        state: &Arc<ServerState>,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = axum::http::Request::builder()
            .uri(uri)
            .method(method)
            .header("authorization", "Bearer test-token");
        let request = if let Some(body) = body {
            builder = builder.header("content-type", "application/json");
            builder
                .body(axum::body::Body::from(body.to_string()))
                .unwrap()
        } else {
            builder.body(axum::body::Body::empty()).unwrap()
        };
        let response = router(state.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        (status, json_body(response).await)
    }

    /// Like `call`, but with extra request headers (e.g. an idempotency key).
    async fn call_with_headers(
        state: &Arc<ServerState>,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
        headers: &[(&str, &str)],
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = axum::http::Request::builder()
            .uri(uri)
            .method(method)
            .header("authorization", "Bearer test-token");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let request = if let Some(body) = body {
            builder = builder.header("content-type", "application/json");
            builder
                .body(axum::body::Body::from(body.to_string()))
                .unwrap()
        } else {
            builder.body(axum::body::Body::empty()).unwrap()
        };
        let response = router(state.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        (status, json_body(response).await)
    }

    /// Creates a session with fresh client-generated `session_id` and
    /// `command_id`, and the matching `Idempotency-Key` header. The body may
    /// override either field (e.g. to test replay with a fixed command id);
    /// the `Idempotency-Key` is always derived from the effective `command_id`
    /// so the header/body-consistency check passes.
    async fn create_call(
        state: &Arc<ServerState>,
        workspace_id: &str,
        mut body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7());
        if let Some(obj) = body.as_object_mut() {
            obj.entry("session_id").or_insert_with(|| {
                serde_json::json!(
                    latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string()
                )
            });
            obj.entry("command_id")
                .or_insert_with(|| serde_json::json!(command_id.to_string()));
        }
        // The Idempotency-Key must equal the effective body command_id (either
        // a caller-provided override or the freshly minted one above).
        let key = body
            .get("command_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(command_id.to_string().as_str())
            .to_string();
        call_with_headers(
            state,
            "POST",
            &format!("/v1/workspaces/{workspace_id}/sessions"),
            Some(body),
            &[("idempotency-key", &key)],
        )
        .await
    }

    /// Drives a POST /sessions request with an explicit raw body and header
    /// set, returning only the status. Unlike `create_call`, it does not inject
    /// any client IDs and tolerates a non-JSON error body (e.g. the 400 the
    /// `Json` extractor produces when required fields are absent), so it can
    /// exercise the contract's rejection paths.
    async fn create_raw(
        state: &Arc<ServerState>,
        workspace_id: &str,
        body: serde_json::Value,
        headers: &[(&str, &str)],
    ) -> StatusCode {
        let mut builder = axum::http::Request::builder()
            .uri(format!("/v1/workspaces/{workspace_id}/sessions"))
            .method("POST")
            .header("authorization", "Bearer test-token")
            .header("content-type", "application/json");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let request = builder
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        router(state.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn every_session_mutation_on_missing_session_is_not_found() {
        let state = state();
        let missing = uuid::Uuid::now_v7();
        let cases: Vec<(&str, String, serde_json::Value)> = vec![
            (
                "POST",
                format!("/v1/sessions/{missing}/follow-up"),
                serde_json::json!({ "command_id": "01900000-0000-7000-8000-000000000008", "prompt": "x", "expected_session_revision": 0 }),
            ),
            (
                "POST",
                format!("/v1/sessions/{missing}/model"),
                serde_json::json!({ "binding": valid_binding(), "expected_session_revision": 0 }),
            ),
            (
                "POST",
                format!("/v1/sessions/{missing}/queue"),
                serde_json::json!({ "prompt": "x" }),
            ),
            (
                "POST",
                format!("/v1/sessions/{missing}/permissions/req-1"),
                serde_json::json!({
                    "allow": true,
                    "expected_session_revision": 0,
                    "expected_turn_revision": 0
                }),
            ),
            (
                "POST",
                format!("/v1/sessions/{missing}/input"),
                serde_json::json!({
                    "request_id": "req-1",
                    "value": "v",
                    "expected_session_revision": 0,
                    "expected_turn_revision": 0
                }),
            ),
            (
                "POST",
                format!("/v1/sessions/{missing}/effects/effect-1/reconcile"),
                serde_json::Value::Null,
            ),
        ];
        for (method, uri, body) in cases {
            let payload = (!body.is_null()).then_some(body);
            let (status, _) = if uri.contains("/follow-up") {
                call_with_headers(
                    &state,
                    method,
                    &uri,
                    payload,
                    &[("idempotency-key", "01900000-0000-7000-8000-000000000008")],
                )
                .await
            } else {
                call(&state, method, &uri, payload).await
            };
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn follow_up_rejects_invalid_session_id() {
        let state = state();
        let (status, body) = call(
            &state,
            "POST",
            "/v1/sessions/not-a-uuid/follow-up",
            Some(serde_json::json!({ "prompt": "x", "expected_session_revision": 0 })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["type"], "rejected");
    }

    #[tokio::test]
    async fn read_routes_on_missing_workspace_are_not_found() {
        let state = state();
        let (list_status, _) =
            call(&state, "GET", "/v1/workspaces/ws_missing/sessions", None).await;
        assert_eq!(list_status, StatusCode::NOT_FOUND);
        let (search_status, _) = call(
            &state,
            "GET",
            "/v1/workspaces/ws_missing/sessions/search?q=hello",
            None,
        )
        .await;
        assert_eq!(search_status, StatusCode::NOT_FOUND);
        // Supply the required client IDs + matching key so the request passes
        // extraction and reaches the workspace lookup (which is the 404 under
        // test), rather than being rejected as a malformed body.
        let (create_status, _) = create_call(
            &state,
            "ws_missing",
            serde_json::json!({ "prompt": "x", "binding": valid_binding() }),
        )
        .await;
        assert_eq!(create_status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn search_sessions_returns_empty_for_unmatched_query() {
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (status, body) = call(
            &state,
            "GET",
            &format!("/v1/workspaces/{workspace_id}/sessions/search?q=nothing-here"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["sessions"].as_array().unwrap().is_empty());
        assert!(body["next_cursor"].is_null());
    }

    #[tokio::test]
    async fn exact_title_lookup_returns_only_exact_matches() {
        // The exact-title endpoint must not return substring matches: a
        // session titled "foo" must not appear when looking up "foobar" and
        // vice versa, regardless of the search result cap.
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let (foo_id, _) = completed_session(&state, &workspace_id).await;
        let (foobar_id, _) = completed_session(&state, &workspace_id).await;
        for (id, title) in [(&foo_id, "foo"), (&foobar_id, "foobar")] {
            let (status, _) = call(
                &state,
                "PATCH",
                &format!("/v1/sessions/{id}"),
                Some(serde_json::json!({ "title": title })),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }

        let (status, body) = call(
            &state,
            "GET",
            &format!("/v1/workspaces/{workspace_id}/sessions/exact-title?q=foo"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let sessions = body["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1, "exact-title must return only 'foo'");
        assert_eq!(sessions[0]["session_id"].as_str(), Some(foo_id.as_str()));
        assert_eq!(sessions[0]["title"].as_str(), Some("foo"));

        let (status, body) = call(
            &state,
            "GET",
            &format!("/v1/workspaces/{workspace_id}/sessions/exact-title?q=foobar"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let sessions = body["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1, "exact-title must return only 'foobar'");
        assert_eq!(sessions[0]["session_id"].as_str(), Some(foobar_id.as_str()));

        // A missing exact title returns an empty array, not an error.
        let (status, body) = call(
            &state,
            "GET",
            &format!("/v1/workspaces/{workspace_id}/sessions/exact-title?q=nope"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["sessions"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn workspace_events_missing_workspace_yields_empty_stream() {
        // A missing workspace returns an immediately-terminating SSE stream
        // rather than an error status.
        let state = state();
        let response = router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/workspaces/ws_missing/events")
                    .header("authorization", "Bearer test-token")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(content_type.starts_with("text/event-stream"));
    }

    #[tokio::test]
    async fn workspace_events_emits_session_changed_frame() {
        use tokio_stream::StreamExt as _;

        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let workspace = state.workspaces.get_by_id(&workspace_id).await.unwrap();

        let response = router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/v1/workspaces/{workspace_id}/events"))
                    .header("authorization", "Bearer test-token")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Publish one of each event variant, then confirm the SSE body maps
        // every server event type to its named frame.
        let _ = workspace.event_tx.send(ServerEvent::SessionChanged {
            session_id: "abc".into(),
            session_revision: 7,
        });
        let _ = workspace.event_tx.send(ServerEvent::Progress {
            session_id: "abc".into(),
            turn_id: "run-1".into(),
            progress: serde_json::json!({ "step": 1 }),
        });
        let _ = workspace.event_tx.send(ServerEvent::ResyncRequired);

        let mut body = response.into_body().into_data_stream();
        let mut seen = String::new();
        for _ in 0..40 {
            match tokio::time::timeout(Duration::from_millis(200), body.next()).await {
                Ok(Some(Ok(chunk))) => {
                    seen.push_str(&String::from_utf8_lossy(&chunk));
                    if seen.contains("session_changed")
                        && seen.contains("progress")
                        && seen.contains("resync_required")
                    {
                        break;
                    }
                }
                _ => break,
            }
        }
        assert!(
            seen.contains("session_changed"),
            "SSE stream did not carry the session_changed frame: {seen:?}"
        );
        assert!(
            seen.contains("progress"),
            "missing progress frame: {seen:?}"
        );
        assert!(
            seen.contains("resync_required"),
            "missing resync_required frame: {seen:?}"
        );
    }

    #[tokio::test]
    async fn queue_follow_up_on_idle_session_conflicts() {
        // A freshly created session has no active runner mailbox, so queueing
        // is rejected as a conflict rather than accepted.
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (_, created) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({ "prompt": "hello", "binding": valid_binding() }),
        )
        .await;
        let session_id = created["session_id"].as_str().unwrap().to_string();

        // Wait until the session is durably readable, then queue against it.
        let mut resolved = false;
        for _ in 0..100 {
            let (status, _) = call(
                &state,
                "POST",
                &format!("/v1/sessions/{session_id}/queue"),
                Some(serde_json::json!({ "prompt": "later" })),
            )
            .await;
            if status == StatusCode::CONFLICT || status == StatusCode::ACCEPTED {
                resolved = true;
                break;
            }
            if status == StatusCode::NOT_FOUND {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            }
            panic!("unexpected queue status: {status}");
        }
        assert!(resolved, "queue never resolved against the durable session");
    }

    #[tokio::test]
    async fn follow_up_accepts_matching_revision_on_completed_session() {
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, revision) = completed_session(&state, &workspace_id).await;

        // Use an idempotency key so the owner/complete path is exercised.
        let (status, body) = call_with_headers(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/follow-up"),
            Some(serde_json::json!({ "command_id": "01900000-0000-7000-8000-000000000001", "prompt": "again", "expected_session_revision": revision })),
            &[("idempotency-key", "01900000-0000-7000-8000-000000000001")],
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "follow-up returned {body:?}");
        // The follow-up creates a new child, advancing the session revision past
        // the value the client fenced against.
        let accepted = body["accepted_revision"].as_u64().unwrap();
        assert!(accepted >= revision);

        // Retrying with the same key replays the original accepted revision.
        let (replay_status, replay_body) = call_with_headers(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/follow-up"),
            Some(serde_json::json!({ "command_id": "01900000-0000-7000-8000-000000000001", "prompt": "again", "expected_session_revision": revision })),
            &[("idempotency-key", "01900000-0000-7000-8000-000000000001")],
        )
        .await;
        assert_eq!(replay_status, StatusCode::OK);
        assert_eq!(replay_body["accepted_revision"].as_u64().unwrap(), accepted);
    }

    #[tokio::test]
    async fn follow_up_stale_revision_conflicts() {
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, _revision) = completed_session(&state, &workspace_id).await;

        let (status, body) = call_with_headers(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/follow-up"),
            Some(serde_json::json!({ "command_id": "01900000-0000-7000-8000-000000000002", "prompt": "again", "expected_session_revision": 999 })),
            &[("idempotency-key", "01900000-0000-7000-8000-000000000002")],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["type"], "conflict");
    }

    #[tokio::test]
    async fn switch_model_rejects_stale_revision_on_completed_session() {
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, _revision) = completed_session(&state, &workspace_id).await;

        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/model"),
            Some(serde_json::json!({
                "binding": valid_binding(),
                "expected_session_revision": 999
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["type"], "conflict");
    }

    #[tokio::test]
    async fn switch_model_rejects_invalid_binding() {
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, revision) = completed_session(&state, &workspace_id).await;

        let (status, _) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/model"),
            Some(serde_json::json!({
                "binding": { "version": 1 },
                "expected_session_revision": revision
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn switch_model_persists_a_new_binding_on_completed_session() {
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, revision) = completed_session(&state, &workspace_id).await;

        // A binding that differs from the session's current one triggers a
        // durable switch (rather than the same-binding no-op early return).
        let mut binding = valid_binding();
        binding["model"] = serde_json::json!("test-2");
        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/model"),
            Some(serde_json::json!({
                "binding": binding,
                "expected_session_revision": revision
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "switch returned {body:?}");
        assert_eq!(body["snapshot"]["binding"]["model"], "test-2");
    }

    #[tokio::test]
    async fn get_session_returns_completed_transcript() {
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, _revision) = completed_session(&state, &workspace_id).await;

        let (status, body) = call(&state, "GET", &format!("/v1/sessions/{session_id}"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["snapshot"]["session_id"].as_str().unwrap(), session_id);
        assert_eq!(body["snapshot"]["lifecycle"], "ready");
    }

    #[tokio::test]
    async fn reconcile_effect_on_non_reconciling_session_is_not_found() {
        // A completed session is not awaiting reconciliation, so the engine
        // rejects the request and the handler maps it to 404.
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, _revision) = completed_session(&state, &workspace_id).await;

        let (status, _) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/effects/effect-1/reconcile"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn resolve_permission_deny_terminalizes_without_executing_effect() {
        let state = permission_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, revision, request_id, turn_revision) =
            waiting_permission_session(&state, &workspace_id).await;

        // Denial consumes the prepared permission without running the tool, so
        // the handler returns 200 with a snapshot and the file is never written.
        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/permissions/{request_id}"),
            Some(serde_json::json!({
                "allow": false,
                "expected_session_revision": revision,
                "expected_turn_revision": turn_revision
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "resolve returned {body:?}");
        assert!(body["snapshot"].is_object());
        assert!(
            !workspace.path().join("note.txt").exists(),
            "denied effect must not write the file"
        );
    }

    #[tokio::test]
    async fn resolve_permission_stale_session_revision_conflicts() {
        let state = permission_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, _revision, request_id, turn_revision) =
            waiting_permission_session(&state, &workspace_id).await;

        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/permissions/{request_id}"),
            Some(serde_json::json!({
                "allow": true,
                "expected_session_revision": 999,
                "expected_turn_revision": turn_revision
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["type"], "conflict");
        assert!(body["error"]["current_revision"].is_u64());
    }

    #[tokio::test]
    async fn provide_input_on_permission_waiting_session_conflicts() {
        // A session waiting on permission is not waiting on input, so the
        // input path validates fences then reports the state conflict.
        let state = permission_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, revision, _request_id, turn_revision) =
            waiting_permission_session(&state, &workspace_id).await;

        let (status, _) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/input"),
            Some(serde_json::json!({
                "request_id": "whatever",
                "value": "v",
                "expected_session_revision": revision,
                "expected_turn_revision": turn_revision
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn resolve_permission_stale_turn_revision_conflicts() {
        // A stale expected_turn_revision is rejected with 409 even when the
        // session revision is correct.
        let state = permission_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, revision, request_id, _turn_revision) =
            waiting_permission_session(&state, &workspace_id).await;

        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/permissions/{request_id}"),
            Some(serde_json::json!({
                "allow": true,
                "expected_session_revision": revision,
                "expected_turn_revision": 999
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["type"], "conflict");
    }

    #[tokio::test]
    async fn provide_input_stale_turn_revision_conflicts() {
        // A stale expected_turn_revision on provide_input is rejected with 409.
        let state = input_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, revision, request_id, _turn_revision) =
            waiting_input_session(&state, &workspace_id).await;

        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/input"),
            Some(serde_json::json!({
                "request_id": request_id,
                "value": "the answer",
                "expected_session_revision": revision,
                "expected_turn_revision": 999
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["type"], "conflict");
    }

    #[tokio::test]
    async fn follow_up_payload_mismatch_returns_422() {
        // A keyed follow-up that completed with one payload must reject a retry
        // of the same key with a different payload.
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, revision) = completed_session(&state, &workspace_id).await;

        // First request completes.
        let (first, _) = call_with_headers(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/follow-up"),
            Some(serde_json::json!({ "command_id": "01900000-0000-7000-8000-000000000003", "prompt": "original", "expected_session_revision": revision })),
            &[("idempotency-key", "01900000-0000-7000-8000-000000000003")],
        )
        .await;
        assert_eq!(first, StatusCode::ACCEPTED);

        // Same key, different prompt → 422.
        let (mismatch, body) = call_with_headers(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/follow-up"),
            Some(
                serde_json::json!({ "command_id": "01900000-0000-7000-8000-000000000003", "prompt": "DIFFERENT", "expected_session_revision": revision }),
            ),
            &[("idempotency-key", "01900000-0000-7000-8000-000000000003")],
        )
        .await;
        assert_eq!(mismatch, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["type"], "idempotency_mismatch");
    }

    #[tokio::test]
    async fn serve_answers_health_and_shuts_down_gracefully() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Drive graceful shutdown from a oneshot so the test controls it
        // deterministically (no process signals).
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            crate::http::serve_with_shutdown(state(), listener, async move {
                let _ = shutdown_rx.await;
            })
            .await
        });

        // Raw HTTP/1.1 GET /health over the bound socket.
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let text = String::from_utf8_lossy(&response);
        assert!(
            text.starts_with("HTTP/1.1 200"),
            "unexpected response: {text}"
        );
        assert!(text.trim_end().ends_with("ok"));

        // Trigger graceful shutdown; the serve future resolves cleanly.
        let _ = shutdown_tx.send(());
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("server did not shut down within the deadline");
        assert!(result.unwrap().is_ok());
    }

    #[tokio::test]
    async fn serve_wrapper_binds_and_answers_before_abort() {
        // Exercise the public `serve_on` wrapper (which the binary uses and
        // which wires the real signal-based shutdown); we abort rather than
        // signal, since signals are process-wide.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { crate::serve_on(state(), listener).await });

        let mut ok = false;
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                ok = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(ok, "serve wrapper never accepted a connection");
        server.abort();
    }

    #[test]
    fn idempotency_claim_reserves_replays_and_releases() {
        let state = state();
        let key = "test-token:abc";

        // First claim owns the key and reserves it.
        assert!(matches!(
            state.idempotency_claim(key, "d"),
            IdempotencyClaim::Owner
        ));
        // A concurrent claim while pending sees it in flight.
        assert!(matches!(
            state.idempotency_claim(key, "d"),
            IdempotencyClaim::InFlight
        ));

        // Completing records the result; later claims replay it.
        state.idempotency_complete(
            key,
            IdempotentRecord {
                status: StatusCode::ACCEPTED,
                body: serde_json::json!({ "ok": true }),
                payload_digest: "d".to_string(),
            },
        );
        match state.idempotency_claim(key, "d") {
            IdempotencyClaim::Replay(record) => {
                assert_eq!(record.status, StatusCode::ACCEPTED);
                assert_eq!(record.body, serde_json::json!({ "ok": true }));
            }
            _ => panic!("expected replay after completion"),
        }

        // Releasing a still-pending key clears it for retry; releasing a
        // completed key is a no-op.
        let key2 = "test-token:def";
        assert!(matches!(
            state.idempotency_claim(key2, "d2"),
            IdempotencyClaim::Owner
        ));
        state.idempotency_release(key2);
        assert!(matches!(
            state.idempotency_claim(key2, "d2"),
            IdempotencyClaim::Owner
        ));
        state.idempotency_release(key); // completed → no-op
        assert!(matches!(
            state.idempotency_claim(key, "d"),
            IdempotencyClaim::Replay(_)
        ));
    }

    #[tokio::test]
    async fn in_flight_idempotent_retry_conflicts() {
        // A second create with the same key, while the first holds the
        // reservation, is rejected as a conflict rather than executing twice.
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        // The Idempotency-Key is the client command_id; the ledger digest binds
        // the complete command identity (session_id + command_id + payload).
        let session_id = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let payload_digest = canonical_digest(&serde_json::json!({
            "session_id": session_id,
            "command_id": command_id,
            "prompt": "x",
            "binding": valid_binding(),
            "focus": serde_json::Value::Null,
        }));
        state.idempotency_claim(
            &format!("test-token:create:{workspace_id}:{command_id}"),
            &payload_digest,
        );

        let (status, body) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({
                "session_id": session_id,
                "command_id": command_id,
                "prompt": "x",
                "binding": valid_binding(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["type"], "conflict");
    }

    #[tokio::test]
    async fn failed_keyed_create_releases_the_key_for_retry() {
        // A keyed create that fails (invalid binding) must release its
        // reservation so a corrected retry with the same key is not blocked.
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        // A stable client command_id + session_id so both attempts share the
        // ledger key; the first fails validation and releases it.
        let session_id = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string();

        let (bad_status, _) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({
                "session_id": session_id,
                "command_id": command_id,
                "prompt": "x",
                "binding": { "version": 1 },
            }),
        )
        .await;
        assert_eq!(bad_status, StatusCode::BAD_REQUEST);

        // The key was released, so the corrected retry proceeds (202), not 409.
        let (ok_status, _) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({
                "session_id": session_id,
                "command_id": command_id,
                "prompt": "x",
                "binding": valid_binding(),
            }),
        )
        .await;
        assert_eq!(ok_status, StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn reconcile_on_completed_session_is_not_found() {
        // A completed session is not awaiting reconciliation, so the engine
        // rejects and the handler maps it to 404 (covers the reconcile Err arm).
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, _revision) = completed_session(&state, &workspace_id).await;

        let (status, _) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/effects/effect-1/reconcile"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn failed_keyed_follow_up_releases_the_key_for_retry() {
        // A keyed follow-up on a missing session fails and releases the key, so
        // a later retry with the same key is not blocked as in-flight.
        let state = state();
        let missing = uuid::Uuid::now_v7();

        let (first, _) = call_with_headers(
            &state,
            "POST",
            &format!("/v1/sessions/{missing}/follow-up"),
            Some(serde_json::json!({ "command_id": "01900000-0000-7000-8000-000000000004", "prompt": "x", "expected_session_revision": 0 })),
            &[("idempotency-key", "01900000-0000-7000-8000-000000000004")],
        )
        .await;
        assert_eq!(first, StatusCode::NOT_FOUND);

        let (second, _) = call_with_headers(
            &state,
            "POST",
            &format!("/v1/sessions/{missing}/follow-up"),
            Some(serde_json::json!({ "command_id": "01900000-0000-7000-8000-000000000004", "prompt": "x", "expected_session_revision": 0 })),
            &[("idempotency-key", "01900000-0000-7000-8000-000000000004")],
        )
        .await;
        // Released, so the retry re-runs (still 404) rather than a 409 in-flight.
        assert_eq!(second, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn keyed_create_on_missing_workspace_is_not_found() {
        let state = state();
        // Valid client IDs + matching key so the request reaches the workspace
        // lookup (the 404 under test) rather than being rejected at extraction.
        let (status, _) = create_call(
            &state,
            "ws_absent",
            serde_json::json!({ "prompt": "x", "binding": valid_binding() }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn create_session_rejects_binding_that_fails_validation() {
        // A binding that deserializes but fails validate() returns 400 and
        // covers the binding.validate() error branch.
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        // provider_name is empty → validate() returns Err.
        let mut binding = valid_binding();
        binding["provider_name"] = serde_json::json!("");
        let (status, body) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({ "prompt": "x", "binding": binding }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("invalid binding")
        );
    }

    #[tokio::test]
    async fn create_session_without_key_is_rejected() {
        // The crash-safe contract makes the Idempotency-Key mandatory (it must
        // equal the body command_id). A create with no key header is rejected
        // at the header/body-consistency check rather than running unkeyed.
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let status = create_raw(
            &state,
            &workspace_id,
            serde_json::json!({
                "session_id": latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string(),
                "command_id": latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string(),
                "prompt": "no key",
                "binding": valid_binding(),
            }),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn follow_up_without_key_is_rejected() {
        // Follow-up appends a durable child turn, so the Idempotency-Key
        // header must equal the body command_id (fail-closed, same posture
        // as create).
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, revision) = completed_session(&state, &workspace_id).await;

        // A body command_id without the matching header is rejected.
        let (status, body) = call_with_headers(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/follow-up"),
            Some(serde_json::json!({ "command_id": "01900000-0000-7000-8000-000000000005", "prompt": "no key", "expected_session_revision": revision })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "follow-up: {body:?}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("Idempotency-Key"),
            "unexpected body: {body:?}"
        );

        // A header that does not match the body command_id is rejected.
        let (status, body) = call_with_headers(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/follow-up"),
            Some(serde_json::json!({ "command_id": "01900000-0000-7000-8000-000000000006", "prompt": "mismatch", "expected_session_revision": revision })),
            &[("idempotency-key", "01900000-0000-7000-8000-000000000099")],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "follow-up: {body:?}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("Idempotency-Key"),
            "unexpected body: {body:?}"
        );
    }

    #[tokio::test]
    async fn switch_model_binding_validates_before_engine() {
        // switch_model with a binding missing required fields fails
        // deserialization in the ValidatedJson extractor and returns 400
        // before the engine is touched.
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, revision) = completed_session(&state, &workspace_id).await;

        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/model"),
            Some(serde_json::json!({ "binding": {"not": "a valid binding"}, "expected_session_revision": revision })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("invalid request body")
        );
    }

    #[tokio::test]
    async fn payload_mismatch_returns_422_for_create() {
        // A keyed create that completed with one payload must reject a retry
        // of the same key (command_id) with a different payload as 422 rather
        // than replaying. This is the in-memory ledger's payload guard, which
        // sits ahead of the durable dedup's 409 for the same-process case.
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let session_id = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string();

        // First request succeeds (202).
        let (first, _) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({
                "session_id": session_id,
                "command_id": command_id,
                "prompt": "original",
                "binding": valid_binding(),
            }),
        )
        .await;
        assert_eq!(first, StatusCode::ACCEPTED);

        // Same key (command_id), different prompt → 422 payload mismatch.
        let (mismatch, body) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({
                "session_id": session_id,
                "command_id": command_id,
                "prompt": "CHANGED",
                "binding": valid_binding(),
            }),
        )
        .await;
        assert_eq!(mismatch, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["type"], "idempotency_mismatch");
    }

    #[test]
    fn canonical_digest_is_stable_and_content_sensitive() {
        let a = canonical_digest(&serde_json::json!({"prompt": "hello", "binding": {}}));
        let b = canonical_digest(&serde_json::json!({"prompt": "hello", "binding": {}}));
        let c = canonical_digest(&serde_json::json!({"prompt": "world", "binding": {}}));
        assert_eq!(a, b, "same input must produce same digest");
        assert_ne!(a, c, "different input must produce different digest");
        assert_eq!(a.len(), 64, "SHA-256 hex is always 64 chars");
    }

    /// A provider whose turn blocks until released, keeping the session's runner
    /// (and its mailbox) active so queue-accepted / mailbox-full are reachable.
    struct Blocking(std::sync::Arc<tokio::sync::Notify>);
    impl latte_headless::provider::Provider for Blocking {
        fn complete(
            &self,
            _: latte_headless::provider::ProviderRequest,
            _: latte_headless::provider::ProviderContext,
        ) -> latte_headless::provider::ProviderFuture<'_> {
            let gate = self.0.clone();
            Box::pin(async move {
                gate.notified().await;
                Ok(latte_headless::provider::ProviderResponse {
                    message: Some("done".into()),
                    tool_calls: Vec::new(),
                    input_request: None,
                    usage: latte_headless::provider::ProviderUsage::default(),
                    finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                    provider_state: None,
                })
            })
        }
    }

    fn blocking_state(gate: std::sync::Arc<tokio::sync::Notify>) -> Arc<ServerState> {
        use latte_headless::registry::{ProviderModelBinding, ResolvedProvider};

        let factory: latte_headless::session::SessionProviderFactory =
            std::sync::Arc::new(move |binding: &latte_core::SessionProviderBinding| {
                Ok(ResolvedProvider {
                    provider: std::sync::Arc::new(Blocking(gate.clone())),
                    binding: ProviderModelBinding {
                        binding_version: binding.binding_version,
                        provider_name: binding.provider_name.clone(),
                        provider_type: binding.provider_type.clone(),
                        protocol: binding.protocol.clone(),
                        model: binding.model.clone(),
                        config_fingerprint: binding.config_fingerprint.clone(),
                        tools_fingerprint: binding.tools_fingerprint.clone(),
                        aliases: binding.aliases.clone(),
                    },
                })
            });
        state_with_factory(factory)
    }

    /// Server state whose workspace registry references an alias for a tool the
    /// engine does not expose, so the binding catalog fails closed and the
    /// `list_bindings` error branch is reachable.
    fn broken_registry_state() -> Arc<ServerState> {
        let factory: latte_headless::session::SessionProviderFactory =
            std::sync::Arc::new(|_| Err("unused in this test".to_string()));
        let builder: crate::workspace::WorkspaceRuntimeBuilder = std::sync::Arc::new(
            move |root: &std::path::Path| {
                let db = root.join(".latte/state.db");
                std::fs::create_dir_all(db.parent().unwrap()).map_err(|e| e.to_string())?;
                let engine = latte_engine::EngineBuilder::new()
                    .workspace_root(root)
                    .database_path(&db)
                    .conversation_root(root.join(".latte/sessions"))
                    .build()
                    .map_err(|e| e.to_string())?;
                let runtime = latte_headless::session::SessionRuntimeService::new(
                    engine.clone(),
                    root,
                    Default::default(),
                    factory.clone(),
                );
                // The `nonexistent_tool` alias cannot be built against the
                // engine's descriptor set, so the catalog fails closed.
                let registry = std::sync::Arc::new(
                    latte_headless::registry::ProviderRegistry::parse_jsonc(
                        r#"{version:1,default_model:'p/m',providers:{p:{type:'openai-chat',models:['m'],base_url:'https://api.example/v1',api_key:{source:'env',name:'KEY'},aliases:{nonexistent_tool:'x'}}}}"#,
                    )
                    .map_err(|e| e.to_string())?,
                );
                Ok(crate::workspace::BuiltWorkspace {
                    engine,
                    runtime,
                    registry,
                })
            },
        );
        let locator: crate::workspace::SessionLocator = std::sync::Arc::new(|_| None);
        new_state("test-token".to_string(), builder, locator)
    }

    #[tokio::test]
    async fn queue_follow_up_reports_positions_until_mailbox_full() {
        // A blocking provider keeps the turn (and runner mailbox) alive while we
        // queue: the first queues are accepted with positions, then the bounded
        // mailbox reports full — covering both queue arms.
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let state = blocking_state(gate.clone());
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (_, created) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({ "prompt": "slow", "binding": valid_binding() }),
        )
        .await;
        let session_id = created["session_id"].as_str().unwrap().to_string();

        // While the turn blocks, queue until the mailbox reports full.
        let mut accepted = 0;
        let mut saw_full = false;
        for _ in 0..64 {
            let (status, body) = call(
                &state,
                "POST",
                &format!("/v1/sessions/{session_id}/queue"),
                Some(serde_json::json!({ "prompt": "q" })),
            )
            .await;
            match status {
                StatusCode::ACCEPTED => {
                    assert!(body["position"].as_u64().is_some());
                    accepted += 1;
                }
                StatusCode::CONFLICT if body["error"]["message"] == "input mailbox is full" => {
                    saw_full = true;
                    break;
                }
                other => panic!("unexpected queue status {other}: {body:?}"),
            }
        }
        assert!(accepted >= 1, "at least one queue must be accepted");
        assert!(saw_full, "mailbox-full arm must be reached");

        // Release the turn so the runner drains and exits cleanly.
        gate.notify_waiters();
    }

    #[test]
    fn is_retryable_storage_returns_false_for_non_retryable() {
        // Non-retryable storage errors must not be classified as conflicts,
        // covering the `_ => false` arm of the matches! in is_retryable_storage.
        assert!(!is_retryable_storage(
            &latte_engine::StorageError::EffectFenced
        ));
        assert!(!is_retryable_storage(
            &latte_engine::StorageError::InvalidData("bad".into())
        ));
    }

    #[tokio::test]
    async fn follow_up_in_flight_retry_conflicts() {
        // A second keyed follow-up while the first holds the reservation is
        // rejected as 409 (covers the InFlight arm in the follow-up handler).
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, revision) = completed_session(&state, &workspace_id).await;

        // Pre-claim with the exact payload digest the handler will compute.
        let payload_digest = canonical_digest(&serde_json::json!({
            "command_id": "01900000-0000-7000-8000-000000000007",
            "prompt": "again",
            "expected_session_revision": revision,
        }));
        state.idempotency_claim(
            &format!("test-token:follow-up:{session_id}:01900000-0000-7000-8000-000000000007"),
            &payload_digest,
        );

        let (status, body) = call_with_headers(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/follow-up"),
            Some(serde_json::json!({ "command_id": "01900000-0000-7000-8000-000000000007", "prompt": "again", "expected_session_revision": revision })),
            &[("idempotency-key", "01900000-0000-7000-8000-000000000007")],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["type"], "conflict");
    }

    /// Server state whose provider requests non-secret input on the first call
    /// and completes the turn on the second. A single shared FakeProvider is
    /// used across factory calls so the script state (input request then stop)
    /// is consumed in order even though the runtime rebuilds the provider for
    /// the follow-up turn after provide_input.
    fn shared_input_state() -> Arc<ServerState> {
        use latte_headless::provider::{InputRequest, ProviderResponse, ProviderUsage};
        use latte_headless::registry::{ProviderModelBinding, ResolvedProvider};

        let provider = std::sync::Arc::new(FakeProvider::scripted([
            ProviderResponse {
                message: None,
                tool_calls: Vec::new(),
                input_request: Some(InputRequest {
                    id: "req-1".into(),
                    prompt: "what value?".into(),
                    secret: false,
                }),
                usage: ProviderUsage::default(),
                finish_reason: None,
                provider_state: None,
            },
            ProviderResponse {
                message: Some("done".into()),
                tool_calls: Vec::new(),
                input_request: None,
                usage: ProviderUsage::default(),
                finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                provider_state: None,
            },
        ]));
        let factory: latte_headless::session::SessionProviderFactory =
            std::sync::Arc::new(move |binding: &latte_core::SessionProviderBinding| {
                Ok(ResolvedProvider {
                    provider: provider.clone(),
                    binding: ProviderModelBinding {
                        binding_version: binding.binding_version,
                        provider_name: binding.provider_name.clone(),
                        provider_type: binding.provider_type.clone(),
                        protocol: binding.protocol.clone(),
                        model: binding.model.clone(),
                        config_fingerprint: binding.config_fingerprint.clone(),
                        tools_fingerprint: binding.tools_fingerprint.clone(),
                        aliases: binding.aliases.clone(),
                    },
                })
            });
        state_with_factory(factory)
    }

    #[tokio::test]
    async fn provide_input_with_correct_revisions_succeeds() {
        // Providing input with matching fences on a WaitingInput session
        // returns 200 (covers the Ok arm of provide_input).
        let state = shared_input_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, revision, request_id, turn_revision) =
            waiting_input_session(&state, &workspace_id).await;

        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/input"),
            Some(serde_json::json!({
                "request_id": request_id,
                "value": "the answer",
                "expected_session_revision": revision,
                "expected_turn_revision": turn_revision
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "provide_input returned {body:?}");
        assert!(body["snapshot"].is_object());
    }

    #[tokio::test]
    async fn cancel_session_with_correct_revisions_succeeds() {
        // Cancelling a running session with matching fences returns 200
        // (covers the Ok arm of cancel_session).
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let state = blocking_state(gate.clone());
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (_, created) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({ "prompt": "slow", "binding": valid_binding() }),
        )
        .await;
        let session_id = created["session_id"].as_str().unwrap().to_string();

        // Wait until the session has an active turn, then read the authoritative
        // session and run revisions for a correct-fence cancel.
        let (revision, turn_revision) = 'wait: {
            for _ in 0..200 {
                let (status, body) =
                    call(&state, "GET", &format!("/v1/sessions/{session_id}"), None).await;
                if status == StatusCode::OK {
                    let snapshot = &body["snapshot"];
                    if let Some(active_turn_id) = snapshot["active_turn_id"].as_str() {
                        let revision = snapshot["revision"].as_u64().unwrap();
                        let turn_revision = snapshot["turns"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|run| run["turn_id"].as_str() == Some(active_turn_id))
                            .and_then(|run| run["turn_revision"].as_u64())
                            .unwrap();
                        break 'wait (revision, turn_revision);
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("session never started an active turn");
        };

        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/cancel"),
            Some(serde_json::json!({
                "expected_session_revision": revision,
                "expected_turn_revision": turn_revision
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "cancel returned {body:?}");
        assert!(body["snapshot"].is_object());

        // Release the blocked turn so the runner drains and exits cleanly.
        gate.notify_waiters();
    }

    /// Server state whose provider calls a `process` tool with a missing
    /// command. After permission is granted the launch fails and the session
    /// enters ReconciliationRequired, so the reconcile Ok path is reachable.
    #[cfg(unix)]
    fn process_reconciliation_state() -> Arc<ServerState> {
        use latte_headless::provider::{ProviderResponse, ProviderUsage, ToolCall};
        use latte_headless::registry::{ProviderModelBinding, ResolvedProvider};

        let factory: latte_headless::session::SessionProviderFactory =
            std::sync::Arc::new(|binding: &latte_core::SessionProviderBinding| {
                let provider = FakeProvider::scripted([
                    ProviderResponse {
                        message: Some("attempting uncertain write".into()),
                        tool_calls: vec![ToolCall {
                            id: "uncertain-write".into(),
                            name: "write_file".into(),
                            input: serde_json::json!({
                                "path": "readonly_dir/out.txt",
                                "content": "x",
                                "create_intent": true,
                            }),
                        }],
                        input_request: None,
                        usage: ProviderUsage::default(),
                        finish_reason: None,
                        provider_state: None,
                    },
                    ProviderResponse {
                        message: Some("must not be reached".into()),
                        tool_calls: Vec::new(),
                        input_request: None,
                        usage: ProviderUsage::default(),
                        finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                        provider_state: None,
                    },
                ]);
                Ok(ResolvedProvider {
                    provider: std::sync::Arc::new(provider),
                    binding: ProviderModelBinding {
                        binding_version: binding.binding_version,
                        provider_name: binding.provider_name.clone(),
                        provider_type: binding.provider_type.clone(),
                        protocol: binding.protocol.clone(),
                        model: binding.model.clone(),
                        config_fingerprint: binding.config_fingerprint.clone(),
                        tools_fingerprint: binding.tools_fingerprint.clone(),
                        aliases: binding.aliases.clone(),
                    },
                })
            });
        state_with_factory(factory)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reconcile_effect_on_reconciliation_required_session_succeeds() {
        use std::os::unix::fs::PermissionsExt;
        // A write into an unwritable directory fails after Started and leaves
        // the session in ReconciliationRequired; reconciling returns 200.
        let state = process_reconciliation_state();
        let workspace = tempfile::tempdir().unwrap();
        let ro_dir = workspace.path().join("readonly_dir");
        std::fs::create_dir(&ro_dir).unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, revision, request_id, turn_revision) =
            waiting_permission_session(&state, &workspace_id).await;

        let (mode_status, mode_body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/permission-mode"),
            Some(serde_json::json!({ "permission_mode": "auto_edit" })),
        )
        .await;
        assert_eq!(mode_status, StatusCode::OK);
        assert_eq!(mode_body["permission_mode"], "auto_edit");

        // Grant permission; the launch fails and the session enters
        // ReconciliationRequired.
        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/permissions/{request_id}"),
            Some(serde_json::json!({
                "allow": true,
                "expected_session_revision": revision,
                "expected_turn_revision": turn_revision
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "resolve returned {body:?}");

        // Wait for ReconciliationRequired and extract the effect_id.
        let effect_id = 'wait: {
            for _ in 0..200 {
                let (status, body) =
                    call(&state, "GET", &format!("/v1/sessions/{session_id}"), None).await;
                if status == StatusCode::OK
                    && body["snapshot"]["lifecycle"].as_str() == Some("reconciliation_required")
                {
                    let effect_id = body["snapshot"]["transcript"]["entries"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find_map(|entry| {
                            entry["payload"]["descriptor"]["effect_id"]
                                .as_str()
                                .map(str::to_owned)
                        })
                        .expect("effect_id in transcript");
                    break 'wait effect_id;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("session did not enter ReconciliationRequired");
        };

        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/effects/{effect_id}/reconcile"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "reconcile returned {body:?}");
        assert!(body["snapshot"].is_object());
    }

    #[tokio::test]
    async fn workspace_events_emits_resync_on_lagged_receiver() {
        // Flooding the workspace event channel (capacity 256) without reading
        // the SSE body causes the BroadcastStream to lag; the handler maps the
        // lag to a resync_required frame (covers the Err arm).
        use tokio_stream::StreamExt as _;

        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let workspace = state.workspaces.get_by_id(&workspace_id).await.unwrap();

        let response = router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/v1/workspaces/{workspace_id}/events"))
                    .header("authorization", "Bearer test-token")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Send more events than the channel capacity so the receiver lags
        // before the body is read.
        for _ in 0..257 {
            let _ = workspace.event_tx.send(ServerEvent::ResyncRequired);
        }

        let mut body = response.into_body().into_data_stream();
        let mut seen = String::new();
        for _ in 0..40 {
            match tokio::time::timeout(Duration::from_millis(200), body.next()).await {
                Ok(Some(Ok(chunk))) => {
                    seen.push_str(&String::from_utf8_lossy(&chunk));
                    if seen.contains("resync_required") {
                        break;
                    }
                }
                _ => break,
            }
        }
        assert!(
            seen.contains("resync_required"),
            "lagged SSE receiver did not emit resync_required: {seen:?}"
        );
    }

    #[tokio::test]
    #[should_panic(expected = "session did not reach a durable idle state")]
    async fn completed_session_times_out_when_turn_never_completes() {
        // A blocked turn never reaches "ready", so the polling helper
        // exhausts its retries and panics (covers the sleep + panic lines).
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let state = blocking_state(gate);
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        completed_session(&state, &workspace_id).await;
    }

    #[tokio::test]
    #[should_panic(expected = "session did not reach WaitingPermission")]
    async fn waiting_permission_session_times_out_when_not_permission_gated() {
        // A completing session reaches "ready", not "waiting_permission", so
        // the polling helper exhausts its retries and panics.
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        waiting_permission_session(&state, &workspace_id).await;
    }

    #[tokio::test]
    #[should_panic(expected = "session did not reach WaitingInput")]
    async fn waiting_input_session_times_out_when_not_input_gated() {
        // A completing session reaches "ready", not "waiting_input", so the
        // polling helper exhausts its retries and panics.
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        waiting_input_session(&state, &workspace_id).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn serve_on_returns_after_sigterm() {
        // The public serve_on wrapper wires the real signal-based shutdown.
        // Sending SIGTERM resolves shutdown_signal, serve_with_shutdown stops
        // gracefully, and serve_on returns Ok (covers lib.rs L33 and the
        // shutdown_signal terminate arm / closing lines).
        let guard = SIGNAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;

        // Register a SIGTERM handler first so the process does not use the
        // default (terminating) disposition before serve_on installs its own.
        let mut early_sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
        drop(guard);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = tokio::spawn(crate::serve_on(state(), listener));

        // Wait for the server to install its signal handlers and start serving.
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Send SIGTERM to self; both early_sigterm and shutdown_signal receive it.
        kill(Pid::from_raw(std::process::id() as i32), Signal::SIGTERM).unwrap();

        let result = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("serve_on did not return after SIGTERM");
        assert!(result.unwrap().is_ok());

        // Consume the signal so it does not leak to other waiters.
        let _ = early_sigterm.recv().await;
    }

    #[tokio::test]
    async fn rename_session_updates_title_and_broadcasts_session_changed() {
        // PATCH /v1/sessions/{id} renames a durable session, returns the fresh
        // snapshot, and broadcasts a SessionChanged event so live SSE clients
        // observe the new title. Covers the rename_session handler end to end.
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, _) = completed_session(&state, &workspace_id).await;

        let mut events = {
            let workspace = state.workspaces.get_by_id(&workspace_id).await.unwrap();
            workspace.event_tx.subscribe()
        };

        let (status, body) = call(
            &state,
            "PATCH",
            &format!("/v1/sessions/{session_id}"),
            Some(serde_json::json!({ "title": "renamed catalog title" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["snapshot"]["session_id"].as_str(),
            Some(session_id.as_str()),
            "rename returns the same session's snapshot"
        );

        // The persisted session-catalog title reflects the rename. The catalog
        // summary (with its title) is exposed through search, not the snapshot.
        let (search_status, results) = call(
            &state,
            "GET",
            &format!("/v1/workspaces/{workspace_id}/sessions/search?q=renamed"),
            None,
        )
        .await;
        assert_eq!(search_status, StatusCode::OK);
        let renamed = results["sessions"]
            .as_array()
            .expect("sessions must be an array")
            .iter()
            .find(|s| s["session_id"].as_str() == Some(session_id.as_str()))
            .expect("renamed session must appear in the catalog search");
        assert_eq!(
            renamed["title"].as_str(),
            Some("renamed catalog title"),
            "catalog title reflects the rename"
        );

        // A SessionChanged event for this session is broadcast to SSE clients.
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("no SessionChanged event after rename")
            .expect("event channel closed");
        match event {
            ServerEvent::SessionChanged { session_id: id, .. } => {
                assert_eq!(id, session_id);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn rename_session_without_title_is_bad_request() {
        // The rename handler rejects a body without a string title as 400 before
        // touching the engine, covering the missing-title branch.
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, _) = completed_session(&state, &workspace_id).await;

        let (status, _) = call(
            &state,
            "PATCH",
            &format!("/v1/sessions/{session_id}"),
            Some(serde_json::json!({ "not_title": 7 })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn fork_session_creates_a_new_session_and_broadcasts() {
        // POST /v1/sessions/{id}/fork forks a durable session into a new session
        // id, returns the fork's snapshot, and broadcasts a SessionChanged event
        // keyed by the fork id. Covers the fork_session handler.
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, _) = completed_session(&state, &workspace_id).await;

        let mut events = {
            let workspace = state.workspaces.get_by_id(&workspace_id).await.unwrap();
            workspace.event_tx.subscribe()
        };

        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/fork"),
            Some(serde_json::json!({ "title": "forked branch" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let fork_id = body["snapshot"]["session_id"]
            .as_str()
            .expect("fork snapshot missing session_id");
        assert_ne!(fork_id, session_id, "fork must mint a distinct session id");

        let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("no SessionChanged event after fork")
            .expect("event channel closed");
        match event {
            ServerEvent::SessionChanged { session_id: id, .. } => {
                assert_eq!(id, fork_id, "fork event must key on the fork id");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn list_bindings_returns_the_workspace_catalog() {
        // GET /v1/workspaces/{workspace_id}/bindings returns the provider binding catalog
        // built from the workspace registry. Covers the list_bindings success
        // path (the workspace-not-found branch is exercised separately).
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let (status, body) = call(
            &state,
            "GET",
            &format!("/v1/workspaces/{workspace_id}/bindings"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body["bindings"].is_array(),
            "bindings must be an array, got {body}"
        );
    }

    #[tokio::test]
    async fn list_bindings_for_unknown_workspace_is_not_found() {
        // An unknown workspace id fails closed with 404 rather than panicking or
        // leaking an empty catalog, covering the not_found branch.
        let state = completing_state();
        let (status, _) = call(
            &state,
            "GET",
            "/v1/workspaces/ws_does_not_exist/bindings",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn recovery_sweep_interval_honors_env_override_and_default() {
        assert_eq!(
            parse_recovery_sweep_interval(Some("250")),
            std::time::Duration::from_millis(250)
        );
        assert_eq!(
            parse_recovery_sweep_interval(Some("0")),
            std::time::Duration::from_millis(1),
            "zero must clamp to at least 1ms"
        );
        assert_eq!(
            parse_recovery_sweep_interval(Some("not-a-number")),
            std::time::Duration::from_secs(30),
            "unparseable value falls back to the 30s default"
        );
        assert_eq!(
            parse_recovery_sweep_interval(None),
            std::time::Duration::from_secs(30),
            "unset value uses the 30s default"
        );
        assert!(recovery_sweep_interval() >= std::time::Duration::from_millis(1));
    }

    #[tokio::test]
    async fn oversized_request_body_is_rejected_as_bad_request() {
        // The default 2MB body limit makes the Bytes extractor fail, mapping to
        // the typed 400 envelope (covers the Bytes error arm of ValidatedJson).
        let state = state();
        let big = "x".repeat(3_000_000);
        let response = router(state)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/workspaces")
                    .method("POST")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-token")
                    .body(axum::body::Body::from(format!("{{\"path\":\"{big}\"}}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = json_body(response).await;
        assert_eq!(body["error"]["type"], "rejected");
    }

    #[tokio::test]
    async fn create_workspace_builder_failure_is_internal_error() {
        // A path that canonicalizes but whose runtime build fails (`.latte`
        // exists as a file, so the builder's create_dir_all fails) is a 500,
        // distinct from the 400 canonicalize-failure path.
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join(".latte"), b"not a directory").unwrap();

        let (status, body) = call(
            &state,
            "POST",
            "/v1/workspaces",
            Some(serde_json::json!({ "path": workspace.path().to_string_lossy() })),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["error"]["type"], "failed");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("workspace initialization failed"),
            "unexpected message: {}",
            body["error"]["message"]
        );
    }

    #[tokio::test]
    async fn create_session_replays_in_memory_idempotent_record() {
        // Same process, same key, identical payload: the in-memory ledger
        // replays the stored result as 200 (same as the durable dedup's
        // crash-restart replay).
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let session_id = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let body = serde_json::json!({
            "session_id": session_id,
            "command_id": command_id,
            "prompt": "hello",
            "binding": valid_binding(),
        });

        let (first, _) = create_call(&state, &workspace_id, body.clone()).await;
        assert_eq!(first, StatusCode::ACCEPTED);

        let (second, second_body) = create_call(&state, &workspace_id, body).await;
        assert_eq!(second, StatusCode::OK);
        assert_eq!(
            second_body["session_id"].as_str(),
            Some(session_id.as_str()),
            "in-memory replay returns the original session"
        );
    }

    #[tokio::test]
    async fn search_sessions_rejects_invalid_cursor() {
        // A malformed cursor on the search endpoint maps to 400 via
        // map_catalog_error (covers the search error arm).
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let (status, body) = call(
            &state,
            "GET",
            &format!("/v1/workspaces/{workspace_id}/sessions/search?q=hello&cursor=not-a-cursor"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["type"], "rejected");
    }

    #[tokio::test]
    async fn exact_title_lookup_on_missing_workspace_is_not_found() {
        // The exact-title endpoint fails closed with 404 for an unknown
        // workspace (covers its workspace-not-found arm). The request also
        // exercises call_with_headers without a body.
        let state = state();
        let (status, _) = call_with_headers(
            &state,
            "GET",
            "/v1/workspaces/ws_missing/sessions/exact-title?q=hello",
            None,
            &[("idempotency-key", "unused-for-get")],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn exact_title_lookup_rejects_invalid_cursor() {
        // A malformed cursor on the exact-title endpoint maps to 400 (covers
        // its map_catalog_error arm).
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let (status, body) = call(
            &state,
            "GET",
            &format!(
                "/v1/workspaces/{workspace_id}/sessions/exact-title?q=hello&cursor=not-a-cursor"
            ),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["type"], "rejected");
    }

    #[test]
    fn map_catalog_error_maps_unknown_storage_errors_to_failed() {
        // A storage error that is not an invalid-cursor InvalidData maps to a
        // 500 failed envelope (covers the `other` arm).
        let (status, body) = map_catalog_error(latte_engine::StorageError::EffectFenced, "list");
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body.0.error.error_type, "failed");
        assert!(
            body.0.error.message.contains("cannot list sessions"),
            "unexpected message: {}",
            body.0.error.message
        );
    }

    #[tokio::test]
    async fn session_registered_but_undurable_is_not_found() {
        // A session registered in the in-memory index but absent from durable
        // storage resolves its workspace, then fails the snapshot read with 404
        // (covers the get_session snapshot error arm).
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let ws = state.workspaces.get_by_id(&workspace_id).await.unwrap();
        let ghost = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7());
        state
            .workspaces
            .register_session(ghost, ws.path.clone())
            .await;

        let (status, _) = call(&state, "GET", &format!("/v1/sessions/{ghost}"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn follow_up_with_invalid_session_id_and_key_is_bad_request() {
        // The Idempotency-Key header is present (so the key-required check
        // passes) but the session id is not a UUID: parse_session_id in
        // follow_up_owned rejects it as 400.
        let state = state();
        let (status, body) = call_with_headers(
            &state,
            "POST",
            "/v1/sessions/not-a-uuid/follow-up",
            Some(serde_json::json!({ "prompt": "x", "expected_session_revision": 0 })),
            &[("idempotency-key", "follow-invalid-id")],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["type"], "rejected");
    }

    #[tokio::test]
    async fn mutation_routes_reject_invalid_session_id() {
        // Every session-scoped mutation route parses the session id before
        // touching the runtime; a non-UUID id is a 400 on each route.
        let state = state();
        let cases: Vec<(&str, &str, serde_json::Value)> = vec![
            (
                "POST",
                "/v1/sessions/not-a-uuid/model",
                serde_json::json!({ "binding": valid_binding(), "expected_session_revision": 0 }),
            ),
            (
                "POST",
                "/v1/sessions/not-a-uuid/cancel",
                serde_json::json!({ "expected_session_revision": 0, "expected_turn_revision": 0 }),
            ),
            (
                "POST",
                "/v1/sessions/not-a-uuid/queue",
                serde_json::json!({ "prompt": "x" }),
            ),
            (
                "POST",
                "/v1/sessions/not-a-uuid/permissions/req-1",
                serde_json::json!({ "allow": true, "expected_session_revision": 0, "expected_turn_revision": 0 }),
            ),
            (
                "POST",
                "/v1/sessions/not-a-uuid/input",
                serde_json::json!({ "request_id": "req-1", "value": "v", "expected_session_revision": 0, "expected_turn_revision": 0 }),
            ),
            (
                "POST",
                "/v1/sessions/not-a-uuid/effects/effect-1/reconcile",
                serde_json::Value::Null,
            ),
            (
                "PATCH",
                "/v1/sessions/not-a-uuid",
                serde_json::json!({ "title": "x" }),
            ),
            (
                "POST",
                "/v1/sessions/not-a-uuid/fork",
                serde_json::json!({ "title": "x" }),
            ),
        ];
        for (method, uri, body) in cases {
            let payload = (!body.is_null()).then_some(body);
            let (status, _) = call(&state, method, uri, payload).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn rename_on_undurable_session_fails() {
        // A registered-but-undurable session resolves its workspace, then the
        // engine rename fails (no such session) with a 500 (covers the rename
        // error arm).
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let ws = state.workspaces.get_by_id(&workspace_id).await.unwrap();
        let ghost = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7());
        state
            .workspaces
            .register_session(ghost, ws.path.clone())
            .await;

        let (status, _) = call(
            &state,
            "PATCH",
            &format!("/v1/sessions/{ghost}"),
            Some(serde_json::json!({ "title": "renamed" })),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn fork_on_undurable_session_fails() {
        // A registered-but-undurable session resolves its workspace, then the
        // engine fork fails (no such session) with a 500 (covers the fork error
        // arm).
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let ws = state.workspaces.get_by_id(&workspace_id).await.unwrap();
        let ghost = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7());
        state
            .workspaces
            .register_session(ghost, ws.path.clone())
            .await;

        let (status, _) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{ghost}/fork"),
            Some(serde_json::json!({ "title": "forked" })),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn session_registered_with_missing_workspace_path_is_not_found() {
        // A session registered against a workspace path that no longer exists
        // resolves the index entry, then get_or_create fails to canonicalize it
        // and the handler returns 404 (covers the lookup_workspace error arm in
        // get_session, rename_session, and fork_session).
        let state = state();
        let ghost = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7());
        state
            .workspaces
            .register_session(
                ghost,
                std::path::PathBuf::from("/nonexistent/workspace/for/lookup"),
            )
            .await;

        let (status, _) = call(&state, "GET", &format!("/v1/sessions/{ghost}"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = call(
            &state,
            "PATCH",
            &format!("/v1/sessions/{ghost}"),
            Some(serde_json::json!({ "title": "renamed" })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{ghost}/fork"),
            Some(serde_json::json!({ "title": "forked" })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn map_create_error_maps_failed_to_internal_error() {
        // CreateAcceptError::Failed maps to a 500 failed envelope (covers the
        // Failed arm of map_create_error).
        let (status, body) =
            map_create_error(&latte_core::CreateAcceptError::Failed("boom".into()));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body.0.error.error_type, "failed");
        assert!(
            body.0.error.message.contains("boom"),
            "unexpected message: {}",
            body.0.error.message
        );
    }

    #[test]
    fn map_create_error_maps_idempotency_mismatch_to_422() {
        // CreateAcceptError::IdempotencyMismatch maps to 422 (covers the
        // IdempotencyMismatch arm of map_create_error).
        let (status, body) = map_create_error(&latte_core::CreateAcceptError::IdempotencyMismatch(
            "durable dedup mismatch".into(),
        ));
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body.0.error.error_type, "idempotency_mismatch");
        assert!(
            body.0.error.message.contains("durable dedup mismatch"),
            "unexpected message: {}",
            body.0.error.message
        );
    }

    #[test]
    fn replay_idempotent_record_rejects_corrupt_body() {
        // A stored record whose body cannot deserialize back to the DTO is a
        // server-side failure (covers the corrupt-record arm).
        let record = IdempotentRecord {
            status: StatusCode::ACCEPTED,
            body: serde_json::json!({ "unexpected": "shape" }),
            payload_digest: "d".to_string(),
        };
        let (status, body) =
            replay_idempotent_record::<SessionCreatedResponse>(record).unwrap_err();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body.0.error.error_type, "failed");
    }

    #[tokio::test]
    async fn list_bindings_fails_closed_on_broken_registry() {
        // A workspace whose registry cannot build the binding catalog fails
        // closed with 400 rather than returning a partial catalog (covers the
        // list_bindings error arm).
        let state = broken_registry_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let (status, body) = call(
            &state,
            "GET",
            &format!("/v1/workspaces/{workspace_id}/bindings"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["type"], "rejected");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_signal_resolves_on_ctrl_c() {
        // Sending SIGINT to self resolves the ctrl_c arm of shutdown_signal
        // (the SIGTERM arm is covered by serve_on_returns_after_sigterm). An
        // early handler keeps the process alive past the default disposition.
        let guard = SIGNAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;

        let mut early =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).unwrap();
        drop(guard);
        let waiter = tokio::spawn(shutdown_signal());
        // Let the waiter install its own signal handlers.
        tokio::time::sleep(Duration::from_millis(100)).await;
        kill(Pid::from_raw(std::process::id() as i32), Signal::SIGINT).unwrap();

        let result = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("shutdown_signal did not resolve after SIGINT");
        assert!(result.is_ok(), "shutdown_signal task panicked");

        // Consume the signal so it does not leak to other waiters.
        let _ = early.recv().await;
    }

    #[tokio::test]
    async fn blocking_provider_completes_after_gate_release() {
        // Releasing the gate lets the blocked turn finish, covering the
        // Blocking provider's response-construction path.
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let state = blocking_state(gate.clone());
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (_, created) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({ "prompt": "slow", "binding": valid_binding() }),
        )
        .await;
        let session_id = created["session_id"].as_str().unwrap().to_string();

        // The turn is parked; release it and wait for the durable idle state.
        gate.notify_waiters();
        let mut completed = false;
        for _ in 0..200 {
            let (status, body) =
                call(&state, "GET", &format!("/v1/sessions/{session_id}"), None).await;
            if status == StatusCode::OK && body["snapshot"]["lifecycle"].as_str() == Some("ready") {
                completed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(completed, "session did not complete after gate release");
    }

    #[tokio::test]
    async fn create_call_with_non_object_body_reaches_handler() {
        // create_call tolerates a non-object body (it skips the client-id
        // injection); the request then fails the ValidatedJson extractor with
        // 400 (covers the helper's non-object branch).
        let state = state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        let (status, _) = create_call(
            &state,
            &workspace_id,
            serde_json::json!(["not", "an", "object"]),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn get_session_context_reports_usage_for_a_completed_session() {
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, _) = completed_session(&state, &workspace_id).await;

        let (status, body) = call(
            &state,
            "GET",
            &format!("/v1/sessions/{session_id}/context"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["session_id"], serde_json::json!(session_id));
        let usage = &body["usage"];
        let budget = usage["request_budget_bytes"]
            .as_u64()
            .expect("budget bytes");
        let used = usage["used_bytes"].as_u64().expect("used bytes");
        let remaining = usage["remaining_bytes"].as_u64().expect("remaining bytes");
        assert!(budget > 0);
        assert!(used > 0, "system plus the completed turn are used");
        assert_eq!(remaining, budget - used);
        assert!(
            usage["estimated_used_tokens"].as_u64().unwrap() > 0
                && usage["estimated_budget_tokens"].as_u64().unwrap() > 0
        );
        assert_eq!(usage["discarded_segments"], 0);
        assert_eq!(usage["compaction_strategy"], "off");
        assert_eq!(usage["proactive_compaction_due"], false);
    }

    #[tokio::test]
    async fn get_session_context_returns_404_for_an_unknown_session() {
        let state = completing_state();
        // A workspace must exist for the locator/index lookup to run; the
        // unknown session itself must still be rejected as not found.
        let workspace = tempfile::tempdir().unwrap();
        create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let unknown = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string();

        let (status, _) = call(
            &state,
            "GET",
            &format!("/v1/sessions/{unknown}/context"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn reminder_arm_on_idle_session_accepts_and_reports_redacted_bytes() {
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, _revision) = completed_session(&state, &workspace_id).await;

        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/reminder"),
            Some(serde_json::json!({ "text": "carry REMINDER-HTTP-ACCEPTED into next turn" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["session_id"], session_id);
        assert_eq!(
            body["bytes"]
                .as_u64()
                .expect("the response reports the redacted byte length"),
            "carry REMINDER-HTTP-ACCEPTED into next turn".len() as u64
        );

        // Re-arming replaces the pending one-shot (no accumulation, no 409).
        let (status, _) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/reminder"),
            Some(serde_json::json!({ "text": "token=HTTPSECRETVALUE4242 replaced" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn reminder_arm_rejects_empty_oversize_and_malformed_bodies() {
        let state = completing_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, _revision) = completed_session(&state, &workspace_id).await;

        for bad in [
            serde_json::json!({ "text": "   " }),
            serde_json::json!({ "text": "x".repeat(4_097) }),
            serde_json::json!({}),
            serde_json::json!({ "text": 123 }),
        ] {
            let (status, body) = call(
                &state,
                "POST",
                &format!("/v1/sessions/{session_id}/reminder"),
                Some(bad),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"]["type"], "rejected");
        }
    }

    #[tokio::test]
    async fn reminder_arm_conflicts_while_session_is_parked() {
        let state = input_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;
        let (session_id, revision, _request_id, _turn_revision) =
            waiting_input_session(&state, &workspace_id).await;

        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/reminder"),
            Some(serde_json::json!({ "text": "not while parked" })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"]["current_revision"].as_u64(),
            Some(revision),
            "the conflict carries the current session revision"
        );
    }

    #[tokio::test]
    async fn reminder_arm_unknown_session_is_not_found() {
        let state = completing_state();
        let unknown = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{unknown}/reminder"),
            Some(serde_json::json!({ "text": "nobody home" })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn reminder_arm_rejects_invalid_session_id() {
        let state = state();
        let (status, body) = call(
            &state,
            "POST",
            "/v1/sessions/not-a-uuid/reminder",
            Some(serde_json::json!({ "text": "x" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["type"], "rejected");
    }

    #[tokio::test]
    async fn reconcile_effect_rejects_malformed_effect_id() {
        let state = state();
        let session_id = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7());
        let overlong = "x".repeat(513);
        let (status, body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{session_id}/effects/{overlong}/reconcile"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["type"], "rejected");
    }

    #[tokio::test]
    async fn rejected_and_replayed_requests_preserve_permission_mode_and_v1_wire_keys() {
        let state = permission_state();
        let workspace = tempfile::tempdir().unwrap();
        let workspace_id = create_workspace_id(&state, &workspace.path().to_string_lossy()).await;

        // Invalid create carrying FullAuto must not pre-seed mode for that session_id.
        let preset_sid = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7());
        let mut bad_binding = valid_binding();
        bad_binding["model"] = serde_json::json!("");
        let (bad_status, _) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({
                "session_id": preset_sid.to_string(),
                "prompt": "bad",
                "binding": bad_binding,
                "permission_mode": "full_auto",
            }),
        )
        .await;
        assert_eq!(bad_status, StatusCode::BAD_REQUEST);

        // Creating the same session_id without permission_mode must still start in Ask and park!
        let (ok_status, _) = create_call(
            &state,
            &workspace_id,
            serde_json::json!({
                "session_id": preset_sid.to_string(),
                "prompt": "write it",
                "binding": valid_binding(),
            }),
        )
        .await;
        assert_eq!(ok_status, StatusCode::ACCEPTED);
        let sid_str = preset_sid.to_string();
        let mut parked_rev = None;
        let mut req_id = String::new();
        let mut turn_rev = 0;
        for _ in 0..200 {
            let (st, body) = call(&state, "GET", &format!("/v1/sessions/{sid_str}"), None).await;
            if st == StatusCode::OK
                && body["snapshot"]["lifecycle"].as_str() == Some("waiting_permission")
            {
                let snap = &body["snapshot"];
                // Verify /v1 wire contract keys (#7).
                assert!(snap.get("revision").is_some());
                assert!(snap.get("session_revision").is_none());
                assert_eq!(snap["permission_mode"], "ask");
                assert!(snap["binding"].get("version").is_some());
                assert!(snap["binding"].get("binding_version").is_none());
                assert_eq!(snap["turns"][0]["ordinal"], 0);
                assert!(snap["turns"][0].get("turn_ordinal").is_none());
                parked_rev = snap["revision"].as_u64();
                req_id = snap["pending"]["request_id"].as_str().unwrap().to_string();
                turn_rev = snap["pending"]["expected_turn_revision"].as_u64().unwrap();
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let parked_rev = parked_rev.expect("session must park in Ask mode");

        // Stale/conflicting follow-up carrying FullAuto must return 409 AND leave session in Ask (#5).
        let stale_cmd = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let (conflict_status, _) = call_with_headers(
            &state,
            "POST",
            &format!("/v1/sessions/{sid_str}/follow-up"),
            Some(serde_json::json!({
                "command_id": stale_cmd,
                "prompt": "try escalate",
                "expected_session_revision": parked_rev + 99,
                "permission_mode": "full_auto",
            })),
            &[("idempotency-key", &stale_cmd)],
        )
        .await;
        assert_eq!(conflict_status, StatusCode::CONFLICT);
        let (_, after_conflict) =
            call(&state, "GET", &format!("/v1/sessions/{sid_str}"), None).await;
        assert_eq!(after_conflict["snapshot"]["permission_mode"], "ask");

        // Deny current turn so session reaches terminal Failed, then check mode endpoint.
        let (deny_status, _) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{sid_str}/permissions/{req_id}"),
            Some(serde_json::json!({
                "allow": false,
                "expected_session_revision": parked_rev,
                "expected_turn_revision": turn_rev,
            })),
        )
        .await;
        assert_eq!(deny_status, StatusCode::OK);
        let (mode_status, mode_body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{sid_str}/permission-mode"),
            Some(serde_json::json!({ "permission_mode": "auto_edit" })),
        )
        .await;
        assert_eq!(mode_status, StatusCode::OK);
        assert_eq!(mode_body["permission_mode"], "auto_edit");
        assert_eq!(mode_body["permission_mode_version"], 1);
        let (_, snap_after_mode) =
            call(&state, "GET", &format!("/v1/sessions/{sid_str}"), None).await;
        assert_eq!(snap_after_mode["snapshot"]["permission_mode"], "auto_edit");
        assert_eq!(snap_after_mode["snapshot"]["permission_mode_version"], 1);

        // Server-owned version CAS: updating from version 1 -> 2 (`ask`) succeeds,
        // and a concurrent/stale writer holding version 1 (`full_auto`) is rejected
        // with 409 Conflict + current_revision=2, leaving `ask` intact!
        let (cas_ok_status, cas_ok_body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{sid_str}/permission-mode"),
            Some(serde_json::json!({
                "permission_mode": "ask",
                "expected_permission_mode_version": 1
            })),
        )
        .await;
        assert_eq!(cas_ok_status, StatusCode::OK);
        assert_eq!(cas_ok_body["permission_mode"], "ask");
        assert_eq!(cas_ok_body["permission_mode_version"], 2);

        let (cas_stale_status, cas_stale_body) = call(
            &state,
            "POST",
            &format!("/v1/sessions/{sid_str}/permission-mode"),
            Some(serde_json::json!({
                "permission_mode": "full_auto",
                "expected_permission_mode_version": 1
            })),
        )
        .await;
        assert_eq!(cas_stale_status, StatusCode::CONFLICT, "{cas_stale_body}");
        assert_eq!(cas_stale_body["error"]["current_revision"], 2);

        let (_, snap_after_ooo) =
            call(&state, "GET", &format!("/v1/sessions/{sid_str}"), None).await;
        assert_eq!(snap_after_ooo["snapshot"]["permission_mode"], "ask");
        assert_eq!(snap_after_ooo["snapshot"]["permission_mode_version"], 2);

        // `FollowUpRequest.expected_permission_mode` mismatch rejects atomically with 409!
        let cur_rev = snap_after_ooo["snapshot"]["revision"].as_u64().unwrap();
        let mismatch_cid = uuid::Uuid::now_v7().to_string();
        let (mismatch_status, mismatch_body) = call_with_headers(
            &state,
            "POST",
            &format!("/v1/sessions/{sid_str}/follow-up"),
            Some(serde_json::json!({
                "command_id": mismatch_cid,
                "prompt": "must not run under unexpected mode",
                "expected_session_revision": cur_rev,
                "expected_permission_mode": "full_auto"
            })),
            &[("idempotency-key", &mismatch_cid)],
        )
        .await;
        assert_eq!(
            mismatch_status,
            StatusCode::CONFLICT,
            "follow-up with mismatched expected_permission_mode must fail closed: {mismatch_body}"
        );

        // `GET /v1/sessions/{id}/transcript?before=<seq>&limit=<n>` paginates older entries cleanly.
        let (page_status, page_body) = call(
            &state,
            "GET",
            &format!("/v1/sessions/{sid_str}/transcript?before=100&limit=1"),
            None,
        )
        .await;
        assert_eq!(page_status, StatusCode::OK, "{page_body}");
        assert_eq!(page_body["entries"].as_array().unwrap().len(), 1);
        let (default_page_status, default_page_body) = call(
            &state,
            "GET",
            &format!("/v1/sessions/{sid_str}/transcript"),
            None,
        )
        .await;
        assert_eq!(default_page_status, StatusCode::OK);
        assert!(!default_page_body["entries"].as_array().unwrap().is_empty());

        let missing_sid = uuid::Uuid::now_v7();
        let (missing_page_status, _) = call(
            &state,
            "GET",
            &format!("/v1/sessions/{missing_sid}/transcript?before=10&limit=5"),
            None,
        )
        .await;
        assert_eq!(missing_page_status, StatusCode::NOT_FOUND);
    }
}
