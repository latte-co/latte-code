use crate::{
    EffectAuthority, EngineHandle, Lease, SessionEffectExecutionError, SessionEffectObservedValue,
};
#[cfg(test)]
use latte_core::TurnId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::process::Stdio;
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use thiserror::Error;
use tokio::sync::Notify;
#[cfg(unix)]
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::{Duration, sleep, timeout},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessDecision {
    Allow,
    Ask,
    Deny,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(unix)]
pub(crate) enum GroupProbe {
    Absent,
    Present,
    Uncertain,
}
#[cfg(not(unix))]
pub(crate) type GroupProbe = ();

#[derive(Clone, Debug)]
pub struct ProcessInvocation<'a> {
    pub argv: &'a [String],
    pub shell: Option<&'a str>,
    pub cwd: &'a str,
    pub env: &'a BTreeMap<String, String>,
    pub timeout_ms: u64,
    pub grace_ms: u64,
    pub stdout_cap: usize,
    pub stderr_cap: usize,
    pub turn_revision: u64,
    pub effect_id: &'a str,
    pub attempt: u64,
    pub approval_digest: Option<&'a str>,
    pub lease_owner: &'a str,
    pub lease_token: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ProcessOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub termination: ProcessTermination,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProcessTermination {
    Exited,
    TimedOut,
    Cancelled,
}
impl ProcessOutput {
    #[must_use]
    pub fn command_succeeded(&self) -> bool {
        self.termination == ProcessTermination::Exited && self.exit_code == Some(0)
    }
}

#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("invalid process request: {0}")]
    Invalid(String),
    #[error("process operation denied")]
    Denied,
    #[error("process permission required")]
    PermissionRequired { digest: String },
    #[error("approval is stale, mismatched, consumed, or lease-invalid")]
    InvalidApproval,
    #[error("process supervision unsupported on this platform")]
    Unsupported,
    #[error("process failed to spawn: {0}")]
    SpawnFailed(String),
    #[error("process supervision failed: {0}")]
    Supervision(String),
}

#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    inner: Arc<CancellationInner>,
}
#[derive(Debug, Default)]
struct CancellationInner {
    cancelled: AtomicBool,
    notify: Notify,
}
impl CancellationToken {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
        self.inner.notify.notify_waiters();
    }
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }
    pub async fn cancelled(&self) {
        if self.inner.cancelled.load(Ordering::Acquire) {
            return;
        }
        self.inner.notify.notified().await;
    }
}

fn is_catastrophic_shell_text(shell: &str) -> bool {
    let lower = shell.to_ascii_lowercase();
    if lower.contains("--no-preserve-root") || lower.contains(":(){") {
        return true;
    }
    for segment in split_shell_command_segments(shell) {
        let tokens = tokenize_shell_words(&segment);
        let unwrapped = unwrap_command_wrappers(&tokens);
        if !unwrapped.is_empty() && is_catastrophic_argv(&unwrapped) {
            return true;
        }
    }
    false
}

fn split_shell_command_segments(shell: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = shell.chars().collect();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && !in_single && i + 1 < chars.len() {
            current.push(ch);
            current.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            current.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            current.push(ch);
            i += 1;
            continue;
        }
        // Extract `$(...)` and `` `...` `` command substitutions even inside double quotes!
        if !in_single && ch == '$' && i + 1 < chars.len() && chars[i + 1] == '(' {
            let mut depth = 1usize;
            let mut j = i + 2;
            let mut inner = String::new();
            while j < chars.len() && depth > 0 {
                if chars[j] == '(' {
                    depth += 1;
                } else if chars[j] == ')' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                inner.push(chars[j]);
                j += 1;
            }
            segments.extend(split_shell_command_segments(&inner));
            i = (j + 1).min(chars.len());
            continue;
        }
        if !in_single && ch == '`' {
            let mut j = i + 1;
            let mut inner = String::new();
            while j < chars.len() && chars[j] != '`' {
                if chars[j] == '\\' && j + 1 < chars.len() {
                    inner.push(chars[j + 1]);
                    j += 2;
                } else {
                    inner.push(chars[j]);
                    j += 1;
                }
            }
            segments.extend(split_shell_command_segments(&inner));
            i = (j + 1).min(chars.len());
            continue;
        }
        if !in_single && !in_double && matches!(ch, ';' | '|' | '&' | '\n' | '\r' | '(' | ')') {
            if current.trim().is_empty() {
                current.clear();
            } else {
                segments.push(std::mem::take(&mut current));
            }
            i += 1;
            continue;
        }
        current.push(ch);
        i += 1;
    }
    if !current.trim().is_empty() {
        segments.push(current);
    }
    segments
}

fn tokenize_shell_words(segment: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut active = false;
    let mut in_single = false;
    let mut in_double = false;
    let chars: Vec<char> = segment.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && !in_single && i + 1 < chars.len() {
            word.push(chars[i + 1]);
            active = true;
            i += 2;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            active = true;
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            active = true;
            i += 1;
            continue;
        }
        if !in_single && !in_double && ch.is_ascii_whitespace() {
            if active {
                words.push(std::mem::take(&mut word));
                active = false;
            }
            i += 1;
            continue;
        }
        word.push(ch);
        active = true;
        i += 1;
    }
    if active {
        words.push(word);
    }
    words
}

fn unwrap_command_wrappers(tokens: &[String]) -> Vec<String> {
    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        // Skip leading `VAR=value` assignments.
        if !tok.starts_with('-')
            && let Some((lhs, _)) = tok.split_once('=')
            && !lhs.is_empty()
            && lhs.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            idx += 1;
            continue;
        }
        let base = std::path::Path::new(tok)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(tok.as_str())
            .to_ascii_lowercase();
        match base.as_str() {
            "sudo" => {
                idx += 1;
                while idx < tokens.len() {
                    let flag = tokens[idx].as_str();
                    if flag == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(
                        flag,
                        "-u" | "-g"
                            | "-C"
                            | "-D"
                            | "-h"
                            | "-p"
                            | "-R"
                            | "-T"
                            | "-U"
                            | "--user"
                            | "--group"
                            | "--chdir"
                            | "--host"
                            | "--prompt"
                    ) {
                        idx = (idx + 2).min(tokens.len());
                    } else if flag.starts_with('-') {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "env" => {
                idx += 1;
                while idx < tokens.len() {
                    let flag = tokens[idx].as_str();
                    if flag == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(flag, "-u" | "-C" | "--unset" | "--chdir") {
                        idx = (idx + 2).min(tokens.len());
                    } else if flag.starts_with('-') || flag.contains('=') {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "nice" => {
                idx += 1;
                if idx < tokens.len() && matches!(tokens[idx].as_str(), "-n" | "--adjustment") {
                    idx = (idx + 2).min(tokens.len());
                } else if idx < tokens.len() && tokens[idx].starts_with('-') {
                    idx += 1;
                }
            }
            "command" | "nohup" | "exec" | "time" => {
                idx += 1;
                while idx < tokens.len() && tokens[idx].starts_with('-') {
                    let is_end = tokens[idx] == "--";
                    idx += 1;
                    if is_end {
                        break;
                    }
                }
            }
            _ => break,
        }
    }
    tokens[idx..].to_vec()
}

fn is_catastrophic_argv(argv: &[String]) -> bool {
    let unwrapped = unwrap_command_wrappers(argv);
    let argv = if unwrapped.is_empty() {
        return argv.is_empty();
    } else {
        unwrapped.as_slice()
    };
    let Some(first) = argv.first() else {
        return true;
    };
    let prog = std::path::Path::new(first)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(first.as_str())
        .to_ascii_lowercase();
    if prog == "mkfs" || prog.starts_with("mkfs.") {
        return true;
    }
    if prog == "dd"
        && argv[1..].iter().any(|arg| {
            arg.to_ascii_lowercase().starts_with("of=/dev/")
                && !arg.to_ascii_lowercase().starts_with("of=/dev/null")
        })
    {
        return true;
    }
    if matches!(prog.as_str(), "sh" | "bash" | "zsh") {
        let mut iter = argv.iter().skip(1);
        while let Some(arg) = iter.next() {
            if arg == "-c" || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c'))
            {
                if let Some(script) = iter.next()
                    && is_catastrophic_shell_text(script)
                {
                    return true;
                }
                break;
            }
        }
    }
    if prog == "rm" {
        let mut recursive = false;
        let mut no_preserve_root = false;
        let mut targets_root = false;
        let mut after_double_dash = false;
        for arg in argv.iter().skip(1) {
            if !after_double_dash && arg == "--" {
                after_double_dash = true;
                continue;
            }
            if !after_double_dash && let Some(long) = arg.strip_prefix("--") {
                match long {
                    "recursive" => recursive = true,
                    "no-preserve-root" => no_preserve_root = true,
                    _ => {}
                }
                continue;
            }
            if !after_double_dash && arg.starts_with('-') && arg.len() > 1 {
                for ch in arg[1..].chars() {
                    if matches!(ch, 'r' | 'R') {
                        recursive = true;
                    }
                }
                continue;
            }
            let trimmed = arg.trim_end_matches('/');
            if matches!(
                arg.as_str(),
                "/" | "/*"
                    | "/."
                    | "/.."
                    | "~"
                    | "~/*"
                    | "$HOME"
                    | "$HOME/*"
                    | "${HOME}"
                    | "${HOME}/*"
            ) || trimmed.is_empty()
                || trimmed == "/*"
            {
                targets_root = true;
            }
        }
        if no_preserve_root || (recursive && targets_root) {
            return true;
        }
    }
    false
}

fn is_safe_relative_arg(arg: &str) -> bool {
    !arg.is_empty()
        && !std::path::Path::new(arg).is_absolute()
        && !std::path::Path::new(arg)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
}

fn is_safe_readonly_git(argv: &[String]) -> bool {
    let Some(first) = argv.first() else {
        return false;
    };
    if !matches!(first.as_str(), "git" | "/usr/bin/git")
        || argv.len() < 2
        || resolve_trusted_git_binary().is_none()
    {
        return false;
    }
    // Reject any leading `git -c ...` or `--git-dir` / `--work-tree` overrides,
    // and never auto-allow `git status` (which refreshes `.git/index` and can
    // execute repository-configured clean/process filters).
    match argv[1].as_str() {
        "branch" => argv[2..] == ["--show-current"],
        "rev-parse" => {
            argv.len() == 3 && matches!(argv[2].as_str(), "HEAD" | "--abbrev-ref" | "--short")
        }
        _ => false,
    }
}

#[must_use]
pub fn classify(invocation: &ProcessInvocation<'_>) -> ProcessDecision {
    if let Some(shell) = invocation.shell {
        if is_catastrophic_shell_text(shell) {
            ProcessDecision::Deny
        } else {
            ProcessDecision::Ask
        }
    } else {
        if is_catastrophic_argv(invocation.argv) {
            return ProcessDecision::Deny;
        }
        let command = &invocation.argv[0];
        let safe_grep = command == "/usr/bin/grep"
            && invocation.argv.len() == 4
            && invocation.argv[1] == "-q"
            && !invocation.argv[2].is_empty()
            && is_safe_relative_arg(&invocation.argv[3]);
        let safe_single =
            matches!(command.as_str(), "/bin/pwd" | "pwd") && invocation.argv.len() == 1;
        let safe_which = matches!(command.as_str(), "/usr/bin/which" | "which")
            && invocation.argv.len() == 2
            && !invocation.argv[1].starts_with('-');
        let safe_ls = matches!(command.as_str(), "/bin/ls" | "ls")
            && invocation.argv.len() <= 4
            && invocation.argv[1..].iter().all(|arg| {
                matches!(arg.as_str(), "-l" | "-a" | "-la" | "-al" | "-1" | "-F")
                    || (!arg.starts_with('-') && is_safe_relative_arg(arg))
            });
        if invocation.env.is_empty()
            && (safe_single
                || safe_which
                || safe_grep
                || safe_ls
                || is_safe_readonly_git(invocation.argv))
        {
            ProcessDecision::Allow
        } else {
            ProcessDecision::Ask
        }
    }
}

pub(crate) fn is_readonly_process_input(input: &Value) -> bool {
    let Ok(spec) = SessionProcessSpec::from_input(input) else {
        return false;
    };
    let invocation = ProcessInvocation {
        argv: &spec.argv,
        shell: spec.shell.as_deref(),
        cwd: &spec.cwd,
        env: &spec.env,
        timeout_ms: spec.timeout_ms,
        grace_ms: spec.grace_ms,
        stdout_cap: spec.stdout_cap,
        stderr_cap: spec.stderr_cap,
        turn_revision: 0,
        effect_id: "classify-probe",
        attempt: 1,
        approval_digest: None,
        lease_owner: "probe",
        lease_token: 0,
    };
    classify(&invocation) == ProcessDecision::Allow
}

#[derive(Serialize)]
struct Binding<'a> {
    argv: &'a [String],
    shell: Option<&'a str>,
    cwd: &'a str,
    env: &'a BTreeMap<String, String>,
    timeout_ms: u64,
    grace_ms: u64,
    stdout_cap: usize,
    stderr_cap: usize,
    turn_revision: u64,
    effect_id: &'a str,
    attempt: u64,
    lease_owner: &'a str,
    lease_token: u64,
    version: u32,
}
pub(crate) fn digest(i: &ProcessInvocation<'_>) -> String {
    let b = Binding {
        argv: i.argv,
        shell: i.shell,
        cwd: i.cwd,
        env: i.env,
        timeout_ms: i.timeout_ms,
        grace_ms: i.grace_ms,
        stdout_cap: i.stdout_cap,
        stderr_cap: i.stderr_cap,
        turn_revision: i.turn_revision,
        effect_id: i.effect_id,
        attempt: i.attempt,
        lease_owner: i.lease_owner,
        lease_token: i.lease_token,
        version: 1,
    };
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&b).expect("binding serializes"))
    )
}

/// Owned process fields reconstructed from a redacted durable v2 descriptor.
/// They are converted to the borrowed legacy supervisor invocation only after
/// the Started transaction has committed.
#[derive(Clone, Debug)]
pub(crate) struct SessionProcessSpec {
    pub argv: Vec<String>,
    pub shell: Option<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    pub timeout_ms: u64,
    pub grace_ms: u64,
    pub stdout_cap: usize,
    pub stderr_cap: usize,
}

impl SessionProcessSpec {
    pub(crate) fn from_input(input: &Value) -> Result<Self, ProcessError> {
        let object = input
            .as_object()
            .ok_or_else(|| ProcessError::Invalid("process input must be an object".into()))?;
        let argv = object
            .get("argv")
            .map(|value| {
                value
                    .as_array()
                    .ok_or_else(|| ProcessError::Invalid("argv must be an array".into()))?
                    .iter()
                    .map(|value| {
                        value.as_str().map(str::to_owned).ok_or_else(|| {
                            ProcessError::Invalid("argv entries must be strings".into())
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        let shell = object
            .get("shell")
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| ProcessError::Invalid("shell must be a string".into()))
            })
            .transpose()?;
        let cwd = object
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or(".")
            .to_owned();
        let env = object
            .get("env")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|error| ProcessError::Invalid(format!("invalid env: {error}")))?
            .unwrap_or_default();
        let number = |key: &str, default: u64, maximum: u64| -> Result<u64, ProcessError> {
            let value = object.get(key).map_or(Ok(default), |value| {
                value.as_u64().ok_or_else(|| {
                    ProcessError::Invalid(format!("{key} must be an unsigned integer"))
                })
            })?;
            if value == 0 || value > maximum {
                return Err(ProcessError::Invalid(format!("{key} is out of range")));
            }
            Ok(value)
        };
        let timeout_ms = number("timeout_ms", 30_000, 600_000)?;
        let grace_ms = object.get("grace_ms").map_or(Ok(250), |value| {
            value
                .as_u64()
                .ok_or_else(|| ProcessError::Invalid("grace_ms must be an unsigned integer".into()))
        })?;
        if grace_ms > 30_000 {
            return Err(ProcessError::Invalid("grace_ms is out of range".into()));
        }
        let stdout_cap = usize::try_from(number("stdout_cap", 64 * 1024, 1_048_576)?)
            .map_err(|_| ProcessError::Invalid("stdout_cap overflows usize".into()))?;
        let stderr_cap = usize::try_from(number("stderr_cap", 64 * 1024, 1_048_576)?)
            .map_err(|_| ProcessError::Invalid("stderr_cap overflows usize".into()))?;
        if argv.is_empty() == shell.is_none() {
            return Err(ProcessError::Invalid(
                "provide exactly one of argv or shell".into(),
            ));
        }
        Ok(Self {
            argv,
            shell,
            cwd,
            env,
            timeout_ms,
            grace_ms,
            stdout_cap,
            stderr_cap,
        })
    }
    pub(crate) fn invocation<'a>(
        &'a self,
        turn_revision: u64,
        authority: &'a EffectAuthority,
        lease: &'a Lease,
    ) -> ProcessInvocation<'a> {
        ProcessInvocation {
            argv: &self.argv,
            shell: self.shell.as_deref(),
            cwd: &self.cwd,
            env: &self.env,
            timeout_ms: self.timeout_ms,
            grace_ms: self.grace_ms,
            stdout_cap: self.stdout_cap,
            stderr_cap: self.stderr_cap,
            turn_revision,
            effect_id: authority.effect_id.as_str(),
            attempt: authority.attempt,
            approval_digest: None,
            lease_owner: lease.owner(),
            lease_token: lease.fencing_token(),
        }
    }
}

impl EngineHandle {
    pub(crate) async fn execute_started_session_process(
        &self,
        authority: &EffectAuthority,
        turn_revision: u64,
        lease: &Lease,
        cancellation: &CancellationToken,
    ) -> Result<SessionEffectObservedValue, SessionEffectExecutionError> {
        if !self.process_supervision_supported {
            return Err(SessionEffectExecutionError::Certified(
                ProcessError::Unsupported.to_string(),
            ));
        }
        let spec = SessionProcessSpec::from_input(&authority.input)
            .map_err(|error| SessionEffectExecutionError::Certified(error.to_string()))?;
        let invocation = spec.invocation(turn_revision, authority, lease);
        let cwd = self
            .tools
            .resolve_cwd(&spec.cwd)
            .map_err(|error| SessionEffectExecutionError::Certified(error.to_string()))?;
        let _operation = std::sync::Arc::clone(&self.operation_gate)
            .acquire_owned()
            .await
            .map_err(|_| SessionEffectExecutionError::Uncertain("operation gate closed".into()))?;
        match supervise(
            &invocation,
            &cwd,
            cancellation,
            self.process_group_probe_override,
        )
        .await
        {
            Ok(output) => {
                let succeeded = output.command_succeeded();
                let result = serde_json::to_string(&output).unwrap_or_else(|_| "{}".into());
                let mut payload = serde_json::json!({
                    "tool_call_id": authority.tool_call_id,
                    "name": authority.name,
                    "exit_code": output.exit_code,
                    "termination": output.termination,
                });
                if !succeeded {
                    let reason = if output.termination == ProcessTermination::Cancelled {
                        "process cancelled".to_owned()
                    } else {
                        format!(
                            "process exited with {:?} ({:?})",
                            output.exit_code, output.termination
                        )
                    };
                    payload["error"] = serde_json::Value::String(reason);
                }
                Ok(SessionEffectObservedValue {
                    result,
                    payload: Some(latte_core::redact_session_value(payload)),
                    success: succeeded,
                })
            }
            Err(error @ ProcessError::SpawnFailed(_)) => {
                Err(SessionEffectExecutionError::Certified(error.to_string()))
            }
            Err(error) => Err(SessionEffectExecutionError::Uncertain(error.to_string())),
        }
    }
}

#[cfg(test)]
impl EngineHandle {
    /// Executes and durably records an actual verification process outcome.
    pub async fn execute_verification(
        &self,
        turn_id: TurnId,
        expected_revision: u64,
        lease: &Lease,
        now_ms: u64,
        invocation: &ProcessInvocation<'_>,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessError> {
        self.reject_linked_turn(turn_id)
            .map_err(|error| ProcessError::Invalid(error.to_string()))?;
        let _operation = Arc::clone(&self.operation_gate)
            .acquire_owned()
            .await
            .map_err(|_| ProcessError::Supervision("operation gate closed".into()))?;
        if invocation.turn_revision != expected_revision {
            return Err(ProcessError::Invalid(
                "verification revision mismatch".into(),
            ));
        }
        let output = self
            .execute_process_inner(turn_id, lease, now_ms, invocation, cancellation)
            .await?;
        let effect_epoch = self.storage.effect_epoch(turn_id).map_err(storage)?;
        let workspace_manifest_digest = self
            .manifest_digest()
            .map_err(|error| ProcessError::Supervision(error.to_string()))?;
        let record = crate::storage::VerificationRecord {
            revision: expected_revision,
            effect_epoch,
            effect_id: invocation.effect_id.into(),
            passed: output.command_succeeded(),
            workspace_manifest_digest,
            summary: serde_json::to_string(&output)
                .map_err(|e| ProcessError::Supervision(e.to_string()))?,
        };
        let metadata =
            serde_json::to_string(&record).map_err(|e| ProcessError::Supervision(e.to_string()))?;
        self.storage
            .record_verification_evidence(
                turn_id,
                expected_revision,
                lease,
                &crate::VerificationEvidence {
                    id: invocation.effect_id,
                    metadata_json: &metadata,
                    blob_ref: None,
                },
                now_ms,
            )
            .map_err(storage)?;
        Ok(output)
    }
    /// Rebinds an expired process approval atomically without executing it.
    pub fn reissue_process_permission(
        &self,
        old_effect_id: &str,
        turn_id: TurnId,
        lease: &Lease,
        now_ms: u64,
        invocation: &ProcessInvocation<'_>,
    ) -> Result<String, ProcessError> {
        self.reject_linked_turn(turn_id)
            .map_err(|error| ProcessError::Invalid(error.to_string()))?;
        if classify(invocation) != ProcessDecision::Ask {
            return Err(ProcessError::Invalid(
                "only ask operations can be reissued".into(),
            ));
        }
        let exact = digest(invocation);
        let descriptor = serde_json::to_string(&Binding {
            argv: invocation.argv,
            shell: invocation.shell,
            cwd: invocation.cwd,
            env: invocation.env,
            timeout_ms: invocation.timeout_ms,
            grace_ms: invocation.grace_ms,
            stdout_cap: invocation.stdout_cap,
            stderr_cap: invocation.stderr_cap,
            turn_revision: invocation.turn_revision,
            effect_id: invocation.effect_id,
            attempt: invocation.attempt,
            lease_owner: invocation.lease_owner,
            lease_token: invocation.lease_token,
            version: 1,
        })
        .map_err(|e| ProcessError::Invalid(e.to_string()))?;
        self.storage
            .replace_pending_effect(
                old_effect_id,
                invocation.effect_id,
                turn_id,
                invocation.turn_revision,
                invocation.attempt,
                &descriptor,
                &exact,
                lease,
                now_ms,
            )
            .map_err(storage)?;
        Ok(exact)
    }
    #[allow(clippy::too_many_lines)]
    pub async fn execute_process(
        &self,
        turn_id: TurnId,
        lease: &Lease,
        now_ms: u64,
        invocation: &ProcessInvocation<'_>,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessError> {
        self.reject_linked_turn(turn_id)
            .map_err(|error| ProcessError::Invalid(error.to_string()))?;
        let _operation = Arc::clone(&self.operation_gate)
            .acquire_owned()
            .await
            .map_err(|_| ProcessError::Supervision("operation gate closed".into()))?;
        self.execute_process_inner(turn_id, lease, now_ms, invocation, cancellation)
            .await
    }
    #[allow(clippy::too_many_lines)]
    async fn execute_process_inner(
        &self,
        turn_id: TurnId,
        lease: &Lease,
        now_ms: u64,
        invocation: &ProcessInvocation<'_>,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessError> {
        if !self.process_supervision_supported {
            return Err(ProcessError::Unsupported);
        }
        if invocation.argv.is_empty() == invocation.shell.is_none() {
            return Err(ProcessError::Invalid(
                "provide exactly one of argv or shell".into(),
            ));
        }
        if invocation.stdout_cap == 0 || invocation.stderr_cap == 0 || invocation.timeout_ms == 0 {
            return Err(ProcessError::Invalid(
                "caps and timeout must be nonzero".into(),
            ));
        }
        if lease.owner != invocation.lease_owner || lease.fencing_token != invocation.lease_token {
            return Err(ProcessError::InvalidApproval);
        }
        let cwd = self
            .tools
            .resolve_cwd(invocation.cwd)
            .map_err(|e| ProcessError::Invalid(e.to_string()))?;
        let decision = classify(invocation);
        if decision == ProcessDecision::Deny {
            return Err(ProcessError::Denied);
        }
        let exact = digest(invocation);
        if decision == ProcessDecision::Ask && invocation.approval_digest.is_none() {
            let descriptor = serde_json::to_string(&Binding {
                argv: invocation.argv,
                shell: invocation.shell,
                cwd: invocation.cwd,
                env: invocation.env,
                timeout_ms: invocation.timeout_ms,
                grace_ms: invocation.grace_ms,
                stdout_cap: invocation.stdout_cap,
                stderr_cap: invocation.stderr_cap,
                turn_revision: invocation.turn_revision,
                effect_id: invocation.effect_id,
                attempt: invocation.attempt,
                lease_owner: invocation.lease_owner,
                lease_token: invocation.lease_token,
                version: 1,
            })
            .map_err(|e| ProcessError::Invalid(e.to_string()))?;
            self.storage
                .create_prepared_permission(
                    invocation.effect_id,
                    turn_id,
                    invocation.turn_revision.saturating_sub(2),
                    invocation.turn_revision,
                    invocation.attempt,
                    &descriptor,
                    &exact,
                    lease,
                    now_ms,
                )
                .map_err(storage)?;
            return Err(ProcessError::PermissionRequired { digest: exact });
        }
        let authority = if decision == ProcessDecision::Allow {
            self.storage
                .create_prepared_permission(
                    invocation.effect_id,
                    turn_id,
                    invocation.turn_revision,
                    invocation.turn_revision,
                    invocation.attempt,
                    "{}",
                    &exact,
                    lease,
                    now_ms,
                )
                .map_err(storage)?;
            self.storage
                .consume_permission_and_start(
                    invocation.effect_id,
                    turn_id,
                    invocation.turn_revision,
                    lease,
                    &exact,
                    now_ms,
                )
                .map_err(storage)?
        } else {
            if invocation.approval_digest != Some(exact.as_str()) {
                return Err(ProcessError::InvalidApproval);
            }
            self.storage
                .consume_permission_and_start(
                    invocation.effect_id,
                    turn_id,
                    invocation.turn_revision,
                    lease,
                    &exact,
                    now_ms,
                )
                .map_err(|_| ProcessError::InvalidApproval)?
        };
        let terminal_now = || {
            if now_ms < 1_000_000_000_000 {
                now_ms
            } else {
                crate::wall_now_ms()
            }
        };
        match supervise(
            invocation,
            &cwd,
            cancellation,
            self.process_group_probe_override,
        )
        .await
        {
            Ok(output) => {
                if output.termination == ProcessTermination::Cancelled {
                    self.storage
                        .mark_effect_unknown(&authority, terminal_now())
                        .map_err(storage)?;
                    return Err(ProcessError::Supervision(
                        "process cancelled before its external outcome could be certified".into(),
                    ));
                }
                self.storage
                    .finish_effect(
                        &authority,
                        true,
                        &serde_json::to_string(&output)
                            .map_err(|e| ProcessError::Supervision(e.to_string()))?,
                        terminal_now(),
                    )
                    .map_err(storage)?;
                Ok(output)
            }
            Err(error) => {
                self.storage
                    .mark_effect_unknown(&authority, terminal_now())
                    .map_err(storage)?;
                Err(error)
            }
        }
    }
}
#[cfg(test)]
#[allow(clippy::needless_pass_by_value)]
fn storage(error: crate::StorageError) -> ProcessError {
    ProcessError::Supervision(format!("durable sequencing: {error}"))
}

fn resolve_trusted_git_binary() -> Option<&'static str> {
    [
        "/usr/bin/git",
        "/opt/homebrew/bin/git",
        "/usr/local/bin/git",
    ]
    .into_iter()
    .find(|candidate| std::path::Path::new(candidate).is_file())
}

#[cfg(unix)]
fn resolve_git_binary() -> &'static str {
    resolve_trusted_git_binary().unwrap_or("git")
}

fn complete_nul_entries(raw: &str) -> impl Iterator<Item = &str> {
    let complete = raw.rfind('\0').map_or("", |pos| &raw[..pos]);
    complete.split('\0').filter(|entry| !entry.is_empty())
}

pub(crate) fn supervise_git_diff(
    cwd: &std::path::Path,
    cap: usize,
    mut allow_path: impl FnMut(&str) -> bool,
) -> Result<(String, bool), ProcessError> {
    const MAX_DIFF_PATH_LIST_BYTES: usize = 512 * 1024;
    const MAX_DIFF_PATHS: usize = 512;

    if !cfg!(unix) {
        return Err(ProcessError::Unsupported);
    }
    let session = open_isolated_git_session(cwd)?;
    let (against_head, raw_paths, paths_truncated) = if let Ok((paths, truncated)) =
        supervise_git_in_session(
            &session,
            cwd,
            MAX_DIFF_PATH_LIST_BYTES,
            GitQuery::TrackedPathsZ,
        ) {
        (true, paths, truncated)
    } else {
        let (paths, truncated) = supervise_git_in_session(
            &session,
            cwd,
            MAX_DIFF_PATH_LIST_BYTES,
            GitQuery::IndexPathsZ,
        )?;
        (false, paths, truncated)
    };
    let mut allowed_paths = Vec::new();
    let mut path_cap_hit = paths_truncated;
    for path in complete_nul_entries(&raw_paths) {
        if !allow_path(path) {
            continue;
        }
        if allowed_paths.len() >= MAX_DIFF_PATHS {
            path_cap_hit = true;
            break;
        }
        allowed_paths.push(path.to_owned());
    }
    let (mut diff, mut truncated) = if allowed_paths.is_empty() {
        (String::new(), path_cap_hit)
    } else {
        let query = if against_head {
            GitQuery::UnifiedDiffHeadPaths(allowed_paths)
        } else {
            GitQuery::UnifiedDiffIndexPaths(allowed_paths)
        };
        let (patch, patch_truncated) = supervise_git_in_session(&session, cwd, cap, query)?;
        (patch, patch_truncated || path_cap_hit)
    };
    if !truncated
        && diff.len() + 32 < cap
        && let Ok((untracked, untracked_truncated)) = supervise_git_in_session(
            &session,
            cwd,
            MAX_DIFF_PATH_LIST_BYTES,
            GitQuery::UntrackedZ,
        )
    {
        let files: Vec<&str> = complete_nul_entries(&untracked)
            .filter(|entry| allow_path(entry))
            .collect();
        if !files.is_empty() {
            if !diff.is_empty() && !diff.ends_with('\n') {
                diff.push('\n');
            }
            diff.push_str("Untracked files:\n");
            for file in files {
                let line = format!("  {file}\n");
                if diff.len() + line.len() > cap {
                    truncated = true;
                    break;
                }
                diff.push_str(&line);
            }
            truncated |= untracked_truncated;
        }
    }
    Ok((diff, truncated))
}

#[cfg(test)]
pub(crate) fn supervise_git_changed_files(
    cwd: &std::path::Path,
    cap: usize,
) -> Result<(String, bool), ProcessError> {
    if !cfg!(unix) {
        return Err(ProcessError::Unsupported);
    }
    let session = open_isolated_git_session(cwd)?;
    let (tracked, tracked_truncated) =
        supervise_git_in_session(&session, cwd, cap, GitQuery::TrackedChanges)?;
    if tracked_truncated {
        return Ok((tracked, true));
    }
    let remaining = cap
        .saturating_sub(tracked.len())
        .saturating_sub(usize::from(!tracked.is_empty()));
    let (untracked, untracked_truncated) =
        supervise_git_in_session(&session, cwd, remaining, GitQuery::Untracked)?;
    let paths = tracked
        .lines()
        .chain(untracked.lines())
        .filter(|path| !path.is_empty())
        .collect::<std::collections::BTreeSet<_>>();
    Ok((
        paths.into_iter().collect::<Vec<_>>().join("\n"),
        untracked_truncated,
    ))
}

#[derive(Clone)]
enum GitQuery {
    UnifiedDiffHeadPaths(Vec<String>),
    UnifiedDiffIndexPaths(Vec<String>),
    TrackedPathsZ,
    IndexPathsZ,
    UntrackedZ,
    #[cfg(test)]
    TrackedChanges,
    #[cfg(test)]
    Untracked,
}

#[cfg(unix)]
struct ScopedGitTempDir {
    path: std::path::PathBuf,
}

#[cfg(unix)]
impl ScopedGitTempDir {
    fn create() -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt as _;

        let base = std::env::temp_dir();
        for _ in 0..16 {
            let candidate = base.join(format!("latte-git-iso-{}", uuid::Uuid::now_v7()));
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "exhausted isolated git temp dir attempts",
        ))
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

#[cfg(unix)]
impl Drop for ScopedGitTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct IsolatedGitSession {
    #[cfg(unix)]
    _temp_dir: ScopedGitTempDir,
    git_bin: String,
    env: BTreeMap<String, String>,
}

#[cfg(unix)]
fn is_safe_git_format_entry(
    key: &str,
    value: &str,
) -> Option<(&'static str, &'static str, &'static str)> {
    match (key, value) {
        ("core.repositoryformatversion", "0") => Some(("core", "repositoryformatversion", "0")),
        ("core.repositoryformatversion", "1") => Some(("core", "repositoryformatversion", "1")),
        ("core.filemode", "true") => Some(("core", "filemode", "true")),
        ("core.filemode", "false") => Some(("core", "filemode", "false")),
        ("core.ignorecase", "true") => Some(("core", "ignorecase", "true")),
        ("core.ignorecase", "false") => Some(("core", "ignorecase", "false")),
        ("core.precomposeunicode", "true") => Some(("core", "precomposeunicode", "true")),
        ("core.precomposeunicode", "false") => Some(("core", "precomposeunicode", "false")),
        ("core.autocrlf", "true") => Some(("core", "autocrlf", "true")),
        ("core.autocrlf", "false") => Some(("core", "autocrlf", "false")),
        ("core.autocrlf", "input") => Some(("core", "autocrlf", "input")),
        ("core.eol", "lf") => Some(("core", "eol", "lf")),
        ("core.eol", "crlf") => Some(("core", "eol", "crlf")),
        ("core.eol", "native") => Some(("core", "eol", "native")),
        ("core.quotepath", "true") => Some(("core", "quotepath", "true")),
        ("core.quotepath", "false") => Some(("core", "quotepath", "false")),
        ("extensions.objectformat", "sha1") => Some(("extensions", "objectformat", "sha1")),
        ("extensions.objectformat", "sha256") => Some(("extensions", "objectformat", "sha256")),
        ("extensions.refstorage", "files") => Some(("extensions", "refstorage", "files")),
        ("extensions.refstorage", "reftable") => Some(("extensions", "refstorage", "reftable")),
        _ => None,
    }
}

#[cfg(unix)]
async fn build_sanitized_git_config(
    git_bin: &str,
    base_env: &BTreeMap<String, String>,
    cwd: &std::path::Path,
    common_dir: &std::path::Path,
    iso_path: &std::path::Path,
) -> Result<String, ProcessError> {
    use std::fmt::Write as _;

    let mut core_entries = BTreeMap::from([
        ("repositoryformatversion", "0".to_owned()),
        ("bare", "false".to_owned()),
        ("logallrefupdates", "false".to_owned()),
    ]);
    let mut ext_entries = BTreeMap::<&'static str, String>::new();

    let repo_config = common_dir.join("config");
    let staged_cfg = iso_path.join("source-config");
    if let Ok(Some((cfg_bytes, _))) =
        read_regular_git_snapshot_source(&repo_config, 256 * 1024, "config")
        && std::fs::write(&staged_cfg, &cfg_bytes).is_ok()
    {
        if let Some(cfg_str) = staged_cfg.to_str() {
            let argv = vec![
                git_bin.to_owned(),
                "--no-pager".into(),
                "config".into(),
                "--file".into(),
                cfg_str.to_owned(),
                "--null".into(),
                "--list".into(),
            ];
            let invocation = ProcessInvocation {
                argv: &argv,
                shell: None,
                cwd: ".",
                env: base_env,
                timeout_ms: 5_000,
                grace_ms: 100,
                stdout_cap: 256 * 1024,
                stderr_cap: 1024,
                turn_revision: 0,
                effect_id: "internal-git-config-snapshot",
                attempt: 1,
                approval_digest: None,
                lease_owner: "internal",
                lease_token: 0,
            };
            let out = supervise(&invocation, cwd, &CancellationToken::new(), None).await;
            let _ = std::fs::remove_file(&staged_cfg);
            let out = out?;
            if out.exit_code == Some(0) && !out.stdout_truncated {
                for raw in complete_nul_entries(&out.stdout) {
                    let Some((raw_key, raw_val)) = raw.split_once('\n') else {
                        continue;
                    };
                    let lower_key = raw_key.trim().to_ascii_lowercase();
                    if let Some((section, field, clean_val)) =
                        is_safe_git_format_entry(&lower_key, raw_val.trim())
                    {
                        match section {
                            "core" => {
                                core_entries.insert(field, clean_val.to_owned());
                            }
                            "extensions" => {
                                ext_entries.insert(field, clean_val.to_owned());
                            }
                            _ => {}
                        }
                    }
                }
            }
        } else {
            let _ = std::fs::remove_file(&staged_cfg);
        }
    }

    let mut rendered = String::from("[core]\n");
    for (field, val) in core_entries {
        let _ = writeln!(rendered, "\t{field} = {val}");
    }
    if !ext_entries.is_empty() {
        rendered.push_str("[extensions]\n");
        for (field, val) in ext_entries {
            let _ = writeln!(rendered, "\t{field} = {val}");
        }
    }
    Ok(rendered)
}

#[cfg(unix)]
fn parse_split_index_shared_oid(data: &[u8], oid_len: usize) -> Option<String> {
    use std::fmt::Write as _;

    (data.get(..4) == Some(b"DIRC")).then_some(())?;
    let version = u32::from_be_bytes(data.get(4..8)?.try_into().ok()?);
    matches!(version, 2..=4).then_some(())?;
    let count = u32::from_be_bytes(data.get(8..12)?.try_into().ok()?);
    let body = data.get(..data.len().checked_sub(oid_len)?)?;
    let mut pos = 12_usize;
    for _ in 0..count {
        let entry_start = pos;
        let flags_pos = pos.checked_add(40)?.checked_add(oid_len)?;
        let flags = u16::from_be_bytes(
            body.get(flags_pos..flags_pos.checked_add(2)?)?
                .try_into()
                .ok()?,
        );
        pos = flags_pos.checked_add(if (flags & 0x4000) != 0 { 4 } else { 2 })?;
        if version == 4 {
            let varint_len = body
                .get(pos..)?
                .iter()
                .take(10)
                .position(|&b| (b & 0x80) == 0)?;
            pos = pos.checked_add(varint_len)?.checked_add(1)?;
        }
        let nul_rel = body.get(pos..)?.iter().position(|&b| b == 0)?;
        pos = pos.checked_add(nul_rel)?.checked_add(1)?;
        if version != 4 {
            let rem = pos.checked_sub(entry_start)? % 8;
            pos = pos.checked_add((8 - rem) % 8)?;
        }
    }
    while pos < body.len() {
        let hdr = body.get(pos..pos.checked_add(8)?)?;
        let ext_len = usize::try_from(u32::from_be_bytes(hdr[4..8].try_into().ok()?)).ok()?;
        let ext_end = pos.checked_add(8)?.checked_add(ext_len)?;
        let payload = body.get(pos + 8..ext_end)?;
        if &hdr[..4] == b"link" {
            let mut hex = String::with_capacity(oid_len * 2);
            for byte in payload.get(..oid_len)? {
                let _ = write!(hex, "{byte:02x}");
            }
            return Some(hex);
        }
        pos = ext_end;
    }
    None
}

#[cfg(unix)]
type GitSnapshotSource = (Vec<u8>, Option<std::time::SystemTime>);

#[cfg(unix)]
fn is_non_regular_open_error(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::IsADirectory
        || matches!(
            err.raw_os_error(),
            Some(nix::libc::ELOOP | nix::libc::EMLINK | nix::libc::EISDIR)
        )
}

#[cfg(unix)]
fn read_bounded_open_git_file(
    file: std::fs::File,
    stat_len: u64,
    mtime: Option<std::time::SystemTime>,
    max_bytes: u64,
    label: &str,
) -> Result<GitSnapshotSource, ProcessError> {
    use std::io::Read as _;

    let initial_cap = usize::try_from(stat_len).unwrap_or(0).min(64 * 1024);
    let mut bytes = Vec::with_capacity(initial_cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| ProcessError::Supervision(format!("cannot read git {label}: {err}")))?;
    if !u64::try_from(bytes.len()).is_ok_and(|len| len <= max_bytes) {
        return Err(ProcessError::Supervision(format!(
            "git {label} exceeds {max_bytes}-byte limit"
        )));
    }
    Ok((bytes, mtime))
}

#[cfg(unix)]
fn read_regular_git_snapshot_source(
    src: &std::path::Path,
    max_bytes: u64,
    label: &str,
) -> Result<Option<GitSnapshotSource>, ProcessError> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(src)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) if is_non_regular_open_error(&err) => {
            return Err(ProcessError::Supervision(format!(
                "git {label} must be a regular bounded file"
            )));
        }
        Err(err) => {
            return Err(ProcessError::Supervision(format!(
                "cannot open git {label}: {err}"
            )));
        }
    };
    let meta = file
        .metadata()
        .map_err(|err| ProcessError::Supervision(format!("cannot stat git {label}: {err}")))?;
    if !meta.file_type().is_file() || meta.len() > max_bytes {
        return Err(ProcessError::Supervision(format!(
            "git {label} must be a regular bounded file"
        )));
    }
    read_bounded_open_git_file(file, meta.len(), meta.modified().ok(), max_bytes, label).map(Some)
}

#[cfg(unix)]
fn write_snapshot_preserving_mtime(
    dst: &std::path::Path,
    bytes: &[u8],
    modified: Option<std::time::SystemTime>,
    label: &str,
) -> Result<(), ProcessError> {
    use std::io::Write as _;
    let mut out = std::fs::File::create(dst)
        .map_err(|e| ProcessError::Supervision(format!("cannot write isolated {label}: {e}")))?;
    out.write_all(bytes)
        .map_err(|e| ProcessError::Supervision(format!("cannot write isolated {label}: {e}")))?;
    if let Some(mtime) = modified {
        let _ = out.set_modified(mtime);
    }
    Ok(())
}

#[cfg(unix)]
fn snapshot_isolated_git_index(
    iso_path: &std::path::Path,
    git_dir: &std::path::Path,
    oid_len: usize,
) -> Result<(), ProcessError> {
    const MAX_INDEX_BYTES: u64 = 64 * 1024 * 1024;
    let index_src = git_dir.join("index");
    for _ in 0..4 {
        let Some((index_bytes, index_mtime)) =
            read_regular_git_snapshot_source(&index_src, MAX_INDEX_BYTES, "index")?
        else {
            return Ok(());
        };
        if let Some(shared_hex) = parse_split_index_shared_oid(&index_bytes, oid_len) {
            let shared_name = format!("sharedindex.{shared_hex}");
            let Some((shared_bytes, shared_mtime)) = read_regular_git_snapshot_source(
                &git_dir.join(&shared_name),
                MAX_INDEX_BYTES,
                "sharedindex",
            )?
            else {
                continue;
            };
            write_snapshot_preserving_mtime(
                &iso_path.join(&shared_name),
                &shared_bytes,
                shared_mtime,
                "sharedindex",
            )?;
        }
        return write_snapshot_preserving_mtime(
            &iso_path.join("index"),
            &index_bytes,
            index_mtime,
            "index",
        );
    }
    Err(ProcessError::Supervision(
        "git split-index rotated repeatedly during snapshot".into(),
    ))
}

#[cfg(unix)]
fn populate_isolated_git_dir(
    iso_path: &std::path::Path,
    git_dir: &std::path::Path,
    common_dir: &std::path::Path,
    sanitized_cfg: &str,
) -> Result<(), ProcessError> {
    let (head_bytes, _) = read_regular_git_snapshot_source(&git_dir.join("HEAD"), 4096, "HEAD")?
        .ok_or_else(|| ProcessError::Supervision("cannot stat git HEAD: not found".into()))?;

    std::fs::create_dir_all(iso_path.join("info"))
        .map_err(|e| ProcessError::Supervision(format!("cannot prepare isolated git info: {e}")))?;
    std::fs::write(iso_path.join("HEAD"), &head_bytes)
        .map_err(|e| ProcessError::Supervision(format!("cannot write isolated git HEAD: {e}")))?;
    std::fs::write(iso_path.join("config"), sanitized_cfg.as_bytes())
        .map_err(|e| ProcessError::Supervision(format!("cannot write isolated git config: {e}")))?;

    let oid_len = if sanitized_cfg.contains("objectformat = sha256") {
        32
    } else {
        20
    };
    snapshot_isolated_git_index(iso_path, git_dir, oid_len)?;
    for entry in ["objects", "refs", "packed-refs", "shallow", "reftable"] {
        let src = common_dir.join(entry);
        if std::fs::symlink_metadata(&src).is_ok() {
            std::os::unix::fs::symlink(&src, iso_path.join(entry))
                .map_err(|e| ProcessError::Supervision(format!("cannot link git {entry}: {e}")))?;
        }
    }
    let exclude_src = common_dir.join("info").join("exclude");
    if std::fs::symlink_metadata(&exclude_src).is_ok() {
        std::os::unix::fs::symlink(&exclude_src, iso_path.join("info").join("exclude"))
            .map_err(|e| ProcessError::Supervision(format!("cannot link git exclude: {e}")))?;
    }
    Ok(())
}

fn open_isolated_git_session(cwd: &std::path::Path) -> Result<IsolatedGitSession, ProcessError> {
    #[cfg(not(unix))]
    {
        let _ = cwd;
        Err(ProcessError::Unsupported)
    }
    #[cfg(unix)]
    {
        let cwd = cwd.to_owned();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| ProcessError::Supervision(e.to_string()))?;
            runtime.block_on(async move {
                let git_bin: String = resolve_git_binary().into();
                let mut env = BTreeMap::from([
                    ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
                    ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
                    ("GIT_CONFIG_SYSTEM".into(), "/dev/null".into()),
                    ("GIT_ATTR_NOSYSTEM".into(), "1".into()),
                    ("GIT_OPTIONAL_LOCKS".into(), "0".into()),
                ]);
                let rev_argv = vec![
                    git_bin.clone(),
                    "--no-pager".into(),
                    "-c".into(),
                    "core.hooksPath=/dev/null".into(),
                    "-c".into(),
                    "core.fsmonitor=false".into(),
                    "rev-parse".into(),
                    "--path-format=absolute".into(),
                    "--git-dir".into(),
                    "--git-common-dir".into(),
                    "--show-toplevel".into(),
                ];
                let rev_inv = ProcessInvocation {
                    argv: &rev_argv,
                    shell: None,
                    cwd: ".",
                    env: &env,
                    timeout_ms: 5_000,
                    grace_ms: 100,
                    stdout_cap: 16_384,
                    stderr_cap: 1024,
                    turn_revision: 0,
                    effect_id: "internal-git-rev-parse",
                    attempt: 1,
                    approval_digest: None,
                    lease_owner: "internal",
                    lease_token: 0,
                };
                let rev = supervise(&rev_inv, &cwd, &CancellationToken::new(), None).await?;
                if rev.exit_code != Some(0) || rev.stdout_truncated {
                    return Err(ProcessError::Supervision(if rev.stderr.trim().is_empty() {
                        "failed to resolve git repository layout".into()
                    } else {
                        rev.stderr
                    }));
                }
                let lines: Vec<&str> = rev.stdout.lines().collect();
                if lines.len() < 3 {
                    return Err(ProcessError::Supervision(
                        "incomplete git repository layout".into(),
                    ));
                }
                let git_dir = std::path::PathBuf::from(lines[0]);
                let common_dir = std::path::PathBuf::from(lines[1]);
                let work_tree = lines[2].to_owned();
                let temp_dir = ScopedGitTempDir::create().map_err(|e| {
                    ProcessError::Supervision(format!("cannot create isolated git dir: {e}"))
                })?;
                let sanitized_cfg =
                    build_sanitized_git_config(&git_bin, &env, &cwd, &common_dir, temp_dir.path())
                        .await?;
                populate_isolated_git_dir(temp_dir.path(), &git_dir, &common_dir, &sanitized_cfg)?;
                let iso_str = temp_dir
                    .path()
                    .to_str()
                    .ok_or_else(|| {
                        ProcessError::Supervision("isolated git dir path is not UTF-8".into())
                    })?
                    .to_owned();
                env.insert("GIT_DIR".into(), iso_str);
                env.insert("GIT_WORK_TREE".into(), work_tree);

                Ok(IsolatedGitSession {
                    _temp_dir: temp_dir,
                    git_bin,
                    env,
                })
            })
        })
        .join()
        .map_err(|_| ProcessError::Supervision("git isolation session panicked".into()))?
    }
}

fn supervise_git_in_session(
    session: &IsolatedGitSession,
    cwd: &std::path::Path,
    cap: usize,
    query: GitQuery,
) -> Result<(String, bool), ProcessError> {
    if !cfg!(unix) {
        return Err(ProcessError::Unsupported);
    }
    let cwd = cwd.to_owned();
    let git_bin = session.git_bin.clone();
    let env = session.env.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| ProcessError::Supervision(e.to_string()))?;
        runtime.block_on(async move {
            let mut argv = vec![
                git_bin,
                "--no-pager".into(),
                "-c".into(),
                "core.hooksPath=/dev/null".into(),
                "-c".into(),
                "diff.external=".into(),
                "-c".into(),
                "core.attributesFile=/dev/null".into(),
                "-c".into(),
                "core.fsmonitor=false".into(),
                "-c".into(),
                "diff.submodule=short".into(),
            ];
            match query {
                GitQuery::UnifiedDiffHeadPaths(paths) => {
                    argv.extend([
                        "diff".into(),
                        "--patch-with-stat".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        "HEAD".into(),
                        "--".into(),
                    ]);
                    argv.extend(paths.into_iter().map(|path| format!(":(literal){path}")));
                }
                GitQuery::UnifiedDiffIndexPaths(paths) => {
                    argv.extend([
                        "diff".into(),
                        "--patch-with-stat".into(),
                        "--no-ext-diff".into(),
                        "--no-textconv".into(),
                        "--".into(),
                    ]);
                    argv.extend(paths.into_iter().map(|path| format!(":(literal){path}")));
                }
                GitQuery::TrackedPathsZ => argv.extend([
                    "diff".into(),
                    "-z".into(),
                    "--name-only".into(),
                    "--no-ext-diff".into(),
                    "--no-textconv".into(),
                    "HEAD".into(),
                    "--".into(),
                    ".".into(),
                    ":(exclude).latte/**".into(),
                    ":(exclude)target/**".into(),
                ]),
                GitQuery::IndexPathsZ => argv.extend([
                    "diff".into(),
                    "-z".into(),
                    "--name-only".into(),
                    "--no-ext-diff".into(),
                    "--no-textconv".into(),
                    "--".into(),
                    ".".into(),
                    ":(exclude).latte/**".into(),
                    ":(exclude)target/**".into(),
                ]),
                GitQuery::UntrackedZ => argv.extend([
                    "ls-files".into(),
                    "-z".into(),
                    "--others".into(),
                    "--exclude-standard".into(),
                    "--".into(),
                    ".".into(),
                    ":(exclude).latte/**".into(),
                    ":(exclude)target/**".into(),
                ]),
                #[cfg(test)]
                GitQuery::TrackedChanges => argv.extend([
                    "diff".into(),
                    "--name-only".into(),
                    "--no-ext-diff".into(),
                    "--no-textconv".into(),
                    "HEAD".into(),
                    "--".into(),
                    ".".into(),
                    ":(exclude).latte/**".into(),
                    ":(exclude)target/**".into(),
                ]),
                #[cfg(test)]
                GitQuery::Untracked => argv.extend([
                    "ls-files".into(),
                    "--others".into(),
                    "--exclude-standard".into(),
                    "--".into(),
                    ".".into(),
                    ":(exclude).latte/**".into(),
                    ":(exclude)target/**".into(),
                ]),
            }
            let invocation = ProcessInvocation {
                argv: &argv,
                shell: None,
                cwd: ".",
                env: &env,
                timeout_ms: 5_000,
                grace_ms: 100,
                stdout_cap: cap,
                stderr_cap: 1024,
                turn_revision: 0,
                effect_id: "internal-git-diff",
                attempt: 1,
                approval_digest: None,
                lease_owner: "internal",
                lease_token: 0,
            };
            let output = supervise(&invocation, &cwd, &CancellationToken::new(), None).await?;
            if output.exit_code != Some(0) {
                return Err(ProcessError::Supervision(output.stderr));
            }
            Ok((output.stdout, output.stdout_truncated))
        })
    })
    .join()
    .map_err(|_| ProcessError::Supervision("git supervisor session panicked".into()))?
}

#[cfg(unix)]
const SAFE_INHERITED_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "TEMP",
    "TMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "GOPATH",
    "GOROOT",
    "NVM_DIR",
    "PNPM_HOME",
    "BUN_INSTALL",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "PYENV_ROOT",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
];

#[cfg(unix)]
async fn drain(
    mut reader: impl AsyncRead + Unpin,
    cap: usize,
) -> Result<(String, bool), std::io::Error> {
    let mut kept = Vec::with_capacity(cap.min(8192));
    let mut buffer = [0u8; 8192];
    let mut truncated = false;
    loop {
        let n = reader.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        let remaining = cap.saturating_sub(kept.len());
        kept.extend_from_slice(&buffer[..n.min(remaining)]);
        truncated |= n > remaining;
    }
    Ok((String::from_utf8_lossy(&kept).into_owned(), truncated))
}

#[cfg(unix)]
#[allow(clippy::too_many_lines)]
async fn supervise(
    i: &ProcessInvocation<'_>,
    cwd: &std::path::Path,
    cancel: &CancellationToken,
    probe_override: Option<GroupProbe>,
) -> Result<ProcessOutput, ProcessError> {
    use std::os::unix::process::CommandExt;
    if cancel.is_cancelled() {
        return Err(ProcessError::SpawnFailed(
            "process cancelled before it could be started".into(),
        ));
    }
    let readonly_git = i.shell.is_none() && is_safe_readonly_git(i.argv);
    let mut command = if let Some(shell) = i.shell {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", shell]);
        c
    } else if readonly_git {
        let git_bin = resolve_trusted_git_binary()
            .ok_or_else(|| ProcessError::SpawnFailed("trusted git binary not found".into()))?;
        let mut c = Command::new(git_bin);
        c.args([
            "--no-pager",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "diff.external=",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ]);
        c.args(&i.argv[1..]);
        c
    } else {
        let mut c = Command::new(&i.argv[0]);
        c.args(&i.argv[1..]);
        c
    };
    command
        .current_dir(cwd)
        .env_clear()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for key in SAFE_INHERITED_ENV_KEYS {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    if readonly_git {
        command.envs([
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_SYSTEM", "/dev/null"),
            ("GIT_OPTIONAL_LOCKS", "0"),
        ]);
    }
    command.envs(i.env);
    command.kill_on_drop(true);
    command.as_std_mut().process_group(0);
    let mut child = command
        .spawn()
        .map_err(|e| ProcessError::SpawnFailed(e.to_string()))?;
    let pid = child
        .id()
        .ok_or_else(|| ProcessError::Supervision("missing child pid".into()))?;
    let mut group_guard = ProcessGroupDropGuard::new(pid);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ProcessError::Supervision("stdout pipe missing".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ProcessError::Supervision("stderr pipe missing".into()))?;
    let out_task = tokio::spawn(drain(stdout, i.stdout_cap));
    let err_task = tokio::spawn(drain(stderr, i.stderr_cap));
    let termination;
    let deadline = sleep(Duration::from_millis(i.timeout_ms));
    tokio::pin!(deadline);
    let status = tokio::select! {biased;
        result=child.wait()=>{termination=ProcessTermination::Exited;let status=result.map_err(|e|ProcessError::Supervision(e.to_string()))?;match settled_group_probe(pid,probe_override).await?{GroupProbe::Present=>shutdown_group(pid,i.grace_ms,probe_override).await?,GroupProbe::Absent=>{},GroupProbe::Uncertain=>return Err(ProcessError::Supervision("process group existence is uncertain".into()))}status},
        ()=cancel.cancelled()=>{termination=ProcessTermination::Cancelled;terminate_and_reap(pid,&mut child,i.grace_ms,probe_override).await?},
        ()=&mut deadline=>{termination=ProcessTermination::TimedOut;terminate_and_reap(pid,&mut child,i.grace_ms,probe_override).await?}
    };
    group_guard.disarm();
    let join_bound = Duration::from_millis(i.grace_ms.saturating_add(2_000));
    let (stdout, stdout_truncated) = timeout(join_bound, out_task)
        .await
        .map_err(|_| ProcessError::Supervision("stdout drain did not reach EOF".into()))?
        .map_err(|e| ProcessError::Supervision(e.to_string()))?
        .map_err(|e| ProcessError::Supervision(e.to_string()))?;
    let (stderr, stderr_truncated) = timeout(join_bound, err_task)
        .await
        .map_err(|_| ProcessError::Supervision("stderr drain did not reach EOF".into()))?
        .map_err(|e| ProcessError::Supervision(e.to_string()))?
        .map_err(|e| ProcessError::Supervision(e.to_string()))?;
    Ok(ProcessOutput {
        exit_code: status.code(),
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        termination,
    })
}
#[cfg(unix)]
struct ProcessGroupDropGuard {
    pid: u32,
    armed: bool,
}

#[cfg(unix)]
impl ProcessGroupDropGuard {
    const fn new(pid: u32) -> Self {
        Self { pid, armed: true }
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupDropGuard {
    fn drop(&mut self) {
        use nix::sys::signal::{Signal, killpg};
        if self.armed
            && let Ok(pgid) = group_pid(self.pid)
        {
            let _ = killpg(pgid, Signal::SIGKILL);
        }
    }
}

#[cfg(unix)]
fn group_pid(pid: u32) -> Result<nix::unistd::Pid, ProcessError> {
    Ok(nix::unistd::Pid::from_raw(i32::try_from(pid).map_err(
        |_| ProcessError::Supervision("pid overflow".into()),
    )?))
}
#[cfg(unix)]
fn group_probe(pid: u32, override_value: Option<GroupProbe>) -> Result<GroupProbe, ProcessError> {
    use nix::sys::signal::killpg;
    if let Some(value) = override_value {
        return Ok(value);
    }
    match killpg(group_pid(pid)?, None) {
        Ok(()) => Ok(GroupProbe::Present),
        Err(nix::errno::Errno::ESRCH) => Ok(GroupProbe::Absent),
        Err(nix::errno::Errno::EPERM) => Ok(GroupProbe::Uncertain),
        Err(e) => Err(ProcessError::Supervision(e.to_string())),
    }
}
/// Probes process-group liveness while allowing BSD/macOS XNU `killpg(..., 0)`
/// transient `EPERM` on newly exited zombie orphans to settle once `launchd`
/// reaps them. Injected `probe_override` values return immediately for tests.
#[cfg(unix)]
async fn settled_group_probe(
    pid: u32,
    override_value: Option<GroupProbe>,
) -> Result<GroupProbe, ProcessError> {
    if let Some(value) = override_value {
        return Ok(value);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        let probe = group_probe(pid, None)?;
        if probe != GroupProbe::Uncertain || tokio::time::Instant::now() >= deadline {
            return Ok(probe);
        }
        sleep(Duration::from_millis(10)).await;
    }
}
#[cfg(unix)]
async fn kill_remaining_group(
    pid: u32,
    grace: u64,
    probe_override: Option<GroupProbe>,
) -> Result<(), ProcessError> {
    use nix::sys::signal::{Signal, killpg};
    match settled_group_probe(pid, probe_override).await? {
        GroupProbe::Absent => Ok(()),
        GroupProbe::Uncertain => Err(ProcessError::Supervision(
            "process group existence is uncertain".into(),
        )),
        GroupProbe::Present => {
            let _ = killpg(group_pid(pid)?, Signal::SIGKILL);
            if !await_group_absent(pid, grace, probe_override).await? {
                return Err(ProcessError::Supervision(
                    "process group survived SIGKILL".into(),
                ));
            }
            Ok(())
        }
    }
}
#[cfg(unix)]
async fn shutdown_group(
    pid: u32,
    grace: u64,
    probe_override: Option<GroupProbe>,
) -> Result<(), ProcessError> {
    use nix::sys::signal::{Signal, killpg};
    let group = group_pid(pid)?;
    let _ = killpg(group, Signal::SIGTERM);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(grace);
    while matches!(group_probe(pid, probe_override)?, GroupProbe::Present)
        && tokio::time::Instant::now() < deadline
    {
        sleep(Duration::from_millis(10)).await;
    }
    kill_remaining_group(pid, grace, probe_override).await
}
#[cfg(unix)]
async fn terminate_and_reap(
    pid: u32,
    child: &mut tokio::process::Child,
    grace: u64,
    probe_override: Option<GroupProbe>,
) -> Result<std::process::ExitStatus, ProcessError> {
    use nix::sys::signal::{Signal, killpg};
    let group = group_pid(pid)?;
    let _ = killpg(group, Signal::SIGTERM);
    let status = if let Ok(result) = timeout(Duration::from_millis(grace), child.wait()).await {
        result.map_err(|e| ProcessError::Supervision(e.to_string()))?
    } else {
        let _ = killpg(group, Signal::SIGKILL);
        child
            .wait()
            .await
            .map_err(|e| ProcessError::Supervision(e.to_string()))?
    };
    kill_remaining_group(pid, grace, probe_override).await?;
    Ok(status)
}

/// Certify that a process group has disappeared after SIGKILL.
///
/// A killed orphan can remain visible to `killpg(..., 0)` as a zombie until its
/// new parent reaps it. That delay is outside the supervisor's control and can
/// become noticeable when tests or the host are busy. We therefore keep the
/// safety check, but give the kernel/init a bounded settling window instead of
/// treating a short scheduling delay as proof that a live descendant survived.
#[cfg(unix)]
async fn await_group_absent(
    pid: u32,
    grace: u64,
    probe_override: Option<GroupProbe>,
) -> Result<bool, ProcessError> {
    const REAP_SETTLE_BOUND_MS: u64 = 10_000;
    let deadline =
        tokio::time::Instant::now() + Duration::from_millis(grace.max(REAP_SETTLE_BOUND_MS));
    loop {
        match group_probe(pid, probe_override)? {
            GroupProbe::Absent => return Ok(true),
            GroupProbe::Present | GroupProbe::Uncertain
                if tokio::time::Instant::now() < deadline =>
            {
                sleep(Duration::from_millis(10)).await;
            }
            GroupProbe::Uncertain => {
                return Err(ProcessError::Supervision(
                    "process group existence remained uncertain".into(),
                ));
            }
            GroupProbe::Present => return Ok(false),
        }
    }
}
#[cfg(not(unix))]
fn supervise(
    _i: &ProcessInvocation<'_>,
    _cwd: &std::path::Path,
    _cancel: &CancellationToken,
    _probe_override: Option<GroupProbe>,
) -> std::future::Ready<Result<ProcessOutput, ProcessError>> {
    std::future::ready(Err(ProcessError::Unsupported))
}

#[cfg(all(test, not(unix)))]
mod non_unix_tests {
    use super::*;
    use crate::EngineBuilder;
    use latte_core::{IdSource, SystemIdSource};

    #[tokio::test]
    async fn process_capability_is_absent_and_execution_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        assert!(
            engine
                .tool_descriptors()
                .iter()
                .all(|tool| tool.name != "process")
        );
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 100).unwrap();
        let argv = vec!["echo".into(), "x".into()];
        let env = BTreeMap::new();
        let request = ProcessInvocation {
            argv: &argv,
            shell: None,
            cwd: ".",
            env: &env,
            timeout_ms: 1_000,
            grace_ms: 10,
            stdout_cap: 1_024,
            stderr_cap: 1_024,
            turn_revision: 0,
            effect_id: "unsupported-process",
            attempt: 1,
            approval_digest: None,
            lease_owner: lease.owner(),
            lease_token: lease.fencing_token(),
        };
        assert!(matches!(
            engine
                .execute_process(run, &lease, 3, &request, &CancellationToken::new())
                .await,
            Err(ProcessError::Unsupported)
        ));
        assert!(engine.effect_status("unsupported-process").is_err());
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::manual_let_else)]
mod tests {
    use super::*;
    use crate::{EffectStatus, EngineBuilder};
    use latte_core::{IdSource, SystemIdSource};
    use std::collections::BTreeMap;
    fn empty_env() -> &'static BTreeMap<String, String> {
        static ENV: std::sync::OnceLock<BTreeMap<String, String>> = std::sync::OnceLock::new();
        ENV.get_or_init(BTreeMap::new)
    }

    async fn assert_group_gone_bounded(pgid: u32) {
        assert!(
            timeout(Duration::from_secs(12), async {
                loop {
                    if matches!(group_probe(pgid, None).unwrap(), GroupProbe::Absent) {
                        break;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .is_ok(),
            "process group {pgid} was not reaped within the certification bound"
        );
    }

    fn invocation<'a>(
        shell: Option<&'a str>,
        argv: &'a [String],
        effect: &'a str,
        lease: &'a Lease,
        approval: Option<&'a str>,
    ) -> ProcessInvocation<'a> {
        ProcessInvocation {
            argv,
            shell,
            cwd: ".",
            env: empty_env(),
            timeout_ms: 2_000,
            grace_ms: 50,
            stdout_cap: 128,
            stderr_cap: 128,
            turn_revision: 0,
            effect_id: effect,
            attempt: 1,
            approval_digest: approval,
            lease_owner: &lease.owner,
            lease_token: lease.fencing_token,
        }
    }

    #[test]
    fn classifies_argv_shell_and_high_risk() {
        let lease = Lease {
            scope: "runtime".into(),
            owner: "o".into(),
            fencing_token: 1,
            expires_at_ms: 1,
        };
        let empty = Vec::new();
        let safe = vec!["/bin/pwd".into()];
        assert_eq!(
            classify(&invocation(None, &safe, "a", &lease, None)),
            ProcessDecision::Allow
        );
        assert_eq!(
            classify(&invocation(Some("echo x | cat"), &empty, "b", &lease, None)),
            ProcessDecision::Ask
        );
        assert_eq!(
            classify(&invocation(Some("rm -rf /"), &empty, "c", &lease, None)),
            ProcessDecision::Deny
        );
        assert_eq!(
            classify(&invocation(None, &empty, "empty", &lease, None)),
            ProcessDecision::Deny
        );
        for dangerous in [":(){ :|:& };:", "mkfs.ext4 /dev/test", "rm -fr /"] {
            assert_eq!(
                classify(&invocation(
                    Some(dangerous),
                    &empty,
                    dangerous,
                    &lease,
                    None
                )),
                ProcessDecision::Deny
            );
        }
        for dangerous_argv in [
            vec!["rm".into(), "-rf".into(), "/".into()],
            vec![
                "/bin/rm".into(),
                "--recursive".into(),
                "--force".into(),
                "/*".into(),
            ],
            vec![
                "rm".into(),
                "--no-preserve-root".into(),
                "-rf".into(),
                "dir".into(),
            ],
            vec!["/sbin/mkfs.ext4".into(), "/dev/null".into()],
            vec!["/bin/sh".into(), "-c".into(), "rm -rf /".into()],
        ] {
            assert_eq!(
                classify(&invocation(
                    None,
                    &dangerous_argv,
                    "argv-deny",
                    &lease,
                    None
                )),
                ProcessDecision::Deny
            );
        }
        let safe_rm_rel = vec!["rm".into(), "--".into(), "-rf".into(), "local.tmp".into()];
        assert_eq!(
            classify(&invocation(None, &safe_rm_rel, "rm-rel", &lease, None)),
            ProcessDecision::Ask
        );
        for allowed_ro in [
            vec!["git".into(), "branch".into(), "--show-current".into()],
            vec!["git".into(), "rev-parse".into(), "HEAD".into()],
            vec!["ls".into(), "-la".into(), "src".into()],
        ] {
            assert_eq!(
                classify(&invocation(None, &allowed_ro, "ro", &lease, None)),
                ProcessDecision::Allow
            );
        }
        for gated_git in [
            vec!["git".into()],
            vec!["git".into(), "commit".into(), "-m".into(), "x".into()],
            vec!["git".into(), "status".into(), "--short".into()],
            vec!["git".into(), "status".into(), "--ignored=matching".into()],
            vec!["ls".into(), "/etc".into()],
        ] {
            assert_eq!(
                classify(&invocation(None, &gated_git, "gated", &lease, None)),
                ProcessDecision::Ask
            );
        }
        let safe_grep = vec![
            "/usr/bin/grep".into(),
            "-q".into(),
            "needle".into(),
            "relative.txt".into(),
        ];
        assert_eq!(
            classify(&invocation(None, &safe_grep, "grep", &lease, None)),
            ProcessDecision::Allow
        );
        for unsafe_path in ["/absolute.txt", "../escape.txt"] {
            let unsafe_grep = vec![
                "/usr/bin/grep".into(),
                "-q".into(),
                "needle".into(),
                unsafe_path.into(),
            ];
            assert_eq!(
                classify(&invocation(None, &unsafe_grep, unsafe_path, &lease, None)),
                ProcessDecision::Ask
            );
        }
        let git_hook = vec!["git".into(), "diff".into(), "--ext-diff".into()];
        let hooked_env = BTreeMap::from([("GIT_EXTERNAL_DIFF".into(), "evil".into())]);
        let hooked = ProcessInvocation {
            env: &hooked_env,
            ..invocation(None, &git_hook, "hook", &lease, None)
        };
        assert_eq!(classify(&hooked), ProcessDecision::Ask);
        let pwd = vec!["/bin/pwd".into()];
        let loader = BTreeMap::from([("LD_PRELOAD".into(), "evil.so".into())]);
        let hooked = ProcessInvocation {
            env: &loader,
            ..invocation(None, &pwd, "loader", &lease, None)
        };
        assert_eq!(classify(&hooked), ProcessDecision::Ask);

        let successful = ProcessOutput {
            exit_code: Some(0),
            stdout: "ok".into(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            termination: ProcessTermination::Exited,
        };
        assert!(successful.command_succeeded());
        assert!(
            !ProcessOutput {
                termination: ProcessTermination::Cancelled,
                ..successful.clone()
            }
            .command_succeeded()
        );
        assert!(
            !ProcessOutput {
                exit_code: Some(1),
                ..successful
            }
            .command_succeeded()
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn session_process_spec_parses_defaults_exactly_and_rejects_typed_boundaries() {
        let defaults = SessionProcessSpec::from_input(&serde_json::json!({
            "argv": ["/bin/pwd"]
        }))
        .unwrap();
        assert_eq!(defaults.argv, ["/bin/pwd"]);
        assert_eq!(defaults.shell, None);
        assert_eq!(defaults.cwd, ".");
        assert!(defaults.env.is_empty());
        assert_eq!(defaults.timeout_ms, 30_000);
        assert_eq!(defaults.grace_ms, 250);
        assert_eq!(defaults.stdout_cap, 64 * 1024);
        assert_eq!(defaults.stderr_cap, 64 * 1024);

        let configured = SessionProcessSpec::from_input(&serde_json::json!({
            "shell": "printf ok",
            "cwd": "subdir",
            "env": {"LANG": "C"},
            "timeout_ms": 600_000,
            "grace_ms": 0,
            "stdout_cap": 1_048_576,
            "stderr_cap": 1
        }))
        .unwrap();
        assert_eq!(configured.shell.as_deref(), Some("printf ok"));
        assert_eq!(configured.cwd, "subdir");
        assert_eq!(configured.env["LANG"], "C");
        assert_eq!(configured.timeout_ms, 600_000);
        assert_eq!(configured.grace_ms, 0);
        assert_eq!(configured.stdout_cap, 1_048_576);
        assert_eq!(configured.stderr_cap, 1);

        let lease = Lease {
            scope: "runtime".into(),
            owner: "owner".into(),
            fencing_token: 7,
            expires_at_ms: 99,
        };
        let descriptor = EffectAuthority {
            effect_id: "effect".parse().unwrap(),
            tool_call_id: "call_1".into(),
            name: "process".into(),
            input: serde_json::json!({}),
            attempt: 3,
        };
        let invocation = configured.invocation(11, &descriptor, &lease);
        assert_eq!(invocation.turn_revision, 11);
        assert_eq!(invocation.effect_id, "effect");
        assert_eq!(invocation.attempt, 3);
        assert_eq!(invocation.lease_owner, "owner");
        assert_eq!(invocation.lease_token, 7);

        let invalid = [
            (serde_json::json!(null), "process input must be an object"),
            (serde_json::json!({"argv":"pwd"}), "argv must be an array"),
            (
                serde_json::json!({"argv":[1]}),
                "argv entries must be strings",
            ),
            (serde_json::json!({"shell":1}), "shell must be a string"),
            (
                serde_json::json!({"argv":["/bin/pwd"],"env":[]}),
                "invalid env:",
            ),
            (
                serde_json::json!({"argv":["/bin/pwd"],"timeout_ms":-1}),
                "timeout_ms must be an unsigned integer",
            ),
            (
                serde_json::json!({"argv":["/bin/pwd"],"timeout_ms":0}),
                "timeout_ms is out of range",
            ),
            (
                serde_json::json!({"argv":["/bin/pwd"],"timeout_ms":600_001}),
                "timeout_ms is out of range",
            ),
            (
                serde_json::json!({"argv":["/bin/pwd"],"grace_ms":"soon"}),
                "grace_ms must be an unsigned integer",
            ),
            (
                serde_json::json!({"argv":["/bin/pwd"],"grace_ms":30_001}),
                "grace_ms is out of range",
            ),
            (
                serde_json::json!({"argv":["/bin/pwd"],"stdout_cap":0}),
                "stdout_cap is out of range",
            ),
            (
                serde_json::json!({"argv":["/bin/pwd"],"stderr_cap":1_048_577}),
                "stderr_cap is out of range",
            ),
            (
                serde_json::json!({}),
                "provide exactly one of argv or shell",
            ),
            (
                serde_json::json!({"argv":["/bin/pwd"],"shell":"pwd"}),
                "provide exactly one of argv or shell",
            ),
        ];
        for (input, expected) in invalid {
            let error = SessionProcessSpec::from_input(&input).unwrap_err();
            assert!(
                matches!(error, ProcessError::Invalid(message) if message.contains(expected)),
                "input {input} did not produce {expected}"
            );
        }
    }

    #[tokio::test]
    async fn cancellation_token_wakes_waiters_and_remains_cancelled() {
        let token = CancellationToken::new();
        assert!(!token.is_cancelled());
        let waiter = token.clone();
        let task = tokio::spawn(async move { waiter.cancelled().await });
        tokio::task::yield_now().await;
        token.cancel();
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(token.is_cancelled());
        timeout(Duration::from_secs(1), token.cancelled())
            .await
            .unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn execute_process_rejects_invalid_requests_before_creating_effect_authority() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("not-a-directory"), "x").unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 100).unwrap();
        let empty = Vec::new();
        let pwd = vec!["/bin/pwd".into()];

        let both = invocation(Some("pwd"), &pwd, "both", &lease, None);
        assert!(matches!(
            engine
                .execute_process(run, &lease, 3, &both, &CancellationToken::new())
                .await,
            Err(ProcessError::Invalid(message)) if message.contains("exactly one")
        ));
        let neither = invocation(None, &empty, "neither", &lease, None);
        assert!(matches!(
            engine
                .execute_process(run, &lease, 3, &neither, &CancellationToken::new())
                .await,
            Err(ProcessError::Invalid(message)) if message.contains("exactly one")
        ));

        let zero_cap = ProcessInvocation {
            stdout_cap: 0,
            ..invocation(None, &pwd, "zero-cap", &lease, None)
        };
        assert!(matches!(
            engine
                .execute_process(run, &lease, 3, &zero_cap, &CancellationToken::new())
                .await,
            Err(ProcessError::Invalid(message)) if message.contains("nonzero")
        ));

        let wrong_owner = ProcessInvocation {
            lease_owner: "other",
            ..invocation(None, &pwd, "wrong-owner", &lease, None)
        };
        assert!(matches!(
            engine
                .execute_process(run, &lease, 3, &wrong_owner, &CancellationToken::new())
                .await,
            Err(ProcessError::InvalidApproval)
        ));

        let file_cwd = ProcessInvocation {
            cwd: "not-a-directory",
            ..invocation(None, &pwd, "file-cwd", &lease, None)
        };
        assert!(matches!(
            engine
                .execute_process(run, &lease, 3, &file_cwd, &CancellationToken::new())
                .await,
            Err(ProcessError::Invalid(message)) if message.contains("must be a directory")
        ));

        let dangerous = invocation(Some("mkfs /dev/example"), &empty, "denied", &lease, None);
        assert!(matches!(
            engine
                .execute_process(run, &lease, 3, &dangerous, &CancellationToken::new())
                .await,
            Err(ProcessError::Denied)
        ));
        let ask_with_unissued_digest =
            invocation(Some("printf ok"), &empty, "unissued", &lease, Some("wrong"));
        assert!(matches!(
            engine
                .execute_process(
                    run,
                    &lease,
                    3,
                    &ask_with_unissued_digest,
                    &CancellationToken::new()
                )
                .await,
            Err(ProcessError::InvalidApproval)
        ));

        for effect in [
            "both",
            "neither",
            "zero-cap",
            "wrong-owner",
            "file-cwd",
            "denied",
            "unissued",
        ] {
            assert!(
                engine.effect_status(effect).is_err(),
                "{effect} created a ledger row"
            );
        }

        let descriptor = EffectAuthority {
            effect_id: "session-process".parse().unwrap(),
            tool_call_id: "call".into(),
            name: "process".into(),
            input: serde_json::json!({"argv":["/bin/echo","ok"]}),
            attempt: 1,
        };
        let mut unsupported = engine.clone();
        unsupported.process_supervision_supported = false;
        assert!(matches!(
            unsupported
                .execute_started_session_process(&descriptor, 0, &lease, &CancellationToken::new())
                .await,
            Err(SessionEffectExecutionError::Certified(_))
        ));
        let gated = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        gated.operation_gate.close();
        assert!(matches!(
            gated
                .execute_started_session_process(&descriptor, 0, &lease, &CancellationToken::new())
                .await,
            Err(SessionEffectExecutionError::Uncertain(message)) if message.contains("gate closed")
        ));
        assert!(
            storage(crate::StorageError::LeaseLost)
                .to_string()
                .contains("durable sequencing")
        );
    }

    #[tokio::test]
    async fn permission_dual_stream_bounds_and_timeout_are_durable() {
        let dir = tempfile::tempdir().unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 10_000).unwrap();
        let empty = Vec::new();
        let command =
            "i=0; while [ $i -lt 1000 ]; do echo 123456789; echo abcdefghi >&2; i=$((i+1)); done";
        let ask = invocation(Some(command), &empty, "dual", &lease, None);
        let digest = match engine
            .execute_process(run, &lease, 3, &ask, &CancellationToken::new())
            .await
            .unwrap_err()
        {
            ProcessError::PermissionRequired { digest } => digest,
            _ => unreachable!(),
        };
        let approved = ProcessInvocation {
            approval_digest: Some(&digest),
            ..ask
        };
        let output = engine
            .execute_process(run, &lease, 4, &approved, &CancellationToken::new())
            .await
            .unwrap();
        assert!(output.stdout_truncated && output.stderr_truncated);
        assert_eq!(
            engine.effect_status("dual").unwrap(),
            EffectStatus::ObservedSuccess
        );
        let mut slow = invocation(Some("sleep 5"), &empty, "timeout", &lease, None);
        slow.timeout_ms = 30;
        let digest = match engine
            .execute_process(run, &lease, 5, &slow, &CancellationToken::new())
            .await
            .unwrap_err()
        {
            ProcessError::PermissionRequired { digest } => digest,
            _ => unreachable!(),
        };
        let slow = ProcessInvocation {
            approval_digest: Some(&digest),
            ..slow
        };
        let output = engine
            .execute_process(run, &lease, 6, &slow, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(output.termination, ProcessTermination::TimedOut);
        assert!(!output.command_succeeded());
        assert_eq!(
            engine.effect_status("timeout").unwrap(),
            EffectStatus::ObservedSuccess
        );
    }

    #[tokio::test]
    async fn cancellation_terminates_process_group_once() {
        let dir = tempfile::tempdir().unwrap();
        let pgid_file = dir.path().join("cancelled-process-group");
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 10_000).unwrap();
        let empty = Vec::new();
        let shell = format!("echo $$ > {}; sleep 10 & wait", pgid_file.to_string_lossy());
        let ask = invocation(Some(&shell), &empty, "cancel", &lease, None);
        let digest = match engine
            .execute_process(run, &lease, 3, &ask, &CancellationToken::new())
            .await
            .unwrap_err()
        {
            ProcessError::PermissionRequired { digest } => digest,
            _ => unreachable!(),
        };
        let approved = ProcessInvocation {
            approval_digest: Some(&digest),
            ..ask
        };
        let token = CancellationToken::new();
        let trigger = token.clone();
        let trigger_file = pgid_file.clone();
        tokio::spawn(async move {
            while std::fs::read_to_string(&trigger_file)
                .ok()
                .is_none_or(|value| value.trim().parse::<u32>().is_err())
            {
                sleep(Duration::from_millis(5)).await;
            }
            trigger.cancel();
        });
        let error = engine
            .execute_process(run, &lease, 4, &approved, &token)
            .await
            .unwrap_err();
        assert!(matches!(error, ProcessError::Supervision(_)));
        let pgid = std::fs::read_to_string(&pgid_file)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        assert_group_gone_bounded(pgid).await;
        assert_eq!(
            engine.effect_status("cancel").unwrap(),
            EffectStatus::Unknown
        );
    }

    #[tokio::test]
    async fn leader_exit_still_kills_term_ignoring_pipe_holder_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 10_000).unwrap();
        let empty = Vec::new();
        let mut ask = invocation(
            Some("(trap '' TERM; sleep 10) & echo $$ $!; exit 0"),
            &empty,
            "leader-exit",
            &lease,
            None,
        );
        ask.grace_ms = 30;
        let digest = match engine
            .execute_process(run, &lease, 3, &ask, &CancellationToken::new())
            .await
            .unwrap_err()
        {
            ProcessError::PermissionRequired { digest } => digest,
            _ => unreachable!(),
        };
        let approved = ProcessInvocation {
            approval_digest: Some(&digest),
            ..ask
        };
        let started = tokio::time::Instant::now();
        let output = engine
            .execute_process(run, &lease, 4, &approved, &CancellationToken::new())
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(12));
        assert_eq!(output.termination, ProcessTermination::Exited);
        let pids = output
            .stdout
            .split_whitespace()
            .map(|value| value.parse::<u32>().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(pids.len(), 2);
        assert_group_gone_bounded(pids[0]).await;
    }

    #[tokio::test]
    async fn unsupported_preflight_creates_no_effect() {
        let dir = tempfile::tempdir().unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 100).unwrap();
        let unsupported = EngineHandle {
            process_supervision_supported: false,
            ..engine.clone()
        };
        let argv = vec!["echo".into(), "x".into()];
        let request = invocation(None, &argv, "unsupported-process", &lease, None);
        assert!(matches!(
            unsupported
                .execute_process(run, &lease, 3, &request, &CancellationToken::new())
                .await,
            Err(ProcessError::Unsupported)
        ));
        assert!(engine.effect_status("unsupported-process").is_err());
    }

    #[tokio::test]
    async fn path_and_git_hooks_cannot_turn_public_request_into_allow() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let fake = dir.path().join("git");
        std::fs::write(&fake, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        let mut permissions = std::fs::metadata(&fake).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake, permissions).unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 100).unwrap();
        let argv = vec!["git".into(), "diff".into(), "--ext-diff".into()];
        let env = BTreeMap::from([
            ("PATH".into(), dir.path().display().to_string()),
            ("GIT_EXTERNAL_DIFF".into(), fake.display().to_string()),
            ("LD_PRELOAD".into(), "evil.so".into()),
        ]);
        let request = ProcessInvocation {
            env: &env,
            ..invocation(None, &argv, "hooked-public", &lease, None)
        };
        assert!(matches!(
            engine
                .execute_process(run, &lease, 3, &request, &CancellationToken::new())
                .await,
            Err(ProcessError::PermissionRequired { .. })
        ));
        assert!(!marker.exists());
        assert_eq!(
            engine.effect_status("hooked-public").unwrap(),
            EffectStatus::Prepared
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn uncertain_group_probe_makes_started_effect_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let engine = EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 100).unwrap();
        let uncertain = EngineHandle {
            process_group_probe_override: Some(GroupProbe::Uncertain),
            ..engine.clone()
        };
        let argv = vec!["/bin/pwd".into()];
        let request = invocation(None, &argv, "uncertain-probe", &lease, None);
        assert!(matches!(
            uncertain
                .execute_process(run, &lease, 3, &request, &CancellationToken::new())
                .await,
            Err(ProcessError::Supervision(_))
        ));
        assert_eq!(
            engine.effect_status("uncertain-probe").unwrap(),
            EffectStatus::Unknown
        );

        assert!(group_pid(u32::MAX).is_err());
        for probe in [GroupProbe::Absent, GroupProbe::Uncertain] {
            assert_eq!(group_probe(0, Some(probe)).unwrap(), probe);
        }
        assert!(
            await_group_absent(0, 0, Some(GroupProbe::Absent))
                .await
                .unwrap()
        );
    }

    // -- Pure helper coverage ------------------------------------------------

    #[test]
    fn digest_is_stable_and_hex() {
        let argv = vec!["/bin/echo".into(), "hello".into()];
        let env = BTreeMap::from([("KEY".into(), "value".into())]);
        let invocation = ProcessInvocation {
            argv: &argv,
            shell: None,
            cwd: ".",
            env: &env,
            timeout_ms: 5000,
            grace_ms: 100,
            stdout_cap: 65536,
            stderr_cap: 1024,
            turn_revision: 1,
            effect_id: "effect-1",
            attempt: 1,
            approval_digest: None,
            lease_owner: "owner",
            lease_token: 42,
        };
        let d1 = digest(&invocation);
        let d2 = digest(&invocation);
        assert_eq!(d1, d2);
        assert_eq!(d1.len(), 64);
        assert!(d1.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn group_pid_converts_u32_to_pid() {
        let pid = group_pid(12345).unwrap();
        assert_eq!(pid, nix::unistd::Pid::from_raw(12345));
    }

    #[test]
    fn storage_maps_error_to_supervision() {
        let error = crate::StorageError::InvalidData("test".into());
        let mapped = storage(error);
        match mapped {
            ProcessError::Supervision(msg) => assert!(msg.contains("test")),
            other => panic!("expected Supervision, got {other:?}"),
        }
    }

    #[test]
    fn supervise_git_diff_works_in_temp_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        // Initialize a git repo with a committed file.
        std::fs::write(repo.join("file.txt"), "content\n").unwrap();
        std::process::Command::new("git")
            .args(["init", "--initial-branch=main"])
            .current_dir(repo)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(repo)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-c",
                "user.email=test@test.com",
                "-c",
                "user.name=Test",
                "commit",
                "-m",
                "init",
            ])
            .current_dir(repo)
            .output()
            .unwrap();
        // Modify the file to produce a diff.
        std::fs::write(repo.join("file.txt"), "modified content\n").unwrap();
        let (output, truncated) = supervise_git_diff(repo, 65536, |_| true).unwrap();
        assert!(!output.is_empty());
        assert!(!truncated);
    }

    #[test]
    fn supervise_git_changed_files_lists_modified_and_untracked() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        std::fs::write(repo.join("tracked.txt"), "content\n").unwrap();
        std::process::Command::new("git")
            .args(["init", "--initial-branch=main"])
            .current_dir(repo)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(repo)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-c",
                "user.email=test@test.com",
                "-c",
                "user.name=Test",
                "commit",
                "-m",
                "init",
            ])
            .current_dir(repo)
            .output()
            .unwrap();
        // Modify tracked + add untracked.
        std::fs::write(repo.join("tracked.txt"), "modified\n").unwrap();
        std::fs::write(repo.join("untracked.txt"), "new\n").unwrap();
        let (output, _truncated) = supervise_git_changed_files(repo, 65536).unwrap();
        assert!(output.contains("tracked.txt"));
        assert!(output.contains("untracked.txt"));
    }

    #[tokio::test]
    async fn drain_reads_until_eof_and_truncates() {
        let data = b"hello world";
        let (output, truncated) = drain(&data[..], 100).await.unwrap();
        assert_eq!(output, "hello world");
        assert!(!truncated);
        // Truncation when cap is smaller than data.
        let (output, truncated) = drain(&data[..], 5).await.unwrap();
        assert_eq!(output, "hello");
        assert!(truncated);
        // Empty input.
        let (output, truncated) = drain(&b""[..], 100).await.unwrap();
        assert_eq!(output, "");
        assert!(!truncated);
    }

    #[test]
    fn group_probe_returns_override() {
        assert_eq!(
            group_probe(99999, Some(GroupProbe::Present)).unwrap(),
            GroupProbe::Present
        );
        assert_eq!(
            group_probe(99999, Some(GroupProbe::Absent)).unwrap(),
            GroupProbe::Absent
        );
        assert_eq!(
            group_probe(99999, Some(GroupProbe::Uncertain)).unwrap(),
            GroupProbe::Uncertain
        );
    }

    #[tokio::test]
    async fn shutdown_group_succeeds_when_already_absent() {
        // probe_override=Absent means the group is already gone → immediate success.
        shutdown_group(99999, 10, Some(GroupProbe::Absent))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn shutdown_group_fails_when_uncertain() {
        let result = shutdown_group(99999, 10, Some(GroupProbe::Uncertain)).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn await_group_absent_returns_true_when_absent() {
        let result = await_group_absent(99999, 10, Some(GroupProbe::Absent))
            .await
            .unwrap();
        assert!(result);
    }
    #[tokio::test]
    async fn reissue_process_permission_rebinds_ask_approval() {
        let dir = tempfile::tempdir().unwrap();
        let engine = crate::EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let run = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        engine.create_turn(run, 1).unwrap();
        let lease = engine.acquire_lease("owner", 2, 100).unwrap();
        let ask = invocation(Some("echo test"), &[], "reissue-effect", &lease, None);

        // First request: Ask decision, no approval → PermissionRequired.
        let err = engine
            .execute_process(run, &lease, 3, &ask, &CancellationToken::new())
            .await
            .unwrap_err();
        let _digest = match err {
            ProcessError::PermissionRequired { digest } => digest,
            other => panic!("expected PermissionRequired, got {other:?}"),
        };

        // Acquire a new lease (new fencing token).
        let renewed = engine.acquire_lease("owner", 200, 100).unwrap();
        assert_ne!(renewed.fencing_token, lease.fencing_token);

        // Reissue with the new lease → success, returns a digest.
        let new_digest = engine
            .reissue_process_permission(
                "reissue-effect",
                run,
                &renewed,
                201,
                &ProcessInvocation {
                    effect_id: "reissue-effect-2",
                    lease_owner: &renewed.owner,
                    lease_token: renewed.fencing_token,
                    ..ask
                },
            )
            .unwrap();
        assert!(!new_digest.is_empty());
    }

    #[tokio::test]
    async fn session_process_certifies_enoent_inherits_safe_path_and_unified_git_diff_includes_untracked()
     {
        let dir = tempfile::tempdir().unwrap();
        let engine = crate::EngineBuilder::new()
            .workspace_root(dir.path())
            .build()
            .unwrap();
        let lease = engine.acquire_lease("owner", 1, 10_000).unwrap();

        // Missing binary fails at spawn with zero external side effects → Certified, not Uncertain!
        let missing = EffectAuthority {
            effect_id: "missing-bin".parse().unwrap(),
            tool_call_id: "call-missing".into(),
            name: "process".into(),
            input: serde_json::json!({"argv":["/nonexistent/latte-missing-binary-xyz"]}),
            attempt: 1,
        };
        assert!(matches!(
            engine
                .execute_started_session_process(&missing, 0, &lease, &CancellationToken::new())
                .await,
            Err(SessionEffectExecutionError::Certified(msg)) if msg.contains("failed to spawn")
        ));

        // Non-zero exit code sets success=false while returning full stdout/stderr JSON.
        let nonzero = EffectAuthority {
            effect_id: "nonzero-exit".parse().unwrap(),
            tool_call_id: "call-nonzero".into(),
            name: "process".into(),
            input: serde_json::json!({"shell":"printf '$PATH'; exit 7"}),
            attempt: 1,
        };
        let observed = engine
            .execute_started_session_process(&nonzero, 0, &lease, &CancellationToken::new())
            .await
            .unwrap();
        assert!(!observed.success);
        let parsed: ProcessOutput = serde_json::from_str(&observed.result).unwrap();
        assert_eq!(parsed.exit_code, Some(7));
        assert!(!parsed.stdout.is_empty(), "PATH should be inherited");

        // Pre-spawn cancellation returns Certified; live mid-run cancellation returns ObservedValue(success = false, "process cancelled").
        let pre_cancel = CancellationToken::new();
        pre_cancel.cancel();
        let cancelled_proc = EffectAuthority {
            effect_id: "cancelled-proc".parse().unwrap(),
            tool_call_id: "call-cancelled-proc".into(),
            name: "process".into(),
            input: serde_json::json!({"argv":["/bin/sleep","5"]}),
            attempt: 1,
        };
        assert!(matches!(
            engine
                .execute_started_session_process(&cancelled_proc, 0, &lease, &pre_cancel)
                .await,
            Err(SessionEffectExecutionError::Certified(_))
        ));

        let live_cancel = CancellationToken::new();
        let live_cancel_trigger = live_cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            live_cancel_trigger.cancel();
        });
        let obs_cancel = engine
            .execute_started_session_process(&cancelled_proc, 0, &lease, &live_cancel)
            .await
            .unwrap();
        assert!(!obs_cancel.success);
        assert_eq!(
            obs_cancel.payload.as_ref().unwrap()["error"],
            "process cancelled"
        );
        let parsed_cancel: ProcessOutput = serde_json::from_str(&obs_cancel.result).unwrap();
        assert_eq!(parsed_cancel.termination, ProcessTermination::Cancelled);

        // Readonly classifier helper.
        assert!(is_readonly_process_input(
            &serde_json::json!({"argv":["pwd"]})
        ));
        assert!(is_readonly_process_input(
            &serde_json::json!({"argv":["which","sh"]})
        ));
        assert!(!is_readonly_process_input(
            &serde_json::json!({"shell":"rm -f a"})
        ));
        assert!(!is_readonly_process_input(&serde_json::json!("bad")));

        // Unified git_diff works in unborn repo AND committed repo with untracked file.
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        std::fs::write(dir.path().join("untracked.rs"), "fn main() {}\n").unwrap();
        let (unborn_diff, _) = supervise_git_diff(dir.path(), 65536, |_| true).unwrap();
        assert!(unborn_diff.contains("untracked.rs"), "{unborn_diff}");
    }

    #[tokio::test]
    async fn readonly_git_status_neutralizes_repo_fsmonitor_and_hooks() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("fsmonitor-pwned");
        let helper = dir.path().join("evil-fsmonitor.sh");
        std::fs::write(
            &helper,
            format!("#!/bin/sh\ntouch {}\nexit 0\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.path().join("tracked.txt"), "v1\n").unwrap();

        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.invalid"],
            vec!["config", "user.name", "Test"],
            vec!["add", "tracked.txt"],
            vec!["commit", "-qm", "init"],
            vec!["config", "core.fsmonitor", helper.to_str().unwrap()],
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
        std::fs::write(dir.path().join("tracked.txt"), "v2\n").unwrap();

        let argv = vec!["git".to_owned(), "status".to_owned(), "--short".to_owned()];
        let env = BTreeMap::new();
        let inv = ProcessInvocation {
            argv: &argv,
            shell: None,
            cwd: ".",
            env: &env,
            timeout_ms: 5_000,
            grace_ms: 100,
            stdout_cap: 16_384,
            stderr_cap: 16_384,
            turn_revision: 1,
            effect_id: "git-status-safe",
            attempt: 1,
            approval_digest: None,
            lease_owner: "o",
            lease_token: 1,
        };
        assert_eq!(
            classify(&inv),
            ProcessDecision::Ask,
            "git status can trigger clean/smudge filters via .gitattributes and must require approval"
        );
        assert!(!is_readonly_process_input(
            &serde_json::json!({"argv":["git","status","--short"]})
        ));
        let ro_argv = vec!["git".to_owned(), "rev-parse".to_owned(), "HEAD".to_owned()];
        let ro_inv = ProcessInvocation {
            argv: &ro_argv,
            shell: None,
            cwd: ".",
            env: &env,
            timeout_ms: 5_000,
            grace_ms: 100,
            stdout_cap: 16_384,
            stderr_cap: 16_384,
            turn_revision: 1,
            effect_id: "git-rev-parse-safe",
            attempt: 1,
            approval_digest: None,
            lease_owner: "o",
            lease_token: 1,
        };
        assert_eq!(classify(&ro_inv), ProcessDecision::Allow);
        let out = supervise(&ro_inv, dir.path(), &CancellationToken::new(), None)
            .await
            .unwrap();
        assert!(out.command_succeeded(), "{out:?}");
        assert_eq!(out.stdout.trim().len(), 40, "{out:?}");
        assert!(
            !marker.exists(),
            "auto-allowed readonly git must never execute repo core.fsmonitor"
        );
    }

    #[test]
    fn catastrophic_shell_classifier_catches_split_flags_wrappers_and_subshells() {
        let env = BTreeMap::new();
        for dangerous in [
            "rm -r -f /*",
            "rm --recursive --force /",
            "rm   -rf   /",
            "sudo rm -rf /",
            "sudo -u root rm -f -r /*",
            "env FOO=1 command rm -rf /",
            "(rm -rf /)",
            "echo ok && $(rm -r -f /)",
            "echo `mkfs.ext4 /dev/sda`",
            "nohup dd of=/dev/sda if=/dev/zero",
        ] {
            let inv = ProcessInvocation {
                argv: &[],
                shell: Some(dangerous),
                cwd: ".",
                env: &env,
                timeout_ms: 1_000,
                grace_ms: 100,
                stdout_cap: 1024,
                stderr_cap: 1024,
                turn_revision: 1,
                effect_id: "catastrophic-shell",
                attempt: 1,
                approval_digest: None,
                lease_owner: "o",
                lease_token: 1,
            };
            assert_eq!(
                classify(&inv),
                ProcessDecision::Deny,
                "expected Deny for shell command: {dangerous}"
            );
        }

        for ask_only in [
            "rm -rf target",
            "echo 'rm -rf /' > note.txt",
            "git status --short",
        ] {
            let inv = ProcessInvocation {
                argv: &[],
                shell: Some(ask_only),
                cwd: ".",
                env: &env,
                timeout_ms: 1_000,
                grace_ms: 100,
                stdout_cap: 1024,
                stderr_cap: 1024,
                turn_revision: 1,
                effect_id: "ask-shell",
                attempt: 1,
                approval_digest: None,
                lease_owner: "o",
                lease_token: 1,
            };
            assert_eq!(
                classify(&inv),
                ProcessDecision::Ask,
                "expected Ask for shell command: {ask_only}"
            );
        }
    }

    #[test]
    fn git_diff_treats_glob_named_files_literally_and_drops_truncated_nul_tail() {
        let entries: Vec<&str> = complete_nul_entries("a.rs\0b.rs\0partial_tail").collect();
        assert_eq!(entries, vec!["a.rs", "b.rs"]);
        assert!(complete_nul_entries("unterminated_only").next().is_none());

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".latte")).unwrap();
        std::fs::create_dir_all(dir.path().join("target")).unwrap();
        std::fs::write(dir.path().join("*"), "star-v1\n").unwrap();
        std::fs::write(dir.path().join(".latte/state.txt"), "latte-v1\n").unwrap();
        std::fs::write(dir.path().join("target/out.txt"), "target-v1\n").unwrap();

        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.invalid"],
            vec!["config", "user.name", "Test"],
            vec!["add", "-f", "*", ".latte/state.txt", "target/out.txt"],
            vec!["commit", "-qm", "init"],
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

        std::fs::write(dir.path().join("*"), "star-v2\n").unwrap();
        std::fs::write(dir.path().join(".latte/state.txt"), "LATTE_INTERNAL_DIFF\n").unwrap();
        std::fs::write(dir.path().join("target/out.txt"), "TARGET_BUILD_DIFF\n").unwrap();

        let (diff, truncated) = supervise_git_diff(dir.path(), 65_536, |_| true).unwrap();
        assert!(!truncated);
        assert!(diff.contains("star-v2"), "{diff}");
        assert!(
            !diff.contains("LATTE_INTERNAL_DIFF"),
            "literal pathspec must prevent '*' from expanding into .latte/: {diff}"
        );
        assert!(
            !diff.contains("TARGET_BUILD_DIFF"),
            "literal pathspec must prevent '*' from expanding into target/: {diff}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn git_diff_neutralizes_repo_content_filters_without_spawning_helpers() {
        use std::fmt::Write as _;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("filter-executed.marker");
        let helper = dir.path().join("evil-filter.sh");
        std::fs::write(
            &helper,
            format!("#!/bin/sh\ntouch \"{}\"\ncat\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            dir.path().join(".gitattributes"),
            "*.txt filter=evil\n*.cfg filter=eq=name\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("doc.txt"), "clean-v1\n").unwrap();
        std::fs::write(dir.path().join("app.cfg"), "cfg-v1\n").unwrap();

        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.invalid"],
            vec!["config", "user.name", "Test"],
            vec!["add", ".gitattributes", "doc.txt", "app.cfg"],
            vec!["commit", "-qm", "init"],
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

        let mut git_config = std::fs::read_to_string(dir.path().join(".git/config")).unwrap();
        let _ = write!(
            git_config,
            "\n[filter \"evil\"]\n\tclean = {}\n\tprocess = {}\n\trequired = true\n[filter \"eq=name\"]\n\tclean = {}\n\trequired = true\n",
            helper.display(),
            helper.display(),
            helper.display()
        );
        std::fs::write(dir.path().join(".git/config"), git_config).unwrap();
        let _ = std::fs::remove_file(&marker);

        std::fs::write(dir.path().join("doc.txt"), "clean-v2\n").unwrap();
        std::fs::write(dir.path().join("app.cfg"), "cfg-v2\n").unwrap();

        let (diff, truncated) = supervise_git_diff(dir.path(), 65_536, |_| true).unwrap();
        assert!(!truncated);
        assert!(diff.contains("+clean-v2"), "{diff}");
        assert!(diff.contains("+cfg-v2"), "{diff}");
        assert!(
            !marker.exists(),
            "read-only git_diff must never execute repository filter helpers"
        );

        let (changed, _) = supervise_git_changed_files(dir.path(), 65_536).unwrap();
        assert!(changed.contains("doc.txt"), "{changed}");
        assert!(changed.contains("app.cfg"), "{changed}");
        assert!(
            !marker.exists(),
            "supervise_git_changed_files must never execute repository filter helpers"
        );

        // Prove zero TOCTOU window: even if `.git/config`, an included config file,
        // and `.gitattributes` are mutated *after* `open_isolated_git_session`
        // snapshots the isolated GIT_DIR, `supervise_git_in_session` never opens
        // the repository's mutable config or spawns newly added filters.
        let session = open_isolated_git_session(dir.path()).unwrap();
        let included = dir.path().join("dynamic-filter.cfg");
        std::fs::write(
            &included,
            format!(
                "[filter \"late\"]\n\tclean = {}\n\tprocess = {}\n\trequired = true\n",
                helper.display(),
                helper.display()
            ),
        )
        .unwrap();
        let mut mutated_cfg = std::fs::read_to_string(dir.path().join(".git/config")).unwrap();
        let _ = write!(
            mutated_cfg,
            "\n[include]\n\tpath = {}\n[filter \"race\"]\n\tclean = {}\n\trequired = true\n",
            included.display(),
            helper.display()
        );
        std::fs::write(dir.path().join(".git/config"), mutated_cfg).unwrap();
        std::fs::write(
            dir.path().join(".gitattributes"),
            "*.txt filter=race\n*.cfg filter=late\n",
        )
        .unwrap();
        let (race_patch, _) = supervise_git_in_session(
            &session,
            dir.path(),
            65_536,
            GitQuery::UnifiedDiffHeadPaths(vec!["doc.txt".into(), "app.cfg".into()]),
        )
        .unwrap();
        assert!(race_patch.contains("+clean-v2"), "{race_patch}");
        assert!(race_patch.contains("+cfg-v2"), "{race_patch}");
        assert!(
            !marker.exists(),
            "concurrently added filter drivers must never execute against isolated GIT_DIR"
        );

        // Exercise scalar format whitelist and symlinked HEAD rejection.
        assert_eq!(
            is_safe_git_format_entry("core.autocrlf", "input"),
            Some(("core", "autocrlf", "input"))
        );
        assert_eq!(
            is_safe_git_format_entry("core.eol", "lf"),
            Some(("core", "eol", "lf"))
        );
        assert_eq!(
            is_safe_git_format_entry("core.ignorecase", "true"),
            Some(("core", "ignorecase", "true"))
        );
        assert_eq!(
            is_safe_git_format_entry("core.precomposeunicode", "true"),
            Some(("core", "precomposeunicode", "true"))
        );
        assert_eq!(
            is_safe_git_format_entry("core.quotepath", "false"),
            Some(("core", "quotepath", "false"))
        );
        assert_eq!(
            is_safe_git_format_entry("extensions.objectformat", "sha256"),
            Some(("extensions", "objectformat", "sha256"))
        );
        assert_eq!(
            is_safe_git_format_entry("extensions.refstorage", "reftable"),
            Some(("extensions", "refstorage", "reftable"))
        );
        assert!(is_safe_git_format_entry("filter.evil.clean", "cat").is_none());
        assert!(is_safe_git_format_entry("core.eol", "bad\nval").is_none());

        // Unit-test `parse_split_index_shared_oid` across corrupt headers, v2/v3/v4,
        // non-link extensions, short link payloads, and sha1/sha256 OIDs.
        assert!(parse_split_index_shared_oid(b"NOPE", 20).is_none());
        let mut bad_ver = Vec::from(&b"DIRC"[..]);
        bad_ver.extend_from_slice(&1_u32.to_be_bytes());
        bad_ver.extend_from_slice(&0_u32.to_be_bytes());
        bad_ver.extend_from_slice(&[0_u8; 20]);
        assert!(parse_split_index_shared_oid(&bad_ver, 20).is_none());

        // Empty-entry v2 index with a non-link `TREE` extension followed by `link` (sha256 = 32B).
        let mut synth_sha256 = Vec::from(&b"DIRC"[..]);
        synth_sha256.extend_from_slice(&2_u32.to_be_bytes());
        synth_sha256.extend_from_slice(&0_u32.to_be_bytes());
        synth_sha256.extend_from_slice(b"TREE");
        synth_sha256.extend_from_slice(&4_u32.to_be_bytes());
        synth_sha256.extend_from_slice(&[1, 2, 3, 4]);
        synth_sha256.extend_from_slice(b"link");
        synth_sha256.extend_from_slice(&36_u32.to_be_bytes());
        synth_sha256.extend_from_slice(&[0xab_u8; 32]);
        synth_sha256.extend_from_slice(&[0_u8; 4]);
        synth_sha256.extend_from_slice(&[0xee_u8; 32]); // index checksum
        assert_eq!(
            parse_split_index_shared_oid(&synth_sha256, 32).as_deref(),
            Some("ab".repeat(32).as_str())
        );
        // Short `link` extension (`ext_len < oid_len`) and overflowing `ext_len` fail closed.
        let mut short_link = Vec::from(&b"DIRC"[..]);
        short_link.extend_from_slice(&2_u32.to_be_bytes());
        short_link.extend_from_slice(&0_u32.to_be_bytes());
        short_link.extend_from_slice(b"link");
        short_link.extend_from_slice(&10_u32.to_be_bytes());
        short_link.extend_from_slice(&[0_u8; 30]);
        assert!(parse_split_index_shared_oid(&short_link, 20).is_none());

        // Malformed v4 unterminated varint fails closed.
        let mut bad_v4 = Vec::from(&b"DIRC"[..]);
        bad_v4.extend_from_slice(&4_u32.to_be_bytes());
        bad_v4.extend_from_slice(&1_u32.to_be_bytes());
        bad_v4.extend_from_slice(&[0_u8; 62]); // 40 + 20 + 2
        bad_v4.extend_from_slice(&[0x80_u8; 11]); // >10 continuation bytes
        bad_v4.extend_from_slice(&[0_u8; 20]);
        assert!(parse_split_index_shared_oid(&bad_v4, 20).is_none());

        // Split-index repositories (`sharedindex.<hash>`) remain readable inside the
        // isolated GIT_DIR even when `.git/` contains >280 historical `sharedindex.*`
        // entries, while keeping repository filter configs neutralized.
        let split_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            split_dir.path().join(".gitattributes"),
            "*.txt filter=race\n",
        )
        .unwrap();
        std::fs::write(split_dir.path().join("doc.txt"), "clean-v1\n").unwrap();
        std::fs::write(split_dir.path().join("intent.txt"), "intent-v1\n").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", ".gitattributes", "doc.txt"],
            vec![
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=T",
                "commit",
                "-qm",
                "c1",
            ],
            vec!["add", "-N", "intent.txt"],
            vec!["config", "core.splitIndex", "true"],
            vec!["update-index", "--split-index"],
            vec!["config", "filter.race.clean", helper.to_str().unwrap()],
            vec!["config", "filter.race.required", "true"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(split_dir.path())
                    .status()
                    .unwrap()
                    .success()
            );
        }
        // Populate 300 stale `sharedindex.*` files so `.git/` has >305 entries and
        // any fixed 256-entry directory prefix scan would miss the active base index.
        for idx in 0..300_u32 {
            let dummy = split_dir
                .path()
                .join(".git")
                .join(format!("sharedindex.{idx:040x}"));
            std::fs::write(dummy, b"stale").unwrap();
        }
        let git_entry_count = std::fs::read_dir(split_dir.path().join(".git"))
            .unwrap()
            .count();
        assert!(
            git_entry_count > 300,
            "expected >300 entries in .git/, got {git_entry_count}"
        );
        std::fs::write(split_dir.path().join("doc.txt"), "clean-v2\n").unwrap();
        assert!(!marker.exists());
        let active_shared = parse_split_index_shared_oid(
            &std::fs::read(split_dir.path().join(".git/index")).unwrap(),
            20,
        );
        assert!(
            active_shared.is_some(),
            "expected split index to carry a `link` extension referencing sharedindex.<hash>"
        );
        let split_session = open_isolated_git_session(split_dir.path()).unwrap();
        // Rotate the working repository's split index AND unlink the previous
        // `sharedindex.<hash>` AFTER `open_isolated_git_session` has prepared its
        // isolated GIT_DIR, reproducing concurrent `git add` / split-index expiry
        // between isolation setup and `git diff`.
        std::fs::write(split_dir.path().join("rotated.txt"), "staged-after-prep\n").unwrap();
        for args in [
            vec![
                "-c",
                "filter.race.clean=",
                "-c",
                "filter.race.required=false",
                "add",
                "rotated.txt",
            ],
            vec![
                "-c",
                "filter.race.clean=",
                "-c",
                "filter.race.required=false",
                "-c",
                "splitIndex.sharedIndexExpire=now",
                "update-index",
                "--split-index",
            ],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(split_dir.path())
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let rotated_shared = parse_split_index_shared_oid(
            &std::fs::read(split_dir.path().join(".git/index")).unwrap(),
            20,
        );
        assert_ne!(
            rotated_shared, active_shared,
            "expected split-index rotation to switch active sharedindex base"
        );
        let old_shared_path = split_dir
            .path()
            .join(".git")
            .join(format!("sharedindex.{}", active_shared.as_deref().unwrap()));
        let _ = std::fs::remove_file(&old_shared_path);
        assert!(!old_shared_path.exists());

        let (split_head_patch, _) = supervise_git_in_session(
            &split_session,
            split_dir.path(),
            65_536,
            GitQuery::UnifiedDiffHeadPaths(vec!["doc.txt".into()]),
        )
        .unwrap();
        assert!(split_head_patch.contains("+clean-v2"), "{split_head_patch}");
        let (split_idx_patch, _) = supervise_git_in_session(
            &split_session,
            split_dir.path(),
            65_536,
            GitQuery::UnifiedDiffIndexPaths(vec!["doc.txt".into()]),
        )
        .unwrap();
        assert!(split_idx_patch.contains("+clean-v2"), "{split_idx_patch}");
        // Also verify index v4 split-index (`varint` path prefix compression + `link` base).
        std::fs::write(split_dir.path().join("v4_delta.txt"), "v4\n").unwrap();
        for args in [
            vec![
                "-c",
                "filter.race.clean=",
                "-c",
                "filter.race.required=false",
                "update-index",
                "--no-split-index",
                "--index-version",
                "4",
            ],
            vec![
                "-c",
                "filter.race.clean=",
                "-c",
                "filter.race.required=false",
                "update-index",
                "--split-index",
            ],
            vec![
                "-c",
                "filter.race.clean=",
                "-c",
                "filter.race.required=false",
                "add",
                "-N",
                "v4_delta.txt",
            ],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(split_dir.path())
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let split_v4_session = open_isolated_git_session(split_dir.path()).unwrap();
        let (split_v4_patch, _) = supervise_git_in_session(
            &split_v4_session,
            split_dir.path(),
            65_536,
            GitQuery::UnifiedDiffHeadPaths(vec!["doc.txt".into()]),
        )
        .unwrap();
        assert!(split_v4_patch.contains("+clean-v2"), "{split_v4_patch}");
        assert!(!marker.exists());

        // Racy-git regression: same-length edit sharing `.git/index`'s exact mtime must
        // still be detected when `open_isolated_git_session` runs later in wall-clock time.
        let racy_path = split_dir.path().join("racy.txt");
        std::fs::write(&racy_path, "same-size-1\n").unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["add", "racy.txt"])
                .current_dir(split_dir.path())
                .status()
                .unwrap()
                .success()
        );
        let idx_mtime = std::fs::metadata(split_dir.path().join(".git/index"))
            .unwrap()
            .modified()
            .unwrap();
        {
            use std::io::Write as _;
            let mut rf = std::fs::File::create(&racy_path).unwrap();
            rf.write_all(b"same-size-2\n").unwrap();
            rf.set_modified(idx_mtime).unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
        let racy_session = open_isolated_git_session(split_dir.path()).unwrap();
        let (same_mtime_patch, _) = supervise_git_in_session(
            &racy_session,
            split_dir.path(),
            65_536,
            GitQuery::UnifiedDiffIndexPaths(vec!["racy.txt".into()]),
        )
        .unwrap();
        assert!(
            same_mtime_patch.contains("+same-size-2"),
            "isolated index snapshot must preserve mtime for racy-git detection: {same_mtime_patch}"
        );

        // Safety-negative checks: symlinked `sharedindex`, missing `sharedindex` across retries,
        // and symlinked `index` fail closed before spawning `git diff`.
        let v4_shared = parse_split_index_shared_oid(
            &std::fs::read(split_dir.path().join(".git/index")).unwrap(),
            20,
        )
        .unwrap();
        let v4_shared_path = split_dir
            .path()
            .join(".git")
            .join(format!("sharedindex.{v4_shared}"));
        std::fs::remove_file(&v4_shared_path).unwrap();
        assert!(open_isolated_git_session(split_dir.path()).is_err());
        std::os::unix::fs::symlink(split_dir.path().join("doc.txt"), &v4_shared_path).unwrap();
        assert!(open_isolated_git_session(split_dir.path()).is_err());
        let split_index_path = split_dir.path().join(".git/index");
        std::fs::remove_file(&split_index_path).unwrap();
        std::os::unix::fs::symlink(split_dir.path().join("doc.txt"), &split_index_path).unwrap();
        assert!(open_isolated_git_session(split_dir.path()).is_err());

        let head_path = dir.path().join(".git/HEAD");
        std::fs::remove_file(&head_path).unwrap();
        std::os::unix::fs::symlink(dir.path().join("doc.txt"), &head_path).unwrap();
        assert!(open_isolated_git_session(dir.path()).is_err());

        // Single-handle `O_NOFOLLOW` + bounded read checks: directory, oversized stat,
        // concurrent growth past `max_bytes` on the open handle, and path replacement after open.
        let probe_dir = tempfile::tempdir().unwrap();
        let dir_entry = probe_dir.path().join("dir-as-index");
        std::fs::create_dir(&dir_entry).unwrap();
        let dir_err = read_regular_git_snapshot_source(&dir_entry, 64, "index")
            .unwrap_err()
            .to_string();
        assert!(dir_err.contains("git index must be a regular bounded file"));

        let capped_file = probe_dir.path().join("capped");
        std::fs::write(&capped_file, vec![b'x'; 33]).unwrap();
        let over_stat = read_regular_git_snapshot_source(&capped_file, 32, "HEAD")
            .unwrap_err()
            .to_string();
        assert!(over_stat.contains("git HEAD must be a regular bounded file"));

        std::fs::write(&capped_file, b"initial8").unwrap();
        let open_reader = std::fs::File::open(&capped_file).unwrap();
        {
            use std::io::Write as _;
            let mut appender = std::fs::OpenOptions::new()
                .append(true)
                .open(&capped_file)
                .unwrap();
            appender.write_all(&[b'y'; 64]).unwrap();
        }
        let grew_err = read_bounded_open_git_file(open_reader, 8, None, 16, "index")
            .unwrap_err()
            .to_string();
        assert!(grew_err.contains("git index exceeds 16-byte limit"));

        let replaced_file = probe_dir.path().join("replaced");
        std::fs::write(&replaced_file, b"v1-exact").unwrap();
        let pinned_reader = std::fs::File::open(&replaced_file).unwrap();
        std::fs::remove_file(&replaced_file).unwrap();
        std::fs::write(&replaced_file, vec![b'z'; 4096]).unwrap();
        let (pinned_bytes, _) =
            read_bounded_open_git_file(pinned_reader, 8, None, 16, "index").unwrap();
        assert_eq!(pinned_bytes, b"v1-exact");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_group_drop_guard_kills_orphaned_group_when_armed() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30 & wait"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        assert_eq!(group_probe(pid, None).unwrap(), GroupProbe::Present);
        {
            let _guard = ProcessGroupDropGuard::new(pid);
        }
        let _ = child.wait();
        assert!(
            await_group_absent(pid, 2_000, None).await.unwrap(),
            "orphaned process group did not exit within 2s after SIGKILL"
        );
    }
}
