# Slash Command Design

Status: **Built-in Catalog (including `/compact` and `/cancel`) implemented.**

Latte Code currently drives both `Ctrl+P` and exact composer slash resolution from a single built-in catalog. The `Session` and lifecycle control commands described in the "Current Implementation Status" section (including `/compact` and `/cancel`) have landed; the built-in suggestion popup, `Tab` completion, and windowed `Ctrl+P` command palette are also implemented. Fuzzy matching, prompt command extensions, and future dynamic catalog sources remain target designs.

## 1. Reference Implementation Findings

This design surveyed the local source snapshots below. Paths in the table serve strictly as design evidence and never become dependencies of Latte Code.

| Agent | Snapshot | Relevant Mechanisms |
| --- | --- | --- |
| Codex | `1f0566d3f59298d1bb88820a0d35294f1eeb07ea` | `codex-rs/tui/src/slash_command.rs` uses a strongly typed built-in enum to centralize aliases, descriptions, inline arguments, platform visibility, and active-task availability. `bottom_pane/slash_commands.rs` reuses the same availability filter for both lookup and popup rendering. `chatwidget/slash_dispatch.rs` maps recognized commands to explicit application actions. |
| OpenCode | `c69abee0c73253aebae65e87e4e1b9bfa8c38021` | `packages/tui/src/keymap.tsx` derives slash entries from the same reachable command registry used by the command palette. `packages/opencode/src/command/index.ts` merges built-ins, configured prompt commands, MCP prompts, and skills. `packages/opencode/src/session/prompt.ts` expands prompt templates and executes them through the normal session prompt path. |
| Claude Code local reference mirror | `5a774a2b62d7949c1d94e0b726281554d7893cfd` | `src/types/command.ts` distinguishes local, local-UI, and prompt commands while carrying aliases, availability, argument hints, source, sensitivity, and invocation policy. `src/utils/suggestions/commandSuggestions.ts` ranks by exact match, alias, prefix, description, and recent usage. `src/utils/processUserInput/processSlashCommand.tsx` enforces remote-safety and user-invocation checks prior to dispatch. |

Reusable takeaways:

- Command metadata, popup visibility, exact lookup, and dispatch availability must come from a single catalog.
- Local UI actions, typed application actions, and provider-visible prompt commands are distinct execution kinds.
- Availability must be re-evaluated at dispatch time, not checked only when building the popup.
- Dynamic command sources must surface provenance and resolve name collisions explicitly.
- Commands must never gain extra privileges merely because they were entered with `/`.

Latte Code explicitly **does not copy** OpenCode's command-template shell interpolation. Prompt templates permit plain text expansion only; resolution must never execute a shell, read environment variables, or perform file I/O.

## 2. Goals and Non-Goals

Goals:

- Complete the primary `Session` loop through a transient new-session draft and a workspace-filtered session picker/resume path.
- Discover commands when typing `/` at the start of the composer.
- Converge keybindings, `Ctrl+P`, and slash aliases onto the same command identifiers and availability rules.
- Keep the TUI reducer pure and preserve the privilege boundary of `latte-engine`.
- Clearly separate local control commands from commands that become model-visible prompts.
- Support deterministic matching, arguments, aliases, disabled reasons, and future trusted prompt-command sources.
- Keep command validation errors and popup state transient; once a prompt is accepted, provider startup failures surface through normal durable `Turn` failure semantics.

Out of scope for Phase 1:

- Arbitrary shell commands, executable plugins, or command handler scripts.
- Workspace custom commands shadowing built-in commands.
- MCP prompt commands or model-invocable skills.
- A second runtime API bypassing `SessionRuntimeService` or engine `Effect` authority.
- Parsing slash commands in `latte-code --json run`; headless automation continues to use explicit CLI subcommands and treats prompt strings as literal text.

## 3. Command Model

The catalog exposes secret-free descriptors shaped as follows:

```rust
pub struct CommandDescriptor {
    pub id: CommandId,
    pub name: String,
    pub aliases: Vec<String>,
    pub description: String,
    pub category: CommandCategory,
    pub kind: CommandKind,
    pub arguments: ArgumentPolicy,
    pub concurrency: ConcurrencyPolicy,
    pub source: CommandSource,
}

pub enum CommandKind {
    LocalUi,
    TypedAction,
    PromptTemplate,
}

pub enum CommandAvailability {
    Enabled,
    Disabled { reason: String },
    Hidden,
}
```

The three kinds carry deliberately distinct authority boundaries:

| Kind | Outcome | Provider-Visible | Persistence |
| --- | --- | --- | --- |
| `LocalUi` | Pure reducer state change, such as opening Help or entering Navigation | No | No |
| `TypedAction` | Existing or new `SessionUiAction` handled by the composition root | No by default; visible only when the normal domain operation itself produces conversation content | Persists only domain state authoritatively owned by the target service |
| `PromptTemplate` | Expands to bounded text and submits through the normal start/follow-up path | Yes | Exact expanded user content plus bounded invocation metadata |

The catalog holds only metadata and identifiers, never arbitrary callbacks. Built-in commands resolve to a closed Rust enum. Future dynamic prompt commands may resolve only to `PromptCommandId` and can never fabricate general engine actions.

## 4. Shared Catalog Across Palette and Slash Input

`Ctrl+P` and the slash popup query the same catalog using the same `CommandContext`. The context carries only the state needed to evaluate availability:

- Current focus and overlay ownership.
- Connection state.
- Whether a `Session` already exists.
- Current `Session` lifecycle and pending request kind.
- Whether an in-flight submission or a single queued follow-up exists.
- Platform and enabled product features.
- Whether the workspace is trusted when loading future workspace command sources.

`Hidden` means the command does not apply to the current build, platform, feature set, or user; `Disabled` means the command is relevant but unsafe to execute in the current state, and the UI displays a bounded reason. Dispatch recomputes `CommandContext` so stale popup state cannot execute a command after `Session` state has changed.

The previous private `PaletteCommand` list is replaced by catalog-driven entries. A command may expose a command palette entry without a slash alias, but no separate slash-only built-in handler table may exist.

## 5. Parsing and Recognition

Slash recognition follows deterministic rules:

1. Only composer content whose very first byte is `/` is a candidate. Leading whitespace is treated as an ordinary prompt.
2. The command name is the first token on the first logical line; the remainder of the first line together with any subsequent lines forms an opaque argument string.
3. Canonical names and aliases use lowercase ASCII matching `[a-z0-9][a-z0-9:_-]{0,63}`.
4. Lookup is case-sensitive and requires an exact match against a canonical name or alias.
5. Internal newlines within arguments are preserved verbatim and only outer whitespace is trimmed; no platform shell parser is ever invoked.
6. A known command supplied with invalid or forbidden arguments returns a local validation error and preserves the composer draft intact.
7. Unknown or syntactically invalid candidates fall through as ordinary prompts. Consequently, `/tmp/file`, `/a/b`, and unknown `/example` are never intercepted by the command system.

Recognition is separate from suggestion matching. The popup may offer exact, prefix, alias-prefix, and bounded fuzzy matches, but dispatch must never execute a fuzzy match unless the user explicitly selects it.

Paste never executes a command; it only updates the composer, requiring explicit user submission or selection.

## 6. Composer Interaction

When the composer starts with `/` and the caret remains within the first token, a popup opens directly above the composer. At most ten rows are rendered, each displaying:

- Canonical `/name`.
- Description.
- Source badge for non-built-ins.
- Argument hint.
- Disabled reason when applicable.

Interaction rules:

- `Up`/`Down` cycle selection; `PageUp`/`PageDown` move by page.
- `Tab` completes the selected item's canonical name, appending a trailing space when the command accepts arguments.
- `Enter` executes an exact-matched `Enabled` zero-argument command, or an `Enabled` result explicitly selected by the user.
- Selecting a command with required arguments only completes it into the composer without executing an incomplete invocation.
- `Esc` closes the slash popup first; pressing `Esc` again afterward resumes the existing transition into transcript navigation.
- Deleting the leading `/` with `Backspace` closes the popup without altering other composer content.
- A `Disabled` selection cannot execute: it surfaces the reason without clearing the draft.

The popup is not a centered modal and does not replace `Ctrl+P`. `Ctrl+P` remains the full action command palette; slash input is the fast path inside the composer.

## 7. Dispatch and Privilege Boundaries

Dispatch follows this pipeline:

```text
composer text
-> parse candidate
-> exact catalog resolution
-> re-evaluate availability
-> validate arguments
-> dispatch by closed CommandKind
```

A `LocalUi` command invokes a pure reducer transition. A `TypedAction` command emits an explicit `SessionUiAction` variant, which the `latte-code` composition root maps to a concrete `SessionRuntimeService` method or local terminal action. `latte-engine` never receives a command-name string and exposes no generic `execute_slash_command` method.

A future `PromptTemplate` command sends a bounded prompt-command request to `latte-headless`. The resolver expands the text and returns an ordinary prompt; start or follow-up then reuses the exact same submission identity, queue, provider, tool, permission, `Effect`, and recovery paths as hand-typed text.

Consequently:

- `/refresh` can only emit `RefreshSnapshots`.
- `/cancel` can only emit the existing typed `Cancel { session_id }` action.
- `/help` cannot create a `Session` or invoke a provider.
- Prompt commands can steer the model, but every subsequent tool call must still pass through engine prepare, permission, fencing token validation, and observation.
- Commands can never write files, spawn processes, mutate SQLite, or append JSONL directly from the TUI reducer.

## 8. Lifecycle and Concurrency

Every descriptor explicitly declares a `ConcurrencyPolicy`:

- `Always`: Safe local inspection or terminal action.
- `SessionRequired`: Requires a selected `Session`, though not necessarily an idle `Turn`.
- `IdleOnly`: Mutates `Session` configuration or lifecycle and requires `Ready`.
- `RunningOnly`: Meaningful only while an active `Turn` is running, such as `/cancel`.
- `PromptLike`: Shares the same active-submission and single-item follow-up queue contract as ordinary composer text.

Permission prompts, input requests, and reconciliation states retain exclusive ownership of key events. The slash popup must not open in those states. In particular, no slash command may turn `Enter` into a permission approval or reconciliation shortcut.

Local and typed-action commands never enter the provider follow-up queue. Prompt commands share the existing single-slot queued follow-up; no parallel command queue is introduced.

## 9. Persistence, History, and Telemetry

Persistence follows the data storage design contract:

- Popup filters, selections, validation errors, disabled reasons, and local command outputs are strictly in-memory presentation state.
- `LocalUi` invocations create no `Session`, `Turn`, SQLite, or JSONL records.
- `TypedAction` commands persist only the authoritative domain transition they invoke; literal `/command` text never becomes a conversation message.
- `PromptTemplate` commands persist the exact expanded, provider-visible user message; bounded metadata may record the canonical name, source class, and template SHA-256 so replay does not depend on the current template file on disk.
- Template validation or expansion failure leaves zero `Session` content behind and restores the original composer invocation.
- Once a `PromptTemplate` expansion is accepted, provider startup failure retains the expanded user message and appends a bounded, redacted failure record per the data storage contract.

Composer recall may keep submitted invocations in in-process history, which is not part of `Session` history. Sensitive command arguments never enter telemetry. Telemetry may record only allowlisted built-in names or coarse-grained source classes (`user`/`workspace`/`mcp`), never raw arguments, template contents, absolute paths, or credentials.

## 10. Prompt Command Extension Contract

Dynamic prompt commands wait until the built-in catalog stabilizes. Target discovery roots are:

```text
~/.latte/latte-code/commands/<name>.md
<workspace>/.latte/commands/<name>.md
```

User commands can ship first. Workspace commands must remain `Hidden` until Latte Code implements an explicit workspace trust decision; merely opening a repository never implies consent to load prompt commands from it.

Extension requirements:

- Only UTF-8 regular files are accepted, opened with `no-follow` semantics.
- Discovery is bounded to at most 128 commands, with a 64 KiB cap per source file.
- Front matter strictly defines name, description, argument hint, and optional model policy; unknown fields are rejected outright.
- Built-in names and aliases are reserved and cannot be shadowed.
- Any canonical-name or alias collision across dynamic sources disables the colliding commands and reports a local diagnostic; source ordering never silently picks a winner.
- `$ARGUMENTS` and bounded positional placeholders `$1` through `$9` perform plain-text substitution only, parsed by a cross-platform deterministic lexer.
- Shell blocks, command substitution, environment variable expansion, includes outside the command root, and executable hooks are unconditionally rejected.
- Catalog reload must be atomic: a malformed dynamic file must neither strip built-ins nor partially replace the previous valid catalog.

MCP prompts and skills may later adapt into `PromptTemplate` descriptors, provided they carry source badges, explicit user-invocation capability flags, bounded content, and the exact same collision and trust checks. They do not receive a new execution kind.

## 11. Initial Command Inventory

The first product slice completes the core `Session` loop rather than cherry-picking whichever existing command palette entries are easiest to wire up:

| Command | Alias | Kind | Availability | Mapping |
| --- | --- | --- | --- | --- |
| `/new` | - | `LocalUi` | No active `Turn` or blocking request | Switches to a transient `NewSessionDraft`; creates no durable `Session` until the first prompt is accepted. |
| `/sessions [query]` | `/resume` | `TypedAction` + local picker | No active `Turn` or blocking request | With no argument, loads and opens the session picker for the current workspace; with an ID or title query, resolves and opens that `Session` directly. |

`/new` does not mutate the current `Session`. The TUI tracks an explicit active session target:

```rust
pub enum ActiveSession {
    SessionDraft,
    Existing(SessionId),
}
```

Entering `SessionDraft` clears only the new draft composer and local selection state while keeping the previous `Session` discoverable. Its first prompt takes the normal start path and honors the data storage commit point: once the prompt passes local validation and is accepted, the `Session` row and user content are persisted before constructing or invoking the provider.

`/sessions` is the canonical discovery command, with `/resume` as an exact alias. The zero-argument form opens a bounded picker backed by the configured SQLite database and filtered by canonical workspace. Rows carry only title, workspace, lifecycle, provider, model, and timestamp; transcript rows load only after the user selects an entry. An optional argument tries an exact `SessionId` match first, then runs an exact-title query across the full workspace catalog rather than searching only the most recent picker page. Ambiguous title matches stay in the picker and never pick silently.

Selecting a row emits an explicit typed open/resume action that reloads the chosen `Session`'s JSONL conversation and SQLite control projection without calling the provider or appending conversation entries. If the original workspace is unavailable, the existing data-storage rebinding contract requires the user to explicitly select a valid workspace.

Until background `Session` ownership is designed, both commands remain `Disabled` whenever an active `Turn` or a permission, input, or reconciliation request owns interaction, never implicitly detaching an active run.

The commands below can subsequently share the same catalog without defining the initial product milestone:

| Command | Alias | Kind | Mapping |
| --- | --- | --- | --- |
| `/help` | - | `LocalUi` | Opens the existing Help overlay. |
| `/navigation` | `/nav` | `LocalUi` | Enters transcript navigation. |
| `/refresh` | - | `TypedAction` | Emits `RefreshSnapshots`. |
| `/cancel` | - | `TypedAction` | Emits `Cancel { session_id }` for a cancellable active run. |
| `/quit` | `/exit`, `/q` | `TypedAction` | Emits `Quit`. |

Among subsequent built-ins, `/rename`, `/fork`, `/compact`, and `/cancel` have all entered the catalog (see Section 15); `/status`, `/permissions`, and `/diff` remain candidates once each has a typed service contract and lifecycle policy. Once prompt expansion lands, `/init` and `/review` should ship as the first built-in `PromptTemplate` commands.

This inventory expresses delivery order, not a compatibility promise. A command name becomes a public contract only after implementation, documentation, and final-binary E2E coverage are complete.

## 12. Module Placement

The target implementation keeps responsibilities narrowly scoped:

```text
latte-tui/src/command.rs
  built-in identifiers, descriptors, parser, catalog matching, availability

latte-tui/src/session.rs
  popup state, ActiveSession, Session picker, reducer integration,
  rendering, typed action emission

latte-core/src/command.rs             (future PromptTemplate phase)
  secret-free dynamic descriptor and PromptCommandId wire types

latte-headless/src/command.rs         (future PromptTemplate phase)
  trusted discovery, validation, pure bounded template expansion

latte-code/src/lib.rs
  composition-root mapping from explicit SessionUiAction variants to services,
  typed global Session catalog/open adapter
```

No slash command router exists inside `latte-engine`. Privileged work remains strictly behind existing engine APIs and typed service methods.

## 13. Error and Recovery Behavior

- Parse or argument validation errors preserve the draft byte for byte and display a bounded local message.
- If a command becomes `Disabled` between popup selection and `Enter`, the second availability check rejects execution locally.
- Failure of a local UI command must neither close unrelated overlays nor mutate durable state.
- Typed action failures route through the existing secret-safe `SessionUiFeedback` channel and reload the authoritative snapshot when needed.
- `PromptTemplate` load or expansion failure restores the invocation without calling the provider.
- Once a `PromptTemplate` turns into an ordinary submitted prompt, recovery follows the normal start/follow-up contract; command code must never infer success.

All error text strips control characters and enforces length bounds prior to display.

## 14. Required Verification Scenarios

Unit tests must cover at least:

- Candidate parsing, multi-line arguments, aliases, and command-name length limits.
- Unknown slash text and absolute paths falling through as ordinary prompts.
- Independence between exact recognition and fuzzy suggestions.
- Deterministic ranking and stable selection across filter updates.
- Catalog collisions, reserved built-in names, source badges, and atomic reloads.
- `Hidden`/`Disabled`/`Enabled` availability and dispatch-time revalidation.
- Argument policies and draft preservation across all validation failures.
- `PromptTemplate` resolution performing zero shell, environment, or include expansion.
- Unicode display width, narrow-terminal popup layout, and bounded rendering.
- Event ownership under permission, input request, and reconciliation states.

Final-binary E2E tests must cover at least:

- Typing `/` displays the command popup without invoking the provider.
- `/new` leaves the previous `Session` untouched, switches to an empty transient draft, and creates no durable `Session` until the first prompt passes local validation and is accepted.
- `/sessions` reads bounded metadata from the workspace catalog without loading every transcript or calling the provider.
- `/resume <session-id>` opens the exact `Session`; ambiguous title matches stay in the picker and require explicit user selection.
- `Session` selection reloads JSONL content and SQLite control state, requiring explicit rebinding when the workspace is missing.
- When an active run or blocking request is present, `/new` and `/sessions` refuse execution without losing the draft.
- `/help` works when no `Session` exists and leaves persistent storage empty.
- `/refresh` routes through the projection adapter.
- `/cancel` uses the typed cancellation path against an active run.
- `/quit` exits cleanly and restores terminal mode.
- `/tmp/file` and unknown slash prefixes submit as ordinary prompts.
- Invalid arguments preserve the composer without calling the provider.
- Slash commands can neither approve permissions nor reconcile an `Unknown` `Effect`.
- Future `PromptTemplate` commands send the exact expanded prompt, and any subsequent tool requests still pass through engine permission and `Effect` gates.
- Popup rendering and keyboard behavior pass on Linux, macOS, and supported Windows terminal harnesses.

These tests participate in the repository's independent UT 95%, final-binary E2E 90%, and all-target 90% coverage gates.

## 15. Current Implementation Status

`latte-tui::command::BUILTINS` is the single catalog shared by composer slash resolution and the `Ctrl+P` command palette. It stores only identifiers and secret-free metadata, carrying no arbitrary callbacks or engine capabilities.

| Command | Alias | Kind | Current Outcome |
| --- | --- | --- | --- |
| `/new` | - | `LocalUi` | Starts a fresh transient `Session` draft. |
| `/sessions [query]` | `/resume` | `TypedAction` | Opens the current workspace picker, searches that workspace, or resumes by exact ID. |
| `/rename <title>` | - | `TypedAction` | Renames the currently saved `Session`. |
| `/fork [title]` | `/branch` | `TypedAction` | Copies committed conversation history into a new `Session` carrying no runtime `EffectAuthority`. |
| `/model` | - | `LocalUi` | Opens a searchable, provider-grouped model picker and switches the binding used by the next child. |
| `/help` | - | `LocalUi` | Opens keyboard help. |
| `/navigation` | `/nav` | `LocalUi` | Enters transcript navigation. |
| `/refresh` | - | `TypedAction` | Reloads the authoritative projection. |
| `/quit` | `/exit`, `/q` | `LocalUi` | Exits the terminal UI. |
| `/compact` | - | `TypedAction` | Triggers manual context compaction only on an open idle (`Ready`) `Session`, refreshing the authoritative snapshot and `ContextUsage` meter upon completion. |
| `/cancel` | - | `TypedAction` | Emits typed `Cancel { session_id }` only when an active `Turn` is running, without arming the double-`Ctrl+C` exit timer. |

Only composer text whose first byte is `/` is a command candidate. Built-in names and aliases use lowercase ASCII with exact matching; arguments preserve internal newlines while trimming outer whitespace. Known commands given forbidden arguments produce a local validation error and preserve the draft; unknown or malformed candidates remain ordinary prompts. Local commands neither call the provider nor write command text into the transcript.

Every TUI launch starts in a fresh transient draft. Existing sessions load only when the user explicitly runs `/sessions` or `/resume`; zero-argument `/sessions` opens the current workspace picker, UUID arguments resolve strictly by exact ID within that workspace, and other text performs a bounded substring search within the same workspace. The TUI neither discovers nor resumes sessions registered under other workspaces. `Session` switching is disabled whenever a submission, active child, pending request, or reconciliation is present, and availability is re-checked at dispatch time. `Failed` and `Interrupted` sessions have no active child and allow `/new` or `/sessions`.
`/model` displays each provider's full `models` catalog grouped by provider. Each map key is the literal model ID sent to that provider; the optional `name` is used only for display and search, and nested `options` are parsed strongly typed per provider so distinct providers do not need to share option keys. Selected options are pinned into the binding, whereas display names are not. The single global `default_model` uses the `provider/model` identifier to mark the initial selection; providers themselves have no per-provider default model. A new draft retains the selection locally until start; a `Ready` or idle `Interrupted`/user-`Cancelled` `Session` first persists the exact provider/model binding plus a system card, keeping the composer locked until the authoritative snapshot confirms the switch. Credentials are still resolved only when the next child starts, so a misconfigured provider becomes a durable, retryable failure on that child rather than flashing the picker and swallowing the submission.
In an unrecoverable terminal `Failed` session, pressing `Enter` neither creates a local queue nor consumes the composer, surfacing a visible notice instead; an idle `Interrupted` or user-`Cancelled` session (where no external effect was left unreconciled) accepts a new follow-up child turn directly, while any follow-up queued before the interruption is discarded from the mailbox and restored verbatim to the composer. Submission reconciliation matches against durable card sources and redacted content rather than comparing display text alone.

The composer now opens a built-in suggestion popup anchored above the composer for `/` and single-token prefixes, sharing the exact `command_availability` evaluation and disabled-reason display with the windowed, scrollable `Ctrl+P` command palette. It matches canonical names and alias prefixes in a deterministic exact/canonical/alias order; `Up`/`Down` move within bounded results, `Tab` completes the canonical name (appending a space when arguments are accepted), selecting a command with required arguments (such as `/rename`) completes into the composer without executing immediately, `Enter` dispatches after running the normal second availability check, and `Esc` closes the popup without altering the draft while subsequent edits reopen it. Blocking states (`WaitingPermission`, `WaitingInput`, and `ReconciliationRequired`) retain full key-event ownership and dismiss command overlays.

Fuzzy matching, dynamic prompt commands, workspace command files, MCP prompts, skills, executable plugins, and explicit cross-workspace rebinding are not yet implemented.

Reducer tests cover popup filtering, `Tab` completion, keyboard selection, dismissal, blocking states, local, typed, and ordinary prompt paths, aliases, exact arguments, disabled switching, `/compact`, `/cancel`, and draft preservation. Final-binary PTY E2E tests cover popup rendering, arrow-key navigation, prefix filtering, `Session` creation, `/resume <session-id>`, `/new`, `/compact` (including no-op states, effective compaction, and idempotent re-entry), `/cancel` (keeping the TUI alive without arming `Ctrl+C` exit), provider/model switching, using the selected model on the next wire request, and verifying that purely local paths trigger zero extra provider requests.

## 16. Delivery Phases

1. Add a single built-in command catalog, parser, availability evaluator, aliases, and an explicit `ActiveConversation` target capable of representing a transient new-session draft.
2. Add a typed `Session` catalog/open boundary and bounded session picker; implement `/new` and `/sessions` with `/resume` as an alias.
3. Add final-binary E2E covering new draft, discovery, direct resume, workspace rebinding, active-run blocking, and cross-platform popup/picker rendering.
4. Fold existing Help, Navigation, Refresh, Cancel, and Quit actions into the unified catalog and slash popup.
5. Add trusted user `PromptTemplate` discovery and pure bounded plain-text expansion; implement `/init` and `/review` atop the ordinary prompt path.
6. Add workspace trust and workspace `PromptTemplate` sources.
7. Evaluate MCP prompt and skill adapters only after provenance, collision handling, bounds, persistence metadata, and E2E gates are complete.
