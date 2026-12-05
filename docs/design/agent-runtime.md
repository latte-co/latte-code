# Agent Runtime Contract

Status: **Describes implemented behavior.** This document consolidates the parts of the former `agent-harness/` design specification that hold in production (asynchronous `Turn` Runner, `Session` storage and recovery, `Effect` authority, events and projections, TUI runtime, and verification harness). Unimplemented proposals (trusted Reminder Producer, Steer, durable inbox, extension Registry, delegated child `Turn`, cassette replay, live canary, and related items) are no longer maintained as standalone design documents and are tracked as open items in the [Roadmap](../roadmap.md). The authoritative contract for storage details is [Global Session and Data Storage](data-storage.md).

## 1. Asynchronous Turn Runner and Mailbox (Implemented)

- Each `Session` runs at most one agent loop (in-process Runner) at a time; distinct `Session` instances run concurrently.
- Each `Session` owns a bounded FIFO user-prompt Mailbox (capacity 8). Pressing Enter in the TUI while an active child is running enqueues the prompt, and the Runner materializes queued input only at the next runnable boundary; a full queue returns a secret-free `MailboxFull` error and preserves the composer buffer, never dropping older queued inputs.
- The mailbox, partial streaming deltas, stream handles, timers, and cancellation tokens are strictly in-process state; unmaterialized mailbox entries may be lost on process crash, an intentional trade-off to avoid persisting transient Provider attempts or drafts. A `Turn` parked at a permission gate preserves its mailbox entries, and the resume path adopts them in FIFO order.
- Only the current `Session` lease owner may run the Runner; upon losing the lease, it stops consuming queued inputs, cancels cancellable Provider work, closes writers, and leaves any `Started` `Effect` for the engine to record as `Unknown` and require reconciliation.
- Queued data inputs enter Provider history only at safe points: once the current Provider outcome is completely assembled, all tool results have been observed, and there are no unsettled `Started` effects or pending permission, input, or reconciliation requests. Queued inputs never alter the descriptor, approval, revision, or execution order of an in-flight `Effect`.

## 2. Session Storage and Recovery (Implemented)

See [Global Session and Data Storage](data-storage.md) for the authoritative storage contract. Key runtime invariants:

- Conversation content is persisted in one append-only JSONL file per `Session`; SQLite stores only queryable metadata and control state requiring transactions or compare-and-swap (CAS) semantics. Both reside under the user-global Latte Code home and never inside a workspace; workspace configuration cannot redirect global storage.
- Materialize on acceptance: as soon as a prompt passes local validation and is accepted, the `Session`/`Turn` and exact user content are persisted before resolving credentials, constructing a Provider, or initiating network I/O. Provider startup failures after acceptance preserve the user card and append a bounded, redacted failure card that can be retried; credentials and raw Provider diagnostics are never persisted.
- Startup trims at most one torn trailing JSONL line; residual `materializing` rows are repaired from valid files or deleted. Any `Started` `Effect` whose observation is ambiguous must be recorded as `Unknown` and can terminate only through explicit reconciliation.

## 3. Effect Authority, Policy, and Isolation (Implemented)

- `latte-engine` is the sole privileged `Effect` authority (`EffectAuthority`); Providers, the headless loop, the TUI, and slash commands may submit only typed requests and read redacted projections (`EffectView`), and never obtain a SQLite writer, workspace directory capability, process-spawn capability, or general shell capability.
- `Effect` state machine: `Declared -> Prepared -> Started -> ObservedSuccess | ObservedFailed | Unknown` (`Declared` is used by test paths only). Intent and the pre-effect hash are persisted before execution; approval consumption and the `Prepared -> Started` transition commit in a single transaction. Exact descriptors live exclusively in engine-private tables; public transcripts and events expose only the redacted operation, target, scope, result summary, and stable `EffectId`.
- Approvals bind strictly to the descriptor digest, turn revision, and lease fencing token, and are single-use; Enter, stale UI views, or mismatched revisions, leases, or effects can never reuse an approval.
- Cancellation stops only cancellable Provider and process work and never infers that an `Effect` did not occur; ambiguous observation becomes `Unknown`, and reconciliation is standalone, explicit, and auditable, never bypassed by automatic retries or subsequent prompts.
- Filesystem operations execute through workspace-relative capabilities (handle-relative), rejecting path escapes and symlink replacements; process execution is argv-first with explicit shell invocation classified as a distinct high-risk action; output sizes, timeouts, cancellation, and process-group supervision are bounded, and platforms lacking complete supervision fail closed before reaching `Started`. Provider outputs and repository or tool text are treated as untrusted input.

## 4. Events, Projections, and Replay (Implemented)

- Durable domain events are written by the engine in the same transaction as state projections with a monotonically increasing per-`Session` sequence number; transient progress describes only in-process presentation indicators such as streaming deltas and spinners. The TUI must never treat transient events as authoritative state.
- `Turn`, `Effect`, permission, and transcript updates, revision increments, and event appends commit atomically; duplicate source keys produce at most one state transition and one visible event.
- Event buffers are bounded; on a slow consumer, reconnect, or sequence gap, frontends discard transient state and reload the authoritative snapshot or page.
- Replay reconstructs model-visible history from JSONL and control state from SQLite; replay never invokes a Provider, executes tools, or re-consumes approvals.

## 5. TUI Runtime (Implemented)

- `latte-tui` is a pure presentation projection and reducer: it never resolves credentials, constructs Providers, accesses SQLite, reads or writes workspaces, executes effects, or converts key events into untyped engine calls. The composition root supplies a typed command sink, snapshot loader, event source, clock, terminal backend, and shutdown handle.
- Three-layer structure: Reducer (pure function) -> Runtime adapter (Crossterm input, timers, subscriptions, and terminal lifecycle, containing zero product decisions) -> Renderer (draws Ratatui frames from a read-only model without performing I/O, spawning processes, or blocking).
- Permission, input-request, and reconciliation cards own complete key events and cannot be preempted by the slash popup, Enter, or stale overlays; the adapter clears transient progress and reloads the snapshot after event gaps or reconnects; all exit paths restore raw mode, alternate screen, keyboard enhancement, and cursor state.
- Input editing operates on Unicode grapheme clusters, computing CJK and emoji widths from terminal display widths; text originating from Providers, tools, or errors is stripped of control characters, length-bounded, and redacted before layout; small terminals degrade layout gracefully rather than hiding the composer, pending permissions, or exit paths.

## 6. Verification Harness (Implemented)

- The test harness consists of swappable production-boundary dependencies and fixtures; it is neither an alternate runtime nor a backdoor around `latte-engine`. It drives the final `latte-code` binary, scripted Providers, temporary state homes, SQLite databases, event subscriptions, and real PTYs without public network access or live credentials, with bounded execution and deterministic cleanup.
- Test doubles obey the exact same schemas, policies, and capacity bounds as production; fixtures use loopback `127.0.0.1` Providers exclusively, strictly asserting the model, messages, tools, request ordering, and exact call counts while never recording `Authorization` headers or secrets.
- For test tiering, coverage gates, and scenario authoring rules, see the [E2E Authoring Guide](../testing/e2e-authoring-guide.md).

## Related Documents

- [Global Session and Data Storage](data-storage.md)
- [Rust Architecture](architecture-overview.md)
- [UT / E2E Authoring Guide](../testing/e2e-authoring-guide.md)
- [Capability Roadmap](../roadmap.md)
