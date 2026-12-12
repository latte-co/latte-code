//! Interactive `TestBackend` screen harness for deterministic TUI unit tests.
//!
//! Keeps a persistent [`Terminal<TestBackend>`] synchronized with
//! [`SessionUiModel`] across multi-step key, paste, mouse, resize, and
//! projection transitions while exposing wide-character-accurate 2D screen,
//! cursor, and cell-style assertions.

use std::fmt::Write as _;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::{Buffer, Cell, CellWidth},
    layout::Rect,
};

use crate::session::{
    SessionStartupPresentation, SessionUiAction, SessionUiInput, SessionUiModel, reduce, render,
};

/// Immutable 2D snapshot of one rendered `TestBackend` frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RenderedScreen {
    buffer: Buffer,
    cursor_position: Option<(u16, u16)>,
}

impl RenderedScreen {
    /// Returns `(width, height)` in terminal cells.
    pub(crate) const fn size(&self) -> (u16, u16) {
        (self.buffer.area.width, self.buffer.area.height)
    }

    /// Returns `Some((col, row))` when the frame left the terminal cursor visible.
    pub(crate) const fn cursor_position(&self) -> Option<(u16, u16)> {
        self.cursor_position
    }

    /// Returns the underlying Ratatui cell buffer.
    pub(crate) const fn buffer(&self) -> &Buffer {
        &self.buffer
    }

    /// Returns the cell at `(col, row)` when inside the frame bounds.
    pub(crate) fn cell(&self, col: u16, row: u16) -> Option<&Cell> {
        (col < self.buffer.area.width && row < self.buffer.area.height)
            .then(|| &self.buffer[(col, row)])
    }

    /// Extracts the visible text of `row` (`0`-indexed), skipping wide-grapheme
    /// trailing spacer cells and trimming trailing ASCII spaces.
    pub(crate) fn row_text(&self, row: u16) -> String {
        self.slice_row_trimmed(row, 0, self.buffer.area.width)
    }

    /// Returns all visible rows (`0..height`) with trailing spaces trimmed.
    pub(crate) fn rows(&self) -> Vec<String> {
        (0..self.buffer.area.height)
            .map(|row| self.row_text(row))
            .collect()
    }

    /// Returns the 2D screen text with one `\n` between visual rows.
    pub(crate) fn text(&self) -> String {
        self.rows().join("\n")
    }

    /// Extracts trimmed lines from a rectangular sub-area of the frame.
    pub(crate) fn region_text(&self, area: Rect) -> String {
        let clipped = area.intersection(self.buffer.area);
        (clipped.y..clipped.y.saturating_add(clipped.height))
            .map(|row| self.slice_row_trimmed(row, clipped.x, clipped.width))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Checks whether `needle` appears anywhere on the 2D screen.
    pub(crate) fn contains(&self, needle: &str) -> bool {
        self.text().contains(needle)
    }

    /// Counts non-overlapping occurrences of `needle` across the 2D screen.
    pub(crate) fn count_occurrences(&self, needle: &str) -> usize {
        self.text().matches(needle).count()
    }

    /// Returns every `(row_index, row_text)` pair whose rendered text contains `needle`.
    pub(crate) fn find_rows(&self, needle: &str) -> Vec<(u16, String)> {
        (0..self.buffer.area.height)
            .filter_map(|row| {
                let text = self.row_text(row);
                text.contains(needle).then_some((row, text))
            })
            .collect()
    }

    /// Checks whether any cell in `row` satisfies `predicate` (for example foreground,
    /// background, bold, or reversed highlight state).
    pub(crate) fn row_has_cell(&self, row: u16, mut predicate: impl FnMut(&Cell) -> bool) -> bool {
        if row >= self.buffer.area.height {
            return false;
        }
        (0..self.buffer.area.width).any(|col| predicate(&self.buffer[(col, row)]))
    }

    /// Formats a numbered 2D screen dump with cursor metadata for failure diagnostics.
    pub(crate) fn frame_dump(&self) -> String {
        let (width, height) = self.size();
        let mut dump = String::new();
        let _ = writeln!(
            dump,
            "screen {width}x{height} cursor={:?}",
            self.cursor_position
        );
        for row in 0..height {
            let line = self.row_text(row);
            let _ = writeln!(dump, "{row:02} | {line}");
        }
        dump
    }

    fn slice_row_trimmed(&self, row: u16, start_col: u16, width: u16) -> String {
        if row >= self.buffer.area.height || start_col >= self.buffer.area.width || width == 0 {
            return String::new();
        }
        let end_col = start_col.saturating_add(width).min(self.buffer.area.width);
        let mut line = String::with_capacity(usize::from(end_col - start_col));
        let mut skip: u16 = 0;
        for col in start_col..end_col {
            let cell = &self.buffer[(col, row)];
            if skip == 0 {
                line.push_str(cell.symbol());
            }
            skip = skip.max(cell.cell_width()).saturating_sub(1);
        }
        line.trim_end_matches(' ').to_owned()
    }
}

/// Stateful driver pairing [`SessionUiModel`] with a persistent [`Terminal<TestBackend>`].
pub(crate) struct TuiTestHarness {
    model: SessionUiModel,
    terminal: Terminal<TestBackend>,
    actions: Vec<SessionUiAction>,
}

impl TuiTestHarness {
    /// Creates an interactive harness with default startup state at `(width, height)`.
    pub(crate) fn new(width: u16, height: u16) -> Self {
        Self::with_model(SessionUiModel::default(), width, height)
    }

    /// Creates an interactive harness configured with explicit startup presentation metadata.
    pub(crate) fn with_startup(
        startup: SessionStartupPresentation,
        width: u16,
        height: u16,
    ) -> Self {
        Self::with_model(SessionUiModel::with_startup(startup), width, height)
    }

    /// Wraps an existing [`SessionUiModel`] in a persistent [`TestBackend`] terminal.
    pub(crate) fn with_model(mut model: SessionUiModel, width: u16, height: u16) -> Self {
        model.size = (width, height);
        let terminal =
            Terminal::new(TestBackend::new(width, height)).expect("TestBackend terminal is total");
        Self {
            model,
            terminal,
            actions: Vec::new(),
        }
    }

    /// Borrows the current UI model state.
    pub(crate) const fn model(&self) -> &SessionUiModel {
        &self.model
    }

    /// Mutably borrows the current UI model state.
    pub(crate) const fn model_mut(&mut self) -> &mut SessionUiModel {
        &mut self.model
    }

    /// Draws the current model onto the persistent `TestBackend` and commits
    /// [`SessionUiInput::FrameRendered`] just like the production event loop.
    pub(crate) fn render_frame(&mut self) -> RenderedScreen {
        self.terminal
            .draw(|frame| render(frame, &self.model))
            .expect("TestBackend draw is infallible");
        let backend = self.terminal.backend();
        let buffer = backend.buffer().clone();
        let cursor_position = backend.cursor_visible().then(|| {
            let pos = backend.cursor_position();
            (pos.x, pos.y)
        });
        let frame_actions = reduce(&mut self.model, SessionUiInput::FrameRendered);
        self.actions.extend(frame_actions);
        RenderedScreen {
            buffer,
            cursor_position,
        }
    }

    /// Dispatches one [`SessionUiInput`] to the reducer and records emitted actions.
    pub(crate) fn dispatch(&mut self, input: SessionUiInput) -> Vec<SessionUiAction> {
        let emitted = reduce(&mut self.model, input);
        self.actions.extend(emitted.clone());
        emitted
    }

    /// Sends a single key event to the reducer.
    pub(crate) fn press_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> Vec<SessionUiAction> {
        self.dispatch(SessionUiInput::Key(KeyEvent::new(code, modifiers)))
    }

    /// Types each character in `text` sequentially with `KeyModifiers::NONE`.
    pub(crate) fn type_text(&mut self, text: &str) -> Vec<SessionUiAction> {
        let mut emitted = Vec::new();
        for ch in text.chars() {
            emitted.extend(self.press_key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        emitted
    }

    /// Dispatches a bracketed-paste payload.
    pub(crate) fn paste(&mut self, text: &str) -> Vec<SessionUiAction> {
        self.dispatch(SessionUiInput::Paste(text.to_owned()))
    }

    /// Sends a mouse wheel scroll-up event at `(column, row)`.
    pub(crate) fn scroll_up(&mut self, column: u16, row: u16) -> Vec<SessionUiAction> {
        self.mouse_scroll(MouseEventKind::ScrollUp, column, row)
    }

    /// Sends a mouse wheel scroll-down event at `(column, row)`.
    pub(crate) fn scroll_down(&mut self, column: u16, row: u16) -> Vec<SessionUiAction> {
        self.mouse_scroll(MouseEventKind::ScrollDown, column, row)
    }

    /// Resizes both the `TestBackend` and `SessionUiModel`, then renders the updated frame.
    pub(crate) fn resize(&mut self, width: u16, height: u16) -> RenderedScreen {
        self.terminal.backend_mut().resize(width, height);
        self.dispatch(SessionUiInput::Resize(width, height));
        self.render_frame()
    }

    /// Drains all [`SessionUiAction`]s accumulated since construction or the last call.
    pub(crate) fn take_actions(&mut self) -> Vec<SessionUiAction> {
        std::mem::take(&mut self.actions)
    }

    fn mouse_scroll(
        &mut self,
        kind: MouseEventKind,
        column: u16,
        row: u16,
    ) -> Vec<SessionUiAction> {
        self.dispatch(SessionUiInput::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{SessionModelOption, SessionPermissionMode};
    use latte_core::{
        IdSource, PermissionMode, SessionId, SessionLifecycle, SessionPendingRequest,
        SessionProviderBinding, SessionSnapshot, SessionTurnStatus, SessionTurnSummary,
        SystemIdSource, TranscriptEntry, TranscriptEntryId, TranscriptKind, TranscriptPage, TurnId,
    };
    use ratatui::style::Modifier;
    use std::collections::BTreeMap;

    fn sample_startup() -> SessionStartupPresentation {
        SessionStartupPresentation {
            default_provider: "main".into(),
            default_model: "mock-model".into(),
            model_catalog: vec![SessionModelOption {
                provider_name: "main".into(),
                model: "mock-model".into(),
                name: Some("Mock Model".into()),
                is_default: true,
            }],
            workspace_display: "~/projects/latte-code".into(),
            permission_mode: SessionPermissionMode::Ask,
        }
    }

    fn sample_binding() -> SessionProviderBinding {
        SessionProviderBinding {
            binding_version: 1,
            provider_name: "main".into(),
            provider_type: "openai-chat".into(),
            protocol: "openai-chat-completions-v1".into(),
            model: "mock-model".into(),
            config_fingerprint: "cfg".into(),
            tools_fingerprint: "tools".into(),
            aliases: BTreeMap::new(),
            credential_ref_id: "env:OPENAI_API_KEY".into(),
            data_scope_id: "workspace".into(),
            credential_generation: 1,
        }
    }

    fn make_entry(
        ids: &SystemIdSource,
        seq: u64,
        kind: TranscriptKind,
        text: &str,
    ) -> TranscriptEntry {
        TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
            sequence: seq,
            turn_id: None,
            kind,
            text: text.into(),
            payload: None,
            source_key: format!("entry-{seq}"),
            created_at_ms: seq,
        }
    }

    fn sample_ready_session(entries: Vec<TranscriptEntry>) -> SessionSnapshot {
        let ids = SystemIdSource::default();
        let turn_id = TurnId::from_uuid(ids.next_uuid_v7());
        let next_after = entries.last().map(|entry| entry.sequence);
        SessionSnapshot {
            session_id: SessionId::from_uuid(ids.next_uuid_v7()),
            session_revision: 1,
            sequence: next_after.unwrap_or(1),
            lifecycle: SessionLifecycle::Ready,
            permission_mode: PermissionMode::Ask,
            permission_mode_version: 0,
            binding: sample_binding(),
            latest_turn_id: Some(turn_id),
            active_turn_id: None,
            pending: None,
            turns: vec![SessionTurnSummary {
                turn_id,
                parent_turn_id: None,
                turn_ordinal: 0,
                status: SessionTurnStatus::Completed,
                turn_revision: 2,
                completed_at_ms: Some(10),
                failure_code: None,
            }],
            transcript: TranscriptPage {
                entries,
                next_after,
                has_more: false,
            },
            focus: None,
        }
    }

    #[test]
    fn harness_tracks_wide_graphemes_cursor_coordinates_and_composer_submission_reset() {
        let mut harness = TuiTestHarness::with_startup(sample_startup(), 100, 28);
        let idle = harness.render_frame();
        assert_eq!(idle.size(), (100, 28));
        let (initial_x, initial_y) = idle
            .cursor_position()
            .expect("composer cursor is visible on the welcome screen");
        assert!(
            idle.contains("Describe an outcome"),
            "{}",
            idle.frame_dump()
        );

        // Type mixed ASCII + CJK + Emoji wide graphemes and confirm row extraction does not
        // inject spacer blanks between wide cells.
        assert!(harness.type_text("Hi 你好 🙂").is_empty());
        let typed = harness.render_frame();
        let matched = typed.find_rows("Hi 你好 🙂");
        assert_eq!(matched.len(), 1, "{}", typed.frame_dump());
        let (composer_row, _) = matched[0];
        let (after_type_x, after_type_y) = typed
            .cursor_position()
            .expect("cursor stays visible while editing composer");
        assert_eq!(after_type_y, initial_y);
        // "Hi " (3) + "你好" (4) + " " (1) + "🙂" (2) = 10 display columns.
        assert_eq!(after_type_x, initial_x + 10);
        assert!(typed.cell(after_type_x, composer_row).is_some());
        assert!(typed.cell(500, composer_row).is_none());

        // Multiline paste via Shift+Enter + Paste advances cursor down by one visual row.
        harness.press_key(KeyCode::Enter, KeyModifiers::SHIFT);
        harness.paste("second line");
        let multiline = harness.render_frame();
        assert!(multiline.contains("Hi 你好 🙂"));
        assert!(multiline.contains("second line"));
        let (_, multiline_y) = multiline.cursor_position().unwrap();
        assert!(multiline_y >= composer_row);

        // Submitting clears the composer immediately on screen and emits Start once.
        let submitted_actions = harness.press_key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            submitted_actions,
            vec![SessionUiAction::Start {
                submission_id: 1,
                prompt: "Hi 你好 🙂\nsecond line".into(),
            }]
        );
        let post_submit = harness.render_frame();
        assert_eq!(
            post_submit.count_occurrences("Hi 你好 🙂"),
            1,
            "prompt appears once in the user transcript card and is cleared from the composer:\n{}",
            post_submit.frame_dump()
        );
        let composer_region = post_submit.region_text(Rect::new(0, 22, 100, 6));
        assert!(
            !composer_region.contains("Hi 你好 🙂") && composer_region.contains("Submitting…"),
            "composer region must reset on submit:\n{}",
            post_submit.frame_dump()
        );
        assert_eq!(harness.take_actions().len(), 1);
        assert!(harness.take_actions().is_empty());
    }

    #[test]
    fn harness_verifies_palette_slash_highlight_styles_cursor_hiding_and_resize() {
        let mut harness = TuiTestHarness::new(96, 26);
        assert!(harness.model().composer.is_empty());
        harness.model_mut().status = "Ready".into();

        // Slash suggestions highlight the first row (`/new`) initially, then move the
        // `›` marker and bold highlight to `/sessions` on Down arrow.
        harness.type_text("/");
        let first_popup = harness.render_frame();
        let (new_row, new_text) = first_popup
            .find_rows("/new")
            .into_iter()
            .next()
            .expect("/new appears first in slash popup");
        let (sessions_row, _) = first_popup
            .find_rows("/sessions")
            .into_iter()
            .next()
            .expect("/sessions appears second in slash popup");
        assert!(new_text.contains("› /new"), "{}", first_popup.frame_dump());
        assert!(
            first_popup.row_has_cell(new_row, |cell| cell.modifier.contains(Modifier::BOLD)),
            "{}",
            first_popup.frame_dump()
        );
        assert!(
            !first_popup.row_has_cell(sessions_row, |cell| cell.modifier.contains(Modifier::BOLD)),
            "{}",
            first_popup.frame_dump()
        );

        harness.press_key(KeyCode::Down, KeyModifiers::NONE);
        let moved_popup = harness.render_frame();
        assert!(moved_popup.row_text(sessions_row).contains("› /sessions"));
        assert!(
            moved_popup.row_has_cell(sessions_row, |cell| cell.modifier.contains(Modifier::BOLD)),
            "{}",
            moved_popup.frame_dump()
        );

        // Command palette renders over the viewport; entering `/navigation` hides the composer
        // cursor (`None`), and pressing `i` restores composer focus and cursor visibility.
        harness.press_key(KeyCode::Esc, KeyModifiers::NONE);
        harness.press_key(KeyCode::Char('p'), KeyModifiers::CONTROL);
        let palette_screen = harness.render_frame();
        assert!(
            palette_screen.contains("Commands"),
            "{}",
            palette_screen.frame_dump()
        );
        let top_band = palette_screen.region_text(Rect::new(0, 0, 96, 4));
        assert!(!top_band.is_empty());
        assert_eq!(palette_screen.region_text(Rect::new(200, 200, 10, 5)), "");
        assert!(!palette_screen.row_has_cell(999, |_| true));

        harness.press_key(KeyCode::Esc, KeyModifiers::NONE);
        harness.press_key(KeyCode::Backspace, KeyModifiers::NONE);
        harness.type_text("/navigation");
        harness.press_key(KeyCode::Enter, KeyModifiers::NONE);
        let nav_screen = harness.render_frame();
        assert_eq!(
            nav_screen.cursor_position(),
            None,
            "navigation focus must hide the composer cursor"
        );

        harness.press_key(KeyCode::Char('i'), KeyModifiers::NONE);
        let resized = harness.resize(68, 20);
        assert_eq!(resized.size(), (68, 20));
        assert_eq!(resized.buffer().area, Rect::new(0, 0, 68, 20));
        assert!(resized.cursor_position().is_some());
    }

    #[test]
    fn harness_enforces_frame_rendered_permission_gate_scroll_and_occurrence_counts() {
        let ids = SystemIdSource::default();
        let mut entries = Vec::new();
        for idx in 1..=30_u64 {
            entries.push(make_entry(
                &ids,
                idx,
                TranscriptKind::Assistant,
                &format!("history line {idx}"),
            ));
        }
        entries.push(make_entry(
            &ids,
            31,
            TranscriptKind::Completion,
            "unique final answer",
        ));
        let ready = sample_ready_session(entries);

        let mut harness = TuiTestHarness::with_startup(sample_startup(), 100, 22);
        harness.dispatch(SessionUiInput::SessionOpened(Box::new(ready.clone())));
        let transcript_frame = harness.render_frame();
        assert_eq!(
            transcript_frame.count_occurrences("unique final answer"),
            1,
            "{}",
            transcript_frame.frame_dump()
        );

        // Scroll up into history and back down via mouse wheel helpers.
        harness.scroll_up(10, 10);
        let scrolled_up = harness.render_frame();
        assert!(harness.model().scroll > 0);
        assert!(scrolled_up.frame_dump().contains("screen 100x22"));
        harness.scroll_down(10, 10);
        let _ = harness.render_frame();

        // Transition session to WaitingPermission: before `render_frame()` runs FrameRendered,
        // pressing `y` must NOT approve an unseen permission prompt.
        let mut waiting = ready;
        let turn_id = waiting.latest_turn_id.unwrap();
        waiting.session_revision += 1;
        waiting.lifecycle = SessionLifecycle::WaitingPermission;
        waiting.active_turn_id = Some(turn_id);
        waiting.turns[0].status = SessionTurnStatus::WaitingPermission;
        waiting.pending = Some(SessionPendingRequest::Permission {
            turn_id,
            request_id: "perm-1".into(),
            description: "write README.md".into(),
            expected_turn_revision: 2,
        });
        harness.dispatch(SessionUiInput::Snapshot(vec![waiting.clone()]));
        let premature = harness.press_key(KeyCode::Char('y'), KeyModifiers::NONE);
        assert!(
            premature.is_empty(),
            "unrendered permission card must ignore confirmation keys"
        );

        // Rendering the frame arms the exact visible permission card; Enter stays inert while `y`
        // emits ResolvePermission once.
        let armed_frame = harness.render_frame();
        assert!(armed_frame.contains("write README.md"));
        assert!(
            harness
                .press_key(KeyCode::Enter, KeyModifiers::NONE)
                .is_empty()
        );
        let approved = harness.press_key(KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(
            approved,
            vec![SessionUiAction::ResolvePermission {
                session_id: waiting.session_id,
                request_id: "perm-1".into(),
                allow: true,
            }]
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn harness_verifies_bugfixes_for_dedup_multi_turn_verification_path_ellipsis_and_modal_cursor()
    {
        let ids = SystemIdSource::default();
        let turn0 = TurnId::from_uuid(ids.next_uuid_v7());
        let turn1 = TurnId::from_uuid(ids.next_uuid_v7());
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let mut startup = sample_startup();
        startup.workspace_display =
            "~/projects/latte-co/.oh-my-code/worktree/latte-code/local-test".into();

        let handoff = latte_core::Handoff {
            summary: "Second turn verified reply.".into(),
            files_changed: vec!["crates/latte-tui/src/session.rs".into()],
            evidence: vec![
                latte_core::Evidence {
                    name: "verification: session-verification:019c1111-2222-7333-8444-555566667777"
                        .into(),
                    status: latte_core::VerificationStatus::Passed,
                    summary: "{\"exit_code\":0,\"stdout\":\"\",\"stderr\":\"\",\"timed_out\":false} (verified_manifest_sha256=89b3b972f4448cc9345a, verified_at_ms=1776258365110, change_source=workspace_mutation)".into(),
                },
                latte_core::Evidence {
                    name: "verification: session-verification:019c9999".into(),
                    status: latte_core::VerificationStatus::Failed,
                    summary: "{\"exit_code\":1,\"stdout\":\"\",\"stderr\":\"test failed on line 42\\nextra\",\"timed_out\":false}".into(),
                },
                latte_core::Evidence {
                    name: "verification: timeout-check".into(),
                    status: latte_core::VerificationStatus::Failed,
                    summary: "{\"exit_code\":null,\"timed_out\":true}".into(),
                },
            ],
        };

        let entries = vec![
            TranscriptEntry {
                entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
                sequence: 1,
                turn_id: Some(turn0),
                kind: TranscriptKind::User,
                text: "First prompt".into(),
                payload: None,
                source_key: "session:create:user".into(),
                created_at_ms: 1,
            },
            TranscriptEntry {
                entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
                sequence: 2,
                turn_id: Some(turn0),
                kind: TranscriptKind::Assistant,
                text: "Intermediate working note.".into(),
                payload: None,
                source_key: "t0:assistant:1".into(),
                created_at_ms: 2,
            },
            TranscriptEntry {
                entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
                sequence: 3,
                turn_id: Some(turn0),
                kind: TranscriptKind::Assistant,
                text: "First turn final reply.".into(),
                payload: None,
                source_key: "t0:assistant:2".into(),
                created_at_ms: 3,
            },
            TranscriptEntry {
                entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
                sequence: 4,
                turn_id: Some(turn0),
                kind: TranscriptKind::Completion,
                text: "First turn final reply.".into(),
                payload: None,
                source_key: "t0:complete".into(),
                created_at_ms: 4,
            },
            TranscriptEntry {
                entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
                sequence: 5,
                turn_id: Some(turn1),
                kind: TranscriptKind::User,
                text: "Second prompt".into(),
                payload: None,
                source_key: "follow-up:1:user".into(),
                created_at_ms: 5,
            },
            TranscriptEntry {
                entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
                sequence: 6,
                turn_id: Some(turn1),
                kind: TranscriptKind::Assistant,
                text: "Second turn verified reply.".into(),
                payload: None,
                source_key: "t1:assistant:1".into(),
                created_at_ms: 6,
            },
            TranscriptEntry {
                entry_id: TranscriptEntryId::from_uuid(ids.next_uuid_v7()),
                sequence: 7,
                turn_id: Some(turn1),
                kind: TranscriptKind::Completion,
                text: "Second turn verified reply.".into(),
                payload: Some(serde_json::json!({ "handoff": handoff })),
                source_key: "t1:complete".into(),
                created_at_ms: 7,
            },
        ];

        let session = SessionSnapshot {
            session_id,
            session_revision: 2,
            sequence: 7,
            lifecycle: SessionLifecycle::Ready,
            permission_mode: PermissionMode::Ask,
            permission_mode_version: 0,
            binding: sample_binding(),
            latest_turn_id: Some(turn1),
            active_turn_id: None,
            pending: None,
            focus: None,
            turns: vec![
                SessionTurnSummary {
                    turn_id: turn0,
                    parent_turn_id: None,
                    turn_ordinal: 0,
                    status: SessionTurnStatus::Completed,
                    turn_revision: 1,
                    completed_at_ms: Some(4),
                    failure_code: None,
                },
                SessionTurnSummary {
                    turn_id: turn1,
                    parent_turn_id: Some(turn0),
                    turn_ordinal: 1,
                    status: SessionTurnStatus::Completed,
                    turn_revision: 1,
                    completed_at_ms: Some(7),
                    failure_code: None,
                },
            ],
            transcript: TranscriptPage {
                entries,
                next_after: Some(7),
                has_more: false,
            },
        };

        let mut harness = TuiTestHarness::with_startup(startup, 120, 42);
        harness.dispatch(SessionUiInput::SessionOpened(Box::new(session)));
        let frame = harness.render_frame();

        // Bug #1: Identical Assistant + Completion reply renders exactly once, while distinct
        // intermediate Assistant commentary remains visible.
        assert_eq!(
            frame.count_occurrences("First turn final reply."),
            1,
            "{}",
            frame.frame_dump()
        );
        assert_eq!(
            frame.count_occurrences("Second turn verified reply."),
            1,
            "{}",
            frame.frame_dump()
        );
        assert_eq!(
            frame.count_occurrences("Intermediate working note."),
            1,
            "{}",
            frame.frame_dump()
        );

        // Bug #2: Multi-turn completed session preserves 1-indexed per-turn ordinals in headings.
        assert!(
            frame.contains("Turn 1 · Completed"),
            "{}",
            frame.frame_dump()
        );
        assert!(
            frame.contains("Turn 2 · Completed"),
            "{}",
            frame.frame_dump()
        );

        // Bug #3: VERIFIED formats structured evidence cleanly without raw JSON or SHA256.
        assert!(
            frame.contains("verification · exit 0"),
            "{}",
            frame.frame_dump()
        );
        assert!(
            frame.contains("verification · exit 1 · test failed on line 42"),
            "{}",
            frame.frame_dump()
        );
        assert!(
            frame.contains("verification · timed out"),
            "{}",
            frame.frame_dump()
        );
        assert!(
            !frame.contains("verified_manifest_sha256"),
            "{}",
            frame.frame_dump()
        );
        assert!(!frame.contains("\"exit_code\""), "{}", frame.frame_dump());

        // Bug #4: Long workspace paths keep trailing directory name with leading ellipsis.
        assert!(frame.contains("local-test"), "{}", frame.frame_dump());
        assert!(frame.row_text(0).contains('…'), "{}", frame.row_text(0));

        // Bug #5: Opening modal overlays hides the composer cursor; closing restores it.
        assert!(frame.cursor_position().is_some());
        harness.press_key(KeyCode::Char('p'), KeyModifiers::CONTROL);
        let palette_frame = harness.render_frame();
        assert!(palette_frame.contains("Commands"));
        assert!(
            palette_frame.cursor_position().is_none(),
            "cursor must be hidden while command palette is open"
        );
        harness.press_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(harness.render_frame().cursor_position().is_some());

        harness.type_text("/model");
        harness.press_key(KeyCode::Enter, KeyModifiers::NONE);
        let model_frame = harness.render_frame();
        assert!(model_frame.contains("Models"));
        assert!(
            model_frame.cursor_position().is_none(),
            "cursor must be hidden while model picker is open"
        );
        harness.press_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(harness.render_frame().cursor_position().is_some());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn harness_verifies_editorial_stage_right_pane_and_tabs() {
        let ids = SystemIdSource::default();
        let entry1 = make_entry(&ids, 1, TranscriptKind::User, "Inspect workspace");
        let handoff = latte_core::Handoff {
            summary: "Done.".into(),
            files_changed: vec!["src/lib.rs".into()],
            evidence: vec![latte_core::Evidence {
                name: "cargo test".into(),
                status: latte_core::VerificationStatus::Passed,
                summary: "ok".into(),
            }],
        };
        let mut entry2 = make_entry(&ids, 2, TranscriptKind::Completion, "Done.");
        entry2.payload = Some(serde_json::json!({ "handoff": handoff }));
        let ready = sample_ready_session(vec![entry1, entry2]);
        let session_id = ready.session_id;

        let mut harness = TuiTestHarness::with_startup(sample_startup(), 130, 36);
        harness.dispatch(SessionUiInput::SessionCatalog(vec![
            latte_core::SessionSummary {
                session_id,
                title: "Inspect workspace".into(),
                workspace_root: "~/projects/latte-code".into(),
                project_key: None,
                parent_session_id: None,
                lifecycle: SessionLifecycle::Ready,
                provider_name: "main".into(),
                model: "mock-model".into(),
                created_at_ms: 1,
                updated_at_ms: 100,
            },
        ]));
        harness.dispatch(SessionUiInput::SessionOpened(Box::new(ready)));
        harness.dispatch(SessionUiInput::ContextUsage {
            session_id,
            usage: Box::new(latte_core::ContextUsage {
                request_budget_bytes: 200_000,
                used_bytes: 50_000,
                remaining_bytes: 150_000,
                context_cap_bytes: 64_000,
                estimated_used_tokens: 12_500,
                estimated_budget_tokens: 50_000,
                estimated_remaining_tokens: 37_500,
                discarded_segments: 0,
                compaction_strategy: latte_core::CompactionStrategy::Off,
                trigger_ratio: 80,
                proactive_compaction_due: false,
            }),
        });

        // Default wide Dual-Pane Pair Workbench (`Changes` | `Files`) + inline WhisperBar context meter.
        let changes_initial = harness.render_frame();
        assert!(changes_initial.row_text(0).contains("Changes"));
        assert!(changes_initial.row_text(0).contains("Files"));
        assert!(changes_initial.contains("Context 25%"));
        assert!(changes_initial.contains("src/lib.rs"));
        assert!(changes_initial.contains("Checks"));
        assert!(changes_initial.contains("cargo test"));

        // Feed live `latte-lens` workspace snapshot into the right pane.
        harness.dispatch(SessionUiInput::ViewerUpdate(Box::new(
            crate::widgets::WorkspaceViewerUpdate::Snapshot {
                request_id: 1,
                tree: vec![
                    crate::widgets::ViewerTreeEntry {
                        path: "src".into(),
                        name: "src".into(),
                        depth: 0,
                        is_dir: true,
                        is_expanded: false,
                        status: Some(crate::widgets::ViewerGitStatus::Modified),
                    },
                    crate::widgets::ViewerTreeEntry {
                        path: "Cargo.toml".into(),
                        name: "Cargo.toml".into(),
                        depth: 0,
                        is_dir: false,
                        is_expanded: false,
                        status: None,
                    },
                ],
                tree_truncated: false,
                is_git_repo: true,
                branch: Some("main".into()),
                git_changes: vec![
                    crate::widgets::ViewerGitChange {
                        path: "src/lib.rs".into(),
                        original_path: None,
                        status: crate::widgets::ViewerGitStatus::Modified,
                        diff_stat: Some(crate::widgets::ViewerDiffStat {
                            added: 3,
                            deleted: 1,
                            binary: false,
                        }),
                    },
                    crate::widgets::ViewerGitChange {
                        path: "assets/logo.png".into(),
                        original_path: None,
                        status: crate::widgets::ViewerGitStatus::Added,
                        diff_stat: Some(crate::widgets::ViewerDiffStat {
                            added: 0,
                            deleted: 0,
                            binary: true,
                        }),
                    },
                ],
                git_error: None,
            },
        )));
        let with_git = harness.render_frame();
        assert!(with_git.contains("main · Elastic"));
        assert!(with_git.contains("+3 -1"));
        assert!(with_git.contains("bin"));

        // Ctrl+B (and F3) hides the right pane cleanly (zero wasted stub columns); Ctrl+B reopens.
        harness.press_key(KeyCode::Char('b'), KeyModifiers::CONTROL);
        let hidden = harness.render_frame();
        assert!(!hidden.contains("main · Elastic"));
        assert!(hidden.row_text(0).contains("^B Pane"));

        harness.press_key(KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(harness.render_frame().contains("main · Elastic"));

        // F6 switches Changes -> Files.
        harness.press_key(KeyCode::F(6), KeyModifiers::NONE);
        let files_tab = harness.render_frame();
        assert!(files_tab.contains("Cargo.toml"));

        // Select Cargo.toml (Alt+Down) and open preview (Alt+Enter) -> elastically widens to 54% CodeReader!
        harness.press_key(KeyCode::Down, KeyModifiers::ALT);
        let open_actions = harness.press_key(KeyCode::Enter, KeyModifiers::ALT);
        let preview_req_id = open_actions
            .iter()
            .find_map(|action| match action {
                SessionUiAction::ViewerLoadPreview { request_id, path } if path == "Cargo.toml" => {
                    Some(*request_id)
                }
                _ => None,
            })
            .expect("ViewerLoadPreview for Cargo.toml");
        harness.dispatch(SessionUiInput::ViewerUpdate(Box::new(
            crate::widgets::WorkspaceViewerUpdate::FilePreview {
                request_id: preview_req_id,
                preview: crate::widgets::ViewerFilePreview {
                    path: "Cargo.toml".into(),
                    lines: vec!["[package]".into(), "name = \"demo\"".into()],
                    highlights: vec![],
                    truncated: false,
                    show_line_numbers: true,
                    unsupported_reason: None,
                    raw_text: None,
                    raw_sha256: None,
                },
            },
        )));
        let preview_frame = harness.render_frame();
        assert!(preview_frame.contains("‹ Files"));
        assert!(preview_frame.contains("[package]"));

        // Horizontal pan via Alt+Right updates col indicator; Alt+Left twice returns to Files tree.
        harness.press_key(KeyCode::Right, KeyModifiers::ALT);
        assert!(harness.render_frame().contains("col +6"));
        harness.press_key(KeyCode::Left, KeyModifiers::ALT);
        harness.press_key(KeyCode::Left, KeyModifiers::ALT);
        assert!(harness.render_frame().contains("Cargo.toml"));

        // Switch back to Changes (Alt+1) and drill into src/lib.rs DiffReader (Alt+Enter).
        harness.press_key(KeyCode::Char('1'), KeyModifiers::ALT);
        let diff_actions = harness.press_key(KeyCode::Enter, KeyModifiers::ALT);
        let diff_req_id = diff_actions
            .iter()
            .find_map(|action| match action {
                SessionUiAction::ViewerLoadDiff { request_id, path } if path == "src/lib.rs" => {
                    Some(*request_id)
                }
                _ => None,
            })
            .expect("ViewerLoadDiff for src/lib.rs");
        harness.dispatch(SessionUiInput::ViewerUpdate(Box::new(
            crate::widgets::WorkspaceViewerUpdate::FileDiff {
                request_id: diff_req_id,
                diff: crate::widgets::ViewerFileDiff {
                    path: "src/lib.rs".into(),
                    status: Some(crate::widgets::ViewerGitStatus::Modified),
                    lines: vec![
                        crate::widgets::ViewerDiffLine {
                            text: "@@ -1,1 +1,1 @@".into(),
                            kind: crate::widgets::ViewerDiffLineKind::Hunk,
                            old_line: None,
                            new_line: None,
                        },
                        crate::widgets::ViewerDiffLine {
                            text: "+pub fn ok() {}".into(),
                            kind: crate::widgets::ViewerDiffLineKind::Added,
                            old_line: None,
                            new_line: Some(1),
                        },
                    ],
                    added: 1,
                    deleted: 0,
                },
            },
        )));
        let diff_frame = harness.render_frame();
        assert!(diff_frame.contains("‹ Changes"));
        assert!(diff_frame.contains("+pub fn ok() {}"));

        // Ctrl+Left widens right pane, Ctrl+Right narrows it; Alt+1 returns to Changes rail.
        harness.press_key(KeyCode::Left, KeyModifiers::CONTROL);
        assert!(harness.model().right_pane_width.is_some());
        harness.press_key(KeyCode::Right, KeyModifiers::CONTROL);
        harness.press_key(KeyCode::Char('1'), KeyModifiers::ALT);
        assert!(harness.render_frame().contains("+3 -1"));

        // Ctrl+O toggles inline tool details without leaving Composer.
        assert!(!harness.model().tools_expanded);
        harness.press_key(KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(harness.model().tools_expanded);
    }
}
