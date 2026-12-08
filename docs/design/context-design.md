# Context Architecture and Context Management Strategy

Status: **v1.1 implemented** (layered model, `SummarizeOnDiscard` strategy, data-driven strategy selector, proactive watermark, deterministic elision layer, token estimation, read-only usage projection, TUI status-bar meter, `<repository-context>` prefix anchoring, and summary-request hot-prefix reuse `reuse_prefix`); cross-model handoff marked v2 in this document is not yet implemented.
Date: 2026-09-13 (updated 2026-09-17 with TUI status bar)
Related: [Harness Profile Design](harness-profile.md) -- the strategy selector is a component of `HarnessProfile`

---

## 1. Problem Statement

Every provider request must answer the same question: **what should this model see right now?** Before this question was formulated systematically, the answers were scattered across the implementation: the byte cap on repository context, the newest-first loop over the history window, and compaction trigger conditions -- each individually sound, yet lacking a single document defining their hierarchy, priorities, and evolution boundaries. This document locks those contracts down; any new context-related capability (strategies, memory, visibility) must fit into this framework rather than bypass it.

## 2. Layered Model

A request's context consists of four layers, each with its own authority, budget, and supersession rules:

```
┌─ L0 transient  Transient progress (spinner/streaming/mailbox)
│    Authority: in-process; never enters provider requests, never persisted
│
├─ L1 static     Static layer: system prompt (profile slot) + repository context
│    Authority: profile + workspace files (AGENTS.md, focus manifest)
│    Budget: context_cap_bytes (hard byte cap); rebuilt per request with path-containment validation
│
├─ L2 history    History layer: sequence of user segments scanned from the transcript
│    Authority: per-Session JSONL (append-only)
│    Budget: max_request_bytes / max_input_bytes / reserved_output_bytes
│
└─ L3 derived    Derived layer: summary over superseded L2 ranges (CompactSummary card)
     Authority: also JSONL -- once persisted, derived output becomes authoritative data
     Budget: max_summary_source_bytes bounds summary input; output is validated under the L2 budget
```

Three invariants hold across every layer:

1. **Byte authority**: Every hard boundary (rejection, truncation, window admission) is enforced to the exact byte and is fail-closed; token counts are estimates used exclusively for policy decisions and display, and never enter fail-closed checks.
2. **Single JSONL authority**: Both L2 and L3 take JSONL as the source of truth. Once written, a derived artifact (summary) is just as authoritative as any other card -- replay reproduces the exact same bytes, establishing determinism at the byte level.
3. **Redaction boundary**: All text entering L1/L2/L3 passes through `redact_session_text` at the write boundary; summary text produced on the request side (provider output) is redacted again before entering L3.

## 3. History Selection and Supersession

### 3.1 Retention Priority (Normative)

Order of importance for historical content (mandatory for the summarization prompt and future strategies):

1. User goals and course corrections to those goals
2. Decisions already made and their rationale
3. Verification evidence (commands, outcomes, failure reasons)
4. Key findings from tool results (paths, conclusions, errors)
5. Procedural narration and small talk (first to discard)

A recency window does not guarantee this ordering -- it is merely v1's **selection policy**, not a value judgment. The summarization prompt (`agent.summarize` slot) is authored explicitly according to this priority order.

### 3.2 Segment Boundary Semantics

A `User` card opens a segment; `Assistant` and `ToolResult` cards append to the current segment; `ToolCall`, `Permission`, `Input`, `Failure`, `Completion`, and `System` cards produce no provider messages (except a `Failure` card with `provider_tool_round_aborted=permission_denied`, which synthesizes a denial result); **a `CompactSummary` card is a boundary**: by position, it supersedes every preceding segment and participates in subsequent windows as a user segment in its own right. Enforcement is governed by **position**, not payload: `superseded_through_sequence` in the card payload is an audit watermark recorded at generation time (capturing the latest superseded sequence known at that moment), and window trimming does not read it -- this distinction is intentional to avoid ambiguity between thinking trimming is watermark-based while actually trimming by position. Consequently, the summary source must include all superseded text preceding the card's landing position -- including the prompt that triggered the current request (because the card is flushed after the turn-start transaction, landing after the current `User` card).

### 3.3 Strategy Selector: Data, Not Behavior

A context management strategy is the combination of a **selection algorithm + supersession algorithm**. Following the foundational `HarnessProfile` principle (data, not behavior; see Harness Profile Design §3), strategies are expressed as a **data-driven selector**:

```rust
/// latte-core::CompactionStrategy (data-driven strategy selector)
pub enum CompactionStrategy {
    /// Disabled: window eviction silently supersedes older segments (pre-v1 behavior).
    Off,
    /// Reactive summarization when window eviction occurs; proactive summarization
    /// when estimated usage reaches trigger_ratio; also compacts proactively between
    /// tool rounds at the same threshold (see §4).
    SummarizeOnDiscard,
    /// First replaces older tool results in the superseded prefix with a deterministic
    /// skeleton layer (no provider call); falls back to the summary layer only if the
    /// skeleton layer is insufficient to heal eviction or the watermark. When the
    /// provider rejects a request with context-overflow, the same mechanism provides
    /// once-per-turn forced recovery (see §4.6).
    ElideToolResultsThenSummarize,
}
```

The turn loop `match`es on the selector to run the corresponding algorithm; the profile carries the selector plus its parameters (`trigger_ratio` / `retain_ratio` / `max_summary_source_bytes` / prompt slots), so that:

- It can be snapshotted wholesale into session records, versioned, and used as contract-test fixtures;
- Adding a new strategy = adding a new enum variant + a new branch in the loop, keeping the profile schema backward-compatible (minor evolution);
- Trait-object injection is forbidden -- strategy implementations never enter the profile, preventing the privilege ceiling from being bypassed.

## 4. Strategy: SummarizeOnDiscard (Reactive + Proactive, Implemented)

**Two trigger shapes share a single planner:**

- **Reactive**: When newest-first exact-byte fitting cannot hold all history, the evicted older prefix must be compacted -- otherwise it would be silently lost. The boundary equals the fitting retention boundary.
- **Proactive**: When fitting evicts zero segments, yet estimated usage reaches `trigger_ratio` (default 90%), compaction runs proactively before hitting the wall. The retained suffix is accumulated by **whole segments** from newest to oldest up to `retain_ratio` (default 20% of budget, configurable `1..=80`); tool-call/result pairs are therefore never split apart, and an in-progress turn segment is retained intact.

**There are two trigger points:**

1. **Pre-turn** (`prepare_history`): when building the window for a new follow-up or input continuation;
2. **Between tool rounds** (inside the `run_provider_turn` loop): after a batch of tools has finished executing and its results are persisted, before issuing the next provider request. Once compaction succeeds, messages are re-projected from the post-flush snapshot containing the summary card rather than continuing with the in-memory slice -- because the active turn forms an intact retained suffix, pairing between assistant tool calls and tool results remains ordered after reconstruction.

**Verbatim retention of recent history:** The `CompactSummary` card payload records `retain_from_sequence` (the sequence number of the first card in the oldest segment of the retained suffix). During subsequent window projection, the summary message comes first, and segments at or after that sequence are replayed **verbatim** (in JSONL the card is appended at the tail, so raw file order alone cannot express "summary first, verbatim tail second"; the payload boundary reconstructs it). Legacy cards lacking this field keep their original "supersede everything" semantics; when the boundary is `None` (no retained segments exist other than the new prompt), the new prompt text is explicitly folded into the summary source (§3.2). Prior summary segments never enter the retained suffix; instead they are merged into the new summary -- the summarize prompt explicitly instructs merging the prior checkpoint and dropping stale facts.

**Execution:** Using the `agent.summarize` slot as `system` and bounded plain text of the superseded range as `user`, the runtime issues a constrained provider request (no tools, with the same timeout and cancellation behavior as regular requests); the resulting summary is redacted and persisted as a `CompactSummary` card (appended immediately after the turn-start commit on the pre-turn path, or appended with a `:round:N` source key on the inter-round path).

**Degradation and circuit breaker:** If the summary request fails, returns an empty reply, or causes the reconstructed request to exceed budget → fall back to pure window eviction and persist a `System` audit card without blocking the turn. After 3 consecutive failures, no further summarization is attempted for that session within the current process (falling back to silent eviction); restarting the process resets the counter, and a single success also resets it. Circuit-breaker state is in-process and never written to JSONL: failures are typically transient (summarizer unavailability or credential issues), and audit cards already preserve the full record.

Known determinism tension: summarization is lossy and non-deterministic, yet its output is persisted into the authoritative JSONL stream. Byte-level replay determinism is unaffected (the exact card bytes are replayed); semantic fidelity depends on the summarizer model, which is an accepted design trade-off rather than a defect.

## 4.5 Read-Only Usage Projection (Implemented)

"How full will the next request for this session be right now?" is a read-only derived query answered by `latte_core::ContextUsage` (pure data, serializable, `deny_unknown_fields`) and exposed at `GET /v1/sessions/{session_id}/context`:

- Byte fields are exact: `request_budget_bytes` (using the same formula as the window fitter: `min(max_request_bytes, max_input_bytes - reserved_output_bytes)`), `used_bytes` (`system` + wire bytes of fitted retained history segments), `remaining_bytes` (saturating subtraction), and `context_cap_bytes`;
- Token fields are estimates: ceiling division by the profile's `TokenEstimateParams.bytes_per_token`, serving only display and future proactive triggering, and never entering fail-closed checks;
- `discarded_segments`: number of oldest segments that newest-first fitting would evict under the current history -- i.e., the range that the next compaction would supersede;
- `compaction_strategy` / `trigger_ratio` / `proactive_compaction_due`: resolved strategy state. Whether compaction is due is decided by cross-multiplied integer comparison over estimated tokens (`used*100 >= budget*trigger_ratio`), and can only be true when the strategy is not `Off` -- the turn loop triggers proactive compaction pre-turn and between tool rounds using the exact same predicate (§4), whereas the projection endpoint itself is strictly read-only and never triggers compaction.

The projection excludes any future prompt: all history segments are fitted as "evictable", so if even the newest history segment does not fit, `used` contains only `system`, `discarded_segments` counts every segment, and the projection itself returns without error; hard errors (refusing to build a window when the current non-evictable prompt exceeds budget) remain the exclusive responsibility of the turn construction path. Computing the projection performs no provider I/O and mutates no state. Usage is excluded from the authoritative `SessionSnapshot`: it is a derived value of the profile and snapshot that varies with profile resolution, not authoritative JSONL state.

**TUI status-bar consumption (implemented).** When a session is opened, the terminal fetches this projection best-effort on the same beat as authoritative snapshot reloads (`SessionProjectionClient::context_usage`, refreshed on `SessionOpened` / `RefreshSnapshots`, silently retaining the prior value on error) and renders a read-only meter on the second line of the session header: exact byte fill percentage and estimated `used/budget tokens`; when `discarded_segments > 0` it shows `"older segment(s) omitted"` in amber, and when `proactive_compaction_due` is set it shows `"compaction due"` in bold amber. The meter is keyed by `session_id` so late-arriving projections from another session never render cross-talk; narrow terminals (two-line header) and the idle welcome screen omit it. The TUI introduces no new write path for this, and the projection is never treated as an authoritative source.

## 4.6 Deterministic Elision Layer and Provider-Overflow Recovery (ElideToolResultsThenSummarize, Implemented)

**Layer 1: Deterministic skeleton (zero provider calls).** For every older tool result in the superseded prefix, its `Tool` message keeps `role`, tool name, and `tool_call_id` (preserving provider syntactic pairing between assistant tool calls and results), while its content is replaced with a secret-free skeleton:

```
[elided tool result: tool=<name>, original_bytes=<n>, status=ok|error(, truncated)]
```

- The skeleton contains only the tool name, **byte length**, and status; `error` status is determined solely by the presence of the `error` key in the result payload, and the error text itself is never echoed (preventing sensitive fragments inside error messages from leaking back);
- Plain-text summary source for the segment mirrors the exact same replacement, so even when falling back to the summary layer, the summarizer reads skeletons rather than full tool dumps;
- The transformation is idempotent: re-projecting an already skeletal result yields the identical skeleton.

**Shared planner with the summary layer.** Once reactive eviction or the proactive watermark determines a boundary, the elision layer runs first:

- Reactive: if newest-first re-fitting after elision fits every segment → healed;
- Proactive: if estimated usage after elision drops below `trigger_ratio` → healed;
- If healed and `enforce_budget` passes → send the request directly using the `Elided` projection, **issuing zero summary requests and spending zero model tokens**; if not healed → feed the elided view into §4's summary layer with unchanged circuit-breaker and degradation semantics.

**Auditing and immutability.** Each elision appends a `tool_result_elision` card (append-only, with source keys distinguishing trigger points: turn start, `:input`, and `:round:N` forced recovery) whose payload carries `tool_result_sequences`; its audit text records the count of elided results. At projection time, unioning all such cards produces a globally monotonic set of elided sequence numbers. The card itself never becomes a provider message; **the full original text remains intact in JSONL**, and elision happens solely in the model-visible projection layer.

**Provider context-overflow: once-per-turn forced recovery.** When a provider rejects a request with HTTP 400/413/422 and the response body matches either structured signals (`error.code` / `error.type` equal to `context_length_exceeded`, `string_above_max_length`, `prompt_too_long`, `InvalidParameter.TotalTokens`, etc.) or plain-text markers (`"maximum context length"`, `"context window"`, `"max_model_len"`, `"input_tokens"`, localized gateway overflow markers, etc.), it is classified as a typed `ProviderError::ContextOverflow`, distinct from generic HTTP errors. Summarization requests use `Provider::complete_text_only` (`tool_choice: "none"` and thinking disabled on Anthropic) with a single tool-free bounded-source fallback if a warm-prefix call fails to return text, and completed prior turns drop raw `reasoning_content` on replay while preserving in-turn tool-continuation reasoning. Upon receiving `ContextOverflow`, the turn loop executes:

1. If the current turn has not yet spent its recovery budget → bypass watermark gates and force one shrinkage pass (running the elision layer first, or going straight to the summary layer under a summarize-only strategy);
2. Retry the same turn **only** if the snapshot revision advances (shrinkage was durably persisted) **and** the rebuilt request is strictly shorter **and** passes exact byte-budget validation;
3. If overflow occurs again after retry (or shrinkage yields no net reduction) → follow the standard error path, concluding the turn as a retryable failure while keeping the session usable.

Known limitations and inter-round boundaries:

- **The summary layer never supersedes an open turn**: model summarization summarizes only completed history; when the only movable content belongs to the active turn, `retain_from` is `None` (aside from the pre-turn path where an open prompt folds into the summary source), and the mid-turn summary layer immediately returns "no shrinkage", never orphaning an active tool loop.
- **Between rounds, deterministic elision may target batches just completed within the active turn**: between two provider requests, skeletonizing the batch of tool results that just completed in the current round is a valid heal -- and the sole shrinkage target available to forced overflow recovery when no older history exists. Syntactic pairing between assistant tool calls and results stays intact (messages are not deleted; IDs and names are preserved), full verbatim results remain in JSONL while only the projection is skeletonized, and this boundary likewise writes a `:round:N` audit card. What remains forbidden is eliding inside an unclosed tool batch (which would split an in-flight pair).
- If overflow occurs when the supersedable history range is empty (for example, the very first prompt itself exceeds the context limit with zero tool results), recovery has nothing to shrink, issues no rebuilt request, and concludes as a retryable failure while keeping the session usable.

## 4.7 Manual `/compact` (Idle-Only, Implemented)

Explicit manual compaction reuses the exact same layers and cards, differing only in trigger eligibility and failure semantics:

- **Endpoint / CLI / TUI**: `POST /v1/sessions/{id}/compact`, `latte-code compact <session-id>`, and TUI `/compact` (plus the `Ctrl+P` command palette), taking no parameters and no request body; upon completion, the TUI refreshes both the authoritative snapshot and the status-bar `ContextUsage` meter.
- **Idle-only (fail-closed)**: Executable only on an idle continuable session (`Ready`, `Interrupted`, or explicitly `Reconciled`) with no active runner; `running` / `waiting_permission` / `waiting_input` and uncontinuable terminal states uniformly return 409. Persisting compaction cards goes through a dedicated storage gate: only the `compact_summary` and `tool_result_elision` kinds are permitted, they may attach only to the session's **latest turn**, and they remain governed by session-revision CAS and lease fencing -- completed turns never accept arbitrary transcript writes. If a concurrent follow-up races ahead, CAS fails and maps to 409 so the client refetches and retries.
- **Forced even below the watermark (including short sessions)**: There is no "eviction" concept here; the boundary first checks §4's whole-segment `retain_ratio` suffix rule, and when total history is still below `retain_ratio` (or only an earlier summary sits ahead of `retain_ratio`), explicit manual `/compact` shrinks the retained suffix down to just the newest completed turn (`retain_ratio = 0`) so short multi-turn conversations still compact on user demand. On a single-turn session with tool outputs under `elide_then_summarize`, manual `/compact` still skeletonizes those tool outputs. Layer ordering is unchanged: when the strategy includes elision, deterministic elision runs first -- if elision produces non-empty unelided shrinkage that passes the exact byte budget, manual compaction finishes without issuing a model request; otherwise it falls through to the summary layer.
- **No-op states succeed (200 `nothing_to_compact`, not an error)**: empty history (`empty`), strategy `Off` (`disabled`), circuit breaker open (`breaker_tripped`), or only a single non-compactable segment (`nothing_to_compress`). **Idempotency: repeated calls on a session already compacted to its minimum short-circuit to a no-op before acquiring a lease or issuing a summary request** -- when the movable prefix consists solely of the latest summary segment (meaning no raw history newer than the existing retain boundary remains to be superseded), it immediately returns `nothing_to_compress` without advancing the revision **and without spending a paid summary request**.
- **Unique source key per successful compaction**: Manual card source keys take the form `{turn_id}:compact-summary:manual:{session_revision}` (and analogously for elision cards), where `session_revision` is the current session snapshot revision -- every successful append strictly advances it, so consecutive productive manual compactions on the same turn never collide on the `(session, source_key)` uniqueness constraint to trigger `SessionCommandReplayMismatch`. This serves as a second line of defense-in-depth behind the idempotent no-op check: in normal journeys repeated calls return early at the no-op check without reaching append. Even so, the HTTP layer maps `SessionCommandReplayMismatch` to 409 (prompting the client to refetch and retry against the latest snapshot) as a concurrency fallback rather than 500.
- **Distinct failure semantics**: Whereas automatic summarization degrades gracefully and continues the active turn on failure, manual compaction has no in-flight turn to continue; summary failures or over-budget summaries return an error directly (still counting toward the circuit breaker) without writing a degradation audit card.

## 4.8 Prefix Stability Contract and Volatile Reminder Slot (Implemented)

Provider prompt caches key off a stable prefix starting at `system`; because workspace files (`AGENTS.md`, root manifest) can change on any turn, the legacy design that rendered repository context directly inside the system prompt invalidated the entire prefix cache on every edit. This section decouples the model-visible wire shape from the durable persistence layer:

- **Stable `system` head**: The `{repository_context}` injection point in the profile template is always rendered as an **empty string**. For a given binding, the `system` head is byte-for-byte identical across every turn and across process restarts; editing workspace files never shifts the cached prefix.
- **Repository context moved to a non-durable tail message**: Content gathered by `context::build` (root `AGENTS.md`, focused nested `AGENTS.md`, root manifest) is wrapped in a `<repository-context> ... </repository-context>` frame and attached with the **`user` role** after durable history and before the current prompt. This message exists exclusively inside the outbound provider request: **it is never written to JSONL, never enters the transcript, and participates in zero persistence** (workspace files on disk remain authoritative and are re-collected on the next turn).
- **Single-use `<system-reminder>` slot**: An in-process `HashMap<SessionId, String>` populated via `POST /v1/sessions/{id}/reminder` (body `{"text": ...}`), **consumed once and cleared** the next time a turn is built, and attached as a `<system-reminder>`-framed `user` message after the repo tail and before the prompt. It is likewise non-durable (lost on restart and never written to JSONL). Arming is allowed only on `Ready` sessions; non-idle sessions uniformly return 409. Text passes through `redact_session_text` (token/secret redaction) at the write boundary first; if empty after trimming or exceeding `REMINDER_CAP_BYTES = 4096` bytes, the endpoint returns 400; the response echoes the redacted byte length.
- **Anti-spoofing frame sanitization**: Any opening or closing token of **either** volatile tag (`repository-context` or `system-reminder`) appearing inside framed body text is neutralized into bracket form (`[tag]` / `[/tag]`). Matching is ASCII case-insensitive, tolerates ASCII whitespace between the tag name and closing `>` (such as `</repository-context\t >` or `<Repository-Context\n >`), and emits normalized lowercase output. Consequently, repository text can neither prematurely close its own frame nor forge a `<system-reminder>` block; tokens carrying attributes or malformed syntax (where characters after the tag name are not pure whitespace followed by `>`) are left untouched without speculative rewriting. Scanning operates on UTF-8 character boundaries, preserving non-ASCII bytes verbatim.
- **Wire order**:
  `[system head] [summary?] [repository-context?] [durable history...] [system-reminder?] [current prompt]`.
  `<repository-context>` is anchored immediately after `[system head, summary?]` and before durable history, so as long as workspace guidance files are unchanged, turn `N`'s request is a strict byte-prefix extension of turn `N-1`'s request (achieving a 100% cross-turn KV-cache hit); `<system-reminder>` is consumed once immediately before the active turn or new prompt.
  Mid-turn rebuilds between tool rounds likewise keep `<repository-context>` directly under the head and `<system-reminder>` immediately before the first segment of the active turn -- volatile blocks are constructed once per turn and reused throughout, keeping intra-turn prefixes stable as well. Permission-approval resume rebuilds the repository block without re-emitting an already consumed reminder.
- **Two-phase fitting under tight budgets (exact-byte, fail-closed)**: Instead of a single newest-first pass where optional volatile blocks could crowd mandatory history out of budget, fitting runs in two phases:
  1. **Phase 1 - Mandatory core**: `[durable history..., current prompt]` is fitted newest-first across the **entire** exact byte budget as mandatory units; as soon as a mandatory unit does not fit, fitting stops and drops all older units, while the prompt is always mandatory -- if `head + prompt` alone exceeds budget, fitting errors out fail-closed and never sends a request missing the user's own prompt.
  2. **Phase 2 - Volatile slack fill**: Only the slack remaining after the mandatory core is filled in order along a **single ordered wire prefix** `[repository, reminder]`: if both fit, include both; if only `repository` fits, include `repository` alone; otherwise include neither. `reminder` never survives on its own when `repository` is dropped.
  Volatile blocks are therefore pure slack fill and **never displace or crowd out durable history**; surviving sets nest monotonically: as budget shrinks, `reminder` (the prefix tail) drops first, then `repository`, while survival of mandatory history and prompt is governed solely by Phase 1. The fitted result is the final assembly input (the assembler must never re-add dropped volatile blocks), backed by one final exact-budget gate right before invoking the provider.
- **Immutability commitment preserved**: The persistence layer remains strictly append-only; the model-visible layer never rewrites the `system` head, and volatile updates may only attach at the tail. Compaction is the sole permitted boundary replacement, and each compaction starts a fresh cache sequence (summary messages alter the prefix shape and fall outside this section's prefix-stability guarantee).

## 4.9 Terminal Release of the Coordinator Lease (Implemented)

The session coordinator lease (`runtime_lease`, `scope = session:{id}`, monotonically increasing fencing token) guarantees a single writer at any point in time. Previously it relied solely on `SessionLeaseGuard`'s RAII `Drop` (`DELETE runtime_lease`) for release: however, once the CLI host observes a terminal or failed outcome it calls `std::process::exit` immediately, racing terminal commit against process exit across threads on a multi-threaded runtime and potentially skipping `Drop`. A skipped destructor left an **unexpired** lease row lingering in on-disk SQLite until the full TTL (default 60s) elapsed -- causing an immediate post-failure `resume` to be rejected with `EngineUnavailable` (`"runtime lease is held by another owner"`) before ever reaching the provider.

**Invariant: whenever a turn enters a terminal state (`Complete` / `CompleteVerified` / `Fail` / `Interrupt` / `ReconcileUnknownEffect` for an `Unknown` effect), the terminal state and "this session no longer has an active coordinator" must take effect atomically in the same transaction and before any terminal event is broadcast.** In `commit_session_turn_update`, the terminal branch sets `expires_at_ms = 0` on that scope's lease row inside the same transaction that deletes `session_active_turns` (still fenced by `owner` + `fencing_token`, returning `LeaseLost` if affected rows != 1).

Why **set `expires_at_ms = 0` instead of deleting the row**:

- Every ownership and fencing predicate checks `expires_at_ms > now`; once set to `0`, the scope can be taken over immediately (`acquire` increments the epoch and overwrites via `UPSERT` whenever `expires <= now`, strictly advancing the token), while rendering the row inert -- if the old owner's destructor runs afterward it merely deletes an inert row, and if the destructor is skipped the inert row sits harmlessly until the next `acquire` overwrites it **without waiting for TTL**.
- Owner and token attribution remain intact: the old owner's own `release_lease` (whose `DELETE` carries no `expires` predicate) still matches exactly once and returns `Ok`, preserving existing normal post-terminal release semantics; releasing the same lease a second time still returns `LeaseLost` (keeping the programming-error tripwire intact).
- If a new owner has already taken over first (overwriting the row with a new epoch), the old owner's `release` matches 0 rows and returns `LeaseLost` (ignored by `Drop`), **never deleting the new owner's live lease**.

**Every durable write after terminalization acquires a fresh lease rather than reusing the terminalized turn lease.** Because terminal commit invalidates the prior lease immediately, post-failure/post-interrupt queue-audit cards (headless `audit_terminal_discard`), manual `/compact` compaction cards, reconciliation of `Unknown` effects, and binding switches on `Ready` sessions each `acquire` a fresh coordinator lease on the idle session before writing; audit writes remain best-effort, dropping only the audit row without affecting the committed terminal outcome if lease acquisition fails.

**Unified accept/HTTP conflict classification**: `EngineUnavailable` (live lease held by another owner), `LeaseLost` (held lease was fenced), and `StaleRevision` / `StaleSessionRevision` (revision advanced concurrently) are all transient conflicts retryable after client refresh, uniformly returning HTTP 409 and never mapping to 500. Classification is centralized in `StorageError::is_coordinator_conflict`, shared as the single source of truth between headless accept classification and HTTP error mapping.

## 5. v2 Directions (Declared, Unimplemented -- Does Not Alter Checklist Status)

- **Conversation prefix reuse on compaction requests**: Today a summary request uses a standalone `system` prompt plus plain text (whereas `deepseek-harness` replays the original conversation's `system + tools + messages` and appends only the compaction instruction at the tail, turning the auxiliary request into a true prefix of the preceding turn to hit the provider cache); constrained by the current summary-card model and tracked as follow-up work.
- **Cross-model handoff**: When the summary-producing model and summary-consuming model use different profiles, resolve the summarization prompt and token estimator from the consumer's profile while recording the producer's profile in the card payload.

## 6. Testing Contract

- Strategy `Off` matches historical behavior byte-for-byte (zero-diff migration proof, locked by UT).
- Full `SummarizeOnDiscard` journey (summary request shape, continuation request carrying summary, non-regression of superseded text, card persistence) guarded at both UT and final-binary E2E layers.
- Proactive compaction: triggers at the watermark before any eviction; retained suffix consists of whole segments, new card carries `retain_from_sequence`, and subsequent windows replay "summary first + recent history verbatim".
- Inter-round compaction: reconstructs from the flushed snapshot after compaction, keeping assistant tool-call and tool-result pairs intact and ordered.
- Circuit breaker: stops attempting summarization after 3 consecutive failures; resets to zero on a single success.
- Degradation paths (summary failure / over-budget summary) emit an audit card and never block the turn.
- Segment boundary semantics (`CompactSummary` supersession and `retain` boundary replay) covered by dedicated UTs.
- Elision layer: `elide_prefix` replaces `Tool` messages and segment source text idempotently (UT); reactive eviction healed by elision issues zero summary requests (UT); falls back to the summary layer when no tool results can be elided (UT); full original text remains in JSONL while the audit card carries `tool_result_sequences` (final-binary E2E).
- Provider-overflow: classification matrix across structured error codes and plain-text markers (UT); single-shot recovery succeeds (elision → strictly shorter → retry, UT + final-binary E2E); a second overflow after exhausting recovery concludes as a retryable failure while keeping the session usable (UT). **The strict-shortening guard is locked independently across two layers**: forced-recovery reconstruction may retry only when it passes the exact byte budget **and** is strictly shorter than the rejected request -- one UT each for the elision layer and the summary layer (`A2a` directly constructs an "in-budget but non-shorter" rebuild at the `maybe_compact_mid_turn` boundary; `A2b` exercises a full journey under a summarize-only strategy), with independent mutation injection verifying that each mutation turns only its own test red (`A2a` stays green under the `A2b` mutation and vice versa); summary "over budget" and "not shorter" are distinct branches covered by separate test cases.
- Manual compaction: forces summarization/elision below the watermark (UT + final-binary E2E, including cross-process boundary replay); no-op states (single segment / `Off` / open circuit breaker) return `nothing_to_compact` without advancing revision (UT + E2E; `empty` is a defensive branch for turnless sessions unreachable via normal session creation); **repeated calls after a successful compaction idempotently return a no-op without advancing revision or increasing provider request count (headless UT + final-binary E2E; mutating away the pre-lease no-op check turns that E2E red)**; non-`Ready` sessions return 409 (UT + E2E); the storage-gate allowlist permits only the two compaction card kinds on the latest turn and rejects all other kinds on a `Ready` session (engine UT).
- Prefix stability: `system` head for a given binding stays byte-identical before and after editing `AGENTS.md` and across processes (UT + final-binary E2E); repository snapshot appears exclusively in the framed tail user message positioned immediately before the current turn's prompt, seeing V1 on turn 1 and edited V2 on turn 2 (UT + E2E); neither the frame nor snapshot content ever lands in JSONL (UT + E2E).
- Reminder slot: arming redacts at the write boundary and returns 400 on empty text or payloads exceeding 4096 bytes (headless UT + HTTP UT); arming is permitted only when `Ready`, returning 409 with current revision on parked sessions (headless UT + HTTP UT + final-binary E2E); the next request carries `<system-reminder>` once and only once (positioned before the prompt), the following request omits it, and neither the transcript nor JSONL ever contains it (UT + E2E); unknown session returns 404 and malformed ID/body returns 400 (HTTP UT).
- Frame escaping: spoofed opening and closing tokens for **both** tags inside body text are neutralized to brackets ASCII case-insensitively while tolerating whitespace between tag name and `>` (including cross-tag spoofing where `<system-reminder>` inside repository text is also neutralized), wrapper tags themselves appear exactly once, and non-ASCII bytes are preserved verbatim (UT + final-binary E2E).
- Two-phase eviction order: Phase 1 fits the mandatory core (`history + prompt`) across the entire exact byte budget, while Phase 2 fills remaining slack exclusively along the ordered prefix `[repo, reminder]` without ever displacing history; threshold matrix (prompt only, history retained without tail, repo only, both tails, full payload) locked step-by-step in fitter UTs, and tail dropping without budget overrun under near-budget prompts locked by headless UT + final-binary E2E; the assembler must consume the fitted volatile set (injecting a "re-add full tail" mutation turns that UT red), backed by an exact-budget gate right before provider invocation. During mid-turn rebuilds, volatile blocks insert right before the active turn boundary and the summary sits first directly beneath the head (UT).
- Semantic projection window: when a summary card exists, verbatim suffix replay loads from `retain_from_sequence` (bounded by the card's own sequence) rather than the physical latest 500-entry page; retained suffixes spanning beyond 500 cards across physical page boundaries are still loaded in full (engine storage UT), and the cross-card case where a second compaction retains verbatim entries physically older than the first summary card is locked by headless scan UT; single-card boundary replay across processes is covered by final-binary E2E. Note that `retain_ratio` is user-configurable (`session.compaction.retain_ratio`, `1..=80`) and manual compaction is unconstrained by `trigger_ratio`, making "later card's `retain` boundary precedes an earlier card physically" a **genuinely reachable** journey (reproduced via `start → follow_up → compact → follow_up → compact` at `retain = 50`) rather than a dead branch -- those two UTs actively guard this semantic invariant and must not be deleted for appearing rare.
- Overflow with nothing to shrink: when the very first text-only turn hits overflow with zero tool results, no rebuild request is issued and no summary card is written -- only a single provider call runs before concluding as a retryable failure while keeping the session resumable (headless UT + final-binary E2E); if a forced-recovery summary rebuild still exceeds budget or fails to shorten strictly, it likewise neither retries nor writes a `compact_summary` card (UT).
- Lease renewal during compaction: manual and inter-round summarization renew the held session lease via a `ttl / 3` heartbeat -- healthy long-running summaries (longer than TTL) still commit their card cleanly (UT); if the lease is fenced mid-summary, the heartbeat detects loss, cancels the provider call, and returns a typed error, never returning a bogus `Compacted` state or appending a summary card (UT).
- Immediate lease release on terminal commit: terminal commit sets `runtime_lease.expires_at_ms = 0` in the same transaction -- an engine storage UT asserts that when `release` is **not called** post-terminal (simulating a skipped destructor on process exit), another owner immediately takes over at the exact same timestamp within TTL with a strictly larger token while fencing out the old owner's `release` (mutating `SET expires_at_ms = 0` into a no-op deterministically fails with `EngineUnavailable`), and a companion UT asserts that normal post-terminal `release` succeeds once and returns `LeaseLost` on a second call; post-terminal writes that previously reused old leases (`queue-audit` / `compact` / `reconcile` / `binding`) re-acquire fresh leases across engine and in-process matrix tests so their revision and allowlist gates remain independently verified; all four coordinator conflict variants map to `Conflict` on the accept path (headless UT) and share the exact same predicate for HTTP 409 mapping (HTTP UT). A final-binary E2E (after a non-zero CLI exit from overflow failure) inspects `state.db` directly to assert zero live leases (`expires_at_ms > 0`) for that session and verifies that the **very first** immediate `resume` succeeds without `"held by another owner"` on stdout (removing the prior `60 x 50ms` polling retry with zero TTL wait).
- TUI status bar: meter appears only when a session is open; renders exact byte percentage and estimated tokens, amber `"compaction due"` when due, and `"omitted"` notice when segments are discarded (reducer/render UTs: rendering, no cross-session bleed from late projections, hidden on narrow headers); real-PTY final-binary E2E asserts non-zero fill and due notice on the second header line under a tight budget.
- Inter-round compaction coexisting with volatile tail (final-binary E2E): when an open turn's second tool round exceeds budget, the rebuilt wire shape following the inter-round summary request is `[head, summary, completed history, repo tail, open turn verbatim]` -- intact tool results of the active turn are not skeletonized and the volatile block lands right before the active prompt; inter-round reactive elision healing behaves analogously (older turn's large results skeletonized, open turn's new results verbatim) with zero summary model requests issued.
- Proactive elision (watermark-triggered with zero eviction) and manual elision (`:manual` card) are each locked by dedicated final-binary E2Es: zero summary requests issued, skeletal projection in subsequent cross-process requests, and full original text preserved in JSONL.
- Serde round-trip and `deny_unknown_fields` negative tests for the strategy selector.
