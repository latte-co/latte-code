use super::support::{ProviderReply, PtyScreen, PtySession, ReplyGate, Scenario, ScriptedProvider};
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
    assert!(pty.wait_for_output(b"Shortcuts", Duration::from_secs(5)));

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
    assert!(pty.wait_for_output(b"Shortcuts", Duration::from_secs(5)));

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
    assert!(pty.wait_for_visible_text("Describe an outcome", Duration::from_secs(5)));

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
            let prompt_prefix_matches = cursor_row == 29
                && cursor_col >= 2
                && screen
                    .cell(cursor_row, cursor_col - 2)
                    .is_some_and(|cell| cell.contents() == "›");
            let ready = screen.is_alternate_screen()
                && screen.bracketed_paste_enabled()
                && screen.cursor_visible()
                && screen.contains("Describe an outcome")
                && screen.row(28).contains('╭')
                && screen.row(29).contains("Ask Latte Code")
                && screen.row(30).contains('╰')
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
            screen.row(sessions_row).contains("›")
                && screen
                    .find_styled("/sessions")
                    .is_some_and(|(_, _, styles)| styles.iter().all(|style| style.bold))
        }),
        "Down arrow did not move active ListRow highlight to /sessions:\n{}",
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
        0,
        "visual silence omits noisy ● Completed banner in conversation stream:\n{}",
        settled.frame_dump()
    );
    assert_eq!(
        settled.count_occurrences("Ready for follow-up"),
        1,
        "WhisperBar must report Ready for follow-up once:\n{}",
        settled.frame_dump()
    );
    assert_eq!(
        settled.count_occurrences("你好 🙂 e2e"),
        1,
        "submitted prompt must remain only in the transcript bubble:\n{}",
        settled.frame_dump()
    );
    let composer_band = settled.region_text(28, 0, 4, 100);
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
        screen.row(27).contains("Ask Latte Code")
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
        turn2_screen.contains("Turn 1 · Completed") && turn2_screen.contains("Turn 2 · Completed"),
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
            && screen.contains("Changed")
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
                && screen.row(27).contains("Ask a follow-up")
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
    const CTRL_B: &[u8] = b"\x02";
    const CTRL_O: &[u8] = b"\x0f";
    const CTRL_BRACKET: &[u8] = b"\x1d";
    const CTRL_BACKSLASH: &[u8] = b"\x1c";
    const ALT_1: &[u8] = b"\x1b1";
    const ALT_2: &[u8] = b"\x1b2";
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
            screen.row(0).contains("Changes")
                && screen.row(0).contains("Files")
                && screen.contains("Working tree clean")
                && screen.contains("main · Elastic")
                && screen.contains("╭")
                && screen.contains("╰")
        }),
        "Dual-Pane Pair Workbench (`Changes` | `Files`) did not initialize:\n{}",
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

    // Opening Ctrl+P renders anchored FloatTray above Composer (keeping row 0 & Right Pane visible!) and hides cursor.
    assert!(pty.screen().cursor_visible());
    pty.write(CTRL_P);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Commands")
                && screen.row(0).contains("Latte Code")
                && screen.row(0).contains("Changes")
                && !screen.cursor_visible()
        }),
        "command FloatTray must anchor above composer without hiding header or right pane:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"\x1b");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            !screen.contains("Commands") && screen.cursor_visible()
        }),
        "closing command FloatTray must restore cursor:\n{}",
        pty.screen().frame_dump()
    );

    // Run one turn with a file edit + verification: Live Agent Follow automatically previews proposed diff during approval!
    pty.write(b"Create console.txt\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Permission required")
                && screen.contains("console.txt")
                && screen.contains("‹ Approval")
                && screen.contains("+console verified")
        }),
        "Live Agent Follow did not preview proposed write_file diff in Right Pane:\n{}",
        pty.screen().frame_dump()
    );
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
                && screen.contains("Checks")
                && screen.contains("verification · exit 0")
                && !screen.contains("├─")
                && !screen.contains("└─")
        }),
        "completed turn did not render Dual-Pane Pair Workbench cleanly:\n{}",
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

    // Alt+2 opens live `latte-lens` Files tree; Alt+Enter drills into 54% CodeReader; Alt+Right pans.
    let rail_div_col = pty
        .screen()
        .row(2)
        .chars()
        .position(|ch| ch == '│')
        .expect("elastic rail divider");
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
            screen.contains("‹ Files")
                && (screen.contains("Editorial stage preview line.")
                    || screen.contains("console verified"))
                && screen
                    .row(2)
                    .chars()
                    .position(|ch| ch == '│')
                    .is_some_and(|col| col < rail_div_col)
        }),
        "drilling into Files CodeReader did not elastically widen Right Pane:\n{}",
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

    // Alt+1 returns to Changes rail; Alt+Enter drills into live `latte-lens` DiffReader for `console.txt`.
    pty.write(ALT_1);
    pty.write(ALT_ENTER);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("‹ Changes")
                && screen.contains("console.txt")
                && screen.contains("console verified")
        }),
        "Changes DiffReader did not load real latte-lens diff:\n{}",
        pty.screen().frame_dump()
    );

    // Return to Changes rail (Alt+1), test Ctrl+\ Pinned 50% toggle, Ctrl+Left manual widen, and Ctrl+B / F3 hide/show.
    pty.write(ALT_1);
    assert!(pty.wait_for_screen_text("main · Elastic", Duration::from_secs(5)));
    pty.write(CTRL_BACKSLASH);
    assert!(pty.wait_for_screen_text("main · Pinned 50%", Duration::from_secs(5)));
    pty.write(CTRL_BACKSLASH);
    assert!(pty.wait_for_screen_text("main · Elastic", Duration::from_secs(5)));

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

    pty.write(CTRL_B);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(0).contains("^B Pane") && !screen.row(0).contains("Changes")
    }));
    pty.write(F3);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(0).contains("Changes")
    }));
    pty.write(F6);
    pty.write(ALT_1);
    // Focus Right Pane via Ctrl+] and return via Kitty CSI-u Escape so it never coalesces with F10.
    pty.write(CTRL_BRACKET);
    pty.write(ESCAPE);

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
        screen.row(0).contains("Changes") && screen.contains("Describe an outcome")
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
        rendered.contains("▸ ") && rendered.contains("^O details"),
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

    // Inline code uses calm rime ice-blue `syntax.inline_code` (#8AB8E6) without literal backticks.
    let (_, _, inline_styles) = rendered
        .find_styled("crates/latte-tui")
        .expect("styled inline code span");
    assert!(inline_styles.iter().all(|style| {
        style.fg
            == latte_term_test::TerminalColor::Rgb {
                r: 0x8A,
                g: 0xB8,
                b: 0xE6,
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
            screen.contains("▸ ") && screen.contains("^O details")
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
        screen.contains("main.rs") || screen.contains("‹ Files")
    }));
    pty.write(ALT_DOWN);
    pty.write(ALT_ENTER);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("‹ Files")
    }));
    pty.write(ALT_LEFT);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("‹ Files") && screen.contains("README.md")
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
        .env("LATTE_CLIPBOARD", "osc52");
    let mut pty = PtySession::spawn_with_size(command, 36, 130);

    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(0).contains("Changes")
            && screen.row(0).contains("Files")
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
                && screen.contains("^O details")
        }),
        "streaming Markdown + Full-auto tool cluster did not settle:\n{}",
        pty.screen().frame_dump()
    );

    // Click an entry in Changes rail to drill directly into its 54% DiffReader!
    let (readme_change_row, readme_change_col) = pty
        .screen()
        .find("README.md")
        .expect("README.md in Changes rail");
    pty.click(readme_change_col, readme_change_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("‹ Changes")
                && (screen.contains("-old summary") || screen.contains("+new summary"))
        }),
        "clicking README.md in Changes rail did not open its DiffReader:\n{}",
        pty.screen().frame_dump()
    );
    // Pan Diff horizontally, step across changed files via `]` / `[`, and collapse back via `‹ Changes`.
    pty.write(ALT_RIGHT);
    assert!(
        pty.wait_for_screen_text("col +6", Duration::from_secs(5)),
        "Diff horizontal pan did not advance:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(ALT_LEFT);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| !screen.contains("col +6")));
    pty.write(b"]");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| !screen
            .contains("+new summary")),
        "`]` did not step to next changed file:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"[");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("-old summary") || screen.contains("+new summary")
        }),
        "`[` did not step back to README.md:\n{}",
        pty.screen().frame_dump()
    );
    let (back_changes_row, back_changes_col) = pty
        .screen()
        .find("‹ Changes")
        .expect("‹ Changes breadcrumb");
    pty.click(back_changes_col, back_changes_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.row(0).contains("Changes")
                && screen.row(0).contains("Files")
                && screen.contains("$ ")
        }),
        "clicking ‹ Changes did not collapse back to Changes rail:\n{}",
        pty.screen().frame_dump()
    );
    // Click the `Checks` process entry in `Changes` rail to open `LogReader`, then return via `‹ Changes`.
    let (chk_row, chk_col) = pty
        .screen()
        .find("$ ")
        .expect("Checks process row in Changes rail");
    pty.click(chk_col, chk_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("‹ Changes") && screen.contains("$ ")
        }),
        "clicking Checks row did not open LogReader:\n{}",
        pty.screen().frame_dump()
    );
    let (back_chk_row, back_chk_col) = pty
        .screen()
        .find("‹ Changes")
        .expect("‹ Changes breadcrumb from LogReader");
    pty.click(back_chk_col, back_chk_row);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(0).contains("Changes") && screen.row(0).contains("Files")
    }));
    let _ = (ALT_UP, ALT_DOWN);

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
    // Click `empty.txt` to exercise `(empty file)` CodeReader branch, then return.
    let (empty_row, empty_col) = pty.screen().find("empty.txt").expect("empty.txt row");
    pty.click(empty_col, empty_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("‹ Files") && screen.contains("(empty file)")
        }),
        "empty file preview did not render (empty file):\n{}",
        pty.screen().frame_dump()
    );
    pty.write(ALT_LEFT);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("‹ Files") && screen.contains("lib.rs")
    }));
    // Click `lib.rs` to preview syntax-highlighted Rust code, scroll & pan, switch to its clean Diff
    // via the header `Diff` Segmented chip, switch back via `File` chip, and click `‹ Files`.
    let (lib_row, lib_col) = pty.screen().find("lib.rs").expect("lib.rs row");
    pty.click(lib_col, lib_row);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("‹ Files") && screen.contains("Answer(42)")
    }));
    let reader_div_col = u16::try_from(
        pty.screen()
            .row(2)
            .chars()
            .position(|ch| ch == '│')
            .expect("reader vertical divider"),
    )
    .expect("reader divider fits u16");
    pty.click(reader_div_col + 2, 3);
    assert!(
        pty.wait_for_screen_text("@src/lib.rs:2", Duration::from_secs(5)),
        "clicking CodeReader line-number gutter did not cite @src/lib.rs:2 into Composer:\n{}",
        pty.screen().frame_dump()
    );
    pty.scroll_down(files_col, 10);
    pty.scroll_up(files_col, 10);
    pty.write(ALT_RIGHT);
    assert!(pty.wait_for_screen_text("col +6", Duration::from_secs(5)));
    let (back_row, _) = pty.screen().find("‹ Files").expect("‹ Files breadcrumb");
    let diff_chip_col = pty
        .screen()
        .row(back_row)
        .rfind("Diff")
        .and_then(|byte_idx| {
            u16::try_from(pty.screen().row(back_row)[..byte_idx].chars().count()).ok()
        })
        .expect("Diff Segmented chip in BreadcrumbBar");
    pty.click(diff_chip_col, back_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("has no uncommitted changes")
        }),
        "clicking BreadcrumbBar Diff chip on clean lib.rs did not open empty DiffReader:\n{}",
        pty.screen().frame_dump()
    );
    let file_chip_col = pty
        .screen()
        .row(back_row)
        .rfind("File")
        .and_then(|byte_idx| {
            u16::try_from(pty.screen().row(back_row)[..byte_idx].chars().count()).ok()
        })
        .expect("File Segmented chip in BreadcrumbBar");
    pty.click(file_chip_col, back_row);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("‹ Files") && screen.contains("Answer(42)")
    }));
    let (back_row, back_col) = pty.screen().find("‹ Files").expect("‹ Files breadcrumb");
    pty.click(back_col, back_row);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("‹ Files") && screen.contains("README.md")
    }));
    // Click `README.md` to exercise Markdown preview highlights, then return via Alt+Left.
    let (md_row, md_col) = pty.screen().find("README.md").expect("README.md row");
    pty.click(md_col, md_row);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("‹ Files") && screen.contains("quote line")
    }));
    pty.write(ALT_LEFT);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("‹ Files") && screen.contains("bin.dat")
    }));
    // Click `bin.dat` to exercise unsupported binary preview handling, then return.
    let (bin_row, bin_col) = pty.screen().find("bin.dat").expect("bin.dat row");
    pty.click(bin_col, bin_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("‹ Files") && screen.contains("Preview unavailable for this file type.")
        }),
        "binary preview did not surface an unsupported/binary message:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(ALT_LEFT);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("‹ Files") && screen.contains("staged.txt")
    }));
    // Remove `staged.txt` on disk and click it in Files tree to prove scoped preview error renders.
    std::fs::remove_file(scenario.root().join("staged.txt")).expect("remove staged.txt");
    let (staged_row, staged_col) = pty.screen().find("staged.txt").expect("staged.txt row");
    pty.click(staged_col, staged_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("‹ Files") && screen.contains("✕ ")
        }),
        "vanished file preview did not render scoped preview error:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(ALT_LEFT);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("‹ Files") && screen.contains("README.md")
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
    // Drag-select "Streamed Summary" in the Left Transcript and verify OSC 52 clipboard output!
    let (sum_row, sum_col) = pty
        .screen()
        .find("Streamed Summary")
        .expect("Streamed Summary heading");
    pty.drag(sum_col, sum_row, sum_col + 15, sum_row);
    assert!(
        pty.wait_for_output(
            b"\x1b]52;c;U3RyZWFtZWQgU3VtbWFyeQ==\x07",
            Duration::from_secs(5)
        ),
        "mouse drag text selection did not emit OSC 52 sequence for 'Streamed Summary'"
    );

    // Click `^O details` in transcript to expand folded tool cluster via mouse, then click `^P commands`
    // in WhisperBar and click `/help` in FloatTray!
    let (det_row, det_col) = pty
        .screen()
        .find("^O details")
        .expect("folded cluster details hint");
    pty.click(det_col, det_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            !screen.contains("^O details")
        }),
        "clicking ^O details row did not expand folded tool cluster:\n{}",
        pty.screen().frame_dump()
    );
    // Click Composer to focus Left Stage, then click `^P commands` in WhisperBar and `/help` in FloatTray!
    pty.click(10, 33);
    assert!(pty.wait_for_screen_text("^P commands", Duration::from_secs(5)));
    let (cmd_row, cmd_col) = pty
        .screen()
        .find("^P commands")
        .expect("WhisperBar ^P commands");
    pty.click(cmd_col, cmd_row);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Commands") && screen.contains("/help")
    }));
    let (help_row, help_col) = pty
        .screen()
        .find("/help")
        .expect("/help row in Commands FloatTray");
    pty.click(help_col, help_row);
    assert!(pty.wait_for_screen_text("Shortcuts", Duration::from_secs(5)));
    pty.click(help_col, help_row);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("Shortcuts")
    }));

    // Click `Elastic` in right footer to toggle 50% pin, `↻` to refresh, `»` to hide, and `«` at
    // the exact same top-right coordinate to re-open the sidebar without moving the mouse!
    let (pin_row, pin_col) = pty
        .screen()
        .find("Elastic")
        .expect("Elastic split label in right WhisperBar");
    pty.click(pin_col, pin_row);
    assert!(pty.wait_for_screen_text("Pinned 50%", Duration::from_secs(5)));
    let (_, refresh_col) = pty.screen().find("↻").expect("refresh sidebar button");
    pty.click(refresh_col, 0);
    let (_, hide_col) = pty.screen().find("»").expect("hide sidebar button");
    pty.click(hide_col, 0);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.row(0).contains("^B Pane")
                && screen.row(0).contains("«")
                && !screen.row(0).contains("Changes")
        }),
        "clicking » did not collapse right workspace pane:\n{}",
        pty.screen().frame_dump()
    );
    pty.click(hide_col, 0);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.row(0).contains("Changes")
        }),
        "clicking « at the same top-right coordinate did not re-open right workspace pane:\n{}",
        pty.screen().frame_dump()
    );
    let _ = F3;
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

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn vt100_design_system_file_mentions_citations_float_trays_and_themes() {
    const CTRL_BRACKET: &[u8] = b"\x1d";
    const CTRL_S: &[u8] = b"\x13";
    const CTRL_K: &[u8] = b"\x0b";
    const CTRL_Y: &[u8] = b"\x19";
    const CTRL_Q: &[u8] = b"\x11";

    let scenario = Scenario::new();
    scenario.init_git();
    std::fs::create_dir_all(scenario.root().join("src")).expect("create src");
    std::fs::write(
        scenario.root().join("src/lib.rs"),
        "pub fn first() -> u32 {\n    1\n}\npub fn second() -> u32 {\n    2\n}\n",
    )
    .expect("write src/lib.rs");
    std::fs::write(scenario.root().join("README.md"), "# Citation Demo\n").expect("write README");

    let provider = ScriptedProvider::start([ProviderReply::completion(
        "Cited @src/lib.rs:1-2 and @README.md verified.",
    )]);
    scenario.write_config_with_provider_fields(
        provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        ".latte/latte-code.db",
        ",streaming:false",
    );

    // 1. Light TrueColor polarity + runtime Ctrl+Y mouse toggle + `@` file mention + Right->Left `@path:line` citation!
    let mut command = scenario.command(&["tui"]);
    command
        .env("TEST_OPENAI_KEY", "design-system-e2e-secret")
        .env("LATTE_TUI_THEME", "light");
    let mut pty = PtySession::spawn_with_size(command, 34, 128);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(0).contains("Changes") && screen.row(0).contains("Files")
    }));

    // Toggle mouse capture off and back on at runtime via Ctrl+Y.
    pty.write(CTRL_Y);
    assert!(pty.wait_for_screen_text("Mouse: native terminal", Duration::from_secs(5)));
    pty.write(CTRL_Y);
    assert!(pty.wait_for_screen_text("Mouse: UI click", Duration::from_secs(5)));

    // Type `@R` in Composer -> anchored `Files` FloatTray appears directly above Composer; Enter completes `@README.md `.
    pty.write(b"Review @R");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("@README.md") && screen.row(0).contains("Latte Code")
        }),
        "@ file mention FloatTray did not appear above Composer:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Review @README.md ")
        }),
        "Enter on @ file mention did not complete @README.md into Composer:\n{}",
        pty.screen().frame_dump()
    );

    // Focus Right Pane via Ctrl+], switch to `Files` (`2`), select pre-expanded `src/lib.rs` (`j` + `Enter`),
    // extend line selection (`J`), and press `@` to cite `@src/lib.rs:1-2` back into Left Composer!
    pty.write(CTRL_BRACKET);
    pty.write(b"2");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("src") && screen.contains("lib.rs") && screen.contains("README.md")
    }));
    pty.write(b"j\r");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("‹ Files") && screen.contains("pub fn first()")
    }));
    pty.write(b"J@");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Review @README.md @src/lib.rs:1-2")
        }),
        "Right->Left `@` citation did not insert @src/lib.rs:1-2 into Composer:\n{}",
        pty.screen().frame_dump()
    );

    // Submit prompt containing both `@README.md` and `@src/lib.rs:1-2` TokenChips!
    pty.write(b"\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Cited @src/lib.rs:1-2 and @README.md verified.")
    }));

    // Exercise Ctrl+K (Models FloatTray) and Ctrl+S (Sessions FloatTray with `/` live filter).
    pty.write(CTRL_K);
    assert!(pty.wait_for_screen_text("Models", Duration::from_secs(5)));
    pty.write(ESCAPE);
    pty.write(CTRL_S);
    assert!(pty.wait_for_screen_text("Sessions", Duration::from_secs(5)));
    pty.write(b"/Review");
    assert!(pty.wait_for_screen_text("Review", Duration::from_secs(5)));
    pty.write(ESCAPE);
    pty.write(ESCAPE);

    // Exit via Ctrl+Q and verify full DEC (including runtime-toggled mouse capture) restoration.
    pty.write(CTRL_Q);
    let report = pty.finish_report(Duration::from_secs(5));
    assert!(report.status.success());
    assert!(report.modes.restored, "{:?}", report.modes);
    assert!(report.modes.disabled_private_modes.contains(&1000));
    assert!(report.modes.disabled_private_modes.contains(&1006));
    provider.assert_consumed();

    // 2. NO_COLOR=1 (`ColorMode::None`), Ansi256 Dark/Light (`dark-256`, `light-256`), and Ansi16 (`ansi16`)
    //    cold starts render cleanly and exit via Ctrl+Q.
    for (env_key, env_val) in [
        ("NO_COLOR", "1"),
        ("LATTE_TUI_THEME", "dark-256"),
        ("LATTE_TUI_THEME", "light-256"),
        ("LATTE_TUI_THEME", "ansi16"),
        ("LATTE_TUI_MOUSE_CAPTURE", "0"),
    ] {
        let mut mono_cmd = scenario.command(&["tui"]);
        mono_cmd.env(env_key, env_val);
        let mut mono_pty = PtySession::spawn_with_size(mono_cmd, 28, 112);
        assert!(mono_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
        assert!(mono_pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Latte Code") && screen.row(0).contains("Changes")
        }));
        mono_pty.write(CTRL_Q);
        assert!(
            mono_pty
                .finish_report(Duration::from_secs(5))
                .status
                .success()
        );
    }
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn vt100_live_execution_motion_phase_status_and_step_counters() {
    const SHIFT_TAB: &[u8] = b"\x1b[Z";
    const CTRL_C: &[u8] = b"\x1b[99;5u";
    const CTRL_Q: &[u8] = b"\x1b[113;5u";

    let scenario = Scenario::new();
    scenario.init_git();
    std::fs::write(scenario.root().join("README.md"), "# Live Motion\n").expect("write README.md");
    let fifo_path = scenario.root().join("tool.fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("spawn mkfifo")
            .success(),
        "mkfifo failed"
    );

    let gate_round_1 = ReplyGate::new();
    let gate_round_2 = ReplyGate::new();
    let gate_cancel = ReplyGate::new();

    let list_args = serde_json::json!({"path": "."});
    let read_args = serde_json::json!({"path": "README.md"});
    let diff_args = serde_json::json!({});
    let proc_args = serde_json::json!({
        "argv": ["/bin/cat", "tool.fifo"],
        "cwd": ".",
        "env": {},
        "timeout_ms": 10000,
        "grace_ms": 50,
        "stdout_cap": 1024,
        "stderr_cap": 1024
    });

    let provider = ScriptedProvider::start([
        ProviderReply::tool_call("l-1", "list_directory", &list_args).gated(&gate_round_1),
        ProviderReply::tool_calls([
            ("r-1", "read_file", &read_args),
            ("d-1", "git_diff", &diff_args),
            ("p-1", "process", &proc_args),
        ])
        .gated(&gate_round_2),
        ProviderReply::raw(
            200,
            "text/event-stream",
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Live execution \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"motion \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"converged.\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
        )
        .chunked(34, Duration::from_millis(90)),
        ProviderReply::json(
            200,
            &serde_json::json!({
                "choices": [{
                    "message": {
                        "content": "Checking manifest.",
                        "tool_calls": [{"id": "m-1", "function": {"name": "read_project_manifest", "arguments": "{}"}}]
                    }
                }]
            }),
        ),
        ProviderReply::json(
            200,
            &serde_json::json!({
                "choices": [{
                    "message": {
                        "content": "Inspecting diff.",
                        "tool_calls": [{"id": "g-1", "function": {"name": "git_diff", "arguments": "{}"}}]
                    }
                }]
            }),
        ),
        ProviderReply::json(
            200,
            &serde_json::json!({
                "choices": [{
                    "message": {
                        "content": "Writing note.",
                        "tool_calls": [{"id": "w-1", "function": {"name": "write_file", "arguments": "{\"path\":\"note.txt\",\"content\":\"hello\\n\",\"create_intent\":true}"}}]
                    }
                }]
            }),
        ),
        ProviderReply::json(
            200,
            &serde_json::json!({
                "choices": [{
                    "message": {
                        "content": "Editing note.",
                        "tool_calls": [{"id": "e-1", "function": {"name": "edit_file", "arguments": "{\"path\":\"note.txt\",\"before\":\"hello\",\"after\":\"hello world\"}"}}]
                    }
                }]
            }),
        ),
        ProviderReply::json(
            200,
            &serde_json::json!({
                "choices": [{
                    "message": {
                        "content": "Searching workspace.",
                        "tool_calls": [{"id": "s-1", "function": {"name": "search", "arguments": "{\"query\":\"Live\"}"}}]
                    }
                }]
            }),
        ),
        ProviderReply::completion("Single-step tool labels verified."),
        ProviderReply::completion("Cancelled round fallback.").gated(&gate_cancel),
    ]);
    scenario.write_config_with_provider_fields(
        provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        ".latte/latte-code.db",
        ",streaming:true",
    );

    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "live-motion-e2e-secret");
    let mut pty = PtySession::spawn_with_size(command, 36, 130);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(0).contains("Changes") && screen.contains("Describe an outcome")
    }));

    // Switch to Full-auto so process execution runs without pausing for approval.
    pty.write(SHIFT_TAB);
    assert!(pty.wait_for_screen_text("Auto-edit", Duration::from_secs(5)));
    pty.write(SHIFT_TAB);
    assert!(pty.wait_for_screen_text("Full-auto", Duration::from_secs(5)));

    // 1. Submit prompt while Round 1 is gated: verify live `Waiting for response…`, Running WhisperBar
    //    hints (`Enter queue · ^C interrupt`), and active 180ms traveling-wave redraw ticks.
    pty.write(b"Inspect workspace and read fifo\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("••• Waiting for response…")
                && screen.contains("Enter queue · ^C interrupt")
        }),
        "initial waiting phase did not render live status:\n{}",
        pty.screen().frame_dump()
    );
    let before_wave_ticks = pty.output().len();
    assert!(
        pty.wait_for_growth(before_wave_ticks, Duration::from_secs(3)),
        "active waiting phase did not emit animation redraw frames"
    );

    // 2. Release Round 1 (single `list_directory` completes) while Round 2 remains gated:
    //    verify single unclustered StepRow renders clean `List .` (zero `List List .`) AND
    //    `••• Waiting for response…` stays alive between rounds!
    gate_round_1.release();
    assert!(provider.wait_for_calls(2, Duration::from_secs(5)));
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("List .")
                && !screen.contains("List List")
                && screen.contains("••• Waiting for response…")
        }),
        "between-round waiting phase or deduplicated `List .` label missing:\n{}",
        pty.screen().frame_dump()
    );

    // 3. Release Round 2 (`read_file` + `git_diff` complete and fold with `list_directory` into `· 3 steps`,
    //    while `/bin/cat tool.fifo` blocks deterministically on FIFO):
    //    verify `· 3 steps`, breathing `>_` terminal prompt, `••• Running command…`, and live ticks.
    gate_round_2.release();
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("· 3 steps")
                && screen.contains(">_ Bash")
                && screen.contains("tool.fifo")
                && screen.contains("••• Running command…")
        }),
        "running tool phase did not render `· 3 steps`, `>_` prompt, and `Running command…`:\n{}",
        pty.screen().frame_dump()
    );
    let before_tool_ticks = pty.output().len();
    assert!(
        pty.wait_for_growth(before_tool_ticks, Duration::from_secs(3)),
        "running tool phase did not emit breathing `>_` animation redraw frames"
    );

    // Unblock `/bin/cat tool.fifo` deterministically by writing EOF to the FIFO, then observe
    // live `••• Generating response…` during chunked SSE streaming before Turn 1 converges.
    std::fs::write(&fifo_path, b"ready\n").expect("unblock tool.fifo");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("••• Generating response…")
        }),
        "chunked SSE stream did not surface `Generating response…`:\n{}",
        pty.screen().frame_dump()
    );
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("Live execution motion converged.")
                && screen.contains("Ready for follow-up")
                && screen.contains("· 4 steps · ^O details")
        }),
        "turn did not converge to Ready for follow-up with 4 folded steps:\n{}",
        pty.screen().frame_dump()
    );

    // 4. Interleaved single-step tool calls (manifest, write, edit, search, git_diff) render
    //    deduplicated unclustered StepRows without `Write Write`, `Edit Edit`, or `Search Search`.
    pty.write(b"Verify unclustered tool labels\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("Single-step tool labels verified.")
                && screen.contains("Ready for follow-up")
                && screen.contains("Git diff working tree")
                && !screen.contains("Write Write")
                && !screen.contains("Edit Edit")
                && !screen.contains("Search Search")
        }),
        "single-step tool rows did not render clean deduplicated labels:\n{}",
        pty.screen().frame_dump()
    );

    // 5. Negative / interrupt journey: start a gated turn, interrupt via Ctrl+C,
    //    and verify cancellation settles cleanly without hanging the TUI loop.
    pty.write(b"Third turn to interrupt\r");
    assert!(provider.wait_for_calls(10, Duration::from_secs(5)));
    assert!(pty.wait_for_screen_text("••• Waiting for response…", Duration::from_secs(5)));
    pty.write(CTRL_C);
    gate_cancel.release();
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            !screen.contains("••• Waiting for response…")
                && (screen.contains("Cancelled") || screen.contains("Interrupted"))
        }),
        "Ctrl+C interrupt did not settle out of live waiting state:\n{}",
        pty.screen().frame_dump()
    );

    pty.write(CTRL_Q);
    let report = pty.finish_report(Duration::from_secs(5));
    assert!(report.status.success());
    assert!(report.modes.restored, "{:?}", report.modes);
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn vt100_safety_tray_keyboard_ime_arrows_and_mouse_clicks() {
    const RIGHT_ARROW: &[u8] = b"\x1b[C";
    const LEFT_ARROW: &[u8] = b"\x1b[D";
    const CTRL_Q: &[u8] = b"\x1b[113;5u";

    let scenario = Scenario::new();
    scenario.init_git();
    std::fs::write(scenario.root().join("README.md"), "# SafetyTray E2E\n")
        .expect("write README.md");

    let deny_click_args = serde_json::json!({
        "path": "denied_click.txt",
        "content": "blocked\n",
        "create_intent": true
    });
    let shell_click_args = serde_json::json!({
        "shell": "echo approved-by-mouse"
    });
    let arrow_enter_args = serde_json::json!({
        "path": "arrow_approved.txt",
        "content": "arrow ok\n",
        "create_intent": true
    });
    let ime_paste_args = serde_json::json!({
        "path": "ime_denied.txt",
        "content": "ime blocked\n",
        "create_intent": true
    });
    let auto_click_args = serde_json::json!({
        "path": "auto_approved.txt",
        "content": "auto ok\n",
        "create_intent": true
    });
    let auto_followup_args = serde_json::json!({
        "path": "auto_followup.txt",
        "content": "no second prompt\n",
        "create_intent": true
    });

    let provider = ScriptedProvider::start([
        // Turn 1: mouse click `[n] Deny`
        ProviderReply::tool_call("w-deny", "write_file", &deny_click_args),
        // Turn 2: mouse click `[y] Allow once` on high-risk shell command (`Run process · .`)
        ProviderReply::tool_call("p-allow", "process", &shell_click_args),
        ProviderReply::completion("Mouse shell approval completed."),
        // Turn 3: untouched Enter is inert; `Right` arrow selection + Enter confirms `[y] Allow once`
        ProviderReply::tool_call("w-arrow", "write_file", &arrow_enter_args),
        ProviderReply::completion("Arrow selection approval completed."),
        // Turn 4: Chinese IME fullwidth / bracketed-paste `"ｎ"` denies cleanly
        ProviderReply::tool_call("w-ime", "write_file", &ime_paste_args),
        // Turn 5: mouse click `[a] Auto-edit` upgrades session mode and auto-allows follow-up write
        ProviderReply::tool_call("w-auto-1", "write_file", &auto_click_args),
        ProviderReply::tool_call("w-auto-2", "write_file", &auto_followup_args),
        ProviderReply::completion("Mouse Auto-edit upgrade completed."),
    ]);
    scenario.write_config_with_provider_fields(
        provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        ".latte/latte-code.db",
        ",streaming:false",
    );

    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "safety-tray-e2e-secret");
    let mut pty = PtySession::spawn_with_size(command, 36, 130);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(0).contains("Changes") && screen.contains("Describe an outcome")
    }));

    // 1. Mouse click on `[n] Deny` (previously shifted off by +4 columns!) + negative untouched Enter check.
    pty.write(b"Try write denied_click\r");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Permission required") && screen.contains("[n] Deny")
    }));
    // Negative check: untouched Enter MUST NOT implicitly approve!
    pty.write(b"\r");
    assert!(!scenario.root().join("denied_click.txt").exists());
    let (deny_row, deny_col) = pty.screen().find("[n] Deny").expect("[n] Deny button");
    pty.click(deny_col + 1, deny_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Permission denied") && !screen.contains("Permission required")
        }),
        "clicking `[n] Deny` did not deny the permission request:\n{}",
        pty.screen().frame_dump()
    );
    assert!(!scenario.root().join("denied_click.txt").exists());

    // 2. Mouse click on `[y] Allow once` (clicking the bottom border row `allow_row + 1` right under `[y]`)
    //    for a shell command omitting `cwd` (`Run process · .`, zero `Not exposed by runtime`).
    pty.write(b"Run shell echo\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Permission required")
                && screen.contains("Run process · .")
                && !screen.contains("Not exposed by runtime")
                && screen.contains("[y] Allow once")
        }),
        "shell permission tray did not render `Run process · .`:\n{}",
        pty.screen().frame_dump()
    );
    let (allow_row, allow_col) = pty
        .screen()
        .find("[y] Allow once")
        .expect("[y] Allow once button");
    pty.click(allow_col + 2, allow_row + 1);
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("Mouse shell approval completed.")
                && screen.contains("Ready for follow-up")
        }),
        "clicking `[y] Allow once` did not approve and complete the shell turn:\n{}",
        pty.screen().frame_dump()
    );

    // 3. Keyboard `Right` / `Left` arrow focus navigation + `Enter` confirmation on `write_file`
    //    (verifying unfocused `[y] Allow once` has no fake selection pill, while focused `[y] Allow once`
    //    renders a full inverted pill), then selecting another option and pressing `y` directly on verification.
    pty.write(b"Write arrow_approved\r");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Permission required") && screen.contains("[y] Allow once")
    }));
    let (_, _, rest_styles) = pty
        .screen()
        .find_styled("[y] Allow once")
        .expect("unfocused [y] Allow once styles");
    assert!(
        rest_styles.iter().all(|s| !s.inverse),
        "unfocused `[y] Allow once` must not masquerade as pre-selected"
    );
    pty.write(RIGHT_ARROW);
    pty.write(RIGHT_ARROW);
    pty.write(LEFT_ARROW);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Enter/Space confirm")
                && screen
                    .find_styled("[y] Allow once")
                    .is_some_and(|(_, _, styles)| styles.iter().all(|s| s.inverse))
        }),
        "arrow navigation did not focus `[y] Allow once` with full pill highlight and arm Enter/Space:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("Arrow selection approval completed.")
                && screen.contains("Permission required")
                && screen.contains("/usr/bin/true")
        }),
        "Enter on arrow-focused `[y] Allow once` did not reach verification gate:\n{}",
        pty.screen().frame_dump()
    );
    // Navigate selection with arrows first, then press character key `y` directly.
    pty.write(RIGHT_ARROW);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Enter/Space confirm")
    }));
    pty.write(b"y");
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("Ready for follow-up") && !screen.contains("Permission required")
        }),
        "character key `y` after arrow navigation did not approve verification command:\n{}",
        pty.screen().frame_dump()
    );
    assert!(scenario.root().join("arrow_approved.txt").exists());

    // 4. Bracketed clipboard paste (`"aa"`, `"ｙ\n"`, `"ｎｎ"`) MUST NOT approve, deny, or escalate
    //    `PermissionMode` during `WaitingPermission`; direct fullwidth key input (`"ｎ"`) denies cleanly!
    pty.write(b"Write ime_denied\r");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Permission required") && screen.contains("ime_denied.txt")
    }));
    pty.paste_bracketed("aa");
    pty.paste_bracketed("ｙ\n");
    pty.paste_bracketed("ｎｎ");
    std::thread::sleep(Duration::from_millis(120));
    let still_waiting = pty.screen().frame_dump();
    assert!(
        still_waiting.contains("Permission required")
            && still_waiting.contains("[a] Auto-edit")
            && !still_waiting.contains("Full-auto")
            && !scenario.root().join("ime_denied.txt").exists(),
        "bracketed paste must never approve or change PermissionMode:\n{still_waiting}"
    );
    pty.write("ｎ".as_bytes());
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            !screen.contains("Permission required") && screen.contains("Permission denied")
        }),
        "direct fullwidth key `ｎ` did not deny permission:\n{}",
        pty.screen().frame_dump()
    );
    assert!(!scenario.root().join("ime_denied.txt").exists());

    // 5. Mouse click on `[a] Auto-edit` upgrades session mode and auto-executes the second write,
    //    then mouse click on `[a] Full-auto` approves verification and upgrades to `Full-auto`!
    pty.write(b"Write auto_approved\r");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Permission required") && screen.contains("[a] Auto-edit")
    }));
    let (auto_row, auto_col) = pty
        .screen()
        .find("[a] Auto-edit")
        .expect("[a] Auto-edit button");
    pty.click(auto_col + 1, auto_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("Mouse Auto-edit upgrade completed.")
                && screen.contains("Permission required")
                && screen.contains("[a] Full-auto")
        }),
        "clicking `[a] Auto-edit` did not auto-run second write and reach verification:\n{}",
        pty.screen().frame_dump()
    );
    let (full_row, full_col) = pty
        .screen()
        .find("[a] Full-auto")
        .expect("[a] Full-auto button");
    pty.click(full_col + 1, full_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("Full-auto")
                && screen.contains("Enter send")
                && screen.contains("verification · exit 0")
                && !screen.contains("Permission required")
        }),
        "clicking `[a] Full-auto` did not upgrade mode and complete verification:\n{}",
        pty.screen().frame_dump()
    );
    assert!(scenario.root().join("auto_approved.txt").exists());
    assert!(scenario.root().join("auto_followup.txt").exists());

    pty.write(CTRL_Q);
    let report = pty.finish_report(Duration::from_secs(5));
    assert!(report.status.success());
    assert!(report.modes.restored, "{:?}", report.modes);
    provider.assert_consumed();
}

#[test]
#[allow(clippy::too_many_lines)]
fn vt100_restricted_dir_shell_approval_and_interrupted_session_follow_up() {
    use std::os::unix::fs::PermissionsExt;
    const CTRL_C: &[u8] = b"\x1b[99;5u";

    struct RestorePermGuard(std::path::PathBuf);
    impl Drop for RestorePermGuard {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    let scenario = Scenario::new();
    std::fs::write(scenario.root().join("note.txt"), "hello world\n").unwrap();
    let fifo_path = scenario.root().join("live.fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .unwrap()
            .success()
    );
    std::fs::File::create(scenario.root().join("oversized.bin"))
        .unwrap()
        .set_len(17 * 1024 * 1024)
        .unwrap();
    let restricted = scenario.root().join("restricted_tcc");
    std::fs::create_dir_all(&restricted).unwrap();
    std::fs::write(restricted.join("mail.db"), "locked\n").unwrap();
    std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o000)).unwrap();
    let _perm_guard = RestorePermGuard(restricted.clone());

    let gate_interrupt = ReplyGate::new();
    let fifo_read_args = serde_json::json!({ "path": "live.fifo" });
    let oversized_read_args = serde_json::json!({ "path": "oversized.bin" });
    let shell_args = serde_json::json!({
        "shell": "printf shell-ok"
    });
    let read_args = serde_json::json!({ "path": "note.txt" });
    let write_args = serde_json::json!({
        "path": "never_written.txt",
        "content": "cancelled\n",
        "create_intent": true
    });
    let provider = ScriptedProvider::start([
        // Turn 1: `read_file` on Unix FIFO + >16MiB sparse file (must fail fast without blocking/OOM!)
        //         + shell process in a workspace containing a `chmod 000` TCC-like directory
        ProviderReply::tool_calls([
            ("r-fifo", "read_file", &fifo_read_args),
            ("r-over", "read_file", &oversized_read_args),
            ("p-tcc", "process", &shell_args),
        ]),
        ProviderReply::completion("Shell completed in restricted workspace."),
        // Turn 2: multi-call round (1 auto-allowed read + 1 Ask write) that user cancels via Ctrl+C
        ProviderReply::tool_calls([
            ("r-ok", "read_file", &read_args),
            ("w-park", "write_file", &write_args),
        ]),
        // Turn 3: follow-up prompt submitted directly on the Cancelled session!
        ProviderReply::completion("Resumed cleanly after interruption."),
        // Turn 4: in-flight provider wait interrupted into `SessionLifecycle::Interrupted`
        ProviderReply::completion("unused after cancel").gated(&gate_interrupt),
        // Turn 5: follow-up prompt submitted directly on the `SessionLifecycle::Interrupted` session!
        ProviderReply::completion("Turn 5 after provider interrupt."),
    ]);
    std::fs::create_dir_all(scenario.home().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}},streaming:false}}}}}}"#,
            provider.endpoint()
        ),
    )
    .unwrap();

    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "interrupted-followup-secret");
    let mut pty = PtySession::spawn_with_size(command, 36, 130);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_screen_text("Describe an outcome", Duration::from_secs(5)));

    // 1. Approve shell `process` with `[y] Allow once` despite `chmod 000` directory in workspace.
    pty.write(b"Run shell in restricted workspace\r");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Permission required") && screen.contains("printf shell-ok")
    }));
    pty.write(b"y");
    let turn1_ok = pty.wait_for_screen(Duration::from_secs(10), |screen| {
        screen.contains("Shell completed in restricted workspace.")
            && screen.contains("Ready for follow-up")
    });
    let turn1_dump = pty.screen().frame_dump();

    // 2. Start Turn 2, park on `write_file` permission after `read_file` succeeded, then Ctrl+C into `Interrupted`.
    pty.write(b"Start multi-tool turn then interrupt\r");
    let parked_ok = pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Permission required") && screen.contains("never_written.txt")
    });
    pty.write(CTRL_C);
    let interrupted_ok = pty.wait_for_screen(Duration::from_secs(5), |screen| {
        !screen.contains("Permission required")
            && (screen.contains("Cancelled") || screen.contains("Interrupted"))
    });

    // 3. Send CJK follow-up message `"现在你在做什么"` directly on the `Cancelled` session!
    pty.paste_bracketed("现在你在做什么");
    pty.write(b"\r");
    let turn3_ok = pty.wait_for_screen(Duration::from_secs(10), |screen| {
        screen.contains("Resumed cleanly after interruption.")
            && screen.contains("Ready for follow-up")
    });

    // 4. Interrupt an in-flight `Running` provider call into `SessionLifecycle::Interrupted`,
    //    then send `"继续处理"` directly on the `Interrupted` session!
    pty.write(b"Wait on provider then cancel\r");
    assert!(provider.wait_for_calls(5, Duration::from_secs(5)));
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Enter queue")
    }));
    pty.write(CTRL_C);
    let provider_interrupted_ok = pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Interrupted") && !screen.contains("Enter queue")
    });
    gate_interrupt.release();
    pty.paste_bracketed("继续处理");
    pty.write(b"\r");
    let turn5_ok = pty.wait_for_screen(Duration::from_secs(10), |screen| {
        screen.contains("Turn 5 after provider interrupt.")
            && screen.contains("Ready for follow-up")
    });
    let final_dump = pty.screen().frame_dump();

    // Always restore directory permissions before assertions/drop so tempdir cleanup succeeds.
    let _ = std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o700));

    assert!(
        turn1_ok && !turn1_dump.contains("lease authority lost"),
        "shell approval in workspace with chmod 000 directory failed:\n{turn1_dump}"
    );
    assert!(parked_ok, "turn 2 did not reach WaitingPermission");
    assert!(
        interrupted_ok,
        "Ctrl+C did not cancel parked permission turn:\n{final_dump}"
    );
    assert!(
        turn3_ok,
        "follow-up submission on Cancelled session did not complete:\n{final_dump}"
    );
    assert!(
        provider_interrupted_ok,
        "/cancel did not settle Running turn into Interrupted:\n{final_dump}"
    );
    assert!(
        turn5_ok,
        "follow-up submission on Interrupted session did not complete:\n{final_dump}"
    );
    assert!(!scenario.root().join("never_written.txt").exists());

    let requests = provider.requests();
    assert_eq!(requests.len(), 6);
    let fourth_body = serde_json::to_string(&requests[3].body).unwrap();
    assert!(
        fourth_body.contains("现在你在做什么") && fourth_body.contains("turn interrupted"),
        "4th provider request missing CJK follow-up or synthetic interrupted tool result: {fourth_body}"
    );
    let sixth_body = serde_json::to_string(&requests[5].body).unwrap();
    assert!(
        sixth_body.contains("继续处理"),
        "6th provider request missing post-Interrupted follow-up: {sixth_body}"
    );
    let second_body = serde_json::to_string(&requests[1].body).unwrap();
    assert!(
        second_body.contains("not a regular file") && second_body.contains("exceeds 16 MiB"),
        "FIFO and oversized read_file must return bounded tool errors without blocking: {second_body}"
    );

    // 5. Click `^P commands` on WhisperBar, filter via bracketed-paste `"quit"`, and press Enter to exit cleanly.
    let (cmd_row, cmd_col) = pty
        .screen()
        .find("^P commands")
        .expect("^P commands token on WhisperBar");
    pty.click(cmd_col + 2, cmd_row);
    assert!(pty.wait_for_screen_text("Commands", Duration::from_secs(5)));
    pty.paste_bracketed("quit");
    assert!(pty.wait_for_screen_text("/quit", Duration::from_secs(5)));
    pty.write(b"\r");
    let report = pty.finish_report(Duration::from_secs(5));
    assert!(report.status.success());
    assert!(report.modes.restored, "{:?}", report.modes);
    provider.assert_consumed();
}

#[test]
#[allow(clippy::too_many_lines)]
fn vt100_thinking_blocks_and_bidirectional_tool_click_toggle() {
    use std::fmt::Write as _;
    const CTRL_O: &[u8] = b"\x1b[111;5u";
    const CTRL_Q: &[u8] = b"\x1b[113;5u";
    let scenario = Scenario::new();
    std::fs::write(
        scenario.root().join("disk_report.txt"),
        "Filesystem      Size   Used  Avail Capacity\n/dev/disk3s3s1 460Gi   17Gi  129Gi    12%\n",
    )
    .unwrap();

    // Turn 1 Round 1 (OpenAI SSE): stream 18 newline-separated `reasoning_content` frames
    // (>8 lines live tail window and >16 lines durable expanded preview), plus 1 `read_file` tool call.
    let mut round1_sse = String::new();
    for idx in 1..=18 {
        let piece = if idx == 1 {
            "检查磁盘空间配置，先读取 disk_report.txt。\\n".to_owned()
        } else if idx == 2 {
            "\\u001b[31m分析步骤 2\\u001b[0m \\u001b]0;ttl\\u0007\\u001b]8;;u\\u001b\\\\核对卷容量\\u001b]8;;\\u001b\\\\\\tok\\u001bM\\n".to_owned()
        } else {
            format!("分析步骤 {idx}：核对卷容量\\n")
        };
        let _ = write!(
            round1_sse,
            "data: {{\"choices\":[{{\"delta\":{{\"reasoning_content\":\"{piece}\"}}}}]}}\n\n"
        );
    }
    round1_sse.push_str(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_disk_1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"disk_report.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n",
    );

    // Turn 1 Round 2 (OpenAI non-streaming wire fallback with `message.reasoning` string!).
    let round2_non_stream_like_sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning\":\"汇总主分区容量与剩余空间。\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"主分区总容量 460Gi，剩余 129Gi（已用 12%）。\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );

    // Turn 2 (Anthropic SSE): Round 1 emits `redacted_thinking` + `tool_use` (`Read`);
    // Round 2 emits initial `thinking` + `thinking_delta` + `text_delta`.
    let anth_round1_sse = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"enc_reasoning_blob\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_disk_2\",\"name\":\"Read\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"file_path\\\":\\\"disk_report.txt\\\"}\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":12}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let anth_round2_sse = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":1}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"Anthropic init step. \",\"signature\":\"sig_ok\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Anthropic delta step.\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Anthropic disk check done.\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":18}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    // Turn 3 (OpenAI non-streaming `message.reasoning` fallback):
    let non_stream_provider = ScriptedProvider::start([ProviderReply::json(
        200,
        &serde_json::json!({
            "choices": [{
                "message": {
                    "content": "Non-stream fallback answer.",
                    "reasoning": "Non-stream reasoning fallback note.",
                    "tool_calls": []
                },
                "finish_reason": "stop"
            }]
        }),
    )]);

    let provider = ScriptedProvider::start([
        ProviderReply::raw(200, "text/event-stream", round1_sse)
            .chunked(84, Duration::from_millis(45)),
        ProviderReply::raw(200, "text/event-stream", round2_non_stream_like_sse),
        ProviderReply::raw(200, "text/event-stream", anth_round1_sse),
        ProviderReply::raw(200, "text/event-stream", anth_round2_sse),
    ]);
    std::fs::create_dir_all(scenario.home().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}},streaming:true}},anth:{{type:"anthropic-messages",models:["claude-mock"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}},streaming:true}},plain:{{type:"openai-chat",models:["plain-mock"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}},streaming:false}}}}}}"#,
            provider.endpoint(),
            provider.endpoint(),
            non_stream_provider.endpoint()
        ),
    )
    .unwrap();

    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "thinking-and-collapse-secret");
    let mut pty = PtySession::spawn_with_size(command, 38, 130);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_screen_text("Describe an outcome", Duration::from_secs(5)));

    pty.paste_bracketed("你看看当前的电脑磁盘使用量");
    pty.write(b"\r");

    // 1. Live streaming thinking block (`Thinking…` + >8-line `earlier lines` tail window) renders while SSE is in flight!
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Thinking…") && screen.contains("earlier lines)")
        }),
        "live streaming Thinking… >8-line window did not render during SSE:\n{}",
        pty.screen().frame_dump()
    );

    // 2. Turn 1 completes: durable `▸ Thought` rows, single collapsed tool row, and final reply render.
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("▸ Thought · 检查磁盘空间配置")
                && screen.contains("▸ Thought · 汇总主分区容量与剩余空间")
                && screen.contains("Read disk_report.txt")
                && screen.contains("^O details")
                && screen.contains("主分区总容量 460Gi")
        }),
        "completed turn missing durable Thought blocks or collapsed single tool row:\n{}",
        pty.screen().frame_dump()
    );

    // 3. Click 1 on the single tool row -> expands (`Target: disk_report.txt` + `^O hide`).
    let (tool_row, tool_col) = pty
        .screen()
        .find("Read disk_report.txt")
        .expect("collapsed Read disk_report.txt row");
    pty.click(tool_col + 2, tool_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Target: disk_report.txt")
                && screen.contains("/dev/disk3s3s1")
                && screen.contains("^O hide")
        }),
        "clicking single tool row did not expand details:\n{}",
        pty.screen().frame_dump()
    );

    // 4. Click 2 on the expanded tool header row -> collapses RIGHT BACK!
    let (exp_tool_row, exp_tool_col) = pty
        .screen()
        .find("read_file")
        .expect("expanded read_file header row");
    pty.click(exp_tool_col + 2, exp_tool_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Read disk_report.txt")
                && screen.contains("^O details")
                && !screen.contains("Target: disk_report.txt")
        }),
        "second click on expanded tool header did not collapse it back:\n{}",
        pty.screen().frame_dump()
    );

    // 5. Click 1 on `▸ Thought · 检查磁盘空间配置` -> expands >16-line reasoning (`… (2 more lines)`);
    //    Click 2 on `▾ Thought` -> collapses back!
    let (thought_row, thought_col) = pty
        .screen()
        .find("▸ Thought · 检查磁盘空间配置")
        .expect("collapsed Round 1 Thought row");
    pty.click(thought_col + 2, thought_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("▾ Thought")
                && screen.contains("分析步骤 16")
                && screen.contains("… (2 more lines)")
        }),
        "clicking collapsed Thought row did not expand >16-line reasoning:\n{}",
        pty.screen().frame_dump()
    );
    let (open_thought_row, open_thought_col) = pty
        .screen()
        .find("▾ Thought")
        .expect("expanded Thought header row");
    pty.click(open_thought_col + 2, open_thought_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("▸ Thought · 检查磁盘空间配置") && !screen.contains("… (2 more lines)")
        }),
        "clicking expanded Thought header did not collapse reasoning back:\n{}",
        pty.screen().frame_dump()
    );

    // 6. Press Ctrl+O to globally expand tools + thoughts (`tools_expanded = true`),
    //    then click the expanded tool header row to collapse `ToolsGlobal` via mouse!
    pty.write(CTRL_O);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Target: disk_report.txt") && screen.contains("^O hide")
        }),
        "Ctrl+O did not globally expand tools and thoughts:\n{}",
        pty.screen().frame_dump()
    );
    let (glob_tool_row, glob_tool_col) = pty
        .screen()
        .find("read_file")
        .expect("globally expanded read_file header row");
    pty.click(glob_tool_col + 2, glob_tool_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Read disk_report.txt") && !screen.contains("Target: disk_report.txt")
        }),
        "clicking globally expanded tool header did not collapse tools:\n{}",
        pty.screen().frame_dump()
    );

    // 7. Switch to Anthropic streaming provider (`/model` picker -> `claude-mock`) and verify
    //    `redacted_thinking` (`[Redacted reasoning]`) + Anthropic `thinking`/`thinking_delta` blocks!
    pty.write(b"/model\r");
    assert!(pty.wait_for_screen_text("claude-mock", Duration::from_secs(5)));
    pty.paste_bracketed("claude-mock");
    pty.write(b"\r");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(37).contains("claude-mock")
    }));
    pty.write(b"Run Anthropic thinking check\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("▸ Thought · [Redacted reasoning]")
                && screen.contains("▸ Thought · Anthropic init step. Anthropic delta step.")
                && screen.contains("Anthropic disk check done.")
        }),
        "Anthropic redacted_thinking and thinking_delta blocks did not render:\n{}",
        pty.screen().frame_dump()
    );

    // 8. Switch to non-streaming OpenAI provider (`/model` picker -> `plain-mock`) and verify `message.reasoning` fallback!
    pty.write(b"/model\r");
    assert!(pty.wait_for_screen_text("plain-mock", Duration::from_secs(5)));
    pty.paste_bracketed("plain-mock");
    pty.write(b"\r");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.row(37).contains("plain-mock")
    }));
    pty.write(b"Run non-stream reasoning fallback\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("▸ Thought · Non-stream reasoning fallback note.")
                && screen.contains("Non-stream fallback answer.")
        }),
        "Non-stream message.reasoning fallback did not render:\n{}",
        pty.screen().frame_dump()
    );

    pty.write(CTRL_Q);
    let report = pty.finish_report(Duration::from_secs(5));
    assert!(report.status.success());
    assert!(report.modes.restored, "{:?}", report.modes);
    provider.assert_consumed();
    non_stream_provider.assert_consumed();
}

#[test]
#[allow(clippy::too_many_lines)]
fn vt100_long_approved_shell_and_aborted_http_client_never_lose_lease_authority() {
    const CTRL_Q: &[u8] = b"\x1b[113;5u";
    let scenario = Scenario::new();
    std::fs::write(scenario.root().join("big.txt"), "42M\tLibrary\n").unwrap();

    // 1. Live PTY journey with a short 900ms lease TTL (`LATTE_SERVER_LEASE_TTL_MS=900`):
    //    Approve a shell command that runs for 1.6s (> lease TTL, requiring multiple heartbeats)
    //    followed by a delayed LLM reply, then submit a follow-up prompt `"发生了什么错误？"`.
    let shell_args = serde_json::json!({
        "shell": "sleep 1.6 && cat big.txt"
    });
    let provider = ScriptedProvider::start([
        ProviderReply::tool_call("du-1", "process", &shell_args),
        ProviderReply::completion("占用 Top1 为 Library (42M)。")
            .delayed(Duration::from_millis(500)),
        ProviderReply::completion("没有任何租约丢失错误，会话完全正常。"),
    ]);
    std::fs::create_dir_all(scenario.home().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}},streaming:false}}}}}}"#,
            provider.endpoint()
        ),
    )
    .unwrap();

    let mut command = scenario.command(&["tui"]);
    command
        .env("TEST_OPENAI_KEY", "long-approved-shell-secret")
        .env("LATTE_SERVER_LEASE_TTL_MS", "900");
    let mut pty = PtySession::spawn_with_size(command, 36, 130);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_screen_text("Describe an outcome", Duration::from_secs(5)));

    pty.paste_bracketed("你来分析下占用top10");
    pty.write(b"\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("Permission required") && screen.contains("sleep 1.6")
        }),
        "did not reach WaitingPermission for shell command:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"y");
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("占用 Top1 为 Library (42M)。")
                && screen.contains("Ready for follow-up")
        }),
        "approved long-running shell lost lease or failed to complete:\n{}",
        pty.screen().frame_dump()
    );
    let after_du = pty.screen().frame_dump();
    assert!(
        !after_du.contains("lease authority lost") && !after_du.contains("reconciliation required"),
        "unexpected lease loss after approved shell:\n{after_du}"
    );

    pty.paste_bracketed("发生了什么错误？");
    pty.write(b"\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("没有任何租约丢失错误") && screen.contains("Ready for follow-up")
        }),
        "follow-up prompt failed after long approved shell:\n{}",
        pty.screen().frame_dump()
    );

    pty.write(CTRL_Q);
    let report = pty.finish_report(Duration::from_secs(5));
    assert!(report.status.success());
    assert!(report.modes.restored, "{:?}", report.modes);
    provider.assert_consumed();

    // 2. Direct HTTP client-disconnect regression against `latte-code serve` (`LEASE_TTL = 900ms`):
    //    Send `POST /v1/sessions/{id}/permissions/{req_id}` (`allow: true`) over a raw TCP socket
    //    and immediately close the socket after `100ms` (simulating a client HTTP timeout mid-`du -sh`!).
    //    The detached server task MUST keep renewing the lease, finish the 1.4s shell command + LLM
    //    turn, and land cleanly in `ready` without `lease authority lost` or `reconciliation_required`!
    let slow_shell = serde_json::json!({
        "shell": "sleep 1.4 && printf disconnect-survived"
    });
    let srv_provider = ScriptedProvider::start([
        ProviderReply::tool_call("du-disc", "process", &slow_shell),
        ProviderReply::completion("Detached turn survived client HTTP timeout."),
    ]);
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}},streaming:false}}}}}}"#,
            srv_provider.endpoint()
        ),
    )
    .unwrap();
    let server = super::recovery::ServerChild::start_with_env(
        &scenario,
        &[("LATTE_SERVER_LEASE_TTL_MS", "900")],
    );
    let (_, ws_body) = server.request(
        "POST",
        "/v1/workspaces",
        Some(&serde_json::json!({ "path": scenario.root() })),
        &[],
    );
    let ws_id = ws_body["workspace_id"].as_str().unwrap();
    let (_, bind_body) = server.request(
        "GET",
        &format!("/v1/workspaces/{ws_id}/bindings"),
        None,
        &[],
    );
    let binding = bind_body["bindings"][0]["binding"].clone();
    let sid = "01900000-0000-7000-8000-000000009991";
    let cid = "01900000-0000-7000-8000-000000009992";
    let (create_st, _) = server.request(
        "POST",
        &format!("/v1/workspaces/{ws_id}/sessions"),
        Some(&serde_json::json!({
            "session_id": sid,
            "command_id": cid,
            "prompt": "run du with disconnect",
            "binding": binding
        })),
        &[("idempotency-key", cid)],
    );
    assert_eq!(create_st, 202);

    let mut parked = None;
    for _ in 0..200 {
        let (st, b) = server.request("GET", &format!("/v1/sessions/{sid}"), None, &[]);
        if st == 200 && b["snapshot"]["lifecycle"].as_str() == Some("waiting_permission") {
            let s_rev = b["snapshot"]["revision"].as_u64().unwrap();
            let req_id = b["snapshot"]["pending"]["request_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let t_rev = b["snapshot"]["pending"]["expected_turn_revision"]
                .as_u64()
                .unwrap();
            parked = Some((s_rev, req_id, t_rev));
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let (s_rev, req_id, t_rev) = parked.expect("server session did not reach waiting_permission");

    // Open a raw TCP socket, send the HTTP POST approving `sleep 1.4`, wait 100ms, and drop the socket!
    {
        use std::io::Write as _;
        let host_port = server.url();
        let host_port = host_port.trim_start_matches("http://");
        let mut sock = std::net::TcpStream::connect(host_port).unwrap();
        let payload = serde_json::json!({
            "allow": true,
            "expected_session_revision": s_rev,
            "expected_turn_revision": t_rev
        })
        .to_string();
        let raw_req = format!(
            "POST /v1/sessions/{sid}/permissions/{req_id} HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            server.token(),
            payload.len()
        );
        sock.write_all(raw_req.as_bytes()).unwrap();
        sock.flush().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let _ = sock.shutdown(std::net::Shutdown::Both);
    }

    // Poll well past the 900ms lease TTL + 1.4s command duration: the detached task MUST complete to `ready`!
    let mut final_snap = serde_json::Value::Null;
    for _ in 0..250 {
        let (st, b) = server.request("GET", &format!("/v1/sessions/{sid}"), None, &[]);
        if st == 200
            && matches!(
                b["snapshot"]["lifecycle"].as_str(),
                Some("ready" | "reconciliation_required" | "failed" | "interrupted")
            )
        {
            final_snap = b["snapshot"].clone();
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        final_snap["lifecycle"].as_str(),
        Some("ready"),
        "aborted HTTP permission client must NOT cause lease loss or reconciliation_required: {final_snap}"
    );
    let transcript_str = final_snap["transcript"].to_string();
    assert!(
        transcript_str.contains("Detached turn survived client HTTP timeout.")
            && !transcript_str.contains("lease authority lost"),
        "unexpected transcript after HTTP disconnect: {transcript_str}"
    );
    srv_provider.assert_consumed();
}

#[test]
#[allow(clippy::too_many_lines)]
fn vt100_reconciled_session_unlocks_composer_and_upward_transcript_pagination_loads_older_cards() {
    const CTRL_C: &[u8] = b"\x1b[99;5u";
    const CTRL_Q: &[u8] = b"\x1b[113;5u";
    const PAGE_UP: &[u8] = b"\x1b[5~";

    let scenario = Scenario::new();
    std::fs::write(scenario.root().join("tiny.txt"), "ok\n").unwrap();

    // Pre-seed a >515-card session via 1 CLI turn + 1 bulk SQLite transaction (~3ms instead of 875 fsyncs!)
    // so Turn 1's user prompt `"VERY-FIRST-PROMPT-ANCHOR-001"` falls outside the 500-card tail page!
    let seed_and_tui_provider = ScriptedProvider::start([
        // CLI seed session (1 request):
        ProviderReply::completion("seed-initial-reply"),
        // Live TUI session (2 requests): starts `sleep 10`, gets cancelled via 1-key Ctrl+C, then answers follow-up!
        ProviderReply::tool_call(
            "du-cancel-1",
            "process",
            &serde_json::json!({ "argv": ["/bin/sleep", "10"] }),
        ),
        ProviderReply::completion("刚才的命令已中断并确认，当前会话可以继续提问。"),
        // Follow-up on the >515-card session after paginating to the top -> exercises `preserve_loaded_older_transcript_prefixes`!
        ProviderReply::completion("PREPEND-SURVIVED-LIVE-REFRESH"),
    ]);

    std::fs::create_dir_all(scenario.home().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}},streaming:false}}}}}}"#,
            seed_and_tui_provider.endpoint()
        ),
    )
    .unwrap();

    let seeded = scenario.output(
        &["--json", "run", "--auto", "VERY-FIRST-PROMPT-ANCHOR-001"],
        |cmd| {
            cmd.env("TEST_OPENAI_KEY", "tui-long-task-secret");
        },
    );
    assert!(
        seeded.status.success(),
        "seed failed: stdout={} stderr={}",
        String::from_utf8_lossy(&seeded.stdout),
        String::from_utf8_lossy(&seeded.stderr)
    );
    {
        let engine = latte_engine::EngineBuilder::new()
            .workspace_root(scenario.root())
            .database_path(scenario.database_path())
            .build()
            .unwrap();
        let initial = crate::e2e_suite::support::list_engine_sessions(&engine)
            .unwrap()
            .remove(0);
        let seeded_sid = initial.session_id.to_string();
        let parent_tid = initial.turns[0].turn_id;
        let turn_id = parent_tid.to_string();
        drop(engine);

        let mut conn = rusqlite::Connection::open(scenario.database_path()).unwrap();
        let init_seq: i64 = conn
            .query_row(
                "SELECT last_seq FROM sessions WHERE session_id = ?1",
                [&seeded_sid],
                |row| row.get(0),
            )
            .unwrap();
        let tx = conn.transaction().unwrap();
        for offset in 1_i64..=510 {
            let seq = init_seq + offset;
            let (kind, kind_sql, text, payload) = if offset == 510 {
                (
                    latte_core::TranscriptKind::Assistant,
                    "assistant",
                    "TAIL-END-MARKER-525".to_owned(),
                    None,
                )
            } else if offset % 2 == 1 {
                let tc_id = format!("tc-pad-{}", (offset + 1) / 2);
                (
                    latte_core::TranscriptKind::ToolCall,
                    "tool_call",
                    "List directory .".to_owned(),
                    Some(serde_json::json!({ "name": "list_directory", "tool_call_id": tc_id })),
                )
            } else {
                let tc_id = format!("tc-pad-{}", offset / 2);
                (
                    latte_core::TranscriptKind::ToolResult,
                    "tool_result",
                    "tiny.txt".to_owned(),
                    Some(serde_json::json!({ "name": "list_directory", "tool_call_id": tc_id })),
                )
            };
            let entry = latte_core::TranscriptEntry {
                entry_id: latte_core::TranscriptEntryId::from_uuid(uuid::Uuid::now_v7()),
                sequence: u64::try_from(seq).unwrap(),
                turn_id: Some(parent_tid),
                kind,
                text,
                payload,
                source_key: format!("ui-tail-fixture:{offset}"),
                created_at_ms: u64::try_from(seq).unwrap(),
            };
            tx.execute(
                "INSERT INTO conversation_outbox(session_id,seq,entry_id,turn_id,kind,source_key,entry_json,created_at_ms) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                rusqlite::params![
                    &seeded_sid,
                    seq,
                    entry.entry_id.to_string(),
                    &turn_id,
                    kind_sql,
                    entry.source_key,
                    serde_json::to_string(&entry).unwrap(),
                    seq,
                ],
            )
            .unwrap();
        }
        let final_seq = init_seq + 510;
        tx.execute(
            "UPDATE sessions SET last_seq = ?1, updated_at_ms = ?2 WHERE session_id = ?3",
            rusqlite::params![final_seq, final_seq, &seeded_sid],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    // Launch live VT100 TUI!
    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "tui-long-task-secret");
    let mut pty = PtySession::spawn_with_size(command, 36, 130);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_screen_text("Describe an outcome", Duration::from_secs(5)));

    // 1. Switch to Full-auto (`Shift+Tab` x2), start `sleep 10`, cancel mid-tool (`Ctrl+C`) ->
    //    lands DIRECTLY in `Interrupted` (1 keypress, NO `Ctrl+R`/`Ctrl+A` required!) so the
    //    composer immediately accepts `"发生了什么错误？"`!
    pty.write(b"\x1b[Z\x1b[Z");
    assert!(pty.wait_for_screen_text("Full-auto", Duration::from_secs(5)));
    pty.paste_bracketed("你来分析下占用top10");
    pty.write(b"\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("sleep 10")
        }),
        "started sleep 10 never rendered in TUI:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(CTRL_C);
    assert!(
        pty.wait_for_screen(Duration::from_secs(8), |screen| {
            screen.contains("Interrupted")
                && screen.contains("Enter send")
                && !screen.contains("Reconciliation required")
        }),
        "Ctrl+C mid-tool did not directly enter continuable Interrupted state:\n{}",
        pty.screen().frame_dump()
    );

    pty.paste_bracketed("发生了什么错误？");
    pty.write(b"\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("刚才的命令已中断并确认，当前会话可以继续提问。")
                && screen.contains("Ready for follow-up")
        }),
        "follow-up turn after 1-key Ctrl+C did not complete in TUI:\n{}",
        pty.screen().frame_dump()
    );

    // 2. Open the >525-card seeded session via `/sessions` and scroll to top (`Home`) ->
    //    `LoadOlderTranscript` fetches the omitted prefix over HTTP so `"VERY-FIRST-PROMPT-ANCHOR-001"`
    //    renders live in the VT100 viewport!
    pty.write(b"/sessions\r");
    assert!(pty.wait_for_screen_text("VERY-FIRST-PROMPT-ANCHOR-001", Duration::from_secs(5)));
    pty.paste_bracketed("VERY-FIRST-PROMPT-ANCHOR-001");
    pty.write(b"\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(8), |screen| {
            screen.contains("TAIL-END-MARKER-525")
                && screen.contains("earlier transcript cards are omitted")
        }),
        "did not open >525-card session tail:\n{}",
        pty.screen().frame_dump()
    );
    let (banner_row, banner_col) = pty
        .screen()
        .find("earlier transcript cards are omitted")
        .expect("omitted history banner on screen");
    pty.click(banner_col + 2, banner_row);
    pty.write(PAGE_UP);
    assert!(
        pty.wait_for_screen(Duration::from_secs(8), |screen| {
            screen.contains("VERY-FIRST-PROMPT-ANCHOR-001")
                && !screen.contains("earlier transcript cards are omitted")
        }),
        "clicking banner / PageUp did not paginate and render omitted early transcript cards:\n{}",
        pty.screen().frame_dump()
    );

    // 3. Submit a live follow-up on the >525-card session after older pages are loaded:
    //    SSE tail snapshot refreshes must preserve the prepended early cards (`VERY-FIRST-PROMPT-ANCHOR-001`)!
    pty.paste_bracketed("验证刷新保留历史");
    pty.write(b"\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("PREPEND-SURVIVED-LIVE-REFRESH")
                && screen.contains("VERY-FIRST-PROMPT-ANCHOR-001")
                && !screen.contains("earlier transcript cards are omitted")
        }),
        "live SSE tail refresh discarded prepended older transcript cards:\n{}",
        pty.screen().frame_dump()
    );

    pty.write(CTRL_Q);
    let report = pty.finish_report(Duration::from_secs(5));
    assert!(report.status.success());
    assert!(report.modes.restored, "{:?}", report.modes);
    seed_and_tui_provider.assert_consumed();
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn vt100_overwrite_approval_diff_scroll_interrupted_compact_and_git_mode_diff() {
    use std::os::unix::fs::PermissionsExt;
    const CTRL_C: &[u8] = b"\x1b[99;5u";
    const CTRL_Q: &[u8] = b"\x1b[113;5u";
    const PAGE_DOWN: &[u8] = b"\x1b[6~";
    const ALT_RIGHT: &[u8] = b"\x1b[1;3C";

    let scenario = Scenario::new();
    // Initialize a Git repo with an executable-candidate script (`run.sh`, mode 100644) and a multi-line `notes.txt`.
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(scenario.root())
            .status()
            .unwrap()
            .success()
    );
    let run_sh = scenario.root().join("run.sh");
    std::fs::write(&run_sh, "#!/bin/sh\necho ok\n").unwrap();
    std::fs::write(scenario.root().join("bin.dat"), b"\x00\xff\x00\xfe").unwrap();
    std::fs::write(
        scenario.root().join("cold_overwrite.txt"),
        "COLD_HEADER\nCOLD_OLD_BODY\n",
    )
    .unwrap();
    std::fs::write(
        scenario.root().join("huge_trunc.txt"),
        "TRUNC_ROW_CONTENT\n".repeat(18_000),
    )
    .unwrap();
    let nested_dir = scenario
        .root()
        .join("packages/deeply/nested/module/subpath");
    std::fs::create_dir_all(&nested_dir).unwrap();
    std::fs::write(nested_dir.join("feature_widget.rs"), "pub fn item() {}\n").unwrap();
    std::fs::write(
        scenario.root().join("top_widget.rs"),
        "pub fn item() {\n\tlet label = \"wide_tabbed_rust_line_for_horizontal_pan_1234567890_abcdefghijklmnopqrstuvwxyz\";\n}\n",
    )
    .unwrap();
    let mut old_lines = vec![
        "COMMON_HEADER_01".to_owned(),
        "COMMON_HEADER_02".to_owned(),
        "COMMON_HEADER_03".to_owned(),
        "COMMON_HEADER_04".to_owned(),
    ];
    old_lines
        .extend((1..=26).map(|i| format!("OLD_LINE_{i:02}_CONTENT_FOR_SCROLL_AND_PAN_PREVIEW")));
    old_lines.extend([
        "COMMON_FOOTER_01".to_owned(),
        "COMMON_FOOTER_02".to_owned(),
        "COMMON_FOOTER_03".to_owned(),
        "COMMON_FOOTER_04".to_owned(),
    ]);
    let old_notes = format!("{}\n", old_lines.join("\n"));
    std::fs::write(scenario.root().join("notes.txt"), &old_notes).unwrap();
    std::fs::write(
        scenario.root().join("crlf_only.txt"),
        "CRLF_ROW_1\nCRLF_ROW_2\n",
    )
    .unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["add", "run.sh", "notes.txt"])
            .current_dir(scenario.root())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "init"
            ])
            .current_dir(scenario.root())
            .status()
            .unwrap()
            .success()
    );
    // Apply a pure file-mode change (`100644 -> 100755`) with zero content changes!
    std::fs::set_permissions(&run_sh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut new_lines = vec![
        "COMMON_HEADER_01".to_owned(),
        "COMMON_HEADER_02".to_owned(),
        "COMMON_HEADER_03".to_owned(),
        "COMMON_HEADER_04".to_owned(),
    ];
    new_lines
        .extend((1..=26).map(|i| format!("NEW_LINE_{i:02}_REPLACED_CONTENT_FOR_OVERWRITE_DIFF")));
    new_lines.extend([
        "COMMON_FOOTER_01".to_owned(),
        "COMMON_FOOTER_02".to_owned(),
        "COMMON_FOOTER_03".to_owned(),
        "COMMON_FOOTER_04".to_owned(),
    ]);
    let new_notes = format!("{}\n", new_lines.join("\n"));
    let post_edit_notes = new_notes.replacen("COMMON_HEADER_02", "COMMON_HEADER_02_EDITED", 1);
    let turn1_markdown = "Turn 1 overwrite completed.\tTabbed summary:\n\n| FeatureColumnHeader | VeryLongDescriptionCellThatWrapsAndEllipsizesAcrossMultipleLinesInNarrowColumn |\n| :--- | :---: |\n| **BoldItem** | `inline_code_token_with_extra_prose_that_forces_styled_span_ellipsis_clipping_past_max_lines_limit_1234567890_abcdefghijklmnopqrstuvwxyz` |\n\n```rust\n    let very_long_indented_code_card_line = \"forces_indent_preserving_word_wrap_inside_flush_code_card_1234567890_abcdefghijklmnopqrstuvwxyz_ABCDEFGHIJKLMNOPQRSTUVWXYZ\";\n\n```";
    let provider = ScriptedProvider::start([
        // Turn 0a: proposes `write_file` overwrite on binary `bin.dat` (previous lines unavailable in preview -> denied via `n`!)
        ProviderReply::tool_call(
            "w-bin",
            "write_file",
            &serde_json::json!({
                "path": "bin.dat",
                "content": "text replacement\n",
                "create_intent": false,
                "precondition": "be76b468729ff90a72d56d46ba4bac8cb9164b010dff121a7665f92ddd56e247"
            }),
        ),
        // Turn 0b: partial 1-line read + overwrite on >256 KiB `huge_trunc.txt` (truncated preview -> denied via `n`!)
        ProviderReply::tool_call(
            "r-huge-partial",
            "read_file",
            &serde_json::json!({ "path": "huge_trunc.txt", "limit": 1 }),
        ),
        ProviderReply::tool_call(
            "w-huge-trunc",
            "write_file",
            &serde_json::json!({
                "path": "huge_trunc.txt",
                "content": "TRUNC_ROW_CONTENT\nTRUNC_ROW_CONTENT\n"
            }),
        ),
        // Turn 1: tests live `FrameRendered` -> `ViewerLoadPreview` on `cold_overwrite.txt` + trailing-newline mutation,
        // then reuses `dup_ui` across `notes.txt` and `run.sh`, overwrites/edits `notes.txt`, and runs ANSI shell!
        ProviderReply::tool_call(
            "r-cold-partial",
            "read_file",
            &serde_json::json!({ "path": "cold_overwrite.txt", "limit": 1 }),
        ),
        ProviderReply::tool_call(
            "w-cold-live",
            "write_file",
            &serde_json::json!({
                "path": "cold_overwrite.txt",
                "content": "COLD_HEADER\nCOLD_NEW_BODY\n"
            }),
        ),
        ProviderReply::tool_call(
            "w-cold-newline",
            "write_file",
            &serde_json::json!({
                "path": "cold_overwrite.txt",
                "content": "COLD_HEADER\nCOLD_NEW_BODY"
            }),
        ),
        ProviderReply::tool_call(
            "r-crlf-partial",
            "read_file",
            &serde_json::json!({ "path": "crlf_only.txt", "limit": 1 }),
        ),
        ProviderReply::tool_call(
            "w-cold-crlf",
            "write_file",
            &serde_json::json!({
                "path": "crlf_only.txt",
                "content": "CRLF_ROW_1\r\nCRLF_ROW_2\r\n"
            }),
        ),
        ProviderReply::tool_call(
            "dup_ui",
            "read_file",
            &serde_json::json!({ "path": "notes.txt" }),
        ),
        ProviderReply::tool_call(
            "dup_ui",
            "read_file",
            &serde_json::json!({ "path": "run.sh" }),
        ),
        ProviderReply::tool_call(
            "w-notes",
            "write_file",
            &serde_json::json!({
                "path": "notes.txt",
                "content": new_notes
            }),
        ),
        ProviderReply::tool_call(
            "e-notes",
            "edit_file",
            &serde_json::json!({
                "path": "notes.txt",
                "before": "COMMON_HEADER_02",
                "after": "COMMON_HEADER_02_EDITED"
            }),
        ),
        ProviderReply::tool_call(
            "w-notes-identical",
            "write_file",
            &serde_json::json!({
                "path": "notes.txt",
                "content": post_edit_notes
            }),
        ),
        ProviderReply::tool_call(
            "p-ansi",
            "process",
            &serde_json::json!({
                "argv": [
                    "/bin/sh",
                    "-c",
                    "printf '\\033[31mANSI_OK\\033[0m \\033]0;ttl\\007\\033]8;;u\\033\\\\LNK\\033]8;;\\033\\\\\\tok\\033M\\n'; printf 'ERR_SNIPPET\\n' >&2; exit 2 # \x1b[31m\x1b]0;ttl\x07\x1b]8;;u\x1b\\L\x1b]8;;\x1b\\\x1bM"
                ]
            }),
        ),
        ProviderReply::completion(turn1_markdown),
        // Turn 2: sleeps 10s, interrupted via 1-key `Ctrl+C`!
        ProviderReply::tool_call(
            "s-int",
            "process",
            &serde_json::json!({ "argv": ["/bin/sleep", "10"] }),
        ),
        // `/compact` directly on the `Interrupted` session!
        ProviderReply::completion("INTERRUPTED-SESSION-COMPACT-SUMMARY"),
    ]);

    std::fs::create_dir_all(scenario.home().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}},streaming:false}}}}}}"#,
            provider.endpoint()
        ),
    )
    .unwrap();

    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "tui-review-fixes-secret");
    command.env("COLORTERM", "truecolor");
    let mut pty = PtySession::spawn_with_size(command, 36, 136);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_screen_text("Describe an outcome", Duration::from_secs(5)));

    // 1. Click `run.sh` in the right-hand `Changes` rail -> `DiffReader` MUST display `old mode 100644` & `new mode 100755`!
    assert!(
        pty.wait_for_screen_text("run.sh", Duration::from_secs(5)),
        "mode-changed run.sh not listed in Changes rail:\n{}",
        pty.screen().frame_dump()
    );
    let (sh_row, sh_col) = pty.screen().find("run.sh").expect("run.sh row");
    pty.click(sh_col + 1, sh_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("old mode 100644") && screen.contains("new mode 100755")
        }),
        "Git mode-only diff was filtered out of DiffReader:\n{}",
        pty.screen().frame_dump()
    );
    let (back_row, back_col) = pty.screen().find("‹ Changes").expect("‹ Changes");
    pty.click(back_col + 1, back_row);
    assert!(pty.wait_for_screen_text("run.sh", Duration::from_secs(5)));
    pty.write(b"i"); // return focus from RightPane to Composer

    // 1b. Turn 0: propose overwrite on binary `bin.dat` (no readable prior preview) -> shows explicit
    //     `Overwriting existing file` banner, denied cleanly via `n`!
    pty.write(b"try overwrite bin.dat\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(8), |screen| {
            screen.contains("Permission required") && screen.contains("Overwriting existing file")
        }),
        "binary overwrite banner did not render:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"n");
    assert!(pty.wait_for_screen_text("Permission denied", Duration::from_secs(5)));

    // 1c. Turn 0b: propose overwrite on >256 KiB `huge_trunc.txt` (truncated preview) -> must show
    //     `prior preview truncated` (NEVER `identical content overwrite`), denied cleanly via `n`!
    pty.write(b"try overwrite huge_trunc.txt\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(8), |screen| {
            screen.contains("Permission required")
                && screen.contains("prior preview truncated")
                && !screen.contains("identical content overwrite")
        }),
        "truncated preview falsely claimed identical content overwrite:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"n");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |screen| {
        screen.contains("Enter send") && !screen.contains("Permission required")
    }));

    // 2. Submit Turn 1:
    //    (a) `w-cold-live`: partial 1-line `read_file` forces `run_with_feedback_and_progress` to dispatch
    //        `FrameRendered` -> `ViewerLoadPreview`, rendering `-COLD_OLD_BODY` and `+COLD_NEW_BODY`!
    //    (b) `w-cold-newline`: stripping trailing `\n` reports certified byte differences without claiming an exact change type (NOT identical)!
    //    (c) `w-notes` (after reusing `dup_ui` on `run.sh`!): still recovers `notes.txt` and shows `-OLD_LINE_01`!
    pty.write(b"overwrite notes.txt\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(8), |screen| {
            screen.contains("Permission required")
                && screen.contains("-COLD_OLD_BODY")
                && screen.contains("+COLD_NEW_BODY")
        }),
        "live TUI FrameRendered did not load disk preview for cold overwrite:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"y");
    assert!(
        pty.wait_for_screen(Duration::from_secs(8), |screen| {
            screen.contains("Permission required")
                && screen.contains("Byte content differs; visible line text is unchanged")
                && !screen.contains("identical content overwrite")
        }),
        "trailing newline removal falsely claimed identical content overwrite:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"y");
    assert!(
        pty.wait_for_screen(Duration::from_secs(8), |screen| {
            screen.contains("Permission required")
                && screen.contains("crlf_only.txt")
                && screen.contains("Byte content differs; visible line text is unchanged")
                && !screen.contains("identical content overwrite")
        }),
        "LF -> CRLF overwrite falsely claimed identical content overwrite:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"y");
    assert!(
        pty.wait_for_screen(Duration::from_secs(8), |screen| {
            screen.contains("Permission required")
                && screen.contains("-OLD_LINE_01")
                && screen.contains("Alt+←/→ pan")
        }),
        "write_file overwrite approval preview did not display removed old lines after reused dup_ui call_id:\n{}",
        pty.screen().frame_dump()
    );

    // 3. Press `PageDown` and `Alt+Right` during `WaitingPermission`:
    //    scrolls down to `+NEW_LINE_` and pans without setting `permission_focus`, so `Enter` stays inert!
    pty.write(PAGE_DOWN);
    pty.write(PAGE_DOWN);
    pty.write(ALT_RIGHT);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |screen| {
            screen.contains("NEW_LINE_") || screen.contains("LINE_2")
        }),
        "PageDown/Alt+Right did not scroll/pan proposed overwrite diff:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"\r");
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        pty.screen().contains("Permission required"),
        "scrolling proposed diff must not select an approval option or allow Enter to approve:\n{}",
        pty.screen().frame_dump()
    );
    // Exercise mouse wheel scroll over right-pane proposed diff + ultra-compact `< 4`-row SafetyTray (`7x80`).
    let before_wheel_down = pty.output().len();
    pty.scroll_down(120, 10);
    assert!(pty.wait_for_growth(before_wheel_down, Duration::from_secs(5)));
    let before_wheel_up = pty.output().len();
    pty.scroll_up(120, 10);
    assert!(pty.wait_for_growth(before_wheel_up, Duration::from_secs(5)));
    let before_compact_resize = pty.output().len();
    pty.resize(7, 80);
    assert!(pty.wait_for_growth(before_compact_resize, Duration::from_secs(5)));
    assert!(pty.wait_for_screen(Duration::from_secs(5), |s| {
        s.size() == (7, 80) && s.contains("Permission required") && !s.contains("Proposed edit")
    }));
    let before_restore_resize = pty.output().len();
    pty.resize(36, 136);
    assert!(pty.wait_for_growth(before_restore_resize, Duration::from_secs(5)));
    assert!(pty.wait_for_screen(Duration::from_secs(5), |s| {
        s.size() == (36, 136) && s.contains("Proposed edit") && s.contains("Alt+←/→ pan")
    }));

    pty.write(b"\x1b[121u");
    if !pty.wait_for_screen_text("COMMON_HEADER_02_EDITED", Duration::from_millis(800))
        && pty.screen().contains("Write file · notes.txt")
    {
        pty.write(b"\x1b[121u");
    }
    // Approve `edit_file`, identical `write_file` overwrite (`No line changes`), and ANSI `/bin/printf`!
    assert!(
        pty.wait_for_screen_text("COMMON_HEADER_02_EDITED", Duration::from_secs(5)),
        "edit_file diff did not render COMMON_HEADER_02_EDITED:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"y");
    assert!(pty.wait_for_screen_text("No line changes", Duration::from_secs(5)));
    pty.write(b"y");
    assert!(pty.wait_for_screen_text("[a] Full-auto", Duration::from_secs(5)));
    pty.write(b"y");
    assert!(
        pty.wait_for_screen(Duration::from_secs(8), |screen| {
            screen.contains("Turn 1 overwrite completed.") && screen.contains("Ready for follow-up")
        }),
        "Turn 1 overwrite did not finish:\n{}",
        pty.screen().frame_dump()
    );
    assert_eq!(
        std::fs::read(scenario.root().join("crlf_only.txt")).unwrap(),
        b"CRLF_ROW_1\r\nCRLF_ROW_2\r\n"
    );

    // 3b. Exercise right-pane wheel scroll, Check `LogReader` ANSI/OSC sanitization, keyboard nav (`Ctrl+]`),
    //     Files tree expand + collapse, breadcrumb mouse hitboxes, Slash/Files float trays, and `/sessions <title>`!
    pty.scroll_down(120, 6);
    pty.scroll_up(120, 6);
    let (sh_check_row, sh_check_col) = pty.screen().find("$ /bin/sh").expect("sh check row");
    pty.click(sh_check_col + 1, sh_check_row);
    assert!(
        pty.wait_for_screen(Duration::from_secs(5), |s| {
            s.row(0).contains("‹") && s.contains("ANSI_OK")
        }),
        "clicking $ /bin/sh in Checks rail did not open LogReader:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"jk"); // scroll LogReader down/up via `j`/`k` (RightPane already focused by click)
    pty.click(132, 35); // click `Esc rail` in bottom-right WhisperBar to close LogReader back to rail
    assert!(pty.wait_for_screen(Duration::from_secs(5), |s| {
        s.row(0).contains("Changes") && s.row(0).contains("Files")
    }));

    pty.write(b"2"); // Files tab (RightPane already focused by click!)
    assert!(
        pty.wait_for_screen_text("packages", Duration::from_secs(5)),
        "Files tab did not display packages:\n{}",
        pty.screen().frame_dump()
    );
    pty.scroll_down(120, 6);
    pty.scroll_up(120, 6);
    // Navigate to `packages` directory, expand it down to `feature_widget.rs`, pan horizontally, then collapse!
    for _ in 0..5 {
        pty.write(b"k");
    }
    for _ in 0..5 {
        if pty.screen().contains("▸ packages") || pty.screen().contains("▾ packages") {
            break;
        }
        pty.write(b"j");
    }
    let (pkg_row, pkg_col) = pty.screen().find("packages").expect("packages dir");
    pty.click(pkg_col + 1, pkg_row);
    assert!(pty.wait_for_screen_text("deeply", Duration::from_secs(5)));
    pty.write(b"h"); // collapse `packages` directory in-place!
    assert!(pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("deeply")));
    pty.write(b"@\x1d"); // cite `@packages/` directory directly from Files rail, then return focus to RightPane
    assert!(pty.wait_for_screen_text("top_widget.rs", Duration::from_secs(5)));
    let (tw_row, tw_col) = pty
        .screen()
        .find("top_widget.rs")
        .expect("top_widget.rs in Files rail");
    pty.click(tw_col + 1, tw_row);
    assert!(pty.wait_for_screen_text("pub fn item", Duration::from_secs(5)));
    pty.write(b"llh"); // pan horizontally across tabbed highlighted spans, then close back to Files rail
    pty.write(b"1"); // Changes tab
    pty.write(b"kkkkk\r"); // move up to first changed file and open in DiffReader
    assert!(pty.wait_for_screen_text("d/p mode", Duration::from_secs(5)));
    pty.write(b"j");
    pty.write(b"k");
    pty.write(PAGE_DOWN);
    pty.write(b"\x1b[5~"); // PageUp
    pty.write(b"\x1b[1;2B\x1b[1;2A"); // Shift+Down, Shift+Up range selection
    pty.scroll_down(120, 10);
    pty.scroll_up(120, 10);
    pty.write(b"J");
    pty.write(b"K");
    pty.write(b"l"); // pan right (`col +6`)
    pty.write(b"\x1b[D"); // Left arrow pan back
    pty.write(b"p"); // switch to Source preview (`CodeReader`)
    pty.write(b"d"); // switch back to Diff (`DiffReader`)
    if let Some((f_row, f_col)) = pty.screen().find("File") {
        pty.click(f_col + 1, f_row); // click segmented `File` toggle
    }
    if let Some((d_row, d_col)) = pty.screen().find("Diff") {
        pty.click(d_col + 1, d_row); // click segmented `Diff` toggle
    }
    if let Some((cite_row, cite_col)) = pty.screen().find("@ cite") {
        pty.click(cite_col + 1, cite_row); // click bottom WhisperBar `@ cite`
        pty.write(b"\x1d"); // return focus to right pane
    }
    pty.write(b"]"); // step next changed file
    pty.write(b"["); // step prev changed file
    pty.write(b"z"); // toggle Pinned 50%
    pty.write(b"?"); // open Shortcuts FloatTray
    assert!(pty.wait_for_screen_text("Shortcuts", Duration::from_secs(5)));
    let (shortcuts_row, shortcuts_col) = pty.screen().find("Shortcuts").expect("Shortcuts tray");
    pty.click(shortcuts_col + 1, shortcuts_row); // click inside Shortcuts tray dismisses it
    pty.write(b"\x1d"); // ensure right pane focus before `@` citation
    pty.write(b"@"); // cite active file:line into Composer (returns focus to Composer)
    // Click `»` in row 0 to hide right pane, clear any `@` draft, then click `^B Pane` in row 0 to re-open!
    pty.click(134, 0);
    assert!(pty.wait_for_screen_text("^B Pane", Duration::from_secs(5)));
    pty.write(b"\x15");
    let (pane_row, pane_col) = pty.screen().find("^B Pane").expect("^B Pane button");
    pty.click(pane_col + 1, pane_row);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("^B Pane")));
    pty.write(b"\x1d"); // Ctrl+] back to right pane
    pty.write(b"z"); // unpin back to Elastic
    pty.write(b"h"); // close reader back to rail
    pty.write(b"\t"); // cycle tab
    pty.write(b"1"); // Changes tab
    pty.write(b"i"); // return focus to Composer

    // Exercise Slash (`/`), Files (`@`), `/sessions <title>`, CommandPalette (`Ctrl+P`), and SessionPicker (`Ctrl+S`)!
    pty.write(b"\x15/"); // clear Composer and open Slash `Suggestions` FloatTray
    assert!(pty.wait_for_screen_text("Suggestions", Duration::from_secs(5)));
    pty.scroll_down(20, 28);
    pty.scroll_up(20, 28);
    pty.click(10, 2); // click outside dismisses Slash Suggestions
    pty.write(b"\x15@"); // clear Composer and open `@` Files mention FloatTray
    assert!(pty.wait_for_screen_text("Tab drill/complete", Duration::from_secs(5)));
    pty.write(b"\x1b[B\x1b[A\x1b"); // Down, Up, Esc dismisses file mention FloatTray
    assert!(pty.wait_for_screen(Duration::from_secs(5), |s| {
        !s.contains("Tab drill/complete")
    }));
    pty.write(b"\x15@");
    assert!(pty.wait_for_screen_text("Tab drill/complete", Duration::from_secs(5)));
    pty.click(12, 28); // click first candidate row inside left-pane `@` Files FloatTray
    pty.click(10, 33); // ensure Composer focus
    pty.write(b"\x15/compact extra\r");
    assert!(pty.wait_for_screen_text("does not accept arguments", Duration::from_secs(5)));
    pty.write(b"\x15/rename\r");
    assert!(pty.wait_for_screen_text("requires an argument", Duration::from_secs(5)));
    pty.write(b"\x15/model\r");
    assert!(pty.wait_for_screen_text("Models", Duration::from_secs(5)));
    pty.scroll_down(20, 28);
    pty.scroll_up(20, 28);
    pty.write(b"m\x7f\r"); // type filter, backspace, Enter on already-selected model
    assert!(pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("Models")));
    pty.write(b"\x15/sessions missing-probe\r");
    assert!(pty.wait_for_screen_text("Sessions", Duration::from_secs(5)));
    pty.click(10, 2);
    pty.click(10, 2);
    assert!(pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("Sessions")));
    pty.write(b"\x15/rename exact-title-probe\r");
    assert!(pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("/rename")));

    // Exercise CommandPalette (`Ctrl+P`) and SessionPicker (`Ctrl+S`) filter + click-outside dismissal!
    pty.write(CTRL_P);
    assert!(pty.wait_for_screen_text("Commands", Duration::from_secs(5)));
    pty.write(b"/m\x7f");
    pty.click(10, 2); // click above float tray dismisses it
    assert!(pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("Commands")));
    pty.write(b"\x13"); // Ctrl+S SessionPicker
    assert!(pty.wait_for_screen_text("Sessions", Duration::from_secs(5)));
    pty.write(b"jk/om\x7f");
    pty.click(10, 2); // first click outside clears `"o"` filter
    pty.click(10, 2); // second click outside closes SessionPicker
    assert!(pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("Sessions")));
    pty.write(b"\x15"); // Ctrl+U clear cited draft

    // 4. Turn 2: start ANSI+sleep command, approve with `y`, wait until `Running command…` is active,
    //    interrupt with 1-key `Ctrl+C` -> `Interrupted`, open Check in `LogReader`, then run `/compact`!
    pty.write(b"run sleep then interrupt\r");
    assert!(pty.wait_for_screen_text("Permission required", Duration::from_secs(5)));
    pty.write(b"y");
    assert!(pty.wait_for_screen_text("Running command…", Duration::from_secs(5)));
    pty.write(CTRL_C);
    assert!(
        pty.wait_for_screen(Duration::from_secs(8), |screen| {
            screen.contains("Interrupted") && screen.contains("Enter send")
        }),
        "1-key Ctrl+C did not enter Interrupted:\n{}",
        pty.screen().frame_dump()
    );
    if let Some((chk_row, chk_col)) = pty.screen().find("/bin/sh") {
        pty.click(chk_col + 1, chk_row);
        let _ = pty.wait_for_screen_text("ANSI_LOG", Duration::from_secs(3));
        pty.click(10, 33);
    }
    // First `/compact` while `Interrupted` runs Tier 1 elision on Turn 1's tool outputs;
    // second `/compact` while still `Interrupted` runs Tier 2 summarization!
    pty.write(b"/compact\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(8), |screen| {
            (screen.contains("compacted history") || screen.contains("Elided"))
                && !screen.contains("Compact requires an idle Ready session")
        }),
        "TUI blocked Tier-1 /compact on an idle Interrupted session:\n{}",
        pty.screen().frame_dump()
    );
    pty.write(b"/compact\r");
    assert!(
        pty.wait_for_screen(Duration::from_secs(8), |screen| {
            screen.contains("INTERRUPTED-SESSION-COMPACT-SUMMARY") || screen.contains("Compacted ·")
        }),
        "TUI Tier-2 /compact summary did not complete on Interrupted session:\n{}",
        pty.screen().frame_dump()
    );

    pty.write(CTRL_Q);
    let report = pty.finish_report(Duration::from_secs(5));
    assert!(report.status.success());
    assert!(report.modes.restored, "{:?}", report.modes);
    provider.assert_consumed();

    // 5. Exercise `NO_COLOR=1` (`ColorMode::None`), cross-platform native clipboard stub
    //    (`pbcopy` / `wl-copy`) drag-copy, and `LATTE_TUI_MOUSE_CAPTURE=0` opt-out!
    let mock_bin = scenario.home().join("mock-clip-bin");
    std::fs::create_dir_all(&mock_bin).unwrap();
    let clip_sink = scenario.home().join("copied.txt");
    for tool_name in ["pbcopy", "wl-copy"] {
        let script = mock_bin.join(tool_name);
        std::fs::write(&script, format!("#!/bin/sh\ncat > {clip_sink:?}\nexit 0\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path_env = format!(
        "{}:{}",
        mock_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut nc_cmd = scenario.command(&["tui"]);
    nc_cmd.env("TEST_OPENAI_KEY", "tui-review-fixes-secret");
    nc_cmd.env("NO_COLOR", "1");
    nc_cmd.env("LATTE_CLIPBOARD", "native");
    nc_cmd.env("PATH", &path_env);
    let mut nc_pty = PtySession::spawn_with_size(nc_cmd, 30, 120);
    assert!(nc_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(nc_pty.wait_for_screen_text("run.sh", Duration::from_secs(5)));
    let (nocolor_row, nocolor_col) = nc_pty.screen().find("run.sh").expect("run.sh in NO_COLOR");
    nc_pty.click(nocolor_col + 1, nocolor_row);
    assert!(nc_pty.wait_for_screen_text("old mode 100644", Duration::from_secs(5)));
    let (m_row, m_col) = nc_pty
        .screen()
        .find("old mode 100644")
        .expect("old mode row");
    nc_pty.write(
        format!(
            "\x1b[<67;{};{}M\x1b[<66;{};{}M",
            m_col + 1,
            m_row + 1,
            m_col + 1,
            m_row + 1
        )
        .as_bytes(),
    );
    nc_pty.drag(m_col, m_row, m_col + 8, m_row);
    assert!(
        nc_pty.wait_for_screen_text("Copied", Duration::from_secs(5)),
        "drag selection did not copy via native clipboard stub:\n{}",
        nc_pty.screen().frame_dump()
    );
    assert!(
        !std::fs::read_to_string(&clip_sink)
            .unwrap_or_default()
            .is_empty()
    );
    nc_pty.write(b"\x0b");
    assert!(nc_pty.wait_for_screen_text("Models", Duration::from_secs(5)));
    let (mdl_row, mdl_col) = nc_pty.screen().find("mock").expect("mock row in Models");
    nc_pty.click(mdl_col + 1, mdl_row);
    assert!(nc_pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("Models")));
    nc_pty.write(b"\x10");
    assert!(nc_pty.wait_for_screen_text("Commands", Duration::from_secs(5)));
    nc_pty.write(b"/zzznomatch");
    assert!(nc_pty.wait_for_screen_text("No matching commands", Duration::from_secs(5)));
    nc_pty.write(b"\x10");
    assert!(nc_pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("Commands")));
    nc_pty.write(CTRL_Q);
    let nc_rep = nc_pty.finish_report(Duration::from_secs(5));
    assert!(nc_rep.status.success());

    // Also exercise `/resume <exact-title>` + default `Auto` clipboard mode (`native` + `OSC 52` dual delivery)!
    let mut auto_cmd = scenario.command(&["tui"]);
    auto_cmd.env("TEST_OPENAI_KEY", "tui-review-fixes-secret");
    auto_cmd.env("COLORFGBG", "0;15");
    auto_cmd.env("PATH", &path_env);
    let mut auto_pty = PtySession::spawn_with_size(auto_cmd, 28, 120);
    assert!(auto_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(auto_pty.wait_for_screen_text("Describe an outcome", Duration::from_secs(5)));
    auto_pty.write(b"/resume exact-title-probe\r");
    assert!(auto_pty.wait_for_screen_text(
        "INTERRUPTED-SESSION-COMPACT-SUMMARY",
        Duration::from_secs(5)
    ));
    let (tip_row, tip_col) = auto_pty
        .screen()
        .find("INTERRUPTED-SESSION-COMPACT-SUMMARY")
        .expect("resumed transcript line");
    auto_pty.drag(tip_col, tip_row, tip_col + 7, tip_row);
    assert!(auto_pty.wait_for_screen_text("Copied", Duration::from_secs(5)));
    auto_pty.write(b"/resume No Such Session Title\r");
    assert!(auto_pty.wait_for_screen_text("Sessions", Duration::from_secs(5)));
    auto_pty.write(b"\x13");
    assert!(auto_pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("Sessions")));
    auto_pty.write(CTRL_Q);
    assert!(
        auto_pty
            .finish_report(Duration::from_secs(5))
            .status
            .success()
    );

    // Exercise invalid `tui` CLI flag diagnostics (`--permission-mode` missing/invalid + unknown flag).
    let missing_mode = scenario.output(&["tui", "--permission-mode"], |_| {});
    assert!(!missing_mode.status.success());
    assert!(
        String::from_utf8_lossy(&missing_mode.stderr)
            .contains("--permission-mode requires a value")
    );
    let invalid_mode = scenario.output(&["tui", "--permission-mode", "bogus"], |_| {});
    assert!(!invalid_mode.status.success());
    assert!(
        String::from_utf8_lossy(&invalid_mode.stderr).contains("invalid --permission-mode `bogus`")
    );
    let unknown_flag = scenario.output(&["tui", "--bogus-flag"], |_| {});
    assert!(!unknown_flag.status.success());
    assert!(String::from_utf8_lossy(&unknown_flag.stderr).contains("unexpected tui argument"));

    let opt_scenario = Scenario::new();
    let anth_provider = ScriptedProvider::start([
        // Turn 1 round 1: Anthropic `thinking` (>88 chars + `#` heading) + `redacted_thinking` + `write_file`.
        ProviderReply::json(
            200,
            &serde_json::json!({
                "content": [
                    {
                        "type": "thinking",
                        "thinking": "# Plan\nFirst reasoning line\nSecond reasoning line with more than eighty eight characters so thinking_preview_summary truncates with ellipsis 1234567890",
                        "signature": "sig-1"
                    },
                    {"type": "redacted_thinking", "data": "enc-1"},
                    {
                        "type": "tool_use",
                        "id": "toolu_write_1",
                        "name": "Write",
                        "input": {
                            "file_path": "verify_target.txt",
                            "content": "verified v1\n",
                            "create_intent": true
                        }
                    }
                ],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 12, "output_tokens": 10}
            }),
        ),
        // Turn 1 round 2: `redacted_thinking`-only block + text -> triggers configured verification (fails `exit 3`).
        ProviderReply::json(
            200,
            &serde_json::json!({
                "content": [
                    {"type": "redacted_thinking", "data": "enc-only"},
                    {"type": "text", "text": "Finished first write attempt"}
                ],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 18, "output_tokens": 8}
            }),
        ),
        // Turn 2 round 1: mutates `verify_target.txt` so verification re-runs and succeeds (`exit 0`).
        ProviderReply::json(
            200,
            &serde_json::json!({
                "content": [
                    {
                        "type": "tool_use",
                        "id": "toolu_write_2",
                        "name": "Write",
                        "input": {
                            "file_path": "verify_target.txt",
                            "content": "verified v2\n",
                            "create_intent": false
                        }
                    }
                ],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 22, "output_tokens": 9}
            }),
        ),
        // Turn 2 round 2: `Completion` carrying `thinking_blocks` + passing verification evidence (`exit 0`).
        ProviderReply::json(
            200,
            &serde_json::json!({
                "content": [
                    {
                        "type": "thinking",
                        "thinking": "Final verification thoughts before completion handoff",
                        "signature": "sig-2"
                    },
                    {"type": "text", "text": "All verified now.\n```\n\tcode_card_row"}
                ],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 26, "output_tokens": 11}
            }),
        ),
    ]);
    let opt_main_provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "q-slow-shell",
            "process",
            &serde_json::json!({ "shell": "sleep 1.4 && printf 'QUEUE_TURN_OK\\n'" }),
        ),
        ProviderReply::completion("Background turn complete."),
        ProviderReply::json(
            200,
            &serde_json::json!({
                "id": "chatcmpl-queued",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "reasoning_content": "Direct completion reasoning thought",
                        "content": "Queued follow-up delivered."
                    },
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 10, "completion_tokens": 6, "total_tokens": 16}
            }),
        ),
        ProviderReply::json(
            401,
            &serde_json::json!({
                "error": { "message": "invalid api key for terminal failure probe" }
            }),
        ),
    ]);
    let utf8_tail = "中".repeat(190);
    let verify_cmd = format!(
        "if [ ! -f .pass_verify ]; then touch .pass_verify; printf '\\033[31m\\033]0;t\\007\\033]8;;\\033\\\\\\033MABCDE中\\tVERIFY_FAIL_SNIPPET_{utf8_tail}\\n' >&2; exit 3; fi; exit 0"
    );
    std::fs::create_dir_all(opt_scenario.home().join(".latte")).unwrap();
    std::fs::write(
        opt_scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}},streaming:false}},anth:{{type:"anthropic-messages",models:{{"claude-think":{{name:"Claude Think",options:{{context_window:8192,max_tokens:1024}}}}}},endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}},streaming:false}}}},verification:{{argv:["/bin/sh","-c",{verify_cmd:?}]}}}}"#,
            opt_main_provider.endpoint(),
            anth_provider.endpoint()
        ),
    )
    .unwrap();
    for args in [
        &["init"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(opt_scenario.root())
                .status()
                .unwrap()
                .success()
        );
    }
    let mut opt_out_cmd = opt_scenario.command(&["tui", "--permission-mode", "full-auto"]);
    opt_out_cmd.env("TEST_OPENAI_KEY", "tui-review-fixes-secret");
    opt_out_cmd.env("LATTE_TUI_MOUSE_CAPTURE", "0");
    opt_out_cmd.env("LATTE_CLIPBOARD", "osc52");
    opt_out_cmd.env("LATTE_TUI_THEME", "light-256");
    let mut opt_pty = PtySession::spawn_with_size(opt_out_cmd, 28, 128);
    assert!(opt_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(opt_pty.wait_for_screen_text("Describe an outcome", Duration::from_secs(5)));
    opt_pty.write(b"\x1d2"); // focus right pane + Files tab on empty workspace
    assert!(opt_pty.wait_for_screen_text("Workspace is empty", Duration::from_secs(5)));
    opt_pty.write(b"i"); // return focus to Composer

    // Select non-default `anth/claude-think` on `SessionDraft` (`StartWithModel`) via `Ctrl+K` Model Picker!
    opt_pty.write(b"\x0b");
    assert!(opt_pty.wait_for_screen_text("Claude Think", Duration::from_secs(5)));
    opt_pty.write(b"claude-think\r");
    assert!(opt_pty.wait_for_screen_text("claude-think", Duration::from_secs(5)));
    opt_pty.write(b"build verify_target.txt\r");
    assert!(
        opt_pty.wait_for_screen(Duration::from_secs(8), |s| {
            s.contains("configured verification failed")
        }),
        "Turn 1 failed verification did not render:\n{}",
        opt_pty.screen().frame_dump()
    );

    // Inspect failed verification evidence in Right Pane `Checks` -> `LogReader` (index 2 after `.pass_verify` and `verify_target.txt`), pan horizontally, then return to Composer.
    opt_pty.write(b"\x1d1jj\r");
    assert!(
        opt_pty.wait_for_screen(Duration::from_secs(5), |s| {
            !s.contains("Checks") && s.contains("ABCDE")
        }),
        "failed verification LogReader did not render:\n{}",
        opt_pty.screen().frame_dump()
    );
    opt_pty.write(b"ll\x1b[Dhi");

    // Follow-up Turn 2 passes verification (`exit 0`) and projects `Completion` thinking blocks!
    opt_pty.write(b"retry verify_target.txt\r");
    assert!(
        opt_pty.wait_for_screen(Duration::from_secs(8), |s| {
            s.contains("All verified now.") && s.contains("Ready for follow-up")
        }),
        "Turn 2 passing verification completion did not render:\n{}",
        opt_pty.screen().frame_dump()
    );

    // Exercise `/navigation` step keyboard navigation, `/fork`, and live `SwitchModel` (`Ctrl+K`)!
    opt_pty.write(b"/navigation\r");
    assert!(opt_pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("/navigation")));
    opt_pty.write(b"jk \x1b[C\x1b[D\x1b[5~\x1b[6~?");
    assert!(
        opt_pty.wait_for_screen_text("Shortcuts", Duration::from_secs(5)),
        "Navigation focus `?` did not open Shortcuts tray:\n{}",
        opt_pty.screen().frame_dump()
    );
    opt_pty.write(b"?i");
    assert!(opt_pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("Shortcuts")));

    opt_pty.write(b"/fork forked-verify-probe\r");
    assert!(
        opt_pty.wait_for_screen_text("claude-think · Ask", Duration::from_secs(5)),
        "/fork did not open forked session in default Ask mode:\n{}",
        opt_pty.screen().frame_dump()
    );
    opt_pty.write(b"/model main/mock\r");
    assert!(
        opt_pty.wait_for_screen_text("/model does not accept arguments", Duration::from_secs(5))
    );
    opt_pty.write(b"\x15\x0b");
    assert!(opt_pty.wait_for_screen_text("Claude Think", Duration::from_secs(5)));
    opt_pty.write(b"mock\r");
    assert!(
        opt_pty.wait_for_screen_text("mock · Ask", Duration::from_secs(5)),
        "SwitchModel back to main/mock did not settle:\n{}",
        opt_pty.screen().frame_dump()
    );
    opt_pty.write(b"\x1b[Z");
    assert!(
        opt_pty.wait_for_screen(Duration::from_secs(5), |s| {
            s.contains("Auto-edit") || s.contains("Auto Edit")
        }),
        "Shift+Tab to Auto Edit on forked session did not settle:\n{}",
        opt_pty.screen().frame_dump()
    );
    opt_pty.write(b"\x1b[Z");
    assert!(
        opt_pty.wait_for_screen(Duration::from_secs(5), |s| {
            s.contains("Full-auto") || s.contains("Full Auto")
        }),
        "Shift+Tab to Full Auto on forked session did not settle:\n{}",
        opt_pty.screen().frame_dump()
    );

    // Commit baseline directories/files before the background turn completes so the
    // automatic turn-completion `ViewerRefresh` indexes `aa_empty.txt`, `ab_bin.dat`, `ac_escape.txt`,
    // `aa_dir_ok/`, and `ab_dir_vanish/`.
    std::fs::create_dir_all(opt_scenario.root().join("aa_dir_ok")).unwrap();
    std::fs::write(opt_scenario.root().join("aa_dir_ok/inside.txt"), "ok\n").unwrap();
    std::fs::create_dir_all(opt_scenario.root().join("ab_dir_vanish/nested_sub")).unwrap();
    std::fs::write(
        opt_scenario
            .root()
            .join("ab_dir_vanish/nested_sub/gone.txt"),
        "gone\n",
    )
    .unwrap();
    for args in [&["add", "."][..], &["commit", "-m", "baseline"][..]] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(opt_scenario.root())
                .status()
                .unwrap()
                .success()
        );
    }
    std::fs::write(
        opt_scenario.root().join("aa_doc.md"),
        format!("# Heading\n**bold** == 1\nABCDE中\t{}\n", "中".repeat(120)),
    )
    .unwrap();
    std::fs::write(opt_scenario.root().join("aa_empty.txt"), "").unwrap();
    std::fs::write(opt_scenario.root().join("ab_bin.dat"), b"\x00\x01\x02").unwrap();
    std::fs::write(opt_scenario.root().join("ac_escape.txt"), "tracked\n").unwrap();

    // Queue a follow-up behind a running `full-auto` shell step, verify second queued prompt is rejected
    // cleanly with `"A follow-up is already queued"`, and observe the queued turn complete!
    opt_pty.write(b"start slow shell\r");
    assert!(
        opt_pty.wait_for_screen(Duration::from_secs(5), |s| {
            s.contains("Running") || s.contains("sleep 1.4")
        }),
        "slow shell turn did not enter Running:\n{}",
        opt_pty.screen().frame_dump()
    );
    opt_pty.write(b"queued follow-up one\r");
    assert!(
        opt_pty.wait_for_screen(Duration::from_secs(5), |s| {
            s.contains("Follow-up queued") || s.contains("queued behind")
        }),
        "first queued follow-up did not register:\n{}",
        opt_pty.screen().frame_dump()
    );
    opt_pty.write(b"queued follow-up two\r");
    let _ = opt_pty.wait_for_screen_text("already queued", Duration::from_millis(600));
    opt_pty.write(b"\x15"); // clear restored second prompt (`Ctrl+U`)
    assert!(
        opt_pty.wait_for_screen(Duration::from_secs(10), |s| {
            s.contains("Queued follow-up delivered.") && s.contains("Ready for follow-up")
        }),
        "queued follow-up did not complete:\n{}",
        opt_pty.screen().frame_dump()
    );

    opt_pty.write(b"\x1d1"); // focus right pane `Changes` rail
    assert!(
        opt_pty.wait_for_screen(Duration::from_secs(5), |s| {
            s.contains("aa_doc.md")
                && s.contains("aa_empty.txt")
                && s.contains("ab_bin.dat")
                && s.contains("ac_escape.txt")
        }),
        "Changes rail did not list untracked doc/empty/binary/escape files:\n{}",
        opt_pty.screen().frame_dump()
    );
    opt_pty.write(b"kkkkk\r"); // clamp to index 0 (`aa_doc.md`) -> "UNTRACKED"
    assert!(
        opt_pty.wait_for_screen_text("UNTRACKED", Duration::from_secs(5)),
        "untracked doc diff reader did not render:\n{}",
        opt_pty.screen().frame_dump()
    );
    // Switch `aa_doc.md` to `CodeReader` (`p`), pan horizontally across wide CJK + tab (`llJJ`), and wait 1 frame!
    opt_pty.write(b"p");
    assert!(
        opt_pty.wait_for_screen_text("ABCDE", Duration::from_secs(5)),
        "CodeReader preview for aa_doc.md did not render:\n{}",
        opt_pty.screen().frame_dump()
    );
    opt_pty.write(b"llJJ");
    assert!(
        opt_pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("ABCDE")),
        "CodeReader horizontal pan did not render:\n{}",
        opt_pty.screen().frame_dump()
    );
    // Open committed `verify_target.txt` (index 4 in `merged_changed_files`) -> "has no uncommitted changes."!
    opt_pty.write(b"hjjjj\r");
    assert!(
        opt_pty.wait_for_screen_text("has no uncommitted changes.", Duration::from_secs(5)),
        "committed file empty diff reader did not render:\n{}",
        opt_pty.screen().frame_dump()
    );
    // Corrupt `.git/index` so `load_file_diff` on `ac_escape.txt` (index 3) returns `Err` (`ViewerErrorScope::Diff`)!
    let orig_git_index = std::fs::read(opt_scenario.root().join(".git/index")).unwrap();
    std::fs::write(opt_scenario.root().join(".git/index"), b"corrupt-index").unwrap();
    opt_pty.write(b"h"); // return to `Changes` rail (at index 4)
    assert!(opt_pty.wait_for_screen_text("ac_escape.txt", Duration::from_secs(5)));
    opt_pty.write(b"k\r"); // index 4 -> 3 (`ac_escape.txt`), open diff!
    assert!(
        opt_pty.wait_for_screen(Duration::from_secs(5), |s| {
            s.contains("failed to read Git status") || s.contains("Workspace viewer")
        }),
        "Diff error view did not render:\n{}",
        opt_pty.screen().frame_dump()
    );
    std::fs::write(opt_scenario.root().join(".git/index"), orig_git_index).unwrap();

    // Switch to `Files` tab (`h2`), collapse & re-expand & collapse `aa_dir_ok`, then trigger `ExpandDir` error on unloaded `nested_sub`!
    opt_pty.write(b"h2");
    assert!(
        opt_pty.wait_for_screen(Duration::from_secs(5), |s| {
            s.contains("aa_dir_ok") && s.contains("inside.txt") && s.contains("nested_sub")
        }),
        "Files rail did not list directories:\n{}",
        opt_pty.screen().frame_dump()
    );
    opt_pty.write(b"kkkk\r"); // clamp to index 0 (`▾ aa_dir_ok`) and collapse
    assert!(opt_pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("inside.txt")));
    opt_pty.write(b"\r"); // re-expand `▸ aa_dir_ok` via `ViewerExpandDir`
    assert!(opt_pty.wait_for_screen_text("inside.txt", Duration::from_secs(5)));
    opt_pty.write(b"\r"); // collapse `▾ aa_dir_ok` again (`0: aa_dir_ok`, `1: ab_dir_vanish`, `2: nested_sub`)
    assert!(opt_pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("inside.txt")));
    std::fs::remove_dir_all(opt_scenario.root().join("ab_dir_vanish/nested_sub")).unwrap();
    opt_pty.write(b"jj\r"); // attempt to expand deleted `nested_sub` -> `ViewerErrorScope::ExpandDir`!
    assert!(
        opt_pty.wait_for_screen(Duration::from_secs(5), |s| {
            s.contains("✕") && !s.contains("aa_dir_ok")
        }),
        "Files rail ExpandDir error did not render:\n{}",
        opt_pty.screen().frame_dump()
    );

    // Trigger a terminal provider failure (`401`) so `SessionLifecycle::Failed` rejects model switching
    // and renders `Failed` badge in the `/sessions` tray!
    opt_pty.write(b"itrigger terminal fail\r");
    assert!(
        opt_pty.wait_for_screen_text("http 401", Duration::from_secs(8)),
        "terminal provider failure did not render:\n{}",
        opt_pty.screen().frame_dump()
    );
    opt_pty.write(b"\x0b");
    assert!(opt_pty.wait_for_screen_text("Claude Think", Duration::from_secs(5)));
    opt_pty.write(b"\r");
    assert!(
        opt_pty.wait_for_screen_text(
            "Model switching is unavailable on a failed session",
            Duration::from_secs(5),
        ),
        "failed session model switch rejection notice did not render:\n{}",
        opt_pty.screen().frame_dump()
    );
    opt_pty.write(b"\x13");
    assert!(
        opt_pty.wait_for_screen(Duration::from_secs(5), |s| {
            s.contains("Sessions") && s.contains("Failed")
        }),
        "Sessions tray did not render Failed badge:\n{}",
        opt_pty.screen().frame_dump()
    );
    opt_pty.write(b"\x13");
    assert!(opt_pty.wait_for_screen(Duration::from_secs(5), |s| !s.contains("Sessions")));

    // Resize to an ultra-narrow 20x12 viewport at the end of `opt_pty` and type into Composer so a full
    // 20x12 frame renders narrow header clipping, context-meter fallback, and narrow code card border!
    opt_pty.resize(20, 12);
    opt_pty.write(b"z");
    assert!(
        opt_pty.wait_for_screen_text("z", Duration::from_secs(5)),
        "narrow 20x12 resize frame did not render:\n{}",
        opt_pty.screen().frame_dump()
    );

    opt_pty.write(CTRL_Q);
    let opt_rep = opt_pty.finish_report(Duration::from_secs(5));
    assert!(opt_rep.status.success());
    anth_provider.assert_consumed();
    opt_main_provider.assert_consumed();

    // Unconfigured provider startup (`MODEL_NOT_CONFIGURED` + `PROVIDER_SETUP_GUIDANCE`) inside a
    // directory carrying raw CSI/OSC/ESC sequences so `sanitize_terminal_text` strips every variant!
    let bare_scenario = Scenario::new();
    let ansi_dir = bare_scenario
        .root()
        .join("ws_\x1b[31m\x1b]0;t\x07\x1b]8;;\x1b\\\x1bMclean");
    let launch_dir = if std::fs::create_dir_all(&ansi_dir).is_ok() {
        ansi_dir
    } else {
        bare_scenario.root().to_path_buf()
    };
    let mut bare_cmd = bare_scenario.command(&["tui"]);
    bare_cmd.current_dir(&launch_dir);
    let mut bare_pty = PtySession::spawn_with_size(bare_cmd, 24, 100);
    assert!(bare_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(bare_pty.wait_for_screen_text("Not configured", Duration::from_secs(5)));
    bare_pty.write(b"hello without provider\r");
    assert!(bare_pty.wait_for_screen_text("Provider setup required", Duration::from_secs(5)));
    bare_pty.write(CTRL_Q);
    assert!(
        bare_pty
            .finish_report(Duration::from_secs(5))
            .status
            .success()
    );
}

#[cfg(unix)]
#[test]
fn vt100_overwrite_approval_refreshes_disk_after_certified_transcript_read() {
    const CTRL_Q: &[u8] = b"\x1b[113;5u";

    let scenario = Scenario::new();
    let stale_path = scenario.root().join("stale_preview.txt");
    std::fs::write(&stale_path, "DISK_BEFORE\n").unwrap();

    let write_gate = ReplyGate::new();
    let provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "read-stale-preview",
            "read_file",
            &serde_json::json!({ "path": "stale_preview.txt" }),
        ),
        ProviderReply::tool_call(
            "write-stale-preview",
            "write_file",
            &serde_json::json!({
                "path": "stale_preview.txt",
                "content": "PROPOSED\n"
            }),
        )
        .gated(&write_gate),
    ]);
    std::fs::create_dir_all(scenario.home().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}},streaming:false}}}}}}"#,
            provider.endpoint()
        ),
    )
    .unwrap();

    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "stale-preview-e2e-secret");
    command.env("COLORTERM", "truecolor");
    let mut pty = PtySession::spawn_with_size(command, 36, 136);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_screen_text("Describe an outcome", Duration::from_secs(5)));

    pty.write(b"read then overwrite stale_preview.txt\r");
    assert!(
        provider.wait_for_calls(2, Duration::from_secs(10)),
        "provider did not receive the read result request: {}",
        pty.screen().frame_dump()
    );

    // The engine has already observed the full read and its exact hash. Change
    // the file before the pending write exists; the approval must still fetch
    // current disk bytes instead of trusting the transcript prior.
    std::fs::write(&stale_path, "DISK_EXTERNAL\n").unwrap();
    write_gate.release();

    assert!(
        pty.wait_for_screen(Duration::from_secs(10), |screen| {
            screen.contains("Permission required")
                && screen.contains("-DISK_EXTERNAL")
                && screen.contains("+PROPOSED")
                && !screen.contains("-DISK_BEFORE")
        }),
        "overwrite approval used stale transcript/preview bytes:\n{}",
        pty.screen().frame_dump()
    );

    pty.write(b"n");
    assert!(
        pty.wait_for_screen(Duration::from_secs(8), |screen| {
            screen.contains("Permission denied")
                && screen.contains("ready")
                && !screen.contains("Permission required")
        }),
        "denied turn did not return to ready: \n{}",
        pty.screen().frame_dump()
    );
    assert_eq!(
        std::fs::read(&stale_path).unwrap(),
        b"DISK_EXTERNAL\n",
        "denied write must not touch the externally changed file"
    );

    pty.write(CTRL_Q);
    let report = pty.finish_report(Duration::from_secs(5));
    assert!(report.status.success());
    provider.assert_consumed();
}
