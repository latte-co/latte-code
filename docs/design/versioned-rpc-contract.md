# Versioned RPC and Event Backpressure Contract

Status: **Implemented** (Phases A/B/C landed on 2026-08-26)
Date: 2026-08-21
Related: [server.md](server.md) -- operating modes, multi-server semantics, and idempotent creation failure model

## 1. Background and Goals

After merging the three stages of server-client-integration, HTTP+SSE became the sole frontend-to-engine transport. The API worked, but lacked a formal contract:

- **Opaque DTOs**: `CreateSessionRequest.binding` was `serde_json::Value`, leaving clients and the server to hand-copy shapes with no compile-time guarantees.
- **Incomplete error contract**: `server.md` listed `unavailable`, which was unimplemented; error types were scattered inside the `error_response()` helper with no formal enum.
- **Undeclared SSE semantics**: `server.md` depicted `id: 42` and `Last-Event-ID`, whereas the implementation had neither event IDs nor replay. Broadcast lag emitted `resync_required`, which was an implementation detail rather than a documented contract.
- **Missing versioning policy**: The `/v1/` prefix existed without stability guarantees, evolution rules, or a deprecation window.

**Goal**: Turn the HTTP+SSE API from "working" into "contract-governed" so multiple frontends (CLI, TUI, Web, remote clients) can build against a single formal contract without duplicating `latte-engine` authority.

**Non-Goals**:
- No transport swap (no gRPC, WebSocket, or GraphQL).
- No remote access or multi-server clustering (v2 scope).
- No OAuth/JWT authentication (v2 scope).
- No event replay or durable event log (see §5 decision).

## 2. Versioning Policy

### 2.1 URL Versioning

- Every endpoint lives under the `/v1/` prefix, except `/health` (unversioned infrastructure probe).
- **v1 stability commitment**: Request/response shapes, status codes, and error types on v1 endpoints undergo backward-compatible changes only throughout the v1 lifecycle (see §7).
- **v2 evolution**: Breaking changes ship under `/v2/`, with v1 and v2 coexisting across a deprecation window (at least 2 minor releases) before v1 is removed.
- **Early-stage exception (decided 2026-08-21)**: While the project is early-stage with zero external users, breaking changes may land directly in v1 without requiring side-by-side `/v2/` coexistence, provided they are explicitly flagged as breaking in the CHANGELOG and PR description. Once the first external user onboarded, the formal v2 policy resumes.

### 2.2 What Counts as a Breaking Change

| Change Kind | Breaking? | Handling |
|---|---|---|
| Add optional field (`#[serde(default)]`) | No | Add directly to v1 |
| Add endpoint | No | Add directly to v1 |
| Add error `type` | No* | Add directly to v1 |
| Add SSE event type | No* | Add directly to v1 |
| Remove or rename field | Yes | v2 |
| Change field type | Yes | v2 |
| Change status-code semantics | Yes | v2 |
| Remove endpoint | Yes | v2 |
| Remove error `type` | Yes | v2 |

\* Clients must tolerate unknown error `type` values and unknown SSE event types (treating them as `failed`/`unclassified` or ignoring them). This is part of the v1 contract: **unknown variants are not breaking changes**.

### 2.3 Version Negotiation

- Neither an `Accept-Version` header nor content negotiation is used. The URL prefix is the sole version identifier.
- While the server does not implement v2, requests under `/v2/` return `404` (not `400`).

## 3. Typed DTO Contract

### 3.1 Principles

- Every request and response DTO is defined as a `pub struct` in `latte-server` deriving `Serialize`/`Deserialize`.
- **`serde_json::Value` is forbidden as a field type** unless the field represents genuinely opaque JSON (such as a raw transcript payload).
- Whenever a DTO shares types with `latte-core`, reference `latte-core` types directly (such as `SessionId` and `SessionSnapshot`) rather than redefining them.

### 3.2 Fields Currently Requiring Typing

| Endpoint | Field | Previous Type | Target Type |
|---|---|---|---|
| `POST /v1/workspaces/{ws}/sessions` | `binding` | `serde_json::Value` | `SessionProviderBinding` |
| `POST /v1/sessions/{id}/model` | `binding` | `serde_json::Value` | `SessionProviderBinding` |

The `binding` field on `GET /v1/workspaces/{ws}/bindings` **is already** `SessionProviderBinding` (`BindingCatalogEntry` in `latte-headless/src/registry.rs` is already strongly typed) and needs no change.

`SessionProviderBinding` is already defined in `latte-core` with `Serialize`/`Deserialize` derived and can be referenced directly. Because server-side `resolve_session_bound` already consumes this type, typing the DTO eliminates an extra JSON serialization/deserialization pass.

### 3.3 DTO Inventory

The following DTOs are already typed and remain unchanged:

- `CreateWorkspaceRequest` / `WorkspaceResponse`
- `CreateSessionRequest` / `SessionCreatedResponse`
- `FollowUpRequest` / `SwitchModelRequest` / `CancelRequest`
- `QueueFollowUpRequest` / `ResolvePermissionRequest` / `ProvideInputRequest`
- `ErrorResponse` / `ErrorBody`
- `PaginationQuery`

The response bodies below were previously `serde_json::Value` or `Json<Value>` and are typed within v1 (non-breaking because the wire JSON shape is unchanged):

- `GET /v1/sessions/{id}` -> `SessionResponse { snapshot: SessionSnapshot }`
- `GET /v1/sessions/{id}/context` -> `SessionContextResponse { session_id: String, usage: ContextUsage }` (read-only usage projection, see [context-design.md](context-design.md) §4.5; `ContextUsage` is a typed DTO carrying exact bytes + estimated tokens + discarded segment count + compaction strategy state, returning `404` for unknown sessions). Field contract:
  - Every byte and count field (`request_budget_bytes`, `used_bytes`, `remaining_bytes`, `context_cap_bytes`, `estimated_*_tokens`, `discarded_segments`) is **`usize`** on the Rust side (not `u64`) and serializes on the wire as a non-negative JSON integer; clients should parse them as non-negative integers without assuming a fixed bit width.
  - **Bytes are authoritative; tokens are estimates only**: `*_bytes` fields report exact wire bytes and form the sole hard gates; `estimated_*_tokens` fields are strictly `div_ceil(bytes_per_token)` display estimates and never act as enforcement gates.
  - `used_bytes` measures the shape of the next outbound request: system header + retained durable history after fitting **+ the deterministic `<repository-context>` trailer that will be attached**; a one-shot `<system-reminder>` lives in process memory and is invisible to read-only projections, so it is **not counted** (only the live outbound request after arming a reminder includes it).
  - `compaction_strategy` is an enum (`off` / `summarize_on_discard` / `elide_tool_results_then_summarize`, `snake_case`). Adding new strategies falls under §7.1 backward-compatible enum extension; older clients must tolerate unknown variants (degrading display to `off`/unknown without crashing).
- `POST /v1/sessions/{id}/follow-up` -> `FollowUpResponse { accepted_revision: u64, workspace_id: String }` (`workspace_id` is required so the client can subscribe to the right workspace event stream, and is already returned by the implementation)
- `POST /v1/sessions/{id}/cancel` -> `SessionResponse`
- `POST /v1/sessions/{id}/model` -> `SessionResponse`
- `POST /v1/sessions/{id}/queue` -> `QueueResponse { queue_id: String, position: u64 }` (supports an optional client-generated `queue_id` for idempotent deduplication and status polling if a `202` receipt is lost; payload consistency is verified via a fixed-length SHA-256 digest, returning `422 idempotency_mismatch` when the same `queue_id` is resent with a different payload; if that `queue_id` has already settled in bounded terminal history as `rejected` or `discarded`, resending the identical request preserves the original terminal state and returns `409 conflict` -- even if the `Session` is running again and permissions have been restored -- never overwriting terminal state or re-enqueueing; newer clients talking to an older v1 server without `queue_id` recognize `202 {"position": n}` as an accepted untrackable queue entry instead of treating it as a failure and triggering duplicate retries)
- `GET /v1/sessions/{id}/queue/{queue_id}` -> `QueueItemStatusResponse { queue_id: String, status: "queued" | "dispatched" | "rejected" | "discarded" | "expired", ... }` (queries single-item status by `queue_id`: returns `status: "dispatched"` plus the associated `turn_id` when dequeued into a new `Turn` so the client can match its own submission; returns `status: "rejected"` with `expected_permission_mode` and `actual_permission_mode` when rejected due to a permission mode change; returns `status: "discarded"` when dropped because the active `Turn` was cancelled or ended terminally; returns `status: "expired"` when evicted beyond bounded history or when `queue_id` is unknown)
- `POST /v1/sessions/{id}/permissions/{req_id}` -> `SessionResponse`
- `POST /v1/sessions/{id}/input` -> `SessionResponse` (returns `409 conflict` with `current_revision` if the waiting `Turn` was cancelled or changed state before `ProvideInput` durably committed the answer)
- `POST /v1/sessions/{id}/effects/{effect_id}/reconcile` -> `SessionResponse`
- `PATCH /v1/sessions/{id}` -> `SessionResponse`
- `POST /v1/sessions/{id}/fork` -> `SessionResponse`
- `GET /v1/workspaces/{ws}/sessions` -> `SessionListResponse { sessions, next_cursor }`
- `GET /v1/workspaces/{ws}/sessions/search` -> `SessionListResponse`
- `GET /v1/workspaces/{ws}/bindings` -> `BindingsResponse { bindings: Vec<BindingCatalogEntry> }`

Newly introduced endpoints land directly with typed DTOs:

- `POST /v1/sessions/{id}/compact` -> `CompactSessionResponse { snapshot: SessionSnapshot, state: ManualCompactionState }` (idle manual compaction, see [context-design.md](context-design.md) §4.7; `state` is `compacted { tier, revision }` or `nothing_to_compact { reason }`, where no-op is `200` rather than an error; returns `409` when non-idle or on revision conflict, and `404` for unknown sessions)
- `POST /v1/sessions/{id}/permission-mode` with request body `SetPermissionModeRequest { permission_mode: PermissionMode, expected_permission_mode_version: Option<u64> }` -> `PermissionModeResponse { session_id: String, permission_mode: PermissionMode, permission_mode_version: u64 }` (durably updates a session's permission mode -- `ask` / `auto_edit` / `full_auto` -- monotonically incrementing `permission_mode_version` inside the write transaction on every successful write, returning the receipt directly from that commit transaction and surfacing `{permission_mode, permission_mode_version}` on `SessionSnapshot`; when a client supplies `expected_permission_mode_version` for server-side version CAS conditional updates, a mismatch against the persisted version returns `409` `conflict` carrying the current version, with zero reliance on client wall clocks; additionally, `FollowUpRequest` and `QueueFollowUpRequest` accept an optional `expected_permission_mode` check: `FollowUpRequest` validates it atomically inside the turn-creation transaction, whereas `QueueFollowUpRequest` retains and validates it both at enqueue time and inside the subsequent dequeue turn-creation transaction -- if the permission mode changed while waiting, dequeue rejects only the mismatched item, records its outcome under `queue_id`, emits a `queue_status` (`rejected`) event, and continues draining subsequent queued items whose preconditions still match; returns `404` for unknown sessions)
- `POST /v1/sessions/{id}/reminder` with request body `ArmReminderRequest { text: String }` -> `ReminderResponse { session_id: String, bytes: u64 }` (arms a one-shot, non-persistent `<system-reminder>` slot, see [context-design.md](context-design.md) §4.8; `bytes` is the post-redaction UTF-8 byte length. Only `Ready` sessions can arm a reminder: returns `409` with `current_revision` when non-idle; returns `400` `rejected` on empty text, payloads exceeding 4096 bytes, or malformed bodies; returns `404` for unknown sessions. The armed value lives solely in process memory, is consumed once by the next `Turn` build, never enters the transcript, is lost on restart, and has no corresponding CLI subcommand)

## 4. Error Contract

### 4.1 Error Type Enum

Formally defined v1 error types (valid values of `ErrorBody.error_type`):

| error_type | HTTP Status | Meaning | Retryable? |
|---|---|---|---|
| `rejected` | 400 | Invalid request parameters | No |
| `unauthorized` | 401 | Missing or invalid Bearer token | No |
| `not_found` | 404 | Session or workspace does not exist | No |
| `idempotency_mismatch` | 422 | Same `Idempotency-Key` paired with a different payload | No (client bug; must not retry) |
| `conflict` | 409 | Revision fence conflict | Yes (refresh snapshot, then retry) |
| `failed` | 500 | Internal server error | Yes (exponential backoff) |

**Removed**: `unavailable` (`503`) previously listed in `server.md` had neither an implementation nor a valid use case and has been deleted from the documentation.

### 4.2 Error Response Structure

```json
{
  "error": {
    "type": "conflict",
    "message": "revision mismatch: expected 42, current 43",
    "current_revision": 43
  }
}
```

- `current_revision` appears only on `conflict` so clients can refresh and retry.
- `message` is a human-readable English diagnostic with no stability guarantee. Clients must branch on `type`, never on `message`.

### 4.3 Client Error Mapping and Three-Dimensional Status Synthesis

The `ClientError` enum matches `error.type` first, falling back to HTTP status codes for unrecognized types:

| ClientError | exit_code | code | Matching HTTP / `error.type` |
|---|---|---|---|
| `Unreachable` | 71 | `server_unreachable` | Connection failure or timeout |
| `Usage` | 2 | `usage` | 400 / `rejected` |
| `NotFound` | 4 | `not_found` | 404 / `not_found` |
| `Unauthorized` | 70 | `unauthorized` | 401 / `unauthorized` |
| `Conflict` | 1 | `conflict` | 409 / `conflict` |
| `IdempotencyMismatch` | 1 | `idempotency_mismatch` | 422 / `idempotency_mismatch` |
| `Internal` | 70 | `internal` | 5xx / `failed` |
| `Unclassified` | 1 | `unclassified` | Any other unknown non-5xx response (no longer colliding with server `500` `failed`) |

The CLI JSON envelope simultaneously expresses three orthogonal status dimensions:
1. `data.session.lifecycle` (`SessionLifecycle`): whether the `Session` can still accept follow-ups afterward (e.g. still `ready` after a permission denial or retryable failure).
2. `data.session.turns[last].{status, failure_code}` (`SessionTurnSummary`): execution outcome of the latest `Turn` (`completed` / `failed` + `permission_denied` | `cancelled` | `runtime_failed`, etc.).
3. Top-level `status` and process exit code (`TerminalOutcome::classify`): outcome of the single CLI invocation synthesized across the first two dimensions (`completed`=0, `waiting`=10, `interrupted`=130, `failed`=1).

## 5. SSE Event Backpressure Contract

### 5.1 Decision: Resync Is the Contract

**SSE is a notification channel, not a durable event log.** Clients rely on neither completeness nor ordering of SSE events; all authoritative state comes from the `GET /v1/sessions/{id}` snapshot.

This formalizes the existing implementation rather than introducing a new design. Rationale:

- **Simplicity**: Eliminates event IDs, replay buffers, and durable event logs.
- **Correctness**: Broadcast channels inherently do not guarantee delivery; pretending otherwise breeds subtle bugs.
- **Sufficiency**: The TUI/CLI interaction model is "receive wakeup -> pull snapshot", not "replay event stream".

### 5.2 Event Types

| event | data fields | Semantics | Impact if Lost |
|---|---|---|---|
| `session_changed` | `{session_id, revision}` | Durable state change on a `Session` | Caught up on the client's next resync |
| `progress` | `{session_id, turn_id, progress}` | Transient streaming progress | Affects UI smoothness only, never correctness |
| `queue_status` | `{session_id, queue_id, status}` | Single-item outcome notification when a queued item leaves the waiting queue (`dispatched { turn_id }` / `rejected` / `discarded`) | Recoverable during resync via `GET /v1/sessions/{id}/queue/{queue_id}` |
| `resync_required` | `{}` | Client must perform a full resync | Not applicable (this is the resync signal itself) |

**Unknown event type**: Clients must ignore unknown event types (neither raising errors nor disconnecting), allowing new event types to be introduced within v1.

### 5.3 Backpressure Semantics

- **Broadcast channel**: The server fans out events via `tokio::sync::broadcast`, giving each client an independent receiver.
- **Lag handling**: When a receiver lags behind channel capacity, the server sends `resync_required` and the client pulls full snapshots without dropping the connection.
- **Slow-consumer isolation**: A slow client never affects other clients (inherent isolation of `broadcast`).
- **No event IDs**: SSE frames omit the `id:` field, and clients never send `Last-Event-ID`.
- **No replay**: The server caches no historical events. Clients perform an immediate resync after reconnecting (see [server.md](server.md) §11.4).

### 5.4 Heartbeat

- The server periodically emits SSE keep-alive comment lines (`: heartbeat`) to prevent intermediate proxy timeouts; the current interval is `2s` (also ensuring idle streams never hang embedded-server shutdown).
- Clients treat `30s` without events or heartbeats as a disconnect, triggering reconnect + resync.

### 5.5 Alignment with server.md

`server.md` §5.5 previously depicted `id: 42` and `Last-Event-ID`, diverging from the implementation. Aligned by:
- Removing the `id:` line and `Last-Event-ID` description.
- Removing "slow clients are disconnected" (actual behavior is lag -> resync without disconnecting).
- Adding "unknown event types must be ignored".

## 6. Pagination Contract

### 6.1 Historical Behavior (Superseded by 6.2)

The initial server was single-page: `list` ignored `PaginationQuery` and returned every `Session`; `search`/`exact-title` consumed only `limit` (`limit=0` clamped to `1`); `cursor` was accepted but ignored. Phase B implemented cursor pagination, making **§6.2 the active formal contract**.

### 6.2 Formal Contract (Implemented in Phase B)

- `cursor` is an opaque string that clients never parse.
- `next_cursor: null` indicates there are no further pages.
- Default `limit` is `50`, maximum is `200`. Values above `200` are clamped to `200`.
- `limit=0` returns an empty page (not an error).
- An invalid `cursor` returns `400 rejected`.

Implemented via keyset pagination in `latte-engine` (ordered by `(updated_at_ms, rowid)` descending), where `list` returns `SessionSnapshot` pages and `search`/`exact-title` return `SessionSummary` pages.

## 7. Compatibility Rules

### 7.1 Backward-Compatible Changes (Added Directly to v1)

- Adding optional fields (`#[serde(default)]`)
- Adding endpoints
- Adding error `type` values (clients tolerate unknown types)
- Adding SSE event types (clients tolerate unknown types)
- Adding enum variants (clients tolerate unknown variants)

### 7.2 Breaking Changes (Routed to v2)

- Removing or renaming fields or endpoints
- Changing field types
- Changing status-code semantics
- Tightening validation (rejecting requests that were previously valid)

### 7.3 Client Compatibility Obligations

v1 clients must:

- Tolerate unknown JSON fields (default `serde` behavior).
- Tolerate unknown error `type` values (mapped to `unclassified` on the CLI).
- Tolerate unknown SSE event types (ignore them).
- Tolerate unknown enum variants (map to unknown/default).

## 8. Implementation Plan

### Phase A: Documentation Alignment (~0.5 days)

- [x] Update `server.md` §5.5: remove event ID / `Last-Event-ID` and document the resync contract
- [x] Update `server.md` §5.6: remove `unavailable` and align the error type enum
- [x] Merge this design document into `docs/design/`

### Phase B: DTO Typing + Pagination Implementation (~1.5 days)

- [x] Change `CreateSessionRequest.binding` / `SwitchModelRequest.binding` to `SessionProviderBinding` (`BindingCatalogEntry.binding` already used that type and needed no change)
- [x] Convert response bodies from `Json<Value>` to typed structs (§3.3 inventory)
- [x] Implement server-side cursor pagination (`list` + `search` + `exact-title`), promoting §6.2 to the formal contract
- [x] UT + final-binary E2E coverage

### Phase C: Contract Tests (~1 day)

- [x] Add contract tests: request/response JSON schema snapshots for every endpoint
- [x] Add contract tests: error type enum completeness (including `422 idempotency_mismatch`)
- [x] Add contract tests: SSE event type completeness
- [x] Run contract tests in CI to prevent accidental breaking changes

**Total: ~3 working days.**

Implementation notes (2026-08-26):

- Request-body deserialization errors uniformly route through the `ValidatedJson` extractor and map to `400 rejected` typed error envelopes (replacing `axum`'s default `422` plain-text response); `422` now exclusively indicates `idempotency_mismatch`.
- The `list` endpoint changed from returning all sessions to defaulting to `50` per page (an early-stage v1 breaking change executed under the §9 decision).
- Persistence compatibility of typed bindings is guarded by the `typed_binding_round_trips_through_persistence` contract test (closing the §9 open question).

## 9. Resolved Decisions

- **v2 trigger condition (decided 2026-08-21)**: During the early stage with zero external users, breaking changes may land directly in v1 without side-by-side `/v2/` coexistence, provided they are explicitly marked as breaking in the CHANGELOG and PR description. Once the first external user arrives, the formal "all breaking changes go to v2" policy resumes.
- **Migration of typed bindings**: Existing sessions already persisted bindings as JSON. Does deserialization remain compatible after typing? -- **Verified**: `SessionProviderBinding` derives `Deserialize` with unchanged fields, and the `typed_binding_round_trips_through_persistence` contract test covers the full send -> persist -> snapshot read-back round-trip.
