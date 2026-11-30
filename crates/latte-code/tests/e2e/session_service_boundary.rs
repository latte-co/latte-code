use super::support::{ProviderReply, PtySession, Scenario, ScriptedProvider, json};
use std::time::Duration;

const TUI_READY: &[u8] = b"\x1b[>3u";
const F10: &[u8] = b"\x1b[21~";

#[cfg(unix)]
#[test]
fn final_binary_uncertain_filesystem_write_enters_reconciliation_and_renders_in_tui() {
    use std::os::unix::fs::PermissionsExt;

    let scenario = Scenario::new();
    let readonly_dir = scenario.root().join("readonly-dir");
    std::fs::create_dir_all(&readonly_dir).unwrap();
    std::fs::set_permissions(&readonly_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    let provider = ScriptedProvider::start([ProviderReply::tool_call(
        "uncertain-write",
        "write_file",
        &serde_json::json!({
            "path": "readonly-dir/out.txt",
            "content": "blocked after start\n",
            "create_intent": true
        }),
    )]);
    scenario.write_config(provider.endpoint(), r#"["/bin/pwd"]"#);
    let out = scenario.output(
        &[
            "--json",
            "run",
            "--permission-mode",
            "full-auto",
            "uncertain filesystem result requires reconciliation",
        ],
        |cmd| {
            cmd.env("TEST_OPENAI_KEY", "reconcile-secret");
        },
    );
    std::fs::set_permissions(&readonly_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let envelope = json(&out);
    let session_id = envelope["data"]["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        envelope["data"]["session"]["lifecycle"], "reconciliation_required",
        "{envelope}"
    );

    let mut tui = PtySession::spawn(scenario.command(&["tui"]));
    assert!(tui.wait_for_output(TUI_READY, Duration::from_secs(5)));
    tui.write(format!("/resume {session_id}\r").as_bytes());
    assert!(tui.wait_for_output(b"Reconciliation required", Duration::from_secs(5)));
    tui.write(F10);
    assert!(tui.finish(Duration::from_secs(5)).0.success());
}
