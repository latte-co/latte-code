use super::support::{ProviderReply, PtyScreen, PtySession, Scenario, ScriptedProvider};
use std::time::Duration;

const TUI_READY: &[u8] = b"\x1b[>3u";
const CTRL_P: &[u8] = b"\x1b[112;5u";
const ESCAPE: &[u8] = b"\x1b[27u";
const F10: &[u8] = b"\x1b[21~";

#[cfg(unix)]
#[test]
fn final_tui_slash_suggestions_filter_navigate_and_execute_builtins() {
    let scenario = Scenario::new();
    scenario.write_config("http://127.0.0.1:9", r#"["/bin/pwd"]"#);
    let mut pty = PtySession::spawn(scenario.command(&["tui"]));
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));

    pty.write(b"/");
    assert!(
        pty.wait_for_output(b"/sessions", Duration::from_secs(5)),
        "slash suggestions were not rendered: {}",
        String::from_utf8_lossy(&pty.output())
    );
    pty.write(b"\x1b[B\x1b[13u");
    assert!(
        pty.wait_for_screen_text("No saved sessions", Duration::from_secs(5)),
        "Down and Enter did not execute /sessions:\n{}",
        pty.screen().frame_dump()
    );

    pty.write(ESCAPE);
    pty.write(b"/h");
    assert!(
        pty.wait_for_output(b"Show keyboard shortcuts", Duration::from_secs(5)),
        "slash prefix filtering was not rendered: {}",
        String::from_utf8_lossy(&pty.output())
    );
    pty.write(b"\r");
    assert!(pty.wait_for_output(b"Single-session transcript", Duration::from_secs(5)));

    pty.write(CTRL_P);
    pty.write(b"jjjjjj\r");
    let (status, output) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
    assert!(
        output
            .windows(b"Show keyboard shortcuts".len())
            .any(|value| value == b"Show keyboard shortcuts")
    );
}

#[cfg(unix)]
#[test]
fn final_tui_palette_navigation_and_bracketed_paste_are_operable() {
    let scenario = Scenario::new();
    scenario.write_config("http://127.0.0.1:9", r#"["/bin/pwd"]"#);
    let mut pty = PtySession::spawn(scenario.command(&["tui"]));
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));

    pty.write(CTRL_P);
    assert!(
        pty.wait_for_output(b"Show keyboard shortcuts", Duration::from_secs(5)),
        "command palette was not rendered: {}",
        String::from_utf8_lossy(&pty.output())
    );
    pty.write(b"jjj\r");
    assert!(pty.wait_for_output(b"Single-session transcript", Duration::from_secs(5)));

    // Enter Navigation through the palette, which also closes Help. Exercise
    // every navigation family even though the initial transcript has no
    // expandable actions, then return to the composer with `i`.
    pty.write(CTRL_P);
    pty.write(b"jjjj\r");
    pty.write(b"?jk\x1b[6~\x1b[5~\x1b[H\x1b[C\x1b[D ?i");

    // Crossterm recognizes the terminal's bracketed-paste protocol as one
    // Paste event, including its embedded newline. Backspace then removes the
    // final emoji as a complete grapheme before Shift+Enter appends a newline.
    pty.write(b"\x1b[200~pasted first\npasted emoji \xf0\x9f\x99\x82\x1b[201~");
    assert!(pty.wait_for_output(b"pasted emoji", Duration::from_secs(5)));
    pty.write(b"\x7f\x1b[13;2u");
    pty.write(b"\x1b[200~after newline\x1b[201~");
    assert!(
        pty.wait_for_output(b"after newline", Duration::from_secs(5)),
        "paste/backspace/newline was not rendered: {}",
        String::from_utf8_lossy(&pty.output())
    );

    let before_refresh = pty.output().len();
    pty.write(CTRL_P);
    pty.write(b"jjjjj\r");
    assert!(
        pty.wait_for_growth(before_refresh, Duration::from_secs(5)),
        "Refresh did not redraw the final TUI"
    );

    pty.write(CTRL_P);
    pty.write(b"jjjjjj\r");
    let (status, output) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
    assert!(
        output
            .windows(b"pasted first".len())
            .any(|value| value == b"pasted first")
    );
    assert!(
        output
            .windows(b"after newline".len())
            .any(|value| value == b"after newline")
    );
    assert!(
        output
            .windows(b"\x1b[?1049l".len())
            .any(|value| value == b"\x1b[?1049l")
    );
}

#[cfg(unix)]
#[test]
fn final_tui_resizes_across_viewport_tiers_and_sanitizes_rich_paste() {
    let scenario = Scenario::new();
    scenario.write_config("http://127.0.0.1:9", r#"["/bin/pwd"]"#);
    let mut pty = PtySession::spawn_with_size(scenario.command(&["tui"]), 46, 180);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_visible_text("permissions:", Duration::from_secs(5)));

    for (rows, columns) in [(30, 112), (22, 84), (16, 62), (10, 44), (6, 28)] {
        let before = pty.output().len();
        pty.resize(rows, columns);
        assert!(
            pty.wait_for_growth(before, Duration::from_secs(5)),
            "viewport {rows}x{columns} did not redraw"
        );
        assert!(
            pty.wait_for_screen(Duration::from_secs(5), |screen| {
                screen.size() == (rows, columns) && screen.contains("›")
            }),
            "viewport {rows}x{columns} did not converge:\n{}",
            pty.screen().frame_dump()
        );
        assert!(pty.is_running(), "viewport {rows}x{columns} exited the TUI");
    }

    pty.resize(20, 80);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.size() == (20, 80) && screen.contains("Ask Latte Code")
        }),
        "20x80 viewport did not finish its redraw:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(CTRL_P);
    assert!(
        pty.wait_for_visible_text("Show keyboard shortcuts", Duration::from_secs(5)),
        "resized viewport did not open the command palette: {}",
        String::from_utf8_lossy(&pty.output())
    );
    let before_close = pty.output().len();
    pty.write(ESCAPE);
    assert!(pty.wait_for_growth(before_close, Duration::from_secs(5)));
    pty.write(b"\x1b[200~wide \xe7\x95\x8c\ttabbed \x1b[31mred text\x1b[0m\nsecond row\x1b[201~");
    assert!(
        pty.wait_for_visible_text("wide", Duration::from_secs(5)),
        "sanitized rich paste was not rendered: {}",
        String::from_utf8_lossy(&pty.output())
    );
    assert!(pty.wait_for_visible_text("tabbed", Duration::from_secs(5)));
    assert!(pty.wait_for_visible_text("red text", Duration::from_secs(5)));
    assert!(pty.wait_for_visible_text("second row", Duration::from_secs(5)));

    pty.write(F10);
    let (status, output) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
    assert!(
        output
            .windows(b"\x1b[?1049l".len())
            .any(|value| value == b"\x1b[?1049l")
    );
}

#[cfg(unix)]
#[test]
fn final_tui_cold_starts_and_restores_every_viewport_composition() {
    for (rows, columns) in [(60, 200), (40, 120), (24, 80), (18, 59), (10, 39), (4, 20)] {
        let scenario = Scenario::new();
        scenario.write_config("http://127.0.0.1:9", r#"["/bin/pwd"]"#);
        let mut pty = PtySession::spawn_with_size(scenario.command(&["tui"]), rows, columns);
        assert!(
            pty.wait_for_output(TUI_READY, Duration::from_secs(5)),
            "viewport {rows}x{columns} did not initialize: {}",
            String::from_utf8_lossy(&pty.output())
        );
        assert!(pty.is_running(), "viewport {rows}x{columns} exited early");
        pty.write(F10);
        let (status, output) = pty.finish(Duration::from_secs(5));
        assert!(status.success(), "viewport {rows}x{columns} failed");
        assert!(
            output
                .windows(b"\x1b[?1049l".len())
                .any(|value| value == b"\x1b[?1049l"),
            "viewport {rows}x{columns} did not restore the terminal"
        );
    }
}

#[cfg(unix)]
#[test]
fn final_tui_exercises_escape_reverse_navigation_and_empty_picker_boundaries() {
    let scenario = Scenario::new();
    std::fs::create_dir_all(scenario.root().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        r#"{
            version: 1,
            default_model: "primary/model-a",
            providers: {
                primary: {
                    type: "openai-chat", models: ["model-a", "model-b"],
                    endpoint: "http://127.0.0.1:1",
                    api_key: { source: "env", name: "TEST_OPENAI_KEY" }
                },
                secondary: {
                    type: "openai-chat", models: { "model-c": { name: "Friendly C" } },
                    endpoint: "http://127.0.0.1:1",
                    api_key: { source: "env", name: "TEST_OPENAI_KEY" }
                }
            },
            database: { path: ".latte/latte-code.db" },
            verification: { argv: ["/bin/pwd"] }
        }"#,
    )
    .unwrap();
    let mut pty = PtySession::spawn(scenario.command(&["tui"]));
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));

    // Slash popup reverse navigation and explicit dismissal.
    pty.write(b"/");
    assert!(pty.wait_for_visible_text("/sessions", Duration::from_secs(5)));
    pty.write(b"\x1b[A");
    pty.write(ESCAPE);
    pty.write(b"\x7f");

    // Palette supports reverse aliases and both close gestures.
    pty.write(CTRL_P);
    assert!(pty.wait_for_visible_text("Show keyboard shortcuts", Duration::from_secs(5)));
    pty.write(b"\x1b[Ak");
    pty.write(ESCAPE);
    pty.write(CTRL_P);
    pty.write(CTRL_P);

    // Model picker covers filtering to zero results, grapheme backspace,
    // reverse movement, dismissal, and a draft selection.
    pty.write(b"/model\r");
    assert!(pty.wait_for_visible_text("model-b", Duration::from_secs(5)));
    pty.write(b"no-such-model");
    assert!(pty.wait_for_visible_text("No matching provider models", Duration::from_secs(5)));
    for _ in 0..13 {
        pty.write(b"\x7f");
    }
    pty.write(b"\x1b[B\x1b[A");
    pty.write(ESCAPE);
    pty.write(b"/model\r");
    assert!(pty.wait_for_visible_text("model-b", Duration::from_secs(5)));
    let after_selection = pty.output().len();
    pty.write(b"\x1b[B\r");
    assert!(pty.wait_for_growth(after_selection, Duration::from_secs(5)));

    // A durable provider-configuration failure creates a catalog entry
    // without network access. Then exercise every session-picker direction.
    pty.write(b"catalog boundary\r");
    assert!(pty.wait_for_visible_text(
        "selected model could not be started",
        Duration::from_secs(5)
    ));
    pty.write(b"/new\r");
    let before_sessions = pty.output().len();
    pty.write(b"/sessions\r");
    assert!(pty.wait_for_growth(before_sessions, Duration::from_secs(5)));
    pty.write(b"\x1b[Bj\x1b[Ak");
    pty.write(ESCAPE);
    pty.write(b"/sessions\r\r");
    assert!(pty.wait_for_visible_text("catalog boundary", Duration::from_secs(5)));

    pty.write(ESCAPE);
    pty.write(b"?q");
    assert!(pty.finish(Duration::from_secs(5)).0.success());
}

#[cfg(unix)]
#[test]
fn final_tui_startup_configuration_and_storage_failures_return_stable_exit_codes() {
    for invalid_home in ["", "relative-storage-home"] {
        let scenario = Scenario::new();
        let mut command = scenario.command(&["tui"]);
        command.env("LATTE_CODE_HOME", invalid_home);
        let (status, output) = PtySession::spawn(command).finish(Duration::from_secs(5));
        assert_eq!(status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output).contains("LATTE_CODE_HOME"));
    }

    let invalid = Scenario::new();
    std::fs::create_dir_all(invalid.root().join(".latte")).unwrap();
    std::fs::write(invalid.root().join(".latte/latte-code.jsonc"), "{").unwrap();
    let (status, output) =
        PtySession::spawn(invalid.command(&["tui"])).finish(Duration::from_secs(5));
    assert_eq!(status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output).contains("configuration"));

    let invalid_policy = Scenario::new();
    std::fs::create_dir_all(invalid_policy.root().join(".latte")).unwrap();
    std::fs::write(
        invalid_policy.root().join(".latte/latte-code.jsonc"),
        r#"{
            version:1, default_model:"main/mock",
            providers:{main:{type:"openai-chat",models:["mock"],endpoint:"http://127.0.0.1:1",
                api_key:{source:"env",name:"TEST_OPENAI_KEY"}}},
            database:{path:".latte/state.db"},
            session:{max_request_bytes:1,max_input_bytes:1,reserved_output_bytes:1,context_cap_bytes:0}
        }"#,
    )
    .unwrap();
    let (status, output) =
        PtySession::spawn(invalid_policy.command(&["tui"])).finish(Duration::from_secs(5));
    assert_eq!(status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output).contains("configuration"));

    let invalid_default_model = Scenario::new();
    std::fs::create_dir_all(invalid_default_model.root().join(".latte")).unwrap();
    std::fs::write(
        invalid_default_model
            .root()
            .join(".latte/latte-code.jsonc"),
        r#"{version:1,default_model:"main/missing",providers:{main:{type:"openai-chat",models:["mock"],endpoint:"http://127.0.0.1:1",api_key:{source:"env",name:"TEST_OPENAI_KEY"}}}}"#,
    )
    .unwrap();
    let (status, output) =
        PtySession::spawn(invalid_default_model.command(&["tui"])).finish(Duration::from_secs(5));
    assert_eq!(status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output).contains("configuration"));

    let blocked_parent = Scenario::new();
    std::fs::create_dir_all(blocked_parent.root().join(".latte")).unwrap();
    std::fs::write(blocked_parent.root().join("blocked"), "not a directory").unwrap();
    std::fs::write(
        blocked_parent.root().join(".latte/latte-code.jsonc"),
        r#"{
            version:1, default_model:"main/mock",
            providers:{main:{type:"openai-chat",models:["mock"],endpoint:"http://127.0.0.1:1",
                api_key:{source:"env",name:"TEST_OPENAI_KEY"}}},
            database:{path:"blocked/state.db"}, verification:{argv:["/bin/pwd"]}
        }"#,
    )
    .unwrap();
    let mut command = blocked_parent.command(&["tui"]);
    command.env("LATTE_CODE_HOME", blocked_parent.root().join("blocked"));
    let (status, output) = PtySession::spawn(command).finish(Duration::from_secs(5));
    assert_eq!(status.code(), Some(70));
    assert!(String::from_utf8_lossy(&output).contains("cannot create"));

    let directory_database = Scenario::new();
    std::fs::create_dir_all(directory_database.root().join(".latte/database-dir")).unwrap();
    std::fs::write(
        directory_database.root().join(".latte/latte-code.jsonc"),
        r#"{
            version:1, default_model:"main/mock",
            providers:{main:{type:"openai-chat",models:["mock"],endpoint:"http://127.0.0.1:1",
                api_key:{source:"env",name:"TEST_OPENAI_KEY"}}},
            database:{path:".latte/database-dir"}, verification:{argv:["/bin/pwd"]}
        }"#,
    )
    .unwrap();
    let storage_home = directory_database.root().join("directory-storage-home");
    std::fs::create_dir(&storage_home).unwrap();
    std::fs::create_dir(storage_home.join("state.db")).unwrap();
    let mut command = directory_database.command(&["tui"]);
    command.env("LATTE_CODE_HOME", storage_home);
    let (status, output) = PtySession::spawn(command).finish(Duration::from_secs(5));
    assert_eq!(status.code(), Some(70));
    assert!(!output.is_empty());

    let invalid_legacy = Scenario::new();
    std::fs::create_dir_all(invalid_legacy.root().join(".latte")).unwrap();
    std::fs::write(
        invalid_legacy.root().join(".latte/latte-code.db"),
        "not a SQLite database",
    )
    .unwrap();
    let (status, output) =
        PtySession::spawn(invalid_legacy.command(&["tui"])).finish(Duration::from_secs(5));
    assert_eq!(status.code(), Some(70));
    assert!(String::from_utf8_lossy(&output).contains("legacy import"));
}

#[cfg(unix)]
#[test]
fn final_tui_slash_unknown_command_with_special_char_falls_through_to_prompt() {
    // /foo_bar is an unknown command with a valid name (underscore exercises
    // valid_name's special-char branch). No builtin matches, so no slash
    // popup intercepts Enter; resolve_slash returns Prompt and the text falls
    // through to normal prompt submission.
    let scenario = Scenario::new();
    scenario.write_config("http://127.0.0.1:9", r#"["/bin/pwd"]"#);
    let mut pty = PtySession::spawn(scenario.command(&["tui"]));
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));

    pty.write(b"/foo_bar\r");
    // The TUI must not render a slash validation error for an unknown
    // command; it falls through to prompt submission.
    assert!(
        !pty.wait_for_visible_text("requires an argument", Duration::from_secs(2)),
        "unknown command should not produce a validation error: {}",
        String::from_utf8_lossy(&pty.output())
    );

    pty.write(ESCAPE);
    pty.write(F10);
    let (status, _output) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn vt100_screen_emulator_verifies_wide_graphemes_styles_resize_and_composer_reset() {
    let scenario = Scenario::new();
    let sse_reply = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"vt100 streamed \"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"reply sentinel\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let provider = ScriptedProvider::start([ProviderReply::raw(
        200,
        "text/event-stream",
        sse_reply.as_bytes().to_vec(),
    )
    .chunked(24, Duration::from_millis(15))]);
    scenario.write_config_with_provider_fields(
        provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        ".latte/latte-code.db",
        ",streaming:true",
    );

    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "vt100-e2e-secret");
    let mut pty = PtySession::spawn_with_size(command, 32, 100);

    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    let mut idle_cursor = None;
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            let (cursor_row, cursor_col) = screen.cursor_position();
            let prompt_prefix_matches = cursor_row == 27
                && cursor_col >= 2
                && screen
                    .cell(cursor_row, cursor_col - 2)
                    .is_some_and(|cell| cell.contents() == "›");
            let ready = screen.is_alternate_screen()
                && screen.bracketed_paste_enabled()
                && screen.cursor_visible()
                && screen.contains("Describe an outcome")
                && screen.row(27).contains("Ask Latte Code")
                && screen.row(31).contains('╰')
                && prompt_prefix_matches;
            if ready {
                idle_cursor = Some((cursor_row, cursor_col));
            }
            ready
        }),
        "idle TUI frame never settled:\n{}",
        pty.screen().frame_dump()
    );
    let idle = pty.screen();
    assert_eq!(idle.size(), (32, 100));
    let (idle_cursor_row, idle_cursor_col) = idle_cursor.expect("settled idle cursor");
    assert!(idle.cell(idle_cursor_row, idle_cursor_col).is_some());

    // Slash popup cell-attribute verification: row `/new` starts bold, then Down moves bold to `/sessions`.
    pty.write(b"/");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| screen
            .contains("/sessions")),
        "slash popup never rendered:\n{}",
        pty.screen().frame_dump()
    );
    let popup = pty.screen();
    let (new_row, _, new_styles) = popup.find_styled("/new").expect("/new styled cells");
    let (sessions_row, _, sessions_styles) = popup
        .find_styled("/sessions")
        .expect("/sessions styled cells");
    assert!(new_row < sessions_row);
    assert!(new_styles.iter().all(|style| style.bold));
    assert!(sessions_styles.iter().all(|style| !style.bold));

    pty.write(b"\x1b[B");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.row(sessions_row).contains("› /sessions")
                && screen
                    .find_styled("/sessions")
                    .is_some_and(|(_, _, styles)| styles.iter().all(|style| style.bold))
        }),
        "Down arrow did not move bold highlight to /sessions:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(ESCAPE);
    pty.write(b"\x7f");
    assert!(pty.wait_for_screen_text("Describe an outcome", Duration::from_secs(5)));

    // Bracketed paste of CJK + Emoji + ASCII verifies wide-cell display width and cursor tracking.
    // "你好" (4) + " " (1) + "🙂" (2) + " e2e" (4) = 11 columns.
    pty.paste_bracketed("你好 🙂 e2e");
    let mut pasted_cursor = None;
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            let cursor = screen.cursor_position();
            let ready = screen.find_rows("你好 🙂 e2e").len() == 1
                && cursor == (idle_cursor_row, idle_cursor_col + 11);
            if ready {
                pasted_cursor = Some(cursor);
            }
            ready
        }),
        "wide-grapheme paste was distorted on screen:\n{}",
        pty.screen().frame_dump()
    );
    let (pasted_cursor_row, pasted_cursor_col) = pasted_cursor.expect("settled pasted cursor");
    assert_eq!(pasted_cursor_row, idle_cursor_row);
    assert_eq!(pasted_cursor_col, idle_cursor_col + 11);

    // Submit turn: user prompt remains only in the transcript bubble while the composer band resets.
    pty.write(b"\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Ready for follow-up")
                && screen.contains("vt100 streamed reply sentinel")
        }),
        "completed turn never settled on screen:\n{}",
        pty.screen().frame_dump()
    );
    let settled = pty.screen();
    assert_eq!(
        settled.count_occurrences("● Completed"),
        1,
        "turn completion heading must appear once on the 2D screen:\n{}",
        settled.frame_dump()
    );
    assert_eq!(
        settled.count_occurrences("你好 🙂 e2e"),
        1,
        "submitted prompt must remain only in the transcript bubble:\n{}",
        settled.frame_dump()
    );
    let composer_band = settled.region_text(26, 0, 6, 100);
    assert!(
        !composer_band.contains("你好 🙂 e2e") && composer_band.contains("Ask a follow-up"),
        "composer band must reset to placeholder after submission:\n{}",
        settled.frame_dump()
    );

    // Live resize updates both the PTY and the incremental vt100 screen grid cleanly.
    let before_resize = pty.output().len();
    pty.resize(24, 76);
    assert!(pty.wait_for_growth(before_resize, Duration::from_secs(5)));
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.size() == (24, 76) && screen.contains("vt100 streamed reply sentinel")
        }),
        "resized screen did not converge:\n{}",
        pty.screen().frame_dump()
    );
    assert_eq!(pty.screen().region_text(99, 99, 5, 5), "");
    assert!(!pty.screen().row_has_cell(99, |_| true));

    pty.write(F10);
    let report = pty.finish_report(Duration::from_secs(5));
    assert!(report.status.success());
    assert!(report.cleanup.process_group_reaped);
    assert!(!report.cleanup.forced_termination);
    assert!(
        report.modes.restored,
        "terminal modes leaked across resize and exit: {:?}",
        report.modes
    );
    assert!(report.modes.disabled_private_modes.contains(&1049));
    assert!(report.modes.disabled_private_modes.contains(&2004));
    provider.assert_consumed();

    // Replaying the full session stream to termination confirms LeaveAlternateScreen and
    // DisableBracketedPaste restored the primary terminal state cleanly.
    let post_exit = PtyScreen::from_bytes(&report.output, 24, 76);
    assert!(!post_exit.is_alternate_screen());
    assert!(!post_exit.bracketed_paste_enabled());
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn vt100_multi_turn_conversation_preserves_wire_history_and_executes_queued_follow_up() {
    let scenario = Scenario::new();
    let slow_gate = super::support::ReplyGate::new();
    let provider = ScriptedProvider::start([
        ProviderReply::raw(
            200,
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Hello from \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"streamed turn 1.\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
        ),
        ProviderReply::raw(
            200,
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Turn 2 remembers \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"your greeting.\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
        ),
        ProviderReply::tool_call(
            "call-write-1",
            "write_file",
            &serde_json::json!({"path": "note.txt", "content": "hello multi-turn\n"}),
        ),
        ProviderReply::completion("Turn 3 wrote note.txt successfully."),
        ProviderReply::completion("Turn 4 slow work finished.").gated(&slow_gate),
        ProviderReply::completion("Turn 5 queued follow-up completed."),
    ]);
    scenario.write_config_with_provider_fields(
        provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        ".latte/latte-code.db",
        ",streaming:true",
    );

    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "multi-turn-e2e-secret");
    let mut pty = PtySession::spawn_with_size(command, 30, 96);

    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(25).contains("Ask Latte Code")
    }));

    // Turn 1: initial streamed prompt.
    pty.write(b"Hi\r");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Hello from streamed turn 1.") && screen.contains("Ready for follow-up")
    }));
    // Bug #1 regression lock: identical Assistant + Completion must render exactly once.
    assert_eq!(
        pty.screen()
            .count_occurrences("Hello from streamed turn 1."),
        1,
        "{}",
        pty.screen().frame_dump()
    );

    // Turn 2: CJK follow-up prompt carries Turn 1 context forward.
    pty.paste_bracketed("第二轮追问：总结上一轮");
    pty.write(b"\r");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Turn 2 remembers your greeting.") && screen.contains("Ready for follow-up")
    }));
    // Bug #1 + #2 regression locks: single reply per turn and distinct multi-turn headings.
    let turn2_screen = pty.screen();
    assert_eq!(
        turn2_screen.count_occurrences("Turn 2 remembers your greeting."),
        1,
        "{}",
        turn2_screen.frame_dump()
    );
    assert!(
        turn2_screen.contains("Turn 0 · Completed") && turn2_screen.contains("Turn 1 · Completed"),
        "{}",
        turn2_screen.frame_dump()
    );

    // Turn 3: tool mutation + verification each require explicit permission in Ask mode.
    pty.write(b"Please create note.txt\r");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Permission required") && screen.contains("note.txt")
    }));
    pty.write(b"y");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Permission required") && screen.contains("/usr/bin/true")
    }));
    pty.write(b"y");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Turn 3 wrote note.txt successfully.")
            && screen.contains("CHANGED")
            && screen.contains("Ready for follow-up")
    }));
    // Bug #3 regression lock: VERIFIED shows clean summary without raw JSON or SHA256.
    let turn3_screen = pty.screen();
    assert!(
        turn3_screen.contains("verification · exit 0"),
        "{}",
        turn3_screen.frame_dump()
    );
    assert!(
        !turn3_screen.contains("verified_manifest_sha256")
            && !turn3_screen.contains("\"exit_code\""),
        "{}",
        turn3_screen.frame_dump()
    );
    assert_eq!(
        std::fs::read_to_string(scenario.root().join("note.txt")).unwrap(),
        "hello multi-turn\n"
    );

    // Turns 4 & 5: submit Turn 4, queue Turn 5 while Turn 4 is still Running, then release gate.
    pty.write(b"Start turn 4 slow task\r");
    assert!(provider.wait_for_calls(5, Duration::from_secs(5)));
    assert!(pty.wait_for_screen_text("Running", Duration::from_secs(5)));
    pty.write(b"Turn 5 follow-up prompt\r");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Follow-up queued")
    }));
    slow_gate.release();
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("Turn 5 queued follow-up completed.")
                && screen.contains("Ready for follow-up")
                && screen.row(25).contains("Ask a follow-up")
        }),
        "queued multi-turn follow-up did not converge:\n{}",
        pty.screen().frame_dump()
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 6);
    let final_messages = requests[5].body["messages"].as_array().unwrap();
    let user_prompts: Vec<&str> = final_messages
        .iter()
        .filter(|msg| msg["role"] == "user")
        .filter_map(|msg| msg["content"].as_str())
        .filter(|text| !text.starts_with("<repository-context>"))
        .collect();
    assert_eq!(
        user_prompts,
        vec![
            "Hi",
            "第二轮追问：总结上一轮",
            "Please create note.txt",
            "Start turn 4 slow task",
            "Turn 5 follow-up prompt",
        ]
    );
    let assistant_replies: Vec<&str> = final_messages
        .iter()
        .filter(|msg| msg["role"] == "assistant")
        .filter_map(|msg| msg["content"].as_str())
        .filter(|text| !text.is_empty())
        .collect();
    assert_eq!(
        assistant_replies,
        vec![
            "Hello from streamed turn 1.",
            "Turn 2 remembers your greeting.",
            "Turn 3 wrote note.txt successfully.",
            "Turn 4 slow work finished.",
        ]
    );

    pty.write(F10);
    let report = pty.finish_report(Duration::from_secs(5));
    assert!(report.status.success());
    assert!(report.cleanup.process_group_reaped);
    assert!(!report.cleanup.forced_termination);
    assert!(
        report.modes.restored,
        "terminal modes leaked on exit: {:?}",
        report.modes
    );
    provider.assert_consumed();
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn vt100_editorial_stage_latte_lens_tabs_split_resize_and_modal_cursor() {
    const F3: &[u8] = b"\x1bOR";
    const F6: &[u8] = b"\x1b[17~";
    const CTRL_O: &[u8] = b"\x0f";
    const ALT_1: &[u8] = b"\x1b1";
    const ALT_2: &[u8] = b"\x1b2";
    const ALT_3: &[u8] = b"\x1b3";
    const ALT_ENTER: &[u8] = b"\x1b\r";
    const ALT_RIGHT: &[u8] = b"\x1b[1;3C";
    const CTRL_LEFT: &[u8] = b"\x1b[1;5D";

    let scenario = Scenario::new();
    // Initialize a real Git repo so the right workspace pane exercises live
    // `latte-lens` branch detection, file tree, syntax preview, and Git diff.
    let run_git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(scenario.root())
            .env("HOME", scenario.home())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Latte Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Latte Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q", "-b", "main"]);
    std::fs::write(
        scenario.root().join("README.md"),
        "# Latte Demo\n\nEditorial stage preview line.\n",
    )
    .expect("write README.md");
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-q", "-m", "initial"]);

    let provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "call-console-write",
            "write_file",
            &serde_json::json!({"path": "console.txt", "content": "console verified\n"}),
        ),
        ProviderReply::completion("Console turn completed cleanly."),
    ]);
    scenario.write_config_with_provider_fields(
        provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        ".latte/latte-code.db",
        ",streaming:false",
    );

    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "console-e2e-secret");
    let mut pty = PtySession::spawn_with_size(command, 36, 130);

    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.row(0).contains("Overview")
                && screen.row(0).contains("Files")
                && screen.row(0).contains("Diff")
                && screen.contains("CONTEXT")
                && screen.contains("WORKSPACE")
                && screen.contains("git:   main")
                && screen.contains("CHANGES")
                && screen.contains("╭")
                && screen.contains("╰")
        }),
        "Editorial Stage + tabbed right workspace pane did not initialize:\n{}",
        pty.screen().frame_dump()
    );

    // Trailing workspace directory name stays visible (leading ellipsis when clipped).
    let root_name = scenario
        .root()
        .file_name()
        .and_then(|name| name.to_str())
        .expect("temp workspace basename");
    assert!(
        pty.screen().contains(root_name),
        "workspace basename {root_name} missing:\n{}",
        pty.screen().frame_dump()
    );

    // Opening Ctrl+P hides the composer cursor; Esc restores it.
    assert!(pty.screen().cursor_visible());
    pty.write(CTRL_P);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Commands") && !screen.cursor_visible()
        }),
        "command palette must hide composer cursor:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"\x1b");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            !screen.contains("Commands") && screen.cursor_visible()
        }),
        "closing command palette must restore cursor:\n{}",
        pty.screen().frame_dump()
    );

    // Run one turn with a file edit + verification so Overview / Files / Diff have live data.
    pty.write(b"Create console.txt\r");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Permission required") && screen.contains("console.txt")
    }));
    pty.write(b"y");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Permission required") && screen.contains("/usr/bin/true")
    }));
    pty.write(b"y");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Console turn completed cleanly.")
                && screen.contains("Ready for follow-up")
                && screen.contains("console.txt")
                && screen.contains("verification · exit 0")
                && !screen.contains("├─")
                && !screen.contains("└─")
        }),
        "completed turn did not render Editorial Stage cleanly:\n{}",
        pty.screen().frame_dump()
    );
    assert_eq!(
        pty.screen()
            .count_occurrences("Console turn completed cleanly."),
        1
    );

    // Ctrl+O toggles inline tool details without leaving Composer.
    pty.write(CTRL_O);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Target: console.txt")
        }),
        "Ctrl+O did not expand inline tool metadata:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(CTRL_O);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("Target: console.txt")
    }));

    // Alt+2 opens live `latte-lens` Files tree; Alt+Enter previews the selected file; Alt+Right pans.
    pty.write(ALT_2);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("README.md") && screen.contains("console.txt")
        }),
        "Files tab did not load real workspace files via latte-lens:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(ALT_ENTER);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("← Files")
                && (screen.contains("Editorial stage preview line.")
                    || screen.contains("console verified"))
        }),
        "Files tab did not render live latte-lens CodeWell preview:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(ALT_RIGHT);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("col +6")
        }),
        "horizontal code pan did not advance:\n{}",
        pty.screen().frame_dump()
    );

    // Alt+3 switches to live `latte-lens` Diff tab showing the created file diff.
    pty.write(ALT_3);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("console.txt") && screen.contains("console verified")
        }),
        "Diff tab did not load real latte-lens diff:\n{}",
        pty.screen().frame_dump()
    );

    // Ctrl+Left widens the right pane; F3 hides it cleanly; F3 reopens; F6 / Alt+1 returns to Overview.
    let before_div_col = pty
        .screen()
        .row(2)
        .chars()
        .position(|ch| ch == '│')
        .expect("vertical pane divider");
    pty.write(CTRL_LEFT);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen
                .row(2)
                .chars()
                .position(|ch| ch == '│')
                .is_some_and(|col| col < before_div_col)
        }),
        "Ctrl+Left did not widen right workspace pane:\n{}",
        pty.screen().frame_dump()
    );

    pty.write(F3);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(0).contains("F3 Panel") && !screen.row(0).contains("Overview")
    }));
    pty.write(F3);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(0).contains("Overview")
    }));
    pty.write(F6);
    pty.write(ALT_1);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("CONTEXT") && screen.contains("WORKSPACE")
    }));

    pty.write(F10);
    let report = pty.finish_report(Duration::from_secs(5));
    assert!(report.status.success());
    assert!(report.cleanup.process_group_reaped);
    assert!(!report.cleanup.forced_termination);
    assert!(
        report.modes.restored,
        "terminal modes leaked on exit: {:?}",
        report.modes
    );
    provider.assert_consumed();
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn vt100_markdown_tables_code_cards_and_tool_phase_folding() {
    const CTRL_O: &[u8] = b"\x0f";
    const ALT_2: &[u8] = b"\x1b2";
    const ALT_DOWN: &[u8] = b"\x1b[1;3B";
    const ALT_LEFT: &[u8] = b"\x1b[1;3D";
    const ALT_ENTER: &[u8] = b"\x1b\r";

    let scenario = Scenario::new();
    let run_git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(scenario.root())
            .env("HOME", scenario.home())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Latte Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Latte Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(scenario.root().join("src")).expect("create src dir");
    std::fs::write(
        scenario.root().join("README.md"),
        "# Audit Demo\n\nneedle line for search.\n",
    )
    .expect("write README.md");
    std::fs::write(
        scenario.root().join("src/main.rs"),
        "fn main() {\n    println!(\"needle\");\n}\n",
    )
    .expect("write src/main.rs");
    run_git(&["add", "README.md", "src/main.rs"]);
    run_git(&["commit", "-q", "-m", "initial"]);

    let read = serde_json::json!({"path": "README.md", "start_line": 1, "end_line": 10});
    let list = serde_json::json!({"path": "."});
    let search = serde_json::json!({
        "query": "needle",
        "regex": false,
        "max_results": 20,
        "max_output": 4096
    });
    let manifest = serde_json::json!({"max_output": 4096});
    let diff = serde_json::json!({"max_output": 4096});
    let markdown_reply = concat!(
        "# Workspace Audit\n\n",
        "Overview with **bold**, *italic*, and `crates/latte-tui` inline code.\n\n",
        "## Module Table\n\n",
        "| Crate | Lines | Notes |\n",
        "| --- | --- | --- |\n",
        "| `latte-tui` | 15k | 界面渲染 |\n",
        "| `latte-code` | 4k | 命令行入口 |\n",
        "| ragged |\n\n",
        "| not a table |\n",
        "| missing separator |\n\n",
        "### Key Checks\n\n",
        "- First bullet with `inline_symbol` and superlongunbreakableidentifierwithoutspaces1234567890\n",
        "* Second bullet with **emphasis** and *italic*\n",
        "+ Third bullet with `unclosed inline\n\n",
        "1. Ordered step one\n",
        "2) Ordered step two\n\n",
        "> Quiet editorial note without heavy bars.\n\n",
        "---\n\n",
        "```rust\n",
        "// code comment\n",
        "fn verify_stage(ok: bool) {\n",
        "    println!(\"stage={ok}\");\n",
        "}\n",
        "```\n\n",
        "```sh\n",
        "```\n\n",
        "```\n",
        "plain fenced block\n",
        "```\n",
    );

    let provider = ScriptedProvider::start([
        ProviderReply::tool_calls([
            ("manifest-1", "read_project_manifest", &manifest),
            ("list-1", "list_directory", &list),
            ("read-1", "read_file", &read),
            ("search-1", "search", &search),
            ("diff-1", "git_diff", &diff),
        ]),
        ProviderReply::completion(markdown_reply),
    ]);
    scenario.write_config_with_provider_fields(
        provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        ".latte/latte-code.db",
        ",streaming:false",
    );

    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "markdown-e2e-secret");
    let mut pty = PtySession::spawn_with_size(command, 66, 130);

    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(0).contains("Overview") && screen.contains("Describe an outcome")
    }));

    pty.write(b"Audit the workspace\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Ready for follow-up")
                && screen.contains("Workspace Audit")
                && screen.contains("plain fenced block")
        }),
        "rich Markdown completion did not settle on screen:\n{}",
        pty.screen().frame_dump()
    );

    let rendered = pty.screen();
    // Phase-cluster folding compresses completed consecutive tool calls into one calm row.
    assert!(
        rendered.contains("▸ ") && rendered.contains("Ctrl+O details"),
        "expected folded tool phase cluster row:\n{}",
        rendered.frame_dump()
    );
    // Editorial Markdown: rounded GFM table, CJK alignment, clean inline code, code cards, lists.
    assert!(
        rendered.contains("╭")
            && rendered.contains("┬")
            && rendered.contains("╰")
            && rendered.contains("界面渲染")
            && rendered.contains("crates/latte-tui")
            && !rendered.contains("`crates/latte-tui`")
            && rendered.contains("• First bullet")
            && rendered.contains("1. Ordered step one")
            && rendered.contains("Quiet editorial note")
            && rendered.contains("fn verify_stage(ok: bool)")
            && rendered.contains("    println!(\"stage={ok}\");")
            && rendered.contains("plain fenced block"),
        "rich Markdown elements missing or malformed:\n{}",
        rendered.frame_dump()
    );

    // Inline code uses clean foreground-only ice-blue (#7fb7d7) without literal backticks.
    let (_, _, inline_styles) = rendered
        .find_styled("crates/latte-tui")
        .expect("styled inline code span");
    assert!(inline_styles.iter().all(|style| {
        style.fg
            == latte_term_test::TerminalColor::Rgb {
                r: 127,
                g: 183,
                b: 215,
            }
    }));

    // Ctrl+O expands the folded tool phase cluster and folds it back cleanly.
    pty.write(CTRL_O);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Query: needle") && screen.contains("git_diff")
        }),
        "Ctrl+O did not expand folded tool cluster:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(CTRL_O);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("▸ ") && screen.contains("Ctrl+O details")
        }),
        "second Ctrl+O did not re-fold tool cluster:\n{}",
        pty.screen().frame_dump()
    );

    // Files tab exercises live tree navigation, directory expansion, preview, and return to tree.
    pty.write(ALT_2);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("src") && screen.contains("README.md")
    }));
    pty.write(ALT_ENTER);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("main.rs") || screen.contains("← Files")
    }));
    pty.write(ALT_DOWN);
    pty.write(ALT_ENTER);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("← Files")
    }));
    pty.write(ALT_LEFT);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("← Files") && screen.contains("README.md")
    }));

    pty.write(F10);
    let report = pty.finish_report(Duration::from_secs(5));
    assert!(report.status.success());
    assert!(report.cleanup.process_group_reaped);
    assert!(!report.cleanup.forced_termination);
    assert!(
        report.modes.restored,
        "terminal modes leaked on exit: {:?}",
        report.modes
    );
    provider.assert_consumed();
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn vt100_mouse_tabs_split_drag_diff_hunks_and_streaming_markdown() {
    const F3: &[u8] = b"\x1bOR";
    const SHIFT_TAB: &[u8] = b"\x1b[Z";
    const ALT_UP: &[u8] = b"\x1b[1;3A";
    const ALT_DOWN: &[u8] = b"\x1b[1;3B";
    const ALT_LEFT: &[u8] = b"\x1b[1;3D";
    const ALT_RIGHT: &[u8] = b"\x1b[1;3C";
    const CTRL_RIGHT: &[u8] = b"\x1b[1;5C";

    let scenario = Scenario::new();
    let run_git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(scenario.root())
            .env("HOME", scenario.home())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Latte Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Latte Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(scenario.root().join("src/nested")).expect("create src/nested");
    std::fs::create_dir_all(scenario.root().join("assets")).expect("create assets");
    std::fs::write(
        scenario.root().join("README.md"),
        "# Latte\n\n> quote line\n\n- list with [link](https://example.com), **bold**, *italic*, `code`\n\n---\nold summary line\nkeep context line\n",
    )
    .expect("write README.md");
    std::fs::write(
        scenario.root().join("src/lib.rs"),
        "// sample rust file\npub struct Answer(pub u32);\npub fn answer() -> Answer {\n\tlet label = \"ok\";\n\tlet _ = label;\n\tAnswer(42)\n}\n",
    )
    .expect("write src/lib.rs");
    std::fs::write(
        scenario.root().join("src/nested/deep.rs"),
        "pub const DEEP: u32 = 7;\n",
    )
    .expect("write src/nested/deep.rs");
    std::fs::write(scenario.root().join("empty.txt"), "").expect("write empty.txt");
    std::fs::write(scenario.root().join("removed.txt"), "gone soon\n").expect("write removed.txt");
    std::fs::write(scenario.root().join("old.txt"), "rename source\n").expect("write old.txt");
    run_git(&[
        "add",
        "README.md",
        "src/lib.rs",
        "src/nested/deep.rs",
        "empty.txt",
        "removed.txt",
        "old.txt",
    ]);
    run_git(&["commit", "-q", "-m", "initial"]);

    // Produce Modified (with @@ hunk), Staged Added, Deleted, Renamed, and Untracked binary changes.
    std::fs::write(
        scenario.root().join("README.md"),
        "# Latte\n\n> quote line\n\n- list with [link](https://example.com), **bold**, *italic*, `code`\n\n---\nnew summary line with horizontal overflow content for diff panning\nkeep context line\n",
    )
    .expect("modify README.md");
    std::fs::write(scenario.root().join("staged.txt"), "newly staged\n").expect("write staged.txt");
    run_git(&["add", "staged.txt"]);
    std::fs::remove_file(scenario.root().join("removed.txt")).expect("remove removed.txt");
    run_git(&["mv", "old.txt", "renamed.txt"]);
    std::fs::write(
        scenario.root().join("assets/bin.dat"),
        [0_u8, 1, 2, 3, 255, 254, 0, 42],
    )
    .expect("write binary file");

    let write_args = serde_json::json!({
        "path": "notes.txt",
        "content": "before edit\n",
        "create_intent": true
    });
    let edit_args = serde_json::json!({
        "path": "notes.txt",
        "before": "before edit",
        "after": "after edit"
    });
    let proc_args = serde_json::json!({
        "argv": ["/bin/echo", "ok"],
        "cwd": ".",
        "env": {},
        "timeout_ms": 5000,
        "grace_ms": 50,
        "stdout_cap": 1024,
        "stderr_cap": 1024
    });

    let provider = ScriptedProvider::start([
        ProviderReply::tool_call("w-1", "write_file", &write_args),
        ProviderReply::tool_call("e-1", "edit_file", &edit_args),
        ProviderReply::tool_call("p-1", "process", &proc_args),
        ProviderReply::raw(
            200,
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"## Streamed Summary\\n\\n\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"| File | Status | Notes |\\n| --- | --- | --- |\\n| `notes.txt` | ok | 中文宽度自适应表格测试 |\\n\\nUpdated `notes.txt` with **streaming** Markdown:\\n\\n```rust\\n// done\\nlet v = 1;\\n```\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
        ),
    ]);
    scenario.write_config_with_provider_fields(
        provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        ".latte/latte-code.db",
        ",streaming:true",
    );

    let mut command = scenario.command(&["tui"]);
    command
        .env("TEST_OPENAI_KEY", "mouse-e2e-secret")
        .env("LATTE_TUI_MOUSE_CAPTURE", "1");
    let mut pty = PtySession::spawn_with_size(command, 36, 130);

    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(0).contains("Overview")
            && screen.row(0).contains("Files")
            && screen.row(0).contains("Diff")
            && screen.contains("README.md")
    }));

    // Switch to Full-auto so write_file + edit_file + process execute and fold into a cluster.
    pty.write(SHIFT_TAB);
    assert!(pty.wait_for_screen_text("Auto-edit", Duration::from_secs(5)));
    pty.write(SHIFT_TAB);
    assert!(pty.wait_for_screen_text("Full-auto", Duration::from_secs(5)));

    pty.write(b"Update notes and run echo\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("Streamed Summary")
                && screen.contains("Ready for follow-up")
                && screen.contains("▸ ")
                && screen.contains("Ctrl+O details")
        }),
        "streaming Markdown + Full-auto tool cluster did not settle:\n{}",
        pty.screen().frame_dump()
    );

    // Click an entry in Overview CHANGES to jump straight into Diff tab.
    let (readme_change_row, readme_change_col) = pty
        .screen()
        .find("README.md")
        .expect("README.md in Overview CHANGES");
    pty.click(readme_change_col, readme_change_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("-old summary") || screen.contains("+new summary")
        }),
        "clicking README.md in Overview CHANGES did not open its Diff:\n{}",
        pty.screen().frame_dump()
    );
    // Pan Diff horizontally and cycle across modified, staged, deleted, renamed, and binary diffs.
    pty.write(ALT_RIGHT);
    assert!(
        pty.wait_for_screen_text("col +6", Duration::from_secs(5)),
        "Diff horizontal pan did not advance:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(ALT_LEFT);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| !screen.contains("col +6")));
    for _ in 0..4 {
        pty.write(ALT_DOWN);
    }
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| screen.contains("5/")),
        "Alt+Down past 4th file did not window Diff selector:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(ALT_UP);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| screen.contains("4/")),
        "Alt+Up did not step back in Diff selector:\n{}",
        pty.screen().frame_dump()
    );

    // Click the `Files` tab via SGR 1006 mouse input; lazily expand depth-2 `nested/`, preview
    // `src/lib.rs`, `README.md` (Markdown highlights), and `assets/bin.dat` (unsupported binary).
    let (_, files_col) = pty.screen().find("Files").expect("Files tab coordinates");
    pty.click(files_col, 0);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("assets")
                && screen.contains("src")
                && screen.contains("nested")
                && screen.contains("README.md")
        }),
        "clicking Files tab did not open file tree:\n{}",
        pty.screen().frame_dump()
    );
    // Click `nested` to trigger lazy `LensWorker::expand_directory` (depth >= 2), then click again to collapse.
    let (nested_row, nested_col) = pty.screen().find("nested").expect("nested dir row");
    pty.click(nested_col, nested_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| screen.contains("deep.rs")),
        "clicking nested/ did not lazily load deep.rs via expand_directory:\n{}",
        pty.screen().frame_dump()
    );
    pty.click(nested_col, nested_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| !screen.contains("deep.rs")),
        "second click on nested/ did not collapse directory:\n{}",
        pty.screen().frame_dump()
    );
    // Click `empty.txt` to exercise `(empty file)` code well branch, then return.
    let (empty_row, empty_col) = pty.screen().find("empty.txt").expect("empty.txt row");
    pty.click(empty_col, empty_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("← Files") && screen.contains("(empty file)")
        }),
        "empty file preview did not render (empty file):\n{}",
        pty.screen().frame_dump()
    );
    pty.write(ALT_LEFT);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("← Files") && screen.contains("lib.rs")
    }));
    // Click `lib.rs` to preview syntax-highlighted Rust code, scroll & pan, jump to its clean Diff
    // via the header `Diff` chip, then switch back to Files and click `← Files`.
    let (lib_row, lib_col) = pty.screen().find("lib.rs").expect("lib.rs row");
    pty.click(lib_col, lib_row);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("← Files") && screen.contains("Answer(42)")
    }));
    pty.scroll_down(files_col, 10);
    pty.scroll_up(files_col, 10);
    pty.write(ALT_RIGHT);
    assert!(pty.wait_for_screen_text("col +6", Duration::from_secs(5)));
    let (back_row, _) = pty.screen().find("← Files").expect("← Files breadcrumb");
    let diff_chip_col = pty
        .screen()
        .row(back_row)
        .rfind("Diff")
        .and_then(|byte_idx| {
            u16::try_from(pty.screen().row(back_row)[..byte_idx].chars().count()).ok()
        })
        .expect("Diff chip in preview header");
    pty.click(diff_chip_col, back_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("has no uncommitted changes") || screen.contains("No uncommitted")
        }),
        "clicking preview header Diff chip on clean lib.rs did not open empty diff:\n{}",
        pty.screen().frame_dump()
    );
    pty.click(files_col, 0);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("← Files") && screen.contains("Answer(42)")
    }));
    let (back_row, back_col) = pty.screen().find("← Files").expect("← Files breadcrumb");
    pty.click(back_col, back_row);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("← Files") && screen.contains("README.md")
    }));
    // Click `README.md` to exercise Markdown preview highlights, then return via Alt+Left.
    let (md_row, md_col) = pty.screen().find("README.md").expect("README.md row");
    pty.click(md_col, md_row);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("← Files") && screen.contains("quote line")
    }));
    pty.write(ALT_LEFT);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("← Files") && screen.contains("bin.dat")
    }));
    // Click `bin.dat` to exercise unsupported binary preview handling, then return.
    let (bin_row, bin_col) = pty.screen().find("bin.dat").expect("bin.dat row");
    pty.click(bin_col, bin_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("← Files") && screen.contains("Preview unavailable for this file type.")
        }),
        "binary preview did not surface an unsupported/binary message:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(ALT_LEFT);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("← Files") && screen.contains("staged.txt")
    }));
    // Remove `staged.txt` on disk and click it in Files tree to prove scoped preview error renders.
    std::fs::remove_file(scenario.root().join("staged.txt")).expect("remove staged.txt");
    let (staged_row, staged_col) = pty.screen().find("staged.txt").expect("staged.txt row");
    pty.click(staged_col, staged_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("← Files") && screen.contains("! ")
        }),
        "vanished file preview did not render scoped preview error:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(ALT_LEFT);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("← Files") && screen.contains("README.md")
    }));
    // Scroll transcript pane via mouse wheel and verify screen remains healthy.
    pty.scroll_up(10, 10);
    pty.scroll_down(10, 10);
    assert!(pty.wait_for_screen_text("Streamed Summary", Duration::from_secs(5)));

    // Drag the vertical divider left via mouse drag, narrow via Ctrl+Right, then click `×`.
    let before_div_col = u16::try_from(
        pty.screen()
            .row(2)
            .chars()
            .position(|ch| ch == '│')
            .expect("vertical pane divider"),
    )
    .expect("divider col fits u16");
    pty.drag(before_div_col, 6, before_div_col.saturating_sub(6), 6);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen
                .row(2)
                .chars()
                .position(|ch| ch == '│')
                .is_some_and(|col| col < usize::from(before_div_col))
        }),
        "mouse drag did not widen right workspace pane:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(CTRL_RIGHT);
    let (_, close_col) = pty.screen().find("×").expect("close button coordinates");
    pty.click(close_col, 0);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.row(0).contains("F3 Panel") && !screen.row(0).contains("Overview")
        }),
        "clicking × did not collapse right workspace pane:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(F3);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(0).contains("Overview")
    }));
    // Narrow resize exercises compact Markdown table column shrinking and non-split composer.
    pty.resize(24, 54);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.size() == (24, 54) && screen.contains("let v = 1;")
    }));

    // Exit cleanly and assert full paired DEC (including mouse capture) + Kitty restoration.
    pty.write(F10);
    let report = pty.finish_report(Duration::from_secs(5));
    assert!(report.status.success());
    assert!(report.cleanup.process_group_reaped);
    assert!(!report.cleanup.forced_termination);
    assert!(
        report.modes.restored,
        "terminal modes (including mouse capture) leaked on exit: {:?}",
        report.modes
    );
    assert!(report.modes.disabled_private_modes.contains(&1049));
    assert!(report.modes.disabled_private_modes.contains(&1000));
    assert!(report.modes.disabled_private_modes.contains(&1006));
    assert!(report.modes.disabled_private_modes.contains(&2004));
    provider.assert_consumed();
}
