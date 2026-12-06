use serde_json::Value;
use std::{
    collections::{BTreeMap, VecDeque},
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Command, Output, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// Rewrites a current-schema database to the pre-concept-alignment v12 layout
/// (historical v2 table/column names). This undoes schema 15 (turn→run), 14
/// (drops `tool_round_count`), and 13 (session→thread). Columns back first,
/// then tables. Runs with `legacy_alter_table=OFF` and foreign keys disabled so
/// the object renames cascade and succeed.
pub const REVERSE_TO_SCHEMA_12_SQL: &str = r"
    PRAGMA foreign_keys=OFF;
    PRAGMA legacy_alter_table=OFF;
    -- Undo schema 16 first.
    ALTER TABLE sessions DROP COLUMN permission_mode;
    ALTER TABLE sessions DROP COLUMN permission_mode_version;
    ALTER TABLE sessions DROP COLUMN create_command_id;
    ALTER TABLE sessions DROP COLUMN create_command_digest;
    ALTER TABLE turn_baselines DROP COLUMN captured;
    -- Undo schema 15 (turn→run).
    ALTER TABLE sessions RENAME COLUMN latest_turn_id TO latest_run_id;
    ALTER TABLE session_effect_canonical RENAME COLUMN turn_id TO run_id;
    ALTER TABLE conversation_outbox RENAME COLUMN turn_id TO run_id;
    ALTER TABLE session_active_turns RENAME COLUMN turn_id TO run_id;
    ALTER TABLE session_turns RENAME COLUMN parent_turn_id TO parent_run_id;
    ALTER TABLE session_turns RENAME COLUMN turn_id TO run_id;
    ALTER TABLE pending_permissions RENAME COLUMN turn_revision TO run_revision;
    ALTER TABLE pending_permissions RENAME COLUMN turn_id TO run_id;
    ALTER TABLE runtime_checkpoints RENAME COLUMN turn_id TO run_id;
    ALTER TABLE turn_read_model RENAME COLUMN turn_id TO run_id;
    ALTER TABLE turn_baselines RENAME COLUMN turn_id TO run_id;
    ALTER TABLE evidence RENAME COLUMN turn_id TO run_id;
    ALTER TABLE effects RENAME COLUMN turn_id TO run_id;
    ALTER TABLE events RENAME COLUMN turn_id TO run_id;
    ALTER TABLE turns RENAME COLUMN turn_id TO run_id;
    ALTER TABLE turn_read_model RENAME TO run_read_model;
    ALTER TABLE turn_baselines RENAME TO run_baselines;
    ALTER TABLE turns RENAME TO runs;
    ALTER TABLE session_active_turns RENAME TO session_active_runs;
    ALTER TABLE session_turns RENAME TO session_runs;
    -- Undo schema 14 and 13.
    ALTER TABLE session_runs DROP COLUMN tool_round_count;
    DROP INDEX IF EXISTS sessions_workspace_activity;
    DROP INDEX IF EXISTS sessions_parent;
    ALTER TABLE sessions RENAME COLUMN session_id TO thread_id;
    ALTER TABLE sessions RENAME COLUMN parent_session_id TO parent_thread_id;
    ALTER TABLE session_runs RENAME COLUMN session_id TO thread_id;
    ALTER TABLE session_active_runs RENAME COLUMN session_id TO thread_id;
    ALTER TABLE session_events RENAME COLUMN session_id TO thread_id;
    ALTER TABLE session_commit_sources RENAME COLUMN session_id TO thread_id;
    ALTER TABLE conversation_outbox RENAME COLUMN session_id TO thread_id;
    ALTER TABLE session_effect_canonical RENAME TO thread_effect_canonical_v2;
    ALTER TABLE session_commit_sources RENAME TO thread_commit_sources_v2;
    ALTER TABLE session_command_dedup RENAME TO thread_command_dedup_v2;
    ALTER TABLE session_events RENAME TO thread_events_v2;
    ALTER TABLE session_active_runs RENAME TO thread_active_runs_v2;
    ALTER TABLE session_runs RENAME TO thread_runs_v2;
    ALTER TABLE sessions RENAME TO threads_v2;
    DELETE FROM schema_migrations WHERE version IN (13,14,15,16);
";

pub struct Scenario {
    root: tempfile::TempDir,
    home: tempfile::TempDir,
}

impl Scenario {
    pub fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".git")).unwrap();
        std::fs::create_dir_all(home.path().join(".latte/latte-code")).unwrap();
        Self { root, home }
    }

    pub fn root(&self) -> &Path {
        self.root.path()
    }

    pub fn home(&self) -> std::path::PathBuf {
        self.home.path().to_owned()
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_latte-code"));
        command
            .args(args)
            .current_dir(self.root.path())
            .env("HOME", self.home())
            .env("LATTE_CODE_HOME", self.home().join(".latte/latte-code"))
            .env_remove("LATTE_OPENAI_ENDPOINT")
            .env_remove("LATTE_OPENAI_MODEL")
            .env_remove("LATTE_OPENAI_API_KEY")
            .env_remove("LATTE_VERIFY_ARGV")
            .env_remove("OPENAI_API_KEY")
            .env_remove("TEST_OPENAI_KEY")
            .stdin(Stdio::null());
        preserve_coverage_profiles(&mut command);
        command
    }

    pub fn output(&self, args: &[&str], configure: impl FnOnce(&mut Command)) -> Output {
        let mut command = self.command(args);
        configure(&mut command);
        bounded_output(command, Duration::from_secs(30))
    }

    pub fn write_config(&self, endpoint: &str, verification: &str) {
        self.write_config_with_database(endpoint, verification, ".latte/latte-code.db");
    }

    pub fn write_config_with_database(
        &self,
        endpoint: &str,
        verification: &str,
        database_path: &str,
    ) {
        self.write_config_with_provider_fields(endpoint, verification, database_path, "");
    }

    pub fn write_config_with_base_url(&self, base_url: &str, verification: &str) {
        // Provider configuration is user-level (trusted) configuration: it
        // lives in the HOME layer. The workspace layer is untrusted — a
        // workspace endpoint override combined with an outside credential
        // is rejected at load (see `enforce_workspace_endpoint_trust`).
        std::fs::create_dir_all(self.home().join(".latte")).unwrap();
        std::fs::write(
            self.home().join(".latte/latte-code.jsonc"),
            format!(
                r#"{{version:1,default_model:"main/mock",providers:{{main:{{type:"openai-chat",models:["mock"],base_url:{base_url:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}}}}}},database:{{path:".latte/latte-code.db"}},verification:{{argv:{verification}}}}}"#
            ),
        )
        .unwrap();
    }

    pub fn write_config_with_provider_fields(
        &self,
        endpoint: &str,
        verification: &str,
        database_path: &str,
        provider_fields: &str,
    ) {
        self.write_config_with_model(
            endpoint,
            verification,
            database_path,
            "mock",
            provider_fields,
        );
    }

    pub fn write_config_with_model(
        &self,
        endpoint: &str,
        verification: &str,
        database_path: &str,
        model: &str,
        provider_fields: &str,
    ) {
        // Provider configuration is user-level (trusted) configuration: it
        // lives in the HOME layer. See `write_config_with_base_url`.
        std::fs::create_dir_all(self.home().join(".latte")).unwrap();
        std::fs::write(
            self.home().join(".latte/latte-code.jsonc"),
            format!(
                r#"{{version:1,default_model:"main/{model}",providers:{{main:{{type:"openai-chat",models:[{model:?}],endpoint:{endpoint:?},api_key:{{source:"env",name:"TEST_OPENAI_KEY"}}{provider_fields}}}}},database:{{path:{database_path:?}}},verification:{{argv:{verification}}}}}"#
            ),
        )
        .unwrap();
    }

    pub fn init_git(&self) {
        let status = Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(self.root())
            .env("HOME", self.home())
            .status()
            .unwrap();
        assert!(status.success());
        let status = Command::new("git")
            .args(["config", "user.email", "e2e@example.invalid"])
            .current_dir(self.root())
            .env("HOME", self.home())
            .status()
            .unwrap();
        assert!(status.success());
        let status = Command::new("git")
            .args(["config", "user.name", "Latte E2E"])
            .current_dir(self.root())
            .env("HOME", self.home())
            .status()
            .unwrap();
        assert!(status.success());
    }

    pub fn configure_provider(
        &self,
        command: &mut Command,
        endpoint: &str,
        verification: &str,
        secret: &str,
    ) {
        self.write_config(endpoint, verification);
        command.env("TEST_OPENAI_KEY", secret);
    }

    pub fn database_path(&self) -> std::path::PathBuf {
        self.home().join(".latte/latte-code/state.db")
    }

    pub fn session_files(&self) -> Vec<std::path::PathBuf> {
        let root = self.home().join(".latte/latte-code/sessions");
        let Ok(workspaces) = std::fs::read_dir(root) else {
            return Vec::new();
        };
        let mut files = workspaces
            .filter_map(Result::ok)
            .filter_map(|workspace| std::fs::read_dir(workspace.path()).ok())
            .flat_map(|entries| entries.filter_map(Result::ok))
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|value| value == "jsonl"))
            .collect::<Vec<_>>();
        files.sort();
        files
    }
}

pub fn isolated_output(args: &[&str], configure: impl FnOnce(&Scenario, &mut Command)) -> Output {
    let scenario = Scenario::new();
    scenario.output(args, |command| configure(&scenario, command))
}

pub fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap()
}

pub fn list_engine_sessions(
    engine: &latte_engine::EngineHandle,
) -> Result<Vec<latte_core::SessionSnapshot>, latte_engine::StorageError> {
    let page = engine.search_sessions_paged("", None, 500)?;
    page.items
        .into_iter()
        .map(|summary| engine.session_snapshot_tail_v2(summary.session_id, 500))
        .collect()
}

pub fn preserve_coverage_profiles(command: &mut Command) {
    if let Ok(profile) = std::env::var("LLVM_PROFILE_FILE") {
        command.env(
            "LLVM_PROFILE_FILE",
            profile.replace(".profraw", "-child-%p.profraw"),
        );
    }
}

fn bounded_output(mut command: Command, timeout: Duration) -> Output {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    #[cfg(unix)]
    let process_group = i32::try_from(child.id()).unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let stdout_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        std::io::BufReader::new(stdout)
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    });
    let stderr_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        std::io::BufReader::new(stderr)
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            #[cfg(unix)]
            {
                let group = nix::unistd::Pid::from_raw(process_group);
                let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            let stdout = stdout_reader.join().unwrap();
            let stderr = stderr_reader.join().unwrap();
            panic!(
                "final binary exceeded {timeout:?}; stdout={} stderr={}",
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr)
            );
        }
        thread::sleep(Duration::from_millis(10));
    };
    Output {
        status,
        stdout: stdout_reader.join().unwrap(),
        stderr: stderr_reader.join().unwrap(),
    }
}

pub fn assert_secret_absent(secret: &str, surfaces: &[(&str, &[u8])]) {
    for (name, bytes) in surfaces {
        assert!(
            !bytes
                .windows(secret.len())
                .any(|window| window == secret.as_bytes()),
            "secret sentinel was present in {name}"
        );
    }
}

#[derive(Clone, Debug)]
pub struct ProviderRequest {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

#[derive(Clone, Debug, Default)]
pub struct ReplyGate {
    shared: Arc<(Mutex<bool>, Condvar)>,
}

impl ReplyGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn release(&self) {
        let (lock, condvar) = &*self.shared;
        *lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        condvar.notify_all();
    }

    fn wait_open(&self, stop: &AtomicBool, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let (lock, condvar) = &*self.shared;
        let mut open = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*open {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err("timed out waiting for ReplyGate release".into());
            };
            let slice = remaining.min(Duration::from_millis(50));
            open = condvar
                .wait_timeout(open, slice)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct ProviderReply {
    status: u16,
    content_type: String,
    body: Vec<u8>,
    headers: BTreeMap<String, String>,
    delay_before_reply: Duration,
    gate: Option<ReplyGate>,
    chunk_size: Option<usize>,
    inter_chunk_delay: Duration,
}

impl ProviderReply {
    pub fn error(status: u16, message: &str) -> Self {
        Self::json(status, &serde_json::json!({"error":{"message":message}}))
    }

    pub fn completion(content: &str) -> Self {
        Self::json(
            200,
            &serde_json::json!({
                "choices": [{"message": {"content": content, "tool_calls": []}}]
            }),
        )
    }

    pub fn tool_call(id: &str, name: &str, arguments: &Value) -> Self {
        Self::tool_calls([(id, name, arguments)])
    }

    pub fn tool_calls<'a>(calls: impl IntoIterator<Item = (&'a str, &'a str, &'a Value)>) -> Self {
        let calls = calls
            .into_iter()
            .map(|(id, name, arguments)| {
                serde_json::json!({
                    "id": id,
                    "function": {
                        "name": name,
                        "arguments": serde_json::to_string(arguments).unwrap()
                    }
                })
            })
            .collect::<Vec<_>>();
        Self::json(
            200,
            &serde_json::json!({
                "choices": [{
                    "message": {
                        "content": "",
                        "tool_calls": calls
                    }
                }]
            }),
        )
    }

    pub fn input_request(id: &str, prompt: &str, secret: bool) -> Self {
        Self::json(
            200,
            &serde_json::json!({
                "choices": [{
                    "message": {
                        "content": null,
                        "tool_calls": [],
                        "input_request": {"id": id, "prompt": prompt, "secret": secret}
                    },
                    "finish_reason": "stop"
                }]
            }),
        )
    }

    pub fn json(status: u16, body: &Value) -> Self {
        Self::raw(
            status,
            "application/json",
            serde_json::to_vec(&body).unwrap(),
        )
    }

    pub fn raw(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            content_type: content_type.into(),
            body: body.into(),
            headers: BTreeMap::new(),
            delay_before_reply: Duration::ZERO,
            gate: None,
            chunk_size: None,
            inter_chunk_delay: Duration::ZERO,
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    pub fn delayed(mut self, delay: Duration) -> Self {
        self.delay_before_reply = delay;
        self
    }

    pub fn gated(mut self, gate: &ReplyGate) -> Self {
        self.gate = Some(gate.clone());
        self
    }

    pub fn chunked(mut self, chunk_size: usize, inter_chunk_delay: Duration) -> Self {
        assert!(chunk_size > 0);
        self.chunk_size = Some(chunk_size);
        self.inter_chunk_delay = inter_chunk_delay;
        self
    }
}

#[derive(Default)]
struct ProviderState {
    replies: VecDeque<ProviderReply>,
    requests: Vec<ProviderRequest>,
    errors: Vec<String>,
}

struct SharedProviderState {
    state: Mutex<ProviderState>,
    changed: Condvar,
}

pub struct ScriptedProvider {
    endpoint: String,
    shared: Arc<SharedProviderState>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl ScriptedProvider {
    pub fn start(replies: impl IntoIterator<Item = ProviderReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let shared = Arc::new(SharedProviderState {
            state: Mutex::new(ProviderState {
                replies: replies.into_iter().collect(),
                ..ProviderState::default()
            }),
            changed: Condvar::new(),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let worker_shared = Arc::clone(&shared);
        let worker_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            let mut reply_workers = Vec::new();
            while let Ok((mut stream, _)) = listener.accept() {
                if worker_stop.load(Ordering::Acquire) {
                    break;
                }
                let request = read_provider_request(&mut stream);
                let reply = {
                    let mut state = worker_shared
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match request {
                        Ok(request) => state.requests.push(request),
                        Err(error) => state.errors.push(error),
                    }
                    let reply = state.replies.pop_front();
                    if reply.is_none() {
                        state
                            .errors
                            .push("unexpected extra provider request".into());
                    }
                    worker_shared.changed.notify_all();
                    reply.unwrap_or_else(|| ProviderReply {
                        status: 500,
                        content_type: "application/json".into(),
                        body: br#"{"error":"unexpected request"}"#.to_vec(),
                        headers: BTreeMap::new(),
                        delay_before_reply: Duration::ZERO,
                        gate: None,
                        chunk_size: None,
                        inter_chunk_delay: Duration::ZERO,
                    })
                };
                let reply_shared = Arc::clone(&worker_shared);
                let reply_stop = Arc::clone(&worker_stop);
                reply_workers.push(thread::spawn(move || {
                    if let Err(error) = write_provider_reply(&mut stream, &reply, &reply_stop) {
                        let mut state = reply_shared
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        state.errors.push(error);
                        reply_shared.changed.notify_all();
                    }
                }));
            }
            for handle in reply_workers {
                let _ = handle.join();
            }
        });
        Self {
            endpoint: format!("http://{address}/chat/completions"),
            shared,
            stop,
            worker: Some(worker),
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn wait_for_calls(&self, count: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while state.requests.len() < count && state.errors.is_empty() {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let waited = self.shared.changed.wait_timeout(state, remaining).unwrap();
            state = waited.0;
            if waited.1.timed_out() {
                break;
            }
        }
        state.requests.len() >= count
    }

    pub fn requests(&self) -> Vec<ProviderRequest> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .requests
            .clone()
    }

    pub fn assert_consumed(&self) {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            state.errors.is_empty(),
            "provider errors: {:?}",
            state.errors
        );
        assert!(
            state.replies.is_empty(),
            "{} scripted provider replies were not consumed",
            state.replies.len()
        );
    }
}

impl Drop for ScriptedProvider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(
            self.endpoint
                .trim_start_matches("http://")
                .trim_end_matches("/chat/completions"),
        );
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn read_provider_request(stream: &mut TcpStream) -> Result<ProviderRequest, String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8192];
    let (header_end, content_length) = loop {
        let count = stream
            .read(&mut buffer)
            .map_err(|error| error.to_string())?;
        if count == 0 {
            return Err("provider request ended before its complete body".into());
        }
        bytes.extend_from_slice(&buffer[..count]);
        let Some(split) = bytes.windows(4).position(|value| value == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&bytes[..split]);
        let length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .ok_or_else(|| "provider request omitted Content-Length".to_owned())?;
        if bytes.len() >= split + 4 + length {
            break (split, length);
        }
    };
    let header_text =
        std::str::from_utf8(&bytes[..header_end]).map_err(|error| error.to_string())?;
    let mut lines = header_text.lines();
    let request_line = lines
        .next()
        .ok_or_else(|| "provider request omitted request line".to_owned())?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts.next().unwrap_or_default().to_owned();
    let path = request_parts.next().unwrap_or_default().to_owned();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let body_start = header_end + 4;
    let body = serde_json::from_slice(&bytes[body_start..body_start + content_length])
        .map_err(|error| error.to_string())?;
    Ok(ProviderRequest {
        method,
        path,
        headers,
        body,
    })
}

fn map_reply_io_result(result: std::io::Result<()>) -> Result<(), String> {
    match result {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

fn write_provider_reply(
    stream: &mut TcpStream,
    reply: &ProviderReply,
    stop: &AtomicBool,
) -> Result<(), String> {
    if let Some(gate) = &reply.gate {
        gate.wait_open(stop, Duration::from_secs(25))?;
    }
    if !reply.delay_before_reply.is_zero() {
        let deadline = Instant::now() + reply.delay_before_reply;
        while !stop.load(Ordering::Acquire) {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            thread::sleep(rem.min(Duration::from_millis(25)));
        }
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
    }
    let reason = match reply.status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        408 => "Request Timeout",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Response",
    };
    map_reply_io_result(write!(
        stream,
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reply.content_type,
        reply.body.len()
    ))?;
    for (name, value) in &reply.headers {
        map_reply_io_result(write!(stream, "{name}: {value}\r\n"))?;
    }
    map_reply_io_result(stream.write_all(b"\r\n"))?;
    if let Some(chunk_size) = reply.chunk_size {
        for (index, chunk) in reply.body.chunks(chunk_size).enumerate() {
            map_reply_io_result(stream.write_all(chunk).and_then(|()| stream.flush()))?;
            if (index + 1) * chunk_size < reply.body.len() && !reply.inter_chunk_delay.is_zero() {
                thread::sleep(reply.inter_chunk_delay);
            }
        }
        Ok(())
    } else {
        map_reply_io_result(stream.write_all(&reply.body))
    }
}

#[cfg(unix)]
struct TerminalCapture {
    bytes: Vec<u8>,
    parser: vt100::Parser,
}

#[cfg(unix)]
struct Capture {
    state: Mutex<TerminalCapture>,
    changed: Condvar,
}

/// Immutable 2D VT100 screen snapshot reconstructed from the PTY output stream.
#[cfg(unix)]
#[derive(Clone, Debug)]
pub struct PtyScreen {
    screen: vt100::Screen,
}

#[cfg(unix)]
impl PtyScreen {
    pub fn from_bytes(bytes: &[u8], rows: u16, cols: u16) -> Self {
        let nz_rows = std::num::NonZeroU16::new(rows).expect("screen rows must be non-zero");
        let nz_cols = std::num::NonZeroU16::new(cols).expect("screen cols must be non-zero");
        let mut parser = vt100::Parser::new(nz_rows, nz_cols, 256);
        parser.process(bytes);
        Self {
            screen: parser.screen().clone(),
        }
    }

    pub fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.screen.size();
        (rows.get(), cols.get())
    }

    pub fn is_alternate_screen(&self) -> bool {
        self.screen.alternate_screen()
    }

    pub fn bracketed_paste_enabled(&self) -> bool {
        self.screen.bracketed_paste()
    }

    pub fn cursor_visible(&self) -> bool {
        !self.screen.hide_cursor()
    }

    pub fn cursor_position(&self) -> (u16, u16) {
        self.screen.cursor_position()
    }

    pub fn cell(&self, row: u16, col: u16) -> Option<&vt100::Cell> {
        self.screen.cell(row, col)
    }

    pub fn row(&self, row: u16) -> String {
        let (_, cols) = self.size();
        self.screen
            .rows(0, cols)
            .nth(usize::from(row))
            .unwrap_or_default()
            .trim_end_matches(' ')
            .to_owned()
    }

    pub fn rows(&self) -> Vec<String> {
        let (_, cols) = self.size();
        self.screen
            .rows(0, cols)
            .map(|line| line.trim_end_matches(' ').to_owned())
            .collect()
    }

    pub fn text(&self) -> String {
        self.rows().join("\n")
    }

    pub fn region_text(&self, start_row: u16, start_col: u16, height: u16, width: u16) -> String {
        let (rows, cols) = self.size();
        if start_row >= rows || start_col >= cols || height == 0 || width == 0 {
            return String::new();
        }
        let clamped_width = width.min(cols - start_col);
        let row_count = usize::from(height.min(rows - start_row));
        self.screen
            .rows(start_col, clamped_width)
            .skip(usize::from(start_row))
            .take(row_count)
            .map(|line| line.trim_end_matches(' ').to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn contains(&self, needle: &str) -> bool {
        self.text().contains(needle)
    }

    pub fn count_occurrences(&self, needle: &str) -> usize {
        self.text().matches(needle).count()
    }

    pub fn find_rows(&self, needle: &str) -> Vec<(u16, String)> {
        self.rows()
            .into_iter()
            .enumerate()
            .filter_map(|(idx, line)| {
                line.contains(needle)
                    .then(|| (u16::try_from(idx).unwrap_or(u16::MAX), line))
            })
            .collect()
    }

    pub fn row_has_cell(&self, row: u16, mut predicate: impl FnMut(&vt100::Cell) -> bool) -> bool {
        let (rows, cols) = self.size();
        if row >= rows {
            return false;
        }
        (0..cols).any(|col| self.screen.cell(row, col).is_some_and(&mut predicate))
    }

    pub fn frame_dump(&self) -> String {
        use std::fmt::Write as _;

        let (rows, cols) = self.size();
        let (cursor_row, cursor_col) = self.cursor_position();
        let mut dump = String::new();
        let _ = writeln!(
            dump,
            "pty_screen {rows}x{cols} alt={} cursor_visible={} cursor=({cursor_row},{cursor_col})",
            self.is_alternate_screen(),
            self.cursor_visible()
        );
        for (idx, line) in self.rows().into_iter().enumerate() {
            let _ = writeln!(dump, "{idx:02} | {line}");
        }
        dump
    }
}

#[cfg(unix)]
pub struct PtySession {
    input: Option<std::fs::File>,
    output: Arc<Capture>,
    child: Option<std::process::Child>,
    reader: Option<thread::JoinHandle<()>>,
    process_group: i32,
}

#[cfg(unix)]
impl PtySession {
    pub fn spawn(command: Command) -> Self {
        Self::spawn_with_size(command, 40, 120)
    }

    pub fn spawn_with_size(mut command: Command, rows: u16, columns: u16) -> Self {
        use std::os::unix::process::CommandExt;
        static DETACH_HOST_TTY: std::sync::Once = std::sync::Once::new();

        // Detach the test runner from any interactive caller's controlling `/dev/tty` so
        // Crossterm queries the test PTY slave (`STDOUT_FILENO`) rather than the host shell.
        DETACH_HOST_TTY.call_once(|| {
            let _ = nix::unistd::setsid();
        });

        let nz_rows = std::num::NonZeroU16::new(rows).expect("PTY rows must be non-zero");
        let nz_cols = std::num::NonZeroU16::new(columns).expect("PTY columns must be non-zero");
        let pty = nix::pty::openpty(
            Some(&nix::pty::Winsize {
                ws_row: rows,
                ws_col: columns,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
            None::<&nix::sys::termios::Termios>,
        )
        .unwrap();
        let master = std::fs::File::from(pty.master);
        let input = master.try_clone().unwrap();
        let slave_stdout = pty.slave.try_clone().unwrap();
        let slave_stderr = pty.slave.try_clone().unwrap();
        command
            .stdin(Stdio::from(pty.slave))
            .stdout(Stdio::from(slave_stdout))
            .stderr(Stdio::from(slave_stderr));
        command.process_group(0);
        let child = command.spawn().unwrap();
        let process_group = i32::try_from(child.id()).unwrap();
        let output = Arc::new(Capture {
            state: Mutex::new(TerminalCapture {
                bytes: Vec::new(),
                parser: vt100::Parser::new(nz_rows, nz_cols, 256),
            }),
            changed: Condvar::new(),
        });
        let reader_output = Arc::clone(&output);
        let reader = thread::spawn(move || {
            let mut stream = master;
            let mut buffer = [0_u8; 4096];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        let mut state = reader_output
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        state.bytes.extend_from_slice(&buffer[..count]);
                        state.parser.process(&buffer[..count]);
                        drop(state);
                        reader_output.changed.notify_all();
                    }
                }
            }
            reader_output.changed.notify_all();
        });
        Self {
            input: Some(input),
            output,
            child: Some(child),
            reader: Some(reader),
            process_group,
        }
    }

    pub fn write(&mut self, bytes: &[u8]) {
        self.input.as_mut().unwrap().write_all(bytes).unwrap();
    }

    pub fn paste_bracketed(&mut self, text: &str) {
        let mut frame = Vec::with_capacity(text.len() + 12);
        frame.extend_from_slice(b"\x1b[200~");
        frame.extend_from_slice(text.as_bytes());
        frame.extend_from_slice(b"\x1b[201~");
        self.write(&frame);
    }

    pub fn resize(&mut self, rows: u16, columns: u16) {
        let nz_rows = std::num::NonZeroU16::new(rows).expect("PTY rows must be non-zero");
        let nz_cols = std::num::NonZeroU16::new(columns).expect("PTY columns must be non-zero");
        {
            let mut state = self
                .output
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.parser.set_size(nz_rows, nz_cols);
        }
        self.output.changed.notify_all();
        let status = Command::new("stty")
            .args(["rows", &rows.to_string(), "cols", &columns.to_string()])
            .stdin(Stdio::from(
                self.input.as_ref().unwrap().try_clone().unwrap(),
            ))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "failed to resize test PTY");
        nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(self.process_group),
            nix::sys::signal::Signal::SIGWINCH,
        )
        .unwrap();
    }

    pub fn screen(&self) -> PtyScreen {
        let state = self
            .output
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        PtyScreen {
            screen: state.parser.screen().clone(),
        }
    }

    pub fn wait_for_screen(
        &self,
        timeout: Duration,
        mut predicate: impl FnMut(&PtyScreen) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .output
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            let snapshot = PtyScreen {
                screen: state.parser.screen().clone(),
            };
            if predicate(&snapshot) {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let waited = self.output.changed.wait_timeout(state, remaining).unwrap();
            state = waited.0;
            if waited.1.timed_out() {
                let final_snapshot = PtyScreen {
                    screen: state.parser.screen().clone(),
                };
                return predicate(&final_snapshot);
            }
        }
    }

    pub fn wait_for_screen_text(&self, needle: &str, timeout: Duration) -> bool {
        self.wait_for_screen(timeout, |screen| screen.contains(needle))
    }

    pub fn wait_for_output(&self, needle: &[u8], timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .output
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if state
                .bytes
                .windows(needle.len())
                .any(|window| window == needle)
            {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let waited = self.output.changed.wait_timeout(state, remaining).unwrap();
            state = waited.0;
            if waited.1.timed_out() {
                return state
                    .bytes
                    .windows(needle.len())
                    .any(|window| window == needle);
            }
        }
    }

    pub fn wait_for_visible_text(&self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .output
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if terminal_visible_text(&state.bytes).contains(needle) {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let waited = self.output.changed.wait_timeout(state, remaining).unwrap();
            state = waited.0;
            if waited.1.timed_out() {
                return terminal_visible_text(&state.bytes).contains(needle);
            }
        }
    }

    pub fn output(&self) -> Vec<u8> {
        self.output
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .bytes
            .clone()
    }

    pub fn wait_for_growth(&self, previous_len: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .output
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while state.bytes.len() <= previous_len {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let waited = self.output.changed.wait_timeout(state, remaining).unwrap();
            state = waited.0;
            if waited.1.timed_out() {
                return state.bytes.len() > previous_len;
            }
        }
        true
    }

    pub fn is_running(&mut self) -> bool {
        self.child.as_mut().unwrap().try_wait().unwrap().is_none()
    }

    pub fn send_sigint(&self) {
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(self.process_group),
            nix::sys::signal::Signal::SIGINT,
        )
        .unwrap();
    }

    pub fn finish(mut self, timeout: Duration) -> (std::process::ExitStatus, Vec<u8>) {
        self.input.take();
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let group = nix::unistd::Pid::from_raw(self.process_group);
                let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL);
                let child = self.child.as_mut().unwrap();
                let _ = child.kill();
                let _ = child.wait();
                self.child.take();
                if let Some(reader) = self.reader.take() {
                    let _ = reader.join();
                }
                panic!(
                    "PTY child exceeded {timeout:?}: {}",
                    String::from_utf8_lossy(&self.output())
                );
            }
            thread::sleep(Duration::from_millis(10));
        };
        self.child.take();
        if let Some(reader) = self.reader.take() {
            reader.join().unwrap();
        }
        (status, self.output())
    }
}

#[cfg(unix)]
fn terminal_visible_text(output: &[u8]) -> String {
    let mut visible = Vec::with_capacity(output.len());
    let mut index = 0;
    while index < output.len() {
        if output[index] != 0x1b {
            visible.push(output[index]);
            index += 1;
            continue;
        }
        index += 1;
        if output.get(index) == Some(&b'[') {
            index += 1;
            while index < output.len() {
                let byte = output[index];
                index += 1;
                if (0x40..=0x7e).contains(&byte) {
                    break;
                }
            }
        } else if output.get(index) == Some(&b']') {
            index += 1;
            while index < output.len() {
                if output[index] == 0x07 {
                    index += 1;
                    break;
                }
                if output[index] == 0x1b && output.get(index + 1) == Some(&b'\\') {
                    index += 2;
                    break;
                }
                index += 1;
            }
        } else {
            index = index.saturating_add(1);
        }
    }
    String::from_utf8_lossy(&visible).into_owned()
}

#[cfg(unix)]
impl Drop for PtySession {
    fn drop(&mut self) {
        self.input.take();
        if let Some(mut child) = self.child.take()
            && child.try_wait().ok().flatten().is_none()
        {
            let group = nix::unistd::Pid::from_raw(self.process_group);
            let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL);
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

pub fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    predicate()
}

#[cfg(unix)]
pub fn assert_process_group_gone(pgid: i32, timeout: Duration) {
    let gone = wait_until(timeout, || {
        matches!(
            nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), None),
            Err(nix::errno::Errno::ESRCH)
        )
    });
    if !gone {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pgid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    assert!(gone, "process group {pgid} survived its terminal boundary");
}
