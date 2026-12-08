# Latte Code Documentation

- [Project Overview](../README.md): installation, CLI/TUI usage, layered `latte-code.jsonc` Provider configuration, environment-variable secret references, safety mechanisms, and development checks.
- [TUI Design Language & Control System](../DESIGN.md): cell-grid optical surface planes, 4-rung ink hierarchy, surgical semantic accents, closed 12-glyph vocabulary, stateless `crates/latte-tui/src/ui/` widget catalog, Dual-Pane Pair Workbench, and above-composer `FloatTray` / `SafetyTray` specifications.
- [Capability Roadmap](roadmap.md): dependency-layered product capability checklist; an item is checked only when implemented and backed by automated verification.
- [Architecture](design/architecture-overview.md): crate layout and runtime boundaries of the current Rust implementation.
- [Concept Alignment](design/concept-alignment.md): `Session`/`Turn`/`Round` concept hierarchy, the `Thread` -> `Session` and `Run` -> `Turn` rename batches, and remaining structural work.
- [Global Session and Data Storage](design/data-storage.md): implemented global Product Home, Project/Workspace registration, Session-partitioned leases, per-Session JSONL read authority and torn-tail repair, idempotent legacy database import, and remaining discovery and governance contracts.
- [Slash Commands](design/slash-commands.md): implemented built-in catalog, Session commands, and Composer popup, plus planned Prompt Command extensions and remaining typed actions.
- [HTTP Server](design/server.md): multi-workspace HTTP REST + SSE API, operating modes and multi-server semantics, and idempotent-creation failure model, launched via `latte-code serve`.
- [Versioned RPC and Event Backpressure Contract](design/versioned-rpc-contract.md): typed DTOs, error enums, cursor pagination, and SSE resync contracts.
- [Harness Profile Abstraction](design/harness-profile.md): data-driven `HarnessProfile` resolving request budgets and prompt slots per binding, resolution pipeline, and permission ceiling.
- [Context Architecture and Management](design/context-design.md): layered context model, `SummarizeOnDiscard` and deterministic-elision compaction, manual `/compact`, prefix-stability contract, and read-only usage projection.
- [Agent Runtime Contract](design/agent-runtime.md): implemented Runner/Mailbox, Session storage and recovery, Effect authority, event projection, TUI layering, and verification harness specifications; unimplemented proposals are tracked in the Roadmap.
- [E2E Authoring Guide](testing/e2e-authoring-guide.md): paired UT/E2E authoring rules for feature work, harness usage, required assertions, and independent UT 95% / final-binary E2E 90% coverage accounting.

This documentation tree describes the current Rust implementation alongside explicitly status-labeled design specifications that are not yet fully implemented.
