# Local Development Guide

This guide explains how to build, test, and verify the Rust implementation of Latte Code locally. The project has no Node.js, npm, or TypeScript toolchain dependencies.

## Environment Setup

Install Rust (via `rustup` is recommended). The repository's `rust-toolchain.toml` automatically selects the pinned toolchain and declares the `rustfmt` and `clippy` components.

Before developing for the first time, run:

```bash
make setup
```

This installs or verifies:

- `rustfmt`
- `clippy`
- `llvm-tools-preview`
- `cargo-llvm-cov`
- `cargo-deny`

The bootstrap script skips reinstalling Cargo tools that are already available.

## Common Commands

```bash
make build             # Compile the entire workspace
make test-unit         # Run crate-local unit tests (including bin test compilation)
make test-contract     # Run public contract/component targets
make test-e2e-portable # Run cross-platform final-binary CLI/Provider/SQLite E2E tests
make test-e2e-unix     # Run Linux/macOS PTY/process E2E tests
make test-e2e          # Combine both E2E suites on Unix
make test-doc          # Run Rustdoc tests
make test-all          # Run test inventory and all test layers above
make test              # Compatibility alias for test-all
make check             # fmt + check + Clippy + Rustdoc
make lint-ci           # actionlint workflow syntax + ShellCheck shell analysis
make coverage-unit     # UT-only line coverage >= 95%
make coverage-e2e      # Final-binary E2E line coverage >= 90%
make coverage-total    # All-targets line coverage >= 90%
make coverage          # Run all three independent coverage gates sequentially
make deny              # Audit security advisories, licenses, and dependency sources
make ci                # Reproduce the full local CI gate
make release           # Build the release binary
```

To inspect all Makefile targets:

```bash
make help
```

You can also invoke the scripts directly:

```bash
./scripts/bootstrap.sh
./scripts/check.sh
./scripts/test.sh
./scripts/ci-local.sh
```

Every script switches to the repository root first, so it can be invoked from any working directory.

## Running the Binary

```bash
make tui
make run ARGS='--help'
make run ARGS='--json list'
```

The CLI and TUI load built-in application defaults first, then recursively overlay `$HOME/.latte/latte-code.jsonc` followed by `<workspace>/.latte/latte-code.jsonc`. Providers and models must be configured explicitly; Latte Code does not ship any built-in Provider or model. On key collisions, the workspace layer wins; arrays, scalars, and each Provider's complete `models` catalog replace the earlier layer wholesale. Before running a real `run`, `resume`, or TUI turn, export any secret referenced by the merged configuration. To configure the current workspace:

```bash
mkdir -p .latte
cp latte-code.config.example.jsonc .latte/latte-code.jsonc
# Required only when api_key uses an environment-variable reference:
export OPENAI_API_KEY='...'
```

Both user and workspace configuration files may specify only the keys they override, except that a Provider's `models` object is a complete catalog that replaces the earlier layer as a unit. In `.latte/latte-code.jsonc`, set the single global `default_model` to a `provider/model` identifier (for example, `primary/model-id`), along with `providers.<name>`, `database.path`, and optional `verification` (when omitted, no automatic end-of-turn verification runs; when explicitly configured and failing, the turn records a retryable failure while the Session stays `Ready` for follow-up turns). Built-in defaults enable `elide_then_summarize` compaction and `streaming: true` output, and support `--permission-mode <ask|auto-edit|full-auto>` (plus the `--auto` shorthand) on `tui`, `run`, and `resume`, as well as interactive switching via `/mode` and `Shift+Tab` inside the TUI. Each Provider's `models` object defines the full model catalog displayed under that Provider group in TUI `/model`: the map key is the wire model ID sent to the Provider, optional `name` is used only for display and search, and nested `options` follow that Provider type's strict schema. OpenAI Chat options currently accept `context_window`, `reasoning_effort`, `temperature`, and `max_tokens`, where `context_window` is pinned into the Session binding contract for context management and compaction. Other Provider types may define distinct option keys. A string array remains shorthand for models without display names or option overrides. Providers do not declare their own default model; selected model options participate in the Session binding fingerprint while display names do not, and request options are interpreted solely by the selected Provider implementation. `api_key` accepts either a literal string or `{ source: "env", name: "OPENAI_API_KEY" }`; environment variables are resolved only when making a Provider call. Inline credentials remain in the user's own JSONC source file and never enter `Debug` output, Session bindings, fingerprints, transcripts, SQLite state, or regular Effect records; restrict files containing inline credentials to owner-only read permissions. `database.path` is used solely to locate and idempotently import legacy workspace databases and cannot redirect new state. `${NAME}` placeholders in `latte-engine::config` and `.latte/latte-engine.jsonc` exist strictly for embedded library integrations and are not a CLI/TUI configuration surface. When the workspace layer sets `providers.*.base_url` or `endpoint` while cross-layer credentials exist (a home-layer `api_key` or an environment variable referenced by the merged configuration), startup fails closed rather than sending secrets to that endpoint; only the HOME layer can opt in per Provider via `trust_repo_endpoint: true`, and the workspace layer cannot self-certify trust.

Read-only inspection commands (`list`, `show`, `context`), waiting-state cancellation, and `Unknown` reconciliation do not require Provider credentials.

## Test Layers

- **Crate-local unit tests**: state machines, storage, permissions, tools, process supervision, and the TUI reducer, executed via `make test-unit`.
- **Contract / component tests**: public Engine lifecycle, protocol, and repository contracts, executed via `make test-contract`.
- **Portable final-binary E2E**: cross-platform real CLI, loopback Provider, and SQLite persistence journeys on Linux, macOS, and Windows, executed via `make test-e2e-portable`; Windows never skips the target.
- **Unix final-binary E2E**: PTY, process-group, signal, symlink, and Unix verification journeys, executed via `make test-e2e-unix`.
- **Doc tests**: compile-fail and public authority API boundary checks.
- **Markdown link tests**: verify that local links across `README.md`, `AGENTS.md`, and `docs/` resolve cleanly.
- **Coverage**: UT-only, final-binary E2E, and all-targets line coverage are measured independently with minimum floors of 95%, 90%, and 90%, respectively.

Every change that adds or modifies product behavior must include both unit tests at the lowest responsible layer and at least one final-binary E2E test. Directory layout, harnesses, synchronization rules, assertion checklists, and anti-patterns are documented in the [E2E Authoring Guide](docs/testing/e2e-authoring-guide.md).

UT and E2E coverage gates use strictly separated instrumentation profiles and cannot be merged or substituted for one another:

```bash
make coverage-unit
make coverage-e2e
```

Workspace-wide UT-only line coverage must stay `>= 95%`, and final-binary E2E line coverage must stay `>= 90%`. Newly added or modified functional code must also be directly exercised by tests at its corresponding responsibility layer rather than relying on unrelated existing coverage to stay above the global floor. The all-targets `>= 90%` gate remains in effect; `make coverage` runs all three gates sequentially and cleans raw profile artifacts before each run to prevent cross-layer contamination.

## Relationship to CI

`make ci` is the complete local pre-push check mirroring formatting, Clippy, tests, documentation, the three independent coverage gates, and dependency auditing in `.github/workflows/ci.yml`. All changes must land via a topic branch and a pull request targeting `main`; direct pushes to `main` are prohibited.

GitHub Actions runs on pushes to `main`, pull requests targeting `main`, the merge queue, and manual dispatch. New commits on a PR cancel superseded runs for that PR, whereas `main` and merge-queue runs are never auto-cancelled. Underlying jobs remain individually visible, including:

- Per-platform (Linux, macOS, Windows) `cargo check`, Clippy `-D warnings`, UT, Contract, portable final-binary E2E, and `latte-code` release build;
- Linux and macOS Unix PTY/process final-binary E2E;
- Rust 1.93 MSRV, `actionlint` 1.7.12, ShellCheck, Documentation tests, and Dependency audit;
- Independent `Coverage - UT (95%)`, `Coverage - E2E (90%)`, and `Coverage - total (90%)` status checks.

The stable aggregate job `PR Gate` evaluates every dependency job with fail-closed semantics: any failed, cancelled, or skipped upstream job fails the gate rather than producing a false green. Repository branch protection or rulesets should require only `PR Gate` as the required status check while leaving individual jobs visible for failure diagnosis.

`.github/workflows/ci.yml` defines the check and aggregation logic, while branch protection and rulesets are remote GitHub settings. Do not claim required-check enforcement is active until the remote repository explicitly requires `PR Gate`.

Cross-platform release builds participate in `PR Gate`, proving compilation without substituting for release smoke testing. Cargo CI invocations pass `--locked` wherever supported.

Process supervision and handle-safe filesystem mutations on Windows currently fail closed at runtime; portable E2E therefore exercises the CLI, SQLite state, HTTP 200 input requests, and typed terminal Provider failures without fabricating verification success. Full successful verification, PTY, and process-group scenarios are enforced by the Linux and macOS gates.

`make ci` invokes `scripts/lint-ci.sh`, which uses locally installed `actionlint` and ShellCheck when present and otherwise falls back to pinned Docker images (`actionlint` 1.7.12, ShellCheck 0.11.0). The hosted `Repository quality` CI job runs the same two static analyzers directly.

## Local State and Cleanup

Runtime state defaults to `$HOME/.latte/latte-code/state.db`, with append-only per-Session JSONL transcripts stored under `sessions/` in the same home directory; set the absolute-path environment variable `LATTE_CODE_HOME` to override the product home. Build artifacts live under `target/`.

```bash
make clean
rm -rf .latte   # Run only when you explicitly want to discard local workspace state
```

Never commit Provider credentials, `.env` files, SQLite state, logs, or raw coverage profile data to the repository.
