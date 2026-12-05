use super::{
    headless::write_file_reply,
    support::{
        ProviderReply, PtySession, ReplyGate, Scenario, ScriptedProvider,
        assert_process_group_gone, wait_until,
    },
};
use latte_core::{
    IdSource, SessionId, SessionProviderBinding, SystemIdSource, TranscriptEntry,
    TranscriptEntryId, TranscriptKind, TurnId,
};
use rusqlite::{Connection, params};
use std::{collections::BTreeMap, io::Write as _, time::Duration};

const TUI_READY: &[u8] = b"\x1b[>3u";
const F10: &[u8] = b"\x1b[21~";
const CTRL_A: &[u8] = b"\x1b[97;5u";
const CTRL_C: &[u8] = b"\x1b[99;5u";
const CTRL_R: &[u8] = b"\x1b[114;5u";
const SHIFT_ENTER: &[u8] = b"\x1b[13;2u";
const ENTER: &[u8] = b"\x1b[13u";
const MOUSE_SCROLL_UP: &[u8] = b"\x1b[<64;10;10M";

fn has_one_durable_terminal_tool_result(
    engine: &latte_engine::EngineHandle,
    tool_call_id: &str,
) -> bool {
    crate::e2e_suite::support::list_engine_sessions(engine).is_ok_and(|sessions| {
        sessions.len() == 1
            && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
            && sessions[0]
                .turns
                .last()
                .is_some_and(|run| run.status == latte_core::SessionTurnStatus::Completed)
            && sessions[0]
                .transcript
                .entries
                .iter()
                .filter(|entry| {
                    entry.kind == latte_core::TranscriptKind::ToolResult
                        && entry
                            .payload
                            .as_ref()
                            .and_then(|payload| payload.get("tool_call_id"))
                            .and_then(serde_json::Value::as_str)
                            == Some(tool_call_id)
                })
                .count()
                == 1
    })
}

fn session_boundary_binding() -> SessionProviderBinding {
    SessionProviderBinding {
        binding_version: 1,
        provider_name: "main".into(),
        provider_type: "openai-chat".into(),
        protocol: "openai-chat-completions-v1".into(),
        model: "mock".into(),
        config_fingerprint: "session-boundary-config".into(),
        tools_fingerprint: "session-boundary-tools".into(),
        aliases: BTreeMap::new(),
        credential_ref_id: "env:TEST_OPENAI_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    }
}

#[test]
fn explicit_tui_fails_cleanly_without_a_terminal() {
    let scenario = Scenario::new();
    let output = scenario.output(&["tui"], |_| {});
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires a TTY"));
}

#[test]
fn tui_status_bar_renders_the_context_usage_meter() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([ProviderReply::completion("meter done")]);
    // Tight budget with a 1% trigger: once the turn completes the meter must
    // show a non-zero fill and the amber "compaction due" hint.
    std::fs::create_dir_all(scenario.home().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{endpoint:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}}}}}},database:{{path:".latte/latte-code.db"}},verification:{{argv:["/usr/bin/true"]}},session:{{max_request_bytes:5600,max_input_bytes:5600,reserved_output_bytes:1,context_cap_bytes:65536,provider_timeout_ms:60000,compaction:{{enabled:true,max_summary_source_bytes:8192,trigger_ratio:1}}}}}}"#,
            endpoint = provider.endpoint()
        ),
    )
    .unwrap();
    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "tui-meter-secret");
    let mut pty = PtySession::spawn(command);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    // TUI_READY (the kitty keyboard sequence) is emitted while terminal setup
    // is still in progress: alternate-screen/mouse/paste enable and the first
    // draw happen afterwards, and that setup's termios reconfiguration can
    // flush bytes already written to the PTY (observed as a lost prompt in the
    // empty composer on slower macOS runners). Wait for a string that only the
    // post-setup first frame renders before typing, then submit in a single
    // write (the established pattern at the other PTY journeys).
    assert!(
        pty.wait_for_output(b"Describe an outcome", Duration::from_secs(5)),
        "idle first frame never rendered: {}",
        String::from_utf8_lossy(&pty.output())
    );

    pty.write(b"show me the context meter\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));
    // Reconstruct the 40x120 screen buffer so Ratatui cell-diff cursor jumps
    // across an optional intermediate `Running · mock` frame never split
    // `Ready for follow-up` or the status-bar context meter.
    assert!(
        wait_for_screen_text(&pty, 40, 120, "Ready for follow-up", Duration::from_secs(5)),
        "session never settled:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );
    assert!(
        wait_for_screen_text(&pty, 40, 120, "Context ", Duration::from_secs(5)),
        "context meter never rendered:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );
    let screen = pty_screen_text(&pty.output(), 40, 120);
    let clean = screen
        .lines()
        .find(|line| line.contains("Context "))
        .expect("a status line contains the meter");
    let percent = clean
        .split("Context ")
        .nth(1)
        .and_then(|rest| rest.split('%').next())
        .and_then(|value| value.parse::<u8>().ok())
        .expect("a fill percentage follows Context");
    assert!(percent > 0, "the tight budget makes fill visible: {clean}");
    assert!(
        clean.contains("tokens"),
        "the meter shows token estimates: {clean}"
    );
    assert!(
        clean.contains("compaction due"),
        "the near-compaction hint is shown at the 1% trigger: {clean}"
    );

    pty.write(F10);
    let (status, _) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
}

#[test]
fn tui_without_provider_opens_and_guides_before_first_submission() {
    let scenario = Scenario::new();
    let mut pty = PtySession::spawn(scenario.command(&["tui"]));

    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_output(b"Not configured", Duration::from_secs(5)));
    assert!(pty.wait_for_output(b"Provider setup required", Duration::from_secs(5)));

    pty.write(b"prompt-kept-before-provider");
    pty.write(ENTER);
    assert!(pty.wait_for_output(b"~/.latte/latte-code.jsonc", Duration::from_secs(5)));
    assert!(pty.is_running());
    assert!(wait_until(Duration::from_secs(5), || {
        latte_engine::EngineBuilder::new()
            .workspace_root(scenario.root())
            .database_path(scenario.database_path())
            .build()
            .and_then(|engine| crate::e2e_suite::support::list_engine_sessions(&engine))
            .is_ok_and(|sessions| sessions.is_empty())
    }));

    pty.write(SHIFT_ENTER);
    pty.write(b"second-line-still-editable");
    assert!(pty.is_running());
    pty.write(F10);
    let (status, output) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
    let terminal = String::from_utf8_lossy(&output);
    assert!(terminal.contains("prompt-kept-before-provider"));
}

#[test]
fn tui_runs_inside_a_real_pty_and_restores_terminal_modes() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([ProviderReply::completion("done")]);
    let mut command = scenario.command(&["tui"]);
    scenario.configure_provider(
        &mut command,
        provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        "secret",
    );
    let mut pty = PtySession::spawn(command);

    assert!(
        pty.wait_for_output(TUI_READY, Duration::from_secs(5)),
        "TUI never enabled keyboard disambiguation: {}",
        String::from_utf8_lossy(&pty.output())
    );
    pty.write(b"first");
    pty.write(b"\x1b[13;2u");
    pty.write(b"second");
    pty.write(b"\r");
    assert!(
        provider.wait_for_calls(1, Duration::from_secs(5)),
        "TUI never dispatched the submitted prompt: {}",
        String::from_utf8_lossy(&pty.output())
    );
    assert!(
        pty.wait_for_output(b"done", Duration::from_secs(5)),
        "TUI never rendered the completed provider response: {}",
        String::from_utf8_lossy(&pty.output())
    );
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    let user_entries = crate::e2e_suite::support::list_engine_sessions(&engine)
        .unwrap()
        .into_iter()
        .flat_map(|session| session.transcript.entries)
        .filter(|entry| entry.kind == latte_core::TranscriptKind::User)
        .map(|entry| entry.text)
        .collect::<Vec<_>>();
    assert_eq!(user_entries, ["first\nsecond"]);

    pty.write(F10);
    let (status, output) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
    let terminal = String::from_utf8_lossy(&output);
    assert!(terminal.contains("first"));
    assert!(terminal.contains("second"));
    assert!(terminal.contains("\u{1b}[>3u"));
    assert!(terminal.contains("\u{1b}[?1049h"));
    assert!(
        !terminal.contains("\u{1b}[?1000h"),
        "mouse capture defaults off so native terminal copy/selection works"
    );
    assert!(!terminal.contains("\u{1b}[?1006h"));
    assert!(terminal.contains("\u{1b}[?1049l"));
    assert!(terminal.contains("\u{1b}[<1u"));
}

#[test]
fn tui_provider_configuration_failure_is_durable_and_keeps_multiline_input_usable() {
    let scenario = Scenario::new();
    scenario.write_config("http://127.0.0.1:1", r#"["/usr/bin/true"]"#);
    let mut pty = PtySession::spawn(scenario.command(&["tui"]));
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));

    let sentinel = b"failed-start-visible-sentinel";
    pty.write(sentinel);
    pty.write(b"\r");
    assert!(pty.wait_for_output(
        b"The selected model could not be started",
        Duration::from_secs(5)
    ));

    assert!(wait_until(Duration::from_secs(5), || {
        latte_engine::EngineBuilder::new()
            .workspace_root(scenario.root())
            .database_path(scenario.database_path())
            .build()
            .ok()
            .and_then(|engine| crate::e2e_suite::support::list_engine_sessions(&engine).ok())
            .is_some_and(|sessions| {
                sessions.len() == 1
                    && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
                    && sessions[0].turns.len() == 1
                    && sessions[0].turns[0].status == latte_core::SessionTurnStatus::Failed
                    && sessions[0].transcript.entries.iter().any(|entry| {
                        entry.kind == latte_core::TranscriptKind::User
                            && entry.text == "failed-start-visible-sentinel"
                    })
                    && sessions[0].transcript.entries.iter().any(|entry| {
                        entry.kind == latte_core::TranscriptKind::Failure
                            && entry.text.contains("selected model could not be started")
                    })
            })
    }));
    assert!(pty.is_running());

    pty.write(b"after-error-first");
    pty.write(SHIFT_ENTER);
    pty.write(b"after-error-second");
    pty.write(b"\r");
    assert!(wait_until(Duration::from_secs(5), || {
        latte_engine::EngineBuilder::new()
            .workspace_root(scenario.root())
            .database_path(scenario.database_path())
            .build()
            .ok()
            .and_then(|engine| crate::e2e_suite::support::list_engine_sessions(&engine).ok())
            .is_some_and(|sessions| {
                sessions.len() == 1
                    && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
                    && sessions[0].turns.len() == 2
                    && sessions[0]
                        .turns
                        .iter()
                        .all(|run| run.status == latte_core::SessionTurnStatus::Failed)
                    && sessions[0].transcript.entries.iter().any(|entry| {
                        entry.kind == latte_core::TranscriptKind::User
                            && entry.text == "after-error-first\nafter-error-second"
                    })
            })
    }));

    let terminal = pty.output();
    assert!(
        terminal
            .windows(sentinel.len())
            .any(|value| value == sentinel)
    );
    assert!(
        !terminal
            .windows(b"prompt restored".len())
            .any(|value| value == b"prompt restored")
    );
    assert!(
        !terminal
            .windows(b"TEST_OPENAI_KEY".len())
            .any(|value| value == b"TEST_OPENAI_KEY")
    );

    pty.write(F10);
    let (status, _) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
}

#[test]
fn tui_wrong_model_request_is_durable_retryable_and_never_restores_the_prompt() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        ProviderReply::error(400, "model mock is not available"),
        ProviderReply::completion("retry completed"),
    ]);
    let mut command = scenario.command(&["tui"]);
    scenario.configure_provider(
        &mut command,
        provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        "wrong-model-secret",
    );
    let mut pty = PtySession::spawn(command);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    pty.write(b"wrong-model-visible-sentinel\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(pty.wait_for_output(b"! Failed", Duration::from_secs(5)));
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
            sessions.len() == 1
                && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
                && sessions[0].turns[0].status == latte_core::SessionTurnStatus::Failed
                && sessions[0].transcript.entries.iter().any(|entry| {
                    entry.kind == latte_core::TranscriptKind::User
                        && entry.text == "wrong-model-visible-sentinel"
                })
                && sessions[0].transcript.entries.iter().any(|entry| {
                    entry.kind == latte_core::TranscriptKind::Failure
                        && entry.text.contains("http 400")
                })
        })
    }));

    pty.write(b"retry-first");
    pty.write(SHIFT_ENTER);
    pty.write(b"retry-second\r");
    assert!(provider.wait_for_calls(2, Duration::from_secs(5)));
    assert!(wait_until(Duration::from_secs(5), || {
        crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
            sessions.len() == 1
                && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
                && sessions[0].turns.len() == 2
                && sessions[0].turns[1].status == latte_core::SessionTurnStatus::Completed
                && sessions[0].transcript.entries.iter().any(|entry| {
                    entry.kind == latte_core::TranscriptKind::Assistant
                        && entry.text == "retry completed"
                })
        })
    }));
    let output = pty.output();
    assert!(
        !output
            .windows(b"prompt restored".len())
            .any(|value| value == b"prompt restored")
    );
    provider.assert_consumed();
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user")
            .map(|message| message["content"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["wrong-model-visible-sentinel", "retry-first\nretry-second"]
    );
    pty.write(F10);
    assert!(pty.finish(Duration::from_secs(5)).0.success());
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_model_picker_switches_provider_and_model_for_the_next_child() {
    let scenario = Scenario::new();
    let alpha = ScriptedProvider::start([ProviderReply::completion("alpha completed")]);
    let beta = ScriptedProvider::start([ProviderReply::completion("beta completed")]);
    std::fs::create_dir_all(scenario.home().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "version": 1,
            "default_model": "alpha/alpha-default",
            "providers": {
                "alpha": {
                    "type": "openai-chat",
                    "models": {
                        "alpha-default": { "name": "Alpha Default" },
                        "alpha-fast": { "options": { "context_window": 32000 } }
                    },
                    "endpoint": alpha.endpoint(),
                    "api_key": {"source": "env", "name": "TEST_OPENAI_KEY"}
                },
                "beta": {
                    "type": "openai-chat",
                    "models": {
                        "beta-default": {},
                        "beta-reasoning": {
                            "name": "Beta Reasoning",
                            "options": {
                                "context_window": 128_000,
                                "reasoning_effort": "high",
                                "max_tokens": 4096
                            }
                        }
                    },
                    "endpoint": beta.endpoint(),
                    "api_key": {"source": "env", "name": "TEST_OPENAI_KEY"}
                }
            },
            "database": {"path": ".latte/latte-code.db"},
            "verification": {"argv": ["/usr/bin/true"]}
        }))
        .unwrap(),
    )
    .unwrap();
    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "model-picker-secret");
    let mut pty = PtySession::spawn(command);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    pty.write(b"first provider turn\r");
    assert!(alpha.wait_for_calls(1, Duration::from_secs(5)));
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || {
            crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
                sessions.len() == 1
                    && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
                    && sessions[0].binding.provider_name == "alpha"
            })
        }),
        "alpha completion did not become durable: {}",
        String::from_utf8_lossy(&pty.output())
    );
    // The durable Ready transition can precede the next redraw. Synchronize
    // with the completed card from that exact projection before opening the
    // picker; this label is emitted contiguously by Ratatui's delta renderer.
    assert!(
        pty.wait_for_output(b"Completed", Duration::from_secs(5)),
        "alpha completion was durable but not rendered: {}",
        String::from_utf8_lossy(&pty.output())
    );

    pty.write(b"/model\r");
    assert!(
        pty.wait_for_output(b"beta-reasoning", Duration::from_secs(5)),
        "model picker was not rendered: {}",
        String::from_utf8_lossy(&pty.output())
    );
    pty.write(b"beta-reasoning");
    let before_switch = pty.output().len();
    pty.write(ENTER);
    assert!(wait_until(Duration::from_secs(5), || {
        crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
            sessions.len() == 1
                && sessions[0].binding.provider_name == "beta"
                && sessions[0].binding.model == "beta-reasoning"
        })
    }));
    assert!(pty.wait_for_growth(before_switch, Duration::from_secs(5)));

    pty.write(b"follow up on beta\r");
    assert!(beta.wait_for_calls(1, Duration::from_secs(5)));
    assert!(wait_until(Duration::from_secs(5), || {
        crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
            sessions.len() == 1
                && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
                && sessions[0].transcript.entries.iter().any(|entry| {
                    entry.kind == TranscriptKind::Assistant && entry.text == "beta completed"
                })
        })
    }));
    let request = beta.requests().pop().unwrap();
    assert_eq!(request.body["model"], "beta-reasoning");
    assert_eq!(request.body["reasoning_effort"], "high");
    assert_eq!(request.body["max_tokens"], 4096);

    let sessions = crate::e2e_suite::support::list_engine_sessions(&engine).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].binding.provider_name, "beta");
    assert_eq!(sessions[0].binding.model, "beta-reasoning");
    assert!(sessions[0].transcript.entries.iter().any(|entry| {
        entry.kind == TranscriptKind::System
            && entry.text == "Model switched to beta/beta-reasoning"
    }));
    assert_eq!(alpha.requests().len(), 1);
    pty.write(F10);
    assert!(pty.finish(Duration::from_secs(5)).0.success());
}

fn rename_and_fork_from_tui(
    tui: &mut PtySession,
    engine: &latte_engine::EngineHandle,
    _workspace: &std::path::Path,
    parent_session_id: SessionId,
) {
    tui.write(b"/rename Renamed TUI source\r");
    assert!(wait_until(Duration::from_secs(5), || {
        engine
            .search_sessions_paged("renamed tui source", None, 10)
            .is_ok_and(|page| {
                page.items.len() == 1 && page.items[0].session_id == parent_session_id
            })
    }));
    tui.write(b"/fork TUI fork session\r");
    assert!(wait_until(Duration::from_secs(5), || {
        engine
            .search_sessions_paged("", None, 10)
            .is_ok_and(|page| {
                page.items.len() == 2
                    && page.items.iter().any(|session| {
                        session.parent_session_id == Some(parent_session_id)
                            && session.title == "TUI fork session"
                    })
            })
    }));
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_new_and_resume_use_workspace_session_catalog_without_calling_provider() {
    let scenario = Scenario::new();
    let long_answer = format!(
        "OLDEST_MOUSE_MARKER\n{}\nNEWEST_MOUSE_MARKER",
        (0..60)
            .map(|index| format!("mouse history row {index}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let provider = ScriptedProvider::start([ProviderReply::completion(&long_answer)]);
    let mut first_command = scenario.command(&["tui"]);
    scenario.configure_provider(
        &mut first_command,
        provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        "session-e2e-secret",
    );
    let mut first = PtySession::spawn(first_command);
    assert!(first.wait_for_output(TUI_READY, Duration::from_secs(5)));
    first.write(b"seed session\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(wait_until(Duration::from_secs(5), || {
        latte_engine::EngineBuilder::new()
            .workspace_root(scenario.root())
            .database_path(scenario.database_path())
            .build()
            .ok()
            .and_then(|engine| crate::e2e_suite::support::list_engine_sessions(&engine).ok())
            .is_some_and(|sessions| {
                sessions.len() == 1 && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
            })
    }));
    first.write(F10);
    assert!(first.finish(Duration::from_secs(5)).0.success());

    let session_files = scenario.session_files();
    let [session_file] = session_files.as_slice() else {
        panic!("expected exactly one Session transcript");
    };
    std::fs::OpenOptions::new()
        .append(true)
        .open(session_file)
        .unwrap()
        .write_all(br#"{"record":"entry"#)
        .unwrap();

    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    let session_id =
        crate::e2e_suite::support::list_engine_sessions(&engine).unwrap()[0].session_id;
    let workspace = std::fs::canonicalize(scenario.root()).unwrap();
    assert_eq!(
        engine
            .list_sessions_for_workspace_paged(workspace.to_str().unwrap(), None, 10)
            .unwrap()
            .items
            .len(),
        1
    );

    let mut resumed_command = scenario.command(&["tui"]);
    resumed_command.env("TEST_OPENAI_KEY", "session-e2e-secret");
    let mut resumed = PtySession::spawn(resumed_command);
    assert!(resumed.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(
        !resumed
            .output()
            .windows(b"NEWEST_MOUSE_MARKER".len())
            .any(|value| value == b"NEWEST_MOUSE_MARKER"),
        "TUI startup must keep a fresh draft instead of rendering the latest Session"
    );
    let missing_session_id = SessionId::from_uuid(SystemIdSource::default().next_uuid_v7());
    resumed.write(format!("/resume {missing_session_id}\r").as_bytes());
    assert!(
        resumed.wait_for_visible_text("No saved sessions", Duration::from_secs(5)),
        "missing exact Session id was not reported: {}",
        String::from_utf8_lossy(&resumed.output())
    );
    resumed.write(b"\x1b[27u");

    resumed.write(b"/resume seed session\r");
    assert!(
        resumed.wait_for_output(b"NEWEST_MOUSE_MARKER", Duration::from_secs(5)),
        "TUI did not render resumed Session: {}",
        String::from_utf8_lossy(&resumed.output())
    );
    assert!(
        !std::fs::read_to_string(session_file)
            .unwrap()
            .ends_with(r#"{"record":"entry"#),
        "resume must repair only the torn final JSONL line"
    );
    assert_eq!(provider.requests().len(), 1);

    for _ in 0..40 {
        resumed.write(MOUSE_SCROLL_UP);
    }
    assert!(
        resumed.wait_for_output(b"OLDEST_MOUSE_MARKER", Duration::from_secs(5)),
        "mouse wheel did not reveal older transcript rows: {}",
        String::from_utf8_lossy(&resumed.output())
    );

    let before_title_resume = resumed.output().len();
    resumed.write(b"/sessions seed session\r");
    assert!(
        resumed.wait_for_growth(before_title_resume, Duration::from_secs(5)),
        "exact-title session lookup did not redraw"
    );
    resumed.write(b"/sessions no such durable session\r");
    assert!(
        resumed.wait_for_visible_text("No saved sessions", Duration::from_secs(5)),
        "missing exact-title lookup was not reported: {}",
        String::from_utf8_lossy(&resumed.output())
    );
    resumed.write(b"\x1b[27u");

    rename_and_fork_from_tui(&mut resumed, &engine, &workspace, session_id);

    resumed.write(b"/new\r");
    assert!(wait_until(Duration::from_secs(2), || provider
        .requests()
        .len()
        == 1));
    assert_eq!(
        crate::e2e_suite::support::list_engine_sessions(&engine)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(provider.requests().len(), 1);
    resumed.write(F10);
    assert!(resumed.finish(Duration::from_secs(5)).0.success());
    provider.assert_consumed();
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_session_lookup_distinguishes_duplicate_missing_and_foreign_catalog_entries() {
    let scenario = Scenario::new();
    scenario.write_config("http://127.0.0.1:1", r#"["/usr/bin/true"]"#);
    std::fs::create_dir_all(scenario.database_path().parent().unwrap()).unwrap();
    let local_engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    for offset in 0..2 {
        let session_id = SessionId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let turn_id = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let now = latte_core::wall_time_ms() + offset;
        let stale = local_engine
            .acquire_session_lease(session_id, now, 1)
            .unwrap();
        let create_cmd =
            latte_core::SessionCommandId::from_uuid(SystemIdSource::default().next_uuid_v7());
        local_engine
            .create_started_session_v2_with_mode(
                &create_cmd,
                session_id,
                turn_id,
                session_boundary_binding(),
                "duplicate session title",
                None,
                &stale,
                now,
                None,
            )
            .unwrap();
        local_engine
            .recover_session_after_lease_loss(session_id, turn_id, &stale, 1, now + 2)
            .unwrap();
    }
    drop(local_engine);

    let foreign_workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir(foreign_workspace.path().join(".git")).unwrap();
    let foreign_session_id = SessionId::from_uuid(SystemIdSource::default().next_uuid_v7());
    let foreign_engine = latte_engine::EngineBuilder::new()
        .workspace_root(foreign_workspace.path())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    let foreign_now = latte_core::wall_time_ms();
    let foreign_lease = foreign_engine
        .acquire_session_lease(foreign_session_id, foreign_now, 1)
        .unwrap();
    let foreign_turn_id = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
    let foreign_cmd =
        latte_core::SessionCommandId::from_uuid(SystemIdSource::default().next_uuid_v7());
    foreign_engine
        .create_started_session_v2_with_mode(
            &foreign_cmd,
            foreign_session_id,
            foreign_turn_id,
            session_boundary_binding(),
            "foreign session title",
            None,
            &foreign_lease,
            foreign_now,
            None,
        )
        .unwrap();
    foreign_engine
        .recover_session_after_lease_loss(
            foreign_session_id,
            foreign_turn_id,
            &foreign_lease,
            1,
            foreign_now + 2,
        )
        .unwrap();
    drop(foreign_engine);

    let mut pty = PtySession::spawn(scenario.command(&["tui"]));
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    pty.write(b"/resume duplicate session title\r");
    assert!(
        pty.wait_for_visible_text("Enter resume", Duration::from_secs(5)),
        "duplicate exact-title resume did not open the picker: {}",
        String::from_utf8_lossy(&pty.output())
    );
    pty.write(b"\x1b[27u");
    pty.write(b"/sessions duplicate session title\r");
    assert!(
        pty.wait_for_visible_text("Enter resume", Duration::from_secs(5)),
        "duplicate exact-title result was not rendered: {}",
        String::from_utf8_lossy(&pty.output())
    );
    assert!(
        pty.output()
            .windows(b"duplicate session title".len())
            .filter(|window| *window == b"duplicate session title")
            .count()
            >= 2,
        "duplicate title picker did not contain both matching Sessions"
    );
    pty.write(b"\x1b[27u");
    pty.write(format!("/resume {foreign_session_id}\r").as_bytes());
    assert!(
        pty.wait_for_visible_text("belongs to another workspace", Duration::from_secs(5)),
        "foreign Session was not rejected: {}",
        String::from_utf8_lossy(&pty.output())
    );
    let (status, output) = pty.finish(Duration::from_secs(5));
    assert_eq!(status.code(), Some(70));
    assert!(
        output
            .windows(b"\x1b[?1049l".len())
            .any(|value| value == b"\x1b[?1049l")
    );
}

#[test]
fn tui_dispatches_prompt_and_consumes_runtime_feedback_without_fixed_sleeps() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([ProviderReply::completion("done")]);
    let mut command = scenario.command(&["tui"]);
    scenario.configure_provider(
        &mut command,
        provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        "secret",
    );
    let mut pty = PtySession::spawn(command);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    pty.write(b"check\r");
    assert!(
        provider.wait_for_calls(1, Duration::from_secs(5)),
        "TUI never dispatched the provider request: {}",
        String::from_utf8_lossy(&pty.output())
    );
    assert!(
        pty.wait_for_output(b"done", Duration::from_secs(5)),
        "TUI never rendered the provider result: {}",
        String::from_utf8_lossy(&pty.output())
    );

    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    let sessions = crate::e2e_suite::support::list_engine_sessions(&engine).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].lifecycle, latte_core::SessionLifecycle::Ready);
    assert!(sessions[0].transcript.entries.iter().any(|entry| {
        entry.kind == latte_core::TranscriptKind::Assistant && entry.text == "done"
    }));
    provider.assert_consumed();
    assert_eq!(provider.requests().len(), 1);
    pty.write(F10);
    let (status, _) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
    assert!(scenario.database_path().exists());
    let session_files = scenario.session_files();
    assert_eq!(session_files.len(), 1);
    let conversation = std::fs::read_to_string(&session_files[0]).unwrap();
    assert!(
        conversation
            .lines()
            .next()
            .unwrap()
            .contains(r#""record":"session""#)
    );
    assert!(conversation.contains(r#""record":"entry""#));
    assert!(conversation.contains(r#""content":"check""#));
    assert!(conversation.contains(r#""content":"done""#));
    assert!(!conversation.contains("secret"));
}

#[test]
fn running_tui_queues_and_automatically_runs_the_next_multiline_turn() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        ProviderReply::completion("first answer").delayed(Duration::from_secs(1)),
        ProviderReply::completion("queued answer"),
    ]);
    let mut command = scenario.command(&["tui"]);
    scenario.configure_provider(
        &mut command,
        provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        "secret",
    );
    let mut pty = PtySession::spawn(command);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    pty.write(b"first prompt\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));

    // The first durable user card unlocks a fresh composer while the provider
    // is still working. Enter sends that draft to the session runner mailbox;
    // no second Enter after completion is required.
    pty.write(b"\x1b[200~next draft first\x1b[201~");
    pty.write(SHIFT_ENTER);
    pty.write(b"\x1b[200~next draft second\x1b[201~");
    assert!(
        pty.wait_for_output(b"next draft second", Duration::from_secs(5)),
        "running composer did not retain the multiline draft: {}",
        String::from_utf8_lossy(&pty.output())
    );
    assert_eq!(provider.requests().len(), 1);
    pty.write(ENTER);
    assert!(provider.wait_for_calls(2, Duration::from_secs(5)));

    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
            sessions.len() == 1
                && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
                && ["first answer", "queued answer"].iter().all(|answer| {
                    sessions[0].transcript.entries.iter().any(|entry| {
                        entry.kind == latte_core::TranscriptKind::Assistant && entry.text == *answer
                    })
                })
        })
    }));
    assert!(
        pty.wait_for_output(b"Completed", Duration::from_secs(5)),
        "TUI did not render the completed queued run: {}",
        String::from_utf8_lossy(&pty.output())
    );
    let requests = provider.requests();
    assert_eq!(
        requests[1].body["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"],
        "next draft first\nnext draft second"
    );
    provider.assert_consumed();
    pty.write(F10);
    assert!(pty.finish(Duration::from_secs(5)).0.success());
}

#[test]
fn input_request_survives_tui_restart_and_exact_value_completes_the_same_child() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        ProviderReply::input_request("input-1", "Which value should be used?", false),
        ProviderReply::completion("input accepted"),
    ]);
    scenario.write_config_with_provider_fields(
        provider.endpoint(),
        r#"["/bin/pwd"]"#,
        ".latte/latte-code.db",
        ",compatibility_input_request:true",
    );
    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "input-e2e-secret");
    let mut first = PtySession::spawn(command);
    assert!(first.wait_for_output(TUI_READY, Duration::from_secs(5)));
    first.write(b"request a value\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));

    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || {
            crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
                sessions.len() == 1
                    && sessions[0].lifecycle == latte_core::SessionLifecycle::WaitingInput
                    && matches!(
                        sessions[0].pending.as_ref(),
                        Some(latte_core::SessionPendingRequest::Input {
                            request_id,
                            prompt,
                            ..
                        }) if request_id == "input-1" && prompt == "Which value should be used?"
                    )
            })
        }),
        "input request was not durable: {}",
        String::from_utf8_lossy(&first.output())
    );
    let session_id =
        crate::e2e_suite::support::list_engine_sessions(&engine).unwrap()[0].session_id;
    first.write(F10);
    let (status, _) = first.finish(Duration::from_secs(5));
    assert!(status.success());
    assert_eq!(provider.requests().len(), 1);

    let mut resumed_command = scenario.command(&["tui"]);
    resumed_command.env("TEST_OPENAI_KEY", "input-e2e-secret");
    let mut resumed = PtySession::spawn(resumed_command);
    assert!(resumed.wait_for_output(TUI_READY, Duration::from_secs(5)));
    resumed.write(format!("/resume {session_id}\r").as_bytes());
    assert!(resumed.wait_for_output(b"Input required", Duration::from_secs(5)));
    resumed.write(b"durable-first");
    resumed.write(SHIFT_ENTER);
    resumed.write(b"durable-second\r");
    assert!(provider.wait_for_calls(2, Duration::from_secs(5)));
    assert!(
        wait_until(Duration::from_secs(5), || {
            crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
                sessions.len() == 1
                    && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
                    && sessions[0].pending.is_none()
                    && sessions[0].transcript.entries.iter().any(|entry| {
                        entry.kind == latte_core::TranscriptKind::Assistant
                            && entry.text == "input accepted"
                    })
            })
        }),
        "provided input did not complete the durable child: {}",
        String::from_utf8_lossy(&resumed.output())
    );
    provider.assert_consumed();
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let users = requests[1].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .map(|message| message["content"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(users, ["request a value", "durable-first\ndurable-second"]);
    resumed.write(F10);
    let (status, _) = resumed.finish(Duration::from_secs(5));
    assert!(status.success());
}

#[test]
fn failed_input_submission_restores_multiline_value_without_committing_a_user_card() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([ProviderReply::input_request(
        "input-restore",
        "Which value should be used?",
        false,
    )]);
    scenario.write_config_with_provider_fields(
        provider.endpoint(),
        r#"["/bin/pwd"]"#,
        ".latte/latte-code.db",
        ",compatibility_input_request:true",
    );
    let mut first_command = scenario.command(&["tui"]);
    first_command.env("TEST_OPENAI_KEY", "input-restore-secret");
    let mut first = PtySession::spawn(first_command);
    assert!(first.wait_for_output(TUI_READY, Duration::from_secs(5)));
    first.write(b"request a restorable value\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(first.wait_for_output(b"Input required", Duration::from_secs(5)));
    first.write(F10);
    assert!(first.finish(Duration::from_secs(5)).0.success());

    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    let session_id =
        crate::e2e_suite::support::list_engine_sessions(&engine).unwrap()[0].session_id;

    // Changing the immutable binding makes provider resolution fail before
    // ProvideInput can commit its user card.
    scenario.write_config_with_model(
        "http://127.0.0.1:1",
        r#"["/bin/pwd"]"#,
        ".latte/latte-code.db",
        "different-model",
        ",compatibility_input_request:true",
    );
    let mut resumed_command = scenario.command(&["tui"]);
    resumed_command.env("TEST_OPENAI_KEY", "input-restore-secret");
    let mut resumed = PtySession::spawn(resumed_command);
    assert!(resumed.wait_for_output(TUI_READY, Duration::from_secs(5)));
    resumed.write(format!("/resume {session_id}\r").as_bytes());
    assert!(resumed.wait_for_output(b"Input required", Duration::from_secs(5)));
    resumed.write(b"restore-first");
    resumed.write(SHIFT_ENTER);
    resumed.write(b"restore-second");
    let before_submit = resumed.output().len();
    resumed.write(ENTER);
    assert!(
        wait_until(Duration::from_secs(5), || {
            let output = resumed.output();
            let restored = &output[before_submit.min(output.len())..];
            restored
                .windows(b"restore-first".len())
                .any(|value| value == b"restore-first")
                && restored
                    .windows(b"restore-second".len())
                    .any(|value| value == b"restore-second")
        }),
        "input was not restored after the failed submission: {}",
        String::from_utf8_lossy(&resumed.output())
    );

    let sessions = crate::e2e_suite::support::list_engine_sessions(&engine).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0].lifecycle,
        latte_core::SessionLifecycle::WaitingInput
    );
    assert_eq!(
        sessions[0]
            .transcript
            .entries
            .iter()
            .filter(|entry| entry.kind == latte_core::TranscriptKind::User)
            .map(|entry| entry.text.as_str())
            .collect::<Vec<_>>(),
        ["request a restorable value"]
    );
    let screen = resumed.output();
    assert!(
        screen
            .windows(b"restore-first".len())
            .any(|value| value == b"restore-first")
    );
    assert!(
        screen
            .windows(b"restore-second".len())
            .any(|value| value == b"restore-second")
    );
    assert_eq!(provider.requests().len(), 1);
    resumed.write(F10);
    assert!(resumed.finish(Duration::from_secs(5)).0.success());
}

#[test]
fn invalid_input_request_id_fails_before_any_pending_card_is_persisted() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([ProviderReply::input_request(
        "bad:input:id",
        "This must not become pending",
        false,
    )]);
    scenario.write_config_with_provider_fields(
        provider.endpoint(),
        r#"["/bin/pwd"]"#,
        ".latte/latte-code.db",
        ",compatibility_input_request:true",
    );
    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "secret");
    let mut pty = PtySession::spawn(command);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    pty.write(b"reject an unsafe input id\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));

    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || {
            crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
                sessions.len() == 1
                    && sessions[0].lifecycle == latte_core::SessionLifecycle::Failed
                    && sessions[0].pending.is_none()
            })
        }),
        "invalid input id did not fail closed: {}",
        String::from_utf8_lossy(&pty.output())
    );
    let sessions = crate::e2e_suite::support::list_engine_sessions(&engine).unwrap();
    assert!(
        !sessions[0]
            .transcript
            .entries
            .iter()
            .any(|entry| entry.kind == latte_core::TranscriptKind::Input)
    );
    provider.assert_consumed();
    assert_eq!(provider.requests().len(), 1);
    pty.write(F10);
    let (status, _) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
}

#[test]
fn completed_tui_session_accepts_a_follow_up_as_an_immutable_child_with_history() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        ProviderReply::completion("first answer"),
        ProviderReply::completion("second answer"),
    ]);
    let mut command = scenario.command(&["tui"]);
    scenario.configure_provider(
        &mut command,
        provider.endpoint(),
        r#"["/bin/pwd"]"#,
        "secret",
    );
    let mut pty = PtySession::spawn(command);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    pty.write(b"first prompt\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(pty.wait_for_output(b"Completed", Duration::from_secs(5)));

    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    let first = crate::e2e_suite::support::list_engine_sessions(&engine).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].turns.len(), 1);
    let parent_id = first[0].turns[0].turn_id;

    pty.write(b"follow up prompt\r");
    assert!(provider.wait_for_calls(2, Duration::from_secs(5)));
    assert!(
        wait_until(Duration::from_secs(5), || {
            crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
                sessions.len() == 1
                    && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
                    && sessions[0].turns.len() == 2
                    && sessions[0].transcript.entries.iter().any(|entry| {
                        entry.kind == latte_core::TranscriptKind::Assistant
                            && entry.text == "second answer"
                    })
            })
        }),
        "follow-up did not complete: {}",
        String::from_utf8_lossy(&pty.output())
    );
    provider.assert_consumed();
    let sessions = crate::e2e_suite::support::list_engine_sessions(&engine).unwrap();
    assert_eq!(sessions[0].turns[0].turn_id, parent_id);
    assert_eq!(sessions[0].turns[1].parent_turn_id, Some(parent_id));
    assert_eq!(sessions[0].turns[1].turn_ordinal, 1);
    let requests = provider.requests();
    let second_messages = requests[1].body["messages"].as_array().unwrap();
    assert!(
        second_messages.iter().any(|message| {
            message["role"] == "assistant" && message["content"] == "first answer"
        })
    );
    assert!(
        second_messages.iter().any(|message| {
            message["role"] == "user" && message["content"] == "follow up prompt"
        })
    );
    pty.write(F10);
    let (status, _) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_resumes_the_newest_500_cards_and_reconciles_a_follow_up_after_the_boundary() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        ProviderReply::completion("first bounded-tail answer"),
        ProviderReply::completion("answer after bounded-tail resume"),
    ]);
    let mut first_command = scenario.command(&["tui"]);
    scenario.configure_provider(
        &mut first_command,
        provider.endpoint(),
        r#"["/bin/pwd"]"#,
        "secret",
    );
    let mut first = PtySession::spawn(first_command);
    assert!(first.wait_for_output(TUI_READY, Duration::from_secs(5)));
    first.write(b"oldest bounded-tail prompt\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(
        first.wait_for_output(b"Completed", Duration::from_secs(5)),
        "first turn did not complete: {}",
        String::from_utf8_lossy(&first.output())
    );

    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
            sessions.len() == 1
                && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
                && sessions[0].turns.len() == 1
        })
    }));
    let initial = crate::e2e_suite::support::list_engine_sessions(&engine)
        .unwrap()
        .remove(0);
    let session_id = initial.session_id;
    let parent_turn_id = initial.turns[0].turn_id;
    first.write(F10);
    assert!(first.finish(Duration::from_secs(5)).0.success());
    drop(engine);

    let connection = Connection::open(scenario.database_path()).unwrap();
    let initial_last_sequence: i64 = connection
        .query_row(
            "SELECT last_seq FROM sessions WHERE session_id=?1",
            [session_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    for offset in 1_i64..=501 {
        let sequence = initial_last_sequence + offset;
        let text = if offset == 501 {
            "newest bounded-tail marker".to_owned()
        } else {
            format!("bounded history card {offset}")
        };
        let entry = TranscriptEntry {
            entry_id: TranscriptEntryId::from_uuid(uuid::Uuid::now_v7()),
            sequence: u64::try_from(sequence).unwrap(),
            turn_id: Some(parent_turn_id),
            kind: TranscriptKind::Assistant,
            text,
            payload: None,
            source_key: format!("bounded-tail-fixture:{offset}"),
            created_at_ms: u64::try_from(sequence).unwrap(),
        };
        connection
            .execute(
                "INSERT INTO conversation_outbox(\
                    session_id,seq,entry_id,turn_id,kind,source_key,entry_json,created_at_ms\
                 ) VALUES(?1,?2,?3,?4,'assistant',?5,?6,?7)",
                params![
                    session_id.to_string(),
                    sequence,
                    entry.entry_id.to_string(),
                    parent_turn_id.to_string(),
                    entry.source_key,
                    serde_json::to_string(&entry).unwrap(),
                    sequence,
                ],
            )
            .unwrap();
    }
    let seeded_last_sequence = initial_last_sequence + 501;
    connection
        .execute(
            "UPDATE sessions SET last_seq=?1,updated_at_ms=?2 WHERE session_id=?3",
            params![
                seeded_last_sequence,
                seeded_last_sequence,
                session_id.to_string()
            ],
        )
        .unwrap();
    drop(connection);

    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    let tail = engine.session_snapshot_tail_v2(session_id, 500).unwrap();
    assert_eq!(tail.transcript.entries.len(), 500);
    assert!(tail.transcript.has_more);
    assert_eq!(
        tail.transcript.entries.last().unwrap().text,
        "newest bounded-tail marker"
    );
    assert!(
        tail.transcript
            .entries
            .iter()
            .all(|entry| entry.text != "oldest bounded-tail prompt")
    );

    let mut resumed_command = scenario.command(&["tui"]);
    resumed_command.env("TEST_OPENAI_KEY", "secret");
    let mut resumed = PtySession::spawn(resumed_command);
    assert!(resumed.wait_for_output(TUI_READY, Duration::from_secs(5)));
    resumed.write(format!("/resume {session_id}\r").as_bytes());
    assert!(
        resumed.wait_for_output(b"newest bounded-tail marker", Duration::from_secs(5)),
        "TUI resumed an old transcript page: {}",
        String::from_utf8_lossy(&resumed.output())
    );
    resumed.write(b"follow up beyond the 500-card boundary\r");
    assert!(provider.wait_for_calls(2, Duration::from_secs(5)));
    assert!(wait_until(Duration::from_secs(5), || {
        crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
            sessions.len() == 1
                && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
                && sessions[0].pending.is_none()
                && sessions[0].active_turn_id.is_none()
                && sessions[0].turns.len() == 2
                && sessions[0].transcript.entries.iter().any(|entry| {
                    entry.sequence > u64::try_from(seeded_last_sequence).unwrap()
                        && entry.kind == TranscriptKind::User
                        && entry.text == "follow up beyond the 500-card boundary"
                })
                && sessions[0].transcript.entries.iter().any(|entry| {
                    entry.kind == TranscriptKind::Assistant
                        && entry.text == "answer after bounded-tail resume"
                })
        })
    }));
    assert!(
        resumed.wait_for_output(b"Completed", Duration::from_secs(5)),
        "TUI did not reconcile the completed follow-up: {}",
        String::from_utf8_lossy(&resumed.output())
    );
    resumed.write(b"\x1b[200~composer unlocked after tail resume\x1b[201~");
    assert!(
        resumed.wait_for_visible_text(
            "composer unlocked after tail resume",
            Duration::from_secs(5)
        ),
        "follow-up remained locked after durable acceptance: {}",
        String::from_utf8_lossy(&resumed.output())
    );
    provider.assert_consumed();
    resumed.write(F10);
    assert!(resumed.finish(Duration::from_secs(5)).0.success());
}

#[test]
#[allow(clippy::too_many_lines)]
fn permission_card_requires_exact_keys_and_resolves_once() {
    let denied_scenario = Scenario::new();
    let denied_provider = ScriptedProvider::start([
        write_file_reply("tui-deny-write"),
        ProviderReply::completion("continued after permission denial"),
    ]);
    let mut denied_command = denied_scenario.command(&["tui"]);
    denied_scenario.configure_provider(
        &mut denied_command,
        denied_provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        "secret",
    );
    let mut denied_pty = PtySession::spawn(denied_command);
    assert!(denied_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    denied_pty.write(b"deny the write\r");
    assert!(denied_provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(denied_pty.wait_for_output(b"Permission required", Duration::from_secs(5)));

    denied_pty.write(b"\r");
    denied_pty.write(F10);
    let (status, _) = denied_pty.finish(Duration::from_secs(5));
    assert!(status.success());
    let assert_still_waiting = || {
        let engine = latte_engine::EngineBuilder::new()
            .workspace_root(denied_scenario.root())
            .database_path(denied_scenario.database_path())
            .build()
            .unwrap();
        let sessions = crate::e2e_suite::support::list_engine_sessions(&engine).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].lifecycle,
            latte_core::SessionLifecycle::WaitingPermission
        );
        assert!(sessions[0].pending.is_some());
    };
    assert_still_waiting();
    let denied_session_id = crate::e2e_suite::support::list_engine_sessions(
        &latte_engine::EngineBuilder::new()
            .workspace_root(denied_scenario.root())
            .database_path(denied_scenario.database_path())
            .build()
            .unwrap(),
    )
    .unwrap()[0]
        .session_id;
    assert!(!denied_scenario.root().join("new.txt").exists());
    assert_eq!(denied_provider.requests().len(), 1);

    let mut shifted_command = denied_scenario.command(&["tui"]);
    shifted_command.env("TEST_OPENAI_KEY", "secret");
    let mut shifted_pty = PtySession::spawn(shifted_command);
    assert!(shifted_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    shifted_pty.write(format!("/resume {denied_session_id}\r").as_bytes());
    assert!(shifted_pty.wait_for_output(b"Permission required", Duration::from_secs(5)));
    shifted_pty.write(SHIFT_ENTER);
    shifted_pty.write(F10);
    let (status, _) = shifted_pty.finish(Duration::from_secs(5));
    assert!(status.success());
    assert_still_waiting();
    assert!(!denied_scenario.root().join("new.txt").exists());
    assert_eq!(denied_provider.requests().len(), 1);

    let mut deny_command = denied_scenario.command(&["tui"]);
    deny_command.env("TEST_OPENAI_KEY", "secret");
    let mut deny_pty = PtySession::spawn(deny_command);
    assert!(deny_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    deny_pty.write(format!("/resume {denied_session_id}\r").as_bytes());
    assert!(deny_pty.wait_for_output(b"Permission required", Duration::from_secs(5)));
    deny_pty.write(b"d");
    assert!(deny_pty.wait_for_output(b"permission denied", Duration::from_secs(5)));
    assert!(!denied_scenario.root().join("new.txt").exists());
    deny_pty.write(b"retry after denial");
    deny_pty.write(SHIFT_ENTER);
    deny_pty.write(b"with a multiline prompt\r");
    assert!(denied_provider.wait_for_calls(2, Duration::from_secs(5)));
    assert!(
        deny_pty.wait_for_output(b"continued", Duration::from_secs(5)),
        "TUI did not render the post-denial follow-up: {}",
        String::from_utf8_lossy(&deny_pty.output())
    );
    let denied_sessions = crate::e2e_suite::support::list_engine_sessions(
        &latte_engine::EngineBuilder::new()
            .workspace_root(denied_scenario.root())
            .database_path(denied_scenario.database_path())
            .build()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        denied_sessions[0].lifecycle,
        latte_core::SessionLifecycle::Ready
    );
    assert_eq!(denied_sessions[0].turns.len(), 2);
    assert!(denied_sessions[0].transcript.entries.iter().any(|entry| {
        entry.kind == TranscriptKind::User
            && entry.text == "retry after denial\nwith a multiline prompt"
    }));
    denied_provider.assert_consumed();
    deny_pty.write(F10);
    let (status, _) = deny_pty.finish(Duration::from_secs(5));
    assert!(status.success());

    let allowed_scenario = Scenario::new();
    let allowed_provider = ScriptedProvider::start([
        write_file_reply("tui-allow-write"),
        ProviderReply::completion("done"),
    ]);
    let mut allowed_command = allowed_scenario.command(&["tui"]);
    allowed_scenario.configure_provider(
        &mut allowed_command,
        allowed_provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        "secret",
    );
    let mut allowed_pty = PtySession::spawn(allowed_command);
    assert!(allowed_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    allowed_pty.write(b"allow the write\r");
    assert!(allowed_provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(allowed_pty.wait_for_output(b"Permission required", Duration::from_secs(5)));
    allowed_pty.write(CTRL_A);
    assert!(allowed_provider.wait_for_calls(2, Duration::from_secs(5)));
    assert!(allowed_pty.wait_for_output(b"done", Duration::from_secs(5)));
    assert_eq!(
        std::fs::read_to_string(allowed_scenario.root().join("new.txt")).unwrap(),
        "created by e2e\n"
    );
    allowed_provider.assert_consumed();
    allowed_pty.write(F10);
    let (status, _) = allowed_pty.finish(Duration::from_secs(5));
    assert!(status.success());
}

#[test]
#[allow(clippy::too_many_lines)]
fn ctrl_c_cancels_the_active_process_group_before_the_second_press_exits() {
    let scenario = Scenario::new();
    let pgid_file = scenario.root().join("active-process-group");
    let shell = format!("echo $$ > {}; sleep 30 & wait", pgid_file.display());
    let provider = ScriptedProvider::start([ProviderReply::tool_call(
        "tui-cancel-process",
        "process",
        &serde_json::json!({
            "shell": shell,
            "cwd": ".",
            "env": {},
            "timeout_ms": 60_000,
            "grace_ms": 50,
            "stdout_cap": 1_024,
            "stderr_cap": 1_024
        }),
    )]);
    let mut command = scenario.command(&["tui"]);
    scenario.configure_provider(
        &mut command,
        provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        "secret",
    );
    let mut pty = PtySession::spawn(command);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    pty.write(b"start a cancellable process\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(pty.wait_for_output(b"Permission required", Duration::from_secs(5)));
    pty.write(CTRL_A);
    assert!(wait_until(Duration::from_secs(5), || {
        std::fs::read_to_string(&pgid_file).is_ok_and(|s| s.trim().parse::<i32>().is_ok())
    }));
    let pgid = std::fs::read_to_string(&pgid_file)
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();

    pty.write(CTRL_C);
    assert_process_group_gone(pgid, Duration::from_secs(5));
    assert!(pty.is_running(), "the first Ctrl+C must not exit the TUI");
    provider.assert_consumed();
    assert_eq!(provider.requests().len(), 1);

    // Crossterm suppresses duplicate Ctrl+C reports for 120 ms so one physical
    // key cannot accidentally satisfy both stages of the exit contract.
    std::thread::sleep(Duration::from_millis(130));
    assert!(pty.is_running());
    pty.write(CTRL_C);
    let (status, output) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
    let terminal = String::from_utf8_lossy(&output);
    assert!(terminal.contains("\u{1b}[?1049h"));
    assert!(terminal.contains("\u{1b}[?1049l"));
    assert!(terminal.contains("\u{1b}[<1u"));

    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    let sessions = crate::e2e_suite::support::list_engine_sessions(&engine).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0].lifecycle,
        latte_core::SessionLifecycle::ReconciliationRequired
    );
    let effect_ids = sessions[0]
        .transcript
        .entries
        .iter()
        .filter_map(|entry| {
            entry
                .payload
                .as_ref()?
                .get("descriptor")?
                .get("effect_id")?
                .as_str()
        })
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert_eq!(effect_ids.len(), 1);
    assert_eq!(
        engine.effect_status(&effect_ids[0]).unwrap(),
        latte_engine::EffectStatus::Unknown
    );
    assert_eq!(
        sessions[0]
            .transcript
            .entries
            .iter()
            .filter(|entry| {
                entry.kind == latte_core::TranscriptKind::ToolResult
                    && entry
                        .payload
                        .as_ref()
                        .and_then(|payload| payload.get("tool_call_id"))
                        .and_then(serde_json::Value::as_str)
                        == Some("tui-cancel-process")
            })
            .count(),
        0
    );
    assert!(!sessions[0].transcript.entries.iter().any(|entry| {
        entry.kind == latte_core::TranscriptKind::Assistant && entry.text == "done"
    }));

    let mut restart_command = scenario.command(&["tui"]);
    restart_command.env("TEST_OPENAI_KEY", "secret");
    let mut restarted = PtySession::spawn(restart_command);
    assert!(restarted.wait_for_output(TUI_READY, Duration::from_secs(5)));
    restarted.write(format!("/resume {}\r", sessions[0].session_id).as_bytes());
    assert!(restarted.wait_for_output(b"Reconciliation", Duration::from_secs(5)));
    restarted.write(CTRL_R);
    assert!(
        restarted.wait_for_output(b"Ctrl+A confirm failed", Duration::from_secs(5)),
        "reconciliation confirmation did not open: {}",
        String::from_utf8_lossy(&restarted.output())
    );

    let before_enter = restarted.output().len();
    restarted.write(b"\r");
    assert!(restarted.wait_for_growth(before_enter, Duration::from_secs(5)));
    assert_eq!(
        engine.effect_status(&effect_ids[0]).unwrap(),
        latte_engine::EffectStatus::Unknown
    );
    assert_eq!(
        crate::e2e_suite::support::list_engine_sessions(&engine).unwrap()[0].lifecycle,
        latte_core::SessionLifecycle::ReconciliationRequired
    );

    restarted.write(CTRL_A);
    assert!(
        wait_until(Duration::from_secs(5), || {
            engine
                .effect_status(&effect_ids[0])
                .is_ok_and(|status| status == latte_engine::EffectStatus::ObservedFailed)
                && crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
                    sessions.len() == 1
                        && sessions[0].lifecycle == latte_core::SessionLifecycle::Failed
                        && sessions[0].pending.is_none()
                })
        }),
        "unknown effect was not reconciled exactly once: {}",
        String::from_utf8_lossy(&restarted.output())
    );
    assert_eq!(provider.requests().len(), 1);
    restarted.write(F10);
    let (status, _) = restarted.finish(Duration::from_secs(5));
    assert!(status.success());
}

#[test]
fn process_timeout_reaps_the_group_and_returns_one_terminal_tool_result() {
    let scenario = Scenario::new();
    let terminal_bound = Duration::from_secs(5);
    let pgid_file = scenario.root().join("timed-out-process-group");
    let shell = format!("echo $$ > {}; exec sleep 30", pgid_file.display());
    let provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "tui-timeout-process",
            "process",
            &serde_json::json!({
                "shell": shell,
                "cwd": ".",
                "env": {},
                "timeout_ms": 100,
                "grace_ms": 50,
                "stdout_cap": 1_024,
                "stderr_cap": 1_024
            }),
        ),
        ProviderReply::completion("done"),
    ]);
    let mut command = scenario.command(&["tui"]);
    scenario.configure_provider(
        &mut command,
        provider.endpoint(),
        r#"["/bin/pwd"]"#,
        "secret",
    );
    let mut pty = PtySession::spawn(command);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    pty.write(b"run a process with a deadline\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(pty.wait_for_output(b"Permission required", Duration::from_secs(5)));
    pty.write(CTRL_A);
    assert!(wait_until(Duration::from_secs(5), || {
        std::fs::read_to_string(&pgid_file).is_ok_and(|s| s.trim().parse::<i32>().is_ok())
    }));
    let pgid = std::fs::read_to_string(&pgid_file)
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    assert!(provider.wait_for_calls(2, terminal_bound));
    assert!(pty.wait_for_output(b"done", terminal_bound));
    assert_process_group_gone(pgid, terminal_bound);
    provider.assert_consumed();
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let tool_results = requests[1].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect::<Vec<_>>();
    assert_eq!(tool_results.len(), 1);
    assert!(
        tool_results[0]["content"]
            .as_str()
            .unwrap()
            .contains("timed_out")
    );

    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    assert!(
        wait_until(terminal_bound, || has_one_durable_terminal_tool_result(
            &engine,
            "tui-timeout-process"
        )),
        "timed-out process result did not reach one durable terminal state: {}",
        String::from_utf8_lossy(&pty.output())
    );

    pty.write(F10);
    let (status, _) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
    let sessions = crate::e2e_suite::support::list_engine_sessions(&engine).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].lifecycle, latte_core::SessionLifecycle::Ready);
    assert_eq!(
        sessions[0]
            .transcript
            .entries
            .iter()
            .filter(|entry| {
                entry.kind == latte_core::TranscriptKind::ToolResult
                    && entry
                        .payload
                        .as_ref()
                        .and_then(|payload| payload.get("tool_call_id"))
                        .and_then(serde_json::Value::as_str)
                        == Some("tui-timeout-process")
            })
            .count(),
        1
    );
}

#[allow(clippy::too_many_lines)]
fn pty_screen_text(output: &[u8], rows: usize, cols: usize) -> String {
    let mut grid = vec![vec![' '; cols]; rows];
    let mut row = 0usize;
    let mut col = 0usize;
    let decoded = String::from_utf8_lossy(output);
    let mut chars = decoded.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    let private = matches!(chars.peek(), Some('?' | '>' | '<'));
                    if private {
                        let _ = chars.next();
                    }
                    let mut params = String::new();
                    let mut final_byte = '\0';
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            final_byte = c;
                            break;
                        }
                        params.push(c);
                    }
                    if private {
                        continue;
                    }
                    let nums: Vec<usize> = params
                        .split(';')
                        .map(|part| part.parse::<usize>().unwrap_or(0))
                        .collect();
                    let p1 = nums.first().copied().unwrap_or(0);
                    let p2 = nums.get(1).copied().unwrap_or(0);
                    match final_byte {
                        'H' | 'f' => {
                            row = p1.max(1).saturating_sub(1).min(rows.saturating_sub(1));
                            col = p2.max(1).saturating_sub(1).min(cols.saturating_sub(1));
                        }
                        'G' => col = p1.max(1).saturating_sub(1).min(cols.saturating_sub(1)),
                        'd' => row = p1.max(1).saturating_sub(1).min(rows.saturating_sub(1)),
                        'A' => row = row.saturating_sub(p1.max(1)),
                        'B' => row = (row + p1.max(1)).min(rows.saturating_sub(1)),
                        'C' => col = (col + p1.max(1)).min(cols.saturating_sub(1)),
                        'D' => col = col.saturating_sub(p1.max(1)),
                        'J' if p1 == 2 => {
                            for line in &mut grid {
                                line.fill(' ');
                            }
                            row = 0;
                            col = 0;
                        }
                        'K' => match p1 {
                            0 if row < rows => {
                                for cell in grid[row].iter_mut().skip(col) {
                                    *cell = ' ';
                                }
                            }
                            1 if row < rows => {
                                for cell in grid[row].iter_mut().take((col + 1).min(cols)) {
                                    *cell = ' ';
                                }
                            }
                            2 if row < rows => {
                                grid[row].fill(' ');
                            }
                            _ => {}
                        },
                        _ => {}
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                }
                _ => {
                    let _ = chars.next();
                }
            },
            '\r' => col = 0,
            '\n' => row = (row + 1).min(rows.saturating_sub(1)),
            c if c.is_control() => {}
            c => {
                if row < rows && col < cols {
                    grid[row][col] = c;
                    col += 1;
                }
            }
        }
    }
    grid.into_iter()
        .map(|line| line.into_iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn wait_for_screen_text(
    pty: &PtySession,
    rows: usize,
    cols: usize,
    needle: &str,
    timeout: Duration,
) -> bool {
    wait_until(timeout, || {
        pty_screen_text(&pty.output(), rows, cols).contains(needle)
    })
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_slash_compact_validates_availability_compacts_history_and_refreshes_context_meter() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        ProviderReply::completion(&"y".repeat(700)),
        ProviderReply::completion(&"z".repeat(700)),
        ProviderReply::completion("TUI-MANUAL-COMPACT-SUMMARY"),
    ]);
    std::fs::create_dir_all(scenario.home().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{endpoint:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}}}}}},database:{{path:".latte/latte-code.db"}},verification:{{argv:["/usr/bin/true"]}},session:{{max_request_bytes:5600,max_input_bytes:5600,reserved_output_bytes:1,context_cap_bytes:65536,provider_timeout_ms:60000,compaction:{{enabled:true,max_summary_source_bytes:8192,trigger_ratio:100}}}}}}"#,
            endpoint = provider.endpoint()
        ),
    )
    .unwrap();
    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "tui-compact-secret");
    let mut pty = PtySession::spawn(command);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Describe an outcome",
        Duration::from_secs(5)
    ));

    // 1. In SessionDraft, `/compact extra` rejects forbidden arguments and preserves composer.
    pty.write(b"/compact extra\r");
    assert!(
        wait_for_screen_text(
            &pty,
            40,
            120,
            "/compact does not accept arguments",
            Duration::from_secs(5)
        ),
        "expected /compact argument validation error:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );
    assert_eq!(provider.requests().len(), 0);
    pty.write(&[0x7f; 20]);

    // 2. In SessionDraft, `/compact` reports disabled reason without calling the provider.
    pty.write(b"/compact\r");
    assert!(
        wait_for_screen_text(
            &pty,
            40,
            120,
            "This command requires an open saved session",
            Duration::from_secs(5)
        ),
        "expected /compact disabled reason:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );
    assert_eq!(provider.requests().len(), 0);
    pty.write(&[0x7f; 12]);

    // 3. Complete turn 1; single-segment `/compact` reports `nothing to compact`.
    pty.write(b"first compactable turn\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
            sessions.len() == 1 && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
        })
    }));
    pty.write(b"/compact\r");
    assert!(
        wait_for_screen_text(&pty, 40, 120, "nothing to compact", Duration::from_secs(5)),
        "single-segment compact did not report nothing to compact:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );
    assert_eq!(provider.requests().len(), 1);

    // 4. Complete turn 2 so an older segment becomes compressible, then run `/compact`.
    pty.write(b"second turn before manual compact\r");
    assert!(provider.wait_for_calls(2, Duration::from_secs(5)));
    assert!(wait_until(Duration::from_secs(5), || {
        crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
            sessions.len() == 1
                && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
                && sessions[0].turns.len() == 2
                && sessions[0].turns[1].status == latte_core::SessionTurnStatus::Completed
        })
    }));
    pty.write(b"/compact\r");
    assert!(provider.wait_for_calls(3, Duration::from_secs(5)));
    assert!(
        wait_for_screen_text(&pty, 40, 120, "compacted history", Duration::from_secs(5)),
        "productive /compact did not render notice:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );
    assert!(
        wait_for_screen_text(
            &pty,
            40,
            120,
            "TUI-MANUAL-COMPACT-SUMMARY",
            Duration::from_secs(5)
        ),
        "productive /compact did not refresh summary card into transcript:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );
    assert!(wait_until(Duration::from_secs(5), || {
        crate::e2e_suite::support::list_engine_sessions(&engine).is_ok_and(|sessions| {
            sessions[0]
                .transcript
                .entries
                .iter()
                .any(|entry| entry.kind == TranscriptKind::CompactSummary)
        })
    }));

    // 5. Repeating `/compact` is idempotent and spends zero extra provider calls.
    pty.write(b"/compact\r");
    assert!(
        wait_for_screen_text(&pty, 40, 120, "nothing to compact", Duration::from_secs(5)),
        "repeat /compact did not report nothing to compact:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );
    provider.assert_consumed();

    pty.write(F10);
    let (status, _) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_slash_cancel_and_batch4_permission_outcomes_preserve_session_safety() {
    let cancel_scenario = Scenario::new();
    let cancel_provider = ScriptedProvider::start([
        ProviderReply::error(503, "busy").header("retry-after", "5"),
        ProviderReply::completion("unreachable-after-cancel"),
    ]);
    cancel_scenario.write_config_with_provider_fields(
        cancel_provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        ".latte/latte-code.db",
        ",max_attempts:3",
    );
    let mut cancel_command = cancel_scenario.command(&["tui"]);
    cancel_command.env("TEST_OPENAI_KEY", "tui-cancel-secret");
    let mut pty = PtySession::spawn(cancel_command);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Describe an outcome",
        Duration::from_secs(5)
    ));

    // 1. `/cancel extra` and idle `/cancel` reject locally and preserve composer.
    pty.write(b"/cancel extra\r");
    assert!(
        wait_for_screen_text(
            &pty,
            40,
            120,
            "/cancel does not accept arguments",
            Duration::from_secs(5)
        ),
        "expected /cancel argument validation error:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );
    pty.write(&[0x7f; 20]);

    pty.write(b"/cancel\r");
    assert!(
        wait_for_screen_text(
            &pty,
            40,
            120,
            "No active turn to cancel",
            Duration::from_secs(5)
        ),
        "expected /cancel disabled reason:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );
    pty.write(&[0x7f; 12]);
    assert_eq!(cancel_provider.requests().len(), 0);

    // 2. Start a running turn, wait until TUI renders Running, verify `/compact`
    //    is disabled while running, then `/cancel` interrupts the turn without
    //    exiting the TUI or arming Ctrl+C exit.
    pty.write(b"slow turn for slash cancel\r");
    assert!(cancel_provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(
        wait_for_screen_text(&pty, 40, 120, "Running · mock", Duration::from_secs(5)),
        "TUI never rendered Running state:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );

    pty.write(b"/compact\r");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Compact requires an idle Ready session",
        Duration::from_secs(5)
    ));
    pty.write(&[0x7f; 12]);

    let cancel_engine = latte_engine::EngineBuilder::new()
        .workspace_root(cancel_scenario.root())
        .database_path(cancel_scenario.database_path())
        .build()
        .unwrap();
    pty.write(b"/cancel\r");
    assert!(
        wait_until(Duration::from_secs(5), || {
            crate::e2e_suite::support::list_engine_sessions(&cancel_engine).is_ok_and(|sessions| {
                sessions.len() == 1
                    && sessions[0].lifecycle == latte_core::SessionLifecycle::Interrupted
                    && sessions[0].turns[0].status == latte_core::SessionTurnStatus::Interrupted
            })
        }),
        "slash /cancel did not interrupt active turn:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );
    assert!(pty.is_running());

    // Proves `/cancel` did NOT arm `ctrl_c_exit_armed_until`: a single Ctrl+C
    // now arms exit confirmation instead of quitting the TUI.
    pty.write(CTRL_C);
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Ctrl+C again to exit",
        Duration::from_secs(5)
    ));
    assert!(pty.is_running());
    pty.write(F10);
    let (cancel_status, _) = pty.finish(Duration::from_secs(5));
    assert!(cancel_status.success());

    // 3. Batch 4 outcomes: trigger `WaitingPermission`, verify Enter does not
    //    approve, deny with `d` -> `Permission denied · ready`, then follow up
    //    and cancel waiting permission with Ctrl+C -> `Cancelled`.
    let perm_scenario = Scenario::new();
    let perm_provider = ScriptedProvider::start([
        write_file_reply("batch4-deny-write"),
        write_file_reply("batch4-cancel-write"),
    ]);
    let mut perm_command = perm_scenario.command(&["tui"]);
    perm_scenario.configure_provider(
        &mut perm_command,
        perm_provider.endpoint(),
        r#"["/usr/bin/true"]"#,
        "tui-perm-secret",
    );
    let mut perm_pty = PtySession::spawn(perm_command);
    assert!(perm_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &perm_pty,
        40,
        120,
        "Describe an outcome",
        Duration::from_secs(5)
    ));

    perm_pty.write(b"propose write to deny\r");
    assert!(perm_provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &perm_pty,
        40,
        120,
        "Permission required",
        Duration::from_secs(5)
    ));
    perm_pty.write(ENTER);
    assert!(!perm_scenario.root().join("new.txt").exists());
    perm_pty.write(b"d");
    assert!(
        wait_for_screen_text(
            &perm_pty,
            40,
            120,
            "Permission denied · ready",
            Duration::from_secs(5)
        ),
        "expected distinct Permission denied · ready label:\n{}",
        pty_screen_text(&perm_pty.output(), 40, 120)
    );
    assert!(!perm_scenario.root().join("new.txt").exists());
    let perm_engine = latte_engine::EngineBuilder::new()
        .workspace_root(perm_scenario.root())
        .database_path(perm_scenario.database_path())
        .build()
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        crate::e2e_suite::support::list_engine_sessions(&perm_engine).is_ok_and(|sessions| {
            sessions.len() == 1
                && sessions[0].lifecycle == latte_core::SessionLifecycle::Ready
                && sessions[0].turns.len() == 1
                && sessions[0].turns[0].failure_code
                    == Some(latte_core::FailureCode::PermissionDenied)
        })
    }));

    // 4. Follow up on the same ready session, park on permission again, and
    //    cancel via Ctrl+C — verifying distinct `Cancelled` outcome.
    perm_pty.write(b"propose write to cancel\r");
    assert!(perm_provider.wait_for_calls(2, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &perm_pty,
        40,
        120,
        "Permission required",
        Duration::from_secs(5)
    ));
    perm_pty.write(CTRL_C);
    assert!(wait_until(Duration::from_secs(5), || {
        crate::e2e_suite::support::list_engine_sessions(&perm_engine).is_ok_and(|sessions| {
            sessions.len() == 1
                && sessions[0].lifecycle == latte_core::SessionLifecycle::Failed
                && sessions[0].turns.len() == 2
                && sessions[0].turns[1].failure_code == Some(latte_core::FailureCode::Cancelled)
        })
    }));
    assert!(wait_for_screen_text(
        &perm_pty,
        40,
        120,
        "Cancelled",
        Duration::from_secs(5)
    ));
    assert!(!perm_scenario.root().join("new.txt").exists());
    perm_provider.assert_consumed();

    perm_pty.write(F10);
    let (perm_status, _) = perm_pty.finish(Duration::from_secs(5));
    assert!(perm_status.success());
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_supports_cursor_editing_ctrl_j_newline_and_permission_mode_switching() {
    let scenario = Scenario::new();
    std::fs::write(scenario.root().join("diff_target.txt"), "old_line\nkeep\n").unwrap();
    let provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "read-diff-1",
            "read_file",
            &serde_json::json!({"path": "diff_target.txt"}),
        ),
        ProviderReply::tool_call(
            "ask-edit-1",
            "edit_file",
            &serde_json::json!({
                "path": "diff_target.txt",
                "before": "old_line",
                "after": "new_line"
            }),
        ),
        ProviderReply::completion("diff approved and switched to auto"),
        ProviderReply::tool_call(
            "auto-write-2",
            "write_file",
            &serde_json::json!({"path": "auto_created.txt", "content": "written without second prompt\n"}),
        ),
        ProviderReply::completion("auto-edit write completed"),
    ]);
    std::fs::create_dir_all(scenario.home().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}}}}}}}}"#,
            provider.endpoint()
        ),
    )
    .unwrap();
    let mut command = scenario.command(&["tui", "--permission-mode", "auto-edit"]);
    command
        .env("TEST_OPENAI_KEY", "tui-mode-secret")
        .env("LATTE_TUI_MOUSE_CAPTURE", "1");
    let mut pty = PtySession::spawn(command);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Auto-edit",
        Duration::from_secs(5)
    ));

    // Exercise Shift+Tab (`\x1b[Z`) mode cycling (`Auto-edit -> Full-auto -> Ask`),
    // `/mode` no-arg cycling (`Ask -> Auto-edit`), `/mode bogus` error, and `/mode ask`.
    pty.write(b"\x1b[Z");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Full-auto mode",
        Duration::from_secs(5)
    ));
    pty.write(b"\x1b[Z");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Ask mode",
        Duration::from_secs(5)
    ));
    pty.write(b"/mode\r");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Permission mode set to Auto-edit mode",
        Duration::from_secs(5)
    ));
    pty.write(b"/mode bogus\r");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Unknown permission mode",
        Duration::from_secs(5)
    ));
    // Clear `/mode bogus` via Ctrl+U (`\x15`), then set `/mode ask`.
    pty.write(b"\x15/mode ask\r");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Permission mode set to Ask mode",
        Duration::from_secs(5)
    ));

    // Exercise cursor navigation: Home (`\x1b[H`), End (`\x1b[F`), Delete (`\x1b[3~`),
    // Ctrl+W (`\x17`), Up (`\x1b[A`), Down (`\x1b[B`), Left (`\x1b[D`), Right (`\x1b[C`), Ctrl+J (`\n`).
    pty.write(b"xac\x1b[H\x1b[3~\x1b[F\x1b[Db\x1b[C\nline2 extra\x17\x1b[A\x1b[B\r");
    assert!(provider.wait_for_calls(2, Duration::from_secs(5)));
    // Wait for `edit_file` permission card with unified diff preview (`- old_line` / `+ new_line`),
    // then press `a` to approve AND switch the live session to Auto-edit mode over HTTP!
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "- old_line",
        Duration::from_secs(5)
    ));
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "+ new_line",
        Duration::from_secs(5)
    ));
    pty.write(b"a");
    assert!(provider.wait_for_calls(3, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "diff approved and switched to auto",
        Duration::from_secs(5)
    ));

    // Exercise Up/Down prompt history recall + PageUp/PageDown scrolling, then submit follow-up
    // (which now runs in Auto-edit mode without asking permission!).
    pty.write(b"\x1b[5~\x1b[6~\x1b[A\x1b[Bfollow up write\r");
    assert!(provider.wait_for_calls(5, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "auto-edit write completed",
        Duration::from_secs(5)
    ));
    assert_eq!(
        std::fs::read_to_string(scenario.root().join("diff_target.txt")).unwrap(),
        "new_line\nkeep\n"
    );
    assert_eq!(
        std::fs::read_to_string(scenario.root().join("auto_created.txt")).unwrap(),
        "written without second prompt\n"
    );
    let requests = provider.requests();
    let first_req = serde_json::to_string(&requests[0].body).unwrap();
    assert!(
        first_req.contains("abc\\nline2"),
        "expected cursor-edited multiline prompt in {first_req}"
    );

    pty.write(F10);
    let (status, raw_out) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
    let terminal = String::from_utf8_lossy(&raw_out);
    assert!(
        terminal.contains("\u{1b}[?1000h") && terminal.contains("\u{1b}[?1000l"),
        "LATTE_TUI_MOUSE_CAPTURE=1 enables and restores mouse capture cleanly"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_switching_sessions_synchronizes_authoritative_permission_mode_per_session() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        // Session alpha initial prompt -> Ready.
        ProviderReply::completion("alpha initial ready"),
        // Session beta initial prompt -> Ready.
        ProviderReply::completion("beta initial ready"),
        // Session alpha follow-up after switching back from beta (must still be Full-auto!).
        ProviderReply::tool_call(
            "alpha-auto-write",
            "write_file",
            &serde_json::json!({
                "path": "alpha_auto.txt",
                "content": "alpha stayed full-auto\n",
                "create_intent": true
            }),
        ),
        ProviderReply::completion("alpha follow-up completed without asking"),
        // Session beta follow-up after switching back from alpha (must still be Ask and park!).
        ProviderReply::tool_call(
            "beta-ask-write",
            "write_file",
            &serde_json::json!({
                "path": "beta_blocked.txt",
                "content": "must ask\n",
                "create_intent": true
            }),
        ),
    ]);
    let endpoint = provider.endpoint();
    std::fs::create_dir_all(scenario.home().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{endpoint:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}}}}}}}}"#
        ),
    )
    .unwrap();

    let mut command = scenario.command(&["tui"]);
    command.env("TEST_OPENAI_KEY", "tui-mode-secret");
    let mut pty = PtySession::spawn(command);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Ask",
        Duration::from_secs(5)
    ));

    // 1. Set draft to Full-auto, create session `alpha`, and rename it.
    pty.write(b"/mode auto\r");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Full-auto",
        Duration::from_secs(5)
    ));
    pty.write(b"start alpha\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "alpha initial ready",
        Duration::from_secs(5)
    ));
    pty.write(b"/rename alpha\r");
    assert!(wait_until(Duration::from_secs(5), || {
        Connection::open(scenario.database_path())
            .ok()
            .and_then(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM sessions WHERE title='alpha'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .ok()
            })
            == Some(1)
    }));

    // 2. Open `/new`, switch to `/mode ask`, create session `beta`, and rename it.
    pty.write(b"/new\r");
    pty.write(b"/mode ask\r");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Permission mode set to Ask mode",
        Duration::from_secs(5)
    ));
    pty.write(b"start beta\r");
    assert!(provider.wait_for_calls(2, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "beta initial ready",
        Duration::from_secs(5)
    ));
    pty.write(b"/rename beta\r");
    assert!(wait_until(Duration::from_secs(5), || {
        Connection::open(scenario.database_path())
            .ok()
            .and_then(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM sessions WHERE title='beta'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .ok()
            })
            == Some(1)
    }));

    // 3. Switch back to `alpha` via `/resume alpha` -> status bar MUST show `Full-auto`, NOT `Ask` (#11)!
    pty.write(b"/resume alpha\r");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Full-auto",
        Duration::from_secs(5)
    ));
    pty.write(b"alpha write now\r");
    assert!(provider.wait_for_calls(4, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "alpha follow-up completed without asking",
        Duration::from_secs(5)
    ));
    assert_eq!(
        std::fs::read_to_string(scenario.root().join("alpha_auto.txt")).unwrap(),
        "alpha stayed full-auto\n"
    );

    // 4. Switch back to `beta` via `/resume beta` -> status bar MUST show `Ask`, and write_file MUST park!
    pty.write(b"/resume beta\r");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "beta initial ready",
        Duration::from_secs(5)
    ));
    pty.write(b"beta write now\r");
    assert!(provider.wait_for_calls(5, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Permission required",
        Duration::from_secs(5)
    ));
    // Deny with `n` once `Permission required` has been rendered (`FrameRendered` guard).
    pty.write(b"n");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Permission denied",
        Duration::from_secs(5)
    ));
    assert!(!scenario.root().join("beta_blocked.txt").exists());

    pty.write(F10);
    let (status, _) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_command_palette_slash_tab_draft_model_start_and_unconfigured_submission() {
    // 0. Invalid `tui` CLI flags fail closed with usage exit code 2.
    let bad_flag_scenario = Scenario::new();
    for bad_args in [
        &["tui", "--permission-mode"][..],
        &["tui", "--permission-mode", "bogus"][..],
        &["tui", "--unexpected-flag"][..],
    ] {
        let out = bad_flag_scenario.output(bad_args, |_| {});
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected usage error for {bad_args:?}"
        );
    }

    // 1. Unconfigured TUI inside `~/workspace-under-home` (`workspace_display_path` `~/...` branch):
    //    renders `Not configured` and refuses draft submission / `/model` picker cleanly.
    let unconfigured = Scenario::new();
    let canon_home = unconfigured.home().canonicalize().unwrap();
    let home_sub_ws = canon_home.join("workspace-under-home");
    std::fs::create_dir_all(home_sub_ws.join(".git")).unwrap();
    let mut unconf_cmd = unconfigured.command(&["tui"]);
    unconf_cmd
        .env("HOME", &canon_home)
        .current_dir(&home_sub_ws);
    let mut unconf_pty = PtySession::spawn(unconf_cmd);
    assert!(unconf_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &unconf_pty,
        40,
        120,
        "~/workspace-under-home",
        Duration::from_secs(5)
    ));
    assert!(wait_for_screen_text(
        &unconf_pty,
        40,
        120,
        "Not configured",
        Duration::from_secs(5)
    ));
    unconf_pty.write(b"/model\rhello without config\r");
    assert!(wait_for_screen_text(
        &unconf_pty,
        40,
        120,
        "Provider setup required",
        Duration::from_secs(5)
    ));
    unconf_pty.write(F10);
    assert!(unconf_pty.finish(Duration::from_secs(5)).0.success());

    // 2. Configured TUI with two models (`main/mock` default, `main/alt` secondary)
    //    and `/usr/bin/true` verification: exercises slash Tab completion, Command
    //    Palette disabled & required-argument branches, draft `/model` selection
    //    (`SessionUiAction::StartWithModel`), and verified `TranscriptKind::Completion` rendering.
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "alt-write",
            "write_file",
            &serde_json::json!({
                "path": "alt_verified.txt",
                "content": "created by alt model\n",
                "create_intent": true
            }),
        ),
        ProviderReply::completion("alt verified completion card"),
    ]);
    let endpoint = provider.endpoint();
    std::fs::create_dir_all(scenario.home().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{
                version: 1,
                default_model: "main/mock",
                providers: {{
                    main: {{
                        type: "openai-chat",
                        models: ["mock", "alt"],
                        endpoint: {endpoint:?},
                        api_key: {{ source: "env", name: "TEST_OPENAI_KEY" }}
                    }}
                }},
                verification: {{ argv: ["/usr/bin/true"] }}
            }}"#
        ),
    )
    .unwrap();

    let mut command = scenario.command(&["tui", "--auto"]);
    command.env("TEST_OPENAI_KEY", "tui-alt-secret");
    let mut pty = PtySession::spawn(command);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));

    // On Draft: Command Palette (`Ctrl+P` = `\x1b[112;5u`) -> navigate 7x `j` to `Rename` (Disabled on draft) + Enter!
    let before_draft_palette = pty.output().len();
    pty.write(b"\x1b[112;5u");
    assert!(pty.wait_for_growth(before_draft_palette, Duration::from_secs(5)));
    pty.write(b"jjjjjjj\x1b[13u");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "open saved session",
        Duration::from_secs(5)
    ));

    // Slash popup Tab completion: `/mo` + Tab completes `/model`, then Enter opens the model picker;
    // Down (`\x1b[B`) + Enter selects `main/alt` on the draft session!
    pty.write(b"/mo\t\r");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "alt",
        Duration::from_secs(5)
    ));
    pty.write(b"\x1b[B\r");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "New sessions will use main/alt",
        Duration::from_secs(5)
    ));

    // Submit prompt on draft -> dispatches `SessionUiAction::StartWithModel` (`main/alt`),
    // writes `alt_verified.txt` in Full-auto mode, passes `/usr/bin/true` verification,
    // and renders `TranscriptKind::Completion`!
    pty.write(b"ship with alt\r");
    assert!(provider.wait_for_calls(2, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "alt verified completion card",
        Duration::from_secs(5)
    ));
    assert_eq!(provider.requests()[0].body["model"], "alt");
    assert_eq!(
        std::fs::read_to_string(scenario.root().join("alt_verified.txt")).unwrap(),
        "created by alt model\n"
    );

    // Wait until post-mutation verification (`/usr/bin/true`) finishes and renders the
    // final `VERIFIED` handoff block, then close `pty` cleanly.
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "VERIFIED",
        Duration::from_secs(5)
    ));
    pty.write(F10);
    let (status, _) = pty.finish(Duration::from_secs(5));
    assert!(status.success());

    // 3. Reopen in a fresh TUI (zero background SSE mutations in flight), open the saved
    //    session, then open Command Palette (`Ctrl+P`) and select index 7 (`Rename`,
    //    `ArgumentPolicy::Required`) -> renders `/rename requires an argument`!
    let mut pty2 = PtySession::spawn(scenario.command(&["tui"]));
    assert!(pty2.wait_for_output(TUI_READY, Duration::from_secs(5)));
    pty2.write(b"/sessions\r");
    assert!(wait_for_screen_text(
        &pty2,
        40,
        120,
        "ship with alt",
        Duration::from_secs(5)
    ));
    pty2.write(b"\x1b[13u");
    assert!(wait_for_screen_text(
        &pty2,
        40,
        120,
        "VERIFIED",
        Duration::from_secs(5)
    ));
    pty2.write(b"\x1b[112;5u");
    assert!(wait_for_screen_text(
        &pty2,
        40,
        120,
        "Rename the current session",
        Duration::from_secs(5)
    ));
    pty2.write(b"jjjjjjj\x1b[13u");
    assert!(
        wait_for_screen_text(
            &pty2,
            40,
            120,
            "/rename requires an argument",
            Duration::from_secs(5)
        ),
        "expected `/rename requires an argument` on screen, got:\n{}",
        pty_screen_text(&pty2.output(), 40, 120)
    );

    pty2.write(F10);
    let (status2, _) = pty2.finish(Duration::from_secs(5));
    assert!(status2.success());
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_compacted_projection_live_permission_mode_multiline_editor_and_sigint() {
    let scenario = Scenario::new();
    std::fs::write(scenario.root().join("doc.txt"), "D".repeat(2400)).unwrap();
    let provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "t_read",
            "read_file",
            &serde_json::json!({"path": "doc.txt"}),
        ),
        ProviderReply::completion("first turn read doc"),
        ProviderReply::completion("second turn retained"),
        ProviderReply::completion("third turn retained"),
        ProviderReply::completion("compacted summary card text"),
        ProviderReply::completion("post-fork turn answer"),
        // Blank reply for TUI `/compact` on the forked session -> `CompactionError`!
        ProviderReply::completion("   "),
    ]);
    let endpoint = provider.endpoint();
    std::fs::create_dir_all(scenario.home().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{
                version: 1,
                default_model: "main/mock",
                providers: {{
                    main: {{
                        type: "openai-chat",
                        models: ["mock"],
                        endpoint: {endpoint:?},
                        api_key: {{ source: "env", name: "TEST_OPENAI_KEY" }}
                    }}
                }},
                session: {{
                    max_request_bytes: 14000,
                    max_input_bytes: 12000,
                    reserved_output_bytes: 2000,
                    context_cap_bytes: 256,
                    compaction: {{
                        enabled: true,
                        mode: "elide_then_summarize",
                        max_summary_source_bytes: 32000,
                        retain_ratio: 1
                    }}
                }}
            }}"#
        ),
    )
    .unwrap();

    // 1. Seed a session via final binary: Turn 1 reads `doc.txt`, Turn 2 adds a second segment,
    //    manual `compact` #1 appends `tool_result_elision`, Turn 3 adds retained tail, and manual
    //    `compact` #2 appends `compact_summary` with `retain_from_sequence` (exercising
    //    `session_transcript_projection` `storage.rs:6938..6985` when TUI lists/opens sessions!).
    let r1 = scenario.output(&["--json", "run", "seed compacted session"], |cmd| {
        cmd.env("TEST_OPENAI_KEY", "tui-compact-key");
    });
    assert!(r1.status.success());
    let sid = serde_json::from_slice::<serde_json::Value>(&r1.stdout).unwrap()["data"]["session"]
        ["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let r2 = scenario.output(&["--json", "resume", &sid, "second segment"], |cmd| {
        cmd.env("TEST_OPENAI_KEY", "tui-compact-key");
    });
    assert!(r2.status.success());

    let c1 = scenario.output(&["compact", &sid], |cmd| {
        cmd.env("TEST_OPENAI_KEY", "tui-compact-key");
    });
    assert!(c1.status.success());

    let r3_prompt = format!("third-retained-{}", "t".repeat(300));
    let r3 = scenario.output(&["--json", "resume", &sid, &r3_prompt], |cmd| {
        cmd.env("TEST_OPENAI_KEY", "tui-compact-key");
    });
    assert!(r3.status.success());

    // Switch mode to `summarize` for the second manual compact so a `compact_summary` card
    // with `retain_from_sequence` is persisted alongside the earlier `tool_result_elision` card.
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{
                version: 1,
                default_model: "main/mock",
                providers: {{
                    main: {{
                        type: "openai-chat",
                        models: ["mock"],
                        endpoint: {endpoint:?},
                        api_key: {{ source: "env", name: "TEST_OPENAI_KEY" }}
                    }}
                }},
                session: {{
                    max_request_bytes: 14000,
                    max_input_bytes: 12000,
                    reserved_output_bytes: 2000,
                    context_cap_bytes: 256,
                    compaction: {{
                        enabled: true,
                        mode: "summarize",
                        max_summary_source_bytes: 32000,
                        retain_ratio: 1
                    }}
                }}
            }}"#
        ),
    )
    .unwrap();
    let c2 = scenario.output(&["compact", &sid], |cmd| {
        cmd.env("TEST_OPENAI_KEY", "tui-compact-key");
    });
    assert!(c2.status.success());
    let c2_stdout = String::from_utf8_lossy(&c2.stdout);
    assert!(
        c2_stdout.contains("summarized older history"),
        "expected Tier::Summarized in c2 output, got: {c2_stdout}"
    );
    // Seed `conversation_outbox` with the `compact_summary` card before running `context` so
    // `Storage::session_snapshot_projection_v2` -> `session_transcript_projection`
    // (`storage.rs:6938..6985`) executes over SQLite outbox rows, and append a `completion`
    // transcript card so opening the session in TUI renders `TranscriptKind::Completion`
    // (`tui/session.rs:4568..4580`).
    {
        let jsonl_path = scenario.session_files().remove(0);
        let raw_jsonl = std::fs::read_to_string(&jsonl_path).unwrap();
        let entries: Vec<serde_json::Value> = raw_jsonl
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let summary_record = entries
            .iter()
            .rev()
            .find(|v| v["kind"] == "compact_summary")
            .unwrap()
            .clone();
        let max_seq = entries
            .iter()
            .filter_map(|v| v["seq"].as_u64())
            .max()
            .unwrap();
        let mut completion_record = entries.last().unwrap().clone();
        completion_record["entry_id"] = serde_json::json!("01900000-0000-7000-8000-0000000000c9");
        completion_record["seq"] = serde_json::json!(max_seq + 1);
        completion_record["kind"] = serde_json::json!("completion");
        completion_record["source_key"] = serde_json::json!("e2e-completion-card");
        completion_record["content"] =
            serde_json::json!("verified completion line one\nverified completion line two");
        completion_record["payload"] = serde_json::Value::Null;
        std::fs::write(
            &jsonl_path,
            format!(
                "{raw_jsonl}{}\n",
                serde_json::to_string(&completion_record).unwrap()
            ),
        )
        .unwrap();

        let summary_outbox_entry = serde_json::json!({
            "entry_id": summary_record["entry_id"],
            "sequence": summary_record["seq"],
            "turn_id": summary_record["turn_id"],
            "kind": "compact_summary",
            "text": summary_record["content"],
            "payload": summary_record["payload"],
            "source_key": summary_record["source_key"],
            "created_at_ms": summary_record["created_at_ms"],
        });
        let completion_outbox_entry = serde_json::json!({
            "entry_id": completion_record["entry_id"],
            "sequence": completion_record["seq"],
            "turn_id": completion_record["turn_id"],
            "kind": "completion",
            "text": completion_record["content"],
            "payload": serde_json::Value::Null,
            "source_key": completion_record["source_key"],
            "created_at_ms": completion_record["created_at_ms"],
        });
        let conn = Connection::open(scenario.database_path()).unwrap();
        let _ = conn.busy_timeout(Duration::from_secs(5));
        conn.execute(
            "INSERT INTO conversation_outbox(session_id,seq,entry_id,turn_id,kind,source_key,entry_json,created_at_ms) \
             VALUES(?1,?2,?3,NULL,'compact_summary',?4,?5,1)",
            rusqlite::params![
                &sid,
                i64::try_from(summary_record["seq"].as_u64().unwrap()).unwrap(),
                summary_record["entry_id"].as_str().unwrap(),
                summary_record["source_key"].as_str().unwrap(),
                serde_json::to_string(&summary_outbox_entry).unwrap(),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_outbox(session_id,seq,entry_id,turn_id,kind,source_key,entry_json,created_at_ms) \
             VALUES(?1,?2,?3,?4,'completion',?5,?6,2)",
            rusqlite::params![
                &sid,
                i64::try_from(completion_record["seq"].as_u64().unwrap()).unwrap(),
                completion_record["entry_id"].as_str().unwrap(),
                completion_record["turn_id"].as_str(),
                completion_record["source_key"].as_str().unwrap(),
                serde_json::to_string(&completion_outbox_entry).unwrap(),
            ],
        )
        .unwrap();
    }
    let ctx_projected = scenario.output(&["--json", "context", &sid], |cmd| {
        cmd.env("TEST_OPENAI_KEY", "tui-compact-key");
    });
    assert!(ctx_projected.status.success());

    let listed_projected = scenario.output(&["--json", "list"], |_| {});
    assert!(listed_projected.status.success());
    assert!(
        String::from_utf8_lossy(&listed_projected.stdout).contains("compacted summary card text")
    );

    // 2. Spawn `latte-code tui --permission-mode auto-edit` (`lib.rs:832..841`) with mouse capture
    //    enabled (`tui/lib.rs:165..166`) and open the session via `/resume seed compacted session`!
    let mut cmd = scenario.command(&["tui", "--permission-mode", "auto-edit"]);
    cmd.env("TEST_OPENAI_KEY", "tui-compact-key");
    cmd.env("LATTE_TUI_MOUSE_CAPTURE", "1");
    let mut pty = PtySession::spawn(cmd);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Describe an outcome",
        Duration::from_secs(5)
    ));

    pty.write(b"/resume seed compacted session\r");
    assert!(
        wait_for_screen_text(
            &pty,
            40,
            120,
            "compacted summary card text",
            Duration::from_secs(5)
        ),
        "expected Compacted summary card in TUI:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );

    // Slash popup Enter on an argument-required command (`/rename` without argument)
    // sets `/rename requires an argument` (`tui/session.rs:1401..1405`), then `Ctrl+U` clears!
    pty.write(b"/rename\r");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "/rename requires an argument",
        Duration::from_secs(5)
    ));
    let before_clear_rename = pty.output().len();
    pty.write(b"\x1b[117;5u");
    assert!(pty.wait_for_growth(before_clear_rename, Duration::from_secs(5)));

    // 3. `/mode auto` (`PermissionModeCompleted`), plus a new turn followed by `/compact`
    //    failing on a blank summary (`CompactionError`).
    pty.write(b"/mode auto\r");
    assert!(
        wait_for_screen_text(&pty, 40, 120, "Full-auto", Duration::from_secs(5)),
        "expected Full-auto mode on open session:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );

    let post_fork_prompt = format!("post-fork-{}\r", "f".repeat(250));
    pty.write(post_fork_prompt.as_bytes());
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "post-fork turn answer",
        Duration::from_secs(5)
    ));
    pty.write(b"/compact\r");
    assert!(provider.wait_for_calls(7, Duration::from_secs(5)));
    provider.assert_consumed();

    // 4. Exercise multiline composer navigation & editing (`Up`, `Down`, `Home`, `End`,
    //    `Delete`, `Ctrl+A`, `Ctrl+D`, `Ctrl+E`, `Ctrl+W`, `Ctrl+U`).
    pty.write(b"first-line");
    pty.write(SHIFT_ENTER);
    pty.write(b"second word");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "second word",
        Duration::from_secs(5)
    ));
    let before_nav = pty.output().len();
    pty.write(
        b"\x1b[<64;10;10M\x1b[<65;10;10M\x1b[A\x1b[B\x1b[H\x1b[3~\x1b[F\x1b[97;5u\x1b[100;5u\x1b[101;5u\x1b[119;5u\x1b[117;5u\x1b[127u\x1b[117;5u",
    );
    assert!(pty.wait_for_growth(before_nav, Duration::from_secs(5)));

    // Install a conditional trigger rejecting ONLY `auto_edit` while allowing `full_auto`
    // and `ask`: rapid `/mode auto-edit` (fails) followed immediately by `/mode full-auto`
    // (succeeds) must keep `Full-auto` without stale failure rollback, while a standalone
    // `/mode auto-edit` failure surfaces `PermissionModeError`!
    {
        let conn = Connection::open(scenario.database_path()).unwrap();
        let _ = conn.busy_timeout(Duration::from_secs(5));
        conn.execute_batch(&format!(
            "CREATE TRIGGER block_perm_mode BEFORE UPDATE OF permission_mode ON sessions \
             WHEN NEW.session_id = '{sid}' AND NEW.permission_mode = 'auto_edit' \
             BEGIN SELECT RAISE(ABORT, 'mode locked'); END;"
        ))
        .unwrap();
    }
    pty.write(b"/mode ask\r");
    assert!(wait_for_screen_text(
        &pty,
        40,
        120,
        "Ask",
        Duration::from_secs(5)
    ));
    pty.write(b"/mode auto-edit\r/mode full-auto\r");
    assert!(
        wait_for_screen_text(&pty, 40, 120, "Full-auto", Duration::from_secs(5)),
        "newer /mode full-auto must win over failed /mode auto-edit:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );
    pty.write(b"/mode auto-edit\r");
    assert!(
        wait_for_screen_text(
            &pty,
            40,
            120,
            "Permission mode rejected",
            Duration::from_secs(5)
        ),
        "expected PermissionModeError notice:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );

    // 5. Deliver OS `SIGINT` signals: once composer clears and `again to exit` is armed,
    //    one more `SIGINT` exits 0 via `tui/session.rs:5946..5948`!
    for _ in 0..10 {
        if pty_screen_text(&pty.output(), 40, 120).contains("again to exit") {
            break;
        }
        pty.send_sigint();
        std::thread::sleep(Duration::from_millis(120));
    }
    assert!(
        wait_for_screen_text(&pty, 40, 120, "again to exit", Duration::from_secs(5)),
        "expected Ctrl+C exit arm prompt:\n{}",
        pty_screen_text(&pty.output(), 40, 120)
    );
    pty.send_sigint();
    let (status, _) = pty.finish(Duration::from_secs(5));
    assert!(status.success());
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_constrained_implicit_entry_sequenced_mode_and_large_permission_diff() {
    // 1. Implicit TUI entrypoint (`latte-code` with zero args in a constrained `80x16` PTY)
    //    without a configured `default_model`: renders constrained welcome header, exercises
    //    disabled slash notices (`/compact`, `/cancel`, `/sessions --bad`), multiline `Up`/`Down`
    //    cursor movement in `apply_editor_key`, and unconfigured `Start` submission error!
    let uncfg = Scenario::new();
    std::fs::create_dir_all(uncfg.home().join(".latte")).unwrap();
    std::fs::write(uncfg.home().join(".latte/latte-code.jsonc"), r"{version:1}").unwrap();
    let mut uncfg_pty = PtySession::spawn_with_size(uncfg.command(&[]), 16, 80);
    assert!(uncfg_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &uncfg_pty,
        16,
        80,
        "directory:",
        Duration::from_secs(5)
    ));

    uncfg_pty.write(b"/compact\r");
    assert!(wait_for_screen_text(
        &uncfg_pty,
        16,
        80,
        "requires an open saved session",
        Duration::from_secs(5)
    ));
    uncfg_pty.write(b"\x1b[117;5u/cancel\r");
    assert!(wait_for_screen_text(
        &uncfg_pty,
        16,
        80,
        "No active turn",
        Duration::from_secs(5)
    ));
    uncfg_pty.write(b"\x1b[117;5u/sessions --bad\r");
    assert!(wait_for_screen_text(
        &uncfg_pty,
        16,
        80,
        "current-workspace query",
        Duration::from_secs(5)
    ));
    uncfg_pty.write(b"\x1b[117;5u");

    uncfg_pty.write(b"\x1b[117;5u/rename draft-err\r");
    assert!(wait_for_screen_text(
        &uncfg_pty,
        16,
        80,
        "open saved session",
        Duration::from_secs(5)
    ));
    uncfg_pty.write(b"\x1b[117;5u/refresh\r");
    assert!(wait_for_screen_text(
        &uncfg_pty,
        16,
        80,
        "Not configured",
        Duration::from_secs(5)
    ));

    // Multiline composer `Up` and `Down` arrow navigation, then `F5` (`\x1b[15~`) draft submit!
    uncfg_pty.write(b"first-row");
    uncfg_pty.write(SHIFT_ENTER);
    uncfg_pty.write(b"second-row");
    assert!(wait_for_screen_text(
        &uncfg_pty,
        16,
        80,
        "second-row",
        Duration::from_secs(5)
    ));
    let before_ud = uncfg_pty.output().len();
    uncfg_pty.write(b"\x1b[A\x1b[B");
    assert!(uncfg_pty.wait_for_growth(before_ud, Duration::from_secs(5)));
    let before_sub = uncfg_pty.output().len();
    uncfg_pty.write(b"\x1b[15~\r");
    let _ = uncfg_pty.wait_for_growth(before_sub, Duration::from_millis(500));
    assert!(uncfg_pty.wait_for_visible_text("Not configured", Duration::from_secs(5)));
    // Resize through `data_rows == 1` (`10x80`) and `data_rows == 2` (`12x80`) before exit:
    let b_r1 = uncfg_pty.output().len();
    uncfg_pty.resize(10, 80);
    let _ = uncfg_pty.wait_for_growth(b_r1, Duration::from_secs(2));
    let b_r2 = uncfg_pty.output().len();
    uncfg_pty.resize(12, 80);
    let _ = uncfg_pty.wait_for_growth(b_r2, Duration::from_secs(2));
    uncfg_pty.write(F10);
    if !uncfg_pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(3)) {
        uncfg_pty.write(F10);
        assert!(uncfg_pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(12)));
    }
    assert!(uncfg_pty.finish(Duration::from_secs(20)).0.success());

    // 2. Open an existing session by exact UUID (`/resume <sid>`) containing a multi-line
    //    `completion` card (`render_message_lines` `TranscriptKind::Completion`), rapidly
    //    toggle `/mode full-auto` -> `Shift+Tab` -> `/mode ask` through the serialized
    //    sequenced worker, verify SQLite persists `"ask"`, and confirm the next 35-line
    //    `write_file` parks on a truncated diff permission card (`… +N more lines`)!
    let scen = Scenario::new();
    let old_lines = (1..=10)
        .map(|idx| format!("old line {idx:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(scen.root().join("large-diff.txt"), format!("{old_lines}\n")).unwrap();
    let big_content = (1..=12)
        .map(|idx| format!("diff line {idx:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let prov = ScriptedProvider::start([
        ProviderReply::completion("seeded session ready"),
        ProviderReply::tool_call(
            "r_large",
            "read_file",
            &serde_json::json!({ "path": "large-diff.txt" }),
        ),
        ProviderReply::tool_call(
            "big_edit",
            "edit_file",
            &serde_json::json!({
                "path": "large-diff.txt",
                "before": old_lines,
                "after": big_content
            }),
        ),
        ProviderReply::input_request("ask-ml", "Provide two lines", false),
        ProviderReply::completion("multiline input answered"),
    ]);
    scen.write_config_with_provider_fields(
        prov.endpoint(),
        r#"["/usr/bin/true"]"#,
        ".latte/latte-code.db",
        ",compatibility_input_request:true",
    );
    let seeded = scen.output(&["--json", "run", "seed exact session"], |cmd| {
        cmd.env("TEST_OPENAI_KEY", "tui-seq-key");
    });
    assert!(seeded.status.success());
    let sid = serde_json::from_slice::<serde_json::Value>(&seeded.stdout).unwrap()["data"]
        ["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Append an orphan `completion` card (`turn_id: null` -> `render_message_lines`) and
    // a `tool_result_elision` card so opening `/resume <sid>` renders both!
    {
        let jsonl_path = scen.session_files().remove(0);
        let raw_jsonl = std::fs::read_to_string(&jsonl_path).unwrap();
        let entries: Vec<serde_json::Value> = raw_jsonl
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let max_seq = entries
            .iter()
            .filter_map(|v| v["seq"].as_u64())
            .max()
            .unwrap();
        let mut comp = entries.last().unwrap().clone();
        comp["entry_id"] = serde_json::json!("01900000-0000-7000-8000-000000000aa1");
        comp["seq"] = serde_json::json!(max_seq + 1);
        comp["turn_id"] = serde_json::Value::Null;
        comp["kind"] = serde_json::json!("completion");
        comp["source_key"] = serde_json::json!("e2e-direct-completion");
        comp["content"] =
            serde_json::json!("completion summary row one\ncompletion summary row two");
        comp["payload"] = serde_json::Value::Null;
        let mut elis = comp.clone();
        elis["entry_id"] = serde_json::json!("01900000-0000-7000-8000-000000000aa2");
        elis["seq"] = serde_json::json!(max_seq + 2);
        elis["kind"] = serde_json::json!("tool_result_elision");
        elis["source_key"] = serde_json::json!("e2e-direct-elision");
        elis["content"] = serde_json::json!("2 older tool results elided");
        std::fs::write(
            &jsonl_path,
            format!(
                "{raw_jsonl}{}\n{}\n",
                serde_json::to_string(&comp).unwrap(),
                serde_json::to_string(&elis).unwrap(),
            ),
        )
        .unwrap();
    }

    let mut cmd = scen.command(&["tui"]);
    cmd.env("TEST_OPENAI_KEY", "tui-seq-key");
    let mut pty = PtySession::spawn_with_size(cmd, 28, 120);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    pty.write(format!("/resume {sid}\r").as_bytes());
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "completion summary row one",
            Duration::from_secs(5)
        ),
        "expected rendered Completion card:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );

    // Rename session, search via `/sessions <query>`, switch to `/new`, and reopen via `/sessions`!
    pty.write(b"/rename exact-title-target\r");
    assert!(wait_until(Duration::from_secs(5), || {
        Connection::open(scen.database_path())
            .and_then(|c| {
                c.query_row::<String, _, _>(
                    "SELECT title FROM sessions WHERE session_id=?1",
                    [&sid],
                    |r| r.get(0),
                )
            })
            .is_ok_and(|t| t == "exact-title-target")
    }));
    pty.write(b"/sessions exact-title\r");
    assert!(
        wait_for_screen_text(&pty, 28, 120, "exact-title-target", Duration::from_secs(5)),
        "expected session picker search hit:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    pty.write(b"\x1b");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Ask a follow-up",
        Duration::from_secs(5)
    ));
    pty.write(b"/new\r");
    assert!(
        wait_for_screen_text(&pty, 28, 120, "New session draft", Duration::from_secs(5)),
        "expected New session draft:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    pty.write(format!("/resume {sid}\r").as_bytes());
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "completion summary row one",
            Duration::from_secs(5)
        ),
        "expected reopened session:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );

    // Rapid burst: `/mode full-auto` -> `Shift+Tab` (`\x1b[Z`) -> `/mode ask`!
    // The serialized worker must deliver monotonic sequences so `"ask"` wins durably.
    pty.write(b"/mode full-auto\r\x1b[Z/mode ask\r");
    assert!(wait_until(Duration::from_secs(5), || {
        let Ok(conn) = Connection::open(scen.database_path()) else {
            return false;
        };
        let Ok((mode, ver)) = conn.query_row::<(String, i64), _, _>(
            "SELECT permission_mode, permission_mode_version FROM sessions WHERE session_id=?1",
            [&sid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ) else {
            return false;
        };
        mode == "ask" && ver >= 3
    }));

    // Submit follow-up: must require approval (proving `ask` mode won) AND execute `more lines`!
    pty.write(b"propose large write\r");
    assert!(
        wait_for_screen_text(&pty, 28, 120, "Edit file", Duration::from_secs(5)),
        "expected Edit file permission card:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    assert_eq!(
        std::fs::read_to_string(scen.root().join("large-diff.txt")).unwrap(),
        format!("{old_lines}\n")
    );
    // Neither `Ctrl+P` nor `Enter` may open overlays or approve during `WaitingPermission`;
    // only explicit `d` denies:
    pty.write(b"\x1b[112;5u\r");
    pty.write(b"d");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Permission denied",
        Duration::from_secs(5)
    ));
    // Follow-up enters `WaitingInput` (`Provide two lines`), exercising `apply_editor_key` `Up`/`Down`!
    pty.write(b"ask me multiline\r");
    assert!(
        wait_for_screen_text(&pty, 28, 120, "Provide two lines", Duration::from_secs(5)),
        "screen after follow-up:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    pty.write(b"in-one");
    pty.write(SHIFT_ENTER);
    pty.write(b"in-two");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "in-two",
        Duration::from_secs(5)
    ));
    pty.write(b"\x1b[A\x1b[B");
    pty.write(ENTER);
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "multiline input answered",
        Duration::from_secs(5)
    ));
    // Single-line composer `Up` x2 / `Down` prompt history recall (`1927-1952`):
    pty.write(b"\x1b[A\x1b[A");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "propose large write",
        Duration::from_secs(5)
    ));
    pty.write(b"\x1b[B");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "ask me multiline",
        Duration::from_secs(5)
    ));
    // Exact-title miss via `/resume <non-uuid>` (`server_client::find_sessions_by_exact_title` + `tui/session.rs:854`):
    pty.write(b"\x1b[117;5u/resume missing-exact-title\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "No saved sessions",
        Duration::from_secs(5)
    ));
    pty.write(b"\x1b");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Ask a follow-up",
        Duration::from_secs(5)
    ));
    pty.write(F10);
    assert!(pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(15)));
    assert!(pty.finish(Duration::from_secs(20)).0.success());
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_expanded_tool_cards_reconciliation_tiny_viewports_and_progress_streaming() {
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    // 1. Constrained & ultra-compact PTY viewports (`5x39` and `16x52`) render cleanly and exit via F10.
    {
        let tiny_scen = Scenario::new();
        let tiny_prov = ScriptedProvider::start([ProviderReply::completion("tiny ok")]);
        tiny_scen.write_config(tiny_prov.endpoint(), r#"["/usr/bin/true"]"#);
        for (rows, cols) in [(5_u16, 39_u16), (16_u16, 52_u16)] {
            let mut cmd = tiny_scen.command(&["tui"]);
            cmd.env("TEST_OPENAI_KEY", "tiny-secret");
            let mut pty = PtySession::spawn_with_size(cmd, rows, cols);
            assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
            pty.write(F10);
            assert!(pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(15)));
            assert!(pty.finish(Duration::from_secs(20)).0.success());
        }
    }

    // 2. Crash mid-effect (`SIGKILL` while `process` is durably `started`) -> reopen in `latte-code tui` ->
    //    `recover_session_after_lease_loss` marks `ReconciliationRequired` -> exercise `Ctrl+R`, `Enter` (inert),
    //    `d` (cancel), `Ctrl+R`, `Ctrl+A` (`ReconcileUnknown` -> `unknown effect acknowledged failed`).
    let recon_scen = Scenario::new();
    let started_flag = recon_scen.root().join("effect-started.flag");
    let recon_provider = ScriptedProvider::start([ProviderReply::tool_call(
        "call-crash-mid-proc",
        "process",
        &serde_json::json!({
            "shell": format!("touch {} && sleep 30", started_flag.display()),
            "cwd": ".",
            "env": {},
            "timeout_ms": 60_000,
            "grace_ms": 50,
            "stdout_cap": 1_024,
            "stderr_cap": 1_024
        }),
    )]);
    recon_scen.write_config(recon_provider.endpoint(), r#"["/usr/bin/true"]"#);
    let mut crash_cmd = recon_scen.command(&[
        "--json",
        "run",
        "--permission-mode",
        "full-auto",
        "start crashable effect",
    ]);
    crash_cmd
        .env("TEST_OPENAI_KEY", "recon-secret")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let mut crash_child = crash_cmd.spawn().unwrap();
    let crash_pgid = i32::try_from(crash_child.id()).unwrap();
    assert!(wait_until(Duration::from_secs(10), || started_flag.exists()));
    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(crash_pgid),
        nix::sys::signal::Signal::SIGKILL,
    );
    let _ = crash_child.wait();
    // Expire the abandoned lease row immediately so recovery triggers without waiting on wall-clock TTL.
    let crashed_sid: String = {
        let db = rusqlite::Connection::open(recon_scen.database_path()).unwrap();
        db.execute("UPDATE runtime_lease SET expires_at_ms = 0", [])
            .unwrap();
        db.query_row("SELECT session_id FROM sessions LIMIT 1", [], |r| r.get(0))
            .unwrap()
    };
    let mut recon_tui_cmd = recon_scen.command(&["tui"]);
    recon_tui_cmd.env("TEST_OPENAI_KEY", "recon-secret");
    let mut recon_pty = PtySession::spawn_with_size(recon_tui_cmd, 28, 120);
    assert!(recon_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    recon_pty.write(format!("/resume {crashed_sid}\r").as_bytes());
    assert!(
        wait_for_screen_text(
            &recon_pty,
            28,
            120,
            "Reconciliation",
            Duration::from_secs(10)
        ),
        "reopened session after crash must enter ReconciliationRequired:\n{}",
        pty_screen_text(&recon_pty.output(), 28, 120)
    );
    // Open confirmation (`Ctrl+R`), verify `Enter` does nothing, cancel with `d`, then re-open & confirm (`Ctrl+A`).
    recon_pty.write(b"\x12\rd");
    assert!(
        wait_for_screen_text(
            &recon_pty,
            28,
            120,
            "Reconciliation",
            Duration::from_secs(5)
        ),
        "d must cancel reconciliation confirmation without acknowledging"
    );
    recon_pty.write(b"\x12\x01");
    assert!(
        wait_for_screen_text(
            &recon_pty,
            28,
            120,
            "unknown effect acknowledged failed",
            Duration::from_secs(10)
        ),
        "Ctrl+A must acknowledge unknown effect and abort turn:\n{}",
        pty_screen_text(&recon_pty.output(), 28, 120)
    );
    recon_pty.write(F10);
    assert!(recon_pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(15)));
    assert!(recon_pty.finish(Duration::from_secs(20)).0.success());

    // 3. Expanded succeeded + failed tool cards in navigation mode (`Esc`, `Space`, `Left`, `Right`, `j`, `?`, `q`)
    //    plus `restore_pending_submission` and `ModelSwitchError` on CAS conflict.
    let nav_scen = Scenario::new();
    std::fs::write(
        nav_scen.root().join("notes.txt"),
        "alpha line one\nbeta line two\ngamma line three\ndelta line four\n",
    )
    .unwrap();
    let nav_provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "call-read-ok",
            "read_file",
            &serde_json::json!({ "path": "notes.txt" }),
        ),
        ProviderReply::tool_call(
            "call-read-missing",
            "read_file",
            &serde_json::json!({ "path": "does-not-exist.txt" }),
        ),
        ProviderReply::completion("inspected existing and missing files"),
    ]);
    std::fs::create_dir_all(nav_scen.home().join(".latte")).unwrap();
    std::fs::write(
        nav_scen.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock","alt"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}}}}}},database:{{path:".latte/latte-code.db"}},verification:{{argv:["/usr/bin/true"]}}}}"#,
            nav_provider.endpoint()
        ),
    )
    .unwrap();

    let mut nav_cmd = nav_scen.command(&["tui"]);
    nav_cmd.env("TEST_OPENAI_KEY", "nav-secret");
    let mut nav_pty = PtySession::spawn_with_size(nav_cmd, 28, 120);
    assert!(nav_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    nav_pty.write(b"read two files\r");
    assert!(wait_for_screen_text(
        &nav_pty,
        28,
        120,
        "inspected existing and missing files",
        Duration::from_secs(10)
    ));
    // Enter navigation mode via `Esc` (`j/k select`), expand first tool card (`Space`),
    // collapse (`Left`), re-expand (`Right`), step down (`j`) to failed `read_file` card and expand (`Space`),
    // toggle `?` help twice, return (`i`).
    nav_pty.write(b"\x1b");
    assert!(wait_for_screen_text(
        &nav_pty,
        28,
        120,
        "j/k select",
        Duration::from_secs(5)
    ));
    nav_pty.write(b" \x1b[D\x1b[Cj ??i");
    assert!(
        wait_for_screen_text(&nav_pty, 28, 120, "alpha line one", Duration::from_secs(5)),
        "expanding read_file card must render wrapped file lines:\n{}",
        pty_screen_text(&nav_pty.output(), 28, 120)
    );

    // Bump `revision` directly in SQLite while TUI holds the prior snapshot in memory so `/model` switch
    // and follow-up deterministically hit `409 StaleSessionRevision` (`ModelSwitchError` + `restore_pending_submission`)!
    let nav_db = rusqlite::Connection::open(nav_scen.database_path()).unwrap();
    nav_db.busy_timeout(Duration::from_secs(5)).unwrap();
    nav_pty.write(b"/model\r");
    assert!(wait_for_screen_text(
        &nav_pty,
        28,
        120,
        "Select provider / model",
        Duration::from_secs(5)
    ));
    nav_db
        .execute("UPDATE sessions SET revision = revision + 10", [])
        .unwrap();
    nav_pty.write(b"\x1b[B\r");
    assert!(
        wait_for_screen_text(
            &nav_pty,
            28,
            120,
            "Model switch rejected",
            Duration::from_secs(5)
        ),
        "stale revision on model switch must surface ModelSwitchError:\n{}",
        pty_screen_text(&nav_pty.output(), 28, 120)
    );

    nav_db
        .execute("UPDATE sessions SET revision = revision + 10", [])
        .unwrap();
    nav_pty.write(b"prompt-to-restore-after-409\r");
    assert!(
        wait_for_screen_text(
            &nav_pty,
            28,
            120,
            "prompt-to-restore-after-409",
            Duration::from_secs(5)
        ),
        "rejected submission must restore prompt via restore_pending_submission:\n{}",
        pty_screen_text(&nav_pty.output(), 28, 120)
    );

    // Quit cleanly from navigation focus via `Esc` then `q` (`SessionUiAction::Quit`).
    nav_pty.write(b"\x1b");
    assert!(wait_for_screen_text(
        &nav_pty,
        28,
        120,
        "j/k select",
        Duration::from_secs(5)
    ));
    nav_pty.write(b"q");
    assert!(nav_pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(15)));
    assert!(nav_pty.finish(Duration::from_secs(20)).0.success());
}

#[test]
#[allow(clippy::too_many_lines)]
fn final_binary_serve_http_lifecycle_worktree_git_formats_and_cli_views() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    // 1. Linked Git worktree (`resolve_git_common_dir` via `.git` file) + sanitized Git format config
    //    (`core.filemode`, `core.ignorecase`, `core.precomposeunicode`, `core.autocrlf`, `core.eol`,
    //    `core.quotepath`, `extensions.objectformat`) + staged & unstaged `git_diff` + missing-verification guard.
    let wt_parent = tempfile::tempdir().unwrap();
    let main_repo = wt_parent.path().join("main-repo");
    let linked_wt = wt_parent.path().join("linked-wt");
    std::fs::create_dir_all(&main_repo).unwrap();
    let git_ok = |cwd: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git_ok(&main_repo, &["init", "-q"]);
    git_ok(&main_repo, &["config", "user.email", "test@example.com"]);
    git_ok(&main_repo, &["config", "user.name", "Test User"]);
    for (k, v) in [
        ("core.repositoryformatversion", "1"),
        ("core.filemode", "true"),
        ("core.ignorecase", "false"),
        ("core.precomposeunicode", "false"),
        ("core.autocrlf", "input"),
        ("core.eol", "lf"),
        ("core.quotepath", "false"),
        ("extensions.objectformat", "sha1"),
    ] {
        git_ok(&main_repo, &["config", k, v]);
    }
    std::fs::write(main_repo.join("tracked.txt"), "base-one\n").unwrap();
    std::fs::write(main_repo.join("staged.txt"), "staged-base\n").unwrap();
    git_ok(&main_repo, &["add", "."]);
    git_ok(&main_repo, &["commit", "-qm", "init"]);
    git_ok(
        &main_repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat-wt",
            linked_wt.to_str().unwrap(),
        ],
    );
    assert!(
        linked_wt.join(".git").is_file(),
        "linked worktree .git must be a gitdir pointer file"
    );
    std::fs::write(linked_wt.join("tracked.txt"), "base-one\nunstaged-delta\n").unwrap();
    std::fs::write(linked_wt.join("staged.txt"), "staged-base\nstaged-delta\n").unwrap();
    git_ok(&linked_wt, &["add", "staged.txt"]);

    let wt_provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "call-unstaged-diff",
            "git_diff",
            &serde_json::json!({ "staged": false }),
        ),
        ProviderReply::tool_call(
            "call-staged-diff",
            "git_diff",
            &serde_json::json!({ "staged": true }),
        ),
        ProviderReply::tool_call(
            "call-write-no-verify",
            "write_file",
            &serde_json::json!({ "path": "unverified.txt", "content": "needs-verify\n" }),
        ),
        ProviderReply::completion("attempted completion without verification plan"),
    ]);
    // Configure linked worktree WITHOUT a `verification` block so mutating the workspace triggers
    // the fail-closed missing-verification-plan guard (`headless/session.rs` `requires_verification`).
    let wt_home = wt_parent.path().join("home");
    std::fs::create_dir_all(wt_home.join(".latte")).unwrap();
    std::fs::write(
        wt_home.join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}}}}}}}}"#,
            wt_provider.endpoint()
        ),
    )
    .unwrap();
    let wt_scen_helper = Scenario::new();
    let mut wt_cmd = wt_scen_helper.command(&[
        "--json",
        "run",
        "--auto",
        "diff and mutate in linked worktree",
    ]);
    let wt_run = wt_cmd
        .current_dir(&linked_wt)
        .env("HOME", &wt_home)
        .env("TEST_OPENAI_KEY", "wt-secret")
        .output()
        .unwrap();
    assert!(
        wt_run.status.success(),
        "worktree run stdout={} stderr={}",
        String::from_utf8_lossy(&wt_run.stdout),
        String::from_utf8_lossy(&wt_run.stderr)
    );
    let wt_json: serde_json::Value = serde_json::from_slice(&wt_run.stdout).unwrap();
    assert!(
        wt_json.to_string().contains("unstaged-delta")
            && wt_json.to_string().contains("staged-delta")
            && wt_json.to_string().contains("unverified.txt"),
        "expected worktree diff and unverified handoff: {wt_json}"
    );

    // 2. `latte-code serve` HTTP lifecycle: idempotent create/follow-up replay + 422 mismatch,
    //    cursor pagination (`sessions`, `search`, `exact-title`), `PATCH` rename, `POST` fork,
    //    `POST` reminder, exact-title TUI/CLI lookup, and human-readable CLI (`list`, `show`, `context`, `compact`).
    let scen = Scenario::new();
    let provider = ScriptedProvider::start([
        ProviderReply::completion("session alpha turn one ".repeat(40).trim()),
        ProviderReply::completion("session beta turn one"),
        ProviderReply::completion("session alpha follow up done"),
        ProviderReply::completion("compaction summary from model"),
    ]);
    scen.write_config(provider.endpoint(), r#"["/usr/bin/true"]"#);

    let mut srv_cmd = scen.command(&["--json", "serve", "--port", "0"]);
    srv_cmd
        .env("TEST_OPENAI_KEY", "serve-lifecycle-secret")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut srv_child = srv_cmd.spawn().unwrap();
    let srv_pgid = i32::try_from(srv_child.id()).unwrap();
    let mut srv_reader = BufReader::new(srv_child.stdout.take().unwrap());
    let mut ready_line = String::new();
    srv_reader.read_line(&mut ready_line).unwrap();
    let ready_json: serde_json::Value = serde_json::from_str(&ready_line).unwrap();
    let port = u16::try_from(ready_json["data"]["port"].as_u64().unwrap()).unwrap();
    let token_path = ready_json["data"]["token_path"].as_str().unwrap();
    let token = std::fs::read_to_string(token_path)
        .unwrap()
        .trim()
        .to_owned();
    let server_url = format!("http://127.0.0.1:{port}");

    let raw_http = |method: &str,
                    path: &str,
                    idem: Option<&str>,
                    body: Option<&serde_json::Value>|
     -> (u16, serde_json::Value) {
        let payload = body.map_or_else(String::new, ToString::to_string);
        let idem_hdr = idem
            .map(|k| format!("Idempotency-Key: {k}\r\n"))
            .unwrap_or_default();
        let ct_hdr = if body.is_some() {
            format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            )
        } else {
            String::new()
        };
        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            sock,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n{idem_hdr}{ct_hdr}Connection: close\r\n\r\n{payload}"
        )
        .unwrap();
        let mut resp = String::new();
        sock.read_to_string(&mut resp).unwrap();
        let (hdrs, resp_body) = resp.split_once("\r\n\r\n").unwrap();
        let code: u16 = hdrs
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let parsed = serde_json::from_str(resp_body).unwrap_or(serde_json::Value::Null);
        (code, parsed)
    };

    let (_, ws_body) = raw_http(
        "POST",
        "/v1/workspaces",
        None,
        Some(&serde_json::json!({ "path": scen.root().to_string_lossy() })),
    );
    let ws_id = ws_body["workspace_id"].as_str().unwrap().to_owned();
    let (_, bindings_body) = raw_http(
        "GET",
        &format!("/v1/workspaces/{ws_id}/bindings"),
        None,
        None,
    );
    let binding = bindings_body["bindings"][0]["binding"].clone();

    // Create session 1 via CLI (`run`), then test replay + 422 mismatch on `POST /v1/workspaces/{ws}/sessions`!
    let r_alpha = scen.output(
        &[
            "run",
            "--server",
            &server_url,
            "--token",
            &token,
            "create alpha session",
        ],
        |c| {
            c.env("TEST_OPENAI_KEY", "serve-lifecycle-secret");
        },
    );
    assert!(r_alpha.status.success());

    let create_cid = "01900000-0000-7000-8000-000000000201";
    let beta_sid = "01900000-0000-7000-8000-000000000202";
    let create_req = serde_json::json!({
        "session_id": beta_sid,
        "command_id": create_cid,
        "prompt": "create beta session",
        "binding": binding,
    });
    let (c_status, _) = raw_http(
        "POST",
        &format!("/v1/workspaces/{ws_id}/sessions"),
        Some(create_cid),
        Some(&create_req),
    );
    assert!(matches!(c_status, 200 | 202), "status={c_status}");
    assert!(wait_until(Duration::from_secs(10), || {
        let (_, snap) = raw_http("GET", &format!("/v1/sessions/{beta_sid}"), None, None);
        snap["snapshot"]["lifecycle"] == "ready"
    }));
    // Exact replay returns 200/202; mutated prompt with same command_id returns 422!
    let (replay_status, _) = raw_http(
        "POST",
        &format!("/v1/workspaces/{ws_id}/sessions"),
        Some(create_cid),
        Some(&create_req),
    );
    assert!(matches!(replay_status, 200 | 202));
    let mut bad_create = create_req.clone();
    bad_create["prompt"] = serde_json::json!("different prompt");
    let (mismatch_status, _) = raw_http(
        "POST",
        &format!("/v1/workspaces/{ws_id}/sessions"),
        Some(create_cid),
        Some(&bad_create),
    );
    assert_eq!(mismatch_status, 422);

    // Rename both sessions to `"shared-exact-title"`, fork beta, arm reminder, and follow up + replay + 422!
    let (_, list_p1) = raw_http(
        "GET",
        &format!("/v1/workspaces/{ws_id}/sessions?limit=1"),
        None,
        None,
    );
    let cursor1 = list_p1["next_cursor"].as_str().unwrap().to_owned();
    let (_, list_p2) = raw_http(
        "GET",
        &format!("/v1/workspaces/{ws_id}/sessions?limit=1&cursor={cursor1}"),
        None,
        None,
    );
    let alpha_sid = [
        list_p1["sessions"][0]["session_id"].as_str().unwrap(),
        list_p2["sessions"][0]["session_id"].as_str().unwrap(),
    ]
    .into_iter()
    .find(|id| *id != beta_sid)
    .unwrap()
    .to_owned();

    for id in [&alpha_sid, beta_sid] {
        let (st, _) = raw_http(
            "PATCH",
            &format!("/v1/sessions/{id}"),
            None,
            Some(&serde_json::json!({ "title": "shared-exact-title" })),
        );
        assert_eq!(st, 200);
    }
    let (fork_st, fork_body) = raw_http(
        "POST",
        &format!("/v1/sessions/{beta_sid}/fork"),
        None,
        Some(&serde_json::json!({ "title": "shared-exact-title" })),
    );
    assert_eq!(fork_st, 200);
    assert!(fork_body["snapshot"]["session_id"].is_string());

    // Paginate `search` and `exact-title` across `limit=1` + `next_cursor`!
    let (_, sp1) = raw_http(
        "GET",
        &format!("/v1/workspaces/{ws_id}/sessions/search?q=shared-exact&limit=1"),
        None,
        None,
    );
    let sc1 = sp1["next_cursor"].as_str().unwrap();
    let (sp2_st, _) = raw_http(
        "GET",
        &format!("/v1/workspaces/{ws_id}/sessions/search?q=shared-exact&limit=1&cursor={sc1}"),
        None,
        None,
    );
    assert_eq!(sp2_st, 200);

    let (_, ep1) = raw_http(
        "GET",
        &format!("/v1/workspaces/{ws_id}/sessions/exact-title?q=shared-exact-title&limit=1"),
        None,
        None,
    );
    let ec1 = ep1["next_cursor"].as_str().unwrap();
    let (ep2_st, _) = raw_http(
        "GET",
        &format!(
            "/v1/workspaces/{ws_id}/sessions/exact-title?q=shared-exact-title&limit=1&cursor={ec1}"
        ),
        None,
        None,
    );
    assert_eq!(ep2_st, 200);

    // Arm session reminder, dispatch follow-up, replay follow-up, and verify 422 on follow-up digest mismatch!
    let (rem_st, _) = raw_http(
        "POST",
        &format!("/v1/sessions/{alpha_sid}/reminder"),
        None,
        Some(&serde_json::json!({ "text": "remember to stay concise" })),
    );
    assert_eq!(rem_st, 200);
    let (_, alpha_snap) = raw_http("GET", &format!("/v1/sessions/{alpha_sid}"), None, None);
    let alpha_rev = alpha_snap["snapshot"]["revision"].as_u64().unwrap();
    let fu_cid = "01900000-0000-7000-8000-000000000209";
    let fu_req = serde_json::json!({
        "command_id": fu_cid,
        "expected_session_revision": alpha_rev,
        "prompt": "alpha follow-up prompt",
    });
    let (fu_st, _) = raw_http(
        "POST",
        &format!("/v1/sessions/{alpha_sid}/follow-up"),
        Some(fu_cid),
        Some(&fu_req),
    );
    assert!(matches!(fu_st, 200 | 202));
    assert!(wait_until(Duration::from_secs(10), || {
        let (_, snap) = raw_http("GET", &format!("/v1/sessions/{alpha_sid}"), None, None);
        snap["snapshot"]["lifecycle"] == "ready"
            && snap["snapshot"]["turns"].as_array().unwrap().len() == 2
    }));
    let (fu_replay_st, _) = raw_http(
        "POST",
        &format!("/v1/sessions/{alpha_sid}/follow-up"),
        Some(fu_cid),
        Some(&fu_req),
    );
    assert!(matches!(fu_replay_st, 200 | 202));
    let mut bad_fu = fu_req.clone();
    bad_fu["prompt"] = serde_json::json!("tampered follow-up");
    let (fu_mismatch_st, _) = raw_http(
        "POST",
        &format!("/v1/sessions/{alpha_sid}/follow-up"),
        Some(fu_cid),
        Some(&bad_fu),
    );
    assert_eq!(fu_mismatch_st, 422);

    // Human-readable non-`--json` CLI subcommands (`list`, `show`, `context`, `compact`)!
    for sub_args in [
        vec!["list", "--server", &server_url, "--token", &token],
        vec![
            "show",
            &alpha_sid,
            "--server",
            &server_url,
            "--token",
            &token,
        ],
        vec![
            "context",
            &alpha_sid,
            "--server",
            &server_url,
            "--token",
            &token,
        ],
        vec![
            "compact",
            &alpha_sid,
            "--server",
            &server_url,
            "--token",
            &token,
        ],
    ] {
        let out = scen.output(&sub_args, |c| {
            c.env("TEST_OPENAI_KEY", "serve-lifecycle-secret");
        });
        assert!(
            out.status.success(),
            "args={sub_args:?} stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(srv_pgid),
        nix::sys::signal::Signal::SIGTERM,
    );
    let _ = srv_child.wait();
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_permission_downgrade_holds_submission_through_delay_aborts_on_failure_and_reconnects_cas() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    let scen = Scenario::new();
    let target_file = scen.root().join("guarded-after-downgrade.txt");
    let provider = ScriptedProvider::start([
        ProviderReply::completion("initial full-auto turn done"),
        ProviderReply::tool_call(
            "call-guarded-write",
            "write_file",
            &serde_json::json!({
                "path": "guarded-after-downgrade.txt",
                "content": "approved-after-ask-gate\n"
            }),
        ),
        ProviderReply::completion("guarded write finished after explicit approval"),
    ]);
    scen.write_config(provider.endpoint(), r#"["/usr/bin/true"]"#);

    // First independent connection: `latte-code --json serve --port 0` + CLI/HTTP client
    // creates a `full_auto` session and exercises server-versioned CAS (`0 -> 1 -> 2 -> 3`),
    // stale CAS rejection (`409`), and atomic `expected_permission_mode` follow-up rejection (`409`).
    let mut srv_cmd = scen.command(&["--json", "serve", "--port", "0"]);
    srv_cmd
        .env("TEST_OPENAI_KEY", "downgrade-gate-secret")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut srv_child = srv_cmd.spawn().unwrap();
    let srv_pgid = i32::try_from(srv_child.id()).unwrap();
    let mut srv_reader = BufReader::new(srv_child.stdout.take().unwrap());
    let mut ready_line = String::new();
    srv_reader.read_line(&mut ready_line).unwrap();
    let ready_json: serde_json::Value = serde_json::from_str(&ready_line).unwrap();
    let backend_port = u16::try_from(ready_json["data"]["port"].as_u64().unwrap()).unwrap();
    let token_file = ready_json["data"]["token_path"].as_str().unwrap();
    let token = std::fs::read_to_string(token_file)
        .unwrap()
        .trim()
        .to_owned();

    let server_url = format!("http://127.0.0.1:{backend_port}");
    let run_out = scen.output(
        &[
            "--json",
            "run",
            "--server",
            &server_url,
            "--token",
            &token,
            "--permission-mode",
            "full-auto",
            "boot session in full auto",
        ],
        |c| {
            c.env("TEST_OPENAI_KEY", "downgrade-gate-secret");
        },
    );
    assert!(
        run_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );
    let boot_json: serde_json::Value = serde_json::from_slice(&run_out.stdout).unwrap();
    let sid = boot_json["data"]["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let session_rev = boot_json["data"]["session"]["revision"].as_u64().unwrap();
    assert_eq!(boot_json["data"]["session"]["permission_mode"], "full_auto");
    assert_eq!(boot_json["data"]["session"]["permission_mode_version"], 0);

    let send_http = |path: &str, payload: &serde_json::Value| -> String {
        let body = payload.to_string();
        let idem_hdr = payload
            .get("command_id")
            .and_then(|v| v.as_str())
            .map(|cid| format!("Idempotency-Key: {cid}\r\n"))
            .unwrap_or_default();
        let mut sock = TcpStream::connect(("127.0.0.1", backend_port)).unwrap();
        write!(
            sock,
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n{idem_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut raw = String::new();
        sock.read_to_string(&mut raw).unwrap();
        raw
    };
    let r1 = send_http(
        &format!("/v1/sessions/{sid}/permission-mode"),
        &serde_json::json!({
            "permission_mode": "ask",
            "expected_permission_mode_version": 0,
        }),
    );
    assert!(r1.starts_with("HTTP/1.1 200"), "{r1}");
    let r2 = send_http(
        &format!("/v1/sessions/{sid}/permission-mode"),
        &serde_json::json!({
            "permission_mode": "auto_edit",
            "expected_permission_mode_version": 1,
        }),
    );
    assert!(r2.starts_with("HTTP/1.1 200"), "{r2}");
    let r3 = send_http(
        &format!("/v1/sessions/{sid}/permission-mode"),
        &serde_json::json!({
            "permission_mode": "full_auto",
            "expected_permission_mode_version": 2,
        }),
    );
    assert!(r3.starts_with("HTTP/1.1 200"), "{r3}");
    // Stale CAS version fails closed with 409 Conflict:
    let stale_cas = send_http(
        &format!("/v1/sessions/{sid}/permission-mode"),
        &serde_json::json!({
            "permission_mode": "ask",
            "expected_permission_mode_version": 1,
        }),
    );
    assert!(stale_cas.starts_with("HTTP/1.1 409"), "{stale_cas}");
    // Follow-up claiming `expected_permission_mode = ask` while server holds `full_auto` fails closed with 409:
    let mismatched_followup = send_http(
        &format!("/v1/sessions/{sid}/follow-up"),
        &serde_json::json!({
            "command_id": "01900000-0000-7000-8000-000000000099",
            "expected_session_revision": session_rev,
            "expected_permission_mode": "ask",
            "prompt": "must not run under full_auto",
        }),
    );
    assert!(
        mismatched_followup.starts_with("HTTP/1.1 409"),
        "{mismatched_followup}"
    );
    assert_eq!(provider.requests().len(), 1);

    // Shut down the first server connection cleanly before reopening an independent TUI process.
    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(srv_pgid),
        nix::sys::signal::Signal::SIGTERM,
    );
    let _ = srv_child.wait();

    // Second independent connection: reopened `latte-code tui` loads server `permission_mode_version = 3`
    // without relying on any client wall-clock timestamp.
    let mut tui_cmd = scen.command(&["tui"]);
    tui_cmd.env("TEST_OPENAI_KEY", "downgrade-gate-secret");
    let mut pty = PtySession::spawn_with_size(tui_cmd, 28, 120);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    pty.write(format!("/resume {sid}\r").as_bytes());
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "initial full-auto turn done",
        Duration::from_secs(5)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Full-auto",
        Duration::from_secs(5)
    ));

    let lock_db = rusqlite::Connection::open(scen.database_path()).unwrap();
    lock_db.busy_timeout(Duration::from_secs(5)).unwrap();

    // --- Journey 1: Downgrade is DELAYED (via SQLite BEGIN IMMEDIATE) and FAILS (`409` CAS conflict) ---
    lock_db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    lock_db
        .execute(
            "UPDATE sessions SET permission_mode_version = 4, title = 'concurrent-bump-v4' WHERE session_id = ?1",
            [&sid],
        )
        .unwrap();
    pty.write(b"/mode ask\rwrite guarded-after-downgrade.txt\r");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Waiting for Ask mode confirmation",
            Duration::from_secs(4)
        ),
        "TUI must hold the prompt while downgrade is unconfirmed:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    assert_eq!(
        provider.requests().len(),
        1,
        "no follow-up may execute while permission downgrade is pending"
    );
    // Commit the concurrent version bump -> in-flight `/permission-mode` receives `409 Conflict`!
    lock_db.execute_batch("COMMIT;").unwrap();
    assert!(
        wait_for_screen_text(&pty, 28, 120, "prompt not sent", Duration::from_secs(5)),
        "failed downgrade must abort gated submission and notify user:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "write guarded-after-downgrade.txt",
        Duration::from_secs(5)
    ));
    assert!(!target_file.exists());
    assert_eq!(
        provider.requests().len(),
        1,
        "failed downgrade must never dispatch follow-up to the provider"
    );

    // --- Journey 2: Downgrade is DELAYED and then SUCCEEDS -> held prompt dispatches under `Ask` ---
    lock_db.execute_batch("BEGIN IMMEDIATE;").unwrap();
    pty.write(b"\x1b[117;5u/mode ask\rwrite guarded-after-downgrade.txt\r");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Waiting for Ask mode confirmation",
            Duration::from_secs(4)
        ),
        "TUI must hold the prompt during delayed downgrade:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    assert_eq!(
        provider.requests().len(),
        1,
        "follow-up must wait until delayed downgrade completes on the server"
    );
    // Release the SQLite write lock -> server confirms `Ask` (`version = 5`), then TUI dispatches follow-up!
    lock_db.execute_batch("ROLLBACK;").unwrap();
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Permission required",
            Duration::from_secs(10)
        ),
        "after confirmed Ask downgrade, write_file must stop at WaitingPermission:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    assert!(
        !target_file.exists(),
        "guarded file must not exist before explicit user approval"
    );
    let stored_mode_and_ver: (String, i64) = lock_db
        .query_row(
            "SELECT permission_mode, permission_mode_version FROM sessions WHERE session_id = ?1",
            [&sid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored_mode_and_ver, ("ask".to_owned(), 5));

    // Approve `write_file` with `y`, then approve required verification `/usr/bin/true` with `y`!
    pty.write(b"y");
    assert!(provider.wait_for_calls(3, Duration::from_secs(10)));
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Run argv: /usr/bin/true",
            Duration::from_secs(10)
        ),
        "verification process must also stop for approval under Ask mode:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    pty.write(b"y");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "guarded write finished after explicit approval",
            Duration::from_secs(10)
        ),
        "screen after verification approval:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    assert_eq!(
        std::fs::read_to_string(&target_file).unwrap(),
        "approved-after-ask-gate\n"
    );

    pty.write(F10);
    assert!(pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(15)));
    assert!(pty.finish(Duration::from_secs(20)).0.success());
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_welcome_error_restore_exact_title_disambiguation_and_queued_follow_up() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        ProviderReply::completion("dup one done"),
        ProviderReply::completion("dup two done"),
        ProviderReply::completion("slow parent done").delayed(Duration::from_millis(750)),
        ProviderReply::completion("queued follow-up done"),
    ]);
    scenario.write_config(provider.endpoint(), r#"["/usr/bin/true"]"#);

    for _ in 0..2 {
        let out = scenario.output(&["--json", "run", "shared-exact-title"], |cmd| {
            cmd.env("TEST_OPENAI_KEY", "tui-welcome-key");
        });
        assert!(out.status.success());
    }

    let mut cmd = scenario.command(&["tui"]);
    cmd.env("TEST_OPENAI_KEY", "tui-welcome-key");
    let mut pty = PtySession::spawn_with_size(cmd, 28, 120);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Describe an outcome",
        Duration::from_secs(5)
    ));

    // 1. `/resume` exact-title disambiguation (`No exact session match` + `Multiple sessions match`).
    pty.write(b"/resume missing-exact-title-sentinel\r");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "No exact session match",
            Duration::from_secs(5)
        ),
        "expected missing exact-title notice:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    pty.write(b"\x1b");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Describe an outcome",
        Duration::from_secs(5)
    ));

    pty.write(b"/resume shared-exact-title\r");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Multiple sessions match shared-exact-title; choose one",
            Duration::from_secs(5)
        ),
        "expected multiple exact-title notice:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    pty.write(b"\x1b");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Describe an outcome",
        Duration::from_secs(5)
    ));

    // 2. Simulate a create-session storage failure on the idle welcome screen so
    //    `SubmissionError` restores the prompt and `render_welcome` shows the red banner!
    {
        let conn = Connection::open(scenario.database_path()).unwrap();
        let _ = conn.busy_timeout(Duration::from_secs(5));
        conn.execute_batch(
            "CREATE TRIGGER block_welcome_create BEFORE INSERT ON sessions \
             BEGIN SELECT RAISE(ABORT, 'simulated welcome create failure'); END;",
        )
        .unwrap();
    }
    pty.write(b"slow parent prompt\r");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Your prompt has been restored in the composer.",
            Duration::from_secs(5)
        ),
        "welcome screen must render restored-prompt error banner:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    {
        let conn = Connection::open(scenario.database_path()).unwrap();
        let _ = conn.busy_timeout(Duration::from_secs(5));
        conn.execute_batch("DROP TRIGGER block_welcome_create;")
            .unwrap();
    }

    // 3. Press `Enter` on the restored `"slow parent prompt"`, queue a follow-up while `Running`,
    //    and verify `Snapshot` at `Ready` automatically dispatches `SessionUiAction::FollowUp`!
    pty.write(b"\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Running",
        Duration::from_secs(5)
    ));
    pty.write(b"queued follow-up while running\r");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "queued follow-up done",
            Duration::from_secs(10)
        ),
        "queued follow-up must auto-dispatch once parent reaches Ready:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    provider.assert_consumed();

    pty.write(F10);
    assert!(pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(15)));
    assert!(pty.finish(Duration::from_secs(20)).0.success());

    // 4. Anthropic SSE streaming in TUI (`thinking_delta` + `text_delta` chunked delivery):
    //    exercises `spawn_sse_bridge` `StreamEvent::Progress`, `record_progress` (`ThinkingDelta`
    //    + `AssistantDelta`), `append_bounded`, and in-flight progress rendering.
    let stream_scen = Scenario::new();
    let stream_sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12,\"cache_read_input_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Analyzing streaming progress Part A. \"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Part B reasoning complete.\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_tui_stream\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"TUI-STREAM-DELTA-ONE \"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"TUI-STREAM-DELTA-FINAL\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":20}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let stream_prov =
        ScriptedProvider::start([ProviderReply::raw(200, "text/event-stream", stream_sse)
            .chunked(64, Duration::from_millis(20))]);
    let stream_base = stream_prov
        .endpoint()
        .trim_end_matches("/chat/completions")
        .to_owned();
    std::fs::create_dir_all(stream_scen.home().join(".latte")).unwrap();
    std::fs::write(
        stream_scen.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"claude/stream-model",providers:{{claude:{{type:"anthropic-messages",models:{{"stream-model":{{options:{{reasoning_effort:"high",max_tokens:4096}}}}}},base_url:{stream_base:?},api_key:{{source:"env",name:"TEST_ANTHROPIC_TOKEN"}}}}}},database:{{path:".latte/latte-code.db"}},verification:{{argv:["/usr/bin/true"]}}}}"#,
        ),
    )
    .unwrap();
    let mut stream_cmd = stream_scen.command(&["tui"]);
    stream_cmd.env("TEST_ANTHROPIC_TOKEN", "tui-anth-stream-key");
    let mut stream_pty = PtySession::spawn_with_size(stream_cmd, 28, 120);
    assert!(stream_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    stream_pty.write(b"stream thinking and text deltas\r");
    assert!(
        wait_for_screen_text(
            &stream_pty,
            28,
            120,
            "TUI-STREAM-DELTA-FINAL",
            Duration::from_secs(10)
        ),
        "expected Anthropic streamed text completion in TUI:\n{}",
        pty_screen_text(&stream_pty.output(), 28, 120)
    );
    stream_prov.assert_consumed();
    stream_pty.write(F10);
    if !stream_pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(3)) {
        stream_pty.write(F10);
        assert!(stream_pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(12)));
    }
    assert!(stream_pty.finish(Duration::from_secs(20)).0.success());
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_queued_follow_up_enforces_expected_permission_mode_and_chains_versioned_switches() {
    let scen = Scenario::new();
    let turn1_gate = ReplyGate::new();
    let turn4_gate = ReplyGate::new();
    let turn6_gate = ReplyGate::new();
    let provider = ScriptedProvider::start([
        ProviderReply::completion("turn 1 completed in ask").gated(&turn1_gate),
        ProviderReply::completion("turn 2 ran after explicit confirmation"),
        ProviderReply::completion("turn 3 ran after downgrade confirmation"),
        ProviderReply::completion("turn 4 held for queued dispatch").gated(&turn4_gate),
        ProviderReply::completion("turn 5 queued dispatched cleanly"),
        ProviderReply::completion("turn 6 held for queued cancel").gated(&turn6_gate),
        ProviderReply::completion("turn 7 ran after cancel draft recovery"),
    ]);
    scen.write_config(provider.endpoint(), r#"["/usr/bin/true"]"#);

    let mut cmd = scen.command(&["tui"]);
    cmd.env("TEST_OPENAI_KEY", "queued-perm-secret");
    let mut pty = PtySession::spawn_with_size(cmd, 28, 120);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(pty.wait_for_output(b"Describe an outcome", Duration::from_secs(5)));

    // Step 1: Start Turn 1 in `Ask` mode and hold it Running via `turn1_gate`.
    pty.write(b"run turn 1 under ask\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Running",
        Duration::from_secs(5)
    ));
    // Toggle command palette with Ctrl+P (and close with Ctrl+P) while Running.
    pty.write(b"\x10");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Start a new session draft",
        Duration::from_secs(5)
    ));
    pty.write(b"\x10");
    assert!(wait_until(Duration::from_secs(5), || {
        !pty_screen_text(&pty.output(), 28, 120).contains("Start a new session draft")
    }));

    // Step 2a: Unobserved concurrent client switches mode to `auto_edit` (v1) BEFORE
    // enqueue: TUI's `QueueFollowUp` (`expected = Ask`) is rejected at enqueue with 409,
    // refreshes snapshot to `Auto-edit`, and restores the prompt for retry!
    let ext_db = Connection::open(scen.database_path()).unwrap();
    ext_db.busy_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        ext_db
            .execute(
                "UPDATE sessions SET permission_mode = 'auto_edit', permission_mode_version = 1 WHERE permission_mode_version = 0",
                [],
            )
            .unwrap(),
        1
    );
    pty.write(b"queued under ask must confirm\r");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Running · mock · Auto-edit",
            Duration::from_secs(10)
        ),
        "enqueue-time stale permission mode must restore prompt and sync Auto-edit:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );

    // Step 2b: Re-submit while Turn 1 is still Running under synchronized `Auto-edit` (`202`).
    pty.write(b"\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Follow-up queued",
        Duration::from_secs(5)
    ));

    // Step 3: While Turn 1 is still Running, another client's same-text user card
    // ("queued under ask must confirm") lands on an unrelated turn_id AND another
    // client switches the session's durable permission mode to `full_auto` (`v2`).
    // TUI must NOT mistake the foreign same-text card for its own `queue_id`, so it
    // preserves its tracked submission and restores the draft on `QueueStatus::Rejected`!
    let sess_id_str: String = ext_db
        .query_row("SELECT session_id FROM sessions LIMIT 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    let foreign_entry = serde_json::json!({
        "entry_id": "01900000-0000-7000-8000-000000000771",
        "sequence": 50,
        "turn_id": "01900000-0000-7000-8000-000000000772",
        "kind": "user",
        "text": "queued under ask must confirm",
        "payload": null,
        "source_key": "follow-up:01900000-0000-7000-8000-000000000772:user",
        "created_at_ms": 50
    });
    ext_db
        .execute(
            "INSERT INTO conversation_outbox(session_id,seq,entry_id,turn_id,kind,source_key,entry_json,created_at_ms) VALUES(?1,50,'01900000-0000-7000-8000-000000000771',NULL,'user','follow-up:01900000-0000-7000-8000-000000000772:user',?2,50)",
            rusqlite::params![sess_id_str, serde_json::to_string(&foreign_entry).unwrap()],
        )
        .unwrap();
    let updated_rows = ext_db
        .execute(
            "UPDATE sessions SET last_seq = 50, permission_mode = 'full_auto', permission_mode_version = 2 WHERE permission_mode_version = 1",
            [],
        )
        .unwrap();
    assert_eq!(updated_rows, 1);

    // Release Turn 1: the queued follow-up MUST NOT auto-execute under Full Auto;
    // TUI must notify the user and restore the prompt in the composer!
    turn1_gate.release();
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Permission mode changed to Full-auto mode; queued prompt restored",
            Duration::from_secs(10)
        ),
        "expected permission-change notice after Turn 1 completed:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "queued under ask must confirm",
            Duration::from_secs(5)
        ),
        "queued prompt must be restored in composer:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    assert_eq!(
        provider.requests().len(),
        1,
        "queued follow-up submitted under Ask must never auto-start after escalation to Full Auto"
    );

    // Explicit Enter re-confirms and runs Turn 2 under Full Auto.
    pty.write(b"\r");
    assert!(provider.wait_for_calls(2, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "turn 2 ran after explicit confirmation",
        Duration::from_secs(10)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Ready for follow-up",
        Duration::from_secs(10)
    ));

    // Rapid consecutive TUI switches (`/mode ask` -> `/mode auto-edit`) chain
    // through each response's own committed `(mode, version)` (`1 -> 2 -> 3`),
    // and submitting a prompt immediately behind `/mode ask` gates dispatch until
    // the server confirms the downgrade (`3 -> 4`), then `/mode auto-edit` -> `5`.
    pty.write(b"/mode ask\rgated prompt under ask\r");
    assert!(provider.wait_for_calls(3, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "turn 3 ran after downgrade confirmation",
        Duration::from_secs(10)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Ready for follow-up",
        Duration::from_secs(10)
    ));
    pty.write(b"/mode full-auto\r/mode auto-edit\r");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Permission mode set to Auto-edit mode",
            Duration::from_secs(10)
        ),
        "chained permission switch did not settle on Auto-edit:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    let (persisted_mode, persisted_ver): (String, i64) = ext_db
        .query_row(
            "SELECT permission_mode, permission_mode_version FROM sessions LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(persisted_mode, "auto_edit");
    assert_eq!(persisted_ver, 5);

    // Late receipt vs newer snapshot (`v7` observed via SSE while switch #1's `v6`
    // receipt settles): TUI must preserve the newer `('ask', 7)` state instead of
    // regressing to `('full_auto', 6)`, so a subsequent `/mode auto-edit` uses
    // `expected_permission_mode_version = 7` and commits `v8` cleanly!
    ext_db
        .execute_batch(
            "CREATE TRIGGER concurrent_client_ask_after_v6 \
             AFTER UPDATE OF permission_mode_version ON sessions \
             WHEN NEW.permission_mode_version = 6 \
             BEGIN \
                 UPDATE sessions SET permission_mode = 'ask', permission_mode_version = 7 \
                 WHERE session_id = NEW.session_id; \
             END;",
        )
        .unwrap();
    pty.write(b"/mode full-auto\r");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Ready for follow-up · mock",
            Duration::from_secs(10)
        ),
        "TUI must preserve newer v7 Ask snapshot over v6 FullAuto receipt:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    pty.write(b"/mode auto-edit\r");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Permission mode set to Auto-edit mode",
            Duration::from_secs(10)
        ),
        "subsequent switch from preserved v7 must commit v8 cleanly:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    let (v8_mode, v8_ver): (String, i64) = ext_db
        .query_row(
            "SELECT permission_mode, permission_mode_version FROM sessions LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(v8_mode, "auto_edit");
    assert_eq!(v8_ver, 8);

    // Unobserved concurrent client write (`v8 -> ('ask', 9)` without SSE refresh):
    // TUI's `/mode full-auto` (`expected = 8`) fails closed with 409 and preserves `ask`!
    let bumped = ext_db
        .execute(
            "UPDATE sessions SET permission_mode = 'ask', permission_mode_version = 9 WHERE permission_mode_version = 8",
            [],
        )
        .unwrap();
    assert_eq!(bumped, 1);
    pty.write(b"/mode full-auto\r");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Permission mode rejected",
            Duration::from_secs(10)
        ),
        "stale switch against unobserved concurrent write must receive 409:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    let (final_mode, final_ver): (String, i64) = ext_db
        .query_row(
            "SELECT permission_mode, permission_mode_version FROM sessions LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        final_mode, "ask",
        "concurrent client's Ask choice must not be overwritten"
    );
    assert_eq!(final_ver, 9);

    // Queued follow-up happy-path dispatch (`QueueStatus::Dispatched { turn_id }`)
    // clears `pending_submission` cleanly once the dispatched turn runs.
    pty.write(b"start turn 4\r");
    assert!(provider.wait_for_calls(4, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Running",
        Duration::from_secs(5)
    ));
    pty.write(b"queued turn 5 ok\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Follow-up queued",
        Duration::from_secs(5)
    ));
    turn4_gate.release();
    assert!(provider.wait_for_calls(5, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "turn 5 queued dispatched cleanly",
        Duration::from_secs(10)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Ready for follow-up",
        Duration::from_secs(10)
    ));

    // Cancellation while a follow-up is queued (`QueueStatus::Discarded`) restores
    // the draft to the composer and unlocks session switching + resubmission!
    pty.write(b"start turn 6\r");
    assert!(provider.wait_for_calls(6, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Running",
        Duration::from_secs(5)
    ));
    pty.write(b"queued before cancel\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Follow-up queued",
        Duration::from_secs(5)
    ));
    pty.write(b"/cancel\r");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Active turn ended before queued follow-up could run; prompt restored",
            Duration::from_secs(10)
        ),
        "expected discarded-queue restoration notice after cancel:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    turn6_gate.release();
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "1 queued follow-up prompt(s) were discarded",
        Duration::from_secs(10)
    ));
    // Open command palette (`Ctrl+P` = `b"\x10"`), select item 0 (`New` via `b"\r"`),
    // edit the preserved restored draft, and submit!
    assert!(!pty_screen_text(&pty.output(), 28, 120).contains("Start a new session draft"));
    pty.write(b"\x10");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Start a new session draft",
            Duration::from_secs(5)
        ),
        "palette did not open:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    pty.write(b"\r");
    assert!(
        wait_for_screen_text(&pty, 28, 120, "New session draft", Duration::from_secs(5)),
        "New did not switch to draft:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    pty.write(b" edited\r");
    assert!(
        provider.wait_for_calls(7, Duration::from_secs(5)),
        "expected call 7 (got {}):\n{}",
        provider.requests().len(),
        pty_screen_text(&pty.output(), 28, 120)
    );
    assert!(
        provider.requests()[6]
            .body
            .to_string()
            .contains("queued before cancel edited"),
        "expected edited restored draft in call 7 body: {}",
        provider.requests()[6].body
    );
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "turn 7 ran after cancel draft recovery",
        Duration::from_secs(10)
    ));

    provider.assert_consumed();
    pty.write(F10);
    if !pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(3)) {
        pty.write(F10);
        assert!(pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(10)));
    }
    assert!(pty.finish(Duration::from_secs(10)).0.success());

    // Resuming a valid UUID from a different workspace sharing the same global store
    // rejects cross-workspace access cleanly (`exact_session_catalog`).
    let other_ws = tempfile::tempdir().unwrap();
    std::fs::create_dir(other_ws.path().join(".git")).unwrap();
    let mut foreign_cmd = scen.command(&["tui"]);
    foreign_cmd
        .current_dir(other_ws.path())
        .env("TEST_OPENAI_KEY", "queued-perm-secret");
    let mut foreign_pty = PtySession::spawn_with_size(foreign_cmd, 28, 120);
    assert!(foreign_pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    foreign_pty.write(format!("/resume {sess_id_str}\r").as_bytes());
    let (foreign_status, foreign_out) = foreign_pty.finish(Duration::from_secs(10));
    assert!(!foreign_status.success());
    assert!(
        String::from_utf8_lossy(&foreign_out).contains("belongs to another workspace"),
        "output={}",
        String::from_utf8_lossy(&foreign_out)
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_queued_dispatch_and_semantic_compaction_keep_composer_submittable() {
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let scen = Scenario::new();
    let turn1_gate = ReplyGate::new();
    let turn4_gate = ReplyGate::new();
    let turn6_gate = ReplyGate::new();
    let peer_gate = ReplyGate::new();
    let turn9_gate = ReplyGate::new();
    let queued_cancel_gate = ReplyGate::new();
    let bg_disp_gate = ReplyGate::new();
    let bg_rej_gate = ReplyGate::new();
    let cancel_gate = ReplyGate::new();
    let provider = ScriptedProvider::start([
        ProviderReply::completion(&format!("turn 1 answer {}", "y".repeat(700))).gated(&turn1_gate),
        ProviderReply::completion(&format!("turn 2 dispatched from queue {}", "z".repeat(700))),
        ProviderReply::completion("Summary covering turn 1 and queued turn 2."),
        ProviderReply::completion("turn 3 submitted cleanly after compaction"),
        ProviderReply::completion("turn 4 answer").gated(&turn4_gate),
        ProviderReply::completion("turn 5 immediate recovery answer"),
        ProviderReply::completion("turn 6 answer").gated(&turn6_gate),
        ProviderReply::completion("turn 7 ran once on server"),
        ProviderReply::completion("peer turn while ready answer").gated(&peer_gate),
        ProviderReply::completion("turn 8 final answer"),
        ProviderReply::completion("turn 9 answer").gated(&turn9_gate),
        ProviderReply::completion("turn 10 background status answer"),
        ProviderReply::completion("turn 11a answer before queued cancel")
            .gated(&queued_cancel_gate),
        ProviderReply::completion("turn 11c setup answer").gated(&bg_disp_gate),
        ProviderReply::completion("turn 11c bg dispatched answer"),
        ProviderReply::completion("turn 11d setup answer").gated(&bg_rej_gate),
        ProviderReply::completion("turn 11e confirmed after rejection"),
        ProviderReply::completion("turn 11 answer before cancel").gated(&cancel_gate),
    ]);
    let endpoint = provider.endpoint();
    std::fs::create_dir_all(scen.home().join(".latte")).unwrap();
    std::fs::write(
        scen.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{endpoint:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}}}}}},verification:{{argv:["/usr/bin/true"]}},session:{{max_request_bytes:5600,max_input_bytes:5600,reserved_output_bytes:1,context_cap_bytes:65536,provider_timeout_ms:60000,compaction:{{enabled:true,max_summary_source_bytes:8192,trigger_ratio:100}}}}}}"#
        ),
    )
    .unwrap();

    // Forward HTTP proxy sitting in front of `latte-code tui`'s embedded server so we can
    // deterministically drop HTTP 202 responses after the server has accepted `POST /queue`.
    let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    let proxy_stop = Arc::new(AtomicBool::new(false));
    let drop_next_queue_202 = Arc::new(AtomicBool::new(false));
    let fail_queue_probes = Arc::new(AtomicBool::new(false));
    let drop_sse_stream = Arc::new(AtomicBool::new(false));
    let captured_session: Arc<std::sync::Mutex<Option<(u16, String, String)>>> =
        Arc::new(std::sync::Mutex::new(None));
    let proxy_stop_bg = Arc::clone(&proxy_stop);
    let drop_bg = Arc::clone(&drop_next_queue_202);
    let fail_probes_bg = Arc::clone(&fail_queue_probes);
    let drop_sse_bg = Arc::clone(&drop_sse_stream);
    let captured_bg = Arc::clone(&captured_session);
    let proxy_thread = std::thread::spawn(move || {
        while !proxy_stop_bg.load(Ordering::Acquire) {
            let Ok((mut client, _)) = proxy_listener.accept() else {
                break;
            };
            if proxy_stop_bg.load(Ordering::Acquire) {
                break;
            }
            let drop_flag = Arc::clone(&drop_bg);
            let fail_probes_flag = Arc::clone(&fail_probes_bg);
            let drop_sse_flag = Arc::clone(&drop_sse_bg);
            let captured_slot = Arc::clone(&captured_bg);
            let _ = std::thread::spawn(move || {
                let _ = client.set_read_timeout(Some(Duration::from_secs(5)));
                let mut raw = Vec::with_capacity(4096);
                let mut chunk = [0_u8; 4096];
                let hdr_end = loop {
                    let Ok(n) = client.read(&mut chunk) else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                };
                let hdr_str = String::from_utf8_lossy(&raw[..hdr_end]).into_owned();
                let mut lines = hdr_str.lines();
                let Some(req_line) = lines.next() else {
                    return;
                };
                let mut parts = req_line.split_whitespace();
                let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
                    return;
                };
                let content_len = hdr_str
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len() < hdr_end + 4 + content_len {
                    let Ok(n) = client.read(&mut chunk) else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                }
                let body = &raw[hdr_end + 4..raw.len().min(hdr_end + 4 + content_len)];
                let (target_port, path) =
                    if let Some(rest) = target.strip_prefix("http://127.0.0.1:") {
                        let slash = rest.find('/').unwrap_or(rest.len());
                        let Ok(p) = rest[..slash].parse::<u16>() else {
                            return;
                        };
                        let path = if slash < rest.len() {
                            &rest[slash..]
                        } else {
                            "/"
                        };
                        (p, path.to_owned())
                    } else {
                        let Some(p) = hdr_str.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("host")
                                .then(|| v.trim().rsplit_once(':')?.1.parse::<u16>().ok())
                                .flatten()
                        }) else {
                            return;
                        };
                        (p, target.to_owned())
                    };
                if let Some(rest) = path.strip_prefix("/v1/sessions/") {
                    let sid = rest.split('/').next().unwrap_or_default();
                    if !sid.is_empty()
                        && let Some(auth) = hdr_str.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("authorization")
                                .then(|| v.trim().to_owned())
                        })
                    {
                        *captured_slot.lock().unwrap() = Some((target_port, auth, sid.to_owned()));
                    }
                }
                if method == "GET"
                    && path.contains("/queue/")
                    && fail_probes_flag.load(Ordering::SeqCst)
                {
                    let err_body = r#"{"error":{"type":"failed","message":"503"}}"#;
                    let _ = write!(
                        client,
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                        err_body.len()
                    );
                    return;
                }
                let mut out_req = format!("{method} {path} HTTP/1.1\r\n");
                for h in lines {
                    if !h.to_ascii_lowercase().starts_with("connection:")
                        && !h.to_ascii_lowercase().starts_with("proxy-connection:")
                    {
                        out_req.push_str(h);
                        out_req.push_str("\r\n");
                    }
                }
                out_req.push_str("Connection: close\r\n\r\n");
                let Ok(mut upstream) = std::net::TcpStream::connect(("127.0.0.1", target_port))
                else {
                    return;
                };
                if upstream.write_all(out_req.as_bytes()).is_err()
                    || upstream.write_all(body).is_err()
                    || upstream.flush().is_err()
                {
                    return;
                }
                if method == "POST"
                    && path.ends_with("/queue")
                    && drop_flag.swap(false, Ordering::SeqCst)
                {
                    let mut sink = Vec::new();
                    let _ = upstream.read_to_end(&mut sink);
                    // Drop `client` without returning the 202 acknowledgement!
                    return;
                }
                if method == "GET" && path.ends_with("/events") {
                    let _ = client.set_read_timeout(None);
                    let _ = upstream.set_read_timeout(Some(Duration::from_millis(80)));
                    let mut reader = BufReader::new(upstream);
                    let mut hdr_line = String::new();
                    loop {
                        hdr_line.clear();
                        match reader.read_line(&mut hdr_line) {
                            Ok(0) | Err(_) => return,
                            Ok(_) => {
                                if client.write_all(hdr_line.as_bytes()).is_err() {
                                    return;
                                }
                                if hdr_line == "\r\n" || hdr_line == "\n" {
                                    let _ = client.flush();
                                    break;
                                }
                            }
                        }
                    }
                    let mut size_line = String::new();
                    loop {
                        if drop_sse_flag.swap(false, Ordering::SeqCst) {
                            let _ = client.write_all(b"0\r\n\r\n");
                            let _ = client.flush();
                            break;
                        }
                        size_line.clear();
                        match reader.read_line(&mut size_line) {
                            Ok(0) => break,
                            Ok(_) => {
                                let hex = size_line.trim().split(';').next().unwrap_or_default();
                                let Ok(chunk_len) = usize::from_str_radix(hex, 16) else {
                                    break;
                                };
                                if chunk_len == 0 {
                                    let _ = client.write_all(b"0\r\n\r\n");
                                    let _ = client.flush();
                                    break;
                                }
                                let _ = reader
                                    .get_mut()
                                    .set_read_timeout(Some(Duration::from_secs(5)));
                                let mut payload = vec![0_u8; chunk_len];
                                let mut crlf = [0_u8; 2];
                                if reader.read_exact(&mut payload).is_err()
                                    || reader.read_exact(&mut crlf).is_err()
                                {
                                    break;
                                }
                                let _ = reader
                                    .get_mut()
                                    .set_read_timeout(Some(Duration::from_millis(80)));
                                let suppress = fail_probes_flag.load(Ordering::SeqCst)
                                    && String::from_utf8_lossy(&payload)
                                        .contains("event: queue_status");
                                if !suppress
                                    && (client.write_all(size_line.as_bytes()).is_err()
                                        || client.write_all(&payload).is_err()
                                        || client.write_all(&crlf).is_err()
                                        || client.flush().is_err())
                                {
                                    break;
                                }
                            }
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) => {}
                            Err(_) => break,
                        }
                    }
                    return;
                }
                let _ = std::io::copy(&mut upstream, &mut client);
            });
        }
    });

    let mut cmd = scen.command(&["tui"]);
    cmd.env("TEST_OPENAI_KEY", "compact-queue-e2e-key")
        .env("HTTP_PROXY", format!("http://127.0.0.1:{proxy_port}"))
        .env_remove("NO_PROXY")
        .env_remove("no_proxy");
    let mut pty = PtySession::spawn_with_size(cmd, 28, 120);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Describe an outcome",
        Duration::from_secs(5)
    ));

    pty.write(b"first compactable turn\r");
    assert!(provider.wait_for_calls(1, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Running",
        Duration::from_secs(5)
    ));

    // 1. Server enqueues `queue_id`, HTTP 202 is lost, and status probes fail:
    //    TUI displays `"Queue delivery uncertain ... verify transcript before resending"`,
    //    then user retries with Enter reusing `queue_id` so the prompt runs ONLY ONCE!
    fail_queue_probes.store(true, Ordering::SeqCst);
    drop_next_queue_202.store(true, Ordering::SeqCst);
    pty.write(b"second queued turn before compact\r");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Queue delivery uncertain",
            Duration::from_secs(10)
        ),
        "expected uncertain queue delivery banner:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    assert!(!pty_screen_text(&pty.output(), 28, 120).contains("Unable to persist submission"));
    fail_queue_probes.store(false, Ordering::SeqCst);
    pty.write(b"\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Follow-up queued",
        Duration::from_secs(5)
    ));

    // 2. Release turn 1 so deduplicated turn 2 dispatches once, compact history (`/compact`),
    //    and submit turn 3 through the live TUI composer.
    turn1_gate.release();
    assert!(provider.wait_for_calls(2, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "turn 2 dispatched from queue",
        Duration::from_secs(10)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Ready for follow-up",
        Duration::from_secs(10)
    ));
    pty.write(b"/compact\r");
    assert!(provider.wait_for_calls(3, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Summary covering turn 1 and queued turn 2.",
        Duration::from_secs(10)
    ));

    pty.write(b"turn 3 after compaction\r");
    assert!(provider.wait_for_calls(4, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "turn 3 submitted cleanly after compaction",
        Duration::from_secs(10)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Ready for follow-up",
        Duration::from_secs(10)
    ));

    // 3. Lost 202 when immediate `GET /queue/{id}` probe succeeds recovers transparently.
    pty.write(b"start turn 4\r");
    assert!(provider.wait_for_calls(5, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Running",
        Duration::from_secs(5)
    ));
    drop_next_queue_202.store(true, Ordering::SeqCst);
    pty.write(b"turn 5 immediate recovery\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Follow-up queued",
        Duration::from_secs(5)
    ));
    turn4_gate.release();
    assert!(provider.wait_for_calls(6, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "turn 5 immediate recovery answer",
        Duration::from_secs(10)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Ready for follow-up",
        Duration::from_secs(10)
    ));

    // 4. Lost 202 + failed probe where queued turn 7 finishes on server BEFORE user retries:
    //    pressing Enter when `Ready` reconciles `Dispatched` via `queue_id` without a duplicate turn!
    pty.write(b"start turn 6\r");
    assert!(provider.wait_for_calls(7, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Running",
        Duration::from_secs(5)
    ));
    fail_queue_probes.store(true, Ordering::SeqCst);
    drop_next_queue_202.store(true, Ordering::SeqCst);
    pty.write(b"turn 7 already dispatched\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Queue delivery uncertain",
        Duration::from_secs(10)
    ));
    turn6_gate.release();
    assert!(provider.wait_for_calls(8, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "turn 7 ran once on server",
        Duration::from_secs(10)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Complete",
        Duration::from_secs(10)
    ));
    // Pressing Enter while probes are STILL failing keeps `uncertain_queue_retry` intact
    // (`spawn_tui_follow_up_action` -> `Err` -> `queue_uncertain`).
    let before_flaky_enter = pty.output().len();
    pty.write(b"\r");
    assert!(pty.wait_for_growth(before_flaky_enter, Duration::from_secs(5)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Queue delivery uncertain",
        Duration::from_secs(10)
    ));
    assert_eq!(provider.requests().len(), 8);
    // Finding #1 regression: BEFORE the user presses Enter again, a peer client starts a new turn
    // so the session transitions `Ready -> Running`. Pressing Enter while `Running` must STILL
    // reuse the original `queue_id` and reconcile against turn 7 without executing it twice!
    let (srv_port, srv_auth, srv_sid) = captured_session
        .lock()
        .unwrap()
        .clone()
        .expect("captured embedded server session");
    let peer_rev = {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", srv_port)).unwrap();
        write!(
            s,
            "GET /v1/sessions/{srv_sid} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {srv_auth}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        let json_str = resp.split_once("\r\n\r\n").unwrap().1;
        let v: serde_json::Value = serde_json::from_str(json_str).unwrap();
        v["snapshot"]["revision"].as_u64().unwrap()
    };
    {
        let peer_cid = "01900000-0000-7000-8000-000000009991";
        let peer_body = serde_json::json!({
            "command_id": peer_cid,
            "prompt": "peer turn while ready",
            "expected_session_revision": peer_rev,
        })
        .to_string();
        let mut s = std::net::TcpStream::connect(("127.0.0.1", srv_port)).unwrap();
        write!(
            s,
            "POST /v1/sessions/{srv_sid}/follow-up HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {srv_auth}\r\nIdempotency-Key: {peer_cid}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{peer_body}",
            peer_body.len()
        )
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 202"),
            "peer follow-up failed: {resp}"
        );
    }
    assert!(provider.wait_for_calls(9, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Running",
        Duration::from_secs(10)
    ));
    fail_queue_probes.store(false, Ordering::SeqCst);
    // Pressing Enter while `Running` reuses the preserved `queue_id`, replays `position == 0`,
    // and reconciles turn 7 without enqueuing a duplicate item behind the peer turn!
    pty.write(b"\r");
    assert!(wait_until(Duration::from_secs(10), || {
        !pty_screen_text(&pty.output(), 28, 120).contains("Queue delivery uncertain")
    }));
    peer_gate.release();
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "peer turn while ready answer",
        Duration::from_secs(10)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Ready for follow-up",
        Duration::from_secs(10)
    ));
    assert_eq!(
        provider.requests().len(),
        9,
        "turn 7 prompt must NOT execute a second time after Ready -> Running retry"
    );
    // Subsequent fresh prompt runs cleanly as call #10!
    pty.write(b"turn 8 final confirmation\r");
    assert!(provider.wait_for_calls(10, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "turn 8 final answer",
        Duration::from_secs(10)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Ready for follow-up",
        Duration::from_secs(10)
    ));

    // 5. Background SSE resync while `uncertain_queue_retry` is waiting in composer:
    //    (a) `Queued` promotes back to tracked pending submission and runs cleanly;
    //    (b) `Queued` followed by cancellation (`Discarded`) restores the original prompt to composer;
    //    (c) Direct `Discarded` while still uncertain updates notice and preserves draft!
    pty.write(b"start turn 9\r");
    assert!(provider.wait_for_calls(11, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Running",
        Duration::from_secs(5)
    ));
    fail_queue_probes.store(true, Ordering::SeqCst);
    drop_next_queue_202.store(true, Ordering::SeqCst);
    pty.write(b"turn 10 background reconcile\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Queue delivery uncertain",
        Duration::from_secs(10)
    ));
    fail_queue_probes.store(false, Ordering::SeqCst);
    drop_sse_stream.store(true, Ordering::SeqCst);
    assert!(wait_until(Duration::from_secs(10), || {
        !pty_screen_text(&pty.output(), 28, 120).contains("Queue delivery uncertain")
    }));
    turn9_gate.release();
    assert!(provider.wait_for_calls(12, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "turn 10 background status answer",
        Duration::from_secs(10)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Ready for follow-up",
        Duration::from_secs(10)
    ));

    // (b) Finding #2 regression: background probe observes `Queued` (clearing composer), then
    //     cancellation discards the queued item -> original prompt MUST return to composer!
    pty.write(b"start turn 11a\r");
    assert!(provider.wait_for_calls(13, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Running",
        Duration::from_secs(5)
    ));
    fail_queue_probes.store(true, Ordering::SeqCst);
    drop_next_queue_202.store(true, Ordering::SeqCst);
    pty.write(b"turn 11b restored after queued cancel\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Queue delivery uncertain",
        Duration::from_secs(10)
    ));
    fail_queue_probes.store(false, Ordering::SeqCst);
    drop_sse_stream.store(true, Ordering::SeqCst);
    assert!(wait_until(Duration::from_secs(10), || {
        let screen = pty_screen_text(&pty.output(), 28, 120);
        !screen.contains("Queue delivery uncertain")
            && !screen.contains("turn 11b restored after queued cancel")
    }));
    pty.write(CTRL_C);
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "1 queued follow-up prompt(s) were discarded",
        Duration::from_secs(10)
    ));
    queued_cancel_gate.release();
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Active turn ended before queued follow-up could run; prompt restored",
        Duration::from_secs(10)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "turn 11b restored after queued cancel",
        Duration::from_secs(10)
    ));
    // Clear restored draft and open `/new` session after terminal cancel before scenarios (c-e).
    pty.write(b"\x15/new\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "New session draft",
        Duration::from_secs(5)
    ));

    // (c) Background SSE resync observing `Dispatched` and `Rejected` while `uncertain_queue_retry` is active:
    pty.write(b"start turn 11c\r");
    assert!(provider.wait_for_calls(14, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Running",
        Duration::from_secs(5)
    ));
    fail_queue_probes.store(true, Ordering::SeqCst);
    drop_next_queue_202.store(true, Ordering::SeqCst);
    pty.write(b"turn 11c bg dispatched\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Queue delivery uncertain",
        Duration::from_secs(10)
    ));
    bg_disp_gate.release();
    assert!(provider.wait_for_calls(15, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "turn 11c bg dispatched answer",
        Duration::from_secs(10)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Complete",
        Duration::from_secs(10)
    ));
    fail_queue_probes.store(false, Ordering::SeqCst);
    drop_sse_stream.store(true, Ordering::SeqCst);
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Ready for follow-up",
        Duration::from_secs(10)
    ));
    assert!(wait_until(Duration::from_secs(10), || {
        let screen = pty_screen_text(&pty.output(), 28, 120);
        !screen.contains("Queue delivery uncertain") && screen.contains("Enter send")
    }));

    pty.write(b"start turn 11d\r");
    assert!(provider.wait_for_calls(16, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Running",
        Duration::from_secs(5)
    ));
    fail_queue_probes.store(true, Ordering::SeqCst);
    drop_next_queue_202.store(true, Ordering::SeqCst);
    pty.write(b"turn 11e bg rejected\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Queue delivery uncertain",
        Duration::from_secs(10)
    ));
    {
        let (srv_port2, srv_auth2, srv_sid2) = captured_session.lock().unwrap().clone().unwrap();
        let pm_body = serde_json::json!({
            "permission_mode": "full_auto",
            "expected_permission_mode_version": 0,
        })
        .to_string();
        let mut s = std::net::TcpStream::connect(("127.0.0.1", srv_port2)).unwrap();
        write!(
            s,
            "POST /v1/sessions/{srv_sid2}/permission-mode HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {srv_auth2}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{pm_body}",
            pm_body.len()
        )
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"), "pm switch failed: {resp}");
    }
    bg_rej_gate.release();
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Complete",
        Duration::from_secs(10)
    ));
    fail_queue_probes.store(false, Ordering::SeqCst);
    drop_sse_stream.store(true, Ordering::SeqCst);
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Permission mode changed to Full-auto mode; queued prompt restored for confirmation",
        Duration::from_secs(10)
    ));
    pty.write(b"\r");
    assert!(provider.wait_for_calls(17, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "turn 11e confirmed after rejection",
        Duration::from_secs(10)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Ready for follow-up",
        Duration::from_secs(10)
    ));

    // (d) `/cancel` clears composer while uncertain, then `Discarded` restores the prompt text!
    pty.write(b"start turn 11\r");
    assert!(provider.wait_for_calls(18, Duration::from_secs(10)));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Running",
        Duration::from_secs(5)
    ));
    fail_queue_probes.store(true, Ordering::SeqCst);
    drop_next_queue_202.store(true, Ordering::SeqCst);
    pty.write(b"turn 12 discarded draft\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Queue delivery uncertain",
        Duration::from_secs(10)
    ));
    pty.write(b"\x15/cancel\r");
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "1 queued follow-up prompt(s) were discarded",
        Duration::from_secs(10)
    ));
    cancel_gate.release();
    fail_queue_probes.store(false, Ordering::SeqCst);
    drop_sse_stream.store(true, Ordering::SeqCst);
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Active turn ended before queued follow-up could run; prompt restored",
        Duration::from_secs(10)
    ));
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "turn 12 discarded draft",
        Duration::from_secs(10)
    ));
    provider.assert_consumed();

    pty.write(F10);
    if !pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(3)) {
        pty.write(F10);
        assert!(pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(10)));
    }
    assert!(pty.finish(Duration::from_secs(10)).0.success());
    proxy_stop.store(true, Ordering::Release);
    let _ = std::net::TcpStream::connect(("127.0.0.1", proxy_port));
    let _ = proxy_thread.join();
}

#[test]
#[allow(clippy::too_many_lines)]
fn cancelled_input_summary_unlocks_same_tui_to_answer_second_input_request() {
    let scenario = Scenario::new();
    let sum_gate = crate::e2e_suite::support::ReplyGate::new();
    let provider = ScriptedProvider::start([
        // Session A: Turn 1 + Turn 2 summary + Turn 2 `waiting_input`
        ProviderReply::completion(&"A".repeat(2_000)),
        ProviderReply::completion(&"B".repeat(3_700)),
        ProviderReply::input_request("req-a", "First input?", false),
        // Session B: Turn 1 `waiting_input`
        ProviderReply::input_request("req-b", "Second input?", false),
        // Session A: gated pre-continuation summarizer cancelled before commit
        ProviderReply::completion("late cancelled summary").gated(&sum_gate),
        // Session B: continuation after the SAME TUI answers `req-b`
        ProviderReply::completion("second input accepted"),
    ]);
    let endpoint = provider.endpoint();
    std::fs::create_dir_all(scenario.home().join(".latte")).unwrap();
    std::fs::write(
        scenario.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{
                version: 1,
                default_model: "main/mock",
                providers: {{
                    main: {{
                        type: "openai-chat",
                        models: ["mock"],
                        endpoint: {endpoint:?},
                        api_key: {{ source: "env", name: "TEST_OPENAI_KEY" }},
                        compatibility_input_request: true,
                        max_attempts: 1
                    }}
                }},
                verification: {{ argv: ["/bin/pwd"] }},
                session: {{
                    max_request_bytes: 5600,
                    max_input_bytes: 5600,
                    reserved_output_bytes: 1,
                    context_cap_bytes: 65536,
                    provider_timeout_ms: 60000,
                    compaction: {{
                        enabled: true,
                        max_summary_source_bytes: 8192
                    }}
                }}
            }}"#
        ),
    )
    .unwrap();
    let server = super::checkpoint_boundary::ServeChild::start(&scenario);
    let url = format!("http://127.0.0.1:{}", server.port);
    let root = scenario.root().to_string_lossy().into_owned();
    let (_, ws_body) = server.request(
        "POST",
        "/v1/workspaces",
        Some(&server.token),
        Some(&serde_json::json!({ "path": root })),
        &[],
    );
    let ws_id = ws_body["workspace_id"].as_str().unwrap().to_string();
    let (_, bindings_body) = server.request(
        "GET",
        &format!("/v1/workspaces/{ws_id}/bindings"),
        Some(&server.token),
        None,
        &[],
    );
    let binding = bindings_body["bindings"][0]["binding"].clone();

    // Seed Session A (`waiting_input` with large history so answering triggers summarization).
    let (st_a, body_a) = server.create_session(&ws_id, &"x".repeat(3_000), &binding);
    assert_eq!(st_a, 202);
    let sid_a = body_a["session_id"].as_str().unwrap().to_string();
    let mut rev_a = None;
    for _ in 0..200 {
        let (st, b) = server.request(
            "GET",
            &format!("/v1/sessions/{sid_a}"),
            Some(&server.token),
            None,
            &[],
        );
        if st == 200 && b["snapshot"]["lifecycle"].as_str() == Some("ready") {
            rev_a = b["snapshot"]["revision"].as_u64();
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let follow_cmd = "01900000-0000-7000-8000-00000000a101";
    let (f_st, _) = server.request(
        "POST",
        &format!("/v1/sessions/{sid_a}/follow-up"),
        Some(&server.token),
        Some(&serde_json::json!({
            "command_id": follow_cmd,
            "prompt": "second",
            "expected_session_revision": rev_a.unwrap(),
        })),
        &[("Idempotency-Key", follow_cmd)],
    );
    assert_eq!(f_st, 202);
    let mut coords_a = None;
    for _ in 0..200 {
        let (st, b) = server.request(
            "GET",
            &format!("/v1/sessions/{sid_a}"),
            Some(&server.token),
            None,
            &[],
        );
        if st == 200 && b["snapshot"]["lifecycle"].as_str() == Some("waiting_input") {
            coords_a = Some((
                b["snapshot"]["revision"].as_u64().unwrap(),
                b["snapshot"]["pending"]["expected_turn_revision"]
                    .as_u64()
                    .unwrap(),
            ));
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let (srev_a, trev_a) = coords_a.expect("sid_a never parked at waiting_input");

    // Seed Session B (`waiting_input`).
    let (st_b, body_b) = server.create_session(&ws_id, "ask second session", &binding);
    assert_eq!(st_b, 202);
    let sid_b = body_b["session_id"].as_str().unwrap().to_string();
    assert!(wait_until(Duration::from_secs(10), || {
        let (st, b) = server.request(
            "GET",
            &format!("/v1/sessions/{sid_b}"),
            Some(&server.token),
            None,
            &[],
        );
        st == 200 && b["snapshot"]["lifecycle"].as_str() == Some("waiting_input")
    }));
    let _ = (url, srev_a, trev_a);
    drop(server);

    // Launch ONE TUI session over the durable database containing `sid_a` and `sid_b`.
    let mut cmd = scenario.command(&["tui"]);
    cmd.env("TEST_OPENAI_KEY", "e2e-server-secret");
    let mut pty = PtySession::spawn_with_size(cmd, 28, 120);
    assert!(pty.wait_for_output(TUI_READY, Duration::from_secs(10)));

    // 1) Resume `sid_a` and submit an answer that triggers pre-continuation summarization.
    pty.write(format!("/resume {sid_a}\r").as_bytes());
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "First input?",
        Duration::from_secs(10)
    ));
    pty.write(b"cancelled-answer\r");
    assert!(
        provider.wait_for_calls(5, Duration::from_secs(10)),
        "TUI input submission did not enter summarizer"
    );

    // Cancel `sid_a` via `Ctrl+C` while `POST /input` is summarizing (`OpenAiProvider`
    // aborts the pending HTTP request on `context.cancellation` and `provide_input`
    // returns 409 `InputCancelled`, clearing `pending_input_submission`).
    pty.write(b"\x03");
    assert!(
        wait_for_screen_text(
            &pty,
            28,
            120,
            "Input was not submitted",
            Duration::from_secs(10)
        ),
        "TUI never reported unsubmitted cancelled input; screen:\n{}",
        pty_screen_text(&pty.output(), 28, 120)
    );
    sum_gate.release();

    // 2) Without restarting the TUI, switch to `sid_b` and answer its `waiting_input` request!
    pty.write(format!("/resume {sid_b}\r").as_bytes());
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "Second input?",
        Duration::from_secs(10)
    ));
    pty.write(b"second-session-answer\r");
    assert!(
        provider.wait_for_calls(6, Duration::from_secs(10)),
        "same TUI failed to submit answer on second session after cancelled input"
    );
    assert!(wait_for_screen_text(
        &pty,
        28,
        120,
        "second input accepted",
        Duration::from_secs(10)
    ));
    provider.assert_consumed();

    pty.write(F10);
    if !pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(3)) {
        pty.write(F10);
        assert!(pty.wait_for_output(b"\x1b[?1049l", Duration::from_secs(10)));
    }
    assert!(pty.finish(Duration::from_secs(10)).0.success());
}
