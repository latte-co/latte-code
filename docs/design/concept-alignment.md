# Latte Code Conceptual Alignment

Status: **Batches 0-4 are fully implemented.** Batch 0 (documentation and dead-code cleanup), Batch 1 (`Thread → Session`, schema 13: dropping dead v1 tables, unprefixed renaming of v2 tables, upgrade compatibility bridges for idempotency digests and verification effect prefixes, and binding fingerprint compatibility), and Batch 2 (`Run → Turn`, schema 14 durable round counter `tool_round_count` + schema 15 physical graph renaming; hard wire-protocol rename with read-only compatibility for legacy data via serde aliases and legacy import) landed in PR #17; Batch 3 (`RoundId`, `EffectId`, `EffectAuthority`/`EffectView`, `ProjectKey`, `ProviderModelBinding`, `binding_version`, `session_revision`, `turn_ordinal`/`call_ordinal`, `effect_stage_marker`, `ActiveSession::SessionDraft`) and Batch 4 (three-dimensional state documentation, TUI distinction among `Permission denied` / `Cancelled` / `Last turn failed · ready`, CLI `unclassified` and `idempotency_mismatch`, and retirement of dead v1 command/envelope types while preserving the `reject_linked_turn` guard) are all implemented and guarded by contract tests.

---

## 1. Canonical Hierarchy

```
Workspace                    Filesystem root owned by a checkout or directory
  │                          (multiple Workspaces can belong to one Project = shared git common dir)
  │
  └─ Session                 Durable conversation; top-level unit visible to the user
     │                       Impl: Session / SessionId / sessions (renamed in schema 13)
     │                       Context is accumulated, compacted, and restored at this layer
     │
     ├─ Transcript           Append-only card stream; JSONL is authoritative
     │                       Impl: TranscriptPage / conversation_outbox table
     │
     └─ Turn                 One user submission and its complete Provider/Tool loop
        │                    Impl: Turn / TurnId / turns (renamed in schema 15)
        │                    Immutable once finished, chained in order by turn_ordinal
        │
        └─ Round             One assistant tool-call batch within a Turn
           │                 Impl: RoundId(u64) / ToolRound / ToolRoundPosition;
           │                 round count accumulated by durable counter tool_round_count (schema 14)
           │
           └─ Call → Effect  A single tool call and its privileged execution credential
                             Impl: ToolCall (provider side) / EffectId + EffectAuthority (engine-private) / EffectView (redacted projection)
```

Hierarchy criteria:

- **Session** is a single row shown to the user in the `/sessions` list, carrying a title, workspace, and creation timestamp. Forking creates a new `Session` and records `parent_session_id`.
- **Turn** is one "you speak, it finishes" cycle. A follow-up creates a new `Turn` within the same `Session`. `SessionLifecycle` is attached to `Session`, and is in fact a projection of the active `Turn` state.
- **Round** is a batch of tool calls produced by one provider round-trip within a `Turn`, represented by the strongly typed `RoundId(u64)`, `ToolRound`, and `ToolRoundPosition` (Assistant tool-round cards explicitly persist `"round_id"`, with legacy cards falling back compatibly to `entry.sequence`). How many `Round`s a `Turn` has completed is authoritatively recorded by the durable counter `session_turns.tool_round_count`; budget checks run only when opening yet another tool batch, and answering input requests or approving permissions never resets the counter.

## 2. Glossary

Canonical terms and their definitions. *Italics* indicate places where the current implementation name differs from the canonical term.

| Canonical Term | Definition | Current Implementation |
| --- | --- | --- |
| Workspace | A filesystem root acting as the ownership boundary of sessions | `workspace_root: String` ✓ |
| Project | Grouping of Workspaces sharing the same git common dir | `ProjectKey` / `ProjectSummary` / `SessionSummary.project_key` ✓ |
| Session | A durable conversation | `Session` / `SessionId` / `sessions` ✓ |
| Turn | One user submission within a Session and its complete execution loop | `Turn` / `TurnId` / `turns` ✓ |
| Round | One assistant tool-call batch within a Turn | `RoundId` / `ToolRound` / `ToolRoundPosition` ✓ |
| Call | A single tool call within a Round | `ToolCall` (provider side, `call_ordinal`) ✓ |
| Effect | Durable credential and lifecycle of a privileged operation | `EffectId` / `SessionEffectKind` / `EffectAuthority` (authoritative) + `EffectView` (display) ✓ |
| Transcript | Append-only card stream of a Session | `TranscriptPage` ✓ / *table name `conversation_outbox`* |
| Binding | Provider + model + fingerprints bound to a Session | `ProviderModelBinding` (model side) and `SessionProviderBinding` (with `binding_version`) ✓ |
| Lease | Execution-authority lease and fencing token | `Lease` ✓ |
| Verification | Post-mutation verification and its evidence | `Evidence` / `VerificationStatus` ✓ |
| Reconciliation | Explicit reconciliation of an `Unknown` effect | ✓ Consistent codebase-wide |

### 2.1 Disambiguated Overloaded Terms

The words below were previously reused across layers with distinct meanings. The canonical rule is: **add a layer prefix**. Batches 2-4 completed disambiguation across all of them:

| Term | Overloaded Meanings | Current Status |
| --- | --- | --- |
| `revision` | Turn revision (`SessionTurnSummary.turn_revision`) / Session snapshot revision (`session_revision`) | Unified into `turn_revision` and `session_revision` (including `SessionSnapshot`, `SessionEventEnvelope`, `ManualCompactionState::Compacted`, and SSE `session_changed`, with `#[serde(alias = "revision")]` read compatibility) ✓ |
| `sequence` | Transcript seq / snapshot seq / event seq (all three share the same source) | Kept `sequence`; dead v1 command/envelope types retired ✓ |
| `ordinal` | Turn index within a Session / Call index within a Round | Split into `SessionTurnSummary.turn_ordinal` (with `alias = "ordinal"`) and `call_ordinal` ✓ |
| `checkpoint` | v1 coordinator custom recovery payload / v2 engine-generated effect stage marker | Renamed on the v2 side to `effect_stage_marker` (`session_effect_stage_marker` / `effect_stage_marker_json`) ✓ |
| `catalog` | Session catalog / Workspace catalog / Model catalog / Command catalog | Kept with mandatory qualifiers; bare usage prohibited ✓ |
| `draft` | Session draft / preselected model / stashed input text | Unified into `ActiveSession::SessionDraft`, `pending_model_selection`, and `deferred_composer_text` ✓ |
| `failed` | HTTP layer = 500 internal error / CLI layer = non-5xx fallback | Renamed on the CLI side to `ClientError::Unclassified` (`code = "unclassified"`), and added 422 `ClientError::IdempotencyMismatch` (`code = "idempotency_mismatch"`) ✓ |

## 3. Key Decision: Renaming and Guard Retirement Must Stay Separate

**"Renaming" does not prove that legacy permission guards can be removed -- the two must be justified independently and landed separately.** Batch 2 only unified terminology without deleting any security boundary.

- A v2 turn was historically a v1 run (sharing foreign keys, reused types, state mappings, and direct revision reads). Distinguishing a "standalone v1 turn detached from any session" from a "v2 turn linked to a session" relies on a runtime check (`is_session_linked_turn`), not on distinct types.
- After a workspace-wide call-surface audit confirmed zero production callers, the public v1 direct-engine surface (`create_turn`, `apply_transition`, `acquire_lease`, `acquire_turn_lease`, `execute_tool`, `execute_process`, `execute_verification`, `subscribe`, `latte_engine::config`, etc.) was retired from the non-test compilation surface (retained only under `#[cfg(test)]` for internal unit regressions), while the internal storage layer still preserves `reject_linked_turn` (`LinkedTurnRequiresSessionCommit`) as a defense-in-depth invariant.
- Actual surviving scope of v1: v1 CLI/RPC command entrypoints, dead envelope types, and public v1 direct-engine entrypoints are all retired; the physical turn graph (`turns` table and state/event rows) and `RuntimeEvent::StateChanged` remain active -- every turn state transition still writes a `RuntimeEvent` row, upon which the session workflow directly depends.

## 4. Implementation Record for Batches 3 and 4

### Batch 3: Structural Hardening (Implemented)

1. **`RoundId(u64)` and `ToolRound`**: Assistant tool-round cards explicitly persist `"round_id"`, with legacy cards falling back compatibly to `entry.sequence`; `ToolRoundPosition` uses `call_ordinal` / `start_call_ordinal`.
2. **`EffectId` and `SessionEffectKind`**: Validated 1..=512-byte control-character-free type, uniformly parsing `session-effect:` / `session-verification:` (compatible with legacy `thread-*` prefixes).
3. **`EffectAuthority` and `EffectView`**: `EffectAuthority` lives exclusively in the engine-private `session_effect_canonical` table; the public `effects.descriptor_json` column and the transcript write only the redacted projection produced by `EffectView::from_authority`.
4. **`ProjectKey` and `ProjectSummary`**: Promoted into `latte-core`, exposing logical repository ownership across worktrees via `SessionSummary.project_key` and `EngineHandle::project_key()`.
5. **`SessionProviderBinding.binding_version`**: Eliminates ambiguity with the protocol version (`#[serde(alias = "version")]`), while idempotency creation deduplication accepts both old and new digests.
6. **`session_revision`, `turn_ordinal`, `effect_stage_marker`, and `ActiveSession`**: Completed full prefixing and disambiguation across snapshot, SSE, compaction state, and TUI model fields.

### Batch 4: State and Error Vocabulary Alignment (Implemented)

The system explicitly distinguishes three orthogonal state dimensions:

1. **Whether the session can continue (`SessionLifecycle`, durable projection)** -- `ready` means "the session can accept the next turn", not "the previous turn succeeded". When `lifecycle=ready`, the latest turn may have ended in one of three outcomes: completed, retryably failed, or permission-denied.
2. **Outcome of the latest turn (`SessionTurnSummary.status` + `failure_code`)** -- answers a different question from dimension 1: one asks "can the session continue?", the other asks "how did the last attempt end?".
3. **Process outcome of the current CLI invocation (`TerminalOutcome`, CLI-side only)** -- `classify()` synthesizes the first two dimensions into a process exit classification.

Completed in this batch:
- The TUI top bar, bottom status bar, Turn header, and `Failure` card explicitly distinguish `Permission denied`, `Cancelled`, and `Last turn failed · ready`.
- CLI `ClientError` renames unknown non-5xx errors to `Unclassified` (`code = "unclassified"`) and adds `IdempotencyMismatch` (`code = "idempotency_mismatch"`) for HTTP 422.
- Retired all dead v1 envelope and command types while keeping the `reject_linked_turn` / `LinkedTurnRequiresSessionCommit` permission guard intact.

## 5. Remaining Decision Points

### 5.1 `Conversation` Terminology Boundary (Converged)

The TUI and core state uniformly use `Session` (`ActiveSession`, `SessionDraft`, `/new` description, and unbound group heading `"Session"`), retaining `Conversation` solely in its technical sense of `conversation history` / `ConversationStore` (the underlying JSONL message-stream store).

### 5.2 Whether to Rename the `conversation_outbox` Table

This table currently serves two responsibilities: durable transcript storage and transactional outbox for flushing to JSONL; deciding whether to split the table must precede renaming it. Batch 2 already renamed the `run_id` column on this table to `turn_id`.

### 5.3 Dual Trust Levels of the Transcript Payload

Within the same `payload` field: `payload.tool_calls` is the provider continuation queue used to resume after a restart, making it authoritative; an effect descriptor must never be reconstructed from the transcript. Nothing in the type system distinguishes the two -- this is a security-boundary issue, not merely a naming issue.

### 5.4 Interaction Between `Round` and Compaction

`Round` identity depends on `transcript_entry.sequence`; any compaction scheme that alters sequence numbers or removes entries would break the `tool_round_for_call` reverse lookup. Batch 3's `RoundId` had to land before any such scheme. Schema 14's durable counter `tool_round_count` is unaffected by compaction (counting does not depend on reverse lookup), whereas looking up which `Round` a given call belongs to remains sensitive to sequence preservation. Because current compaction only appends cards and never rewrites existing sequence numbers, this tension is currently contained.

### 5.5 Boundary Between the Two `timeout_ms` Settings

- `session.provider_timeout_ms` (default 120s): wall-clock budget for each individual provider HTTP request.
- `providers.<name>.timeout_ms` (default 120s): request timeout of the provider transport client itself; **takes the `min`** with the setting above (with transparent fingerprint compatibility for sessions created under the historical 60s default).
- `verification.timeout_ms` (default 120s): bounds the execution duration of post-mutation verification commands, independent of the first two.

### 5.6 Privacy Boundary of `session_ref`

The `session_ref` sent in provider request headers is an **unsalted truncated SHA-256** of the internal `SessionId`. Its sole privacy property is not exposing the raw internal identifier to a party that does not already know the UUID; it must not be claimed to be unlinkable across Providers -- it yields the same stable value for every Provider (which is why it can be used for grouping) -- nor does it resist guessing when the UUID is known. If cross-Provider unlinkability is ever required in the future, it must be replaced with a domain-separated per-Provider HMAC.
