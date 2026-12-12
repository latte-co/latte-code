use super::{
    headless::{assert_tool_result_reached_provider, write_file_reply},
    support::{ProviderReply, ReplyGate, Scenario, ScriptedProvider, json},
};

/// A supervised `latte-code serve` child bound to an ephemeral loopback port.
/// v2 permission decisions go over HTTP (`POST
/// /v1/sessions/{id}/permissions/{req_id}`), not the removed `resume
/// --allow/--deny` CLI, so tests that need to resolve a permission drive this
/// standalone server and speak the HTTP contract directly. Dropping it
/// terminates the process group so no server survives the test.
pub(super) struct ServerChild {
    child: std::process::Child,
    port: u16,
    token: String,
    #[cfg(unix)]
    process_group: i32,
}

impl ServerChild {
    pub(super) fn start(scenario: &Scenario) -> Self {
        Self::start_with_env(scenario, &[])
    }

    pub(super) fn start_with_env(scenario: &Scenario, extra_env: &[(&str, &str)]) -> Self {
        use std::io::{BufRead, BufReader};
        use std::process::Stdio;

        let mut command = scenario.command(&["--json", "serve", "--port", "0"]);
        command
            .env("TEST_OPENAI_KEY", "e2e-server-secret")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, val) in extra_env {
            command.env(key, val);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().unwrap();
        #[cfg(unix)]
        let process_group = i32::try_from(child.id()).unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();

        // The first stdout line is the versioned readiness envelope.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let ready = loop {
            line.clear();
            let read = reader.read_line(&mut line).unwrap();
            if read > 0
                && let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim())
                && value["status"] == "listening"
            {
                break value;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "server did not report readiness; last line: {line:?}"
            );
        };
        let port = u16::try_from(ready["data"]["port"].as_u64().unwrap()).unwrap();
        let token_path = ready["data"]["token_path"].as_str().unwrap();
        let token = std::fs::read_to_string(token_path).unwrap();
        assert!(!token.is_empty(), "server token must not be empty");

        Self {
            child,
            port,
            token,
            #[cfg(unix)]
            process_group,
        }
    }

    pub(super) fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub(super) fn token(&self) -> &str {
        &self.token
    }

    /// Issues one framed HTTP/1.1 request over loopback and returns the
    /// parsed (status, JSON body) pair. The Bearer token is attached
    /// automatically.
    pub(super) fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&serde_json::Value>,
        extra_headers: &[(&str, &str)],
    ) -> (u16, serde_json::Value) {
        use std::fmt::Write as _;
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let payload = body.map(|value| serde_json::to_vec(value).unwrap());
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nAuthorization: Bearer {}\r\n",
            self.token
        );
        for (name, value) in extra_headers {
            let _ = write!(request, "{name}: {value}\r\n");
        }
        if let Some(payload) = &payload {
            request.push_str("Content-Type: application/json\r\n");
            let _ = write!(request, "Content-Length: {}\r\n", payload.len());
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        if let Some(payload) = &payload {
            stream.write_all(payload).unwrap();
        }
        stream.flush().unwrap();

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP response must have a header terminator");
        let header_text = String::from_utf8_lossy(&raw[..split]).into_owned();
        let status = header_text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .expect("status line");
        let body_bytes = &raw[split + 4..];
        let value = if body_bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(body_bytes).unwrap_or(serde_json::Value::Null)
        };
        (status, value)
    }

    /// Resolves (creating if needed) the workspace id for the scenario root.
    pub(super) fn create_workspace(&self, scenario: &Scenario) -> String {
        let root = scenario.root().to_string_lossy().into_owned();
        let (status, body) = self.request(
            "POST",
            "/v1/workspaces",
            Some(&serde_json::json!({ "path": root })),
            &[],
        );
        assert_eq!(status, 200, "create workspace: {body:?}");
        body["workspace_id"].as_str().unwrap().to_string()
    }

    /// Creates a session through the crash-safe contract: a fresh client
    /// `session_id` + `command_id` in the body and a matching `Idempotency-Key`.
    pub(super) fn create_session(
        &self,
        workspace_id: &str,
        prompt: &str,
        binding: &serde_json::Value,
    ) -> String {
        let session_id = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let body = serde_json::json!({
            "session_id": session_id,
            "command_id": command_id,
            "prompt": prompt,
            "binding": binding,
        });
        let (status, resp) = self.request(
            "POST",
            &format!("/v1/workspaces/{workspace_id}/sessions"),
            Some(&body),
            &[("Idempotency-Key", &command_id)],
        );
        assert_eq!(status, 202, "create session: {resp:?}");
        resp["session_id"].as_str().unwrap().to_string()
    }

    /// Fetches the authoritative session snapshot.
    pub(super) fn snapshot(&self, session_id: &str) -> serde_json::Value {
        let (status, body) = self.request("GET", &format!("/v1/sessions/{session_id}"), None, &[]);
        assert_eq!(status, 200, "snapshot: {body:?}");
        body["snapshot"].clone()
    }

    /// Polls until the session parks at `WaitingPermission`, returning the
    /// (session revision, request id, run revision) needed for the decision.
    pub(super) fn wait_for_permission(&self, session_id: &str) -> (u64, String, u64) {
        for _ in 0..200 {
            let snapshot = self.snapshot(session_id);
            if snapshot["lifecycle"].as_str() == Some("waiting_permission") {
                return (
                    snapshot["revision"].as_u64().unwrap(),
                    snapshot["pending"]["request_id"]
                        .as_str()
                        .unwrap()
                        .to_string(),
                    snapshot["pending"]["expected_turn_revision"]
                        .as_u64()
                        .unwrap(),
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("session {session_id} never reached WaitingPermission");
    }

    /// Resolves a pending permission request over HTTP.
    pub(super) fn resolve_permission(
        &self,
        session_id: &str,
        request_id: &str,
        revision: u64,
        turn_revision: u64,
        allow: bool,
    ) -> (u16, serde_json::Value) {
        self.request(
            "POST",
            &format!("/v1/sessions/{session_id}/permissions/{request_id}"),
            Some(&serde_json::json!({
                "allow": allow,
                "expected_session_revision": revision,
                "expected_turn_revision": turn_revision,
            })),
            &[],
        )
    }

    /// Polls until the session reaches a terminal lifecycle, returning the
    /// snapshot.
    pub(super) fn wait_for_terminal(&self, session_id: &str) -> serde_json::Value {
        for _ in 0..300 {
            let snapshot = self.snapshot(session_id);
            let lifecycle = snapshot["lifecycle"].as_str().unwrap_or("");
            if !matches!(
                lifecycle,
                "running" | "waiting_permission" | "waiting_input"
            ) {
                return snapshot;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("session {session_id} never reached a terminal state");
    }
}

impl Drop for ServerChild {
    fn drop(&mut self) {
        // Ask the server to shut down gracefully first so it can flush its
        // coverage profile and exit cleanly; only force-kill as a fallback.
        #[cfg(unix)]
        {
            let group = nix::unistd::Pid::from_raw(self.process_group);
            let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGTERM);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    _ => break,
                }
            }
            let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Computes the exact v2 provider binding the server will accept, mirroring
/// what a co-located client does: load the same layered config and derive the
/// binding against the workspace engine's tool descriptors.
pub(super) fn server_binding(scenario: &Scenario) -> serde_json::Value {
    let (_config, registry) =
        latte_code::AppConfig::load_with_home(scenario.root(), Some(&scenario.home()))
            .expect("config loads for binding");
    let engine = latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .build()
        .expect("engine builds for binding");
    let tools = engine.tool_descriptors();
    let binding = registry
        .session_binding_for_default(&tools)
        .expect("default binding resolves");
    serde_json::to_value(binding).expect("binding serializes")
}

/// Opens a fresh engine against the shared durable store so a test can assert
/// engine-visible state (effect status, checkpoints) after the server exits.
fn engine_for(scenario: &Scenario) -> latte_engine::EngineHandle {
    std::fs::create_dir_all(scenario.database_path().parent().unwrap()).unwrap();
    latte_engine::EngineBuilder::new()
        .workspace_root(scenario.root())
        .database_path(scenario.database_path())
        .build()
        .unwrap()
}

/// CLI `show`/`list` against a standalone server, exercising the v2 CLI
/// contract (`data.session` / `data.sessions[]`) end to end.
fn cli_show(scenario: &Scenario, server: &ServerChild, session_id: &str) -> std::process::Output {
    scenario.output(
        &[
            "--json",
            "show",
            session_id,
            "--server",
            &server.url(),
            "--token",
            server.token(),
        ],
        |_| {},
    )
}

fn cli_list(scenario: &Scenario, server: &ServerChild) -> std::process::Output {
    scenario.output(
        &[
            "--json",
            "list",
            "--server",
            &server.url(),
            "--token",
            server.token(),
        ],
        |_| {},
    )
}

/// Finds the completion transcript card's handoff evidence, if any.
fn completion_evidence(snapshot: &serde_json::Value) -> Option<&Vec<serde_json::Value>> {
    snapshot["transcript"]["entries"]
        .as_array()?
        .iter()
        .find(|entry| entry["kind"] == "completion")
        .and_then(|entry| entry["payload"]["handoff"]["evidence"].as_array())
}

#[test]
#[allow(clippy::too_many_lines)]
fn run_waiting_resume_allow_and_deny_are_durable_across_processes() {
    // Allow journey: a write_file permission is resolved over HTTP, the effect
    // runs, verification auto-allows, and the session completes durably.
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        write_file_reply("allow-write"),
        ProviderReply::completion("done"),
    ]);
    scenario.write_config_with_database(
        provider.endpoint(),
        r#"["/bin/pwd"]"#,
        "state/nested/custom.db",
    );
    let server = ServerChild::start(&scenario);
    let workspace = server.create_workspace(&scenario);
    let binding = server_binding(&scenario);
    let session_id = server.create_session(&workspace, "finish safely", &binding);
    let (revision, request_id, turn_revision) = server.wait_for_permission(&session_id);
    let (allow_status, allow_body) =
        server.resolve_permission(&session_id, &request_id, revision, turn_revision, true);
    assert_eq!(allow_status, 200, "allow: {allow_body:?}");
    let terminal = server.wait_for_terminal(&session_id);
    assert_eq!(terminal["lifecycle"], "ready");
    assert_eq!(terminal["turns"][0]["status"], "completed");

    // The completed session is visible through the v2 CLI show/list contract.
    let shown = cli_show(&scenario, &server, &session_id);
    assert!(
        shown.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&shown.stdout),
        String::from_utf8_lossy(&shown.stderr)
    );
    assert_eq!(
        json(&shown)["data"]["session"]["turns"][0]["status"],
        "completed"
    );
    let listed = cli_list(&scenario, &server);
    assert!(listed.status.success());
    assert!(
        json(&listed)["data"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|session| session["session_id"] == session_id)
    );
    assert!(!scenario.root().join("state/nested/custom.db").exists());
    assert!(scenario.database_path().exists());
    provider.assert_consumed();

    // Deny journey: a denied write_file permission fails the run durably with
    // permission_denied, the effect is observed-failed, and no checkpoint
    // survives that could resume the child.
    let denied_scenario = Scenario::new();
    let denied_provider = ScriptedProvider::start([write_file_reply("deny-write")]);
    denied_scenario.write_config_with_database(
        denied_provider.endpoint(),
        r#"["/bin/pwd"]"#,
        "state/deny.db",
    );
    let denied_server = ServerChild::start(&denied_scenario);
    let denied_workspace = denied_server.create_workspace(&denied_scenario);
    let denied_binding = server_binding(&denied_scenario);
    let denied_session =
        denied_server.create_session(&denied_workspace, "deny safely", &denied_binding);
    let (d_revision, d_request, d_run_rev) = denied_server.wait_for_permission(&denied_session);
    let waiting = denied_server.snapshot(&denied_session);
    let effect_id = waiting["pending"]["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (deny_status, deny_body) =
        denied_server.resolve_permission(&denied_session, &d_request, d_revision, d_run_rev, false);
    assert_eq!(deny_status, 200, "deny: {deny_body:?}");
    let denied_terminal = denied_server.wait_for_terminal(&denied_session);
    assert_eq!(denied_terminal["lifecycle"], "ready");
    assert_eq!(denied_terminal["turns"][0]["status"], "failed");
    assert_eq!(
        denied_terminal["turns"][0]["failure_code"],
        "permission_denied"
    );
    // The denied run is terminal and its pending permission is consumed; the
    // session returns to `ready` for a follow-up but the failed child cannot
    // be resumed (v2 session-linked runs carry no runtime checkpoint).
    assert!(denied_terminal["pending"].is_null());
    denied_provider.assert_consumed();
    drop(denied_server);
    let engine = engine_for(&denied_scenario);
    assert_eq!(
        engine.effect_status(&effect_id).unwrap(),
        latte_engine::EffectStatus::ObservedFailed
    );
}

#[test]
fn write_file_deny_never_mutates_and_never_reenters_the_provider() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([write_file_reply("deny-write")]);
    scenario.write_config(provider.endpoint(), r#"["/bin/pwd"]"#);

    let server = ServerChild::start(&scenario);
    let workspace = server.create_workspace(&scenario);
    let binding = server_binding(&scenario);
    let session_id = server.create_session(&workspace, "create new.txt", &binding);
    let (revision, request_id, turn_revision) = server.wait_for_permission(&session_id);
    let waiting = server.snapshot(&session_id);
    let effect_id = waiting["pending"]["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!scenario.root().join("new.txt").exists());

    let (deny_status, deny_body) =
        server.resolve_permission(&session_id, &request_id, revision, turn_revision, false);
    assert_eq!(deny_status, 200, "deny: {deny_body:?}");
    let terminal = server.wait_for_terminal(&session_id);
    assert_eq!(terminal["turns"][0]["status"], "failed");
    assert_eq!(terminal["turns"][0]["failure_code"], "permission_denied");
    assert!(!scenario.root().join("new.txt").exists());
    provider.assert_consumed();
    assert_eq!(provider.requests().len(), 1);
    drop(server);
    let engine = engine_for(&scenario);
    assert_eq!(
        engine.effect_status(&effect_id).unwrap(),
        latte_engine::EffectStatus::ObservedFailed
    );
}

#[test]
fn write_file_allow_resumes_in_a_new_process_verifies_and_completes_once() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        write_file_reply("allow-write"),
        ProviderReply::completion("done"),
    ]);
    scenario.write_config(provider.endpoint(), r#"["/bin/pwd"]"#);

    let server = ServerChild::start(&scenario);
    let workspace = server.create_workspace(&scenario);
    let binding = server_binding(&scenario);
    let session_id = server.create_session(&workspace, "create new.txt", &binding);
    let (revision, request_id, turn_revision) = server.wait_for_permission(&session_id);
    let (allow_status, allow_body) =
        server.resolve_permission(&session_id, &request_id, revision, turn_revision, true);
    assert_eq!(allow_status, 200, "allow: {allow_body:?}");
    let terminal = server.wait_for_terminal(&session_id);
    assert_eq!(terminal["lifecycle"], "ready");
    assert_eq!(terminal["turns"][0]["status"], "completed");
    assert_eq!(
        std::fs::read_to_string(scenario.root().join("new.txt")).unwrap(),
        "created by e2e\n"
    );
    let evidence = completion_evidence(&terminal).expect("completion card carries evidence");
    assert_eq!(evidence.len(), 1);
    assert_eq!(evidence[0]["status"], "passed");
    provider.assert_consumed();
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_tool_result_reached_provider(&requests[1].body);

    // A repeated permission decision on the consumed request is rejected and
    // never re-executes the effect or re-enters the provider.
    let (repeat_status, _) =
        server.resolve_permission(&session_id, &request_id, revision, turn_revision, true);
    assert!(
        repeat_status == 404 || repeat_status == 409,
        "repeat permission returned {repeat_status}"
    );
    assert_eq!(
        std::fs::read_to_string(scenario.root().join("new.txt")).unwrap(),
        "created by e2e\n"
    );
    assert_eq!(provider.requests().len(), 2);
}

#[test]
fn failed_verification_is_durable_and_never_claims_completion() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        write_file_reply("failing-verification-write"),
        ProviderReply::completion("done"),
    ]);
    scenario.write_config(
        provider.endpoint(),
        r#"["/usr/bin/grep","-q","not-present","new.txt"]"#,
    );

    let server = ServerChild::start(&scenario);
    let workspace = server.create_workspace(&scenario);
    let binding = server_binding(&scenario);
    let session_id = server.create_session(&workspace, "create new.txt", &binding);
    let (revision, request_id, turn_revision) = server.wait_for_permission(&session_id);
    let (allow_status, allow_body) =
        server.resolve_permission(&session_id, &request_id, revision, turn_revision, true);
    assert_eq!(allow_status, 200, "allow: {allow_body:?}");
    let terminal = server.wait_for_terminal(&session_id);
    assert_eq!(terminal["lifecycle"], "ready");
    assert_eq!(terminal["turns"][0]["status"], "failed");
    assert_eq!(
        std::fs::read_to_string(scenario.root().join("new.txt")).unwrap(),
        "created by e2e\n"
    );
    // The failure is durable in the transcript and never claims completion.
    assert!(
        terminal["transcript"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["kind"] == "failure"
                && entry["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("verification failed"))
    );
    let shown = cli_show(&scenario, &server, &session_id);
    assert!(shown.status.success());
    assert_eq!(
        json(&shown)["data"]["session"]["turns"][0]["status"],
        "failed"
    );
    assert_ne!(
        json(&shown)["data"]["session"]["turns"][0]["status"],
        "completed"
    );
    provider.assert_consumed();
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_tool_result_reached_provider(&requests[1].body);
}

#[test]
fn observed_write_file_missing_jsonl_tool_result_repairs_without_remutating_workspace() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        write_file_reply("repair-write-1"),
        ProviderReply::input_request("after-write", "Confirm handoff?", false),
    ]);
    scenario.write_config_with_provider_fields(
        provider.endpoint(),
        r#"["/bin/pwd"]"#,
        ".latte/latte-code.db",
        ",compatibility_input_request:true",
    );

    let session_id = {
        let server = ServerChild::start(&scenario);
        let workspace = server.create_workspace(&scenario);
        let binding = server_binding(&scenario);
        let session_id = server.create_session(&workspace, "write then pause", &binding);
        let (revision, request_id, turn_revision) = server.wait_for_permission(&session_id);
        let (allow_status, allow_body) =
            server.resolve_permission(&session_id, &request_id, revision, turn_revision, true);
        assert_eq!(allow_status, 200, "allow: {allow_body:?}");
        for _ in 0..200 {
            let snap = server.snapshot(&session_id);
            if snap["lifecycle"].as_str() == Some("waiting_input") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            server.snapshot(&session_id)["lifecycle"].as_str(),
            Some("waiting_input")
        );
        session_id
    };

    let target_file = scenario.root().join("new.txt");
    assert_eq!(
        std::fs::read_to_string(&target_file).unwrap(),
        "created by e2e\n"
    );
    // Overwrite the file on disk after the effect was observed; repairing the
    // missing JSONL `ToolResult` must never re-execute `write_file`.
    std::fs::write(&target_file, "user-edited-after-tool\n").unwrap();

    let files = scenario.session_files();
    assert_eq!(files.len(), 1);
    let jsonl_path = &files[0];
    let original = std::fs::read_to_string(jsonl_path).unwrap();
    let stripped: Vec<&str> = original
        .lines()
        .filter(|line| !line.contains(r#""kind":"tool_result""#))
        .collect();
    assert!(stripped.len() < original.lines().count());
    std::fs::write(jsonl_path, format!("{}\n", stripped.join("\n"))).unwrap();

    let shown = scenario.output(&["--json", "show", &session_id], |cmd| {
        cmd.env("TEST_OPENAI_KEY", "e2e-server-secret");
    });
    assert!(shown.status.success());
    let entries = json(&shown)["data"]["session"]["transcript"]["entries"]
        .as_array()
        .unwrap()
        .clone();
    assert!(entries.iter().any(|entry| {
        entry["kind"] == "tool_result" && entry["payload"]["tool_call_id"] == "repair-write-1"
    }));
    assert_eq!(
        std::fs::read_to_string(&target_file).unwrap(),
        "user-edited-after-tool\n",
        "repairing missing ToolResult must never re-execute write_file"
    );
    provider.assert_consumed();
}

#[test]
fn orphaned_jsonl_symlink_in_session_bucket_fails_closed() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([ProviderReply::completion("symlink baseline")]);
    scenario.write_config(provider.endpoint(), r#"["/bin/pwd"]"#);
    let initial = scenario.output(&["--json", "run", "seed session bucket"], |cmd| {
        cmd.env("TEST_OPENAI_KEY", "symlink-secret");
    });
    assert!(initial.status.success());

    let files = scenario.session_files();
    assert_eq!(files.len(), 1);
    let jsonl_path = files[0].clone();
    let outside_target = scenario.home().join("outside-target.jsonl");
    std::fs::rename(&jsonl_path, &outside_target).unwrap();
    std::os::unix::fs::symlink(&outside_target, &jsonl_path).unwrap();

    let db_path = scenario.database_path();
    std::fs::remove_file(&db_path).unwrap();
    let _ = std::fs::remove_file(format!("{}-wal", db_path.display()));
    let _ = std::fs::remove_file(format!("{}-shm", db_path.display()));

    let listed = scenario.output(&["--json", "list"], |cmd| {
        cmd.env("TEST_OPENAI_KEY", "symlink-secret");
    });
    assert_eq!(listed.status.code(), Some(70));
    assert_eq!(json(&listed)["error"]["code"], "internal");
}

#[test]
#[allow(clippy::too_many_lines)]
fn legacy_mode1_large_file_baseline_still_requires_verification() {
    const FILE_LEN: u64 = 16 * 1024 * 1024 + 1;
    const MODIFIED_SECS: u64 = 1_700_000_000;
    // SHA-256 of `oversized:16777217:1700000000000000000`, the historical
    // mode-1 identity for this fixed-size/mtime sparse file.
    const LEGACY_IDENTITY: &str =
        "56e9fa6d4fc67deb3616b191bc63548a6342d72607ea8285effeeee94a249eaf";

    let scenario = Scenario::new();
    for name in ["large.bin", "rewritten.bin"] {
        let large_file = scenario.root().join(name);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&large_file)
            .unwrap();
        file.set_len(FILE_LEN).unwrap();
        file.set_modified(
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(MODIFIED_SECS),
        )
        .unwrap();
    }

    let completion_gate = ReplyGate::new();
    let provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "legacy-baseline-noop",
            "process",
            &serde_json::json!({"shell": ":"}),
        ),
        ProviderReply::completion("completed without changing the large file")
            .gated(&completion_gate),
    ]);
    scenario.write_config(provider.endpoint(), r#"["/bin/pwd"]"#);
    let server = ServerChild::start(&scenario);
    let workspace = server.create_workspace(&scenario);
    let binding = server_binding(&scenario);
    let session_id = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string();
    let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string();
    let (create_status, create_body) = server.request(
        "POST",
        &format!("/v1/workspaces/{workspace}/sessions"),
        Some(&serde_json::json!({
            "session_id": session_id,
            "command_id": command_id,
            "prompt": "run a no-op shell command",
            "binding": binding,
            "permission_mode": "full_auto",
        })),
        &[("Idempotency-Key", &command_id)],
    );
    assert_eq!(create_status, 202, "create session: {create_body:?}");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let (turn_id, manifest_json) = loop {
        assert!(
            std::time::Instant::now() < deadline,
            "provider never reached the gated completion request"
        );
        if provider.requests().len() >= 2 {
            let connection = rusqlite::Connection::open(scenario.database_path()).unwrap();
            let row = connection.query_row(
                "SELECT tb.turn_id, tb.manifest_json, tb.captured \
                 FROM turn_baselines tb \
                 JOIN session_turns st ON st.turn_id = tb.turn_id \
                 WHERE st.session_id = ?1",
                [&session_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            );
            if let Ok((turn_id, manifest_json, captured)) = row {
                assert_eq!(captured, 4, "new baseline must use exact content mode");
                break (turn_id, manifest_json);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };

    let mut manifest: std::collections::BTreeMap<String, String> =
        serde_json::from_str(&manifest_json).unwrap();
    assert_eq!(manifest.len(), 2, "expected two large-file entries");
    for key in manifest.keys().cloned().collect::<Vec<_>>() {
        manifest.insert(key, LEGACY_IDENTITY.to_owned());
    }
    let connection = rusqlite::Connection::open(scenario.database_path()).unwrap();
    connection
        .execute(
            "UPDATE turn_baselines SET manifest_json = ?1, captured = 1 WHERE turn_id = ?2",
            [serde_json::to_string(&manifest).unwrap(), turn_id.clone()],
        )
        .unwrap();
    drop(connection);

    // Preserve the legacy size/mtime identity for `rewritten.bin` while
    // changing its bytes. `large.bin` remains untouched and proves the mixed
    // legacy format to the comparison logic.
    let rewritten = scenario.root().join("rewritten.bin");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&rewritten)
        .unwrap();
    std::io::Write::write_all(&mut file, &[1_u8]).unwrap();
    file.set_modified(
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(MODIFIED_SECS),
    )
    .unwrap();
    drop(file);
    std::fs::write(
        scenario.root().join("added-after-baseline.txt"),
        "created after the legacy baseline\n",
    )
    .unwrap();

    completion_gate.release();
    let terminal = server.wait_for_terminal(&session_id);
    assert_eq!(terminal["lifecycle"], "ready", "{terminal}");
    let shown = cli_show(&scenario, &server, &session_id);
    assert!(
        shown.status.success(),
        "show failed: stdout={} stderr={}",
        String::from_utf8_lossy(&shown.stdout),
        String::from_utf8_lossy(&shown.stderr)
    );
    let shown_json: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    let completion_entry = shown_json["data"]["session"]["transcript"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|entry| entry["kind"] == "completion")
        .expect("completion entry");
    let files_changed = completion_entry["payload"]["handoff"]["files_changed"]
        .as_array()
        .unwrap();
    assert!(
        !files_changed
            .iter()
            .any(|path| path.as_str() == Some("large.bin")),
        "unchanged legacy large file polluted final handoff: {completion_entry}"
    );
    assert!(
        files_changed
            .iter()
            .any(|path| path.as_str() == Some("added-after-baseline.txt")),
        "new file was omitted from the legacy-baseline handoff: {completion_entry}"
    );
    let evidence_count: i64 = rusqlite::Connection::open(scenario.database_path())
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM evidence \
             WHERE turn_id = ?1 AND id = 'session-verification:' || ?1",
            [&turn_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        evidence_count, 1,
        "uncertain legacy baseline must run and record configured verification: {completion_entry}"
    );
    provider.assert_consumed();
}

#[test]
#[allow(clippy::too_many_lines)]
fn finalization_cancel_while_waiting_for_operation_gate_does_not_conflict() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "hold-operation-gate",
            "process",
            &serde_json::json!({"shell": "/bin/sleep 30"}),
        ),
        ProviderReply::completion("second session final"),
        ProviderReply::completion("first session final"),
    ]);
    scenario.write_config(provider.endpoint(), r#"["/bin/pwd"]"#);
    let server = ServerChild::start(&scenario);
    let workspace = server.create_workspace(&scenario);
    let binding = server_binding(&scenario);
    let create_session = |prompt: &str| {
        let session_id = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let (status, body) = server.request(
            "POST",
            &format!("/v1/workspaces/{workspace}/sessions"),
            Some(&serde_json::json!({
                "session_id": session_id,
                "command_id": command_id,
                "prompt": prompt,
                "binding": binding,
                "permission_mode": "full_auto",
            })),
            &[("Idempotency-Key", &command_id)],
        );
        assert_eq!(status, 202, "create session: {body:?}");
        session_id
    };

    let first = create_session("hold the global operation gate");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut effect_started = false;
    while std::time::Instant::now() < deadline {
        if let Ok(connection) = rusqlite::Connection::open(scenario.database_path()) {
            let status = connection.query_row(
                "SELECT e.status FROM effects e \
                 JOIN session_turns st ON st.turn_id = e.turn_id \
                 WHERE st.session_id = ?1 ORDER BY e.rowid DESC LIMIT 1",
                [&first],
                |row| row.get::<_, String>(0),
            );
            if status.as_deref() == Ok("started") {
                effect_started = true;
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(effect_started, "first process never started");
    // Let the first process acquire the workspace-wide operation gate.
    std::thread::sleep(std::time::Duration::from_millis(250));

    let second = create_session("complete without tools");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut saw_final = false;
    while std::time::Instant::now() < deadline {
        let snapshot = server.snapshot(&second);
        if snapshot["transcript"]["entries"]
            .as_array()
            .is_some_and(|entries| {
                entries.iter().any(|entry| {
                    entry["kind"] == "assistant" && entry["text"] == "second session final"
                })
            })
        {
            saw_final = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        saw_final,
        "second session never committed its final message"
    );
    // The finalizer registers its cancellation token before waiting for the
    // operation gate held by the first session.
    std::thread::sleep(std::time::Duration::from_millis(250));

    let mut cancel_status = None;
    for _ in 0..20 {
        let current = server.snapshot(&second);
        let session_revision = current["revision"].as_u64().unwrap();
        let turn_revision = current["turns"][0]["turn_revision"].as_u64().unwrap();
        let (status, body) = server.request(
            "POST",
            &format!("/v1/sessions/{second}/cancel"),
            Some(&serde_json::json!({
                "expected_session_revision": session_revision,
                "expected_turn_revision": turn_revision,
            })),
            &[],
        );
        if status == 200 {
            cancel_status = Some(status);
            break;
        }
        assert_eq!(status, 409, "unexpected cancel response: {body:?}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(
        cancel_status,
        Some(200),
        "finalizer cancel kept returning 409"
    );

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let snapshot = server.snapshot(&second);
        if snapshot["lifecycle"] == "interrupted" {
            break;
        }
        assert_ne!(
            snapshot["lifecycle"], "ready",
            "second session completed despite cancellation"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "finalizer did not settle after cancellation: {snapshot}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let first_snapshot = server.snapshot(&first);
    let (cancel_status, cancel_body) = server.request(
        "POST",
        &format!("/v1/sessions/{first}/cancel"),
        Some(&serde_json::json!({
            "expected_session_revision": first_snapshot["revision"].as_u64().unwrap(),
            "expected_turn_revision": first_snapshot["turns"][0]["turn_revision"].as_u64().unwrap(),
        })),
        &[],
    );
    assert_eq!(cancel_status, 200, "cleanup cancel failed: {cancel_body:?}");
}

#[test]
#[allow(clippy::too_many_lines)]
fn finalization_scan_cancellation_is_accepted_and_keeps_lease_alive() {
    const SCAN_FILE_LEN: u64 = 4 * 1024 * 1024 * 1024;
    let scenario = Scenario::new();
    let scan_file = scenario.root().join("slow-scan.bin");
    let completion_gate = ReplyGate::new();

    let provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "slow-final-scan-noop",
            "process",
            &serde_json::json!({"shell": ":"}),
        ),
        ProviderReply::completion("late final message").gated(&completion_gate),
    ]);
    scenario.write_config(provider.endpoint(), r#"["/bin/pwd"]"#);
    let server = ServerChild::start_with_env(&scenario, &[("LATTE_LEASE_TTL_MS", "1000")]);
    let workspace = server.create_workspace(&scenario);
    let binding = server_binding(&scenario);
    let session_id = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string();
    let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string();
    let (create_status, create_body) = server.request(
        "POST",
        &format!("/v1/workspaces/{workspace}/sessions"),
        Some(&serde_json::json!({
            "session_id": session_id,
            "command_id": command_id,
            "prompt": "finish with a slow workspace scan",
            "binding": binding,
            "permission_mode": "full_auto",
        })),
        &[("Idempotency-Key", &command_id)],
    );
    assert_eq!(create_status, 202, "create session: {create_body:?}");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while provider.requests().len() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "process never reached its second provider request"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // The process baseline is complete by the time the second provider request
    // starts. Add the large file only now so it slows the finalization scan,
    // not the pre-spawn baseline scan.
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(scan_file)
        .unwrap();
    file.set_len(SCAN_FILE_LEN).unwrap();
    drop(file);
    completion_gate.release();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut saw_final = false;
    while std::time::Instant::now() < deadline {
        let snapshot = server.snapshot(&session_id);
        if snapshot["transcript"]["entries"]
            .as_array()
            .is_some_and(|entries| {
                entries.iter().any(|entry| {
                    entry["kind"] == "assistant" && entry["text"] == "late final message"
                })
            })
        {
            saw_final = true;
            break;
        }
        assert_ne!(
            snapshot["lifecycle"], "failed",
            "session failed before final scan"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        saw_final,
        "final assistant message was never committed: {}",
        server.snapshot(&session_id)
    );
    // Observe an actual lease renewal while the multi-GB content hash is still
    // running. Waiting longer than the TTL without renewal would lose the
    // lease and move the session into recovery instead.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut baseline_expiry = None;
    let mut renewed = false;
    while std::time::Instant::now() < deadline {
        let snapshot = server.snapshot(&session_id);
        assert_eq!(
            snapshot["lifecycle"], "running",
            "final scan finished or lost its lease before renewal: {snapshot}"
        );
        if let Ok(connection) = rusqlite::Connection::open(scenario.database_path()) {
            let expiry = connection.query_row(
                "SELECT expires_at_ms FROM runtime_lease WHERE scope = 'session:' || ?1",
                [&session_id],
                |row| row.get::<_, i64>(0),
            );
            if let Ok(expiry) = expiry {
                if let Some(previous) = baseline_expiry {
                    if expiry > previous {
                        renewed = true;
                        break;
                    }
                } else {
                    baseline_expiry = Some(expiry);
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(renewed, "finalization did not renew its lease");

    let current = server.snapshot(&session_id);
    assert_eq!(
        current["lifecycle"], "running",
        "final scan finished before cancellation"
    );
    let (cancel_status, cancel_body) = server.request(
        "POST",
        &format!("/v1/sessions/{session_id}/cancel"),
        Some(&serde_json::json!({
            "expected_session_revision": current["revision"].as_u64().unwrap(),
            "expected_turn_revision": current["turns"][0]["turn_revision"].as_u64().unwrap(),
        })),
        &[],
    );
    assert_eq!(
        cancel_status, 200,
        "final scan cancel was rejected: {cancel_body:?}"
    );

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let snapshot = server.snapshot(&session_id);
        if snapshot["lifecycle"] == "interrupted" {
            break;
        }
        assert_ne!(
            snapshot["lifecycle"], "ready",
            "session completed despite cancellation"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "scan cancellation did not settle: {snapshot}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    provider.assert_consumed();
}

#[test]
#[allow(clippy::too_many_lines)]
fn skipped_baseline_blocks_mutating_but_not_readonly_process_turns() {
    let scenario = Scenario::new();
    let provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "skipped-baseline-mutating",
            "process",
            &serde_json::json!({"shell": ":"}),
        ),
        ProviderReply::completion("mutating turn must not complete"),
        ProviderReply::tool_call(
            "skipped-baseline-readonly",
            "process",
            &serde_json::json!({"argv": ["/bin/pwd"]}),
        ),
        ProviderReply::completion("readonly turn may complete without a baseline diff"),
    ]);
    scenario.write_config(provider.endpoint(), r#"["/bin/pwd"]"#);
    let server = ServerChild::start(&scenario);
    let workspace = server.create_workspace(&scenario);
    let binding = server_binding(&scenario);
    let create_session = |prompt: &str| {
        let session_id = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string();
        let (status, body) = server.request(
            "POST",
            &format!("/v1/workspaces/{workspace}/sessions"),
            Some(&serde_json::json!({
                "session_id": session_id,
                "command_id": command_id,
                "prompt": prompt,
                "binding": binding,
                "permission_mode": "full_auto",
            })),
            &[("Idempotency-Key", &command_id)],
        );
        assert_eq!(status, 202, "create session: {body:?}");
        session_id
    };
    let mark_baseline_skipped = |mode: i64| {
        let connection = rusqlite::Connection::open(scenario.database_path()).unwrap();
        connection
            .execute_batch(&format!(
                "DROP TRIGGER IF EXISTS skip_lazy_baseline;\
                 CREATE TRIGGER skip_lazy_baseline \
                 AFTER UPDATE OF manifest_json ON turn_baselines \
                 FOR EACH ROW WHEN OLD.captured = 0 AND NEW.captured = 4 \
                 BEGIN \
                   UPDATE turn_baselines SET captured = {mode} WHERE turn_id = NEW.turn_id; \
                 END;"
            ))
            .unwrap();
    };

    let mark_new_baseline_skipped = |mode: i64| {
        let connection = rusqlite::Connection::open(scenario.database_path()).unwrap();
        connection
            .execute_batch(&format!(
                "DROP TRIGGER IF EXISTS skip_lazy_baseline;\
                 DROP TRIGGER IF EXISTS skip_new_baseline;\
                 CREATE TRIGGER skip_new_baseline \
                 AFTER INSERT ON turn_baselines \
                 FOR EACH ROW WHEN NEW.captured = 0 \
                 BEGIN \
                   UPDATE turn_baselines SET captured = {mode} WHERE turn_id = NEW.turn_id; \
                 END;"
            ))
            .unwrap();
    };

    mark_baseline_skipped(-1);
    let mutating = create_session("run a mutating process with a skipped baseline");
    let terminal = server.wait_for_terminal(&mutating);
    assert!(
        matches!(
            terminal["lifecycle"].as_str(),
            Some("failed" | "interrupted")
        ),
        "mutating process completed with a skipped baseline: {terminal}"
    );
    assert!(
        terminal["transcript"]["entries"]
            .as_array()
            .is_none_or(|entries| entries.iter().all(|entry| entry["kind"] != "completion")),
        "skipped baseline produced a completion handoff: {terminal}"
    );

    mark_new_baseline_skipped(7);
    let readonly = create_session("run a readonly process with an unknown baseline mode");
    let terminal = server.wait_for_terminal(&readonly);
    assert_eq!(
        terminal["lifecycle"], "ready",
        "readonly process should not require a mutating-process baseline diff: {terminal}"
    );
    provider.assert_consumed();
}

#[test]
fn pre_spawn_baseline_failure_does_not_report_existing_files_as_changed() {
    let scenario = Scenario::new();
    std::fs::write(scenario.root().join("existing.txt"), "already here\n").unwrap();
    let tool_gate = ReplyGate::new();
    let provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "pre-spawn-baseline-failure",
            "process",
            &serde_json::json!({"shell": "touch should_not_exist.txt"}),
        )
        .gated(&tool_gate),
        ProviderReply::completion("completed without spawning the command"),
    ]);
    scenario.write_config(provider.endpoint(), r#"["/bin/pwd"]"#);
    let server = ServerChild::start(&scenario);
    let workspace = server.create_workspace(&scenario);
    let binding = server_binding(&scenario);
    let session_id = latte_core::SessionId::from_uuid(uuid::Uuid::now_v7()).to_string();
    let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7()).to_string();
    let (create_status, create_body) = server.request(
        "POST",
        &format!("/v1/workspaces/{workspace}/sessions"),
        Some(&serde_json::json!({
            "session_id": session_id,
            "command_id": command_id,
            "prompt": "run a command that must not start",
            "binding": binding,
            "permission_mode": "full_auto",
        })),
        &[("Idempotency-Key", &command_id)],
    );
    assert_eq!(create_status, 202, "create session: {create_body:?}");

    let connection = rusqlite::Connection::open(scenario.database_path()).unwrap();
    let turn_id: String = connection
        .query_row(
            "SELECT turn_id FROM session_turns WHERE session_id = ?1",
            [&session_id],
            |row| row.get(0),
        )
        .unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_lazy_baseline_persist \
             BEFORE UPDATE OF manifest_json ON turn_baselines \
             FOR EACH ROW \
             WHEN OLD.captured = 0 AND NEW.captured = 4 \
             BEGIN \
               SELECT RAISE(FAIL, 'injected baseline persistence failure'); \
             END;",
        )
        .unwrap();
    drop(connection);

    tool_gate.release();
    let terminal = server.wait_for_terminal(&session_id);
    assert_eq!(terminal["lifecycle"], "ready", "{terminal}");
    assert!(
        !scenario.root().join("should_not_exist.txt").exists(),
        "process spawned after its baseline persistence failed"
    );

    let connection = rusqlite::Connection::open(scenario.database_path()).unwrap();
    let (effect_status, post_evidence): (String, Option<String>) = connection
        .query_row(
            "SELECT status, post_evidence_json FROM effects \
             WHERE turn_id = ?1 ORDER BY rowid DESC LIMIT 1",
            [&turn_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(effect_status, "observed_failed");
    let evidence: serde_json::Value =
        serde_json::from_str(&post_evidence.expect("certified failure evidence")).unwrap();
    assert_eq!(evidence["payload"]["not_spawned"], true, "{evidence}");
    drop(connection);

    let shown = cli_show(&scenario, &server, &session_id);
    assert!(
        shown.status.success(),
        "show failed: stdout={} stderr={}",
        String::from_utf8_lossy(&shown.stdout),
        String::from_utf8_lossy(&shown.stderr)
    );
    let shown_json: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    let completion_entry = shown_json["data"]["session"]["transcript"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|entry| entry["kind"] == "completion")
        .expect("completion entry");
    let files_changed = completion_entry["payload"]["handoff"]["files_changed"]
        .as_array()
        .unwrap();
    assert!(
        files_changed.is_empty(),
        "unspawned process fabricated changes from the uncaptured baseline: {completion_entry}"
    );
    provider.assert_consumed();
}

#[test]
#[allow(clippy::too_many_lines)]
fn unix_process_cancel_interrupts_directly_and_unreadable_file_cannot_bypass_verification() {
    use std::os::unix::fs::PermissionsExt;

    // 1. Live `POST /cancel` on a started Unix `process` (`/bin/sleep 15`) transitions directly
    //    to `interrupted` (no `reconciliation_required`) and accepts `/compact` while `Interrupted`.
    let cancel_scen = Scenario::new();
    std::fs::write(cancel_scen.root().join("seed.txt"), "seed\n").unwrap();
    let cancel_provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "ls-pre",
            "list_directory",
            &serde_json::json!({ "path": "." }),
        ),
        ProviderReply::tool_call(
            "slow-sleep",
            "process",
            &serde_json::json!({ "argv": ["/bin/sleep", "15"] }),
        ),
        ProviderReply::completion("Resumed cleanly after Unix process cancellation."),
        ProviderReply::completion("COMPACT-ON-INTERRUPTED-SUMMARY"),
    ]);
    cancel_scen.write_config(cancel_provider.endpoint(), r#"["/bin/pwd"]"#);
    let server = ServerChild::start(&cancel_scen);
    let ws = server.create_workspace(&cancel_scen);
    let binding = server_binding(&cancel_scen);
    let (create_st, create_body) = server.request(
        "POST",
        &format!("/v1/workspaces/{ws}/sessions"),
        Some(&serde_json::json!({
            "session_id": "01900000-0000-7000-8000-00000000a800",
            "command_id": "01900000-0000-7000-8000-00000000a801",
            "prompt": "run slow command",
            "binding": binding,
            "permission_mode": "full_auto"
        })),
        &[("Idempotency-Key", "01900000-0000-7000-8000-00000000a801")],
    );
    assert_eq!(create_st, 202, "{create_body}");
    let sid = create_body["session_id"].as_str().unwrap().to_string();

    let mut started_revs = None;
    for _ in 0..200 {
        let snap = server.snapshot(&sid);
        if snap["transcript"]["entries"]
            .as_array()
            .is_some_and(|entries| {
                entries
                    .iter()
                    .filter(|e| e["kind"] == "system" && e["payload"]["status"] == "started")
                    .count()
                    >= 2
            })
        {
            started_revs = Some((
                snap["revision"].as_u64().unwrap(),
                snap["turns"][0]["turn_revision"].as_u64().unwrap(),
            ));
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    started_revs.expect("sleep 15 never started");
    let mut cancelled = false;
    for _ in 0..50 {
        let cur = server.snapshot(&sid);
        let session_rev = cur["revision"].as_u64().unwrap();
        let turn_rev = cur["turns"][0]["turn_revision"].as_u64().unwrap();
        let (st, _) = server.request(
            "POST",
            &format!("/v1/sessions/{sid}/cancel"),
            Some(&serde_json::json!({
                "expected_session_revision": session_rev,
                "expected_turn_revision": turn_rev
            })),
            &[],
        );
        if st == 200 {
            cancelled = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(cancelled, "cancel never accepted");
    for _ in 0..200 {
        if server.snapshot(&sid)["lifecycle"].as_str() == Some("interrupted") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let int_snap = server.snapshot(&sid);
    assert_eq!(int_snap["lifecycle"].as_str(), Some("interrupted"));
    // Single-turn `/compact` while `Interrupted` (`boundary == None`): elides `ls-pre` while keeping `slow-sleep`!
    let (cmp0_st, cmp0_body) = server.request(
        "POST",
        &format!("/v1/sessions/{sid}/compact"),
        Some(&serde_json::json!({})),
        &[],
    );
    assert_eq!(cmp0_st, 200, "{cmp0_body}");
    assert!(cmp0_body["state"]["compacted"].is_object(), "{cmp0_body}");
    let int_rev = server.snapshot(&sid)["revision"].as_u64().unwrap();

    // Send follow-up turn directly on `interrupted` session, then interrupt a 2nd turn or compact!
    let (fu_st, fu_body) = server.request(
        "POST",
        &format!("/v1/sessions/{sid}/follow-up"),
        Some(&serde_json::json!({
            "command_id": "01900000-0000-7000-8000-00000000a802",
            "prompt": "continue after cancel",
            "expected_session_revision": int_rev
        })),
        &[("Idempotency-Key", "01900000-0000-7000-8000-00000000a802")],
    );
    assert_eq!(fu_st, 202, "{fu_body}");
    for _ in 0..200 {
        if server.snapshot(&sid)["lifecycle"].as_str() == Some("ready") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(server.snapshot(&sid)["lifecycle"].as_str(), Some("ready"));
    let (cmp1_st, cmp1_body) = server.request(
        "POST",
        &format!("/v1/sessions/{sid}/compact"),
        Some(&serde_json::json!({})),
        &[],
    );
    assert_eq!(cmp1_st, 200, "{cmp1_body}");
    assert!(cmp1_body["state"]["compacted"].is_object(), "{cmp1_body}");
    // Second `/compact` now has zero unelided tool results in Turn 1, so it runs Tier 2 summary!
    let (cmp2_st, cmp2_body) = server.request(
        "POST",
        &format!("/v1/sessions/{sid}/compact"),
        Some(&serde_json::json!({})),
        &[],
    );
    assert_eq!(cmp2_st, 200, "{cmp2_body}");
    // `cmp1` runs Tier 2 summary since `cmp0` already elided `[6, 10]`; `cmp2` proves idempotent no-op!
    assert!(
        cmp2_body["state"]["nothing_to_compact"].is_object(),
        "{cmp2_body}"
    );
    cancel_provider.assert_consumed();

    // 2. Mutating `process` creating an unreadable (`0o000`) file MUST NOT silently skip configured
    //    verification (configured verification fails with `/usr/bin/false` — if unreadable files were
    //    skipped from the manifest, completion would falsely think 0 files changed and succeed!).
    let ver_scen = Scenario::new();
    let ver_provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "mk-unreadable",
            "process",
            &serde_json::json!({
                "shell": "printf 'mutated\\n' > locked_mut.txt && chmod 000 locked_mut.txt"
            }),
        ),
        ProviderReply::completion("Attempted completion with unreadable mutated file."),
    ]);
    ver_scen.write_config(ver_provider.endpoint(), r#"["/usr/bin/false"]"#);
    let ver_out = ver_scen.output(
        &["--json", "run", "--auto", "create unreadable file"],
        |cmd| {
            cmd.env("TEST_OPENAI_KEY", "ver-secret");
        },
    );
    let locked_path = ver_scen.root().join("locked_mut.txt");
    let enforced = std::fs::File::open(&locked_path).is_err();
    if locked_path.exists() {
        let _ = std::fs::set_permissions(&locked_path, std::fs::Permissions::from_mode(0o600));
    }
    if enforced {
        assert!(
            !ver_out.status.success(),
            "unreadable mutated file must never bypass failing configured verification: {}",
            String::from_utf8_lossy(&ver_out.stdout)
        );
    }

    // 3. Large unverified workspace (> 16,384 files): a mutating `process` turn must NOT hand off
    //    an incomplete `files_changed` list. The shell rewrite keeps both length and mtime.
    //    An unreadable file also exercises the lenient scan used when the bounded pass overflows.
    let large_scen = Scenario::new();
    for bucket in 0..170_u32 {
        let dir = large_scen.root().join(format!("mod_{bucket:02}"));
        std::fs::create_dir_all(&dir).unwrap();
        for idx in 0..100_u32 {
            std::fs::write(dir.join(format!("item_{idx:03}.txt")), "seed\n").unwrap();
        }
    }
    let locked_path = large_scen.root().join("locked-baseline.txt");
    std::fs::write(&locked_path, "unreadable without verification\n").unwrap();
    std::fs::set_permissions(&locked_path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let preserved_mtime =
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let timestamp_ref = large_scen.root().join("mod_00/timestamp_ref.txt");
    let rewritten_item = large_scen.root().join("mod_00/item_001.txt");
    std::fs::write(&timestamp_ref, "timestamp reference\n").unwrap();
    for path in [&timestamp_ref, &rewritten_item] {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(preserved_mtime)
            .unwrap();
    }
    let large_provider = ScriptedProvider::start([
        ProviderReply::tool_call(
            "large-proc",
            "process",
            &serde_json::json!({
                "shell": "printf 'SHLL\\n' > mod_00/item_001.txt && touch -r mod_00/timestamp_ref.txt mod_00/item_001.txt && printf 'new\\n' > large_shell_new.txt"
            }),
        ),
        ProviderReply::completion("Completed shell mutation in >16,384-file unverified repo."),
    ]);
    std::fs::create_dir_all(large_scen.home().join(".latte")).unwrap();
    std::fs::write(
        large_scen.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}},streaming:false}}}}}}"#,
            large_provider.endpoint()
        ),
    )
    .unwrap();
    let large_out = large_scen.output(
        &["--json", "run", "--auto", "mutate large unverified repo"],
        |cmd| {
            cmd.env("TEST_OPENAI_KEY", "large-secret");
        },
    );
    std::fs::set_permissions(&locked_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        large_out.status.success(),
        "large unverified run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&large_out.stdout),
        String::from_utf8_lossy(&large_out.stderr)
    );
    let large_env: serde_json::Value = serde_json::from_slice(&large_out.stdout).unwrap();
    let completion_entry = large_env["data"]["session"]["transcript"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|e| e["kind"] == "completion")
        .expect("completion entry in large repo");
    let files_changed: Vec<&str> = completion_entry["payload"]["handoff"]["files_changed"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert_eq!(
        files_changed,
        vec!["large_shell_new.txt", "mod_00/item_001.txt"],
        "large unverified repo (>16,384 files) handed off incomplete files_changed: {completion_entry}"
    );
    large_provider.assert_consumed();

    // 4. Headerless durable SQLite idempotency replay, mismatch rejection, and queued-mailbox
    //    cancel discard across `create_session`, `follow_up`, and `queue_follow_up`.
    let dedup_scen = Scenario::new();
    let dedup_provider = ScriptedProvider::start([
        ProviderReply::completion("durable alpha ready"),
        write_file_reply("ask-w-1"),
    ]);
    std::fs::create_dir_all(dedup_scen.home().join(".latte")).unwrap();
    std::fs::write(
        dedup_scen.home().join(".latte/latte-code.jsonc"),
        format!(
            r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],endpoint:{:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}},streaming:false}}}}}}"#,
            dedup_provider.endpoint()
        ),
    )
    .unwrap();
    let server = ServerChild::start(&dedup_scen);
    let (ws_status, ws_body) = server.request(
        "POST",
        "/v1/workspaces",
        Some(&serde_json::json!({ "path": dedup_scen.root() })),
        &[],
    );
    assert!(matches!(ws_status, 200 | 201), "{ws_status}: {ws_body}");
    let ws_id = ws_body["workspace_id"].as_str().unwrap();
    let (_, bind_body) = server.request(
        "GET",
        &format!("/v1/workspaces/{ws_id}/bindings"),
        None,
        &[],
    );
    let binding = bind_body["bindings"][0]["binding"].clone();

    let create_cid = "01900000-0000-7000-8000-000000000701";
    let sid = "01900000-0000-7000-8000-000000000702";
    let create_body = serde_json::json!({
        "session_id": sid,
        "command_id": create_cid,
        "prompt": "durable alpha",
        "binding": binding,
    });
    let (c1_status, c1_body) = server.request(
        "POST",
        &format!("/v1/workspaces/{ws_id}/sessions"),
        Some(&create_body),
        &[("Idempotency-Key", create_cid)],
    );
    assert_eq!(c1_status, 202, "{c1_body}");
    let ready_rev = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let (_, snap) = server.request("GET", &format!("/v1/sessions/{sid}"), None, &[]);
            if snap["snapshot"]["lifecycle"] == "ready" {
                break snap["snapshot"]["revision"].as_u64().unwrap();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "session did not become ready: {snap}"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    };

    let follow_cid = "01900000-0000-7000-8000-000000000703";
    let follow_body = serde_json::json!({
        "command_id": follow_cid,
        "expected_session_revision": ready_rev,
        "prompt": "pause on input",
    });
    let (follow_init_code, follow_init_resp) = server.request(
        "POST",
        &format!("/v1/sessions/{sid}/follow-up"),
        Some(&follow_body),
        &[("Idempotency-Key", follow_cid)],
    );
    assert_eq!(follow_init_code, 202, "{follow_init_resp}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let (perm_rev, perm_turn_rev) = loop {
        let (_, snap) = server.request("GET", &format!("/v1/sessions/{sid}"), None, &[]);
        if snap["snapshot"]["lifecycle"] == "waiting_permission" {
            break (
                snap["snapshot"]["revision"].as_u64().unwrap(),
                snap["snapshot"]["turns"][1]["turn_revision"]
                    .as_u64()
                    .unwrap(),
            );
        }
        assert!(
            std::time::Instant::now() < deadline,
            "follow-up did not reach waiting_permission: {snap}"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    };

    let queue_payload = serde_json::json!({
        "queue_id": "q-portable-701",
        "prompt": "queued behind input",
    });
    let (queue_init_code, queue_init_resp) = server.request(
        "POST",
        &format!("/v1/sessions/{sid}/queue"),
        Some(&queue_payload),
        &[],
    );
    assert_eq!(queue_init_code, 202, "{queue_init_resp}");
    let (q_replay, q_replay_body) = server.request(
        "POST",
        &format!("/v1/sessions/{sid}/queue"),
        Some(&queue_payload),
        &[],
    );
    assert_eq!(q_replay, 202, "{q_replay_body}");
    let (q_mismatch, q_mismatch_body) = server.request(
        "POST",
        &format!("/v1/sessions/{sid}/queue"),
        Some(&serde_json::json!({
            "queue_id": "q-portable-701",
            "prompt": "tampered queued prompt",
        })),
        &[],
    );
    assert_eq!(q_mismatch, 422, "{q_mismatch_body}");

    let (cancel_status, cancel_body) = server.request(
        "POST",
        &format!("/v1/sessions/{sid}/cancel"),
        Some(&serde_json::json!({
            "expected_session_revision": perm_rev,
            "expected_turn_revision": perm_turn_rev,
        })),
        &[],
    );
    assert_eq!(cancel_status, 200, "{cancel_body}");
    let (discard_code, discard_resp) = server.request(
        "GET",
        &format!("/v1/sessions/{sid}/queue/q-portable-701"),
        None,
        &[],
    );
    assert_eq!(discard_code, 200, "{discard_resp}");
    assert_eq!(discard_resp["status"], "discarded", "{discard_resp}");

    // Restart the standalone server so its in-memory idempotency ledger is empty, forcing
    // durable SQLite `session_command_dedup` mismatch (422) and exact replay (200) paths!
    drop(server);
    let server2 = ServerChild::start(&dedup_scen);
    let (_, reopened_ws_resp) = server2.request(
        "POST",
        "/v1/workspaces",
        Some(&serde_json::json!({ "path": dedup_scen.root() })),
        &[],
    );
    let reopened_ws_id = reopened_ws_resp["workspace_id"].as_str().unwrap();
    let (c_mismatch, c_mismatch_body) = server2.request(
        "POST",
        &format!("/v1/workspaces/{reopened_ws_id}/sessions"),
        Some(&serde_json::json!({
            "session_id": sid,
            "command_id": create_cid,
            "prompt": "tampered alpha",
            "binding": binding,
        })),
        &[("Idempotency-Key", create_cid)],
    );
    assert_eq!(c_mismatch, 422, "{c_mismatch_body}");
    let (c_replay, c_replay_body) = server2.request(
        "POST",
        &format!("/v1/workspaces/{reopened_ws_id}/sessions"),
        Some(&create_body),
        &[("Idempotency-Key", create_cid)],
    );
    assert_eq!(c_replay, 200, "{c_replay_body}");

    let (f_mismatch, f_mismatch_body) = server2.request(
        "POST",
        &format!("/v1/sessions/{sid}/follow-up"),
        Some(&serde_json::json!({
            "command_id": follow_cid,
            "expected_session_revision": ready_rev,
            "prompt": "tampered follow-up",
        })),
        &[("Idempotency-Key", follow_cid)],
    );
    assert_eq!(f_mismatch, 422, "{f_mismatch_body}");
    let (f_replay, f_replay_body) = server2.request(
        "POST",
        &format!("/v1/sessions/{sid}/follow-up"),
        Some(&follow_body),
        &[("Idempotency-Key", follow_cid)],
    );
    assert_eq!(f_replay, 200, "{f_replay_body}");
    dedup_provider.assert_consumed();
}
