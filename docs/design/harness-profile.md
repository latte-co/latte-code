# Harness Profile Design (v1 Thin Slice)

Status: **v1.1 implemented** (types + resolution pipeline + loop wiring + permission ceiling + built-in `anthropic-messages` profile + `ToolPresentationStyle` tool-surface mapping + `reuse_prefix` hot-prefix compaction);
for the context layering and compaction architecture, see [Context Architecture](context-design.md);
**Batch 2 implemented** (#19 follow-up slice): core compaction (summary turn replacing silent discard, fallback failure audit, JSONL persistence, `session.compaction.enabled` configuration surface) has landed;
proactive watermarks (`trigger_ratio`/`retain_ratio`) and the deterministic elision tier
(`session.compaction.mode:"elide_then_summarize"`, skeletonizing old tool results first and
summarizing only when still insufficient) have landed, and also back the once-per-turn forced recovery
on provider context-overflow (see context-design.md §4/§4.6); idle-only manual `/compact` (HTTP + CLI,
forced below the watermark, explicit no-op state, 409 when non-idle) has landed (§4.7); the budget-visibility
TUI status bar (second header line meter: fill percentage, estimated tokens, omitted/compaction-due indicator)
has landed (context-design.md §4.5); `ToolPresentationStyle` (`canonical` / `claude_code` bidirectional tool presentation mapping) and `reuse_prefix` hot-prefix summarization have landed;
not yet implemented: three binding snapshot fields (schema migration),
config `profiles` override section, `StopSemantics`.
Date: 2026-09-12
Scope: Defines the conceptual position, core types, resolution pipeline, constraint boundaries, and integration points for the first consumer (context compaction) of `HarnessProfile`. Tool presentation and stop semantics are v2 extension directions and are not included in v1.

Investigation scope: All model-behavior hardcoding sites across every crate in `crates/`, provider configuration structures, and `Session` storage and binding persistence chains. Every conclusion cites `file:line` evidence (based on `3fd8521`).

---

## 1. Problem Statement

How a single agent loop collaborates with different models is currently scattered across three disconnected places:

1. **One-size-fits-all budgets.** `SessionHistoryPolicy` has global singleton semantics: the binary layer constructs a single policy from the `session` section of config, shared across all models (`crates/latte-code/src/lib.rs:78`, `:149`, `:182-183`; the `session` section of `latte-code.config.example.jsonc` has no model dimension).
2. **Per-model configuration disconnected from runtime.** The registry already supports declaring `context_window` / `max_tokens` / `reasoning_effort` per model (`crates/latte-headless/src/registry.rs:130-140`), but those values only participate in configuration validation (rejecting `context_window == 0`, etc., `registry.rs:750-755`) and never feed into request budgets or loop behavior.
3. **Single hardcoded system prompt.** `system_prompt()` is a single model-agnostic template (`crates/latte-headless/src/session.rs:2281`).

Direct consequence: context construction uses a newest-first byte window, and older segments that do not fit are **silently discarded without summarization** (`session.rs:1236-1252`; it fails closed with an error only when an individual `Turn` exceeds the limit on its own, `session.rs:1242-1245`). The model loses early decisions and tool results without knowing it -- a task-quality problem that surfaces before hard failures.

For compaction to land, the parameters above must resolve per binding -- that is the problem `HarnessProfile` solves.

## 2. Canonical Model: Two Orthogonal Axes Converging at the Binding

```
binding (provider_name + model)
   ├── Protocol axis -> Provider adapter: how to connect and encode/decode (HTTP/SSE/tool-call wire format)
   └── Model axis    -> HarnessProfile: how to collaborate with this model (context/prompt/semantics)
              ↓
   Session Runner holds one of each and composes them at runtime
```

- Provider is one side of an N:M relationship: a single provider (such as `openai-chat`) can serve multiple models that each require a different profile; the same model can be reached through multiple providers (official API / gateway / local vLLM) while reusing the same profile.
- **Forbidden coupling**: a profile must not become a field or method on the `Provider` trait (a provider serving multiple models cannot return a single profile, and profiles require independent versioned persistence); nor may a profile construct a provider in reverse.
- Actual composition happens on the `Session` side: the Runner holds `(Provider instance, Profile snapshot, Engine handle)`, whose lifecycle belongs to the `Session`.
- Existing convergence point: `SessionProviderBinding` (`crates/latte-core/src/session.rs:115-127`). When the TUI model picker switches bindings, both provider and profile are re-resolved together and take effect at the immutable child boundary, reusing the existing `BindingChanged` event (`session.rs:408`) pipeline.

## 3. Core Types

**Decision: Profile is data, not behavior.** Plain structs + a resolve function, not trait objects with virtual methods. Rationale: plain data can be snapshotted wholesale into `Session` records, migrated across versions, and used as contract-test fixtures; behavioral objects make all three difficult. This matches the repository's established style of typed state and explicit errors.

```rust
/// crates/latte-core/src/profile.rs (new; same layer as SessionProviderBinding)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessProfile {
    /// Stable identifier, e.g. "generic-openai-chat". Persisted with snapshots.
    pub profile_id: String,
    /// Structured version number. A major bump = incompatible semantics requiring explicit migration.
    pub version: ProfileVersion,
    /// v1 implemented dimension.
    pub context: ContextPolicy,
    /// v1 implemented dimension.
    pub prompts: SystemPromptSpec,
}

pub struct ProfileVersion { pub major: u32, pub minor: u32 }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextPolicy {
    // Absorbs all fields of SessionHistoryPolicy (session.rs:96-116) with unchanged semantics:
    pub max_request_bytes: usize,
    pub max_input_bytes: usize,
    pub reserved_output_bytes: usize,
    pub context_cap_bytes: usize,
    pub max_tool_rounds: Option<u32>,
    pub provider_timeout_ms: u64,
    // Added: compaction configuration (strategy selector + parameters; see context-design.md §3.3)
    pub compaction: CompactionPolicy,
    // Added: token estimation parameters (see §3.1 byte vs. token trade-off)
    pub token_estimate: TokenEstimateParams,
}

pub struct CompactionPolicy {
    pub strategy: CompactionStrategy,
    /// Proactive trigger threshold: estimated usage as a percentage of request budget (1..=100, default 90).
    pub trigger_ratio: u8,
    /// Recent suffix retained verbatim after compaction as a percentage of request budget (1..=80, default 20,
    /// accumulated by whole segments; see context-design.md §4).
    pub retain_ratio: u8,
    /// Prompt slot used for summarization requests (see SystemPromptSpec).
    pub summary_prompt_id: String,
    /// Maximum historical span (in bytes) covered by a single summarization pass, preventing the summary request itself from overflowing.
    pub max_summary_source_bytes: usize,
}

pub struct SystemPromptSpec {
    /// Set of prompt slots. Two slots in v1:
    ///   "agent.system"    -- primary system prompt (stable header)
    ///   "agent.summarize" -- compaction summarization instruction
    /// Slot content = built-in template + per-model override (supplied via config).
    ///
    /// The `{repository_context}` injection point in "agent.system" always renders as an empty string:
    /// workspace snapshots (AGENTS.md / root manifest) instead travel as a non-persistent `<repository-context>`
    /// trailing user message, guaranteeing that the system header for the same binding remains byte-for-byte
    /// stable across turns and across processes (see prefix-cache contract in context-design.md §4.8).
    pub slots: BTreeMap<String, String>,
}
```

`ToolPresentation` (tool schema presentation/naming rules) and `StopSemantics` (mapping stop reasons to completion/continuation) are v2 extension directions: v1 `HarnessProfile` **does not contain** those two fields. They will be added as new fields (minor version evolution) once a second real consumer emerges in the multi-provider era, avoiding speculative design and dead fields.

### 3.1 Trade-off Between Byte Budgets and Token Estimation

Current budgets are **byte-exact** (`wire_bytes`, `session.rs:1241`), enabling deterministic `fail-closed` enforcement. Exact token counting requires per-model tokenizers, which carry heavy dependencies and introduce non-determinism. v1 decision:

- **Byte budgets remain authoritative**: all hard boundaries (rejection, truncation) continue to execute in bytes for reproducible behavior.
- **Token estimation and observed-usage calibration drive decisions and display**: `TokenEstimateParams` (such as a bytes-per-token coefficient declared per profile), combined with observed `ProviderUsage.input_tokens` / `wire_bytes` token density recorded per session, drives compaction trigger evaluation and "remaining budget" visibility. Estimated values never enter `fail-closed` gates.

This satisfies the first step of the roadmap's "explainable token budgets" (visible and explainable) while deferring exact tokenization to a future version that genuinely requires it.

## 4. Resolution Pipeline

```rust
/// crates/latte-headless/src/profile.rs (implemented)
impl ProfileCatalog {
    pub fn resolve(&self, binding: &SessionProviderBinding)
        -> Result<ResolvedProfile, ProfileError>;
}
```

### 4.1 Sources and Precedence

Resolution takes `SessionProviderBinding` and merges three layers field by field, with later layers overriding earlier ones:

1. **Built-in catalog** (in-code constant table). v1 has a single entry: `generic-openai-chat` -- moving the values of `SessionHistoryPolicy::default()` and the existing `system_prompt()` verbatim to guarantee zero-behavior-change migration.
2. **Application config `session` section** (passed as the base when constructing `ProfileCatalog`). Override rule (`layer_budget`): fields in the base that **equal historical defaults** do not override the built-in -- they continue tracking the built-in profile's values; only fields explicitly modified by the user override the built-in. This keeps built-in profile budgets "live": when built-in budgets are tuned in the future, uncustomized configs automatically follow instead of being silently masked by config defaults (which would turn the built-in layer into dead code and swallow v2 per-profile budgets under a global blanket override).
   Known boundary: users who **explicitly set a field to its default value** will also follow future built-in changes; distinguishing the two requires tracking per-field explicit presence in the config layer, which v1 omits and defers to the `profiles` override section (Layer 3).
3. **Provider config model options**. `context_window` maps to a tightening upper bound on both `context_cap_bytes` and `max_input_bytes` (`tokens * bytes_per_token`, tightening only, never loosening; `reserved_output_bytes` tightens proportionally from declared `max_tokens` or a bounded fraction of the derived cap so small-window models retain a valid positive input budget).

An optional top-level `profiles` config section (overriding `ContextPolicy` / prompt slots by `(provider, model)` or `profile_id`, with `deny_unknown_fields`) belongs to v2, at which point field-presence semantics will replace Layer 2's "equals default" heuristic.

**Two merge rules coexist**: budget fields use "follow builtin when config equals historical default", whereas compaction uses "take config wholesale when config strategy is non-Off, otherwise take builtin". The latter prevents dead code in the builtin layer while making config activation take effect immediately; the former ensures untouched fields evolve alongside builtins. Any newly added field must pick one of these two rules and document it here. In addition, the configuration surface for `CompactionPolicy.trigger_ratio` and `retain_ratio` is `session.compaction.trigger_ratio` / `retain_ratio` (`0` = follow profile default); `summary_prompt_id` remains profile-internal, and `validate()` uniformly validates non-`Off` strategies -- v1 defaults are safe.

### 4.2 Fail-Closed Behavior and Compatibility with Persisted Bindings

- Known `provider_type` values (v1: `openai-chat`, `embedded`, `test`) always resolve to a built-in profile -- **`fail-closed` does not mean locking out existing configurations**, keeping migration burden at zero.
  The allowlist is simultaneously an **upgrade-compatibility boundary**: bindings are persisted verbatim (including `provider_type`, whose values `SessionProviderBinding::validate()` does not constrain), so every value any historical release could have persisted must remain resolvable, or older sessions cannot resume after an upgrade. `test` is retained as a fixture type specifically for this reason; adding a new provider adapter must extend this allowlist in lockstep and include upgrade regression tests.
- Unknown `provider_type` (future adapter) without an explicit user-supplied profile: resolution fails with an error and `Session` creation is rejected. `generic-openai-chat` is never applied silently.
- User overrides must pass `ContextPolicy::validate()`; invalid overrides are rejected outright with no partial application.

### 4.3 Resolution Timing

Resolution runs once when a binding is selected or switched (along the `session_binding_for_model` / `resolve_session_bound` path in `registry.rs`), and the resolved artifact enters the loop with the request. Profiles do not re-read configuration during a `Session` lifetime -- mid-session binding switches re-resolve through the existing child-boundary mechanism.

## 5. Permission Ceiling

The roadmap draws a clear line: "`HarnessProfile` must never rely on opaque model-name guessing to relax permissions" (`docs/roadmap.md`, Configuration section). This lands as three hard rules:

1. **Schema isolation**: `HarnessProfile` and its substructures contain no permission, `Effect`, policy, or tool allowlist fields; `serde(deny_unknown_fields)` causes any configuration key attempting to smuggle permission semantics to fail at parse time rather than being ignored.
2. **Domain validation**: post-resolution assertions guarantee that a profile affects only prompt text, request budgets, and internal loop cadence; authority, permission, and deny-glob paths in `latte-engine` never read the profile.
3. **Lowest precedence for built-in profiles**: user overrides can only tighten (reduce budgets) or rewrite prompt text, and can never turn any `fail-closed` check into a pass.

## 6. Snapshot and Persistence

**Decision: Fold snapshot fields into `SessionProviderBinding`** (`latte-core/src/session.rs:115-127`), adding three fields isomorphic to the existing `config_fingerprint` / `tools_fingerprint`:

```rust
pub struct SessionProviderBinding {
    // ... existing fields unchanged ...
    pub profile_id: String,
    pub profile_version: ProfileVersion,
    /// Stable hash of the resolved profile data, checked for consistency on resume.
    pub profile_fingerprint: String,
}
```

- **Do not persist full profile data** -- store only identifier + version + fingerprint. Full data can be reconstructed from the built-in code catalog + config replay; the fingerprint detects when the replayed result diverges from creation time (configuration drift).
- Resume validation: on fingerprint mismatch, **continue under the recorded semantics** (fail-open backward compatibility) and emit an explicit warning event (visible in the transcript) rather than blocking recovery -- blocking would turn "the user edited config" into "all historical sessions are unusable". Permission-related changes are not covered by this exemption (see §5: profiles carry no permissions in the first place).
- The `BindingChanged` (`session.rs:408`) event payload carries the three new fields so SSE consumers (TUI/server projections) can observe changes in model behavior parameters.

## 7. Versioning and Migration

- `ProfileVersion.minor`: adds optional fields or adjusts template wording. Historical snapshots remain directly compatible.
- `ProfileVersion.major`: incompatible semantics (budget derivation rules change or slot meanings change). On `Session` resume, the execution path is chosen by the recorded `(profile_id, major)`: the built-in catalog retains read-only copies of historical major versions (expected count <= 2) and never executes new semantics against older versions.
- Version evolution of the built-in catalog is a code change subject to normal PR review; user profile versions are declared explicitly in config and bind to the latest built-in minor by default.

## 8. First Consumer: Context Compaction Integration Points

A profile's shape should be driven by a real consumer; in v1, the sole consumer is compaction.

1. **`ContextPolicy` replaces the global policy**. Construction sites for `SessionHistoryPolicy` at `crates/latte-code/src/lib.rs:78/149/182` switch to reading from the resolved profile; semantics of the config `session` section fold into the `profiles` override layer (retaining a deprecation window that warns when reading the legacy section).
2. **Summary `Turn` replaces silent discard**. Window construction (`session.rs:1236-1252`) records the discarded segment range at the `break` point; when the strategy is `SummarizeOnDiscard` and trigger conditions hold:
   - Issue a bounded provider request using the `agent.summarize` slot prompt + discarded range (constrained by `max_summary_source_bytes` and the existing request timeout);
   - Persist the summary result as a new transcript record (new `TranscriptKind`, JSONL-authoritative, with projections and replay extended in lockstep -- schema changes follow the existing versioned migration mechanism);
   - Subsequent windows build as `[system, summary_record, retained recent segments]`.
   Summarization failure never blocks the main loop: it degrades to the current silent-discard behavior and records a failure event.
3. **Visibility**. At the end of every `Turn`, write "estimated remaining tokens / proximity to compaction threshold" into the snapshot (surfacing in the TUI status bar and server projections), delivering step one of "explainable budgets".
4. **`/compact` manual command**. Implemented as an idle-only HTTP endpoint and CLI subcommand (`POST /v1/sessions/{id}/compact`, `latte-code compact <session-id>`) reusing the same summarization path; the TUI slash catalog did not initially include `/compact`.

## 9. Testing Strategy

Following repository gates (UT 95% / final-binary E2E 90%; see [E2E Authoring Guide](../testing/e2e-authoring-guide.md)):

- **Resolution contract tests**: fixtures for every built-in profile asserting "same binding -> same fingerprint" (determinism); one case per field for three-layer source override merging.
- **Fail-closed cases**: unknown `provider_type` without an explicit profile; user overrides failing `validate()`; overrides containing unknown keys (`deny_unknown_fields`).
- **Permission ceiling cases**: type-level assertions that resolved profile outputs contain zero permission-domain fields.
- **Compaction-path E2E**: loopback provider driving overlong history to trigger window truncation -> assert summary record persistence on disk, summary inclusion in subsequent requests, silent-discard fallback path, and `/compact` path.
- **Snapshot consistency**: fingerprint drift on resume emits a warning event without blocking.

## 10. Non-Goals

- No capability negotiation or runtime negotiation for unknown profiles (v1 uses static resolution only).
- No per-profile conformance suite yet (to be added per roadmap once multiple profiles coexist).
- No new Provider adapters (Anthropic / Responses API remain separate open items).
- No behavioral implementation of `ToolPresentation` or `StopSemantics`.
- No exact tokenizer or cross-session profile usage accounting.
- No changes to any authority or permission path in `latte-engine`.

## 11. Phasing

- **v1 (this design)**: types + resolution pipeline + permission ceiling + snapshot persistence + context/prompt dimensions + compaction consumer + `/compact` + visibility.
- **v2 (multi-provider era)**: `ToolPresentation` (schema presentation), `StopSemantics` (stop mapping), conformance suite for `fail-closed` fallback, and exact token accounting.

## Related Documents

- [Capability Roadmap](../roadmap.md) -- `HarnessProfile` entry under "Configuration, Credentials, and Model Connectivity"
- [Global Session and Data Storage](data-storage.md) -- binding persistence and fingerprint conventions
- [Agent Runtime Contract](agent-runtime.md) -- loop consumer contract
