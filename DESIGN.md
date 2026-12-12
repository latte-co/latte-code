# Latte TUI Design Language & Control System (`DESIGN.md`)

This document is the authoritative visual, cell-grid geometric, optical-surface,
interaction, and **widget-abstraction** specification for **Latte Code**
([`crates/latte-tui`](crates/latte-tui/src/lib.rs)).

**Core Rule — Component-First, Token-First, Cell-Grid Native:**
Every view, pane, stream item, reader, floating picker, and safety gate **must**
compose stateless primitives from [`crates/latte-tui/src/ui/`](crates/latte-tui/src/ui/mod.rs)
and semantic tokens from [`crates/latte-tui/src/theme.rs`](crates/latte-tui/src/theme.rs).
Feature reducers ([`session.rs`](crates/latte-tui/src/session.rs)) must never
format ad-hoc `Span` layouts, invent new cursor/status symbols, hardcode
`Color::Rgb(...)`, or draw full-screen / centered modal dialogs.

---

## 1. Physics of the Terminal Medium (Design Language Foundations)

Unlike GUI WebViews—which rely on variable font sizes (`11px–20px`), `1px` hairlines
inside `32px` buttons, and Gaussian drop shadows—a terminal is a **uniform
character-cell grid `(col, row)`** where every line shares one font height and a
box border (`╭─╮`) consumes **2 full rows** of vertical space. A native TUI
design language must express hierarchy through **surface planes, ink luminosity,
cell-grid rhythm, and canonical glyphs** rather than stacked borders.

### 1.1 Four Host-Adaptive Optical Planes (`SurfacePlanes`)

| Plane | Token | Dark (`TrueColor`) | Light (`TrueColor`) | `Ansi16` / `NO_COLOR` | Role & Boundary Rule |
| --- | --- | --- | --- | --- | --- |
| **`P0` Host Canvas** | `plane.canvas` | `Color::Reset` | `Color::Reset` | `Reset` | Primary conversation stage. Inherits the user's native terminal background, blur, and opacity. |
| **`P1` Recessed** | `plane.recessed` | `Color::Reset` | `Color::Reset` | `Reset` | Right workspace pane (`SplitShell` right slot) and inline code/command wells. Separated from `P0` by a `1ch` `│` hairline—never painted over the host background. |
| **`P2` Soft Prompt** | `plane.soft` | `Color::Reset` | `Color::Reset` | `Reset` | Borderless user prompt block (`SurfaceBlock`) anchored by a `›` `accent.focus` chevron on a shared `2ch` left gutter and `BOLD` typography on transparent canvas. |
| **`P3` Framed Focal** | `plane.elevated` | `Color::Reset` | `Color::Reset` | `Reset` + `╭─╮` | **Restrained Neutral Frame Law**: Focused `Composer`, `FloatTray` perimeters, and focused `SplitShell` dividers use `theme.focus_border()` (`#565660` pure neutral zinc hairline—never loud neon blue or warm brown); `Composer` steps down to `ink.border` (`#303036`) whenever a `FloatTray` opens above it, and `SafetyTray` replaces `Composer` in-place during blocking approval/reconciliation gates. |

### 1.2 Four-Rung Ink Hierarchy (`InkScale`)

Because all terminal text shares one cell height, typographic hierarchy is
governed strictly by **4 perceptual ink rungs × 2 modifiers (`BOLD`, `DIM`)**:

| Rung | Token | Dark | Light | `NO_COLOR` | Mandatory Scope |
| --- | --- | --- | --- | --- | --- |
| **1. Primary** | `ink.primary` | `#E4E4E7` | `#18181B` | `Reset` (`+BOLD` on anchors) | Assistant prose, user input, active tab, `FloatTray` title, selected row title, keycap letters `[y]`. |
| **2. Secondary** | `ink.secondary` | `#A8A8B0` | `#4A4A52` | `Reset` | File paths, code context, command strings, active tab counts, unfocused interactive labels. |
| **3. Muted** | `ink.muted` | `#74747C` | `#6E6E77` | `DIM` | Folded trajectory summaries, step verbs (`Read`/`Edit`), inactive tabs, placeholders, `WhisperBar`. |
| **4. Faint** | `ink.faint` | `#52525A` | `#9A9AA3` | `DIM` | Line numbers, ` · ` separators, parent-directory suffixes, embedded context usage, disabled reasons. |

### 1.3 Four Surgical Semantic Accents (`SemanticAccents`)

90% of cells at rest use only `SurfacePlanes` + `InkScale`. Color appears strictly
for semantic state:

| Accent | Token | Dark | Light | `Ansi16` | Role |
| --- | --- | --- | --- | --- | --- |
| **Focus** | `accent.focus` | `#7CA6F2` | `#2B5CD9` | `Blue` | **Rime Ice-Blue Micro-Accent** (aligned with Continue / `latte-lens`, never applied to wide borders): `Composer` & `SurfaceBlock` `›` chevron, active list selection `›`, `‹` breadcrumb return, and cited code lines. Headings use pure white `#F4F4F6` (`BOLD`), while inline code & `@path` chips use soft rime ice-blue `#8AB8E6`. |
| **Positive** | `accent.positive` | `#6BC48D` | `#1E7E48` | `Green` | Running `•••` pulse, passed check `✓`, diff addition `+` & `▎`. |
| **Caution** | `accent.caution` | `#E5B567` | `#B57614` | `Yellow` | `SafetyTray` perimeter (`⏸` approval / `?` reconcile), `Full-auto` posture label, Git modified `M`. |
| **Danger** | `accent.danger` | `#E57373` | `#C93B3B` | `Red` | Failed step/turn `✕`, diff deletion `-` & `▎`, destructive confirmation. |

### 1.4 Cell-Grid Geometry & Three-Tier Row-Height Matrix

1. **Horizontal Grid & Single Vertical Ruler**:
   - Stage inset: `3ch` on wide/medium viewports, `2ch` on narrow viewports (`width <= 75`).
   - Child indentation (`TreeRow` depth, tool wells): **`2ch` pure whitespace per level** (no `├──` tree rails).
2. **Three-Tier Row-Height Matrix**:
   - **Tier S — `1 Row` (`Inline & Bar Controls`)**: `HeaderBar`, `WhisperBar`,
     `TabStrip`, `Segmented`, `BreadcrumbBar`, `KeyAction`, `ListRow`, `TreeRow`,
     `StepRow`, `DisclosureRow`, `FilterInput`, `QueueBar`. **Never wrap a TUI
     button, tab, or list row in a 3-row border.**
   - **Tier M — `N + 0 Rows` (`Flush Surface Blocks`)**: `SurfaceBlock`,
     `CodeReader`, `DiffReader`, `LogReader` — pure content rows on `P1`/`P2`
     without top/bottom box borders.
   - **Tier L — `N + 2 Rows` (`Framed Focal Containers`)**: `Composer` (`1..=5`
     inner prompt rows + `2` border rows, zero inner horizontal rule) and
     `FloatTray` / `SafetyTray` (`1..=7` inner rows + `2` border rows).

### 1.5 Closed Canonical Glyph Vocabulary (`theme::glyph`, Zero Nerd Fonts)

Every control uses this exact 12-glyph vocabulary (all width-`1` in UTF-8 / CJK
locales):

| Intent | Glyph | Rule |
| --- | --- | --- |
| Editor / filter lead | `›` | Leading sigil inside `Composer`, `FilterInput`, and selected `StepRow` |
| Disclosure state | `▸` / `▾` | Collapsed / expanded `DisclosureRow` & directory `TreeRow` |
| Back / stepper | `‹` / `›` | Drill-down return (`‹ Changes`, `‹ Files`) and prev/next file steppers |
| Active wave pulse | `•••` | Traveling 3-dot Rime Ice-Blue wave (`pulse_wave_spans`, `180ms` tick while active; `Idle` = **empty string** / `0` FPS) |
| Active tool prompt | `>_` | Two-cell breathing terminal prompt (`terminal_prompt_spans`) on active `StepState::Running` tool rows |
| Human gate | `⏸` | `WaitingPermission` / `WaitingInput` |
| Unknown outcome | `?` | `ReconciliationRequired` / `Disconnected` (never infer `✓`) |
| Passed check | `✓` | Verification `Checks` only—**omitted** on normal completed `StepRow`s |
| Failure | `✕` | Failed `StepRow`, turn failure, or failed check |
| Active binding | `●` | Currently bound model/session in `ListRow` (inactive = empty) |
| Polarity / cite rail | `▎` | Leftmost cell on `+`/`-`/cited lines in `DiffReader` & `CodeReader` |
| Pane quick-controls | `↻` `»` `«` | Fixed top-right sidebar actions (`↻` refresh, same-cell hide `»` / show `«`) + clickable footer `Elastic` / `Pinned 50%` |
| Inline separator | ` · ` | Faint middot separating metadata tokens in `HeaderBar` & `WhisperBar` |
| Box perimeter | `╭ ╮ ╰ ╯ ─ │` | Rounded corners for `P3` frames; straight `│` / `─` for `1ch` splits |

---

## 2. Complete TUI Control Catalog (`crates/latte-tui/src/ui/`)

Every screen in Latte Code is assembled strictly from **8 control modules**.
Each primitive implements pure rendering against `(frame: &mut Frame, area: Rect, theme: &Theme)`
and returns typed mouse hitboxes without performing I/O:

- [`ui/shell.rs`](crates/latte-tui/src/ui/shell.rs): `SplitShell`, `SplitMode`, `SplitGeometry`, `HeaderBar`, `WhisperBar`
- [`ui/nav.rs`](crates/latte-tui/src/ui/nav.rs): `TabStrip`, `TabItem`, `TabHitboxes`, `Segmented`, `SegmentedHitboxes`, `BreadcrumbBar`, `BreadcrumbHitboxes`
- [`ui/action.rs`](crates/latte-tui/src/ui/action.rs): `KeyAction`, `ActionVariant`, `ActionState`, `Kbd`, `TokenChip`, `tokenize_inline_chips`, `DiffStat`, `StatusSignal`, `pulse_wave_spans`, `terminal_prompt_spans`
- [`ui/list.rs`](crates/latte-tui/src/ui/list.rs): `ListRow`, `TreeRow`, `StepRow`, `StepState`, `SectionLabel`
- [`ui/surface.rs`](crates/latte-tui/src/ui/surface.rs): `SurfaceBlock`, `DisclosureRow`, `MarkdownProse`
- [`ui/reader.rs`](crates/latte-tui/src/ui/reader.rs): `CodeReader`, `DiffReader`, `LogReader`, `LineSelection`
- [`ui/input.rs`](crates/latte-tui/src/ui/input.rs): `Composer`, `ComposerState`, `FilterInput`, `QueueBar`
- [`ui/float.rs`](crates/latte-tui/src/ui/float.rs): `FloatTray`, `SafetyTray`, `SafetyKind`, `EmptyState`

### Detailed Control Contracts

1. **Full-Width Dual-Pane Pair Workbench (`SplitShell`)**:
   - Spans `100%` of the terminal width (`Left P0 Stage` + `1ch` vertical hairline `│` + `Right P1 Workspace`) on transparent `Color::Reset` host surfaces, unified under a 1-row top bar and a continuous horizontal `───┼───` hairline (embedding quiet `Context N%` token usage on the left).
   - **Elastic Asymmetric Split & Top-Right Quick-Controls**: Defaults to a `~30%` Index Rail (`Changes` filename-first + `Checks` | `Files` with `↻` refresh and `»` hide at top-right, plus clickable `Elastic`/`Pinned 50%` in the footer). Drilling into a file diff, source preview, or check log elastically widens the Right Pane to a `~54%` single-scroll Reader (`BreadcrumbBar` + `Segmented` + `»` + `DiffReader`/`CodeReader`/`LogReader` + `WhisperBar`), stripping raw `git diff` plumbing headers (`diff --git`, `index`, `---`, `+++`) while wrapping left-pane GFM table cells across up to 3 lines so prose never clips with `…`. When hidden, `HeaderBar` renders `^B Pane «` at the exact same top-right coordinates (`width - 3 .. width, row 0`). `< 104` columns auto-collapses the Right Pane cleanly.
   - **Always-On Mouse Capture & Drag-to-Copy (`clipboard.rs`)**: Terminal mouse capture is enabled by default at startup (`LATTE_TUI_MOUSE_CAPTURE=0` opts out; `Ctrl+Y` toggles at runtime). Dragging across Left Transcript prose or Right Reader code/diff/log content highlights cells with `REVERSED` and copies clean pane-bounded text (excluding line-number gutters) on mouse release via dual native OS clipboard (`pbcopy`/`wl-copy`/`xclip`/`xsel`/`clip.exe`) + `OSC 52`.
   - **Live Agent Follow**: During `WaitingPermission` on `edit_file` or `write_file`, the Right Pane automatically previews the proposed synthetic unified diff (`‹ Approval  path  +add -del`) unless manual user navigation (`viewer_manual_override`) occurred during the turn.
   - **Bi-Directional `@path:line` Citation**: Moving `LineSelection` (`j/k`, `J/K` or `Shift+Up`/`Shift+Down` for ranges) inside `DiffReader` or `CodeReader` and pressing `@` (or clicking the left line-number gutter) cites `@path:line` or `@path:start-end` into `Composer` and returns focus to `Composer`.
2. **Unified Trays (`FloatTray` Above Composer & In-Place `SafetyTray` — Zero Full-Screen Modals)**:
   - `/` slash suggestions, `Ctrl+P` commands, `@` workspace file mentions, `Ctrl+S` sessions, `Ctrl+K` models, and `/help` (`?` shortcuts) anchor `0` rows directly above `Composer` (`width = composer.width`) while `Composer` dims its own border to `ink.border`, avoiding stacked focus rings.
   - Blocking `SafetyTray` gates (`Approval`, `Reconcile`) replace `Composer` in-place (`>= 12` rows) with an amber perimeter. Untouched `Enter` and bracketed/clipboard paste events are strictly inert on `Approval` and `Reconcile` so pasted text can never grant or escalate permissions; `Approval` supports direct key events for case-insensitive `y`/`a`/`n` (including `Shift`/CapsLock, numeric `1`/`2`/`3`, `Esc` deny, and fullwidth key equivalents), explicit `Left`/`Right`/`Tab` focus navigation confirmed with `Enter`/`Space`, non-conflicting `PgUp`/`PgDn`, `Alt+↑`/`↓`, `Alt+←`/`→`, and mouse-wheel right-pane preview scrolling, and zero-drift `SafetyTrayLayout` mouse hitboxes covering all three action chips (`[y] Allow once`, `[a] Auto-edit`/`Full-auto`, `[n] Deny`). `Reconcile` uses two-step `Ctrl+R` -> `Ctrl+A` (plus shared mouse hitboxes).
3. **Continue-Aligned Live Execution Motion & Phase-Aware `WorkingStatus` (`0` FPS at Rest)**:
   - **Zero-Idle-Cost Animation Cadence**: `SessionUiInput::Tick` advances `anim_frame` every `180ms` (~5.5 FPS) **strictly** while connected and actively working (`pending_submission`, `pending_compaction`, or `SessionLifecycle::Running`); once `Ready`, `WaitingPermission`, or `Disconnected`, ticking halts completely.
   - **Two-Sigil Motion Grammar & Bidirectional Disclosure**: Active `StepRow`s (`StepState::Running`) animate a 2-cell breathing emerald terminal prompt (`>_`) with deduplicated tool verbs (`List .`, `Edit path`, `Bash cmd`, `Git diff working tree`) and indented `↳` live `ToolProgress` lines; folded clusters include total step counts (`· N steps · ^O details`), and clicking any collapsed/expanded tool row or `▸ Thought` / `▾ Thinking…` `DisclosureRow` bidirectionally expands and collapses its recessed detail well (`^O details` ⇄ `^O hide`).
   - **Reported-Only `WorkingStatus` Tail Row & Streaming Thinking Blocks**: Mirroring Continue's `executionStatus.ts`, the tail of an active turn always surfaces a traveling 3-dot Rime Ice-Blue wave (`•••`) with reported phase copy (`Sending prompt…`, `Waiting for response…`, `Thinking…` when live `ThinkingDelta` tokens stream, `Exploring files…`, `Reading file…`, `Searching workspace…`, `Running command…`, `Editing file…`, `Generating response…`, `Retrying response · provider attempt N…`, or `? Connection lost · awaiting runtime state`) plus a compact elapsed badge (`4s`, `1m 15s`) after `1s`. Live reasoning streams inside a collapsible `▾ Thinking…` disclosure well and folds into a calm 1-row `▸ Thought · <summary>` disclosure once durable.

---

## 3. Canonical Keymap

| Scope | Key | Control Target & Action |
| --- | --- | --- |
| **Global** | `Ctrl+B` (`F3` / `Ctrl+I`) | `SplitShell`: Show / hide Right Workspace Pane |
| **Global** | `Ctrl+]` | `SplitShell`: Toggle keyboard focus `Composer ⇄ Right Pane` (`Esc` returns to `Composer`) |
| **Global** | `Ctrl+\` (or `z` in Right) | `SplitShell`: Toggle `Elastic (30% ⇄ 54%)` vs `Pinned (50%)` mode |
| **Global** | `Ctrl+S` · `Ctrl+K` · `Ctrl+P` | `FloatTray`: Open `Sessions` · `Models` · `Commands` above `Composer` |
| **Global** | `Ctrl+O` (or row click) | `DisclosureRow` / `StepRow`: Toggle inline tool and `Thought` disclosure details |
| **Global** | `Ctrl+Y` | Toggle `Mouse: UI Click & Scroll` ⇄ `Mouse: Native Terminal Select` |
| **Global** | `Ctrl+C` · `Ctrl+Q` / `F10` | Cancel active turn (`2x` within `2s` exits) · Quit Latte Code |
| **Composer** | `Enter` / `Shift+Enter` | Submit (`Enter` inert on `Approval`/`Reconcile`) / Insert newline |
| **Composer** | `Shift+Tab` | Cycle `Ask -> Auto-edit -> Full-auto` permission posture |
| **Composer** | `/` · `@` | Open `FloatTray::Suggestions` · `FloatTray::Files` |
| **Right Pane** | `1` / `2` · `↑/↓` (`j/k`) · `Enter` | Switch `Changes`/`Files` tab · Move row/line selection · Drill into Reader |
| **Right Pane** | `J` / `K` (`Shift+↑/↓`) | Extend multi-line `LineSelection` range inside `DiffReader` / `CodeReader` |
| **Right Pane** | `Esc` / `h` · `[` / `]` · `d` / `p` | Collapse Reader back to `30%` Rail · Prev/next file · Switch `Diff`/`File` mode |
| **Right Pane** | `@` (or gutter click) | Cite selected `@path:line` or `@path:start-end` `TokenChip` into `Composer` |
