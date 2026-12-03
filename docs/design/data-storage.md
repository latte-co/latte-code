# Global Session and Data Storage Design

Status: **Local Session storage, current-Workspace management, and bidirectional JSONL ↔ SQLite recovery are implemented.**

The current implementation stores global SQLite control state and per-Session JSONL files under `$LATTE_CODE_HOME` (default `$HOME/.latte/latte-code`). Schemas 11-15 register stable Project/Workspace identities and Session/Turn control tables while keeping Session leases partitioned; newly created Sessions follow a two-phase `materializing` lifecycle; JSONL is the authoritative Transcript read source, supporting torn-tail line repair, rebuilding the SQLite Catalog from orphaned JSONL files, and deterministically backfilling missing `ToolResult` records from authenticated observation evidence in SQLite `effects`. Legacy workspace databases are imported idempotently while leaving source files byte-for-byte unchanged. SQLite's transactional `conversation_outbox` retains only accepted records not yet `fsync`ed to JSONL and deletes them immediately after synchronization succeeds. Discovery, search, rename, and fork within the current Workspace are implemented; cross-Workspace discovery remains target work.

## 1. Settled Decisions

| Data Category | Authoritative Store | Contract |
| --- | --- | --- |
| Session conversation content | Global, one JSONL file per Session | Append-only `user`, `assistant`, `tool`, and context records. |
| Project, Workspace, and Session metadata | Global SQLite | Current-Workspace discovery and search, Provider Binding, and lineage. |
| Turn and Effect control state | Global SQLite | Transactional Turn state, Effects, Permissions, Leases, Checkpoints, Evidence, and deduplication. |
| Draft and Provider runtime state | Process memory | Unaccepted prompts, HTTP streams, retries, cancellation, deltas, and raw Provider diagnostics. |
| Credentials | Never persisted | Only non-secret Credential References and Generations may be persisted. |

Additional settled decisions:

- Session and database state are never stored inside a Workspace directory.
- Session files are bucketed by Workspace, never partitioned by date hierarchy.
- JSONL is the sole replay source for conversation content; SQLite does not duplicate the Transcript.
- Neither a permanent Transcript Outbox nor a durable Provider Attempt table is introduced.
- Once a prompt is accepted, a Provider startup failure is a Session fact; only a bounded, redacted Failure card is persisted, never Credentials or raw Provider diagnostics.
- Provider streaming deltas are transient; only complete Provider outcomes qualify for persistence.

## 2. Terminology

- **Project** represents logical repository identity; multiple Git worktrees may share one Project.
- **Workspace** represents a physical checkout or non-Git working directory.
- **Session** represents a user-visible conversation identified by `SessionId`.
- **Turn** represents one user submission and its Provider/Tool continuation loop. (Prior to the schema 15 rename, the type and table were named `Run` / `runs`.)
- **Effect** represents an operation governed by `latte-engine` that may mutate or observe external state.
- **Draft** represents an in-memory-only new Session or follow-up that has not yet passed local validation and reached the durable commit point.

## 3. Global Storage Home

`LATTE_CODE_HOME` overrides the product data home. The default path is:

```text
~/.latte/latte-code/
```

Target directory layout:

```text
~/.latte/
├── latte-code.jsonc
└── latte-code/
    ├── state.db
    └── sessions/
        ├── Users-bytedance-projects-latte-co-latte-code-a13f8c2d/
        │   ├── <session-id>.jsonl
        │   └── <session-id>.jsonl
        └── Users-bytedance-projects-codeagent-92b11d04/
            └── <session-id>.jsonl
```

Windows uses the same home-relative contract resolved against the user home directory. The application must never create databases or Session directories inside a Workspace.

Workspace configuration may still govern project behavior, but cannot control the global storage location. Workspace-level `database.path` continues to be accepted strictly for migration compatibility, is ignored for active storage, and must never redirect user history. Only the process environment or trusted user configuration may select the storage home.

## 4. Workspace Storage Key

Session bucket names are derived from the canonical Workspace root:

1. Resolve and normalize the canonical root and path separators.
2. Normalize Unicode consistently across platforms.
3. Replace unsafe characters and path separators with `-`.
4. Cap the human-readable prefix length.
5. Append a short SHA-256 digest of the canonical root.

The digest prevents collisions such as `/a/b-c` versus `/a-b/c` after text sanitization. The resulting `storage_key` is stored in SQLite; Workspace configuration must never supply a bucket directory name directly.

Each Git worktree has its own independent Workspace bucket while pointing to the same Project. Moving or deleting a Workspace neither moves nor deletes existing Session files. A moved path registers as a distinct Workspace record, and legacy Sessions may later be rebound explicitly.

## 5. Global SQLite Responsibilities

The global database comprises two logical areas, neither of which stores a replayable full conversation Transcript.

### 5.1 Catalog

The Catalog holds the following logical schema:

```text
projects
  project_id
  vcs_identity
  display_name
  created_at_ms
  updated_at_ms

workspaces
  workspace_id
  project_id
  canonical_root
  storage_key
  git_common_dir
  branch
  first_seen_at_ms
  last_seen_at_ms

sessions
  session_id
  project_id
  workspace_id
  content_path
  content_format
  title
  preview
  lifecycle
  provider_binding_json
  latest_turn_id
  forked_from_session_id
  forked_from_seq
  last_content_seq
  last_content_bytes
  created_at_ms
  updated_at_ms
```

`last_content_seq` and `last_content_bytes` are repairable caches. Whenever they diverge from the file on disk, JSONL is authoritative.

Provider Binding retains the complete non-secret semantic binding required for resume validation: Provider name/type, protocol, model, configuration and tool fingerprints, alias, credential reference, data scope, and credential generation. It never contains a credential value.

### 5.2 Engine Control Plane

SQLite remains the authoritative store for:

- Turn state and revision.
- The current active Turn of each Session.
- Effect declarations, engine-private exact descriptors, attempts, and observations.
- Pending permissions and non-secret input requests.
- Runtime checkpoints and verification evidence.
- Command and source-key deduplication.
- Lease ownership and fencing tokens.

These records are not conversation content. Moving them into JSONL would forfeit the transactional and compare-and-swap guarantees required to prevent duplicate external Effect execution or misreported outcomes.

## 6. Per-Session Ownership

The configured database uses scoped runtime leases:

```text
runtime_lease
  scope (primary key: runtime or session:<session-id>)
  owner
  fencing_token
  expires_at_ms
```

Direct Turns unlinked from any Session (formerly called legacy headless runs) share the `runtime` scope; distinct Sessions use distinct scopes and can therefore run concurrently. A Session has at most one live engine owner and one JSONL writer at a time. Re-acquiring an expired lease must advance the globally monotonic fencing token. A stale owner cannot start or observe Effects and must close its Session writer upon losing ownership.

When a durable `WaitingPermission` or `WaitingInput` operation returns normally, it zeroes out the lease token on the associated Turn and active row within the same transaction before deleting the lease row. A zero token denotes safe quiescence: startup recovery preserves that parked child, and a subsequent coordinator must acquire a fresh global fencing epoch before writing. Missing a live lease while still holding a non-zero token indicates abnormal owner loss and triggers conservative `Interrupted` / `Unknown` recovery. When the user explicitly allows a `Prepared` Effect in a new epoch, the engine re-validates the private canonical descriptor and atomically rebinds the single-use permission capability together with the operation digest to the new epoch before entering `Started`.

## 7. JSONL Contract

The first line is a minimal self-describing header, not a duplicate of the Session Catalog:

```json
{"record":"session","format_version":1,"session_id":"019...","workspace_id":"019...","created_at_ms":1780000000000}
```

Subsequent lines append conversation records strictly in order:

```json
{"record":"message","entry_id":"019...","seq":1,"turn_id":"019...","created_at_ms":1780000000001,"role":"user","content":"Fix the failing test"}
{"record":"message","entry_id":"019...","seq":2,"turn_id":"019...","created_at_ms":1780000000100,"role":"assistant","content":"I will inspect it first.","finish_reason":"stop","usage":{"input_tokens":100,"output_tokens":20,"cache_read_tokens":0}}
```

Replayable records remain intentionally compact:

- `message` with role `system`, `user`, `assistant`, or `tool`.
- Complete assistant tool-call envelopes.
- Tool results correlated via `tool_call_id`.
- `context_checkpoint` and `compaction_summary`.

Every entry carries a stable `entry_id`, monotonically increasing `seq`, optional `turn_id`, and bounded content. Legacy files written prior to schema 15 used the key name `run_id`, which is accepted as a read-only fallback when reading. Provider-generated IDs must satisfy the existing safe opaque-ID grammar before being written.

JSONL never contains:

- Provider configuration, credential, model startup, HTTP, transport, timeout, or retry-exhaustion raw errors.
- `Authorization` headers, API keys, or raw credential values.
- Provider stream handles, cancellation tokens, timers, or partial deltas.
- Engine-private executable Effect descriptors.
- Partially assembled assistant messages.

Normal writes are strictly append-only. The single writer writes complete lines at semantic boundaries and calls `sync_data`, rather than syncing on every streaming delta. Crash repair may truncate a single torn trailing line back to the last complete newline; all other in-place history rewrites are forbidden.

## 8. Draft and Materialization Lifecycle

### 8.1 New Session

A new prompt starts as an in-memory Draft:

```text
Prompt
→ Validate non-secret Provider Binding
→ Persist Session, child Turn, and User card
→ Start child under that Session lease
→ Resolve Credential Reference in memory
→ Construct Provider
→ Issue first Provider request
```

Validation or storage failures prior to durable creation leave behind neither a Session nor a Turn and preserve the Draft intact. Post-creation configuration, credential, model, authentication, transport, timeout, or other Provider startup failures terminate that child Turn with a bounded, redacted Failure card; the User card is neither deleted nor copied back into the composer. Provider construction failures are retryable: the Session returns to `Ready`, and a subsequent submission creates a new immutable child Turn. Raw Provider diagnostics and credential values remain strictly in-process.

The durable commit point is the moment a validated user submission is accepted, prior to Provider construction and network I/O. The application performs:

1. Insert a non-discoverable `materializing` Session metadata row.
2. Write and sync the JSONL header and user message.
3. Create durable child Turn and control state.
4. Mark the Session discoverable in the `Running` state.

Complete assistant messages, tool-call envelopes, input requests, or redacted failures are appended only after this durable commit boundary.

At startup, `materializing` rows without a valid file are deleted, whereas rows backed by a valid self-describing file have their Catalog metadata repaired. An already accepted Session must never be deleted because Provider startup failed.

### 8.2 Follow-up

Follow-ups enforce the exact same boundary: validate first, then atomically append the User card and create the child Turn before constructing the Provider. A Provider construction failure appends a retryable Failure card; previously completed child Turns remain immutable, and the Session returns to `Ready` to accept the next follow-up. A Provider request failure occurring after durable tool work preserves the existing `Failed`, `Interrupted`, or `ReconciliationRequired` control state. Only bounded, redacted display text may be persisted.

## 9. Effect Ordering

A complete Provider tool-call outcome follows this exact sequence:

```text
Append and sync Assistant tool-call message
→ SQLite Prepare Effect
→ Handle Permission if required
→ SQLite Started
→ Execute Effect
→ SQLite Observed or Unknown
→ Append and sync Tool Result
```

Recovery semantics for each crash point in this sequence:

| Crash Point | Required Outcome |
| --- | --- |
| Before tool-call message | Neither Session content nor Effect exists. |
| After tool-call append, before `Prepared` | Tool call is recorded, and is provably unexecuted. |
| After `Prepared`, before `Started` | Effect terminates in an unstarted state. |
| After `Started`, before observation | Effect becomes `Unknown` and requires reconciliation. |
| After observation, before tool-result append | Reconstruct and append a provider-safe result from the SQLite observation. |
| After tool-result append | Resume normally from JSONL. |

Exact executable descriptors remain exclusively inside engine-private SQLite tables. JSONL stores only bounded, redacted representations suitable for Provider history. A JSONL append failure prior to `Started` aborts execution; an append failure after Effect observation halts the Turn without retrying the Effect, and recovery repairs the missing Tool Result from the authoritative observation.

## 10. Reads and Projections

- Session discovery and search within the current Workspace query SQLite only. Project and Workspace registration remain global storage metadata rather than a cross-Workspace TUI discovery scope.
- Opening a Session loads a bounded JSONL tail alongside the current SQLite control projection.
- Provider history is reconstructed exclusively from JSONL conversation records, starting at the latest usable context checkpoint.
- The TUI projection merges JSONL messages, SQLite Effect/Permission state, and transient in-memory Provider progress.
- Event gaps or reconnects reload this composite projection; JSONL-backed Sessions do not need a second durable transcript event table.

Compaction only appends `context_checkpoint` or `compaction_summary` records and never deletes or rewrites earlier lines.

## 11. Session Operations

- **Fork** creates an independent new file in the target Workspace bucket, copies content up through the selected sequence number, and records `forked_from_session_id` and `forked_from_seq` in SQLite.
- **Missing or moved Workspace** never deletes history. When the original path is unavailable, a future explicit rebinding flow is required; the current TUI does not surface Sessions belonging to other Workspaces.

## 12. Security and Bounds

- The product home and Workspace buckets enforce user-only directory permissions, and Session files enforce user-only file permissions.
- All data crossing into JSONL or public SQLite projections must undergo redaction and validation first.
- Exact executable inputs remain strictly behind the engine-private boundary.
- If large binary attachments are supported in the future, they must be stored outside JSONL by content digest, leaving only bounded references inside JSONL.
- Line size, tool results, context checkpoints, scans, and tail repair must all be bounded.
- A Workspace can neither redirect global storage nor supply its own storage bucket name.

## 13. Migration

> Note: This section uses the naming in effect when the migration was authored (`threads_v2` / `runs` / `Run`). Schema 13 renamed the v2 tables to `sessions` / `session_turns` and peers, and schema 15 further renamed the physical graph `runs` to `turns` and the domain type `Run` to `Turn`; legacy names survive only inside migration SQL, legacy import, and read-only compatibility paths.

Migration from legacy per-Workspace databases must be incremental and idempotent:

1. Resolve the global product home and initialize the global schema.
2. Detect legacy `.latte/latte-code.db` when opening a Workspace.
3. Import Project, Workspace, Session, Turn (named `Run` at migration time), and Effect metadata into the global database.
4. Export `thread_transcript_v2` content into the Workspace JSONL bucket while preserving ordering, IDs, redaction, and lineage.
5. Record an import fingerprint to prevent duplicate Sessions or Effects on retry.
6. Leave the legacy database untouched until the user explicitly cleans it up.

New Sessions use `jsonl_v1`. During rolling migration, pre-existing SQLite Sessions remain readable or migrate through an explicit flow; legacy tables are never dropped silently. Once the global storage contract is active, Workspace-level `database.path` may still be parsed for migration compatibility, but is otherwise ignored.

## 14. Required Verification Scenarios

Before completion, UTs and final-binary E2Es must at minimum prove:

- Provider startup failure preserves the accepted User card and appends a bounded Failure card without duplicating the prompt or restoring it to the composer.
- Neither credential values nor raw Provider diagnostics appear in SQLite, JSONL, or persistent application logs.
- No Latte Code database or Session file is created inside the Workspace.
- Two Workspaces share the global database while writing to distinct Session buckets.
- Two distinct Sessions run concurrently, while two writers targeting the same Session are fenced.
- JSONL tail repair removes at most a single torn trailing line.
- Follow-up failure appends one immutable failed child Turn while preserving all earlier child Turns; retryable configuration failures leave the Session open to subsequent follow-ups.
- A `Started` Effect transitions to `Unknown` after a crash or lease loss.
- An observed Effect missing its JSONL Tool Result is repaired without re-executing the Effect.
- Fork and idempotent legacy import preserve both history and lineage.

These scenarios remain subject to the repository's independent coverage gates: UT >= 95%, final-binary E2E >= 90%, and all-target >= 90%.

## 15. Current Implementation Status

Latte Code resolves an absolute `LATTE_CODE_HOME` path defaulting to `$HOME/.latte/latte-code`; global control state lives in `state.db`, and conversation files live under `sessions/<workspace-storage-key>/`. A resolved `database.path` is used solely to locate and idempotently import a legacy per-workspace database and can never redirect new state.

Migration 9 adds bounded, redacted `title` and canonical `workspace_root` columns to v2 Session metadata. Catalog queries never deserialize transcript rows. The TUI filters Sessions by the current canonical Workspace, resumes the most recent match on startup, creates transient drafts on `/new`, and offers explicit selection through `/sessions` and `/resume`.
When upgrading a v8 database, legacy Session rows may be claimed only if the database physically resides inside the current canonical Workspace; the migration backfills Workspace and title within the schema transaction. If an external or shared v8 database contains unattributable Session rows, migration returns an explicit error rather than silently assigning them to the caller's Workspace.

Migration 10 replaces the singleton runtime lease with scoped lease rows. Legacy headless runs continue using the `runtime` scope, whereas v2 Sessions each use an independent `session:<session-id>` scope. Every acquisition uses a distinct coordinator owner, rejecting a second coordinator on the same Session while permitting distinct Sessions to run concurrently; the runtime releases its lease when an operation returns, allowing durable input/permission waits to enter writerless safe quiescence instead of being misclassified as orphaned runs. Fencing tokens remain globally monotonic, so per-Session concurrency does not weaken restart-recovery guarantees.
If a Session lease is released while its child Turn is still active, that indicates abnormal coordinator exit: the same release transaction interrupts the child Turn first, marks any `Started` Effects as `Unknown` requiring reconciliation, and only then deletes the lease. Consequently, the TUI exits a stale leaseless `Running` projection immediately without waiting for a process restart.

A new conversation stays purely in-process only during local prompt and non-secret Binding validation. Once accepted, the TUI persists the `threads_v2` row, linked `Run`, user transcript entry, exact lease token, and durable `Start` event in a single transaction before resolving credentials or constructing the Provider; a `Running` Session with a zero token is never committed between creation and start. Missing credentials or Provider construction failures append a secret-free, retryable Failure card and return the Session to `Ready`, leaving the composer empty and open for further input. Syntactically invalid Bindings or storage failures prior to the durable commit boundary still restore the Draft.
An outbound Provider request that encounters an HTTP, authentication, transport, timeout, or model-selection failure follows the exact same retryable child-failure path: the accepted User card and redacted Failure remain durable, and a subsequent follow-up creates a new child Turn. Malformed successful responses and unsafe Provider IDs remain terminal protocol failures.
The TUI reconciles composer submissions exclusively against redacted User cards originating from the new-Session / follow-up commit path; an input-request answer with identical text cannot falsely acknowledge it. Input answers carry a distinct submission identity bound to the Session, Turn, and request ID. While an input request owns the editor, `Shift+Enter` always inserts a newline; after a command failure, the input value is restored only if the authoritative snapshot proves the exact Input card was not committed. Ordinary submissions against a terminal Session do not consume the composer draft; if the active child Turn finishes before a queued follow-up commits, that draft is restored.

Model selection is a Session Binding transition, not an editor preference. Only a `Ready` Session with no active child Turn may switch models under an exact `session:<session-id>` lease and expected revision. That transaction replaces the complete non-secret Provider Binding, appends a bounded `System` card, and emits `BindingChanged`. The TUI blocks racing follow-ups until the refreshed snapshot reflects the selected Provider and model. This transition does not resolve Provider credentials; Provider construction and any redacted failure belong to the next durably accepted child Turn.

Migration 11 registers Project and Workspace rows: linked worktrees group under a stable Git common-directory Project identity while retaining distinct Workspace storage keys. Session JSONL uses a self-describing header and bounded append-only entries, validates monotonic identity, rejects symlink targets, syncs accepted records, and repairs at most a single torn trailing line. Public transcript reads come from JSONL; SQLite `conversation_outbox` holds only transactional records not yet synced to JSONL and deletes them immediately after sync. Legacy import fingerprints source files, rejects foreign Workspace rows and ID collisions, leaves source files untouched, skips live leases, restores control state, and materializes imported conversations as JSONL. Engine startup reconciliation (`reconcile_startup_conversations`) completes the bidirectional loop:
1. Creating a new Session writes a `materializing` row first and syncs the initial JSONL record before atomically activating the Session and publishing events; if the process crashes prior to activation, the next startup automatically promotes or cleans up the dangling row depending on whether the initial User record reached disk.
2. When `state.db` is lost while valid `<session-id>.jsonl` files remain under `$LATTE_CODE_HOME/sessions/<storage_key>/`, a two-pass scan skips 0-byte files, rejects symlinks, truncates torn trailing lines, and rebuilds `sessions`, `turns`, `turn_read_model`, `turn_baselines`, `session_turns` (including `tool_round_count`), `parent_session_id` fork lineage, and `effects`; calls that logged `"tool started"` with no corresponding observation outcome are marked `Unknown` with `ReconciliationRequired` rather than guessing execution succeeded; reconstructed Bindings mark credentials unbound (`credential_generation = 0`) so read-only inspection works immediately while resuming requires explicitly rebinding a configured model via `/model`.
3. When SQLite `effects` has recorded `observed_success` / `observed_failed` carrying authenticated `post_evidence_json["result"]` while the corresponding `.jsonl` file is missing that `tool_result` record, startup deterministically backfills `ToolResult` into JSONL and advances `last_seq` without re-executing any tool or reading the private `session_effect_canonical` table.
TUI discovery and search remain scoped to the current Workspace; cross-Workspace UI discovery is not yet implemented.

UTs cover global home resolution, migrations through the current schema (15), worktree-aware Catalog identity, scoped lease authority, two-phase `materializing` creation, JSONL tail repair, orphaned-JSONL Catalog reconstruction, idempotent repair of missing observed `ToolResult` entries, idempotent legacy import, and durable retryable Provider failures. Final-binary E2Es cover global state/JSONL creation, rebuilding from orphaned JSONL after deleting `state.db` and resuming after model rebinding, repairing missing `ToolResult` entries without re-running tools, fail-closed symlink rejection, legacy database import with unchanged source files, `/resume`, `/new`, multi-turn follow-ups, and queued multi-line Turns in the TUI.

## 16. Delivery Phases

1. Add the global product home, Workspace storage key, global Catalog, and per-Session leases.
2. Introduce Draft validation and the durable new-Session / follow-up acceptance boundary so Provider startup failures become visible, retryable child failures.
3. Add bounded JSONL writer, reader, tail repair, checkpoints, and composite projections.
4. Integrate the existing fenced Effect lifecycle with JSONL tool-call / tool-result ordering.
5. Add legacy import, current-Workspace Session discovery, rename, and fork.
