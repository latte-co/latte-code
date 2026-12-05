# Latte Code Capability Roadmap

This Roadmap is a completion checklist organized by capability dependencies, not a release-date commitment. It records the capabilities genuinely supported by the current repository and the next boundaries to deliver; a capability is never marked complete merely because a design document, partial test, or prototype exists.

## Status Rules

- `[x]`: Provided by the current implementation and backed by automated verification.
- `[ ]`: Not yet delivered; design documents, partial infrastructure, or plans do not constitute completion.
- Before flipping an item from `[ ]` to `[x]`, its support boundaries must be stated explicitly, unit tests at the lowest responsible module and final-binary E2E coverage must be in place, and all repository quality gates must pass.

Items spanning multiple platforms must state platform differences explicitly. Unix process supervision is implemented today; that does not imply arbitrary external process execution is supported on Windows.

## Product Foundation and Delivery Base

- [x] Rust workspace layering: `latte-core`, `latte-engine`, `latte-headless`, `latte-tui`, and the final `latte-code` binary.
- [x] Typed state, commands, events, and stable Rust crate boundaries.
- [x] TUI terminal lifecycle: raw mode, panic/interrupt recovery, TTY preflight checks, and constrained-viewport rendering.
- [x] Build, static analysis, UT, Contract, portable E2E, and release-build CI gates across Linux, macOS, and Windows, plus PTY/process E2E on Unix.
- [x] Independent UT, final-binary E2E, and all-target coverage gates alongside documentation link-check rules.
- [ ] Repeatable performance benchmarks, resource-ceiling benchmarks, and regression alerts.
- [ ] Post-install cross-platform release smoke tests and upgrade/downgrade compatibility verification.

## Engineering and Quality Assurance

- [ ] Machine-readable test evidence matrix: map every capability to its owner, risk, UT, contract tests, replay, PTY E2E, live eval, platform scope, verification commands, and known gaps; the Roadmap records delivered scope while the evidence matrix records how that scope is continuously proven.
- [ ] Reusable composed replay harness: compose TUI, Headless, Engine, and a loopback Provider in-process to assert public events, projections, and persistence boundaries, leaving final-binary PTY E2E focused on terminal handling, key encoding, child processes, and real composition entrypoints.
- [ ] Redacted, versioned Provider/Harness fixtures covering SSE, tool calls, errors, cancellation, context, model-visible tool schemas, and actual transport requests; every `HarnessProfile` must pass the same applicable conformance contracts.
- [ ] Fault-injection matrix across `Effect`, JSONL, and the `Session` catalog: cover interrupted writes, torn lines, restarts, lost leases, Provider interruptions, and `Effect` `Unknown` states without re-executing side effects on recovery.
- [ ] Failure evidence bundles: on test failure, automatically retain redacted ANSI/PTY output, event traces, loopback Provider requests, state summaries, temporary workspaces, and reproduction commands with an explicit retention window.
- [ ] Standalone live eval: temporary repositories, explicit task rubrics, permitted models/harnesses, and auditable artifacts; run only in nightly, manual, or release-smoke workflows and never substitute for offline deterministic PR gates.
- [ ] Release artifact quality chain: isolated-environment install/launch/`--help`/minimal headless smoke, version and checksum/signature/manifest consistency, upgrade/downgrade checks, and regression verification against published packages.
- [ ] Consumable CI outputs: long-test sharding, JUnit/structured reports, failure artifacts, stable rerun entrypoints, and timeout diagnostics; introduce heavier test archiving/distribution machinery only when scale requires it.
- [ ] Migration conversion contracts for configuration, `Session`, and extension compatibility: fixtures covering version upgrades, dropped fields, warnings, permission downgrades, and rejection paths.
- [ ] Performance and resource-budget smoke checks: comparable baselines and trend alerts for startup, first frame, `Session` loading, context construction, replay, and cleanup; monitor regressions first and enforce hard thresholds once data matures.

## Configuration, Credentials, and Model Connectivity

- [x] Deterministic merging of built-in defaults, user-level JSONC config, and workspace-level JSONC config.
- [x] Inline and environment-variable credentials; secrets are resolved in memory only and never written to normal logs or persistent state.
- [x] OpenAI Chat Completions-compatible Provider, `base_url`, and bounded HTTP timeouts and retries.
- [x] Bounded SSE streaming output, tool-call aggregation, and restricted non-streaming fallback.
- [x] Provider binding, tool aliases, and resume validation of internally derived credential/data scopes.
- [x] Explicit model/Provider selection from the configured catalog and per-`Session` binding updates via the TUI model picker; switches take effect on the next immutable child and are recorded in the public transcript.
- [x] Versioned Harness Profile v1/v1.1: data-driven `HarnessProfile` types and per-binding `ProfileCatalog` resolution (request budgets + system/summary prompt slots + bidirectional `ToolPresentationStyle` mapping across `canonical`/`claude_code` + `reuse_prefix` hot-prefix compaction), plus a permission ceiling where profiles carry no permission fields and user overrides can only tighten policy or rewrite prompt text. It is not a Provider adapter and never relaxes permissions by guessing from model names (see [harness-profile.md](design/harness-profile.md)). Plan/Stop semantics and the config `profiles` override section remain unimplemented.
- [ ] `HarnessProfile` capability negotiation, fail-closed fallback for unknown profiles, and a per-profile contract/E2E conformance suite.
- [ ] Model catalog, capability declarations, fallback chains, cost/budget tracking, and rate-limit visibility.
- [ ] User accounts, login/logout, credential rotation, and governed credential-storage policies.
- [x] Native Anthropic `/v1/messages` Provider adapter (`type: "anthropic-messages"`): explicit `ephemeral` `cache_control` breakpoints (up to 4), signed `thinking` / `redacted_thinking` pass-through across rounds, coalescing of consecutive `User`/`Tool` turns, and `529` retries.
- [ ] Additional Provider protocol adapters such as the OpenAI Responses API.
- [ ] Observable, controllable Provider rate limiting, backoff, quotas, and local health diagnostics.

## Workspaces, Sessions, and History

- [x] Workspace discovery, path containment, workspace-scoped tool execution, and Git/file manifest reading.
- [x] Legacy v1 Run state and v2 `Session` control state in user-global SQLite, with per-`Session` JSONL as the sole authority for `Session` transcript content.
- [x] `run`, `resume`, `show`, and `list` cut over to the v2 `Session` contract; the v1 run-id CLI contract is removed and `--allow`/`--deny` are hard errors. Existing v1 Run state remains in the database without being backfilled into `Session` records.
- [x] Immutable follow-up children, paginated projections, and bounded history budget validation for v2 `Session` records.
- [x] User-global `LATTE_CODE_HOME`, Git-worktree-aware stable Project/Workspace identity (`ProjectKey`), global catalog registration, and `Session`-partitioned leases.
- [x] Current-workspace `Session` discovery and bounded search in the TUI catalog.
- [x] One append-only JSONL file per `Session` as the transcript read authority with bounded records and torn-tail-line recovery; SQLite retains only a transactional outbox prior to JSONL fsync.
- [x] Idempotent import of legacy per-workspace databases without mutating source files, generating per-`Session` JSONL files.
- [x] Two-phase `materializing` lifecycle for new `Session` creation, catalog reconstruction from orphaned JSONL files (leaving credential references unbound and requiring explicit model rebinding before resume), and deterministic repair of missing JSONL tool-result records from authenticated observation evidence without re-executing tools.
- [x] Ephemeral draft creation, current-workspace selection, and resume loop for `/new`, `/sessions`, and `/resume` backed by the global SQLite catalog.
- [x] Current-workspace search, `Session` titles, and safe branching/forking.
- [ ] External `Session` import, sharing, and handoff, preserving permission and sensitive-content boundaries across each operation.
- [ ] Compatible import of external agents' `Session`/config/Skill/Plugin artifacts: preserve source, version, and lossy-conversion warnings, and never silently treat unsupported permissions or hooks as active.

## Agent Runtime and Context

- [x] Headless Provider -> tool -> Provider continuation loop.
- [x] Bounded repository context collection, including path-constrained `AGENTS.md` content.
- [x] Runtime paths for model tool calls, non-secret input requests, verification commands, and handoff/evidence persistence.
- [x] Fail-closed validation of Provider tool-call IDs, history grammar, and request byte budgets.
- [x] Base protocol for v2 `Session` snapshots, event subscriptions, and transient streaming progress.
- [x] Verified baseline TUI loop: end-to-end execution of an initial prompt through the selected Provider, tools/permissions, persistence, and transcript rendering.
- [x] One in-process Runner per `Session`, bounded FIFO user-input Mailbox, and cross-`Session` concurrency.
- [x] Accepting a second user prompt at the next runnable child boundary without mutating in-flight `Effect` state.
- [x] Parked-turn queueing (C1): permission-gate parking preserves mailbox entries, resume paths adopt queued prompts, with terminal auditing and admission gating.
- [ ] Trusted Reminder Producer, ordering, and cancellation semantics.
- [x] Context compaction v1/v2 and explainable token budgets: tiered history windows, reactive and proactive `SummarizeOnDiscard` summarization, deterministic elision layer (`elide_then_summarize` / `summarize_only`), once-per-turn forced recovery on Provider context overflow, conversation-prefix reuse for summary requests (`reuse_prefix`), cross-round `<repository-context>` prefix anchoring, idle-only manual `/compact` (HTTP + CLI + TUI), read-only usage projections, and the TUI budget meter (see [context-design.md](design/context-design.md)).
- [ ] Cross-model handoff and user-controllable selective context (v2 direction in `context-design.md` section 5).
- [ ] User-controllable `Session`/Workspace memory with provenance, expiration, and reset; never disguise unconfirmed model conclusions as facts.
- [ ] Cross-model/Provider handoff: verify whether messages, tool results, reasoning/attachments, and context can be converted safely, never replaying protected content valid only for the originating model.
- [ ] Agent Runtime SDK for embedded frontends: typed message/event streams, controlled context transformations, and lifecycle management without exposing Engine authority.
- [ ] Recovery semantics and user-visible control plane for background and long-running tasks.
- [ ] Task system for pausing, backgrounding, queueing, scheduling, and notifications; task outputs may re-enter a `Session` only through explicit, provenance-tagged input paths.

## Tools, Effects, and Verification

- [x] Built-in read-only tools: file read, directory listing, search, project manifest inspection, and Git diff.
- [x] Built-in mutation tools: exact edit, constrained write/create, and stale-content checks.
- [x] Argv-first verification and process execution with output caps, timeouts, cancellation, and Unix process-group supervision.
- [x] Post-mutation verification evidence and the invariant that required verification cannot complete when failed, missing, or not run.
- [ ] Effect-aware tool scheduler: parallelize read-only, non-conflicting tools while keeping all mutations, approvals, `Effect` ledger updates, and external processes in a provably serial/isolated order.
- [ ] Safe, supervised external process execution on Windows (currently explicitly fail-closed).
- [ ] Richer built-in developer tools, structured code modifications, and previewable patch workflows.
- [ ] Input/output models, size caps, provenance, and persistence boundaries for attachments, images, and tool artifacts.
- [ ] Pluggable external tool integration under explicit schema and resource bounds.
- [ ] Runtime sandboxing, network access controls, and configurable isolation profiles.

## Planning, Tasks, and Change Management

- [ ] User-visible Goals, Plans, Todos, and task dependencies modeled as inspectable execution commitments rather than hidden prompts.
- [ ] Plan-first / Review modes: distinct permissions and UI states across planning, execution, verification, and delivery without introducing `Effect` paths that bypass the Engine.
- [ ] Git change lifecycle: status, selective staging, commits, branches, PR/Issue workflows, and code-hosting integrations, requiring explicit user authorization for any external mutation.
- [ ] Auditable snapshots/rollbacks independent of the user repository's `.git`, plus safe worktree creation, entry, exit, and cleanup.
- [ ] Repeatable code review, security review, test recommendations, and structured findings bound to file/line locations, evidence, and severity levels.
- [ ] Human-agent handoff bundles: current goal, plan, modifications, verification, risks, next steps, and resumable state pointers.

## Safety, Permissions, and Recovery

- [x] `latte-engine` as the sole authority over files, processes, SQLite control state, and privileged `Effect` execution.
- [x] Durable `Effect` lifecycle: `Declared -> Prepared -> Started -> Observed/Unknown`.
- [x] Single-use permission approvals bound to the exact revision, lease, fencing token, and request digest.
- [x] Recording `Unknown` on interruption or ambiguous observation and requiring explicit reconciliation, never guessing success.
- [x] Workspace containment, handle-relative safe writes, deny globs, and fail-closed behavior on platforms lacking required safety primitives.
- [x] Providers, the TUI, and projections read only redacted public views and never receive private descriptors or secrets.
- [ ] Workspace trust: source-bound confirmation and least-privilege authorization for workspace-supplied commands, MCP servers, Skills, Hooks, and remote configuration.
- [ ] User-facing policy editing, policy explanation, audit export, and organization-level policy distribution.
- [ ] Fine-grained authorization policies across network access, credentials, data scopes, and external services.

## TUI, CLI, and Interactive Experience

- [x] Transcript-first Ratatui TUI, composer, Unicode editing, navigation, and graceful constrained-viewport degradation.
- [x] Dedicated interactive flows for permissions, input requests, and `Unknown` reconciliation; pressing Enter never implicitly approves.
- [x] Snapshot reload on event gaps; local transient progress never acts as persistent authority.
- [x] Local `Ctrl+P` command palette for help, navigation, refresh, and quit.
- [x] Closed built-in slash command catalog shared with `Ctrl+P`, including composer suggestions, argument validation, and dispatch-time availability rechecks; dynamic sources and fuzzy matching remain follow-up work.
- [x] `/new`, tiered `Session` Picker/Search, `/sessions`/`/resume`, `/compact`, `/cancel`, and lifecycle governance commands that safely preserve or explicitly replace the current Composer draft across switches.
- [ ] Browsable detail views and file navigation for change diffs, verification results, and `Effect` history.
- [ ] Accessibility, themes, keybindings, internationalization, and configurable terminal ergonomics.

## Events, Replay, and Observability

- [x] Transactional Engine events, `Session` event streams, snapshot reloads, and bounded transient progress.
- [x] Durable Run/`Turn`/`Effect`/permission/checkpoint/verification control state.
- [ ] Offline replay backed by JSONL conversation authority without invoking Providers or executing `Effect` mutations.
- [ ] Queryable `Session`/`Turn`/`Effect` timelines, structured diagnostics, and redacted audit exports.
- [ ] Token, cost, and latency usage reporting attributed by Provider, model, task, tool, and context layer.
- [ ] Opt-in telemetry, privacy boundaries, crash reporting, and operational metrics.
- [ ] Event retention, pagination, schema evolution, and migration policies.

## Extensions, Delegation, and Multi-Agent

- [ ] Unified capability registry with stable IDs, versions, provenance, schemas, resource limits, and availability rules.
- [ ] Trusted plain-text Prompt Commands with no shell interpolation or arbitrary callbacks.
- [ ] Permission and schema boundaries for explicit Provider adapters and external Tool/MCP integrations.
- [ ] MCP tools, resources, prompts, authorization/elicitation, and connection lifecycle, bringing every remote capability individually under policy and approval.
- [ ] Discovery, versioning, signatures, dependencies, lifecycle management, and revocable permissions for installable Plugins and Skills.
- [ ] Declarative lifecycle events, input/output schemas, timeouts, and failure policies for Hooks/automations without bypassing Engine permissions, sandboxing, or auditing.
- [ ] Bounded delegated child `Turn` execution with budgets, deadlines, tool allowlists, cancellation, and result summaries.
- [ ] Multi-agent parent/child visualization, approval isolation, resource governance, and recovery.
- [ ] Inter-agent messaging, task assignment, bounded shared context, and user-visible collaboration transcripts.

## Code Intelligence, IDE, and Remote Capabilities

- [ ] LSP/semantic indexing, symbol navigation, code search, and structured editing.
- [ ] IDE bridge: authorized interoperability across editor selections, diagnostics, diffs, terminals, and `Session` state.
- [x] Local HTTP Server (`latte-code serve`): multi-workspace REST + SSE API, Bearer token authentication, idempotency-key deduplication, revision fencing, per-workspace event bridging, and broadcast-lag recovery.
- [x] Complete versioned RPC and event-backpressure contract (typed DTOs, error enums, cursor pagination, and resync contract, guarded by `latte-server/tests/contract.rs`).
- [ ] Web, desktop, mobile, and CLI surfaces reusing the same public protocol without duplicating Engine authority.
- [ ] Remote execution, remote workspaces, queueing, disconnect/reconnect handling, and credential isolation.
- [ ] Optional experience capabilities including browser automation, computer use, and multimodal input/output.

## Related Design Documents

The following documents define architectural boundaries and terminology for related capabilities; they do not by themselves change checklist status:

- [Global Session and Data Storage](design/data-storage.md)
- [Slash Commands](design/slash-commands.md)
- [Agent Runtime Contract](design/agent-runtime.md)
- [Concept Alignment](design/concept-alignment.md)
- [Versioned RPC and Event Backpressure Contract](design/versioned-rpc-contract.md)

## Scope Calibration Against Peer Systems

This checklist was calibrated through comparative reviews of CodeWhale, Codex, OpenCode, and Claude Code, and subsequently updated with lessons from Pi and Trae-X. Although those systems make different product trade-offs, together they demonstrate that a complete code agent requires model operations, `HarnessProfile` management, session governance, context/memory management, planning/tasks, change management, governed extensions, code intelligence, multi-surface protocols, and observability. Pi illustrates the boundary of an embeddable event-driven agent runtime and cross-Provider handoff; because it ships no permission system by default, it is not used as a security reference. Trae-X demonstrates that Provider adapters and per-model `HarnessProfile` definitions belong in separate layers: the profile selects prompt/context composition, tool schemas, and runtime semantics rather than shelling out to another agent binary. Ink and OpenTUI serve solely as terminal UI infrastructure references; their widget sets and rendering implementations are not treated as Latte Code product capabilities.
