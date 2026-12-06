# Latte Code E2E Authoring Guide

> This guide specifies how to pair unit tests (UT) and final-binary E2E tests during feature development; the root [AGENTS.md](../../AGENTS.md) is the authoritative source for mandatory rules.

## 1. Mandatory Rules

Every change that adds or modifies product behavior must include all of the following:

1. **UT**: Directly prove rules, boundaries, and failure paths at the lowest responsible module;
2. **E2E**: Enter through the final `latte-code` binary and prove user-observable behavior;
3. **Independent coverage gates**: Workspace-wide UT-only line coverage `>= 95%`, and final-binary E2E line coverage `>= 90%`;
4. **Direct change coverage**: Newly added or modified functional code must be directly hit by corresponding UT and E2E tests rather than relying on pre-existing tests to keep workspace-wide numbers above the floor;
5. **Regression protection**: Fixing a user-visible defect requires adding a regression test that fails before the fix and passes after it.

Pure documentation, comments, formatting, or behavior-neutral build metadata changes may omit new E2E tests, provided the delivery note explicitly explains why runtime behavior is unchanged. Refactors qualify for this exception only when behavior preservation is demonstrable; otherwise they are treated as functional changes.

E2E tests cannot substitute for UT, and Contract/Component tests cannot pose as E2E. A feature lacking its required UT and E2E tests is incomplete.

## 2. Test Placement

| Test Type | Location | Entrypoint |
| --- | --- | --- |
| UT | `#[cfg(test)]` modules inside `src/**/*.rs` of the owning crate | `make test-unit` |
| Contract/Component | `crates/*/tests/*.rs` | `make test-contract` |
| Portable final-binary E2E | `crates/latte-code/tests/e2e/portable.rs` | `make test-e2e-portable` |
| Unix final-binary E2E | `crates/latte-code/tests/e2e/*.rs` registered via `e2e/mod.rs` | `make test-e2e-unix` |

E2E tests are placed by user journey:

- `portable.rs`: Cross-platform CLI, loopback Provider, and SQLite journeys that must execute on Linux, macOS, and Windows;
- `headless.rs`, `headless_matrix.rs`, `runtime_convergence.rs`: CLI contracts, configuration merging, JSON envelopes, multi-round read-only tools, cross-process convergence, and secret non-egress;
- `provider.rs`: HTTP status codes, retries, timeouts, SSE framing, stream fallback, and wire-compatibility failures;
- `tools.rs`, `permission_chain.rs`, `runtime.rs`: Final-binary-driven tool matrices, aliases, permission chains, process supervision, and durable tool rounds;
- `recovery.rs`, `legacy.rs`, `legacy_lifecycle_matrix.rs`: Permissions, cross-process resume, legacy schema migration, verification, persistence, and recovery;
- `public_lifecycle_matrix.rs`: Construct lifecycle fixtures through the public Engine authority and verify public projections via the final CLI/TUI (`v2_boundary_matrix.rs`, which directly exercises the public `Session` v2 library boundary, lives under `crates/latte-code/tests/contract/`);
- `tui.rs`, `interactive_matrix.rs`, `projection.rs`, `ui.rs`: Real PTY sessions, keyboard protocols, blocking modal cards, interactive flows, projections, cancellation, and terminal recovery;
- `support.rs`: `Scenario`, `ScriptedProvider`, `PtySession`, bounded waits, and process cleanup;
- `mod.rs`: Module registration only; do not place scenario implementations here.

Place new scenarios in the closest existing file. Put a scenario in `portable.rs` only when the entire journey is supported across all three platforms; PTY handling, Unix signals/process groups, symlink semantics, executable verification, and any other Unix-specific assumptions belong in the Unix suite. Introduce a new module (and register it in `e2e/mod.rs`) only when establishing a distinct, durable category of Unix user journeys.

Public Engine fixtures may be used only to construct valid lifecycle states that no command in the current final binary can produce directly. Such fixtures must call only public authority APIs and never write directly to private SQLite tables; test assertions must still be verified by spawning a fresh final CLI/TUI process and inspecting its user-visible outputs. Legacy schema migration fixtures may seed historical schema rows strictly for compatibility scenarios and must never be used to bypass current authority rules.

## 3. What Qualifies as E2E

A Latte Code E2E test must satisfy all of the following simultaneously:

- Launch the Cargo-built final binary via `env!("CARGO_BIN_EXE_latte-code")`;
- Use an isolated temporary Git workspace, `HOME`, configuration files, and SQLite database;
- Enter through the real CLI/TUI composition root rather than calling internal services or `Provider` traits directly;
- Drive Provider scenarios over loopback HTTP/SSE through the production adapter, serializer, and parser;
- Run TUI scenarios inside a real PTY and verify the terminal lifecycle;
- Assert outcomes strictly through public output, durable projections, filesystem state, captured Provider requests, or OS process state;
- Enforce explicit deadlines throughout, terminating and reaping child processes and process groups on both failure and `Drop` paths.

The following tests do **not** qualify as product E2E:

- Calling a reducer, parser, runtime, or mock `Provider` trait directly;
- Constructing internal services directly while bypassing the final binary;
- Reaching a real Provider, accessing the public network, or using developer API keys;
- Using `#[ignore]`, conditional skips, or manual developer-machine-only runs;
- Asserting only that the process exited with status zero without proving the user-observable outcome.

## 4. Authoring Workflow

### 4.1 Write the Acceptance Matrix First

Before writing code, outline a minimal acceptance matrix:

| Dimension | Question That Must Be Answered |
| --- | --- |
| happy path | What does the user ultimately observe, and what is the durable state? |
| rejection | On deny, invalid input, or misconfiguration, what must never happen? |
| interruption | After a timeout, cancel, or process exit, how do durable state and child processes converge? |
| durability | Does opening a fresh process preserve the exact same outcome? |
| security | Across which outputs, requests, and persistence surfaces could a secret pass? |
| exactness | Do approvals, effects, tool results, and Provider re-entries happen at most / exactly once? |

Every feature requires at least one E2E test covering the primary user journey. High-risk areas including permissions, security, recovery, and verification must also cover their corresponding negative paths.

### 4.2 Add Unit Tests at the Lowest Responsible Layer First

Unit tests should directly cover:

- Valid inputs;
- Boundary values;
- Invalid inputs and typed errors;
- State invariants;
- Security-negative assertions;
- Minimal bug reproductions.

Do not stuff SQLite databases, sockets, real child processes, or PTYs into unit tests just to inflate line coverage; those belong in Contract/Component or E2E suites. For TUI presentation, layout, wide-grapheme alignment, cursor placement, highlight styles, and `FrameRendered` permission arming in `crates/latte-tui`, use `TuiTestHarness` and `RenderedScreen` (`crates/latte-tui/src/test_harness.rs`), which keep a persistent `Terminal<TestBackend>` synchronized with `SessionUiModel` across multi-step inputs.

### 4.3 Choose the Platform Boundary First

Journeys provable purely through CLI JSON output, SQLite state, and loopback HTTP belong in the portable suite first. Because non-Unix process supervision intentionally fails closed, portable Provider scenarios must terminate before entering external process verification on Windows (for example, stopping at a durable input request or a typed terminal Provider failure). Never hide failures on portable targets behind `cfg` attributes, `#[ignore]`, or runtime skips.

When the behavior itself relies on a PTY, Unix signals, process groups, symlinks, or executable verification, place it in the Unix suite. The completion example below executes `/usr/bin/true` as verification and therefore belongs in the Unix-only suite.

### 4.4 Add Final-Binary E2E Tests

Basic structure of a headless E2E scenario:

```rust
use super::support::{ProviderReply, Scenario, ScriptedProvider, json};

#[test]
fn feature_name_describes_user_visible_outcome() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        ProviderReply::completion("done"),
    ]);

    let output = scenario.output(&["--json", "run", "perform task"], |command| {
        scenario.configure_provider(
            command,
            provider.endpoint(),
            r#"["/usr/bin/true"]"#,
            "test-secret",
        );
    });

    assert!(output.status.success());
    assert_eq!(json(&output)["status"], "completed");
    provider.assert_consumed();
    assert_eq!(provider.requests().len(), 1);
}
```

This template is only a starting point. Real scenarios must also assert feature-specific durable state, side effects, negative outcomes, and security boundaries.

## 5. Harness Usage Rules

### 5.1 Scenario

Always use `Scenario` to create an isolated test environment. It manages:

- A temporary workspace directory initialized with a `.git` root;
- An isolated `HOME` directory;
- Scrubbing Provider and verification environment variables that could pollute the test;
- Resolving `CARGO_BIN_EXE_latte-code`;
- Enforcing bounded execution deadlines on the final binary;
- Preserving a unique `LLVM_PROFILE_FILE` per child process during coverage runs.

Never depend on the developer's current working directory, real `HOME`, pre-existing `.latte` state, or machine-global configuration.

### 5.2 ScriptedProvider

Use `ScriptedProvider` for Provider E2E scenarios:

- Declare every expected response in order upfront;
- Use `wait_for_calls` to synchronize on explicit network events;
- Use `requests()` to inspect the HTTP method, path, headers, model, messages, tool definitions, and tool results;
- Call `assert_consumed()` to guarantee no scripted responses went unused and no unexpected Provider requests occurred;
- In tool loops, verify that tool results actually flow into the subsequent production Provider request.

Never substitute "the mock was called" for wire-contract assertions, and never let a fixture silently return success on unexpected requests.

### 5.3 PTY and VT100 Screen Emulation

Use `PtySession` and `PtyScreen` (`crates/latte-code/tests/e2e/support.rs`, backed by the shared `latte-term-test` crate from `latte-lens`) for TUI E2E scenarios:

- Prefer `pty.wait_for_screen(timeout, |screen| ...)` and `pty.screen()` over raw byte substring matching whenever asserting 2D layout, cleared regions (`region_text`), exact occurrence counts (`count_occurrences`), cursor coordinates/visibility, wide CJK/Emoji graphemes, or TrueColor/SGR cell styles (`find_styled`, `style_at`, `row_has_cell`); `PtySession` feeds output incrementally into `latte_term_test::TerminalEmulator`, preserving both dimensions and the paired terminal-mode ledger across `pty.resize(rows, cols)`;
- Because `wait_for_screen` re-evaluates on every PTY read chunk via `Condvar`, every synchronization barrier must encode a post-submission state that cannot be satisfied by an intermediate typing or pre-commit redraw frame (for example, matching both the committed mode label and settled toolbar copy rather than a shared prefix);
- Include `pty.screen().frame_dump()` (or `pty.export_screen().frame_dump()` after teardown) in assertion failure messages so any failed TUI scenario prints the numbered 2D viewport and cursor state;
- Wait for explicit TUI readiness or rendered screen text before sending keystrokes;
- Encode keys using real Crossterm key sequences and bracketed paste payloads via `pty.paste_bracketed(...)`;
- For guarded actions such as permission approvals and `Unknown` reconciliation, first prove that inert keys cause zero state transitions before sending the explicit confirmation key;
- After exit, prefer `pty.finish_report(timeout)` to assert paired DEC/Kitty mode restoration (`report.modes.restored`, `report.modes.disabled_private_modes`) and clean teardown (`report.cleanup.process_group_reaped && !report.cleanup.forced_termination`);
- Continuously drain the PTY reader until EOF rather than stopping reads as soon as the child exits;
- Terminate the entire process group (`SIGTERM` -> `SIGKILL` -> `ESRCH`) and reap the child on both `Drop` and timeout paths.

Never use fixed `sleep` calls to prove readiness or event ordering. Fixed waits with explanatory comments are permitted only when testing a time window defined by the product protocol itself, such as the double-`Ctrl+C` quit debounce window.

## 6. Required Assertions

Combine the applicable assertions below for each scenario rather than checking only the process exit code:

- CLI exit code and JSON envelope version, status, and error code;
- `Session`/`Turn` lifecycle state and pending requests;
- Exact `Effect` status transitions and single-use approval consumption;
- Files are mutated exactly once on approval, and never mutated on deny or failure paths;
- Verification evidence and handoff payloads;
- Provider request count, ordering, and tool-result payloads;
- Absence of raw secret values across `stdout`, `stderr`, Provider request bodies, transcripts, and SQLite state;
- Absence of surviving process-group members after timeouts or cancellation;
- Ambiguous execution enters `Unknown` only, never guessing success or auto-retrying;
- Inertness of non-confirming keys on guarded TUI cards, exact confirmation keys, and full terminal-mode restoration.

Assertion failure messages should include redacted `stdout`, `stderr`, or PTY transcripts so failures can be diagnosed both locally and in CI.

## 7. UT 95% / E2E 90% Coverage Rules

### 7.1 Accounting Scope

UT coverage executes crate-local `lib` and `bin` unit tests exclusively, excluding Contract, E2E, and doc tests. E2E coverage executes only the `e2e_portable` and `e2e_unix` final-binary test targets, and `scripts/coverage-e2e.sh` retains exclusively the `*-child-*.profraw` profiles emitted by `CARGO_BIN_EXE_latte-code` subprocesses (discarding in-process library hits from the test runner host binary itself). Each profile cleans and collects measurements independently:

```bash
make coverage-unit # --lib --bins --fail-under-lines 95
make coverage-e2e  # --test e2e_portable --test e2e_unix --fail-under-lines 90
```

Unix PTY and process E2E targets run with a single test thread in both the `Makefile` and CI to prevent cross-scenario contention over terminals, signals, and process groups; within each scenario, synchronization must still rely on observable events and bounded timeouts rather than fixed sleeps.

To inspect uncovered lines locally, generate an HTML report:

```bash
cargo llvm-cov clean --workspace
cargo llvm-cov --workspace --all-features --lib --bins --html
```

Lines hit only during E2E do not count toward the 95% UT floor, and lines hit by UT, Contract tests, or direct internal API calls do not count toward the 90% final-binary E2E floor. Never game coverage gates by widening exclusion regexes, deleting assertions, shifting tests across tiers, or measuring only easy-to-cover packages.

### 7.2 Required Gates

All three coverage gates are independent and all three must pass:

1. `make coverage-unit`: Workspace-wide UT-only line coverage `>= 95%`;
2. `make coverage-e2e`: Final-binary E2E line coverage `>= 90%`;
3. `make coverage-total`: All-targets line coverage `>= 90%`.

`make coverage` runs all three gates sequentially and cleans profiling data before each step so hits from one tier never contaminate the next. Beyond keeping workspace-wide floors green, new or modified functional code must directly cover its own success, boundary, typed-failure, and applicable safety-negative paths.

Reviews should attach the UT-only coverage summary and verify newly added or modified executable lines against the HTML report. Whenever tooling cannot compute diff coverage automatically, inspect touched functional code line by line; "no data" does not mean passing.

## 8. Naming and Stability

- Test names must describe both the user journey and the expected outcome, for example `write_file_deny_never_mutates_and_never_reenters_the_provider`;
- Avoid opaque names lacking behavioral intent such as `test_1` or `happy_path`;
- Each test creates its own `Scenario` without sharing TCP ports, `HOME`, SQLite files, or mutable global state;
- Synchronize on domain events, public projections, file materialization, or `ScriptedProvider` call barriers;
- Bound every wait with an explicit deadline and emit actionable evidence on timeout;
- Required E2E tests forbid `#[ignore]`, conditional skips, public network access, and live credentials;
- Before promoting a new portable E2E test to required status, run it 10 consecutive times with zero flakes on Linux, macOS, and Windows; run new Unix E2E tests 10 consecutive times with zero flakes on both Linux and macOS.

## 9. Pre-Completion Checklist

A feature is complete only when every item below is satisfied:

- [ ] The feature acceptance matrix explicitly defines both the happy path and negative paths;
- [ ] Unit tests exist at the lowest responsible module;
- [ ] Workspace-wide UT-only line coverage is at least 95%;
- [ ] Workspace-wide final-binary E2E line coverage is at least 90%;
- [ ] Newly added or modified functional code is directly covered by corresponding UT and E2E tests;
- [ ] At least one final-binary E2E test covers the primary user journey;
- [ ] Permission, security, recovery, and verification changes include explicit negative assertions;
- [ ] E2E tests do not rely on the public network, live API keys, fixed sleeps, or `#[ignore]`;
- [ ] Child processes, process groups, PTY handles, and Provider fixtures clean up reliably on failure;
- [ ] `make test-unit`, `make test-contract`, and the applicable portable/Unix E2E targets pass;
- [ ] `make coverage` and `make ci` pass;
- [ ] Behavior documentation is updated in lockstep (formal docs are maintained in English only).
