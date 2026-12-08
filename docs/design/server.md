# Server Design

Status: **Implemented (HTTP REST + SSE), started via `latte-code serve`**
Date: 2026-08-16 (endpoint inventory supplemented on 2026-11-09)

## 1. Overview

The `latte-code` server is a long-running process that manages multiple workspaces and agent sessions. Clients connect over HTTP and communicate using JSON.

## 2. Goals

- **Multi-Workspace**: A single server manages multiple workspaces.
- **Multi-Client**: Multiple clients can connect concurrently.
- **HTTP API**: A straightforward REST API for programmatic access.
- **SSE Events**: Push notifications for state changes.

## 3. Non-Goals

- Remote access (local-only in v1)
- Hot plugin reloading
- Sub-agents
- Complex authentication

## 4. Architecture

```text
Clients (CLI / TUI / external)
   │
   │ HTTP + SSE
   ▼
┌─────────────────────────────────┐
│ Server Process                  │
│                                 │
│  Message Bus (Gateway)          │
│    ├─ Command Routing           │
│    ├─ Event Collection          │
│    └─ Event Distribution        │
│         │                       │
│         ▼                       │
│  WorkspaceManager               │
│    ├─ Workspace A               │
│    │   └─ SessionRuntimeService  │
│    └─ Workspace B               │
│        └─ SessionRuntimeService  │
└─────────────────────────────────┘
```

The Gateway acts as a lightweight message bus:
- **Commands**: Routed to the corresponding workspace/`Session`
- **Events**: Collected from workspaces and distributed to subscribers
- **v1 scope**: Routing and event fan-out only. Scheduling, cross-workspace messaging, and plugin systems belong to v2.

## 5. HTTP API

### 5.1 Basics

- **URL**: `http://127.0.0.1:<port>` (default `4096`)
- **Content-Type**: `application/json`
- **Authentication**: `Authorization: Bearer <token>` (required)
- **Health check**: `GET /health` is the sole unauthenticated endpoint, serving strictly as a liveness probe and returning `ok`.

### 5.2 Authentication

- **v1**: Mandatory random Bearer token generated at server startup and stored at `LATTE_CODE_HOME/server.token` (`0600` permissions).
- **Discovery**: Clients read the token file to authenticate.
- **v2**: OAuth/JWT for remote access.

### 5.3 Workspace Management

**Create/Resolve Workspace**
```
POST /v1/workspaces
Body: { "path": "/absolute/path/to/workspace" }
Response: { "workspace_id": "ws_abc123", "path": "/canonical/path" }
```

The server canonicalizes the path and returns a stable `workspace_id`. Subsequent requests use this ID.

**List Available Bindings**
```
GET /v1/workspaces/{workspace_id}/bindings
Response: 200 { "bindings": [BindingCatalogEntry, ...] }
```

Returns the complete model catalog from the workspace's merged configuration. Each `BindingCatalogEntry` contains `provider_name`, `model`, `name`, `is_default`, and the complete `SessionProviderBinding`, allowing the TUI model picker and remote clients to select and pass it through directly (`StartWithModel` never synthesizes bindings client-side).

### 5.4 Session Endpoints

**Create Session**
```
POST /v1/workspaces/{workspace_id}/sessions
Headers: Idempotency-Key: <uuid>
Body: { "session_id": "<uuid>", "command_id": "<uuid>", "prompt": "...", "binding": {...} }
Response: 202 { "session_id": "...", "accepted_revision": 42 }
```

`session_id` and `command_id` are client-generated (UUID v7). The `Idempotency-Key` header must equal `command_id`. Returns `202 Accepted`. The `Session` is created and the initial `Turn` is enqueued. Clients observe completion over SSE. Retrying with the same `command_id` and identical payload returns `200` (replay) without duplicate creation.

**Follow Up**
```
POST /v1/sessions/{id}/follow-up
Headers: Idempotency-Key: <uuid>
Body: { "command_id": "<uuid>", "prompt": "...", "expected_session_revision": 42 }
Response: 202 { "accepted_revision": 43, "workspace_id": "ws_..." }
```

`command_id` is client-generated (UUID v7), and the `Idempotency-Key` header must equal `command_id`. `workspace_id` lets the client subscribe to the right workspace event stream. Retrying with the same `command_id` and identical payload returns `200` (replay) without appending a duplicate `Turn`; reusing the same `command_id` with a different payload returns `422` `idempotency_mismatch`.

**Switch Model**
```
POST /v1/sessions/{id}/model
Body: { "binding": {...}, "expected_session_revision": 42 }
Response: 200 { "snapshot": {...} }
```

**Cancel**
```
POST /v1/sessions/{id}/cancel
Body: { "expected_session_revision": 42, "expected_turn_revision": 10 }
Response: 200 { "snapshot": {...} }
```

**Queue Follow Up**
```
POST /v1/sessions/{id}/queue
Body: { "queue_id": "...", "prompt": "...", "expected_permission_mode": "ask" }
Response: 202 { "queue_id": "...", "position": 1 }
```

**Query Queued Item Status**
```
GET /v1/sessions/{id}/queue/{queue_id}
Response: 200 { "queue_id": "...", "status": "queued" | "dispatched" | "rejected" | "discarded" | "expired", ... }
```

**Resolve Permission Request**
```
POST /v1/sessions/{id}/permissions/{request_id}
Body: { "allow": true, "expected_session_revision": 42, "expected_turn_revision": 10 }
Response: 200 { "snapshot": {...} }
```

**Provide Input**
```
POST /v1/sessions/{id}/input
Body: { "request_id": "...", "value": "...", "expected_session_revision": 42, "expected_turn_revision": 10 }
Response: 200 { "snapshot": {...} }
```

**Reconcile Unknown Effect**
```
POST /v1/sessions/{id}/effects/{effect_id}/reconcile
Response: 200 { "snapshot": {...} }
```
Acknowledging an unknown started effect aborts the interrupted turn and discards any pre-reconcile queued prompts (with durable audit), while leaving the idle reconciled session open for explicit user follow-ups and `/model` switches.

**Get Session**
```
GET /v1/sessions/{id}
Response: 200 { "snapshot": {...} }
```

**Paginate Older Transcript Entries**
```
GET /v1/sessions/{id}/transcript?before=501&limit=500
Response: 200 { "entries": [...], "next_after": 500, "has_more": true }
```
Returns up to `limit` (clamped `1..=500`) durable transcript entries strictly older than `before` in ascending sequence order for upward history pagination past the 500-card snapshot tail.

**List Sessions**
```
GET /v1/workspaces/{workspace_id}/sessions?cursor=...&limit=50
Response: 200 { "sessions": [...], "next_cursor": "..." }
```

**Search Sessions**
```
GET /v1/workspaces/{workspace_id}/sessions/search?q=...&cursor=...&limit=50
Response: 200 { "sessions": [...], "next_cursor": "..." }
```

**Find Sessions by Exact Title**
```
GET /v1/workspaces/{workspace_id}/sessions/exact-title?q=...&cursor=...&limit=50
Response: 200 { "sessions": [...], "next_cursor": "..." }
```

**Rename Session**
```
PATCH /v1/sessions/{id}
Body: { "title": "New title" }
Response: 200 { "snapshot": {...} }
```

**Fork Session**
```
POST /v1/sessions/{id}/fork
Body: { "title": "Optional title" }
Response: 200 { "snapshot": {...} }
```
Fork copies committed conversation history into a new `Session` that carries no runtime `EffectAuthority` and records its lineage.

**Read-Only Context Usage Projection**
```
GET /v1/sessions/{id}/context
Response: 200 { "session_id": "...", "usage": {...} }
```
Exact bytes + estimated tokens + discarded segment count + compaction strategy state; performs no provider I/O and mutates no state (see [context-design.md](context-design.md) §4.5 and [versioned-rpc-contract.md](versioned-rpc-contract.md) §3.3).

**Manually Compact Idle Session**
```
POST /v1/sessions/{id}/compact
Response: 200 { "snapshot": {...}, "state": {"compacted" | "nothing_to_compact"} }
```
Idle-only: returns `409` when non-idle or on revision conflict; forces compaction even below the watermark; no-op states (empty history, strategy disabled, circuit-broken, or no compactable boundary) return `200` `nothing_to_compact` rather than an error (see [context-design.md](context-design.md) §4.7).

**Arm One-Shot Reminder**
```
POST /v1/sessions/{id}/reminder
Body: { "text": "..." }
Response: 200 { "session_id": "...", "bytes": 123 }
```
Only `Ready` sessions can arm a reminder (`409` when non-idle); after redaction, the text lives solely in process memory, is consumed once by the next `Turn` build and cleared immediately, never enters the transcript, and is lost on restart (see [context-design.md](context-design.md) §4.8).

### 5.5 Events (SSE)

```
GET /v1/workspaces/{workspace_id}/events
Accept: text/event-stream
```

Per-workspace event stream. Events carry `session_id` for routing.

```
event: session_changed
data: {"session_id": "...", "session_revision": 42}

event: progress
data: {"session_id": "...", "turn_id": "...", "progress": {...}}

event: resync_required
data: {}
```

SSE is a notification channel, not a durable event log: events carry no `id:` field, the server neither buffers historical events nor supports replay, and clients do not send `Last-Event-ID`. All state authority comes from the `GET /v1/sessions/{id}` snapshot.

**Reconnection**: Upon reconnecting, clients perform an immediate full resync (fetching snapshots for subscribed sessions) without relying on missed events being replayed across the disconnect window.

**Event types**:
- `session_changed`: Durable wakeup signal. The client should fetch the `Session` snapshot.
- `progress`: Transient streaming progress notification; loss affects UI smoothness only, never correctness.
- `queue_status`: Per-item outcome notification emitted when a queued item leaves the waiting queue (`dispatched` carries the launched turn's `turn_id`, `rejected` carries the expected and actual permission mode, and `discarded` indicates the item was dropped without executing because the active `Turn` was cancelled or ended terminally); if a client misses this frame across a reconnect, it can recover per-item status via `GET /v1/sessions/{id}/queue/{queue_id}`.
- `resync_required`: The client must re-fetch all state.
- Unknown event type: Clients must ignore unknown event types (without erroring or disconnecting) so new event types can be added within v1.

**Backpressure**: The server fans out events through a broadcast channel with an independent receiver per client, so slow consumers never stall other clients. When a receiver falls behind channel capacity, the server sends `resync_required` and the client performs a full snapshot pull -- **without dropping the connection**.

**Heartbeat**: The server periodically sends SSE keep-alive comment lines (`: heartbeat`, currently every `2s`) to prevent intermediate proxy timeouts and keep shutdown responsive. Clients treat `30s` with neither events nor heartbeats as a disconnect, triggering reconnect + resync.

### 5.6 Errors

```json
{
  "error": {
    "type": "rejected|unauthorized|not_found|idempotency_mismatch|conflict|failed",
    "message": "...",
    "current_revision": 42
  }
}
```

Formal error type enum (valid values of `error.type`):

| type | HTTP Status | Meaning | Retryable? |
|---|---|---|---|
| `rejected` | 400 | Invalid request parameters (including JSON parse/deserialization failure) | No |
| `unauthorized` | 401 | Missing or invalid Bearer token | No |
| `not_found` | 404 | Session or workspace does not exist | No |
| `idempotency_mismatch` | 422 | Same `Idempotency-Key` paired with a different payload | No (client bug) |
| `conflict` | 409 | Revision fence conflict | Yes (refresh snapshot, then retry) |
| `failed` | 500 | Internal server error | Yes (exponential backoff) |

- `current_revision` is present only on `conflict`, allowing the client to refresh and retry.
- `message` is a human-readable English diagnostic with no stability guarantee; clients must program against `type`.
- Clients must tolerate unknown error `type` values (mapped to `unclassified` on the CLI side to avoid confusion with server `500` `failed`).

### 5.7 Idempotency

- **Idempotency-Key header**: Required on durable mutations (Create Session, Follow Up). The server deduplicates by `(token, idempotency_key)`.
- **Retries**: Repeating the same key returns the same result.
- **At-most-once**: Non-mutating commands execute at most once per request.

## 6. Workspace Management

- **Identity**: The server generates a stable `workspace_id` (e.g. `ws_<hash>`).
- **Resolution**: `POST /v1/workspaces` canonicalizes the path and returns its ID.
- **Lifecycle**: Created on first request, cached in memory, and unloaded when idle (v2).
- **Isolation**: Each workspace owns its own `SessionRuntimeService`, configuration, and provider bindings.
- **Session binding**: Every `Session` is durably bound to its `workspace_id`, and all session operations verify ownership.

## 7. Concurrency

- **Per-session serialization**: Mutations on the same `Session` serialize through revision/lease fencing.
- **Cross-session concurrency**: Distinct sessions execute concurrently.
- **Workspace initialization**: Single-flight initialization prevents duplicate workspace creation.
- **Long-running operations**: Create and Follow Up return `202` immediately; terminal state is delivered via SSE.

## 8. Security

- **v1**: Mandatory Bearer token, loopback-only (`127.0.0.1`), token stored in a `0600` file.
- **v2**: Remote access backed by OAuth/JWT.
- **Effect authority**: The HTTP layer performs only authentication, workspace/`Session` validation, and DTO decoding before delegating to `SessionRuntimeService`. `latte-engine` remains the sole `EffectAuthority`.
- **Resource bounds**: Request body size (max 64 MiB), concurrent requests, SSE connection count, and pagination caps.
- **CORS**: Disabled by default, with `Host`/`Origin` validation.

## 9. Persistence

Reuses the existing storage model:
- **SQLite**: User-global database including the `workspace_id` column.
- **JSONL**: Per-session transcript files.

## 10. Implementation Status

### Completed
- [x] HTTP server (`axum`) implementing all REST endpoints
- [x] Auth middleware (Bearer token; `GET /health` unauthenticated)
- [x] Per-workspace event bridge (SSE) tolerating broadcast lag
- [x] `WorkspaceManager` with single-flight initialization
- [x] All `Session` endpoints (`create`/`get`/`follow-up`/`cancel`/`queue`/`resolve-permission`/`provide-input`/`reconcile`/`rename`/`fork`)
- [x] `GET /v1/workspaces/{ws}/bindings` binding discovery endpoint (pass-through binding selection for TUI model picker and remote clients)
- [x] `GET /v1/workspaces/{ws}/sessions/exact-title` exact-title query
- [x] `GET /v1/sessions/{id}/context` read-only usage projection, `POST /v1/sessions/{id}/compact` manual compaction, and `POST /v1/sessions/{id}/reminder` one-shot reminder slot
- [x] Asynchronous `create`/`follow-up`: returns `202` after persistence + registration, runs `Turn` in the background, and surfaces completion via SSE
- [x] `Idempotency-Key` deduplication for durable mutations indexed by `(token, key)`
- [x] Revision fencing: `cancel`/`permission`/`input` validate `Session` and `Turn` revisions, returning `409` + current revision on mismatch
- [x] `list`/`search`/`get` return real durable snapshots from the workspace engine
- [x] Server mode wired into the `latte-code` binary (`latte-code serve [--port N]`), `0600` token file, graceful shutdown
- [x] Unit tests and portable final-binary E2E covering the HTTP surface and `Session` lifecycle

### Pending
- [ ] Performance benchmarks
- [ ] Remote-access authentication (v2)

## 11. Operating Modes and Multi-Server Semantics

> This section consolidates the still-current deployment and design decisions from the original server-client-integration plan (PR #11-#14, all landed); see those PRs and git history for implementation records.

### 11.1 Three Operating Modes

1. **Embedded (default)**: The TUI and `run`/`list`/`show`/`context`/`compact`/`resume` start an in-process embedded server (random loopback port, token kept strictly in memory) and reach the engine exclusively over HTTP+SSE -- even within the same process there is no direct in-process bypass; the protocol is the boundary.
2. **Connect to standalone server**: `--server <url>`, reading the token from `$LATTE_CODE_HOME/server.token` or `--token`.
3. **Standalone server**: `latte-code serve [--port N]` (default `4096`).

### 11.2 Multi-Server Semantics (No Owner Routing in v1)

- **Shared durable state**: All servers share the same SQLite + JSONL store, so any server can read the durable state of any `Session`.
- **Live mutations must target the owner server**: Mailboxes, active cancellation, and streaming progress are process-local; connecting to server B to mutate a `Session` actively running on server A causes `queue`/`cancel`/`input` to fail (`InvalidState`).
- **New `Session` creation**: Any server can create a new `Session` (durable writes do not depend on live runtime state).
- **Live event isolation**: Each server process owns its own SSE broadcast channel; connect to the owner server to observe live events.

### 11.3 Idempotent Creation Failure Model

| Failure Scenario | Protection Mechanism |
|---|---|
| Client timeout while server stays alive | In-memory ledger replay (same `Idempotency-Key`) |
| Client timeout with in-memory ledger lost (extreme) | Client `command_id` + durable digest replay |
| Server crash after durable accept, before `202` | Hits `session_command_dedup` after restart, returning `Replayed` without restarting the provider |
| Server crash before durable accept | Retrying with the same `session_id`/`command_id` creates the original target `Session` (no side effects) |
| Same `command_id` + different payload | `422` `idempotency_mismatch` |
| Same `session_id` already exists (non-replay) | `409` Conflict |

Scope of `exactly-once`: guarantees `Session` admission `exactly-once` only (never creating duplicate sessions), not provider or `Effect` execution `exactly-once`; unconfirmed outcomes after `Started` transition to `Unknown` and require explicit reconciliation. The in-memory ledger serves solely as a fast in-process replay cache and carries no crash-correctness responsibility.

### 11.4 Embedded Server Lifecycle and Shutdown Order

- The client cancel token and server shutdown token are separate; server-side SSE handlers `select!` on the server shutdown token to actively terminate streams during shutdown.
- Shutdown order: frontend exits -> cancel/join client workers (SSE/action) -> cancel and await embedded server, confirming port release.
- No SSE replay: clients perform an immediate unconditional full resync upon every initial connection and reconnection (§5.5).

### 11.5 CLI Command Contract Decision Record

The CLI command contract previously made a direct breaking change under the early-stage exception clause in [versioned-rpc-contract.md](versioned-rpc-contract.md) §2.1: switching `run/show/list/resume` to `Session` semantics, introducing JSON envelope v2, and removing the v1 `run-id` contract along with `--allow`/`--deny`. Rationale at the time: there were no external users yet, the v1 CLI contract was incompatible with the `Session` model (`run-id` vs. `session-id`, permission decisions vs. follow-ups), and aligning directly with HTTP API semantics reduced long-term maintenance burden.

## 12. Open Questions

Resolved: default port is `4096` (`--port 0` binds an ephemeral port); SSE uses no replay buffer, establishing `resync_required` + full resync as the formal contract (see [versioned-rpc-contract.md](versioned-rpc-contract.md) §5).

Still open:

1. Workspace idle unload timeout (v2)?
2. Token rotation policy?
