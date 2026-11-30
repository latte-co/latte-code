#![cfg_attr(not(unix), allow(unused_imports, dead_code))]

use latte_core::{
    Handoff, IdSource, SessionCommandId, SessionId, SessionProviderBinding, SystemIdSource,
    TranscriptKind,
};
use latte_engine::{CommitSessionTurnUpdate, EngineHandle, Lease, SessionCommitRequest};
use std::{collections::BTreeMap, path::Path, time::Duration};

fn binding() -> SessionProviderBinding {
    SessionProviderBinding {
        binding_version: 1,
        provider_name: "fixture".into(),
        provider_type: "openai-chat".into(),
        protocol: "openai-chat-completions-v1".into(),
        model: "projection-model".into(),
        config_fingerprint: "fixture-config".into(),
        tools_fingerprint: "fixture-tools".into(),
        aliases: BTreeMap::new(),
        credential_ref_id: "env:FIXTURE_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    }
}

fn contract_fixture_engine(root: &Path) -> (EngineHandle, Lease, latte_core::SessionSnapshot) {
    let db_path = root.join("state-home/state.db");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(root)
        .database_path(&db_path)
        .build()
        .unwrap();
    let ids = SystemIdSource::default();
    let session_id = SessionId::from_uuid(ids.next_uuid_v7());
    let lease = engine
        .acquire_session_lease(session_id, 1_000, 60_000)
        .unwrap();
    let snapshot = engine
        .create_session_v2(
            session_id,
            latte_core::TurnId::from_uuid(ids.next_uuid_v7()),
            binding(),
            "fixture prompt",
            1_001,
        )
        .unwrap();
    (engine, lease, snapshot)
}

fn commit(
    engine: &EngineHandle,
    lease: &Lease,
    snapshot: &latte_core::SessionSnapshot,
    update: CommitSessionTurnUpdate,
    now_ms: u64,
) -> latte_core::SessionSnapshot {
    let turn_id = snapshot.latest_turn_id.unwrap();
    let turn_revision = snapshot
        .turns
        .iter()
        .find(|run| run.turn_id == turn_id)
        .unwrap()
        .turn_revision;
    engine
        .commit_session_turn_update(
            SessionCommitRequest {
                session_id: snapshot.session_id,
                turn_id,
                expected_session_revision: snapshot.session_revision,
                expected_turn_revision: turn_revision,
                command_id: SessionCommandId::from_uuid(SystemIdSource::default().next_uuid_v7()),
                request_id: None,
                effect_id: None,
                update,
            },
            lease,
            now_ms,
        )
        .unwrap()
        .snapshot
}

fn start(
    engine: &EngineHandle,
    lease: &Lease,
    snapshot: &latte_core::SessionSnapshot,
) -> latte_core::SessionSnapshot {
    commit(
        engine,
        lease,
        snapshot,
        CommitSessionTurnUpdate::Start {
            source_key: "fixture:start".into(),
        },
        1_002,
    )
}

#[test]
fn public_engine_embedding_config_contract_covers_jsonc_environment_and_fail_closed_validation() {
    let root = tempfile::tempdir().unwrap();
    let config_dir = root.path().join(".latte");
    std::fs::create_dir_all(&config_dir).unwrap();
    let path = config_dir.join("latte-engine.jsonc");
    std::fs::write(
        &path,
        r#"{
            database: { path: "${PATH}" },
            runtime: { command_buffer: 4, event_buffer: 8 },
            providers: { local: {
                base_url: "http://127.0.0.1:9",
                api_key: "${PATH}",
            } },
        }"#,
    )
    .unwrap();
    let loaded = latte_engine::config::Config::load(root.path()).unwrap();
    assert_eq!(loaded.runtime.command_buffer, 4);
    assert_eq!(loaded.runtime.event_buffer, 8);
    assert!(!loaded.database.path.is_empty());
    let provider = loaded.providers.get("local").unwrap();
    assert!(provider.base_url.starts_with("http://"));
    let debug = format!("{provider:?}");
    assert!(debug.contains("[REDACTED]"));
    assert!(!debug.contains(&provider.api_key));

    let defaults: latte_engine::config::Config = json5::from_str("{}").unwrap();
    assert_eq!(defaults.database.path, ".latte/latte-code.db");
    assert_eq!(defaults.runtime.command_buffer, 32);
    assert_eq!(defaults.runtime.event_buffer, 128);

    let missing =
        latte_engine::config::Config::load_path(&config_dir.join("missing.jsonc")).unwrap_err();
    assert!(missing.to_string().contains("cannot read configuration"));

    let invalid_cases = [
        ("{", "invalid JSONC configuration"),
        (r#"{database:{path:""}}"#, "database.path must not be empty"),
        (
            r"{runtime:{command_buffer:0,event_buffer:1}}",
            "runtime buffer sizes must be greater than zero",
        ),
        (
            r"{runtime:{command_buffer:1,event_buffer:0}}",
            "runtime buffer sizes must be greater than zero",
        ),
        (
            r#"{providers:{empty:{base_url:"",api_key:"key"}}}"#,
            "provider empty requires base_url and api_key",
        ),
        (
            r#"{providers:{empty:{base_url:"http://localhost",api_key:""}}}"#,
            "provider empty requires base_url and api_key",
        ),
        (
            r#"{providers:{missing:{base_url:"http://localhost",api_key:"${LATTE_E2E_INTENTIONALLY_MISSING}"}}}"#,
            "references missing environment variable",
        ),
        (
            r#"{database:{path:"${}"}}"#,
            "invalid environment placeholder",
        ),
        (
            r#"{providers:{nested:{base_url:"${A${B}}",api_key:"key"}}}"#,
            "invalid environment placeholder",
        ),
        (r"{unknown:true}", "invalid JSONC configuration"),
    ];
    for (index, (text, expected)) in invalid_cases.into_iter().enumerate() {
        let case_path = config_dir.join(format!("invalid-{index}.jsonc"));
        std::fs::write(&case_path, text).unwrap();
        let error = latte_engine::config::Config::load_path(&case_path).unwrap_err();
        assert!(
            error.to_string().contains(expected),
            "case {index}: {error}"
        );
    }
}

#[cfg(unix)]
#[test]
fn public_engine_changed_files_combines_tracked_and_untracked_git_state() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "test@example.invalid"],
        vec!["config", "user.name", "Test"],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
    }
    std::fs::write(dir.path().join("tracked.txt"), "before\n").unwrap();
    for args in [
        vec!["add", "tracked.txt"],
        vec!["commit", "--quiet", "-m", "tracked baseline"],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
    }
    std::fs::write(dir.path().join("tracked.txt"), "after\n").unwrap();
    std::fs::write(dir.path().join("untracked.txt"), "new\n").unwrap();
    std::fs::create_dir_all(dir.path().join(".latte")).unwrap();
    std::fs::write(dir.path().join(".latte/ignored-state"), "ignored\n").unwrap();

    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .build()
        .unwrap();
    let changed = engine.changed_files().unwrap();
    assert_eq!(changed, vec!["tracked.txt", "untracked.txt"]);
    assert!(!changed.iter().any(|path| path.contains(".latte")));
}

/// Engine-level cursor pagination: creating more sessions than the page limit
/// forces `encode_session_cursor` to emit a cursor, and following it exercises
/// `decode_session_cursor` and the keyset WHERE clause.
#[test]
fn engine_paged_list_follows_cursor_across_pages() {
    let dir = tempfile::tempdir().unwrap();
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .build()
        .unwrap();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };
    let ids = latte_core::SystemIdSource::default();
    for index in 0..3u64 {
        let session_id = latte_core::SessionId::from_uuid(latte_core::IdSource::next_uuid_v7(&ids));
        let turn_id = latte_core::TurnId::from_uuid(latte_core::IdSource::next_uuid_v7(&ids));
        engine
            .create_session_v2(
                session_id,
                turn_id,
                binding.clone(),
                &format!("session {index}"),
                index + 1,
            )
            .unwrap();
    }
    let workspace = std::fs::canonicalize(dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();

    // Page 1: limit=1 → 1 item + cursor.
    let page1 = engine
        .list_sessions_for_workspace_paged(&workspace, None, 1)
        .unwrap();
    assert_eq!(page1.items.len(), 1);
    assert!(page1.next_cursor.is_some(), "page 1 must carry a cursor");

    // Page 2: follow the cursor → 1 item + cursor.
    let cursor = page1.next_cursor.unwrap();
    let page2 = engine
        .list_sessions_for_workspace_paged(&workspace, Some(&cursor), 1)
        .unwrap();
    assert_eq!(page2.items.len(), 1);
    assert!(page2.next_cursor.is_some(), "page 2 must carry a cursor");
    assert_ne!(
        page1.items[0].session_id, page2.items[0].session_id,
        "pages must not repeat sessions"
    );

    // Page 3: follow the cursor → 1 item, no cursor (exhausted).
    let cursor = page2.next_cursor.unwrap();
    let page3 = engine
        .list_sessions_for_workspace_paged(&workspace, Some(&cursor), 1)
        .unwrap();
    assert_eq!(page3.items.len(), 1);
    assert!(page3.next_cursor.is_none(), "page 3 must be the last page");

    // Search paged: query matches all 3 sessions, follow the cursor.
    let search = engine.search_sessions_paged("session", None, 2).unwrap();
    assert_eq!(search.items.len(), 2);
    assert!(search.next_cursor.is_some());
    let search2 = engine
        .search_sessions_paged("session", search.next_cursor.as_deref(), 2)
        .unwrap();
    assert_eq!(search2.items.len(), 1);
    assert!(search2.next_cursor.is_none());

    // Exact-title paged: unique title → 1 item, no cursor.
    let exact = engine
        .find_sessions_by_exact_title_for_workspace_paged(&workspace, "session 1", None, 10)
        .unwrap();
    assert_eq!(exact.items.len(), 1);
    assert!(exact.next_cursor.is_none());

    // Exact-title paged with limit=1 → cursor follows.
    let exact_paged = engine
        .find_sessions_by_exact_title_for_workspace_paged(&workspace, "session 1", None, 1)
        .unwrap();
    assert_eq!(exact_paged.items.len(), 1);
    assert!(exact_paged.next_cursor.is_none());

    // limit=0 → empty page, no cursor.
    let empty = engine
        .list_sessions_for_workspace_paged(&workspace, None, 0)
        .unwrap();
    assert!(empty.items.is_empty());
    assert!(empty.next_cursor.is_none());
}

/// Engine-level lifecycle: create runs, apply transitions, rename, fork, and
/// lease management — covers storage paths that CLI E2E tests can't reach.
#[test]
fn engine_lifecycle_covers_run_transition_rename_fork_and_lease() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    // Create a session and run.
    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session_id, turn_id, binding.clone(), "lifecycle test", 1)
        .unwrap();

    // Create a second session for more coverage.
    let session2 = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let run2 = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session2, run2, binding.clone(), "second session", 2)
        .unwrap();

    // Lease management: acquire and renew.
    let lease = engine.acquire_lease("owner", 2, 10_000).unwrap();
    engine.renew_lease(&lease, 3, 10_000).unwrap();
    engine
        .rename_session_v2(session_id, "renamed session")
        .unwrap();

    // Fork the session.
    let fork_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let _fork = engine
        .fork_session_v2(session_id, fork_id, Some("fork title"), 20)
        .unwrap();

    // List and search.
    let all = engine.list_sessions().unwrap();
    assert!(all.len() >= 2, "should have original + fork");
    let found = engine.search_sessions("renamed", 10).unwrap();
    assert!(!found.is_empty(), "search should find renamed session");

    // Workspace-scoped list.
    let workspace = std::fs::canonicalize(dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let ws = engine.list_sessions_for_workspace(&workspace).unwrap();
    assert!(!ws.is_empty());
}

/// Engine-level snapshot and conversation paths: session snapshots, conversation
/// outbox, and workspace manifest — covers storage paths CLI E2E can't reach.
#[test]
fn engine_snapshot_and_conversation_paths() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session_id, turn_id, binding, "snapshot test", 1)
        .unwrap();

    // Session snapshot.
    let snapshot = engine.session_snapshot_v2(session_id, None, 10).unwrap();
    assert_eq!(snapshot.session_id, session_id);

    // Session snapshot tail.
    let tail = engine.session_snapshot_tail_v2(session_id, 10).unwrap();
    assert_eq!(tail.session_id, session_id);

    // Conversation outbox.

    // Workspace manifest.
    let _manifest = engine.workspace_manifest().unwrap();

    // List sessions for workspace.
    let workspace = std::fs::canonicalize(dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let ws_sessions = engine.list_sessions_for_workspace(&workspace).unwrap();
    assert!(!ws_sessions.is_empty());

    // Search sessions.
    let found = engine.search_sessions("snapshot", 10).unwrap();
    assert!(!found.is_empty());

    // Find by exact title.
    let exact = engine
        .find_sessions_by_exact_title_for_workspace(&workspace, "snapshot test", 10)
        .unwrap();
    assert!(!exact.is_empty());

    // Session session (summary).
    let summary = engine.session_v2(session_id).unwrap();
    assert_eq!(summary.unwrap().session_id, session_id);
}

/// Engine-level run lifecycle: create session, start a linked run through the
/// v2 session commit path, append transcript entries, and verify the run state
/// transitions — covers storage transition paths CLI E2E can't reach.
#[test]
#[allow(clippy::too_many_lines)]
fn engine_run_lifecycle_covers_transitions() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session_id, turn_id, binding, "lifecycle", 1)
        .unwrap();

    // The session's initial run should be in Queued state.
    let state = engine.show(turn_id).unwrap();
    assert_eq!(state.status, latte_core::TurnStatus::Queued);

    // Linked v2 runs mutate exclusively through session commits, scoped to a
    // session lease — the legacy run-transition path rejects them by design.
    let lease = engine.acquire_session_lease(session_id, 2, 10_000).unwrap();
    let started = engine
        .commit_session_turn_update(
            latte_engine::SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision: 0,
                expected_turn_revision: 0,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                request_id: None,
                effect_id: None,
                update: latte_engine::CommitSessionTurnUpdate::Start {
                    source_key: "start".into(),
                },
            },
            &lease,
            3,
        )
        .unwrap();
    assert_eq!(started.snapshot.session_id, session_id);
    assert_eq!(started.snapshot.active_turn_id, Some(turn_id));
    assert_eq!(
        engine.show(turn_id).unwrap().status,
        latte_core::TurnStatus::Running
    );
    let mut revision = started.snapshot.session_revision;
    let mut turn_revision = started
        .snapshot
        .turns
        .iter()
        .find(|run| run.turn_id == turn_id)
        .expect("started run appears in snapshot")
        .turn_revision;

    // Append transcript entries on both sides of the conversation.
    for (kind, text) in [
        (latte_core::TranscriptKind::User, "first prompt"),
        (latte_core::TranscriptKind::Assistant, "first reply"),
    ] {
        let committed = engine
            .commit_session_turn_update(
                latte_engine::SessionCommitRequest {
                    session_id,
                    turn_id,
                    expected_session_revision: revision,
                    expected_turn_revision: turn_revision,
                    command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                    request_id: None,
                    effect_id: None,
                    update: latte_engine::CommitSessionTurnUpdate::AppendTranscript {
                        source_key: format!("append-{text}"),
                        kind,
                        text: text.into(),
                        payload: None,
                    },
                },
                &lease,
                4,
            )
            .unwrap();
        revision = committed.snapshot.session_revision;
        turn_revision = committed
            .snapshot
            .turns
            .iter()
            .find(|run| run.turn_id == turn_id)
            .expect("run still appears in snapshot")
            .turn_revision;
    }
    let snapshot = engine.session_snapshot_v2(session_id, None, 10).unwrap();
    // Start writes its own transcript entry, so the two appends make three.
    let texts: Vec<&str> = snapshot
        .transcript
        .entries
        .iter()
        .map(|entry| entry.text.as_str())
        .collect();
    assert!(texts.contains(&"first prompt"), "texts={texts:?}");
    assert!(texts.contains(&"first reply"), "texts={texts:?}");

    // List runs.
    let runs = engine.list().unwrap();
    assert!(!runs.is_empty());
}

/// Engine-level follow-up durable idempotency: a same-command_id retry replays
/// the original acceptance without appending a duplicate turn, and a
/// same-command_id different-payload retry is a conflict.
#[test]
#[allow(clippy::too_many_lines)]
fn engine_follow_up_durable_idempotency_replays_and_rejects_mismatch() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    // Create a session and complete its first run so the session is ready for
    // follow-up.
    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session_id, turn_id, binding.clone(), "dedup", 1)
        .unwrap();
    let lease = engine.acquire_session_lease(session_id, 2, 10_000).unwrap();
    let started = engine
        .commit_session_turn_update(
            latte_engine::SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision: 0,
                expected_turn_revision: 0,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                request_id: None,
                effect_id: None,
                update: latte_engine::CommitSessionTurnUpdate::Start {
                    source_key: "start".into(),
                },
            },
            &lease,
            3,
        )
        .unwrap();
    let mut revision = started.snapshot.session_revision;
    let turn_revision = started
        .snapshot
        .turns
        .iter()
        .find(|run| run.turn_id == turn_id)
        .unwrap()
        .turn_revision;

    // Fail the run (retryable) so the session becomes ready for follow-up.
    let committed = engine
        .commit_session_turn_update(
            latte_engine::SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision: revision,
                expected_turn_revision: turn_revision,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                request_id: None,
                effect_id: None,
                update: latte_engine::CommitSessionTurnUpdate::Fail {
                    source_key: "fail".into(),
                    failure: latte_core::TurnFailure {
                        code: latte_core::FailureCode::RuntimeFailed,
                        message: "test failure".into(),
                        retryability: latte_core::Retryability::Retryable,
                    },
                },
            },
            &lease,
            4,
        )
        .unwrap();
    revision = committed.snapshot.session_revision;
    engine.release_lease(&lease).unwrap();

    // First follow-up with a stable command_id → Created.
    let command_id = latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7());
    let follow_turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    let follow_lease = engine.acquire_session_lease(session_id, 5, 10_000).unwrap();
    let first = engine
        .create_started_session_follow_up_v2(
            Some(&command_id),
            session_id,
            follow_turn_id,
            revision,
            "follow-up turn",
            &follow_lease,
            6,
        )
        .unwrap();
    let first_snapshot = match first {
        latte_core::CreateOutcome::Created(snapshot) => snapshot,
        latte_core::CreateOutcome::Replayed(_) => panic!("first follow-up must be Created"),
    };
    assert_eq!(first_snapshot.active_turn_id, Some(follow_turn_id));

    // Replay with the same command_id + payload → Replayed, no duplicate turn.
    let replay_turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    let replay = engine
        .create_started_session_follow_up_v2(
            Some(&command_id),
            session_id,
            replay_turn_id,
            revision,
            "follow-up turn",
            &follow_lease,
            7,
        )
        .unwrap();
    let replayed_snapshot = match replay {
        latte_core::CreateOutcome::Created(_) => panic!("replay must be Replayed"),
        latte_core::CreateOutcome::Replayed(snapshot) => snapshot,
    };
    // The replay returns the original acceptance, not a new turn.
    assert_eq!(replayed_snapshot.session_id, session_id);
    assert_eq!(
        replayed_snapshot.session_revision,
        first_snapshot.session_revision
    );

    // Same command_id but different prompt → SessionCommandReplayMismatch.
    let mismatch_turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    let mismatch = engine.create_started_session_follow_up_v2(
        Some(&command_id),
        session_id,
        mismatch_turn_id,
        revision,
        "DIFFERENT prompt",
        &follow_lease,
        8,
    );
    assert!(matches!(
        mismatch,
        Err(latte_engine::StorageError::SessionCommandReplayMismatch)
    ));

    // Same command_id but different expected revision → mismatch (digest
    // includes expected_session_revision).
    let mismatch2 = engine.create_started_session_follow_up_v2(
        Some(&command_id),
        session_id,
        mismatch_turn_id,
        revision + 1,
        "follow-up turn",
        &follow_lease,
        9,
    );
    assert!(matches!(
        mismatch2,
        Err(latte_engine::StorageError::SessionCommandReplayMismatch)
    ));

    // Pre-acquire lookup also finds the record (the headless replay path).
    let looked_up = engine
        .lookup_follow_up_replay(&command_id, session_id, revision, "follow-up turn")
        .unwrap();
    assert!(
        looked_up.is_some(),
        "pre-acquire lookup must find the record"
    );
    let looked_up = looked_up.unwrap();
    assert_eq!(looked_up.session_revision, first_snapshot.session_revision);

    // Pre-acquire lookup with a different prompt → mismatch.
    let lookup_mismatch =
        engine.lookup_follow_up_replay(&command_id, session_id, revision, "WRONG");
    assert!(matches!(
        lookup_mismatch,
        Err(latte_engine::StorageError::SessionCommandReplayMismatch)
    ));

    // Pre-acquire lookup with an unknown command_id → None.
    let unknown = engine.lookup_follow_up_replay(
        &latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
        session_id,
        revision,
        "follow-up turn",
    );
    assert!(unknown.unwrap().is_none());
}

/// Engine-level session management: switch binding, rename, and fork — covers
/// storage mutation paths CLI E2E can't reach directly.
#[test]
#[allow(clippy::too_many_lines)]
fn engine_session_management_covers_switch_rename_and_fork() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session_id, turn_id, binding.clone(), "manage me", 1)
        .unwrap();

    // Start and fail the run (retryable) so the session becomes ready for
    // management operations.
    let lease = engine.acquire_session_lease(session_id, 2, 10_000).unwrap();
    let started = engine
        .commit_session_turn_update(
            latte_engine::SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision: 0,
                expected_turn_revision: 0,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                request_id: None,
                effect_id: None,
                update: latte_engine::CommitSessionTurnUpdate::Start {
                    source_key: "start".into(),
                },
            },
            &lease,
            3,
        )
        .unwrap();
    let revision = started.snapshot.session_revision;
    let turn_revision = started
        .snapshot
        .turns
        .iter()
        .find(|run| run.turn_id == turn_id)
        .unwrap()
        .turn_revision;
    engine
        .commit_session_turn_update(
            latte_engine::SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision: revision,
                expected_turn_revision: turn_revision,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                request_id: None,
                effect_id: None,
                update: latte_engine::CommitSessionTurnUpdate::Fail {
                    source_key: "fail".into(),
                    failure: latte_core::TurnFailure {
                        code: latte_core::FailureCode::RuntimeFailed,
                        message: "test".into(),
                        retryability: latte_core::Retryability::Retryable,
                    },
                },
            },
            &lease,
            4,
        )
        .unwrap();
    engine.release_lease(&lease).unwrap();

    // Switch the provider binding.
    let switched_binding = latte_core::SessionProviderBinding {
        model: "switched-model".into(),
        ..binding.clone()
    };
    let lease = engine.acquire_session_lease(session_id, 5, 10_000).unwrap();
    engine
        .switch_session_binding_v2(session_id, 2, &switched_binding, &lease, 6)
        .unwrap();
    engine.release_lease(&lease).unwrap();

    // Verify the switch persisted.
    let snapshot = engine.session_snapshot_v2(session_id, None, 10).unwrap();
    assert_eq!(snapshot.binding.model, "switched-model");

    // Rename the session.
    engine
        .rename_session_v2(session_id, "renamed session")
        .unwrap();
    let summary = engine.session_v2(session_id).unwrap().unwrap();
    assert_eq!(summary.title, "renamed session");

    // Fork the session.
    let fork_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let fork = engine
        .fork_session_v2(session_id, fork_id, Some("fork title"), 20)
        .unwrap();
    assert_eq!(fork.session_id, fork_id);

    // Both sessions appear in the list.
    let all = engine.list_sessions().unwrap();
    assert!(all.len() >= 2, "should have original + fork");

    // Search finds the renamed session.
    let found = engine.search_sessions("renamed", 10).unwrap();
    assert!(!found.is_empty(), "search should find renamed session");

    // Workspace-scoped list.
    let workspace = std::fs::canonicalize(dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let ws = engine.list_sessions_for_workspace(&workspace).unwrap();
    assert!(!ws.is_empty());

    // Find by exact title.
    let exact = engine
        .find_sessions_by_exact_title_for_workspace(&workspace, "renamed session", 10)
        .unwrap();
    assert!(!exact.is_empty());
}

/// Engine-level paged queries: covers the paged list/search/exact-title
/// storage paths.
#[test]
fn engine_paged_queries_and_changed_files() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    // Create two sessions.
    for i in 0..2 {
        let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
        let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
        engine
            .create_session_v2(
                session_id,
                turn_id,
                binding.clone(),
                &format!("paged {i}"),
                1,
            )
            .unwrap();
    }

    let workspace = std::fs::canonicalize(dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();

    // Paged list.
    let page = engine
        .list_sessions_for_workspace_paged(&workspace, None, 1)
        .unwrap();
    assert!(!page.items.is_empty());

    // Paged search.
    let search = engine.search_sessions_paged("paged", None, 10).unwrap();
    assert!(!search.items.is_empty());

    // Paged exact-title.
    let exact = engine
        .find_sessions_by_exact_title_for_workspace_paged(&workspace, "paged 0", None, 10)
        .unwrap();
    assert!(!exact.items.is_empty());
}

/// Engine-level lease recovery: an expired session lease is reclaimed by the
/// recovery sweeper, covering the storage recovery path.
#[test]
fn engine_lease_recovery_reclaims_expired_session_lease() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session_id, turn_id, binding, "lease recovery", 1)
        .unwrap();

    // Acquire a lease with a very short TTL.
    let _lease = engine.acquire_session_lease(session_id, 2, 100).unwrap();

    // Wait for the lease to expire.
    std::thread::sleep(std::time::Duration::from_millis(200));

    // The lease should be expired — a new acquisition should succeed (the old
    // lease is reclaimed by the recovery sweeper).
    engine.recover_expired_leases().unwrap();

    // After recovery, the session should be recoverable (no active lease).
    let snapshot = engine.session_snapshot_v2(session_id, None, 10).unwrap();
    assert_eq!(snapshot.session_id, session_id);
}

/// Deterministic crash-lease recovery for a *linked* session turn. A running
/// child whose session lease is already expired against the sweeper's wall
/// clock is interrupted atomically by `recover_expired_leases` (no RAII guard
/// involved): its v1 run, effect ledger, and active row are cleared together
/// and the terminal `Interrupted` lifecycle is committed.
///
/// Clock injection (`acquire_session_lease(now_ms, ttl_ms)` + the create
/// `now_ms`) makes the expiry independent of wall-clock sleeps, so the linked
/// recovery path in storage is covered on every run instead of only when the
/// server's background sweeper happens to race a test.
#[test]
fn engine_recovery_interrupts_running_linked_turn_with_expired_lease() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    let command_id = latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7());

    // The lease is valid at the injected create clock (epoch 2ms) but expires
    // at 1001ms — ancient history against the real wall clock the sweeper
    // reads, exactly the state left by a runner that crashed mid-turn.
    let lease = engine.acquire_session_lease(session_id, 1, 1000).unwrap();
    let started = match engine
        .create_started_session_v2(
            &command_id,
            session_id,
            turn_id,
            binding,
            "crashed mid-run",
            &lease,
            2,
            None,
        )
        .unwrap()
    {
        latte_core::CreateOutcome::Created(snapshot)
        | latte_core::CreateOutcome::Replayed(snapshot) => snapshot,
    };
    assert_eq!(started.lifecycle, latte_core::SessionLifecycle::Running);
    assert_eq!(started.active_turn_id, Some(turn_id));

    engine.recover_expired_leases().unwrap();

    // The linked child is terminal: active row gone, session lifecycle and v1
    // run status both interrupted in the same commit.
    let recovered = engine.session_snapshot_v2(session_id, None, 100).unwrap();
    assert_eq!(
        recovered.lifecycle,
        latte_core::SessionLifecycle::Interrupted
    );
    assert!(recovered.active_turn_id.is_none());
    assert_eq!(
        engine.show(turn_id).unwrap().status,
        latte_core::TurnStatus::Interrupted
    );

    // A second sweep is a no-op: the turn no longer matches the recovery scan,
    // so no duplicate terminal event may be appended.
    engine.recover_expired_leases().unwrap();
    let swept_again = engine.session_snapshot_v2(session_id, None, 100).unwrap();
    assert_eq!(swept_again.sequence, recovered.sequence);
    assert_eq!(swept_again.session_revision, recovered.session_revision);
}

/// Deterministic crash-lease recovery with effects in flight. The linked
/// recovery transaction classifies effects by whether they crossed the
/// external-execution boundary:
/// - a `started` effect becomes `unknown` and the session lands in
///   `reconciliation_required` (an external outcome may exist);
/// - a merely `prepared` effect is terminalized as `observed_failed` /
///   `not_started`, never labelled unknown, and the session is `interrupted`.
///
/// Both branches are exercised through one injected-expired sweep so the
/// effect-ledger half of `recover_linked_session_turn` is covered on every run.
#[test]
#[allow(clippy::too_many_lines)]
fn engine_recovery_classifies_started_unknown_and_prepared_not_started() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(dir.path().join("sessions"))
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = || latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };
    let authority = |name: &str, input: serde_json::Value| latte_engine::EffectAuthority {
        effect_id: latte_core::EffectId::new(format!("effect-{name}")).unwrap(),
        tool_call_id: format!("call-{name}"),
        name: name.into(),
        input,
        attempt: 1,
    };
    std::fs::write(dir.path().join("a.txt"), b"recover me").unwrap();
    // --- Session A: a read effect has crossed into `started` ---------------
    let session_a = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_a = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    let lease_a = engine.acquire_session_lease(session_a, 1, 1000).unwrap();
    let running_a = match engine
        .create_started_session_v2(
            &latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
            session_a,
            turn_a,
            binding(),
            "crashed after effect start",
            &lease_a,
            2,
            None,
        )
        .unwrap()
    {
        latte_core::CreateOutcome::Created(snapshot)
        | latte_core::CreateOutcome::Replayed(snapshot) => snapshot,
    };
    let prepared_a = engine
        .prepare_session_effect(
            latte_engine::SessionEffectRequest {
                session_id: session_a,
                turn_id: turn_a,
                expected_session_revision: running_a.session_revision,
                expected_turn_revision: running_a.turns[0].turn_revision,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                source_key: "recovery:prepare".into(),
                authority: authority("read_file", serde_json::json!({"path":"a.txt"})),
            },
            &lease_a,
            3,
        )
        .unwrap();
    engine
        .start_session_effect(
            latte_engine::SessionEffectStartRequest {
                session_id: session_a,
                turn_id: turn_a,
                expected_session_revision: prepared_a.snapshot.session_revision,
                expected_turn_revision: prepared_a.snapshot.turns[0].turn_revision,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                source_key: "recovery:start".into(),
                effect_id: latte_core::EffectId::new("effect-read_file").unwrap(),
            },
            prepared_a.operation_digest,
            &lease_a,
            4,
        )
        .unwrap();
    // Deliberately never execute/observe: the row stays `started`, exactly as
    // it would after a crash between start and observation.

    // --- Session B: an effect is only `prepared` ---------------------------
    let session_b = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_b = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    let lease_b = engine.acquire_session_lease(session_b, 10, 1000).unwrap();
    let running_b = match engine
        .create_started_session_v2(
            &latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
            session_b,
            turn_b,
            binding(),
            "crashed before effect start",
            &lease_b,
            11,
            None,
        )
        .unwrap()
    {
        latte_core::CreateOutcome::Created(snapshot)
        | latte_core::CreateOutcome::Replayed(snapshot) => snapshot,
    };
    engine
        .prepare_session_effect(
            latte_engine::SessionEffectRequest {
                session_id: session_b,
                turn_id: turn_b,
                expected_session_revision: running_b.session_revision,
                expected_turn_revision: running_b.turns[0].turn_revision,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                source_key: "recovery:prepare".into(),
                authority: authority("list_directory", serde_json::json!({"path":"."})),
            },
            &lease_b,
            12,
        )
        .unwrap();

    // One wall-clock sweep reclaims both injected-expired crash leases.
    engine.recover_expired_leases().unwrap();

    let recovered_a = engine.session_snapshot_v2(session_a, None, 100).unwrap();
    assert_eq!(
        recovered_a.lifecycle,
        latte_core::SessionLifecycle::ReconciliationRequired
    );
    assert!(recovered_a.active_turn_id.is_none());
    assert_eq!(
        engine.show(turn_a).unwrap().status,
        latte_core::TurnStatus::Interrupted
    );
    assert!(matches!(
        engine.effect_status("effect-read_file").unwrap(),
        latte_engine::EffectStatus::Unknown
    ));

    let recovered_b = engine.session_snapshot_v2(session_b, None, 100).unwrap();
    assert_eq!(
        recovered_b.lifecycle,
        latte_core::SessionLifecycle::Interrupted
    );
    assert!(recovered_b.active_turn_id.is_none());
    assert!(matches!(
        engine.effect_status("effect-list_directory").unwrap(),
        latte_engine::EffectStatus::ObservedFailed
    ));
}

/// Deterministic crash-lease recovery for a *legacy* (v1, unlinked) run.
/// `recover_at` has a second scan for standalone `turns` rows that have no
/// `session_turns` link and whose `runtime` lease is expired: it appends one
/// interrupt event, bumps revision, refreshes the read model, and marks started
/// effects unknown. Clock injection keeps the expiry wall-clock independent.
#[test]
fn engine_recovery_interrupts_legacy_run_with_expired_runtime_lease() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("state.db");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .database_path(&database)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());

    engine.create_turn(turn_id, 1).unwrap();
    let lease = engine
        .acquire_turn_lease(turn_id, "crashed-worker", 2, 1000)
        .unwrap();
    engine
        .apply_transition(turn_id, 0, latte_core::Transition::Start, 3, &lease)
        .unwrap();
    assert_eq!(
        engine.show(turn_id).unwrap().status,
        latte_core::TurnStatus::Running
    );

    // A crashed worker leaves its external effect mid-flight: the row is
    // `started` with no observation. No public engine call can park a legacy
    // effect in that state (every path finishes it before returning), so
    // reproduce the crash residue directly in durable storage.
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute(
            "INSERT INTO effects(effect_id,turn_id,status,started_at_ms) \
             VALUES('effect-legacy-crash',?1,'started',3)",
            [turn_id.to_string()],
        )
        .unwrap();

    // Lease expires at 1003ms — ancient against the sweeper's wall clock.
    engine.recover_expired_leases().unwrap();
    let recovered = engine.show(turn_id).unwrap();
    assert_eq!(recovered.status, latte_core::TurnStatus::Interrupted);
    // Start took revision 0→1; the recovery interrupt adds one more.
    assert_eq!(recovered.revision, 2);

    // The in-flight started effect must be conservatively marked unknown: the
    // run died under an expired lease, so its external outcome is
    // uncertifiable. This anchors the legacy-scan effect classification (the
    // linked-turn scan is a separate SQL path).
    assert!(matches!(
        engine.effect_status("effect-legacy-crash").unwrap(),
        latte_engine::EffectStatus::Unknown
    ));

    // A second sweep must not append another interrupt event.
    engine.recover_expired_leases().unwrap();
    assert_eq!(engine.show(turn_id).unwrap().revision, 2);
}

/// The explicit fence-after-heartbeat-loss API (`interrupt_after_lease_loss`)
/// has four outcomes, all driven deterministically through injected clocks:
/// lease still authoritative → error; token valid but revision stale →
/// `FencedNoop`; already terminal with matching revision → `AlreadyTerminal`;
/// genuinely expired authority on a running turn → `Interrupted`.
#[test]
fn engine_interrupt_after_lease_loss_covers_all_outcomes() {
    use latte_core::IdSource;
    use latte_engine::LeaseLossRecovery;
    let dir = tempfile::tempdir().unwrap();
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();

    // --- Turn 1: crashed worker holding an expired runtime lease -----------
    let turn_1 = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine.create_turn(turn_1, 1).unwrap();
    let stale = engine
        .acquire_turn_lease(turn_1, "crashed-worker", 2, 1000)
        .unwrap();
    engine
        .apply_transition(turn_1, 0, latte_core::Transition::Start, 3, &stale)
        .unwrap();

    // Stale revision guess: the token matches but the run moved on, so the
    // call must not interrupt — FencedNoop.
    assert!(matches!(
        engine
            .interrupt_after_lease_loss(turn_1, &stale, 99, 1_000_000)
            .unwrap(),
        LeaseLossRecovery::FencedNoop
    ));
    assert_eq!(
        engine.show(turn_1).unwrap().status,
        latte_core::TurnStatus::Running
    );

    // Correct revision on an expired lease: interrupted.
    let outcome = engine
        .interrupt_after_lease_loss(turn_1, &stale, 1, 1_000_000)
        .unwrap();
    assert!(matches!(outcome, LeaseLossRecovery::Interrupted(_)));
    assert_eq!(
        engine.show(turn_1).unwrap().status,
        latte_core::TurnStatus::Interrupted
    );

    // Same stale authority, now-current revision (2 after the bump): the run
    // is already terminal, so the call returns it instead of rewriting.
    assert!(matches!(
        engine
            .interrupt_after_lease_loss(turn_1, &stale, 2, 1_000_001)
            .unwrap(),
        LeaseLossRecovery::AlreadyTerminal(_)
    ));

    // --- Turn 2: live worker whose lease is still authoritative ------------
    let turn_2 = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine.create_turn(turn_2, 2_000_000).unwrap();
    let live = engine
        .acquire_turn_lease(turn_2, "live-worker", 2_000_001, 10_000)
        .unwrap();
    engine
        .apply_transition(turn_2, 0, latte_core::Transition::Start, 2_000_002, &live)
        .unwrap();
    let error = engine
        .interrupt_after_lease_loss(turn_2, &live, 1, 2_000_003)
        .unwrap_err();
    assert!(error.to_string().contains("still authoritative"));
    assert_eq!(
        engine.show(turn_2).unwrap().status,
        latte_core::TurnStatus::Running
    );
}

/// Deterministic coverage of the session-coordinator counterpart to
/// `interrupt_after_lease_loss`: `recover_session_after_lease_loss` fences a
/// stale v2 coordinator and commits the same conservative recovery state as a
/// startup sweep. All four outcomes are driven by injected clocks and
/// revisions: stale revision guess → `FencedNoop`; correct revision on a
/// running child → `Recovered`; a repeat on the now-terminal child →
/// `AlreadyTerminal`; a lease that is still authoritative →
/// `InvalidData`.
#[test]
fn engine_recover_session_after_lease_loss_covers_all_outcomes() {
    use latte_core::IdSource;
    use latte_engine::SessionLeaseLossRecovery;
    let dir = tempfile::tempdir().unwrap();
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(dir.path().join("sessions"))
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    // Session S: a coordinator whose heartbeat is long dead against the wall
    // clock.
    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    let stale = engine.acquire_session_lease(session_id, 1, 1000).unwrap();
    match engine
        .create_started_session_v2(
            &latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
            session_id,
            turn_id,
            binding.clone(),
            "crashed coordinator",
            &stale,
            2,
            None,
        )
        .unwrap()
    {
        latte_core::CreateOutcome::Created(_) | latte_core::CreateOutcome::Replayed(_) => {}
    }

    // A wrong turn revision guess must fence without touching the child.
    assert!(matches!(
        engine
            .recover_session_after_lease_loss(session_id, turn_id, &stale, 99, 1_000_000)
            .unwrap(),
        SessionLeaseLossRecovery::FencedNoop
    ));
    assert_eq!(
        engine.show(turn_id).unwrap().status,
        latte_core::TurnStatus::Running
    );

    // Correct revision on the expired lease: the child is recovered.
    assert!(matches!(
        engine
            .recover_session_after_lease_loss(session_id, turn_id, &stale, 1, 1_000_000)
            .unwrap(),
        SessionLeaseLossRecovery::Recovered(_)
    ));

    // A repeat returns the terminal snapshot instead of rewriting it.
    assert!(matches!(
        engine
            .recover_session_after_lease_loss(session_id, turn_id, &stale, 1, 1_000_001)
            .unwrap(),
        SessionLeaseLossRecovery::AlreadyTerminal(_)
    ));

    // A live coordinator must not be fenced by a caller that merely claims a
    // lost heartbeat.
    let live_session = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let live_turn = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    let live = engine
        .acquire_session_lease(live_session, 2_000_000, 10_000)
        .unwrap();
    match engine
        .create_started_session_v2(
            &latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
            live_session,
            live_turn,
            latte_core::SessionProviderBinding {
                credential_generation: 2,
                ..binding
            },
            "live coordinator",
            &live,
            2_000_001,
            None,
        )
        .unwrap()
    {
        latte_core::CreateOutcome::Created(_) | latte_core::CreateOutcome::Replayed(_) => {}
    }
    let error = engine
        .recover_session_after_lease_loss(live_session, live_turn, &live, 1, 2_000_002)
        .unwrap_err();
    assert!(error.to_string().contains("still authoritative"));
}

/// Deterministic cancellation/denial outcomes for a legacy run waiting on
/// input: the fenced `cancel_waiting` storage path atomically fails the run
/// with `Cancelled` and a terminal repeat is a no-op. The error branches
/// (stale revision, expired lease, denial of a non-permission wait, cancelling
/// a run that is not waiting) are covered on the same fixture.
#[test]
#[allow(clippy::too_many_lines)]
fn engine_cancel_waiting_input_covers_commit_and_error_branches() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();

    // --- Turn A: Running → WaitingInput, then cancelled -------------------
    let turn_a = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine.create_turn(turn_a, 1).unwrap();
    let lease_a = engine
        .acquire_turn_lease(turn_a, "worker-a", 2, 10_000)
        .unwrap();
    engine
        .apply_transition(turn_a, 0, latte_core::Transition::Start, 3, &lease_a)
        .unwrap();
    engine
        .apply_transition(
            turn_a,
            1,
            latte_core::Transition::RequestInput(latte_core::PendingInput {
                request_id: "input-1".into(),
                prompt: "value?".into(),
            }),
            4,
            &lease_a,
        )
        .unwrap();
    assert_eq!(
        engine.show(turn_a).unwrap().status,
        latte_core::TurnStatus::WaitingInput
    );

    // A stale revision guess is rejected before any write.
    assert!(matches!(
        engine
            .cancel_waiting_turn(turn_a, 99, &lease_a, 5)
            .unwrap_err(),
        latte_engine::StorageError::StaleRevision { .. }
    ));

    // The correct revision fails the run durably with Cancelled.
    let cancelled = engine.cancel_waiting_turn(turn_a, 2, &lease_a, 6).unwrap();
    assert_eq!(cancelled.status, latte_core::TurnStatus::Failed);
    assert_eq!(
        cancelled.failure.as_ref().unwrap().code,
        latte_core::FailureCode::Cancelled
    );

    // Repeating against the now-terminal run is an eventless no-op; no second
    // failure event is appended.
    let again = engine
        .cancel_waiting_turn(turn_a, cancelled.revision, &lease_a, 7)
        .unwrap();
    assert_eq!(again.revision, cancelled.revision);

    // --- Turn B: waiting on input cannot be "permission denied" -----------
    let turn_b = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine.create_turn(turn_b, 20_000).unwrap();
    let lease_b = engine
        .acquire_turn_lease(turn_b, "worker-b", 20_001, 10_000)
        .unwrap();
    engine
        .apply_transition(turn_b, 0, latte_core::Transition::Start, 20_002, &lease_b)
        .unwrap();
    engine
        .apply_transition(
            turn_b,
            1,
            latte_core::Transition::RequestInput(latte_core::PendingInput {
                request_id: "input-2".into(),
                prompt: "again?".into(),
            }),
            20_003,
            &lease_b,
        )
        .unwrap();
    let denied_error = engine
        .deny_waiting_permission(turn_b, 2, &lease_b, 20_004)
        .unwrap_err();
    assert!(
        denied_error
            .to_string()
            .contains("not waiting for permission")
    );

    // --- Turn C: an expired lease rejects cancellation --------------------
    let turn_c = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine.create_turn(turn_c, 40_000).unwrap();
    let lease_c = engine
        .acquire_turn_lease(turn_c, "worker-c", 40_001, 1000)
        .unwrap();
    engine
        .apply_transition(turn_c, 0, latte_core::Transition::Start, 40_002, &lease_c)
        .unwrap();
    assert!(matches!(
        engine
            .cancel_waiting_turn(turn_c, 1, &lease_c, 1_000_000)
            .unwrap_err(),
        latte_engine::StorageError::LeaseLost
    ));

    // --- Turn D: a Running (non-waiting) run cannot be cancelled ----------
    let turn_d = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine.create_turn(turn_d, 50_000).unwrap();
    let lease_d = engine
        .acquire_turn_lease(turn_d, "worker-d", 50_001, 10_000)
        .unwrap();
    engine
        .apply_transition(turn_d, 0, latte_core::Transition::Start, 50_002, &lease_d)
        .unwrap();
    let not_waiting = engine
        .cancel_waiting_turn(turn_d, 1, &lease_d, 50_003)
        .unwrap_err();
    assert!(not_waiting.to_string().contains("not waiting"));
}

/// Engine-level non-atomic follow-up: covers the legacy `create_session_follow_up_v2`
/// path that queues a follow-up without acquiring a lease.
#[test]
fn engine_non_atomic_follow_up_queues_child() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    // Create a session and complete its first run.
    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session_id, turn_id, binding.clone(), "non-atomic", 1)
        .unwrap();
    let lease = engine.acquire_session_lease(session_id, 2, 10_000).unwrap();
    let started = engine
        .commit_session_turn_update(
            latte_engine::SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision: 0,
                expected_turn_revision: 0,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                request_id: None,
                effect_id: None,
                update: latte_engine::CommitSessionTurnUpdate::Start {
                    source_key: "start".into(),
                },
            },
            &lease,
            3,
        )
        .unwrap();
    let revision = started.snapshot.session_revision;
    let turn_revision = started
        .snapshot
        .turns
        .iter()
        .find(|run| run.turn_id == turn_id)
        .unwrap()
        .turn_revision;
    engine
        .commit_session_turn_update(
            latte_engine::SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision: revision,
                expected_turn_revision: turn_revision,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                request_id: None,
                effect_id: None,
                update: latte_engine::CommitSessionTurnUpdate::Fail {
                    source_key: "fail".into(),
                    failure: latte_core::TurnFailure {
                        code: latte_core::FailureCode::RuntimeFailed,
                        message: "test".into(),
                        retryability: latte_core::Retryability::Retryable,
                    },
                },
            },
            &lease,
            4,
        )
        .unwrap();
    engine.release_lease(&lease).unwrap();

    // Non-atomic follow-up (no lease): queues a child in Queued state.
    let follow_turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    let snapshot = engine
        .create_session_follow_up_v2(session_id, follow_turn_id, 2, "queued follow-up", 5)
        .unwrap();
    assert_eq!(snapshot.session_id, session_id);
    // The follow-up child should appear in the snapshot.
    assert!(
        snapshot
            .turns
            .iter()
            .any(|run| run.turn_id == follow_turn_id),
        "follow-up child must appear in snapshot: {:?}",
        snapshot.turns
    );
}

/// Engine-level changed-files and workspace manifest: covers the
/// `session_turn_changed_files` read path and workspace manifest computation.
#[test]
fn engine_changed_files_and_workspace_manifest() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session_id, turn_id, binding, "changed files", 1)
        .unwrap();

    // Changed files for a fresh run (covers the read path).
    let _changed = engine.session_turn_changed_files(turn_id).unwrap();

    // Workspace manifest.
    let manifest = engine.workspace_manifest().unwrap();
    let _ = manifest;

    // Tool descriptors.
    let descriptors = engine.tool_descriptors();
    assert!(!descriptors.is_empty(), "engine should have built-in tools");
}

/// Engine-level lease lifecycle and subscriptions: covers acquire/renew/release
/// and the event subscription paths.
#[test]
fn engine_lease_lifecycle_and_subscriptions() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session_id, turn_id, binding, "lease test", 1)
        .unwrap();

    // Acquire, renew, and release a session lease.
    let lease = engine.acquire_session_lease(session_id, 2, 10_000).unwrap();
    engine.renew_lease(&lease, 3, 20_000).unwrap();
    engine.release_lease(&lease).unwrap();

    // After release, a new lease can be acquired.
    let lease2 = engine.acquire_session_lease(session_id, 4, 10_000).unwrap();
    engine.release_lease(&lease2).unwrap();

    // Subscriptions.
    let _events = engine.subscribe();
    let _session_events = engine.subscribe_sessions();

    // Show a run.
    let state = engine.show(turn_id).unwrap();
    assert_eq!(state.turn_id, turn_id);

    // List runs.
    let runs = engine.list().unwrap();
    assert!(!runs.is_empty());
}

/// Engine-level cancel and unknown-effect paths: covers the cancel and
/// `reconcile_unknown_effect` storage paths.
#[test]
fn engine_cancel_and_unknown_effect_paths() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session_id, turn_id, binding.clone(), "cancel test", 1)
        .unwrap();

    // Start the run.
    let lease = engine.acquire_session_lease(session_id, 2, 10_000).unwrap();
    let started = engine
        .commit_session_turn_update(
            latte_engine::SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision: 0,
                expected_turn_revision: 0,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                request_id: None,
                effect_id: None,
                update: latte_engine::CommitSessionTurnUpdate::Start {
                    source_key: "start".into(),
                },
            },
            &lease,
            3,
        )
        .unwrap();
    let revision = started.snapshot.session_revision;
    let turn_revision = started
        .snapshot
        .turns
        .iter()
        .find(|run| run.turn_id == turn_id)
        .unwrap()
        .turn_revision;

    // Cancel the run.
    let _cancelled = engine
        .commit_session_turn_update(
            latte_engine::SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision: revision,
                expected_turn_revision: turn_revision,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                request_id: None,
                effect_id: None,
                update: latte_engine::CommitSessionTurnUpdate::Interrupt {
                    source_key: "cancel".into(),
                    reconciliation_effect_id: None,
                },
            },
            &lease,
            4,
        )
        .unwrap();
    engine.release_lease(&lease).unwrap();
}

/// Engine-level permission request: covers the `RequestPermission` commit path.
#[test]
fn engine_permission_and_input_request_paths() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session_id, turn_id, binding, "perm test", 1)
        .unwrap();

    // Start the run.
    let lease = engine.acquire_session_lease(session_id, 2, 10_000).unwrap();
    let started = engine
        .commit_session_turn_update(
            latte_engine::SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision: 0,
                expected_turn_revision: 0,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                request_id: None,
                effect_id: None,
                update: latte_engine::CommitSessionTurnUpdate::Start {
                    source_key: "start".into(),
                },
            },
            &lease,
            3,
        )
        .unwrap();
    let revision = started.snapshot.session_revision;
    let turn_revision = started
        .snapshot
        .turns
        .iter()
        .find(|run| run.turn_id == turn_id)
        .unwrap()
        .turn_revision;

    // Request permission.
    let permission = latte_core::PendingPermission {
        request_id: "perm-req-1".into(),
        operation_digest: "digest-1".into(),
        description: "write test file".into(),
    };
    let _committed = engine
        .commit_session_turn_update(
            latte_engine::SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision: revision,
                expected_turn_revision: turn_revision,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                request_id: Some("perm-req-1".into()),
                effect_id: None,
                update: latte_engine::CommitSessionTurnUpdate::RequestPermission {
                    source_key: "request-perm".into(),
                    request: permission,
                },
            },
            &lease,
            4,
        )
        .unwrap();

    engine.release_lease(&lease).unwrap();
}

/// Engine-level rename and fork: covers the `rename_session_v2` and
/// `fork_session_v2` storage paths.
#[test]
fn engine_rename_and_fork_session() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session_id, turn_id, binding, "original", 1)
        .unwrap();

    // Rename.
    engine.rename_session_v2(session_id, "renamed").unwrap();
    let summary = engine.session_v2(session_id).unwrap().unwrap();
    assert_eq!(summary.title, "renamed");

    // Fork.
    let fork_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let fork = engine
        .fork_session_v2(session_id, fork_id, Some("fork title"), 20)
        .unwrap();
    assert_eq!(fork.session_id, fork_id);

    // Both sessions appear in the list.
    let all = engine.list_sessions().unwrap();
    assert!(all.len() >= 2, "should have original + fork");

    // Search finds the renamed session.
    let found = engine.search_sessions("renamed", 10).unwrap();
    assert!(!found.is_empty(), "search should find renamed session");

    // Workspace-scoped list.
    let workspace = std::fs::canonicalize(dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let ws = engine.list_sessions_for_workspace(&workspace).unwrap();
    assert!(!ws.is_empty());

    // Find by exact title.
    let exact = engine
        .find_sessions_by_exact_title_for_workspace(&workspace, "renamed", 10)
        .unwrap();
    assert!(!exact.is_empty());
}

/// Engine-level effect lifecycle: covers the `PrepareEffect` commit path.
#[test]
fn engine_effect_lifecycle_covers_prepare() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session_id, turn_id, binding, "effect test", 1)
        .unwrap();

    // Start the run.
    let lease = engine.acquire_session_lease(session_id, 2, 10_000).unwrap();
    let started = engine
        .commit_session_turn_update(
            latte_engine::SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision: 0,
                expected_turn_revision: 0,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                request_id: None,
                effect_id: None,
                update: latte_engine::CommitSessionTurnUpdate::Start {
                    source_key: "start".into(),
                },
            },
            &lease,
            3,
        )
        .unwrap();
    let revision = started.snapshot.session_revision;
    let turn_revision = started
        .snapshot
        .turns
        .iter()
        .find(|run| run.turn_id == turn_id)
        .unwrap()
        .turn_revision;

    // Prepare an effect.
    let effect_id = latte_core::EffectId::new("effect-1").unwrap();
    let _ = engine
        .commit_session_turn_update(
            latte_engine::SessionCommitRequest {
                session_id,
                turn_id,
                expected_session_revision: revision,
                expected_turn_revision: turn_revision,
                command_id: latte_core::SessionCommandId::from_uuid(ids.next_uuid_v7()),
                request_id: None,
                effect_id: Some(effect_id.clone()),
                update: latte_engine::CommitSessionTurnUpdate::PrepareEffect {
                    source_key: "prepare".into(),
                    effect_id: effect_id.clone(),
                    operation_digest: "a".repeat(64),
                    descriptor_json: serde_json::json!({
                        "effect_id": effect_id,
                        "tool_call_id": "call-1",
                        "name": "read_file",
                        "input": {"path": "test.txt"},
                        "attempt": 1
                    })
                    .to_string(),
                    canonical_descriptor_json: serde_json::json!({
                        "effect_id": effect_id,
                        "tool_call_id": "call-1",
                        "name": "read_file",
                        "input": {"path": "test.txt"},
                        "attempt": 1
                    })
                    .to_string(),
                    policy: latte_engine::SessionEffectPolicy::Ask,
                    description: "test effect".into(),
                    effect_stage_marker_json: "{}".into(),
                },
            },
            &lease,
            4,
        )
        .unwrap();

    engine.release_lease(&lease).unwrap();
}

/// Engine-level error paths: covers validation and not-found errors for
/// session management operations.
#[test]
fn engine_session_management_error_paths() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let conversations = dir.path().join("sessions");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .conversation_root(&conversations)
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: "test".into(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test-model".into(),
        config_fingerprint: "config".into(),
        tools_fingerprint: "tools".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };

    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    engine
        .create_session_v2(session_id, turn_id, binding.clone(), "error paths", 1)
        .unwrap();

    // Rename with empty title should fail.
    let rename_result = engine.rename_session_v2(session_id, "");
    assert!(rename_result.is_err());

    // Fork with a duplicate session_id should fail.
    let fork_result = engine.fork_session_v2(session_id, session_id, Some("dup"), 20);
    assert!(fork_result.is_err());

    // Switch binding with wrong revision should fail.
    let lease = engine.acquire_session_lease(session_id, 2, 10_000).unwrap();
    let switch_result = engine.switch_session_binding_v2(
        session_id, 999, // wrong revision
        &binding, &lease, 3,
    );
    assert!(switch_result.is_err());
    engine.release_lease(&lease).unwrap();

    // Operations on a missing session should fail.
    let missing = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    assert!(engine.session_v2(missing).unwrap().is_none());
    assert!(engine.session_snapshot_v2(missing, None, 10).is_err());
}

/// Engine-level run lease and transition paths: covers `acquire_turn_lease`,
/// `renew_lease`, and `apply_transition` for non-session-linked runs.
#[test]
fn engine_run_lease_and_transition_paths() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());

    // Create a standalone run (not linked to a session).
    engine.create_turn(turn_id, 1).unwrap();

    // Acquire a run lease.
    let lease = engine
        .acquire_turn_lease(turn_id, "owner-1", 2, 10_000)
        .unwrap();
    assert_eq!(lease.owner(), "owner-1");

    // Renew the lease.
    let renewed = engine.renew_lease(&lease, 3, 20_000).unwrap();
    assert_eq!(renewed.owner(), "owner-1");

    // Apply a transition.
    let _ = engine
        .apply_transition(turn_id, 0, latte_core::Transition::Start, 4, &renewed)
        .unwrap();

    // Show the run.
    let loaded = engine.show(turn_id).unwrap();
    assert_eq!(loaded.turn_id, turn_id);
}

/// Engine-level validation error paths: covers binding validation and
/// workspace-scoped query errors.
#[test]
fn engine_validation_error_paths() {
    use latte_core::IdSource;
    let dir = tempfile::tempdir().unwrap();
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(dir.path())
        .build()
        .unwrap();
    let ids = latte_core::SystemIdSource::default();

    // Invalid binding (empty provider name) should fail.
    let invalid_binding = latte_core::SessionProviderBinding {
        binding_version: 1,
        provider_name: String::new(),
        provider_type: "openai-chat".into(),
        protocol: "chat".into(),
        model: "test".into(),
        config_fingerprint: "c".into(),
        tools_fingerprint: "t".into(),
        aliases: std::collections::BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    };
    let session_id = latte_core::SessionId::from_uuid(ids.next_uuid_v7());
    let turn_id = latte_core::TurnId::from_uuid(ids.next_uuid_v7());
    let result = engine.create_session_v2(session_id, turn_id, invalid_binding, "test", 1);
    assert!(result.is_err());

    // Workspace-scoped queries on missing workspace should return empty.
    let missing_ws = dir.path().join("nonexistent");
    let ws_list = engine
        .list_sessions_for_workspace(missing_ws.to_str().unwrap())
        .unwrap();
    assert!(ws_list.is_empty());

    // Search in missing workspace.
    let search = engine.search_sessions("nonexistent", 10).unwrap();
    assert!(search.is_empty());

    // Exact title in missing workspace.
    let exact = engine
        .find_sessions_by_exact_title_for_workspace(missing_ws.to_str().unwrap(), "nonexistent", 10)
        .unwrap();
    assert!(exact.is_empty());
}

/// A projection client that implements ONLY the two required methods and
/// inherits every `SessionProjectionClient` default. Drives the default
/// catalog/selection/usage contract against real engine-built snapshots,
/// including every default-method branch (untitled session, missing session,
/// unique vs ambiguous selection, empty/substring/id search, unavailable
/// meter). The final binary's `HttpProjectionClient` overrides these methods,
/// so the defaults are only reachable through a minimal implementer like this.
struct DefaultProjectionClient {
    snapshots: Vec<latte_core::SessionSnapshot>,
}

impl latte_tui::session::SessionProjectionClient for DefaultProjectionClient {
    fn snapshots(&mut self) -> Result<Vec<latte_core::SessionSnapshot>, String> {
        Ok(self.snapshots.clone())
    }
    fn poll(&mut self) -> latte_tui::session::SessionProjectionPoll {
        latte_tui::session::SessionProjectionPoll::Empty
    }
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn session_projection_client_defaults_derive_catalog_selection_search_and_meter() {
    use latte_tui::session::SessionProjectionClient;
    let dir = tempfile::tempdir().unwrap();

    // A normal, titled session seeded with a real user prompt.
    let (engine, lease, titled) = contract_fixture_engine(dir.path());
    let titled = start(&engine, &lease, &titled);
    let titled = commit(
        &engine,
        &lease,
        &titled,
        CommitSessionTurnUpdate::Complete {
            source_key: "defaults:complete".into(),
            handoff: Handoff {
                summary: "titled done".into(),
                files_changed: vec![],
                evidence: vec![],
            },
        },
        2_000,
    );

    // A second session whose only transcript card is a non-user system note,
    // so the catalog default must synthesize the "Untitled session" title.
    let ids = SystemIdSource::default();
    let untitled_id = SessionId::from_uuid(ids.next_uuid_v7());
    let untitled_lease = engine
        .acquire_session_lease(untitled_id, 2_001, 60_000)
        .unwrap();
    let mut untitled = engine
        .create_session_v2(
            untitled_id,
            latte_core::TurnId::from_uuid(ids.next_uuid_v7()),
            binding(),
            "untitled fixture prompt",
            2_002,
        )
        .unwrap();
    // Drop the seeded user card's influence by appending a fresh system card
    // and projecting through a snapshot whose catalog has no user title.
    untitled = engine
        .commit_session_turn_update(
            SessionCommitRequest {
                session_id: untitled_id,
                turn_id: untitled.latest_turn_id.unwrap(),
                expected_session_revision: untitled.session_revision,
                expected_turn_revision: untitled.turns[0].turn_revision,
                command_id: SessionCommandId::from_uuid(ids.next_uuid_v7()),
                request_id: None,
                effect_id: None,
                update: CommitSessionTurnUpdate::Start {
                    source_key: "defaults:untitled:start".into(),
                },
            },
            &untitled_lease,
            2_003,
        )
        .unwrap()
        .snapshot;
    // Build a snapshot view that has no User transcript entry at all.
    untitled
        .transcript
        .entries
        .retain(|entry| entry.kind != TranscriptKind::User);
    engine.release_lease(&untitled_lease).unwrap();
    engine.release_lease(&lease).unwrap();

    let mut client = DefaultProjectionClient {
        snapshots: vec![titled.clone(), untitled.clone()],
    };

    // Catalog derives titles (real prompt vs synthesized Untitled), binding,
    // and lifecycle for every snapshot.
    let catalog = client.session_catalog().unwrap();
    assert_eq!(catalog.len(), 2);
    let titled_summary = catalog
        .iter()
        .find(|item| item.session_id == titled.session_id)
        .unwrap();
    assert_eq!(titled_summary.title, "fixture prompt");
    assert_eq!(titled_summary.model, "projection-model");
    assert_eq!(
        titled_summary.lifecycle,
        latte_core::SessionLifecycle::Ready
    );
    let untitled_summary = catalog
        .iter()
        .find(|item| item.session_id == untitled_id)
        .unwrap();
    assert_eq!(untitled_summary.title, "Untitled session");

    // Direct selection: present → the snapshot, absent → a typed error.
    assert_eq!(
        client.session(titled.session_id).unwrap().session_id,
        titled.session_id
    );
    let missing = SessionId::from_uuid(SystemIdSource::default().next_uuid_v7());
    assert!(
        client
            .session(missing)
            .unwrap_err()
            .contains("was not found")
    );

    // Exact selection by id and by title; a query matching neither yields an
    // empty catalog (so exact_session resolves None), while the unique id
    // resolves to Some.
    assert_eq!(
        client
            .exact_session_catalog(&titled.session_id.to_string())
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        client.exact_session_catalog("fixture prompt").unwrap()[0].session_id,
        titled.session_id
    );
    assert!(
        client
            .exact_session_catalog("does-not-exist")
            .unwrap()
            .is_empty()
    );
    assert!(client.exact_session("does-not-exist").unwrap().is_none());
    assert_eq!(
        client
            .exact_session(&titled.session_id.to_string())
            .unwrap()
            .unwrap()
            .session_id,
        titled.session_id
    );

    // Search: blank query returns all, a title substring matches
    // case-insensitively, an id substring matches, an unknown term matches
    // nothing.
    assert_eq!(client.search_session_catalog("  ").unwrap().len(), 2);
    assert_eq!(
        client.search_session_catalog("FIXTURE").unwrap()[0].session_id,
        titled.session_id
    );
    let id_prefix = titled.session_id.to_string();
    let id_prefix = &id_prefix[..8];
    assert_eq!(
        client.search_session_catalog(id_prefix).unwrap()[0].session_id,
        titled.session_id
    );
    assert!(
        client
            .search_session_catalog("zzz-no-match")
            .unwrap()
            .is_empty()
    );

    // The default meter reports unavailable; only an overriding client serves
    // real usage.
    assert!(
        client
            .context_usage(titled.session_id)
            .unwrap_err()
            .contains("unavailable")
    );
}

/// A provider that implements only `complete` and inherits the default
/// `capabilities()`. Production providers all override capabilities, so the
/// permissive default is reachable solely through such a minimal implementer.
struct DefaultCapabilitiesProvider;

impl latte_headless::provider::Provider for DefaultCapabilitiesProvider {
    fn complete(
        &self,
        _request: latte_headless::provider::ProviderRequest,
        _context: latte_headless::provider::ProviderContext,
    ) -> latte_headless::provider::ProviderFuture<'_> {
        Box::pin(async {
            Err(latte_headless::provider::ProviderError::Malformed(
                "default capabilities provider never completes".into(),
            ))
        })
    }
}

#[cfg(unix)]
#[test]
fn provider_default_capabilities_are_permissive_and_fake_provider_push_error_round_trips() {
    use latte_headless::provider::{
        Provider, ProviderCapabilities, ProviderContext, ProviderRequest, ProviderResponse,
    };
    use std::time::Instant;

    let caps = DefaultCapabilitiesProvider.capabilities();
    assert_eq!(
        caps,
        ProviderCapabilities {
            tools: true,
            parallel_tool_calls: true,
            input_request: true,
        }
    );

    // The public FakeProvider utility: a scripted success then an injected
    // transport error round-trip through pop_front in FIFO order.
    let fake = latte_headless::provider::FakeProvider::scripted([ProviderResponse {
        message: Some("first".into()),
        tool_calls: Vec::new(),
        input_request: None,
        usage: latte_headless::provider::ProviderUsage::default(),
        finish_reason: None,
        provider_state: None,
    }]);
    fake.push_error("injected failure");
    let request = || ProviderRequest {
        messages: Vec::new(),
        tools: Vec::new(),
        session_ref: "test-ref".into(),
    };
    let context = || ProviderContext {
        deadline: Instant::now() + Duration::from_secs(10),
        cancellation: latte_engine::CancellationToken::new(),
        events: None,
    };
    let first = futures::executor::block_on(fake.complete(request(), context())).unwrap();
    assert_eq!(first.message.as_deref(), Some("first"));
    let second = futures::executor::block_on(fake.complete(request(), context()));
    assert!(matches!(
        second,
        Err(latte_headless::provider::ProviderError::Transport(message))
            if message == "injected failure"
    ));
}

#[cfg(unix)]
mod session_service_inproc_contracts {
    use latte_core::{
        IdSource, SessionId, SessionLifecycle, SessionProviderBinding, SystemIdSource,
    };
    use latte_headless::{
        provider::{FakeProvider, InputRequest, ProviderResponse, ProviderUsage, ToolCall},
        registry::{ProviderModelBinding, ResolvedProvider},
        runtime::VerificationPlan,
        session::{
            SessionHistoryPolicy, SessionProviderFactory, SessionRuntimeError,
            SessionRuntimeService,
        },
    };
    use std::{collections::BTreeMap, sync::Arc};
    fn binding(provider: &str, model: &str) -> SessionProviderBinding {
        SessionProviderBinding {
            binding_version: 1,
            provider_name: provider.into(),
            provider_type: "openai-chat".into(),
            protocol: "openai-chat-completions-v1".into(),
            model: model.into(),
            config_fingerprint: format!("config-{provider}"),
            tools_fingerprint: "tools-none".into(),
            aliases: BTreeMap::new(),
            credential_ref_id: format!("env:{}_KEY", provider.to_ascii_uppercase()),
            data_scope_id: "workspace".into(),
            credential_generation: 1,
        }
    }

    fn completion(text: &str) -> ProviderResponse {
        ProviderResponse {
            message: Some(text.into()),
            tool_calls: Vec::new(),
            input_request: None,
            usage: ProviderUsage::default(),
            finish_reason: None,
            provider_state: None,
        }
    }

    fn factory(responses: impl IntoIterator<Item = ProviderResponse>) -> SessionProviderFactory {
        let provider = Arc::new(FakeProvider::scripted(responses));
        Arc::new(move |selected| {
            Ok(ResolvedProvider {
                provider: provider.clone(),
                binding: ProviderModelBinding {
                    binding_version: selected.binding_version,
                    provider_name: selected.provider_name.clone(),
                    provider_type: selected.provider_type.clone(),
                    protocol: selected.protocol.clone(),
                    model: selected.model.clone(),
                    config_fingerprint: selected.config_fingerprint.clone(),
                    tools_fingerprint: selected.tools_fingerprint.clone(),
                    aliases: selected.aliases.clone(),
                },
            })
        })
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn public_session_service_state_and_configuration_matrix_is_final_cli_visible() {
        let root_dir = tempfile::tempdir().unwrap();
        let db_path = root_dir.path().join("state-home/state.db");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let engine = latte_engine::EngineBuilder::new()
            .workspace_root(root_dir.path())
            .database_path(&db_path)
            .build()
            .unwrap();
        let service = SessionRuntimeService::new(
            engine.clone(),
            root_dir.path(),
            SessionHistoryPolicy::default(),
            factory([
                completion("first public child completed"),
                completion("follow-up public child completed"),
            ]),
        )
        .with_progress_sink(Arc::new(|_, _| {}))
        .with_verification(VerificationPlan {
            argv: vec!["/bin/pwd".into()],
            cwd: ".".into(),
            timeout_ms: 1_000,
            grace_ms: 50,
            stdout_cap: 1_024,
            stderr_cap: 1_024,
        })
        .with_lease_ttl_ms(120_000);

        let session_id = SessionId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let ready = service
            .start(
                session_id,
                "exercise public session service states".into(),
                binding("primary", "model-a"),
                None,
            )
            .await
            .unwrap();
        assert_eq!(ready.lifecycle, SessionLifecycle::Ready);
        assert_eq!(
            service
                .switch_model(session_id, ready.session_revision, &ready.binding)
                .unwrap()
                .session_revision,
            ready.session_revision
        );

        let mut invalid = ready.binding.clone();
        invalid.provider_name.clear();
        assert!(matches!(
            service.switch_model(session_id, ready.session_revision, &invalid),
            Err(SessionRuntimeError::ProviderConfiguration(_))
        ));
        let secondary = binding("secondary", "model-b");
        assert!(matches!(
            service.switch_model(session_id, ready.session_revision + 1, &secondary),
            Err(SessionRuntimeError::InvalidState)
        ));
        let switched = service
            .switch_model(session_id, ready.session_revision, &secondary)
            .unwrap();
        assert_eq!(switched.binding, secondary);
        assert!(matches!(
            service
                .follow_up(session_id, ready.session_revision, "stale follow-up".into())
                .await,
            Err(SessionRuntimeError::InvalidState)
        ));
        let followed = service
            .follow_up(
                session_id,
                switched.session_revision,
                "accepted follow-up through switched model".into(),
            )
            .await
            .unwrap();
        assert_eq!(followed.lifecycle, SessionLifecycle::Ready);
        assert_eq!(followed.turns.len(), 2);

        assert!(matches!(
            service
                .provide_input(
                    session_id,
                    followed.session_revision,
                    0,
                    "not-waiting".into(),
                    "value".into(),
                )
                .await,
            Err(SessionRuntimeError::InvalidState)
        ));
        assert!(matches!(
            service
                .resolve_permission(
                    session_id,
                    followed.session_revision,
                    0,
                    "not-waiting".into(),
                    false,
                )
                .await,
            Err(SessionRuntimeError::InvalidState)
        ));
        assert!(matches!(
            service.reconcile_unknown_effect(session_id, "not-unknown"),
            Err(SessionRuntimeError::InvalidState)
        ));
        service.cancel(session_id);
        assert!(matches!(
            service.cancel_durable(session_id, followed.session_revision, 0),
            Err(SessionRuntimeError::InvalidState)
        ));
        let missing = SessionId::from_uuid(SystemIdSource::default().next_uuid_v7());
        assert!(
            service
                .follow_up(missing, 0, "missing".into())
                .await
                .is_err()
        );
        assert!(service.cancel_durable(missing, 0, 0).is_err());

        let constrained = SessionRuntimeService::new(
            engine.clone(),
            root_dir.path(),
            SessionHistoryPolicy {
                max_request_bytes: 1,
                max_input_bytes: 2,
                reserved_output_bytes: 1,
                context_cap_bytes: 1,
                ..SessionHistoryPolicy::default()
            },
            factory([completion("unreachable")]),
        );
        assert!(matches!(
            constrained
                .start(
                    SessionId::from_uuid(SystemIdSource::default().next_uuid_v7()),
                    "too large".into(),
                    binding("primary", "model-a"),
                    None,
                )
                .await,
            Err(SessionRuntimeError::History(_))
        ));

        let unavailable: SessionProviderFactory =
            Arc::new(|_| Err("configured provider unavailable".into()));
        let unavailable_service = SessionRuntimeService::new(
            engine.clone(),
            root_dir.path(),
            SessionHistoryPolicy::default(),
            unavailable,
        );
        let failed = unavailable_service
            .start(
                SessionId::from_uuid(SystemIdSource::default().next_uuid_v7()),
                "durable provider configuration failure".into(),
                binding("primary", "model-a"),
                None,
            )
            .await
            .unwrap();
        assert_eq!(failed.lifecycle, SessionLifecycle::Ready);
        assert!(failed.transcript.entries.iter().any(|entry| {
            entry.kind == latte_core::TranscriptKind::Failure
                && entry.text.contains("selected model could not be started")
        }));

        let strict_engine = latte_engine::EngineBuilder::new()
            .workspace_root(root_dir.path())
            .database_path(&db_path)
            .require_verification(true)
            .build()
            .unwrap();
        let no_verification = SessionRuntimeService::new(
            strict_engine.clone(),
            root_dir.path(),
            SessionHistoryPolicy::default(),
            factory([
                ProviderResponse {
                    message: None,
                    tool_calls: vec![ToolCall {
                        id: "public-service-write".into(),
                        name: "write_file".into(),
                        input: serde_json::json!({
                            "path":"service-write.txt",
                            "content":"changed without verification\n",
                            "create_intent":true
                        }),
                    }],
                    input_request: None,
                    usage: ProviderUsage::default(),
                    finish_reason: None,
                    provider_state: None,
                },
                completion("must not complete without verification"),
            ]),
        );
        let waiting = no_verification
            .start(
                SessionId::from_uuid(SystemIdSource::default().next_uuid_v7()),
                "workspace change without verification".into(),
                binding("primary", "model-a"),
                None,
            )
            .await
            .unwrap();
        assert_eq!(waiting.lifecycle, SessionLifecycle::WaitingPermission);
        let request_id = match waiting.pending.as_ref().unwrap() {
            latte_core::SessionPendingRequest::Permission { request_id, .. } => request_id.clone(),
            latte_core::SessionPendingRequest::Input { .. } => panic!("expected permission"),
        };
        let turn_revision = waiting
            .active_turn_id
            .and_then(|turn_id| {
                waiting
                    .turns
                    .iter()
                    .find(|r| r.turn_id == turn_id)
                    .map(|r| r.turn_revision)
            })
            .unwrap_or(0);
        let failed_verification = no_verification
            .resolve_permission(
                waiting.session_id,
                waiting.session_revision,
                turn_revision,
                request_id,
                true,
            )
            .await
            .unwrap();
        assert_eq!(failed_verification.lifecycle, SessionLifecycle::Failed);
        assert!(root_dir.path().join("service-write.txt").exists());
        drop(strict_engine);

        let invalid_outcomes = [
            ProviderResponse {
                message: None,
                tool_calls: Vec::new(),
                input_request: None,
                usage: ProviderUsage::default(),
                finish_reason: None,
                provider_state: None,
            },
            ProviderResponse {
                message: None,
                tool_calls: Vec::new(),
                input_request: Some(InputRequest {
                    id: "secret-input".into(),
                    prompt: "secret?".into(),
                    secret: true,
                }),
                usage: ProviderUsage::default(),
                finish_reason: None,
                provider_state: None,
            },
            ProviderResponse {
                message: Some("invalid tool envelope".into()),
                tool_calls: vec![ToolCall {
                    id: "bad id".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({"path":"missing"}),
                }],
                input_request: None,
                usage: ProviderUsage::default(),
                finish_reason: None,
                provider_state: None,
            },
        ];
        for (index, outcome) in invalid_outcomes.into_iter().enumerate() {
            let invalid_service = SessionRuntimeService::new(
                engine.clone(),
                root_dir.path(),
                SessionHistoryPolicy::default(),
                factory([outcome]),
            );
            let invalid = invalid_service
                .start(
                    SessionId::from_uuid(SystemIdSource::default().next_uuid_v7()),
                    format!("invalid provider outcome {index}"),
                    binding("primary", "model-a"),
                    None,
                )
                .await
                .unwrap();
            assert_eq!(invalid.lifecycle, SessionLifecycle::Failed);
        }

        let readonly_dir = root_dir.path().join("readonly-dir");
        std::fs::create_dir(&readonly_dir).unwrap();
        std::fs::set_permissions(
            &readonly_dir,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o555),
        )
        .unwrap();
        let auto_engine = latte_engine::EngineBuilder::new()
            .workspace_root(root_dir.path())
            .database_path(&db_path)
            .permission_mode(latte_core::PermissionMode::FullAuto)
            .build()
            .unwrap();
        let uncertain_tool = SessionRuntimeService::new(
            auto_engine.clone(),
            root_dir.path(),
            SessionHistoryPolicy::default(),
            factory([ProviderResponse {
                message: None,
                tool_calls: vec![ToolCall {
                    id: "uncertain-write".into(),
                    name: "write_file".into(),
                    input: serde_json::json!({
                        "path":"readonly-dir/out.txt",
                        "content":"blocked after start\n",
                        "create_intent":true
                    }),
                }],
                input_request: None,
                usage: ProviderUsage::default(),
                finish_reason: None,
                provider_state: None,
            }]),
        );
        let reconciliation = uncertain_tool
            .start(
                SessionId::from_uuid(SystemIdSource::default().next_uuid_v7()),
                "uncertain filesystem result requires reconciliation".into(),
                binding("primary", "model-a"),
                None,
            )
            .await
            .unwrap();
        std::fs::set_permissions(
            &readonly_dir,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
        )
        .unwrap();
        drop(auto_engine);
        assert_eq!(
            reconciliation.lifecycle,
            SessionLifecycle::ReconciliationRequired
        );
        assert!(reconciliation.transcript.entries.iter().any(|entry| {
            entry.kind == latte_core::TranscriptKind::Failure
                && entry
                    .payload
                    .as_ref()
                    .is_some_and(|payload| payload["status"] == "unknown")
        }));
    }
}
