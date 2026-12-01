use latte_core::{
    EventId, IdSource, PermissionMode, SessionCommandId, SessionEvent, SessionId, SessionLifecycle,
    SessionProviderBinding, SystemIdSource, TurnId,
};
use latte_engine::{EngineBuilder, StorageError};
use std::collections::BTreeMap;

fn test_binding() -> SessionProviderBinding {
    SessionProviderBinding {
        binding_version: 1,
        provider_name: "primary".into(),
        provider_type: "openai-chat".into(),
        protocol: "openai-chat-completions-v1".into(),
        model: "mock".into(),
        config_fingerprint: "cfg-fp".into(),
        tools_fingerprint: "tools-fp".into(),
        aliases: BTreeMap::new(),
        credential_ref_id: "env:TEST_KEY".into(),
        data_scope_id: "workspace".into(),
        credential_generation: 1,
    }
}

#[test]
fn typed_ids_expose_their_underlying_uuid_without_string_roundtrips() {
    let source = SystemIdSource::default();
    let run = TurnId::from_uuid(source.next_uuid_v7());
    let command = SessionCommandId::from_uuid(source.next_uuid_v7());
    let event = EventId::from_uuid(source.next_uuid_v7());
    assert_eq!(TurnId::from_uuid(run.as_uuid()), run);
    assert_eq!(SessionCommandId::from_uuid(command.as_uuid()), command);
    assert_eq!(EventId::from_uuid(event.as_uuid()), event);
}

#[tokio::test]
async fn public_session_storage_lease_manifest_and_subscription_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineBuilder::new()
        .workspace_root(dir.path())
        .database_path(dir.path().join("state.db"))
        .enabled_tools(["read_file", "list_directory"])
        .deny_globs(["secret/**"])
        .build()
        .unwrap();
    let tool_names = engine
        .tool_descriptors()
        .into_iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    assert!(tool_names.contains(&"read_file".to_owned()));
    assert!(tool_names.contains(&"list_directory".to_owned()));
    #[cfg(unix)]
    assert!(tool_names.contains(&"process".to_owned()));
    #[cfg(not(unix))]
    assert!(!tool_names.contains(&"process".to_owned()));
    assert!(
        !engine
            .workspace_manifest()
            .unwrap()
            .contains_key(r#"["state.db"]"#)
    );
    std::fs::write(dir.path().join("state.db-important.rs"), "one").unwrap();
    let first_manifest = engine.workspace_manifest().unwrap();
    let important_key = r#"["state.db-important.rs"]"#;
    assert!(first_manifest.contains_key(important_key));
    std::fs::write(dir.path().join("state.db-important.rs"), "two").unwrap();
    let second_manifest = engine.workspace_manifest().unwrap();
    assert_ne!(
        first_manifest[important_key],
        second_manifest[important_key]
    );

    let source = SystemIdSource::default();
    let session_id = SessionId::from_uuid(source.next_uuid_v7());
    let turn_id = TurnId::from_uuid(source.next_uuid_v7());
    let cmd_id = SessionCommandId::from_uuid(source.next_uuid_v7());
    let mut subscription = engine.subscribe_sessions();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(5), subscription.recv())
            .await
            .is_err()
    );

    let lease = engine.acquire_session_lease(session_id, 2, 100).unwrap();
    let renewed = engine.renew_lease(&lease, 3, 100).unwrap();
    let outcome = engine
        .create_started_session_v2_with_mode(
            &cmd_id,
            session_id,
            turn_id,
            test_binding(),
            "public v2 lifecycle",
            Some(PermissionMode::AutoEdit),
            &renewed,
            4,
            None,
        )
        .unwrap();
    let latte_core::CreateOutcome::Created(snapshot) = outcome else {
        panic!("expected fresh session creation");
    };
    assert_eq!(snapshot.lifecycle, SessionLifecycle::Running);
    assert_eq!(snapshot.permission_mode, PermissionMode::AutoEdit);

    let received = subscription.recv().await.unwrap();
    assert_eq!(received.session_id, session_id);
    assert_eq!(
        received.event,
        SessionEvent::LifecycleChanged {
            lifecycle: SessionLifecycle::Running,
            turn_id: Some(turn_id),
        }
    );

    engine.release_lease(&renewed).unwrap();
    assert!(matches!(
        engine.renew_lease(&renewed, 13, 10),
        Err(StorageError::LeaseLost)
    ));
}

#[test]
fn builder_validation_is_exercised_through_public_api() {
    let dir = tempfile::tempdir().unwrap();
    let default_engine = EngineBuilder::new().build().unwrap();
    assert!(!default_engine.tool_descriptors().is_empty());

    let invalid = EngineBuilder::new()
        .workspace_root(dir.path().join("absent"))
        .build()
        .unwrap_err();
    assert!(matches!(invalid, StorageError::InvalidData(_)));
}
