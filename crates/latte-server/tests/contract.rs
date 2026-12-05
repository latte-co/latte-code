//! v1 HTTP+SSE API contract tests (corresponding to `docs/design/versioned-rpc-contract.md`).
//!
//! These tests codify the formal contract from the design specification as executable assertions:
//! - Response JSON field sets per endpoint (schema snapshots) to guard against accidental breaking changes;
//! - Exhaustiveness of the error type enum (one-to-one mapping between the six `type` values and HTTP status codes);
//! - Exhaustiveness of SSE event types;
//! - Pagination contract (opaque cursors, `limit=0` empty page, `next_cursor` termination semantics).
//!
//! Unlike the inline unit tests in `http.rs`, this suite exercises only the public API (`latte_server::http::router`
//! + public DTOs) to mirror real client behavior; inline tests cover internal branches and edge cases.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use latte_core::SessionProviderBinding;
use latte_headless::provider::{
    Provider, ProviderContext, ProviderError, ProviderFuture, ProviderRequest, ProviderResponse,
    ProviderUsage,
};
use latte_headless::registry::{ProviderModelBinding, ResolvedProvider};
use latte_server::http::router;
use latte_server::{ServerState, WorkspaceRuntimeBuilder, new_state};
use serde_json::Value;
use tower::util::ServiceExt;

struct FakeProvider {
    responses: Mutex<VecDeque<ProviderResponse>>,
}

impl FakeProvider {
    fn scripted(values: impl IntoIterator<Item = ProviderResponse>) -> Self {
        Self {
            responses: Mutex::new(values.into_iter().collect()),
        }
    }
}

impl Provider for FakeProvider {
    fn complete(&self, _: ProviderRequest, _: ProviderContext) -> ProviderFuture<'_> {
        let result = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| ProviderError::Malformed("fake provider exhausted".into()));
        Box::pin(async move { result })
    }
}

const TOKEN: &str = "contract-token";

/// Construct a valid binding that passes `validate()`.
fn valid_binding() -> SessionProviderBinding {
    SessionProviderBinding {
        binding_version: 1,
        provider_name: "contract".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:CONTRACT_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    }
}

/// Server state whose provider factory completes every turn in one step, so a
/// created session reaches a durable idle state.
fn completing_state() -> Arc<ServerState> {
    let factory: latte_headless::session::SessionProviderFactory =
        Arc::new(|binding: &SessionProviderBinding| {
            let provider = FakeProvider::scripted([ProviderResponse {
                message: Some("done".into()),
                tool_calls: Vec::new(),
                input_request: None,
                usage: ProviderUsage::default(),
                finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                provider_state: None,
            }]);
            Ok(ResolvedProvider {
                provider: Arc::new(provider),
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
    let builder: WorkspaceRuntimeBuilder = Arc::new(move |root: &std::path::Path| {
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
        let registry = Arc::new(
            latte_headless::registry::ProviderRegistry::parse_jsonc(
                r#"{version:1,default_model:'p/m',providers:{p:{type:'openai-chat',models:['m'],base_url:'https://api.example/v1',api_key:{source:'env',name:'KEY'}}}}"#,
            )
            .map_err(|e| e.to_string())?,
        );
        Ok(latte_server::BuiltWorkspace {
            engine,
            runtime,
            registry,
        })
    });
    new_state(TOKEN.to_string(), builder, Arc::new(|_| None))
}

/// Server state whose workspace builder always fails, so workspace creation
/// surfaces the `failed` (500) error path.
fn failing_builder_state() -> Arc<ServerState> {
    let builder: WorkspaceRuntimeBuilder =
        Arc::new(|_| Err("contract: simulated builder failure".to_string()));
    new_state(TOKEN.to_string(), builder, Arc::new(|_| None))
}

async fn call(
    state: &Arc<ServerState>,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    call_with_headers(state, method, uri, body, &[]).await
}

async fn call_with_headers(
    state: &Arc<ServerState>,
    method: Method,
    uri: &str,
    body: Option<Value>,
    extra_headers: &[(&str, &str)],
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .uri(uri)
        .method(method)
        .header("authorization", format!("Bearer {TOKEN}"));
    for (name, value) in extra_headers {
        builder = builder.header(*name, *value);
    }
    let body = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = router(state.clone())
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

/// Creates a workspace backed by a caller-owned temp directory (the caller
/// must keep the `TempDir` alive for the test's duration).
async fn create_workspace(state: &Arc<ServerState>, path: &str) -> String {
    let (status, body) = call(
        state,
        Method::POST,
        "/v1/workspaces",
        Some(serde_json::json!({ "path": path })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create workspace: {body:?}");
    body["workspace_id"].as_str().unwrap().to_string()
}

/// Creates a session and waits until it is durably idle.
async fn completed_session(state: &Arc<ServerState>, workspace_id: &str) -> (String, u64) {
    let command_id = uuid::Uuid::now_v7().to_string();
    let session_id = uuid::Uuid::now_v7().to_string();
    let (status, body) = call_with_headers(
        state,
        Method::POST,
        &format!("/v1/workspaces/{workspace_id}/sessions"),
        Some(serde_json::json!({
            "session_id": session_id,
            "command_id": command_id,
            "prompt": "hello",
            "binding": valid_binding(),
        })),
        &[("idempotency-key", &command_id)],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "create session: {body:?}");
    let session_id = body["session_id"].as_str().unwrap().to_string();
    for _ in 0..200 {
        let (status, body) = call(
            state,
            Method::GET,
            &format!("/v1/sessions/{session_id}"),
            None,
        )
        .await;
        if status == StatusCode::OK && body["snapshot"]["lifecycle"].as_str() == Some("ready") {
            return (session_id, body["snapshot"]["revision"].as_u64().unwrap());
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("session did not reach a durable idle state");
}

/// Assert that a JSON object's key set matches `expected` exactly (schema snapshot).
fn assert_keys(value: &Value, expected: &[&str]) {
    let object = value.as_object().expect("expected JSON object");
    let mut actual: Vec<&str> = object.keys().map(String::as_str).collect();
    actual.sort_unstable();
    let mut expected = expected.to_vec();
    expected.sort_unstable();
    assert_eq!(actual, expected, "unexpected JSON shape: {value}");
}

// ---------------------------------------------------------------------------
// Response schema snapshots (design doc §3.3)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn response_schema_snapshots() {
    let state = completing_state();
    let workspace = tempfile::tempdir().unwrap();
    let workspace_id = create_workspace(&state, &workspace.path().to_string_lossy()).await;

    // WorkspaceResponse
    let workspace_two = tempfile::tempdir().unwrap();
    let (status, body) = call(
        &state,
        Method::POST,
        "/v1/workspaces",
        Some(serde_json::json!({ "path": workspace_two.path().to_string_lossy() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_keys(&body, &["workspace_id", "path"]);

    // SessionCreatedResponse
    let command_id = uuid::Uuid::now_v7().to_string();
    let (status, body) = call_with_headers(
        &state,
        Method::POST,
        &format!("/v1/workspaces/{workspace_id}/sessions"),
        Some(serde_json::json!({
            "session_id": uuid::Uuid::now_v7().to_string(),
            "command_id": command_id,
            "prompt": "hello",
            "binding": valid_binding(),
        })),
        &[("idempotency-key", &command_id)],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_keys(&body, &["session_id", "accepted_revision"]);
    let session_id = body["session_id"].as_str().unwrap().to_string();

    // Wait until the session reaches a durable ready state to avoid assertion races.
    for _ in 0..200 {
        let (status, body) = call(
            &state,
            Method::GET,
            &format!("/v1/sessions/{session_id}"),
            None,
        )
        .await;
        if status == StatusCode::OK && body["snapshot"]["lifecycle"].as_str() == Some("ready") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // SessionResponse (GET /v1/sessions/{id})
    let (status, body) = call(
        &state,
        Method::GET,
        &format!("/v1/sessions/{session_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_keys(&body, &["snapshot"]);
    assert_keys(
        &body["snapshot"],
        &[
            "session_id",
            "revision",
            "sequence",
            "lifecycle",
            "permission_mode",
            "permission_mode_version",
            "binding",
            "latest_turn_id",
            "active_turn_id",
            "turns",
            "transcript",
        ],
    );

    // FollowUpResponse
    let command_id = uuid::Uuid::now_v7().to_string();
    let (status, body) = call_with_headers(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/follow-up"),
        Some(serde_json::json!({
            "command_id": command_id,
            "prompt": "again",
            "expected_session_revision": body["snapshot"]["revision"].as_u64().unwrap_or(1),
        })),
        &[("idempotency-key", &command_id)],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "follow-up: {body:?}");
    assert_keys(&body, &["accepted_revision", "workspace_id"]);
    assert_eq!(body["workspace_id"].as_str(), Some(workspace_id.as_str()));

    // SessionListResponse (shared envelope across list / search / exact-title)
    for uri in [
        format!("/v1/workspaces/{workspace_id}/sessions"),
        format!("/v1/workspaces/{workspace_id}/sessions/search?q=hello"),
        format!("/v1/workspaces/{workspace_id}/sessions/exact-title?q=hello"),
    ] {
        let (status, body) = call(&state, Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::OK, "list uri {uri}");
        assert_keys(&body, &["sessions", "next_cursor"]);
    }

    // BindingsResponse
    let (status, body) = call(
        &state,
        Method::GET,
        &format!("/v1/workspaces/{workspace_id}/bindings"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_keys(&body, &["bindings"]);

    // QueueResponse: queueing on an idle session returns 409 (the mailbox accepts queued items
    // only while a turn is active); both envelopes are covered by the contract.
    let (status, body) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/queue"),
        Some(serde_json::json!({ "prompt": "queued" })),
    )
    .await;
    assert!(
        status == StatusCode::ACCEPTED || status == StatusCode::CONFLICT,
        "queue unexpected status {status}: {body:?}"
    );
    if status == StatusCode::ACCEPTED {
        assert_keys(&body, &["queue_id", "position"]);
    } else {
        assert_keys(&body["error"], &["type", "message"]);
    }
    let (qstatus_code, qstatus_body) = call(
        &state,
        Method::GET,
        &format!("/v1/sessions/{session_id}/queue/nonexistent-q"),
        None,
    )
    .await;
    assert_eq!(qstatus_code, StatusCode::OK);
    assert_keys(&qstatus_body, &["queue_id", "status"]);
}

// ---------------------------------------------------------------------------
// Error enum completeness (design doc §4.1)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn error_enum_completeness() {
    let state = completing_state();
    let workspace = tempfile::tempdir().unwrap();
    let workspace_id = create_workspace(&state, &workspace.path().to_string_lossy()).await;
    let (session_id, revision) = completed_session(&state, &workspace_id).await;

    // unauthorized (401): missing token -> typed error envelope.
    let response = router(state.clone())
        .oneshot(
            Request::builder()
                .uri("/v1/workspaces")
                .method(Method::POST)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"path":"/tmp"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"]["type"], "unauthorized");
    assert!(
        body["error"]["message"].is_string(),
        "401 body must carry a typed error envelope: {body}"
    );

    // rejected (400): malformed JSON -> typed error envelope.
    let response = router(state.clone())
        .oneshot(
            Request::builder()
                .uri(format!("/v1/workspaces/{workspace_id}/sessions"))
                .method(Method::POST)
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from("{ not json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["type"].as_str(), Some("rejected"));
    assert_keys(&body["error"], &["type", "message"]);

    // not_found (404): nonexistent session.
    let (status, body) = call(
        &state,
        Method::GET,
        &format!("/v1/sessions/{}", uuid::Uuid::now_v7()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["type"].as_str(), Some("not_found"));

    // conflict (409): stale revision fence.
    let (status, body) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/cancel"),
        Some(serde_json::json!({
            "expected_session_revision": revision + 100,
            "expected_turn_revision": 0,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "conflict: {body:?}");
    assert_eq!(body["error"]["type"].as_str(), Some("conflict"));
    assert!(
        body["error"]["current_revision"].is_u64(),
        "conflict must carry current_revision: {body:?}"
    );

    // idempotency_mismatch (422): same Idempotency-Key reused with a different payload.
    let key = uuid::Uuid::now_v7().to_string();
    let session_a = uuid::Uuid::now_v7().to_string();
    let _ = call_with_headers(
        &state,
        Method::POST,
        &format!("/v1/workspaces/{workspace_id}/sessions"),
        Some(serde_json::json!({
            "session_id": session_a,
            "command_id": key,
            "prompt": "first",
            "binding": valid_binding(),
        })),
        &[("idempotency-key", &key)],
    )
    .await;
    let (status, body) = call_with_headers(
        &state,
        Method::POST,
        &format!("/v1/workspaces/{workspace_id}/sessions"),
        Some(serde_json::json!({
            "session_id": uuid::Uuid::now_v7().to_string(),
            "command_id": key,
            "prompt": "different payload",
            "binding": valid_binding(),
        })),
        &[("idempotency-key", &key)],
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "422: {body:?}");
    assert_eq!(body["error"]["type"].as_str(), Some("idempotency_mismatch"));

    // failed (500): workspace builder failure.
    let failing = failing_builder_state();
    let failing_workspace = tempfile::tempdir().unwrap();
    let (status, body) = call(
        &failing,
        Method::POST,
        "/v1/workspaces",
        Some(serde_json::json!({ "path": failing_workspace.path().to_string_lossy() })),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "500: {body:?}");
    assert_eq!(body["error"]["type"].as_str(), Some("failed"));

    // Error envelope shape stays invariant: only type/message, plus current_revision on conflict.
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/v1/sessions/{}", uuid::Uuid::now_v7()),
        None,
    )
    .await;
    assert_keys(&body["error"], &["type", "message"]);
}

// ---------------------------------------------------------------------------
// SSE event type completeness (design doc §5.2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sse_event_type_completeness() {
    // ServerEvent serde tags must remain pinned to the contract event names.
    let changed = serde_json::to_value(latte_server::http::ServerEvent::SessionChanged {
        session_id: "s".into(),
        session_revision: 1,
    })
    .unwrap();
    assert_eq!(changed["type"].as_str(), Some("session_changed"));
    assert_eq!(changed["session_id"].as_str(), Some("s"));
    assert_eq!(changed["revision"].as_u64(), Some(1));

    let progress = serde_json::to_value(latte_server::http::ServerEvent::Progress {
        session_id: "s".into(),
        turn_id: "r".into(),
        progress: serde_json::json!({"delta": "x"}),
    })
    .unwrap();
    assert_eq!(progress["type"].as_str(), Some("progress"));

    let queue_status = serde_json::to_value(latte_server::http::ServerEvent::QueueStatus {
        session_id: "s".into(),
        queue_id: "q1".into(),
        status: latte_core::QueuedFollowUpStatus::Rejected {
            expected_permission_mode: latte_core::PermissionMode::Ask,
            actual_permission_mode: latte_core::PermissionMode::FullAuto,
        },
    })
    .unwrap();
    assert_eq!(queue_status["type"].as_str(), Some("queue_status"));
    assert_eq!(queue_status["queue_id"].as_str(), Some("q1"));
    assert_eq!(queue_status["status"]["status"].as_str(), Some("rejected"));

    let resync = serde_json::to_value(latte_server::http::ServerEvent::ResyncRequired).unwrap();
    assert_eq!(resync["type"].as_str(), Some("resync_required"));

    // End-to-end: after creating a session, the event stream must emit an event: session_changed frame.
    let state = completing_state();
    let workspace = tempfile::tempdir().unwrap();
    let workspace_id = create_workspace(&state, &workspace.path().to_string_lossy()).await;

    let response = router(state.clone())
        .oneshot(
            Request::builder()
                .uri(format!("/v1/workspaces/{workspace_id}/events"))
                .method(Method::GET)
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("accept", "text/event-stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        content_type.starts_with("text/event-stream"),
        "unexpected content-type {content_type}"
    );

    // Trigger session creation to emit session_changed, then drain the subscribed stream.
    let state_for_task = state.clone();
    let workspace_for_task = workspace_id.clone();
    let _ = completed_session(&state_for_task, &workspace_for_task).await;

    let mut stream = response.into_body().into_data_stream();
    use futures::StreamExt;
    let mut saw_session_changed = false;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.unwrap();
        let text = String::from_utf8_lossy(&chunk);
        if text.contains("event: session_changed") {
            saw_session_changed = true;
            break;
        }
    }
    assert!(
        saw_session_changed,
        "SSE stream never emitted session_changed"
    );
}

// ---------------------------------------------------------------------------
// Pagination contract (design doc §6.2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pagination_contract() {
    let state = completing_state();
    let workspace = tempfile::tempdir().unwrap();
    let workspace_id = create_workspace(&state, &workspace.path().to_string_lossy()).await;

    // Create 3 sessions.
    let mut created = Vec::new();
    for _ in 0..3 {
        let (session_id, _) = completed_session(&state, &workspace_id).await;
        created.push(session_id);
    }

    // limit=0 -> empty page (not an error).
    let (status, body) = call(
        &state,
        Method::GET,
        &format!("/v1/workspaces/{workspace_id}/sessions?limit=0"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["sessions"].as_array().unwrap().is_empty());
    assert!(body["next_cursor"].is_null());

    // limit=2 -> first page has 2 items + cursor; cursor is opaque (does not leak session_id).
    let (status, page1) = call(
        &state,
        Method::GET,
        &format!("/v1/workspaces/{workspace_id}/sessions?limit=2"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page1["sessions"].as_array().unwrap().len(), 2);
    let cursor = page1["next_cursor"].as_str().expect("cursor present");
    for id in &created {
        assert!(!cursor.contains(id), "cursor must be opaque");
    }

    // Second page has 1 item, with next_cursor == null signaling termination.
    let (status, page2) = call(
        &state,
        Method::GET,
        &format!("/v1/workspaces/{workspace_id}/sessions?limit=2&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page2["sessions"].as_array().unwrap().len(), 1);
    assert!(page2["next_cursor"].is_null());

    // Malformed cursor -> 400 rejected.
    let (status, body) = call(
        &state,
        Method::GET,
        &format!("/v1/workspaces/{workspace_id}/sessions?cursor=garbage"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"].as_str(), Some("rejected"));

    // limit > 200 is clamped to 200 without failing.
    let (status, _) = call(
        &state,
        Method::GET,
        &format!("/v1/workspaces/{workspace_id}/sessions?limit=10000"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

// ---------------------------------------------------------------------------
// Typed binding persistence compatibility (design doc §3.2 / §9)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn typed_binding_round_trips_through_persistence() {
    let state = completing_state();
    let workspace = tempfile::tempdir().unwrap();
    let workspace_id = create_workspace(&state, &workspace.path().to_string_lossy()).await;
    let binding = valid_binding();
    let command_id = uuid::Uuid::now_v7().to_string();
    let session_id = uuid::Uuid::now_v7().to_string();
    let (status, body) = call_with_headers(
        &state,
        Method::POST,
        &format!("/v1/workspaces/{workspace_id}/sessions"),
        Some(serde_json::json!({
            "session_id": session_id,
            "command_id": command_id,
            "prompt": "hello",
            "binding": binding,
        })),
        &[("idempotency-key", &command_id)],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "create: {body:?}");
    let session_id = body["session_id"].as_str().unwrap().to_string();

    // The snapshot binding must round-trip identically through durable JSON persistence.
    for _ in 0..200 {
        let (status, body) = call(
            &state,
            Method::GET,
            &format!("/v1/sessions/{session_id}"),
            None,
        )
        .await;
        if status == StatusCode::OK && body["snapshot"]["lifecycle"].as_str() == Some("ready") {
            let persisted: SessionProviderBinding =
                serde_json::from_value(body["snapshot"]["binding"].clone()).unwrap();
            assert_eq!(persisted, binding, "binding round-trip mismatch");
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("session never became ready");
}

#[tokio::test]
async fn invalid_binding_is_rejected_with_typed_error_envelope() {
    let state = completing_state();
    let workspace = tempfile::tempdir().unwrap();
    let workspace_id = create_workspace(&state, &workspace.path().to_string_lossy()).await;
    let command_id = uuid::Uuid::now_v7().to_string();
    let (status, body) = call_with_headers(
        &state,
        Method::POST,
        &format!("/v1/workspaces/{workspace_id}/sessions"),
        Some(serde_json::json!({
            "session_id": uuid::Uuid::now_v7().to_string(),
            "command_id": command_id,
            "prompt": "hello",
            "binding": {"version": 1},
        })),
        &[("idempotency-key", &command_id)],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"].as_str(), Some("rejected"));
    assert_keys(&body["error"], &["type", "message"]);
}

#[tokio::test]
async fn queue_follow_up_client_queue_id_deduplicates_and_rejects_mismatch() {
    let factory: latte_headless::session::SessionProviderFactory =
        Arc::new(|binding: &SessionProviderBinding| {
            let provider = FakeProvider::scripted([
                ProviderResponse {
                    message: None,
                    tool_calls: Vec::new(),
                    input_request: Some(latte_headless::provider::InputRequest {
                        id: "req-q-1".into(),
                        prompt: "need input".into(),
                        secret: false,
                    }),
                    usage: ProviderUsage::default(),
                    finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                    provider_state: None,
                },
                ProviderResponse {
                    message: Some("turn 1 resumed".into()),
                    tool_calls: Vec::new(),
                    input_request: None,
                    usage: ProviderUsage::default(),
                    finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                    provider_state: None,
                },
                ProviderResponse {
                    message: Some("queued turn 2 done".into()),
                    tool_calls: Vec::new(),
                    input_request: None,
                    usage: ProviderUsage::default(),
                    finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                    provider_state: None,
                },
                ProviderResponse {
                    message: None,
                    tool_calls: Vec::new(),
                    input_request: Some(latte_headless::provider::InputRequest {
                        id: "req-q-3".into(),
                        prompt: "park turn 3".into(),
                        secret: false,
                    }),
                    usage: ProviderUsage::default(),
                    finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                    provider_state: None,
                },
                ProviderResponse {
                    message: Some("turn 3 resumed without resurrected item".into()),
                    tool_calls: Vec::new(),
                    input_request: None,
                    usage: ProviderUsage::default(),
                    finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                    provider_state: None,
                },
            ]);
            Ok(ResolvedProvider {
                provider: Arc::new(provider),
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
    let shared_provider = factory(&valid_binding()).unwrap().provider;
    let stateful_factory: latte_headless::session::SessionProviderFactory =
        Arc::new(move |binding: &SessionProviderBinding| {
            Ok(ResolvedProvider {
                provider: Arc::clone(&shared_provider),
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
    let builder: WorkspaceRuntimeBuilder = Arc::new(move |root: &std::path::Path| {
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
            stateful_factory.clone(),
        );
        let registry = Arc::new(
            latte_headless::registry::ProviderRegistry::parse_jsonc(
                r#"{version:1,default_model:'p/m',providers:{p:{type:'openai-chat',models:['m'],base_url:'https://api.example/v1',api_key:{source:'env',name:'KEY'}}}}"#,
            )
            .map_err(|e| e.to_string())?,
        );
        Ok(latte_server::BuiltWorkspace {
            engine,
            runtime,
            registry,
        })
    });
    let state = new_state(TOKEN.to_string(), builder, Arc::new(|_| None));
    let workspace = tempfile::tempdir().unwrap();
    let workspace_id = create_workspace(&state, &workspace.path().to_string_lossy()).await;
    let command_id = uuid::Uuid::now_v7().to_string();
    let session_id = uuid::Uuid::now_v7().to_string();
    let (status, _) = call_with_headers(
        &state,
        Method::POST,
        &format!("/v1/workspaces/{workspace_id}/sessions"),
        Some(serde_json::json!({
            "session_id": session_id,
            "command_id": command_id,
            "prompt": "start parked turn",
            "binding": valid_binding(),
        })),
        &[("idempotency-key", &command_id)],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let mut srev = 0_u64;
    let mut trev = 0_u64;
    for _ in 0..200 {
        let (st, b) = call(
            &state,
            Method::GET,
            &format!("/v1/sessions/{session_id}"),
            None,
        )
        .await;
        if st == StatusCode::OK && b["snapshot"]["lifecycle"].as_str() == Some("waiting_input") {
            srev = b["snapshot"]["revision"].as_u64().unwrap();
            trev = b["snapshot"]["pending"]["expected_turn_revision"]
                .as_u64()
                .unwrap();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(srev > 0);

    // Invalid queue_id -> 400.
    let (bad_st, bad_body) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/queue"),
        Some(serde_json::json!({
            "queue_id": "bad/queue/id",
            "prompt": "queued once",
        })),
    )
    .await;
    assert_eq!(bad_st, StatusCode::BAD_REQUEST);
    assert_eq!(bad_body["error"]["type"].as_str(), Some("rejected"));

    // Enqueue an item under `ask`, then switch to `full_auto` before drain so it settles as `rejected`.
    let (rej_enq_st, _) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/queue"),
        Some(serde_json::json!({
            "queue_id": "client-q-rejected",
            "prompt": "must stay rejected",
            "expected_permission_mode": "ask",
        })),
    )
    .await;
    assert_eq!(rej_enq_st, StatusCode::ACCEPTED);
    let (pm_st, _) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/permission-mode"),
        Some(serde_json::json!({
            "permission_mode": "full_auto",
            "expected_permission_mode_version": 0,
        })),
    )
    .await;
    assert_eq!(pm_st, StatusCode::OK);

    // First enqueue + duplicate retry under `full_auto` -> both 202 with identical queue_id & position 2.
    for _ in 0..2 {
        let (q_st, q_body) = call(
            &state,
            Method::POST,
            &format!("/v1/sessions/{session_id}/queue"),
            Some(serde_json::json!({
                "queue_id": "client-q-idempotent",
                "prompt": "queued once",
                "expected_permission_mode": "full_auto",
            })),
        )
        .await;
        assert_eq!(q_st, StatusCode::ACCEPTED);
        assert_keys(&q_body, &["queue_id", "position"]);
        assert_eq!(q_body["queue_id"].as_str(), Some("client-q-idempotent"));
        assert_eq!(q_body["position"].as_u64(), Some(2));
    }

    // Reusing the same queue_id with a different prompt -> 422 idempotency_mismatch.
    let (mis_st, mis_body) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/queue"),
        Some(serde_json::json!({
            "queue_id": "client-q-idempotent",
            "prompt": "different prompt",
            "expected_permission_mode": "full_auto",
        })),
    )
    .await;
    assert_eq!(mis_st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        mis_body["error"]["type"].as_str(),
        Some("idempotency_mismatch")
    );

    // Provide input so turn 1 finishes: `client-q-rejected` settles as `rejected`,
    // and the single deduplicated `client-q-idempotent` dispatches as turn 2.
    let (in_st, _) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/input"),
        Some(serde_json::json!({
            "expected_session_revision": srev,
            "expected_turn_revision": trev,
            "request_id": "req-q-1",
            "value": "ok",
        })),
    )
    .await;
    assert_eq!(in_st, StatusCode::OK);
    let mut ready_rev = 0_u64;
    for _ in 0..200 {
        let (st, b) = call(
            &state,
            Method::GET,
            &format!("/v1/sessions/{session_id}"),
            None,
        )
        .await;
        if st == StatusCode::OK && b["snapshot"]["lifecycle"].as_str() == Some("ready") {
            assert_eq!(b["snapshot"]["turns"].as_array().unwrap().len(), 2);
            ready_rev = b["snapshot"]["revision"].as_u64().unwrap();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(ready_rev > 0);

    // Late retry of the already-dispatched queue_id replays 202 with position 0.
    let (late_st, late_body) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/queue"),
        Some(serde_json::json!({
            "queue_id": "client-q-idempotent",
            "prompt": "queued once",
            "expected_permission_mode": "full_auto",
        })),
    )
    .await;
    assert_eq!(late_st, StatusCode::ACCEPTED);
    assert_eq!(late_body["position"].as_u64(), Some(0));

    // Switch permission mode back to `ask` and start parked turn 3 so the session is queueable again.
    let (pm_back_st, _) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/permission-mode"),
        Some(serde_json::json!({
            "permission_mode": "ask",
            "expected_permission_mode_version": 1,
        })),
    )
    .await;
    assert_eq!(pm_back_st, StatusCode::OK);
    let follow_cid = uuid::Uuid::now_v7().to_string();
    let (fu_st, _) = call_with_headers(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/follow-up"),
        Some(serde_json::json!({
            "command_id": follow_cid,
            "prompt": "turn 3 parked under ask",
            "expected_session_revision": ready_rev,
            "expected_permission_mode": "ask",
        })),
        &[("idempotency-key", &follow_cid)],
    )
    .await;
    assert_eq!(fu_st, StatusCode::ACCEPTED);
    let mut srev3 = 0_u64;
    let mut trev3 = 0_u64;
    for _ in 0..200 {
        let (st, b) = call(
            &state,
            Method::GET,
            &format!("/v1/sessions/{session_id}"),
            None,
        )
        .await;
        if st == StatusCode::OK && b["snapshot"]["lifecycle"].as_str() == Some("waiting_input") {
            srev3 = b["snapshot"]["revision"].as_u64().unwrap();
            trev3 = b["snapshot"]["pending"]["expected_turn_revision"]
                .as_u64()
                .unwrap();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(srev3 > 0);

    // Retransmitting the already-rejected `client-q-rejected` with its original payload while
    // the session is queueable under `ask` again MUST return 409 conflict, preserve `rejected`,
    // and NOT enqueue an extra turn!
    let (rej_replay_st, rej_replay_body) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/queue"),
        Some(serde_json::json!({
            "queue_id": "client-q-rejected",
            "prompt": "must stay rejected",
            "expected_permission_mode": "ask",
        })),
    )
    .await;
    assert_eq!(rej_replay_st, StatusCode::CONFLICT);
    assert_eq!(rej_replay_body["error"]["type"].as_str(), Some("conflict"));
    let (rej_get_st, rej_get_body) = call(
        &state,
        Method::GET,
        &format!("/v1/sessions/{session_id}/queue/client-q-rejected"),
        None,
    )
    .await;
    assert_eq!(rej_get_st, StatusCode::OK);
    assert_eq!(rej_get_body["status"].as_str(), Some("rejected"));

    let (in3_st, _) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/input"),
        Some(serde_json::json!({
            "expected_session_revision": srev3,
            "expected_turn_revision": trev3,
            "request_id": "req-q-3",
            "value": "done",
        })),
    )
    .await;
    assert_eq!(in3_st, StatusCode::OK);
    for _ in 0..200 {
        let (st, b) = call(
            &state,
            Method::GET,
            &format!("/v1/sessions/{session_id}"),
            None,
        )
        .await;
        if st == StatusCode::OK && b["snapshot"]["lifecycle"].as_str() == Some("ready") {
            assert_eq!(
                b["snapshot"]["turns"].as_array().unwrap().len(),
                3,
                "retransmitted rejected queue_id must not create a 4th turn"
            );
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn acknowledged_cancel_overrides_late_provider_success_and_discards_queue() {
    struct SucceedOnCancelProvider {
        calls: std::sync::atomic::AtomicUsize,
        started: Arc<tokio::sync::Notify>,
    }

    impl Provider for SucceedOnCancelProvider {
        fn complete(&self, _: ProviderRequest, context: ProviderContext) -> ProviderFuture<'_> {
            let idx = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let started = Arc::clone(&self.started);
            Box::pin(async move {
                assert_eq!(idx, 0, "discarded queued item must not invoke provider");
                started.notify_one();
                context.cancellation.cancelled().await;
                Ok(ProviderResponse {
                    message: Some("late provider completion".into()),
                    tool_calls: Vec::new(),
                    input_request: None,
                    usage: ProviderUsage::default(),
                    finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                    provider_state: None,
                })
            })
        }
    }

    let started = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(SucceedOnCancelProvider {
        calls: std::sync::atomic::AtomicUsize::new(0),
        started: Arc::clone(&started),
    });
    let provider_for_factory = Arc::clone(&provider);
    let factory: latte_headless::session::SessionProviderFactory =
        Arc::new(move |binding: &SessionProviderBinding| {
            Ok(ResolvedProvider {
                provider: Arc::clone(&provider_for_factory) as Arc<dyn Provider>,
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
    let builder: WorkspaceRuntimeBuilder = Arc::new(move |root: &std::path::Path| {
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
        let registry = Arc::new(
            latte_headless::registry::ProviderRegistry::parse_jsonc(
                r#"{version:1,default_model:'p/m',providers:{p:{type:'openai-chat',models:['m'],base_url:'https://api.example/v1',api_key:{source:'env',name:'KEY'}}}}"#,
            )
            .map_err(|e| e.to_string())?,
        );
        Ok(latte_server::BuiltWorkspace {
            engine,
            runtime,
            registry,
        })
    });
    let state = new_state(TOKEN.to_string(), builder, Arc::new(|_| None));
    let workspace = tempfile::tempdir().unwrap();
    let workspace_id = create_workspace(&state, &workspace.path().to_string_lossy()).await;

    let sse_resp = router(state.clone())
        .oneshot(
            Request::builder()
                .uri(format!("/v1/workspaces/{workspace_id}/events"))
                .method(Method::GET)
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("accept", "text/event-stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);

    let notified = started.notified();
    let command_id = uuid::Uuid::now_v7().to_string();
    let session_id = uuid::Uuid::now_v7().to_string();
    let (create_st, _) = call_with_headers(
        &state,
        Method::POST,
        &format!("/v1/workspaces/{workspace_id}/sessions"),
        Some(serde_json::json!({
            "session_id": session_id,
            "command_id": command_id,
            "prompt": "active turn to cancel",
            "binding": valid_binding(),
        })),
        &[("idempotency-key", &command_id)],
    )
    .await;
    assert_eq!(create_st, StatusCode::ACCEPTED);
    notified.await;

    let (q_st, q_body) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/queue"),
        Some(serde_json::json!({
            "queue_id": "q-cancel-win",
            "prompt": "queued prompt must be discarded",
        })),
    )
    .await;
    assert_eq!(q_st, StatusCode::ACCEPTED);
    assert_eq!(q_body["queue_id"].as_str(), Some("q-cancel-win"));

    let (_, live_body) = call(
        &state,
        Method::GET,
        &format!("/v1/sessions/{session_id}"),
        None,
    )
    .await;
    let srev = live_body["snapshot"]["revision"].as_u64().unwrap();
    let trev = live_body["snapshot"]["turns"][0]["turn_revision"]
        .as_u64()
        .unwrap();

    let (cancel_st, _) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/cancel"),
        Some(serde_json::json!({
            "expected_session_revision": srev,
            "expected_turn_revision": trev,
        })),
    )
    .await;
    assert_eq!(cancel_st, StatusCode::OK);

    let mut settled = false;
    for _ in 0..200 {
        let (st, b) = call(
            &state,
            Method::GET,
            &format!("/v1/sessions/{session_id}"),
            None,
        )
        .await;
        if st == StatusCode::OK && b["snapshot"]["lifecycle"].as_str() != Some("running") {
            assert_eq!(b["snapshot"]["lifecycle"].as_str(), Some("interrupted"));
            assert_eq!(b["snapshot"]["turns"].as_array().unwrap().len(), 1);
            assert_eq!(
                b["snapshot"]["turns"][0]["status"].as_str(),
                Some("interrupted")
            );
            settled = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(settled, "session did not settle as interrupted");

    let (q_get_st, q_get_body) = call(
        &state,
        Method::GET,
        &format!("/v1/sessions/{session_id}/queue/q-cancel-win"),
        None,
    )
    .await;
    assert_eq!(q_get_st, StatusCode::OK);
    assert_eq!(q_get_body["status"].as_str(), Some("discarded"));

    use futures::StreamExt;
    let mut stream = sse_resp.into_body().into_data_stream();
    let mut buf = String::new();
    let mut saw_discarded_event = false;
    while let Ok(Some(Ok(chunk))) =
        tokio::time::timeout(std::time::Duration::from_secs(5), stream.next()).await
    {
        buf.push_str(&String::from_utf8_lossy(&chunk));
        if buf.contains("\"queue_id\":\"q-cancel-win\"") && buf.contains("\"status\":\"discarded\"")
        {
            saw_discarded_event = true;
            break;
        }
    }
    assert!(
        saw_discarded_event,
        "SSE never emitted discarded queue_status: {buf}"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn cancel_during_waiting_input_summarization_interrupts_and_discards_queue() {
    struct InputSummaryCancelHttpProvider {
        calls: std::sync::atomic::AtomicUsize,
        summary_started: Arc<tokio::sync::Notify>,
    }

    impl Provider for InputSummaryCancelHttpProvider {
        fn complete(&self, _req: ProviderRequest, context: ProviderContext) -> ProviderFuture<'_> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let summary_started = Arc::clone(&self.summary_started);
            Box::pin(async move {
                match call {
                    0 => Ok(ProviderResponse {
                        message: Some("A".repeat(2_000)),
                        tool_calls: Vec::new(),
                        input_request: None,
                        usage: latte_headless::provider::ProviderUsage::default(),
                        finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                        provider_state: None,
                    }),
                    1 => Ok(ProviderResponse {
                        message: Some("B".repeat(3_000)),
                        tool_calls: Vec::new(),
                        input_request: None,
                        usage: latte_headless::provider::ProviderUsage::default(),
                        finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                        provider_state: None,
                    }),
                    2 => Ok(ProviderResponse {
                        message: None,
                        tool_calls: Vec::new(),
                        input_request: Some(latte_headless::provider::InputRequest {
                            id: "shape".to_string(),
                            prompt: "Which shape?".to_string(),
                            secret: false,
                        }),
                        usage: latte_headless::provider::ProviderUsage::default(),
                        finish_reason: None,
                        provider_state: None,
                    }),
                    3 => {
                        summary_started.notify_one();
                        context.cancellation.cancelled().await;
                        Ok(ProviderResponse {
                            message: Some("late input summary".to_string()),
                            tool_calls: Vec::new(),
                            input_request: None,
                            usage: latte_headless::provider::ProviderUsage::default(),
                            finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                            provider_state: None,
                        })
                    }
                    other => panic!("unexpected provider call after cancel: {other}"),
                }
            })
        }
    }

    let summary_started = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(InputSummaryCancelHttpProvider {
        calls: std::sync::atomic::AtomicUsize::new(0),
        summary_started: Arc::clone(&summary_started),
    });
    let factory_provider = Arc::clone(&provider);
    let factory: latte_headless::session::SessionProviderFactory =
        Arc::new(move |binding: &SessionProviderBinding| {
            Ok(ResolvedProvider {
                provider: Arc::clone(&factory_provider) as Arc<dyn Provider>,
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
    let builder: WorkspaceRuntimeBuilder = Arc::new(move |root: &std::path::Path| {
        let db = root.join(".latte/state.db");
        std::fs::create_dir_all(db.parent().unwrap()).map_err(|e| e.to_string())?;
        let engine = latte_engine::EngineBuilder::new()
            .workspace_root(root)
            .database_path(&db)
            .conversation_root(root.join(".latte/sessions"))
            .build()
            .map_err(|e| e.to_string())?;
        let policy = latte_headless::session::SessionHistoryPolicy {
            max_request_bytes: 5_600,
            max_input_bytes: 5_600,
            reserved_output_bytes: 1,
            context_cap_bytes: 64 * 1024,
            ..Default::default()
        };
        let mut ctx_policy = latte_core::ContextPolicy::from(policy.clone());
        ctx_policy.compaction.strategy = latte_core::CompactionStrategy::SummarizeOnDiscard;
        let catalog = Arc::new(latte_headless::profile::ProfileCatalog::without_registry(
            ctx_policy,
        ));
        let runtime = latte_headless::session::SessionRuntimeService::new(
            engine.clone(),
            root,
            policy,
            factory.clone(),
        )
        .with_profile_catalog(catalog);
        let registry = Arc::new(
            latte_headless::registry::ProviderRegistry::parse_jsonc(
                r#"{version:1,default_model:'p/m',providers:{p:{type:'openai-chat',models:['m'],base_url:'https://api.example/v1',api_key:{source:'env',name:'KEY'}}}}"#,
            )
            .map_err(|e| e.to_string())?,
        );
        Ok(latte_server::BuiltWorkspace {
            engine,
            runtime,
            registry,
        })
    });
    let state = new_state(TOKEN.to_string(), builder, Arc::new(|_| None));
    let workspace = tempfile::tempdir().unwrap();
    let workspace_id = create_workspace(&state, &workspace.path().to_string_lossy()).await;

    let session_id = uuid::Uuid::now_v7().to_string();
    let create_cmd = uuid::Uuid::now_v7().to_string();
    let (create_st, _) = call_with_headers(
        &state,
        Method::POST,
        &format!("/v1/workspaces/{workspace_id}/sessions"),
        Some(serde_json::json!({
            "session_id": session_id,
            "command_id": create_cmd,
            "prompt": "x".repeat(3_000),
            "binding": valid_binding(),
        })),
        &[("idempotency-key", &create_cmd)],
    )
    .await;
    assert_eq!(create_st, StatusCode::ACCEPTED);

    let mut ready_rev = None;
    for _ in 0..200 {
        let (st, b) = call(
            &state,
            Method::GET,
            &format!("/v1/sessions/{session_id}"),
            None,
        )
        .await;
        if st == StatusCode::OK && b["snapshot"]["lifecycle"].as_str() == Some("ready") {
            ready_rev = b["snapshot"]["revision"].as_u64();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
    let ready_rev = ready_rev.expect("turn 1 did not reach ready");

    let follow_cmd = uuid::Uuid::now_v7().to_string();
    let (follow_st, _) = call_with_headers(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/follow-up"),
        Some(serde_json::json!({
            "command_id": follow_cmd,
            "prompt": "second",
            "expected_session_revision": ready_rev,
        })),
        &[("idempotency-key", &follow_cmd)],
    )
    .await;
    assert_eq!(follow_st, StatusCode::ACCEPTED);

    let mut waiting_coords = None;
    for _ in 0..200 {
        let (st, b) = call(
            &state,
            Method::GET,
            &format!("/v1/sessions/{session_id}"),
            None,
        )
        .await;
        if st == StatusCode::OK && b["snapshot"]["lifecycle"].as_str() == Some("waiting_input") {
            waiting_coords = Some((
                b["snapshot"]["revision"].as_u64().unwrap(),
                b["snapshot"]["pending"]["expected_turn_revision"]
                    .as_u64()
                    .unwrap(),
            ));
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
    let (expected_session_rev, expected_turn_rev) =
        waiting_coords.expect("turn 2 did not reach waiting_input");

    let (q_st, _) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/queue"),
        Some(serde_json::json!({
            "queue_id": "q-input-cancel",
            "prompt": "queued prompt must be discarded",
        })),
    )
    .await;
    assert_eq!(q_st, StatusCode::ACCEPTED);

    let notified = summary_started.notified();
    tokio::pin!(notified);
    let input_state = state.clone();
    let input_sid = session_id.clone();
    let mut input_task = tokio::spawn(async move {
        call(
            &input_state,
            Method::POST,
            &format!("/v1/sessions/{input_sid}/input"),
            Some(serde_json::json!({
                "request_id": "shape",
                "value": "y".repeat(2_000),
                "expected_session_revision": expected_session_rev,
                "expected_turn_revision": expected_turn_rev,
            })),
        )
        .await
    });
    tokio::select! {
        () = &mut notified => {}
        early = &mut input_task => panic!("POST /input returned before summary started: {early:?}"),
    }

    let (cancel_st, _) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/cancel"),
        Some(serde_json::json!({
            "expected_session_revision": expected_session_rev,
            "expected_turn_revision": expected_turn_rev,
        })),
    )
    .await;
    assert_eq!(cancel_st, StatusCode::OK);

    let (input_st, input_body) = input_task.await.unwrap();
    assert_eq!(input_st, StatusCode::CONFLICT, "{input_body}");
    assert_eq!(input_body["error"]["type"].as_str(), Some("conflict"));
    assert_eq!(
        input_body["error"]["message"].as_str(),
        Some("turn cancelled before input was committed")
    );
    assert!(input_body["error"]["current_revision"].is_u64());

    let (settled_st, settled_body) = call(
        &state,
        Method::GET,
        &format!("/v1/sessions/{session_id}"),
        None,
    )
    .await;
    assert_eq!(settled_st, StatusCode::OK);
    assert_eq!(
        settled_body["snapshot"]["lifecycle"].as_str(),
        Some("failed")
    );
    assert_eq!(
        settled_body["snapshot"]["turns"].as_array().unwrap().len(),
        2,
        "cancelled input turn must not advance or dispatch queued follow-up"
    );
    assert_eq!(
        settled_body["snapshot"]["turns"][1]["status"].as_str(),
        Some("failed")
    );
    assert_eq!(
        settled_body["snapshot"]["turns"][1]["failure_code"].as_str(),
        Some("cancelled")
    );
    assert_eq!(
        provider.calls.load(std::sync::atomic::Ordering::SeqCst),
        4,
        "provider must not receive input continuation or queued follow-up"
    );

    let (q_get_st, q_get_body) = call(
        &state,
        Method::GET,
        &format!("/v1/sessions/{session_id}/queue/q-input-cancel"),
        None,
    )
    .await;
    assert_eq!(q_get_st, StatusCode::OK);
    assert_eq!(q_get_body["status"].as_str(), Some("discarded"));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn disconnected_input_summarization_releases_token_so_cancel_settles_turn_and_queue() {
    struct HangingSummaryHttpProvider {
        calls: std::sync::atomic::AtomicUsize,
        summary_started: Arc<tokio::sync::Notify>,
    }

    impl Provider for HangingSummaryHttpProvider {
        fn complete(&self, _req: ProviderRequest, _context: ProviderContext) -> ProviderFuture<'_> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let summary_started = Arc::clone(&self.summary_started);
            Box::pin(async move {
                match call {
                    0 => Ok(ProviderResponse {
                        message: Some("A".repeat(2_000)),
                        tool_calls: Vec::new(),
                        input_request: None,
                        usage: latte_headless::provider::ProviderUsage::default(),
                        finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                        provider_state: None,
                    }),
                    1 => Ok(ProviderResponse {
                        message: Some("B".repeat(3_000)),
                        tool_calls: Vec::new(),
                        input_request: None,
                        usage: latte_headless::provider::ProviderUsage::default(),
                        finish_reason: Some(latte_headless::provider::FinishReason::Stop),
                        provider_state: None,
                    }),
                    2 => Ok(ProviderResponse {
                        message: None,
                        tool_calls: Vec::new(),
                        input_request: Some(latte_headless::provider::InputRequest {
                            id: "shape".to_string(),
                            prompt: "Which shape?".to_string(),
                            secret: false,
                        }),
                        usage: latte_headless::provider::ProviderUsage::default(),
                        finish_reason: None,
                        provider_state: None,
                    }),
                    3 => {
                        summary_started.notify_one();
                        std::future::pending::<
                            Result<ProviderResponse, latte_headless::provider::ProviderError>,
                        >()
                        .await
                    }
                    other => panic!("unexpected provider call: {other}"),
                }
            })
        }
    }

    let summary_started = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(HangingSummaryHttpProvider {
        calls: std::sync::atomic::AtomicUsize::new(0),
        summary_started: Arc::clone(&summary_started),
    });
    let factory_provider = Arc::clone(&provider);
    let factory: latte_headless::session::SessionProviderFactory =
        Arc::new(move |binding: &SessionProviderBinding| {
            Ok(ResolvedProvider {
                provider: Arc::clone(&factory_provider) as Arc<dyn Provider>,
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
    let builder: WorkspaceRuntimeBuilder = Arc::new(move |root: &std::path::Path| {
        let db = root.join(".latte/state.db");
        std::fs::create_dir_all(db.parent().unwrap()).map_err(|e| e.to_string())?;
        let engine = latte_engine::EngineBuilder::new()
            .workspace_root(root)
            .database_path(&db)
            .conversation_root(root.join(".latte/sessions"))
            .build()
            .map_err(|e| e.to_string())?;
        let policy = latte_headless::session::SessionHistoryPolicy {
            max_request_bytes: 5_600,
            max_input_bytes: 5_600,
            reserved_output_bytes: 1,
            context_cap_bytes: 64 * 1024,
            ..Default::default()
        };
        let mut ctx_policy = latte_core::ContextPolicy::from(policy.clone());
        ctx_policy.compaction.strategy = latte_core::CompactionStrategy::SummarizeOnDiscard;
        let catalog = Arc::new(latte_headless::profile::ProfileCatalog::without_registry(
            ctx_policy,
        ));
        let runtime = latte_headless::session::SessionRuntimeService::new(
            engine.clone(),
            root,
            policy,
            factory.clone(),
        )
        .with_profile_catalog(catalog);
        let registry = Arc::new(
            latte_headless::registry::ProviderRegistry::parse_jsonc(
                r#"{version:1,default_model:'p/m',providers:{p:{type:'openai-chat',models:['m'],base_url:'https://api.example/v1',api_key:{source:'env',name:'KEY'}}}}"#,
            )
            .map_err(|e| e.to_string())?,
        );
        Ok(latte_server::BuiltWorkspace {
            engine,
            runtime,
            registry,
        })
    });
    let state = new_state(TOKEN.to_string(), builder, Arc::new(|_| None));
    let workspace = tempfile::tempdir().unwrap();
    let workspace_id = create_workspace(&state, &workspace.path().to_string_lossy()).await;

    let session_id = uuid::Uuid::now_v7().to_string();
    let create_cmd = uuid::Uuid::now_v7().to_string();
    let (create_st, _) = call_with_headers(
        &state,
        Method::POST,
        &format!("/v1/workspaces/{workspace_id}/sessions"),
        Some(serde_json::json!({
            "session_id": session_id,
            "command_id": create_cmd,
            "prompt": "x".repeat(3_000),
            "binding": valid_binding(),
        })),
        &[("idempotency-key", &create_cmd)],
    )
    .await;
    assert_eq!(create_st, StatusCode::ACCEPTED);

    let mut ready_rev = None;
    for _ in 0..200 {
        let (st, b) = call(
            &state,
            Method::GET,
            &format!("/v1/sessions/{session_id}"),
            None,
        )
        .await;
        if st == StatusCode::OK && b["snapshot"]["lifecycle"].as_str() == Some("ready") {
            ready_rev = b["snapshot"]["revision"].as_u64();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
    let ready_rev = ready_rev.expect("turn 1 did not reach ready");

    let follow_cmd = uuid::Uuid::now_v7().to_string();
    let (follow_st, _) = call_with_headers(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/follow-up"),
        Some(serde_json::json!({
            "command_id": follow_cmd,
            "prompt": "second",
            "expected_session_revision": ready_rev,
        })),
        &[("idempotency-key", &follow_cmd)],
    )
    .await;
    assert_eq!(follow_st, StatusCode::ACCEPTED);

    let mut waiting_coords = None;
    for _ in 0..200 {
        let (st, b) = call(
            &state,
            Method::GET,
            &format!("/v1/sessions/{session_id}"),
            None,
        )
        .await;
        if st == StatusCode::OK && b["snapshot"]["lifecycle"].as_str() == Some("waiting_input") {
            waiting_coords = Some((
                b["snapshot"]["revision"].as_u64().unwrap(),
                b["snapshot"]["pending"]["expected_turn_revision"]
                    .as_u64()
                    .unwrap(),
            ));
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
    let (expected_session_rev, expected_turn_rev) =
        waiting_coords.expect("turn 2 did not reach waiting_input");

    let (q_st, _) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/queue"),
        Some(serde_json::json!({
            "queue_id": "q-abandoned-input",
            "prompt": "must discard when second client cancels",
        })),
    )
    .await;
    assert_eq!(q_st, StatusCode::ACCEPTED);

    let notified = summary_started.notified();
    tokio::pin!(notified);
    let input_state = state.clone();
    let input_sid = session_id.clone();
    let mut input_task = tokio::spawn(async move {
        call(
            &input_state,
            Method::POST,
            &format!("/v1/sessions/{input_sid}/input"),
            Some(serde_json::json!({
                "request_id": "shape",
                "value": "y".repeat(2_000),
                "expected_session_revision": expected_session_rev,
                "expected_turn_revision": expected_turn_rev,
            })),
        )
        .await
    });
    tokio::select! {
        () = &mut notified => {}
        early = &mut input_task => panic!("POST /input returned before summary started: {early:?}"),
    }

    // Abandon the in-flight `/input` HTTP request while summarization is pending.
    input_task.abort();
    let _ = input_task.await;

    let (cancel_st, cancel_body) = call(
        &state,
        Method::POST,
        &format!("/v1/sessions/{session_id}/cancel"),
        Some(serde_json::json!({
            "expected_session_revision": expected_session_rev,
            "expected_turn_revision": expected_turn_rev,
        })),
    )
    .await;
    assert_eq!(cancel_st, StatusCode::OK, "{cancel_body}");
    assert_eq!(
        cancel_body["snapshot"]["lifecycle"].as_str(),
        Some("failed")
    );
    assert_eq!(
        cancel_body["snapshot"]["turns"][1]["failure_code"].as_str(),
        Some("cancelled")
    );

    let (q_get_st, q_get_body) = call(
        &state,
        Method::GET,
        &format!("/v1/sessions/{session_id}/queue/q-abandoned-input"),
        None,
    )
    .await;
    assert_eq!(q_get_st, StatusCode::OK);
    assert_eq!(q_get_body["status"].as_str(), Some("discarded"));
}
