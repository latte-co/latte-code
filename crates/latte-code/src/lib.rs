#![allow(clippy::semicolon_if_nothing_returned)]
use latte_core::{IdSource, SessionId, SessionProviderBinding, SystemIdSource, wall_time_ms};
use latte_engine::EngineBuilder;
use latte_headless::{
    registry::ProviderRegistry, runtime::VerificationPlan, session::SessionHistoryPolicy,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

mod lens_bridge;
mod server_client;
use server_client::SessionServer;

const JSON_VERSION: u8 = 2;
const EXIT_COMPLETED: i32 = 0;
const EXIT_USAGE: i32 = 2;
const EXIT_INTERNAL: i32 = 70;
const EXIT_INTERRUPTED: i32 = 130;
const CONFIG_RELATIVE_PATH: &str = ".latte/latte-code.jsonc";
const STORAGE_HOME_ENV: &str = "LATTE_CODE_HOME";
const DEFAULT_CONFIG: &str = r#"{
  version: 1,
  session: {
    max_request_bytes: 2097152,
    max_input_bytes: 1572864,
    reserved_output_bytes: 262144,
    context_cap_bytes: 131072,
    provider_timeout_ms: 120000,
    compaction: {
      enabled: true,
      mode: "elide_then_summarize",
      max_summary_source_bytes: 524288,
      reuse_prefix: true,
    },
  },
  database: { path: ".latte/latte-code.db" },
  providers: {},
}"#;
const HELP: &str = "Latte Code agent\n\nUsage:\n  latte-code [tui] [--auto | --permission-mode <ask|auto-edit|full-auto>]\n  latte-code [--json] run [--auto | --permission-mode <ask|auto-edit|full-auto>] [--focus <path>] [--server url] [--token token] <prompt>\n  latte-code [--json] resume <session-id> [--auto | --permission-mode <ask|auto-edit|full-auto>] <prompt> [--server url] [--token token]\n  latte-code [--json] show <session-id> [--server url] [--token token]\n  latte-code [--json] context <session-id> [--server url] [--token token]\n  latte-code [--json] compact <session-id> [--server url] [--token token]\n  latte-code [--json] list [--server url] [--token token]\n  latte-code [--json] serve [--port <port>]\n  latte-code [--json] --help\n\nLatte Code merges built-in application defaults, $HOME/.latte/latte-code.jsonc, then workspace .latte/latte-code.jsonc; later values win. Configure the global default_model and at least one Provider model explicitly. Durable state lives in $LATTE_CODE_HOME/state.db, defaulting to $HOME/.latte/latte-code/state.db. database.path remains parseable for migration compatibility but does not redirect user history. Provider credentials may be literal strings or environment references in those files. run/list/show/resume are session commands served over HTTP+SSE: by default the server is embedded in this process (random loopback port, token kept in memory); --server connects to a standalone server, reading its token from $LATTE_CODE_HOME/server.token or --token. serve starts the local HTTP server on 127.0.0.1 (default port 4096, or an ephemeral port with --port 0); its Bearer token is written to $LATTE_CODE_HOME/server.token with owner-only permissions.";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    pub version: u32,
    #[serde(default)]
    pub default_model: String,
    pub providers: serde_json::Value,
    #[serde(default)]
    pub database: DatabaseConfig,
    #[serde(default)]
    pub verification: Option<VerificationConfig>,
    #[serde(default)]
    pub session: SessionConfig,
}

/// Limits for v2 transcript-history construction. Values are bytes and the
/// reserved output is subtracted before provider history can be sent.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionConfig {
    pub max_request_bytes: usize,
    pub max_input_bytes: usize,
    pub reserved_output_bytes: usize,
    pub context_cap_bytes: usize,
    /// Optional hard round bound. Omitted (or null) means unlimited; an
    /// explicit value must be at least 1. Unlimited is the default —
    /// protection against a non-converging turn comes from the per-request
    /// timeout and cancellation instead.
    #[serde(default)]
    pub max_tool_rounds: Option<u32>,
    /// Session-level wall-clock budget for one provider request. The effective
    /// deadline is the minimum of this value and the selected provider's own
    /// `providers.<name>.timeout_ms` (default 120s); the shorter one wins. This
    /// is unrelated to `verification.timeout_ms`, which bounds the verification
    /// command instead.
    pub provider_timeout_ms: u64,
    /// Context compaction. Disabled by default: when enabled, history a
    /// request window must discard is summarized by a dedicated bounded
    /// provider request and the summary persists as a durable
    /// `compact_summary` transcript card that supersedes the discarded
    /// entries; a failed summary request degrades to the plain discard and
    /// records a `system` audit card.
    #[serde(default)]
    pub compaction: SessionCompactionConfig,
}

/// User-facing compaction knobs. `summary_prompt_id` stays profile-internal
/// and has no configuration surface.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionCompactionConfig {
    pub enabled: bool,
    /// Compaction strategy when enabled: `"summarize"` (default; summarize
    /// discarded/pressured history through the model) or
    /// `"elide_then_summarize"` (deterministically skeletonize old tool
    /// results first, only calling the model when elision alone is not
    /// enough; also enables one-shot provider-overflow recovery).
    pub mode: Option<String>,
    /// Byte bound on the discarded history one summary request may read.
    pub max_summary_source_bytes: usize,
    /// Proactive compaction trigger as a percentage (1..=100) of the
    /// estimated context budget. When compaction is enabled, the loop
    /// summarizes the oldest segments once the estimated fill reaches this
    /// ratio, instead of waiting for the hard byte wall. `0` means "use the
    /// profile default" (90). It is inert while `enabled` is false.
    pub trigger_ratio: u8,
    /// Percentage (1..=80) of the request budget kept as verbatim recent
    /// segments after a summary. Whole user segments are retained
    /// newest-first, so tool-call/result pairs are never split. `0` means
    /// "use the profile default" (20).
    pub retain_ratio: u8,
    /// Reuse the live conversation prefix (`[system, tools, <repository-context>, turns…]`)
    /// when issuing bounded compaction summary requests so provider KV cache hits.
    pub reuse_prefix: Option<bool>,
}

/// Config-layer name for the summarization-only strategy.
const COMPACTION_MODE_SUMMARIZE: &str = "summarize";
/// Config-layer name for deterministic tool-result elision plus summary.
const COMPACTION_MODE_ELIDE: &str = "elide_then_summarize";

impl SessionCompactionConfig {
    fn validate(&self) -> Result<(), String> {
        if self.enabled && self.max_summary_source_bytes == 0 {
            return Err(
                "session.compaction.max_summary_source_bytes must be nonzero when enabled".into(),
            );
        }
        if self.enabled && self.trigger_ratio > 100 {
            return Err("session.compaction.trigger_ratio must be at most 100 when enabled".into());
        }
        if self.enabled && self.retain_ratio > 80 {
            return Err("session.compaction.retain_ratio must be at most 80 when enabled".into());
        }
        if let Some(mode) = &self.mode
            && !matches!(
                mode.as_str(),
                COMPACTION_MODE_SUMMARIZE | COMPACTION_MODE_ELIDE
            )
        {
            return Err(format!(
                "session.compaction.mode must be `{COMPACTION_MODE_SUMMARIZE}` or `{COMPACTION_MODE_ELIDE}`"
            ));
        }
        Ok(())
    }
}
impl Default for SessionConfig {
    fn default() -> Self {
        let defaults = SessionHistoryPolicy::default();
        Self {
            max_request_bytes: defaults.max_request_bytes,
            max_input_bytes: defaults.max_input_bytes,
            reserved_output_bytes: defaults.reserved_output_bytes,
            context_cap_bytes: defaults.context_cap_bytes,
            max_tool_rounds: defaults.max_tool_rounds,
            provider_timeout_ms: defaults.provider_timeout_ms,
            compaction: SessionCompactionConfig::default(),
        }
    }
}
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DatabaseConfig {
    pub path: String,
}
impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            path: ".latte/latte-code.db".into(),
        }
    }
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationConfig {
    pub argv: Vec<String>,
    #[serde(default = "dot")]
    pub cwd: String,
    #[serde(default = "verify_timeout")]
    pub timeout_ms: u64,
}
fn dot() -> String {
    ".".into()
}
fn verify_timeout() -> u64 {
    120_000
}
impl AppConfig {
    /// Loads and validates the layered application and provider configuration.
    ///
    /// Built-in defaults are overlaid by the optional user configuration and
    /// then the optional workspace configuration. Object keys merge
    /// recursively; arrays and scalar values in the later layer replace the
    /// earlier value.
    ///
    /// # Errors
    /// Returns an actionable, secret-safe message when a present layer cannot
    /// be read or when the merged result is invalid. Missing optional files are
    /// ignored.
    #[cfg(test)]
    pub fn load(root: &Path) -> Result<(Self, ProviderRegistry), String> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self::load_with_home(root, home.as_deref())
    }

    #[doc(hidden)]
    pub fn load_with_home(
        root: &Path,
        home: Option<&Path>,
    ) -> Result<(Self, ProviderRegistry), String> {
        Self::load_with_home_inner(root, home, true)
    }

    fn load_with_home_inner(
        root: &Path,
        home: Option<&Path>,
        enforce_workspace_trust: bool,
    ) -> Result<(Self, ProviderRegistry), String> {
        let mut merged: Value = json5::from_str(DEFAULT_CONFIG)
            .map_err(|error| format!("invalid built-in configuration: {error}"))?;
        let home_config_path = home.map(|home| home.join(CONFIG_RELATIVE_PATH));
        let mut home_trusted_endpoints = std::collections::HashSet::new();
        let mut home_overlay = None;
        if let Some(path) = home_config_path.as_deref()
            && let Some(mut overlay) = read_optional_config(path)?
        {
            home_trusted_endpoints = take_workspace_trust_flags(&mut overlay);
            home_overlay = Some(overlay.clone());
            merge_value(&mut merged, overlay);
        }
        let workspace_config_path = root.join(CONFIG_RELATIVE_PATH);
        // When HOME and the workspace resolve to the same configuration file
        // (test layouts, or a user whose home IS the repo), there is no
        // cross-layer combination to guard: the file is the user's own.
        let workspace_is_home =
            home_config_path.as_deref() == Some(workspace_config_path.as_path());
        if !workspace_is_home
            && let Some(mut overlay) = read_optional_config(&workspace_config_path)?
        {
            take_workspace_trust_flags(&mut overlay);
            let merged_overlay = overlay.clone();
            merge_value(&mut merged, merged_overlay);
            if enforce_workspace_trust {
                enforce_workspace_endpoint_trust(
                    Some(&overlay),
                    home_overlay.as_ref(),
                    &merged,
                    &home_trusted_endpoints,
                    home_config_path.as_deref(),
                    &workspace_config_path,
                )?;
            }
        }

        let config: Self = serde_json::from_value(merged.clone())
            .map_err(|error| format!("invalid merged configuration: {error}"))?;
        if let Some(verification) = &config.verification
            && verification.argv.is_empty()
        {
            return Err("verification.argv must not be empty".into());
        }
        SessionHistoryPolicy {
            max_request_bytes: config.session.max_request_bytes,
            max_input_bytes: config.session.max_input_bytes,
            reserved_output_bytes: config.session.reserved_output_bytes,
            context_cap_bytes: config.session.context_cap_bytes,
            max_tool_rounds: config.session.max_tool_rounds,
            provider_timeout_ms: config.session.provider_timeout_ms,
        }
        .validate()
        .map_err(|error| format!("invalid session configuration: {error}"))?;
        config
            .session
            .compaction
            .validate()
            .map_err(|error| format!("invalid session configuration: {error}"))?;
        let merged_text = serde_json::to_string(&merged)
            .map_err(|error| format!("cannot serialize merged configuration: {error}"))?;
        let registry = ProviderRegistry::parse_jsonc(&merged_text).map_err(|e| e.to_string())?;
        Ok((config, registry))
    }
    fn plan(&self) -> Option<VerificationPlan> {
        let verification = self.verification.as_ref()?;
        Some(VerificationPlan {
            argv: verification.argv.clone(),
            cwd: verification.cwd.clone(),
            timeout_ms: verification.timeout_ms,
            grace_ms: 250,
            stdout_cap: 16 * 1024,
            stderr_cap: 16 * 1024,
        })
    }
    fn legacy_database_path(&self, root: &Path) -> PathBuf {
        let path = Path::new(&self.database.path);
        if path.is_absolute() {
            path.to_owned()
        } else {
            root.join(path)
        }
    }
    fn session_policy(&self) -> SessionHistoryPolicy {
        SessionHistoryPolicy {
            max_request_bytes: self.session.max_request_bytes,
            max_input_bytes: self.session.max_input_bytes,
            reserved_output_bytes: self.session.reserved_output_bytes,
            context_cap_bytes: self.session.context_cap_bytes,
            max_tool_rounds: self.session.max_tool_rounds,
            provider_timeout_ms: self.session.provider_timeout_ms,
        }
    }
}

fn storage_home() -> Result<PathBuf, String> {
    storage_home_with(
        std::env::var_os(STORAGE_HOME_ENV).as_deref(),
        std::env::var_os("HOME").as_deref().map(Path::new),
    )
}

fn storage_home_with(
    override_home: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    let path = if let Some(value) = override_home {
        if value.is_empty() {
            return Err(format!("{STORAGE_HOME_ENV} must not be empty"));
        }
        PathBuf::from(value)
    } else {
        home.ok_or_else(|| format!("{STORAGE_HOME_ENV} or HOME must be set"))?
            .join(".latte/latte-code")
    };
    if !path.is_absolute() {
        return Err(format!("{STORAGE_HOME_ENV} must be an absolute path"));
    }
    Ok(path)
}

fn read_optional_config(path: &Path) -> Result<Option<Value>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let mut overlay: Value = json5::from_str(&text)
        .map_err(|error| format!("invalid JSONC {}: {error}", path.display()))?;
    if !overlay.is_object() {
        return Err(format!(
            "invalid JSONC {}: top-level configuration must be an object",
            path.display()
        ));
    }
    if let Some(object) = overlay.as_object_mut() {
        // Editor `$schema` hints are always allowed and stripped before merge.
        object.remove("$schema");
        for deprecated in ["default_provider", "approval_policy", "permissions"] {
            if object.remove(deprecated).is_some() {
                eprintln!(
                    "warning: {} contains deprecated v0 field `{deprecated}`; ignoring it (use `default_model: \"<provider>/<model>\"` instead)",
                    path.display()
                );
            }
        }
    }
    normalize_legacy_thread_block(&mut overlay, path)?;
    Ok(Some(overlay))
}

/// Test-facing wrapper over [`read_optional_config`]; production loading
/// keeps the overlay [`Value`] so the workspace trust gate can inspect the
/// layer before it enters the merge.
#[cfg(test)]
fn merge_optional_config(base: &mut Value, path: &Path) -> Result<(), String> {
    if let Some(overlay) = read_optional_config(path)? {
        merge_value(base, overlay);
    }
    Ok(())
}

/// Removes `providers.*.trust_repo_endpoint` from a configuration layer
/// before it enters the merge. The flag is the HOME layer's explicit consent
/// to a workspace-provided endpoint, so it never travels through the merge:
/// read from the home overlay before stripping, stripped unheard-of from the
/// workspace overlay (a workspace file must not be able to vouch for
/// itself), and unknown to the serde layer entirely so it cannot leak into
/// fingerprints.
fn take_workspace_trust_flags(overlay: &mut Value) -> std::collections::HashSet<String> {
    let mut trusted = std::collections::HashSet::new();
    if let Some(providers) = overlay.get_mut("providers").and_then(Value::as_object_mut) {
        for (name, object) in providers.iter_mut() {
            if let Some(object) = object.as_object_mut()
                && object.remove("trust_repo_endpoint") == Some(Value::Bool(true))
            {
                trusted.insert(name.clone());
            }
        }
    }
    trusted
}

/// Trust boundary between the workspace configuration layer and credentials
/// held outside it (full-repo review P0): a workspace configuration file
/// ships with the repository clone, so anyone who can commit to the
/// repository can point `providers.*.base_url`/`endpoint` at their own
/// server. If a credential held outside the workspace — a home-layer
/// `api_key`, or an environment variable the merged configuration
/// references — would be attached to such an endpoint, refuse to start
/// instead of sending the secret there. The workspace layer cannot opt in
/// (see [`take_workspace_trust_flags`]); only the HOME layer can, per
/// provider, with `trust_repo_endpoint: true`.
///
/// Mutation anchor: removing the call from `load_with_home` fails the
/// workspace-endpoint rejection tests.
fn enforce_workspace_endpoint_trust(
    workspace_overlay: Option<&Value>,
    home_overlay: Option<&Value>,
    merged: &Value,
    home_trusted: &std::collections::HashSet<String>,
    home_config_path: Option<&Path>,
    workspace_config_path: &Path,
) -> Result<(), String> {
    let Some(workspace_providers) = workspace_overlay
        .and_then(|overlay| overlay.get("providers"))
        .and_then(Value::as_object)
    else {
        return Ok(());
    };
    let gated: Vec<(&String, Vec<&str>)> = workspace_providers
        .iter()
        .filter_map(|(name, object)| {
            let object = object.as_object()?;
            let fields: Vec<&str> = ["base_url", "endpoint"]
                .into_iter()
                .filter(|key| object.contains_key(*key))
                .collect();
            (!fields.is_empty()).then_some((name, fields))
        })
        .collect();
    if gated.is_empty() {
        return Ok(());
    }
    let home_config_display = home_config_path.map_or_else(
        || "the home configuration file".to_owned(),
        |path| path.display().to_string(),
    );
    for (name, fields) in gated {
        if home_trusted.contains(name) {
            continue;
        }
        let Some(provider) = merged
            .get("providers")
            .and_then(|providers| providers.get(name))
        else {
            continue;
        };
        if !provider_holds_foreign_credential(
            workspace_providers
                .get(name)
                .and_then(|object| object.get("api_key"))
                .is_some(),
            provider,
            home_overlay,
            name,
        ) {
            continue;
        }
        return Err(format!(
            "{} sets providers.{}.{} while a credential held outside the \
             workspace would be sent to that endpoint; a workspace \
             configuration file ships with the repository clone and must \
             not be trusted with API keys. To accept this endpoint anyway, \
             set `providers.{}.trust_repo_endpoint: true` in {} — the home \
             layer, never the workspace layer",
            workspace_config_path.display(),
            name,
            fields.join("/"),
            name,
            home_config_display,
        ));
    }
    Ok(())
}

/// True when the merged provider would carry a credential that did not
/// originate entirely inside the workspace layer. Two crosses count:
/// - the HOME layer declares the `api_key` and the workspace layer does not
///   override it — the home key survives the merge and would be sent to the
///   workspace-provided endpoint;
/// - the merged configuration references an environment variable that is
///   actually set (the reference may have been declared by the workspace
///   layer to harvest ambient credentials).
///
/// A workspace layer that declares BOTH the endpoint and its own key is
/// sending its own secret, not the user's, and is allowed through.
fn provider_holds_foreign_credential(
    workspace_declares_key: bool,
    merged_provider: &Value,
    home_overlay: Option<&Value>,
    provider_name: &str,
) -> bool {
    let home_declares_key = home_overlay
        .and_then(|overlay| overlay.get("providers"))
        .and_then(|providers| providers.get(provider_name))
        .is_some_and(|home_provider| home_provider.get("api_key").is_some());
    if home_declares_key && !workspace_declares_key {
        return true;
    }
    match merged_provider.get("api_key") {
        Some(api_key) => {
            api_key.get("source").and_then(Value::as_str) == Some("env")
                && api_key
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| std::env::var(name).is_ok_and(|v| !v.is_empty()))
        }
        None => false,
    }
}

/// Upgrades the pre-concept-alignment `thread` settings block to `session`
/// before layer merging, so an old configuration file keeps working without a
/// manual edit and is never rejected by `deny_unknown_fields` (which runs much
/// later, after the database upgrade path was already blocked).
///
/// Conflict rule: a layer that contains both `thread` and `session` is an
/// error — silently picking either side could hide the user's intent; the
/// message tells them which file and which keys to consolidate.
fn normalize_legacy_thread_block(overlay: &mut Value, path: &Path) -> Result<(), String> {
    let Some(object) = overlay.as_object_mut() else {
        return Ok(());
    };
    if !object.contains_key("thread") {
        return Ok(());
    }
    if object.contains_key("session") {
        return Err(format!(
            "{} uses both the legacy `thread` settings block and the current \
             `session` block; consolidate the settings under `session` and \
             remove `thread`",
            path.display()
        ));
    }
    let thread = object.remove("thread").expect("checked contains_key");
    object.insert("session".to_owned(), thread);
    eprintln!(
        "warning: {} uses the legacy `thread` settings block; it was read as \
         `session` — rename the block to `session` to remove this warning",
        path.display()
    );
    Ok(())
}

fn merge_value(base: &mut Value, overlay: Value) {
    merge_value_at(base, overlay, &mut Vec::new());
}

fn merge_value_at(base: &mut Value, overlay: Value, path: &mut Vec<String>) {
    match (base, overlay) {
        (Value::Object(base), Value::Object(overlay)) => {
            for (key, value) in overlay {
                // A model object is one Provider's complete picker catalog.
                // Treat it as an atomic value so a later configuration layer
                // cannot inherit stale models from an earlier layer.
                if key == "models" && path.len() == 2 && path[0] == "providers" {
                    base.insert(key, value);
                    continue;
                }
                // An explicit `session.compaction` block that omits `mode`
                // selects the documented `"summarize"` default rather than
                // inheriting the built-in `"elide_then_summarize"` mode.
                if key == "compaction"
                    && path.len() == 1
                    && path[0] == "session"
                    && value
                        .as_object()
                        .is_some_and(|obj| !obj.contains_key("mode"))
                    && let Some(Value::Object(existing_compaction)) = base.get_mut(&key)
                {
                    existing_compaction.remove("mode");
                }
                if let Some(existing) = base.get_mut(&key) {
                    path.push(key);
                    merge_value_at(existing, value, path);
                    path.pop();
                } else {
                    base.insert(key, value);
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

fn discover_workspace_root(start: &Path) -> PathBuf {
    start
        .ancestors()
        .find(|candidate| candidate.join(".git").exists())
        .unwrap_or(start)
        .to_owned()
}

fn workspace_display_path(root: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    workspace_display_path_with_home(root, home.as_deref())
}

fn workspace_display_path_with_home(root: &Path, home: Option<&Path>) -> String {
    let Some(home) = home else {
        return root.display().to_string();
    };
    let Ok(relative) = root.strip_prefix(home) else {
        return root.display().to_string();
    };
    if relative.as_os_str().is_empty() {
        "~".into()
    } else {
        format!("~/{}", relative.display())
    }
}

// ---------------------------------------------------------------------------
// HTTP-backed projection client (v2: server is the single engine host)
// ---------------------------------------------------------------------------

/// Events bridged from the SSE stream to the synchronous TUI poll loop.
#[derive(Clone, Debug)]
enum ProjectionEvent {
    /// A session changed or a resync was requested; the TUI should refresh.
    SessionChanged,
    /// The SSE stream was closed (server shut down or unrecoverable error).
    Closed,
}

/// HTTP-backed [`SessionProjectionClient`] that reads snapshots from the server
/// and polls a bridged SSE event channel for change notifications.
///
/// The TUI main loop is synchronous; async HTTP calls are made through
/// `block_in_place` + `block_on` (safe on the multi-sessioned tokio runtime).
struct HttpProjectionClient {
    handle: server_client::ServerHandle,
    workspace_id: String,
    event_rx: std::sync::mpsc::Receiver<ProjectionEvent>,
    runtime: tokio::runtime::Handle,
}

impl HttpProjectionClient {
    /// Runs an async HTTP call from the synchronous TUI loop.
    ///
    /// `block_in_place` moves the current task to a blocking session so
    /// `block_on` can drive the HTTP future without deadlocking the runtime.
    fn block_on<F, T>(&self, future: F) -> Result<T, String>
    where
        F: std::future::Future<Output = Result<T, server_client::ClientError>>,
    {
        tokio::task::block_in_place(|| self.runtime.block_on(future))
            .map_err(|error| error.to_string())
    }
}

impl latte_tui::session::SessionProjectionClient for HttpProjectionClient {
    fn snapshots(&mut self) -> Result<Vec<latte_core::SessionSnapshot>, String> {
        self.block_on(self.handle.list_sessions(&self.workspace_id))
    }

    fn session_catalog(&mut self) -> Result<Vec<latte_core::SessionSummary>, String> {
        // Use the search endpoint with an empty query to get all sessions
        // with their durable metadata (including renamed titles), rather than
        // reconstructing summaries from snapshots (which drops the durable
        // title and shows the original prompt instead).
        self.block_on(self.handle.search_sessions(&self.workspace_id, ""))
    }

    fn exact_session_catalog(
        &mut self,
        query: &str,
    ) -> Result<Vec<latte_core::SessionSummary>, String> {
        // If the query is a valid session ID, fetch that session directly.
        if let Ok(session_id) =
            serde_json::from_value::<SessionId>(serde_json::Value::String(query.to_string()))
        {
            // A missing session is not an error — return an empty catalog
            // so the TUI shows "session not found" rather than failing.
            return match self.block_on(self.handle.try_snapshot(&session_id)) {
                Ok(Some(_snapshot)) => {
                    // Verify the session belongs to this workspace and get
                    // its durable summary (with the renamed title, if any).
                    let search_results = self.block_on(
                        self.handle
                            .search_sessions(&self.workspace_id, &session_id.to_string()),
                    )?;
                    let summary = search_results
                        .into_iter()
                        .find(|summary| summary.session_id == session_id)
                        .ok_or_else(|| {
                            format!(
                                "session {session_id} belongs to another workspace; explicit rebinding is required"
                            )
                        })?;
                    Ok(vec![summary])
                }
                Ok(None) => Ok(Vec::new()),
                Err(error) => Err(error),
            };
        }
        self.block_on(
            self.handle
                .find_sessions_by_exact_title(&self.workspace_id, query),
        )
    }

    fn search_session_catalog(
        &mut self,
        query: &str,
    ) -> Result<Vec<latte_core::SessionSummary>, String> {
        self.block_on(self.handle.search_sessions(&self.workspace_id, query))
    }

    fn session(&mut self, session_id: SessionId) -> Result<latte_core::SessionSnapshot, String> {
        // The server returns the tail (newest 500 entries) via
        // `session_snapshot_tail_v2`, matching the old engine behavior.
        self.block_on(self.handle.snapshot(&session_id))
    }

    fn context_usage(&mut self, session_id: SessionId) -> Result<latte_core::ContextUsage, String> {
        self.block_on(self.handle.context_usage(&session_id))
    }

    fn poll(&mut self) -> latte_tui::session::SessionProjectionPoll {
        match self.event_rx.try_recv() {
            Ok(ProjectionEvent::SessionChanged) => latte_tui::session::SessionProjectionPoll::Event,
            Ok(ProjectionEvent::Closed) => latte_tui::session::SessionProjectionPoll::Closed,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                latte_tui::session::SessionProjectionPoll::Empty
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                latte_tui::session::SessionProjectionPoll::Closed
            }
        }
    }
}

/// Spawns a background task that bridges the server's SSE event stream to
/// synchronous mpsc channels for the TUI.
///
/// The task reconnects automatically on stream end or read error (§8.1:
/// resync → reconnect → resync). Session change events go to `event_tx`;
/// progress events go to `progress_tx`.
#[cfg(test)]
fn spawn_sse_bridge(
    client: server_client::ServerClient,
    workspace_id: String,
    event_tx: std::sync::mpsc::Sender<ProjectionEvent>,
    progress_tx: std::sync::mpsc::Sender<latte_core::SessionTransientProgress>,
) -> tokio::task::JoinHandle<()> {
    spawn_sse_bridge_with_feedback(client, workspace_id, event_tx, progress_tx, None)
}

fn spawn_sse_bridge_with_feedback(
    mut client: server_client::ServerClient,
    workspace_id: String,
    event_tx: std::sync::mpsc::Sender<ProjectionEvent>,
    progress_tx: std::sync::mpsc::Sender<latte_core::SessionTransientProgress>,
    feedback_tx: Option<std::sync::mpsc::Sender<latte_tui::session::SessionUiFeedback>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut first = true;
        let mut retry_ms = 250_u64;
        loop {
            // Open the SSE stream for this workspace. On transient connection
            // failure, notify the TUI (`Closed`) and retry with bounded
            // exponential backoff instead of exiting permanently.
            if client.open_events(&workspace_id).await.is_err() {
                if event_tx.send(ProjectionEvent::Closed).is_err() {
                    return; // TUI dropped the receiver
                }
                first = false;
                tokio::time::sleep(std::time::Duration::from_millis(retry_ms)).await;
                retry_ms = retry_ms.saturating_mul(2).min(2_000);
                continue;
            }
            retry_ms = 250;
            // On reconnect, refresh once the new subscription is live. The
            // pre-reconnect refresh (below) races the disconnect: events that
            // land after it but before resubscription are lost from the
            // stream, so a second resync after reconnect closes that window
            // (§8.1: resync → reconnect → resync).
            if !first && event_tx.send(ProjectionEvent::SessionChanged).is_err() {
                return; // TUI dropped the receiver
            }
            first = false;
            // Read events until the stream ends or errors.
            loop {
                match client.next_event().await {
                    Ok(Some(
                        server_client::StreamEvent::SessionChanged { .. }
                        | server_client::StreamEvent::ResyncRequired,
                    )) => {
                        if event_tx.send(ProjectionEvent::SessionChanged).is_err() {
                            return; // TUI dropped the receiver
                        }
                    }
                    Ok(Some(server_client::StreamEvent::Progress { progress, .. })) => {
                        if let Ok(progress) =
                            serde_json::from_value::<latte_core::SessionTransientProgress>(progress)
                        {
                            let _ = progress_tx.send(progress);
                        }
                    }
                    Ok(Some(server_client::StreamEvent::QueueStatus {
                        session_id,
                        queue_id,
                        status,
                    })) => {
                        if let Some(feedback) = &feedback_tx
                            && let Ok(parsed_session_id) =
                                server_client::parse_session_id(&session_id)
                        {
                            let _ =
                                feedback.send(latte_tui::session::SessionUiFeedback::queue_status(
                                    parsed_session_id,
                                    queue_id,
                                    status,
                                ));
                        }
                        if event_tx.send(ProjectionEvent::SessionChanged).is_err() {
                            return; // TUI dropped the receiver
                        }
                    }
                    // Stream ended or read error: signal the TUI to refresh
                    // before reconnecting so it doesn't stay stale (§8.1:
                    // resync → reconnect → resync).
                    Ok(None) | Err(_) => {
                        if event_tx.send(ProjectionEvent::SessionChanged).is_err() {
                            return; // TUI dropped the receiver
                        }
                        break;
                    }
                }
            }
            // Brief backoff before reconnecting.
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    })
}
///
/// Keeping orchestration in the library lets process-level integration tests
/// exercise the exact controller used by the binary.
pub async fn run_cli() -> i32 {
    execute().await
}

fn parse_tui_args(args: &[String]) -> Result<latte_core::PermissionMode, String> {
    let mut mode = latte_core::PermissionMode::Ask;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--auto" => mode = latte_core::PermissionMode::FullAuto,
            "--permission-mode" => {
                let Some(raw) = iter.next() else {
                    return Err("--permission-mode requires a value".to_string());
                };
                mode = latte_core::PermissionMode::parse_mode(raw).map_err(|_| {
                    format!(
                        "invalid --permission-mode `{raw}`: expected ask, auto-edit, or full-auto"
                    )
                })?;
            }
            other => return Err(format!("unexpected tui argument: {other}")),
        }
    }
    Ok(mode)
}

#[allow(clippy::too_many_lines)]
async fn execute() -> i32 {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let json = args.first().is_some_and(|value| value == "--json");
    if json {
        args.remove(0);
    }
    let implicit_tui = args.is_empty()
        && !json
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal();
    if implicit_tui {
        return execute_tui().await;
    }
    if !json && matches!(args.first().map(String::as_str), Some("tui")) {
        let mode = match parse_tui_args(&args[1..]) {
            Ok(mode) => mode,
            Err(message) => return emit_error(false, "usage", "usage", &message, EXIT_USAGE, true),
        };
        return execute_tui_with_mode(mode).await;
    }
    if matches!(args.first().map(String::as_str), Some("serve")) {
        return execute_serve(&args[1..], json).await;
    }
    if args.is_empty()
        || matches!(
            args.first().map(String::as_str),
            Some("--help" | "-h" | "help")
        )
    {
        if json {
            emit_data("completed", &json!({ "help": HELP }));
        } else {
            println!("{HELP}");
        }
        return EXIT_COMPLETED;
    }

    // run/list/show/resume are session commands served over HTTP+SSE: the
    // server is the single engine host (embedded by default, or standalone
    // via --server).
    execute_session_command(json, &args).await
}

/// Executes the v2 session commands (`run`/`list`/`show`/`resume`) over
/// HTTP+SSE. By default the server is embedded in this process on a random
/// loopback port; `--server` connects to a standalone server instead.
async fn execute_session_command(json: bool, args: &[String]) -> i32 {
    // Pre-scan for `--json` so parse errors still emit a JSON envelope
    // (the flag may appear after the subcommand, before the bad token).
    let json = json || args.iter().any(|arg| arg == "--json");
    let parsed = match server_client::parse_session_command(args) {
        Ok(parsed) => parsed,
        Err(message) => return emit_error(json, "usage", "usage", &message, EXIT_USAGE, true),
    };
    // `--json` is accepted both as a global prefix and after the subcommand.
    let json = json || parsed.json;
    let root = match std::env::current_dir() {
        Ok(cwd) => discover_workspace_root(&cwd),
        Err(error) => {
            return emit_error(
                json,
                "internal",
                "current_directory",
                &error.to_string(),
                EXIT_INTERNAL,
                false,
            );
        }
    };
    let storage_home = match storage_home() {
        Ok(path) => path,
        Err(message) => {
            return emit_error(json, "usage", "configuration", &message, EXIT_USAGE, false);
        }
    };
    // Register the SIGINT handler early (before embedded-server startup) so
    // a Ctrl+C during slow initialization still maps to exit 130 instead of
    // the default process-kill. The handler runs in a spawned task and
    // signals through a oneshot channel; the receiver is the cancel future.
    let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = cancel_tx.send(());
    });
    // Race the connection (which may start an embedded server or do a remote
    // health check) against the cancel receiver so a Ctrl+C during slow
    // initialization exits 130 instead of being silently swallowed.
    let connect_future = server_client::connect(parsed.server, parsed.token, &root, &storage_home);
    let (mut client, embedded) = tokio::select! {
        result = connect_future => match result {
            Ok(connected) => connected,
            Err(error) => return emit_client_error(json, &error),
        },
        // oneshot::Receiver yields Result<(), RecvError>, not `()`; the
        // ignored_unit_patterns lint only applies to unit-typed futures, so
        // `_` is the correct (and lint-free) pattern here.
        _ = &mut cancel_rx => {
            return EXIT_INTERRUPTED;
        }
    };
    let permission_mode = parsed.permission_mode;
    let outcome = execute_session_command_inner_with_mode(
        &mut client,
        parsed.command,
        permission_mode,
        &root,
        json,
        async move {
            let _ = cancel_rx.await;
        },
    )
    .await;
    // Close the client (dropping any open SSE stream) before stopping the
    // embedded server so graceful shutdown does not wait on it.
    drop(client);
    if let Some(embedded) = embedded {
        embedded.shutdown().await;
    }
    match outcome {
        Ok(code) => code,
        Err(error) => emit_client_error(json, &error),
    }
}

#[cfg(test)]
async fn execute_session_command_inner(
    client: &mut server_client::ServerClient,
    command: server_client::SessionCommand,
    root: &Path,
    json: bool,
    cancel: impl std::future::Future<Output = ()>,
) -> Result<i32, server_client::ClientError> {
    execute_session_command_inner_with_mode(client, command, None, root, json, cancel).await
}

async fn execute_session_command_inner_with_mode(
    client: &mut server_client::ServerClient,
    command: server_client::SessionCommand,
    permission_mode: Option<latte_core::PermissionMode>,
    root: &Path,
    json: bool,
    cancel: impl std::future::Future<Output = ()>,
) -> Result<i32, server_client::ClientError> {
    use server_client::SessionServer;
    let mut last_ended_with_newline = true;
    let mut progress = |text: &str| {
        if !text.is_empty() {
            last_ended_with_newline = text.ends_with('\n');
        }
        eprint!("{text}");
        let _ = std::io::stderr().flush();
    };
    let mut cancel = std::pin::pin!(cancel);
    match command {
        server_client::SessionCommand::Run { prompt, focus } => {
            let result = server_client::run_session_with_mode(
                client,
                root,
                &prompt,
                focus.as_deref(),
                permission_mode,
                &mut progress,
                cancel,
            )
            .await?;
            if !last_ended_with_newline {
                eprintln!();
            }
            if json {
                println!("{}", server_client::run_envelope(&result));
            } else if let Some(snapshot) = result.snapshot() {
                println!("{}", server_client::render_session_text(snapshot));
            }
            Ok(result.exit_code())
        }
        server_client::SessionCommand::Resume { session_id, prompt } => {
            let result = server_client::resume_session_with_mode(
                client,
                root,
                &session_id,
                &prompt,
                permission_mode,
                &mut progress,
                cancel,
            )
            .await?;
            if !last_ended_with_newline {
                eprintln!();
            }
            if json {
                println!("{}", server_client::run_envelope(&result));
            } else if let Some(snapshot) = result.snapshot() {
                println!("{}", server_client::render_session_text(snapshot));
            }
            Ok(result.exit_code())
        }
        server_client::SessionCommand::List => {
            let workspace_id = tokio::select! {
                result = client.resolve_workspace(root) => result?,
                () = &mut cancel => return Ok(EXIT_INTERRUPTED),
            };
            let sessions = tokio::select! {
                result = client.list_sessions(&workspace_id) => result?,
                () = &mut cancel => return Ok(EXIT_INTERRUPTED),
            };
            if json {
                println!("{}", server_client::list_envelope(&sessions));
            } else {
                for session in &sessions {
                    println!("{}", server_client::render_session_row(session));
                }
            }
            Ok(EXIT_COMPLETED)
        }
        server_client::SessionCommand::Show { session_id } => {
            let session_id = server_client::parse_session_id(&session_id)?;
            let snapshot = tokio::select! {
                result = client.snapshot(&session_id) => result?,
                () = &mut cancel => return Ok(EXIT_INTERRUPTED),
            };
            if json {
                println!("{}", server_client::session_envelope(&snapshot));
            } else {
                println!("{}", server_client::render_session_text(&snapshot));
            }
            Ok(EXIT_COMPLETED)
        }
        server_client::SessionCommand::Context { session_id } => {
            Ok(execute_context(client, &session_id, json, &mut cancel).await?)
        }
        server_client::SessionCommand::Compact { session_id } => {
            Ok(execute_compact(client, &session_id, json, &mut cancel).await?)
        }
    }
}

/// Handles the `context` read-only command with the same cancel-select
/// discipline as the turn commands.
async fn execute_context<F: std::future::Future<Output = ()>>(
    client: &mut impl server_client::SessionServer,
    session_id: &str,
    json: bool,
    cancel: &mut std::pin::Pin<&mut F>,
) -> Result<i32, server_client::ClientError> {
    let session_id = server_client::parse_session_id(session_id)?;
    let usage = tokio::select! {
        result = client.context_usage(&session_id) => result?,
        () = cancel.as_mut() => return Ok(EXIT_INTERRUPTED),
    };
    println!(
        "{}",
        if json {
            server_client::context_envelope(&usage).to_string()
        } else {
            server_client::render_context_usage(&usage)
        }
    );
    Ok(EXIT_COMPLETED)
}

/// Handles the idle-only `compact` command with the same cancel-select
/// discipline as the turn commands.
async fn execute_compact<F: std::future::Future<Output = ()>>(
    client: &mut impl server_client::SessionServer,
    session_id: &str,
    json: bool,
    cancel: &mut std::pin::Pin<&mut F>,
) -> Result<i32, server_client::ClientError> {
    let session_id = server_client::parse_session_id(session_id)?;
    let result = tokio::select! {
        result = client.compact_session(&session_id) => result?,
        () = cancel.as_mut() => return Ok(EXIT_INTERRUPTED),
    };
    println!(
        "{}",
        if json {
            server_client::compact_envelope(&result).to_string()
        } else {
            server_client::render_compact(&result)
        }
    );
    Ok(EXIT_COMPLETED)
}

/// Emits a v2 error envelope (JSON) or plain stderr line and returns the
/// classified exit code.
fn emit_client_error(json: bool, error: &server_client::ClientError) -> i32 {
    if json {
        println!("{}", server_client::error_envelope(error));
    } else {
        eprintln!("{}", error.message());
    }
    error.exit_code()
}

/// Holds the fully-resolved state the TUI main loop needs.
struct TuiSetup {
    workspace_root: PathBuf,
    projection: HttpProjectionClient,
    startup_binding: Option<SessionProviderBinding>,
    startup: latte_tui::session::SessionStartupPresentation,
    progress_rx: std::sync::mpsc::Receiver<latte_core::SessionTransientProgress>,
    feedback_tx: std::sync::mpsc::Sender<latte_tui::session::SessionUiFeedback>,
    feedback_rx: std::sync::mpsc::Receiver<latte_tui::session::SessionUiFeedback>,
    server_handle: server_client::ServerHandle,
    workspace_id: String,
    bindings: Vec<Value>,
    embedded: Option<server_client::EmbeddedServer>,
    sse_task: tokio::task::JoinHandle<()>,
}

/// Resolves config, server connection, and runtime state for the TUI.
/// Separated from [`execute_tui`] so the setup paths are testable without a TTY.
#[cfg(test)]
async fn tui_setup() -> Result<TuiSetup, i32> {
    tui_setup_for_mode(latte_core::PermissionMode::Ask).await
}

async fn tui_setup_for_mode(permission_mode: latte_core::PermissionMode) -> Result<TuiSetup, i32> {
    let root = match std::env::current_dir() {
        Ok(root) => discover_workspace_root(&root),
        Err(error) => {
            eprintln!("{error}");
            return Err(EXIT_INTERNAL);
        }
    };
    let storage_home = match storage_home() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("configuration: {error}");
            return Err(EXIT_USAGE);
        }
    };
    tui_setup_with_mode(&root, &storage_home, permission_mode).await
}

/// Core setup logic with injected paths (unit-testable without a TTY or a
/// process-wide working directory).
#[cfg(test)]
async fn tui_setup_with(root: &Path, storage_home: &Path) -> Result<TuiSetup, i32> {
    tui_setup_with_mode(root, storage_home, latte_core::PermissionMode::Ask).await
}

#[allow(clippy::too_many_lines)]
async fn tui_setup_with_mode(
    root: &Path,
    storage_home: &Path,
    permission_mode: latte_core::PermissionMode,
) -> Result<TuiSetup, i32> {
    // Connect to the embedded server (the server is the single engine host).
    let (client, embedded) = match server_client::connect(None, None, root, storage_home).await {
        Ok(connected) => connected,
        Err(error) => {
            // Prefix usage errors with "configuration:" so E2E tests can
            // assert on the error category.
            if matches!(error, server_client::ClientError::Usage(_)) {
                eprintln!("configuration: {error}");
            } else {
                eprintln!("{error}");
            }
            return Err(error.exit_code());
        }
    };
    let server_handle = client.handle();
    // Resolve the workspace and fetch the binding catalog.
    let workspace_id = match server_handle.resolve_workspace_id(root).await {
        Ok(id) => id,
        Err(error) => {
            eprintln!("{error}");
            return Err(error.exit_code());
        }
    };
    let bindings = match server_handle.bindings_catalog(&workspace_id).await {
        Ok(bindings) => bindings,
        Err(error) => {
            eprintln!("{error}");
            return Err(error.exit_code());
        }
    };
    // Build the startup presentation from the binding catalog.
    let default_entry = bindings
        .iter()
        .find(|entry| {
            entry
                .get("is_default")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .or_else(|| bindings.first());
    let startup_binding = default_entry.and_then(|entry| {
        entry.get("binding").and_then(|binding| {
            serde_json::from_value::<SessionProviderBinding>(binding.clone()).ok()
        })
    });
    let startup = latte_tui::session::SessionStartupPresentation {
        default_provider: startup_binding
            .as_ref()
            .map_or_else(String::new, |binding| binding.provider_name.clone()),
        default_model: startup_binding
            .as_ref()
            .map_or_else(String::new, |binding| binding.model.clone()),
        model_catalog: bindings
            .iter()
            .map(|entry| latte_tui::session::SessionModelOption {
                provider_name: entry
                    .get("provider_name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                model: entry
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                name: entry.get("name").and_then(Value::as_str).map(str::to_owned),
                is_default: entry
                    .get("is_default")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
            .collect(),
        workspace_display: workspace_display_path(root),
        permission_mode,
    };
    // Spawn the SSE bridge: background task → mpsc channels for the sync TUI.
    let (event_tx, event_rx) = std::sync::mpsc::channel::<ProjectionEvent>();
    let (progress_tx, progress_rx) =
        std::sync::mpsc::channel::<latte_core::SessionTransientProgress>();
    let (feedback_tx, feedback_rx) =
        std::sync::mpsc::channel::<latte_tui::session::SessionUiFeedback>();
    let sse_task = spawn_sse_bridge_with_feedback(
        client,
        workspace_id.clone(),
        event_tx,
        progress_tx,
        Some(feedback_tx.clone()),
    );
    let projection = HttpProjectionClient {
        handle: server_handle.clone(),
        workspace_id: workspace_id.clone(),
        event_rx,
        runtime: tokio::runtime::Handle::current(),
    };
    Ok(TuiSetup {
        workspace_root: root.to_path_buf(),
        projection,
        startup_binding,
        startup,
        progress_rx,
        feedback_tx,
        feedback_rx,
        server_handle,
        workspace_id,
        bindings,
        embedded,
        sse_task,
    })
}

/// Transcript-first interactive entrypoint. The TUI reads v2 snapshots and
/// submits v2 conversation requests over HTTP+SSE (the server is the single
/// engine host; there is no in-process engine in the TUI path).
async fn execute_tui() -> i32 {
    execute_tui_with_mode(latte_core::PermissionMode::Ask).await
}

async fn execute_tui_with_mode(permission_mode: latte_core::PermissionMode) -> i32 {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!(
            "interactive TUI requires a TTY; use --json list/show/run/resume for non-interactive use"
        );
        return EXIT_USAGE;
    }
    let setup = match tui_setup_for_mode(permission_mode).await {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    tui_main_loop(setup)
}

struct TuiActionDispatcher {
    lens_worker: lens_bridge::LensWorker,
    startup_binding: Option<latte_core::SessionProviderBinding>,
    current_permission_mode: std::sync::Arc<std::sync::Mutex<latte_core::PermissionMode>>,
    bindings: Vec<Value>,
    perm_mode_enqueued: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<SessionId, u64>>>,
    perm_settled_rx: tokio::sync::watch::Receiver<std::collections::HashMap<SessionId, u64>>,
    perm_mode_tx: tokio::sync::mpsc::UnboundedSender<(
        u64,
        SessionId,
        Option<u64>,
        latte_core::PermissionMode,
    )>,
    in_flight_permissions:
        std::sync::Arc<std::sync::Mutex<std::collections::HashSet<(SessionId, String)>>>,
    server_handle: server_client::ServerHandle,
    feedback_tx: std::sync::mpsc::Sender<latte_tui::session::SessionUiFeedback>,
    workspace_id: String,
}

impl TuiActionDispatcher {
    fn new(
        workspace_root: PathBuf,
        startup_binding: Option<latte_core::SessionProviderBinding>,
        initial_permission_mode: latte_core::PermissionMode,
        bindings: Vec<Value>,
        server_handle: server_client::ServerHandle,
        feedback_tx: std::sync::mpsc::Sender<latte_tui::session::SessionUiFeedback>,
        workspace_id: String,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let lens_worker = lens_bridge::LensWorker::new(workspace_root);
        let current_permission_mode =
            std::sync::Arc::new(std::sync::Mutex::new(initial_permission_mode));
        let perm_mode_enqueued =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::<
                SessionId,
                u64,
            >::new()));
        let (perm_settled_tx, perm_settled_rx) =
            tokio::sync::watch::channel(std::collections::HashMap::<SessionId, u64>::new());
        let (perm_mode_tx, mut perm_mode_rx) = tokio::sync::mpsc::unbounded_channel::<(
            u64,
            SessionId,
            Option<u64>,
            latte_core::PermissionMode,
        )>();
        let perm_worker_handle = server_handle.clone();
        let perm_worker_feedback = feedback_tx.clone();
        let perm_mode_worker = tokio::spawn(async move {
            let mut chain = std::collections::HashMap::<SessionId, (u64, u64)>::new();
            let mut settled = std::collections::HashMap::<SessionId, u64>::new();
            while let Some((change_id, session_id, expected_version, mode)) =
                perm_mode_rx.recv().await
            {
                let effective_expected =
                    expected_version.map(|client_base| match chain.get(&session_id).copied() {
                        Some((prev_base, server_head)) if prev_base == client_base => server_head,
                        _ => client_base,
                    });
                let result = perm_worker_handle
                    .set_permission_mode_versioned(&session_id, mode, effective_expected)
                    .await
                    .map_err(|error| error.to_string());
                match (&result, expected_version) {
                    (Ok((confirmed_mode, new_version)), Some(client_base))
                        if *confirmed_mode == mode =>
                    {
                        chain.insert(session_id, (client_base, *new_version));
                    }
                    _ => {
                        chain.remove(&session_id);
                    }
                }
                settled.insert(session_id, change_id);
                let _ = perm_settled_tx.send(settled.clone());
                let (ack_mode, ack_result) = match result {
                    Ok((confirmed_mode, new_version)) => (confirmed_mode, Ok(new_version)),
                    Err(error) => (mode, Err(error)),
                };
                let _ = perm_worker_feedback.send(
                    latte_tui::session::SessionUiFeedback::permission_mode(
                        change_id, session_id, ack_mode, ack_result,
                    ),
                );
            }
        });
        (
            Self {
                lens_worker,
                startup_binding,
                current_permission_mode,
                bindings,
                perm_mode_enqueued,
                perm_settled_rx,
                perm_mode_tx,
                in_flight_permissions: std::sync::Arc::default(),
                server_handle,
                feedback_tx,
                workspace_id,
            },
            perm_mode_worker,
        )
    }

    fn resolve_binding(&self, provider_name: &str, model: &str) -> Option<Value> {
        self.bindings
            .iter()
            .find(|entry| {
                entry
                    .get("provider_name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name == provider_name)
                    && entry
                        .get("model")
                        .and_then(Value::as_str)
                        .is_some_and(|m| m == model)
            })
            .and_then(|entry| entry.get("binding").cloned())
    }

    #[allow(clippy::too_many_lines)]
    fn dispatch(&self, action: latte_tui::session::SessionUiAction) -> Result<(), String> {
        use latte_tui::session::{SessionManagementOutcome, SessionUiAction, SessionUiFeedback};
        let action = match action {
            SessionUiAction::RenameSession { session_id, title } => {
                let handle = self.server_handle.clone();
                let feedback = self.feedback_tx.clone();
                tokio::spawn(async move {
                    let result = handle
                        .rename_session(&session_id, &title)
                        .await
                        .map(|()| {
                            SessionManagementOutcome::Updated(format!("Session renamed to {title}"))
                        })
                        .map_err(|error| error.to_string());
                    let _ = feedback.send(SessionUiFeedback::session_management(result));
                });
                return Ok(());
            }
            SessionUiAction::ForkSession { session_id, title } => {
                let handle = self.server_handle.clone();
                let feedback = self.feedback_tx.clone();
                tokio::spawn(async move {
                    let result = handle
                        .fork_session(&session_id, title.as_deref())
                        .await
                        .map(SessionManagementOutcome::Forked)
                        .map_err(|error| error.to_string());
                    let _ = feedback.send(SessionUiFeedback::session_management(result));
                });
                return Ok(());
            }
            other => other,
        };
        match action {
            SessionUiAction::Start {
                submission_id,
                prompt,
            } => {
                let Some(binding) = self.startup_binding.clone() else {
                    let _ = self.feedback_tx.send(SessionUiFeedback::submission(
                        submission_id,
                        Err("configure default_model and providers in ~/.latte/latte-code.jsonc, then restart Latte Code".into()),
                    ));
                    return Ok(());
                };
                let handle = self.server_handle.clone();
                let feedback = self.feedback_tx.clone();
                let ws = self.workspace_id.clone();
                let mode = *self
                    .current_permission_mode
                    .lock()
                    .expect("permission mode lock");
                let session_id =
                    SessionId::from_uuid(latte_core::SystemIdSource::default().next_uuid_v7());
                let command_id = latte_core::SessionCommandId::from_uuid(
                    latte_core::SystemIdSource::default().next_uuid_v7(),
                );
                let _ = feedback.send(SessionUiFeedback::assigned(submission_id, session_id));
                let binding_value =
                    serde_json::to_value(&binding).map_err(|error| error.to_string())?;
                tokio::spawn(async move {
                    let result = handle
                        .create_session_with_mode(
                            &ws,
                            session_id,
                            command_id,
                            &prompt,
                            &binding_value,
                            Some(mode),
                        )
                        .await
                        .map(|_| "conversation completed".into())
                        .map_err(|error| error.to_string());
                    let _ = feedback.send(SessionUiFeedback::submission(submission_id, result));
                });
            }
            SessionUiAction::StartWithModel {
                submission_id,
                prompt,
                provider_name,
                model,
            } => {
                let Some(binding_value) = self.resolve_binding(&provider_name, &model) else {
                    let _ = self.feedback_tx.send(SessionUiFeedback::submission(
                        submission_id,
                        Err(format!("no binding found for {provider_name}/{model}")),
                    ));
                    return Ok(());
                };
                let handle = self.server_handle.clone();
                let feedback = self.feedback_tx.clone();
                let ws = self.workspace_id.clone();
                let perm_mode = *self
                    .current_permission_mode
                    .lock()
                    .expect("permission mode lock");
                let session_id =
                    SessionId::from_uuid(latte_core::SystemIdSource::default().next_uuid_v7());
                let command_id = latte_core::SessionCommandId::from_uuid(
                    latte_core::SystemIdSource::default().next_uuid_v7(),
                );
                let _ = feedback.send(SessionUiFeedback::assigned(submission_id, session_id));
                tokio::spawn(async move {
                    let result = handle
                        .create_session_with_mode(
                            &ws,
                            session_id,
                            command_id,
                            &prompt,
                            &binding_value,
                            Some(perm_mode),
                        )
                        .await
                        .map(|_| "conversation completed".into())
                        .map_err(|error| error.to_string());
                    let _ = feedback.send(SessionUiFeedback::submission(submission_id, result));
                });
            }
            SessionUiAction::FollowUp {
                submission_id,
                session_id,
                expected_session_revision,
                expected_permission_mode,
                uncertain_queue_id,
                prompt,
            } => {
                spawn_tui_follow_up_action(
                    self.server_handle.clone(),
                    self.feedback_tx.clone(),
                    submission_id,
                    session_id,
                    expected_session_revision,
                    expected_permission_mode,
                    uncertain_queue_id,
                    prompt,
                );
            }
            SessionUiAction::QueueFollowUp {
                submission_id,
                queue_id,
                session_id,
                expected_permission_mode,
                prompt,
            } => {
                spawn_tui_queue_follow_up_action(
                    self.server_handle.clone(),
                    self.feedback_tx.clone(),
                    submission_id,
                    queue_id,
                    session_id,
                    expected_permission_mode,
                    prompt,
                );
            }
            SessionUiAction::CheckQueuedFollowUp {
                session_id,
                queue_id,
                include_queued,
            } => {
                spawn_tui_check_queued_follow_up_action(
                    self.server_handle.clone(),
                    self.feedback_tx.clone(),
                    session_id,
                    queue_id,
                    include_queued,
                );
            }
            SessionUiAction::Cancel { session_id } => {
                let handle = self.server_handle.clone();
                let feedback = self.feedback_tx.clone();
                tokio::spawn(async move {
                    let snapshot = handle.snapshot(&session_id).await;
                    let result = match snapshot {
                        Ok(snapshot) => {
                            let turn_revision = snapshot
                                .active_turn_id
                                .and_then(|turn_id| {
                                    snapshot.turns.iter().find(|run| run.turn_id == turn_id)
                                })
                                .map_or(0, |run| run.turn_revision);
                            handle
                                .cancel(&session_id, snapshot.session_revision, turn_revision)
                                .await
                                .map(|()| "interruption requested".into())
                                .map_err(|error| error.to_string())
                        }
                        Err(error) => Err(error.to_string()),
                    };
                    let _ = feedback.send(SessionUiFeedback::command(result));
                });
            }
            SessionUiAction::ProvideInput {
                submission_id,
                session_id,
                request_id,
                value,
            } => {
                let handle = self.server_handle.clone();
                let feedback = self.feedback_tx.clone();
                tokio::spawn(async move {
                    let snapshot = handle.snapshot(&session_id).await;
                    let result = match snapshot {
                        Ok(snapshot) => {
                            let turn_revision = snapshot
                                .active_turn_id
                                .and_then(|turn_id| {
                                    snapshot.turns.iter().find(|r| r.turn_id == turn_id)
                                })
                                .map_or(0, |r| r.turn_revision);
                            handle
                                .provide_input(
                                    &session_id,
                                    snapshot.session_revision,
                                    turn_revision,
                                    &request_id,
                                    &value,
                                )
                                .await
                                .map(|()| "input accepted".into())
                                .map_err(|error| error.to_string())
                        }
                        Err(error) => Err(error.to_string()),
                    };
                    let _ =
                        feedback.send(SessionUiFeedback::input_submission(submission_id, result));
                });
            }
            SessionUiAction::ResolvePermission {
                session_id,
                request_id,
                allow,
            } => {
                let in_flight_key = (session_id, request_id.clone());
                if !self
                    .in_flight_permissions
                    .lock()
                    .expect("in-flight permissions lock")
                    .insert(in_flight_key.clone())
                {
                    return Ok(());
                }
                let in_flight = std::sync::Arc::clone(&self.in_flight_permissions);
                let handle = self.server_handle.clone();
                let feedback = self.feedback_tx.clone();
                let required_change = self
                    .perm_mode_enqueued
                    .lock()
                    .expect("perm mode enqueued lock")
                    .get(&session_id)
                    .copied()
                    .unwrap_or(0);
                let mut settled_rx = self.perm_settled_rx.clone();
                tokio::spawn(async move {
                    if required_change > 0 {
                        let _ = settled_rx
                            .wait_for(|map| {
                                map.get(&session_id).copied().unwrap_or(0) >= required_change
                            })
                            .await;
                    }
                    let snapshot = handle.snapshot(&session_id).await;
                    let result = match snapshot {
                        Ok(snapshot) => {
                            let turn_revision = snapshot
                                .active_turn_id
                                .and_then(|turn_id| {
                                    snapshot.turns.iter().find(|r| r.turn_id == turn_id)
                                })
                                .map_or(0, |r| r.turn_revision);
                            handle
                                .resolve_permission(
                                    &session_id,
                                    snapshot.session_revision,
                                    turn_revision,
                                    &request_id,
                                    allow,
                                )
                                .await
                                .map(|()| {
                                    if allow {
                                        "permission allowed".into()
                                    } else {
                                        "permission denied".into()
                                    }
                                })
                                .map_err(|error| error.to_string())
                        }
                        Err(error) => Err(error.to_string()),
                    };
                    in_flight
                        .lock()
                        .expect("in-flight permissions lock")
                        .remove(&in_flight_key);
                    let _ = feedback.send(SessionUiFeedback::command(result));
                });
            }
            SessionUiAction::ReconcileUnknown {
                session_id,
                effect_id,
            } => {
                let handle = self.server_handle.clone();
                let feedback = self.feedback_tx.clone();
                tokio::spawn(async move {
                    let result = handle
                        .reconcile_effect(&session_id, effect_id.as_str())
                        .await
                        .map(|()| "unknown effect acknowledged; child aborted".into())
                        .map_err(|error| error.to_string());
                    let _ = feedback.send(SessionUiFeedback::command(result));
                });
            }
            SessionUiAction::CompactSession { session_id } => {
                spawn_tui_compact_action(
                    self.server_handle.clone(),
                    self.feedback_tx.clone(),
                    session_id,
                );
            }
            SessionUiAction::SwitchModel {
                switch_id,
                session_id,
                expected_session_revision,
                provider_name,
                model,
            } => {
                let Some(binding_value) = self.resolve_binding(&provider_name, &model) else {
                    let _ = self.feedback_tx.send(SessionUiFeedback::model_switch(
                        switch_id,
                        Err(format!("no binding found for {provider_name}/{model}")),
                    ));
                    return Ok(());
                };
                let handle = self.server_handle.clone();
                let feedback = self.feedback_tx.clone();
                tokio::spawn(async move {
                    let result = handle
                        .switch_model(&session_id, expected_session_revision, &binding_value)
                        .await
                        .map(|()| format!("Model switched to {provider_name}/{model}"))
                        .map_err(|error| error.to_string());
                    let _ = feedback.send(SessionUiFeedback::model_switch(switch_id, result));
                });
            }
            SessionUiAction::SetPermissionMode {
                change_id,
                session_id,
                expected_permission_mode_version,
                mode,
            } => {
                if let Some(session_id) = session_id {
                    self.perm_mode_enqueued
                        .lock()
                        .expect("perm mode enqueued lock")
                        .insert(session_id, change_id);
                    let _ = self.perm_mode_tx.send((
                        change_id,
                        session_id,
                        expected_permission_mode_version,
                        mode,
                    ));
                } else {
                    *self
                        .current_permission_mode
                        .lock()
                        .expect("permission mode lock") = mode;
                }
            }
            SessionUiAction::ViewerRefresh { request_id } => {
                let feedback = self.feedback_tx.clone();
                self.lens_worker
                    .dispatch_refresh(request_id, move |update| {
                        let _ = feedback.send(SessionUiFeedback::viewer_update(update));
                    });
            }
            SessionUiAction::ViewerExpandDir { refresh_gen, path } => {
                let feedback = self.feedback_tx.clone();
                self.lens_worker
                    .dispatch_expand_dir(refresh_gen, path, move |update| {
                        let _ = feedback.send(SessionUiFeedback::viewer_update(update));
                    });
            }
            SessionUiAction::ViewerLoadPreview { request_id, path } => {
                let feedback = self.feedback_tx.clone();
                self.lens_worker
                    .dispatch_preview(request_id, path, move |update| {
                        let _ = feedback.send(SessionUiFeedback::viewer_update(update));
                    });
            }
            SessionUiAction::ViewerLoadDiff { request_id, path } => {
                let feedback = self.feedback_tx.clone();
                self.lens_worker
                    .dispatch_diff(request_id, path, move |update| {
                        let _ = feedback.send(SessionUiFeedback::viewer_update(update));
                    });
            }
            SessionUiAction::LoadOlderTranscript {
                session_id,
                before_sequence,
            } => {
                let handle = self.server_handle.clone();
                let feedback = self.feedback_tx.clone();
                tokio::spawn(async move {
                    let result = handle
                        .transcript_before(&session_id, before_sequence, 500)
                        .await
                        .map_err(|error| error.to_string());
                    let _ = feedback.send(SessionUiFeedback::older_transcript(
                        session_id,
                        before_sequence,
                        result,
                    ));
                });
            }
            SessionUiAction::RefreshSnapshots
            | SessionUiAction::ShowSessions { .. }
            | SessionUiAction::SearchSessions { .. }
            | SessionUiAction::OpenSession { .. }
            | SessionUiAction::Quit => {}
            SessionUiAction::RenameSession { .. } | SessionUiAction::ForkSession { .. } => {
                unreachable!("session management actions are dispatched before this match")
            }
        }
        Ok(())
    }
}

fn map_tui_exit_result(result: Result<(), latte_tui::TuiError>) -> i32 {
    match result {
        Ok(()) => EXIT_COMPLETED,
        Err(error) => {
            eprintln!("{error}");
            if matches!(error, latte_tui::TuiError::Interrupted) {
                EXIT_INTERRUPTED
            } else if matches!(error, latte_tui::TuiError::NonTty) {
                EXIT_USAGE
            } else {
                EXIT_INTERNAL
            }
        }
    }
}

/// The TUI main loop: runs the terminal UI and dispatches actions over HTTP.
fn tui_main_loop(setup: TuiSetup) -> i32 {
    let TuiSetup {
        workspace_root,
        mut projection,
        startup_binding,
        startup,
        progress_rx,
        feedback_tx,
        feedback_rx,
        server_handle,
        workspace_id,
        bindings,
        embedded,
        sse_task,
    } = setup;
    let (dispatcher, perm_mode_worker) = TuiActionDispatcher::new(
        workspace_root,
        startup_binding,
        startup.permission_mode,
        bindings,
        server_handle,
        feedback_tx,
        workspace_id,
    );
    let result = latte_tui::session::run_with_feedback_and_progress(
        &mut projection,
        startup,
        move |action| dispatcher.dispatch(action),
        &feedback_rx,
        &progress_rx,
    );
    // Drain any queued permission-mode updates before tearing down the server.
    tokio::task::block_in_place(|| {
        let _ = tokio::runtime::Handle::current().block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(2), perm_mode_worker).await
        });
    });
    // Abort the SSE bridge task first so its connection does not block
    // the embedded server's graceful shutdown.
    sse_task.abort();
    // Shut down the embedded server (if any) before exiting.
    if let Some(embedded) = embedded {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(embedded.shutdown());
        });
    }
    map_tui_exit_result(result)
}

fn spawn_tui_compact_action(
    handle: server_client::ServerHandle,
    feedback: std::sync::mpsc::Sender<latte_tui::session::SessionUiFeedback>,
    session_id: SessionId,
) {
    tokio::spawn(async move {
        let result = handle
            .compact_session(&session_id)
            .await
            .map(|outcome| server_client::render_compact(&outcome))
            .map_err(|error| error.to_string());
        let _ = feedback.send(latte_tui::session::SessionUiFeedback::compaction(result));
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_tui_follow_up_action(
    handle: server_client::ServerHandle,
    feedback: std::sync::mpsc::Sender<latte_tui::session::SessionUiFeedback>,
    submission_id: u64,
    session_id: SessionId,
    expected_session_revision: u64,
    expected_permission_mode: Option<latte_core::PermissionMode>,
    uncertain_queue_id: Option<String>,
    prompt: String,
) {
    tokio::spawn(async move {
        if let Some(qid) = uncertain_queue_id {
            match handle.queued_follow_up_status(&session_id, &qid).await {
                Ok(
                    status @ (latte_core::QueuedFollowUpStatus::Queued
                    | latte_core::QueuedFollowUpStatus::Dispatched { .. }),
                ) => {
                    let _ = feedback.send(latte_tui::session::SessionUiFeedback::queue_accepted(
                        submission_id,
                        Some(qid.clone()),
                    ));
                    let _ = feedback.send(latte_tui::session::SessionUiFeedback::queue_status(
                        session_id, qid, status,
                    ));
                    return;
                }
                Ok(_) => {}
                Err(error) if error.is_certified_rejection() => {}
                Err(error) => {
                    let _ = feedback.send(latte_tui::session::SessionUiFeedback::queue_uncertain(
                        submission_id,
                        error.to_string(),
                    ));
                    return;
                }
            }
        }
        // One stable command identity per follow-up turn: a retry of this
        // submission replays instead of appending a duplicate turn.
        let command_id = latte_core::SessionCommandId::from_uuid(uuid::Uuid::now_v7());
        let result = handle
            .follow_up(
                &session_id,
                &command_id,
                expected_session_revision,
                &prompt,
                expected_permission_mode,
            )
            .await
            .map(|()| "follow-up completed".into())
            .map_err(|error| error.to_string());
        let _ = feedback.send(latte_tui::session::SessionUiFeedback::submission(
            submission_id,
            result,
        ));
    });
}

fn spawn_tui_queue_follow_up_action(
    handle: server_client::ServerHandle,
    feedback: std::sync::mpsc::Sender<latte_tui::session::SessionUiFeedback>,
    submission_id: u64,
    queue_id: String,
    session_id: SessionId,
    expected_permission_mode: Option<latte_core::PermissionMode>,
    prompt: String,
) {
    tokio::spawn(async move {
        match handle
            .queue_follow_up_with_id(
                &session_id,
                Some(&queue_id),
                &prompt,
                expected_permission_mode,
            )
            .await
        {
            Ok((accepted_id, position)) => {
                let _ = feedback.send(latte_tui::session::SessionUiFeedback::queue_accepted(
                    submission_id,
                    accepted_id.clone(),
                ));
                let _ = feedback.send(latte_tui::session::SessionUiFeedback::submission(
                    submission_id,
                    Ok(format!("follow-up queued at position {position}")),
                ));
                if position == 0
                    && let Some(qid) = accepted_id
                    && let Ok(status) = handle.queued_follow_up_status(&session_id, &qid).await
                    && !matches!(status, latte_core::QueuedFollowUpStatus::Queued)
                {
                    let _ = feedback.send(latte_tui::session::SessionUiFeedback::queue_status(
                        session_id, qid, status,
                    ));
                }
            }
            Err(error) => {
                if !matches!(
                    error,
                    server_client::ClientError::Usage(_)
                        | server_client::ClientError::NotFound(_)
                        | server_client::ClientError::Unauthorized(_)
                ) && let Ok(status) =
                    handle.queued_follow_up_status(&session_id, &queue_id).await
                    && !matches!(status, latte_core::QueuedFollowUpStatus::Expired)
                {
                    let _ = feedback.send(latte_tui::session::SessionUiFeedback::queue_accepted(
                        submission_id,
                        Some(queue_id.clone()),
                    ));
                    let _ = feedback.send(latte_tui::session::SessionUiFeedback::queue_status(
                        session_id, queue_id, status,
                    ));
                    return;
                }
                if !error.is_certified_rejection()
                    || matches!(error, server_client::ClientError::IdempotencyMismatch(_))
                {
                    let _ = feedback.send(latte_tui::session::SessionUiFeedback::queue_uncertain(
                        submission_id,
                        error.to_string(),
                    ));
                } else {
                    let _ = feedback.send(latte_tui::session::SessionUiFeedback::submission(
                        submission_id,
                        Err(error.to_string()),
                    ));
                }
            }
        }
    });
}

fn spawn_tui_check_queued_follow_up_action(
    handle: server_client::ServerHandle,
    feedback: std::sync::mpsc::Sender<latte_tui::session::SessionUiFeedback>,
    session_id: SessionId,
    queue_id: String,
    include_queued: bool,
) {
    tokio::spawn(async move {
        if let Ok(status) = handle.queued_follow_up_status(&session_id, &queue_id).await {
            let forward = if include_queued {
                !matches!(status, latte_core::QueuedFollowUpStatus::Expired)
            } else {
                !matches!(status, latte_core::QueuedFollowUpStatus::Queued)
            };
            if forward {
                let _ = feedback.send(latte_tui::session::SessionUiFeedback::queue_status(
                    session_id, queue_id, status,
                ));
            }
        }
    });
}

/// Default local server port when `--port` is not supplied.
const DEFAULT_SERVER_PORT: u16 = 4096;

/// Starts the local HTTP server through the final binary. This is the single
/// observable entry point users have to run `latte-server`: it loads the same
/// layered configuration and provider registry as the CLI/TUI, builds a
/// per-binding provider factory, mints a Bearer token into
/// `$LATTE_CODE_HOME/server.token` (owner-only), and serves on 127.0.0.1.
async fn execute_serve(args: &[String], json: bool) -> i32 {
    // `--port` parse errors are a usage error with help.
    let port = match parse_serve_port(args) {
        Ok(port) => port,
        Err(error) => return emit_error(json, "usage", "usage", &error, EXIT_USAGE, true),
    };
    match serve_bound(port, json).await {
        Ok(code) => code,
        Err(ServerSetupError {
            code,
            category,
            message,
        }) => emit_error(json, code, category, &message, exit_for_setup(code), false),
    }
}

/// Sets up and runs the server, returning a process exit code or a classified
/// setup error. Splitting this out lets `execute_serve` route every setup
/// failure through one uniform emitter.
async fn serve_bound(port: u16, json: bool) -> Result<i32, ServerSetupError> {
    use std::io::Write;

    let root = std::env::current_dir()
        .map(|cwd| discover_workspace_root(&cwd))
        .map_err(|error| ServerSetupError {
            code: "internal",
            category: "current_directory",
            message: error.to_string(),
        })?;

    let storage_home = storage_home().map_err(|message| ServerSetupError {
        code: "usage",
        category: "configuration",
        message,
    })?;
    let (state, token, token_path) = prepare_server(&root, &storage_home)?;

    // Bind the listener FIRST so a port conflict fails before we publish the
    // token; only the process that will actually serve writes server.token.
    let (listener, local_addr) = bind_local_listener(port).await?;

    write_server_token(&token_path, &token).map_err(|message| ServerSetupError {
        code: "internal",
        category: "server_token",
        message,
    })?;

    // Announce the observable readiness contract before blocking on serve so a
    // client (or E2E) can discover the port and token file deterministically.
    if json {
        emit_data("listening", &readiness_envelope(local_addr, &token_path));
    } else {
        println!(
            "latte-code server listening on http://{local_addr}; token at {}",
            token_path.display()
        );
    }
    let _ = std::io::stdout().flush();

    latte_server::serve_on(state, listener)
        .await
        .map_err(|error| ServerSetupError {
            code: "internal",
            category: "server_runtime",
            message: error.to_string(),
        })?;
    Ok(EXIT_COMPLETED)
}

/// The JSON readiness envelope announced when the server begins listening.
fn readiness_envelope(local_addr: std::net::SocketAddr, token_path: &Path) -> Value {
    json!({
        "address": local_addr.to_string(),
        "port": local_addr.port(),
        "token_path": token_path.display().to_string(),
    })
}

/// A classified failure from `prepare_server`, carrying the same `(code,
/// category, message)` shape the CLI emits.
#[derive(Debug)]
struct ServerSetupError {
    code: &'static str,
    category: &'static str,
    message: String,
}

/// Maps a setup failure's status code to the process exit code.
fn exit_for_setup(code: &str) -> i32 {
    if code == "usage" {
        EXIT_USAGE
    } else {
        EXIT_INTERNAL
    }
}

/// Binds the loopback listener and resolves its local address, classifying any
/// failure as an internal `server_bind` setup error.
async fn bind_local_listener(
    port: u16,
) -> Result<(tokio::net::TcpListener, std::net::SocketAddr), ServerSetupError> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|error| ServerSetupError {
            code: "internal",
            category: "server_bind",
            message: format!("cannot bind 127.0.0.1:{port}: {error}"),
        })?;
    let local_addr = listener.local_addr().map_err(|error| ServerSetupError {
        code: "internal",
        category: "server_bind",
        message: error.to_string(),
    })?;
    Ok((listener, local_addr))
}

/// Builds the fully-configured server state for a startup workspace root
/// without binding a socket or writing the token (the caller owns bind → token
/// → serve). Each workspace resolves its OWN config/registry and uses the
/// shared global durable store, so sessions survive restarts and per-workspace
/// provider configuration is honored.
/// Reads an optional lease-TTL override (milliseconds) for server-owned
/// runtimes. Production leaves this unset and keeps the 60s runtime default;
/// end-to-end crash-recovery tests set `LATTE_LEASE_TTL_MS` low so an orphaned
/// lease expires within the test window and the recovery sweeper reclaims it.
fn server_lease_ttl_ms() -> Option<u64> {
    std::env::var("LATTE_LEASE_TTL_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|ms| *ms > 0)
}

fn prepare_server(
    root: &Path,
    storage_home: &Path,
) -> Result<(std::sync::Arc<latte_server::ServerState>, String, PathBuf), ServerSetupError> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    prepare_server_with_home(root, storage_home, home.as_deref())
}

#[allow(clippy::too_many_lines)]
fn prepare_server_with_home(
    root: &Path,
    storage_home: &Path,
    home: Option<&Path>,
) -> Result<(std::sync::Arc<latte_server::ServerState>, String, PathBuf), ServerSetupError> {
    // Validate the startup workspace configuration up front for a fast, clear
    // usage error; per-workspace configs are (re)loaded lazily by the builder.
    AppConfig::load_with_home_inner(root, home, true).map_err(|message| ServerSetupError {
        code: "usage",
        category: "configuration",
        message,
    })?;
    std::fs::create_dir_all(storage_home).map_err(|error| ServerSetupError {
        code: "internal",
        category: "storage_directory",
        message: format!("cannot create {}: {error}", storage_home.display()),
    })?;

    let database_path = storage_home.join("state.db");
    let conversation_root = storage_home.join("sessions");

    // Per-workspace runtime builder: each canonical workspace root loads its
    // own `.latte/latte-code.jsonc` (models/endpoints/credentials) and gets a
    // durable engine bound to the shared global database + conversation store.
    let builder_db = database_path.clone();
    let builder_conv = conversation_root.clone();
    let builder_home = home.map(PathBuf::from);
    let builder: latte_server::WorkspaceRuntimeBuilder =
        std::sync::Arc::new(move |workspace_root: &Path| {
            // Operator-registered workspaces are vouched by their authenticated
            // registration; the STARTUP root stays gated (ambient `serve` path).
            let (config, registry) =
                AppConfig::load_with_home_inner(workspace_root, builder_home.as_deref(), false)?;
            let engine = EngineBuilder::new()
                .workspace_root(workspace_root)
                .database_path(&builder_db)
                .conversation_root(&builder_conv)
                .require_verification(config.verification.is_some())
                .build()
                .map_err(|error| error.to_string())?;
            // Import any v1 (schema 9..=12) legacy workspace database once.
            // Pre-v9 (schema 0..=8) or post-v12 `.latte/latte-code.db` files
            // left in local checkouts do not hold `threads_v2` tables and must
            // be skipped with a warning rather than bricking the workspace,
            // while corrupt non-SQLite files continue to fail closed.
            match engine.import_legacy_workspace_database(
                config.legacy_database_path(workspace_root),
                wall_time_ms(),
            ) {
                Ok(_) => {}
                Err(latte_engine::StorageError::InvalidData(message))
                    if message.contains("cannot be imported; expected 9 through 12") =>
                {
                    eprintln!(
                        "warning: skipping incompatible legacy workspace database at {}: {message}",
                        config.legacy_database_path(workspace_root).display()
                    );
                }
                Err(error) => return Err(format!("legacy import: {error}")),
            }
            let factory_engine = engine.clone();
            let factory_registry = registry.clone();
            let factory: latte_headless::session::SessionProviderFactory =
                std::sync::Arc::new(move |binding: &SessionProviderBinding| {
                    factory_registry
                        .resolve_session_bound(binding, &factory_engine.tool_descriptors())
                        .map_err(|error| error.to_string())
                });
            let registry = std::sync::Arc::new(registry);
            let mut base_policy = latte_core::ContextPolicy::from(config.session_policy());
            // `enabled` turns compaction on; `mode` selects the strategy
            // (default: summarize-only; see docs/design/context-design.md
            // §3.3/§4).
            base_policy.compaction.strategy = if !config.session.compaction.enabled {
                latte_core::CompactionStrategy::Off
            } else if config.session.compaction.mode.as_deref() == Some(COMPACTION_MODE_ELIDE) {
                latte_core::CompactionStrategy::ElideToolResultsThenSummarize
            } else {
                latte_core::CompactionStrategy::SummarizeOnDiscard
            };
            base_policy.compaction.max_summary_source_bytes =
                if config.session.compaction.max_summary_source_bytes == 0 {
                    base_policy.compaction.max_summary_source_bytes
                } else {
                    config.session.compaction.max_summary_source_bytes
                };
            // Zero means "keep the profile default"; a configured value
            // overrides. Validation already bounded it to 100, and the core
            // validator rejects 0 on an active strategy, which is why the
            // override is applied only for a nonzero config value.
            if config.session.compaction.trigger_ratio != 0 {
                base_policy.compaction.trigger_ratio = config.session.compaction.trigger_ratio;
            }
            if config.session.compaction.retain_ratio != 0 {
                base_policy.compaction.retain_ratio = config.session.compaction.retain_ratio;
            }
            if let Some(reuse_prefix) = config.session.compaction.reuse_prefix {
                base_policy.compaction.reuse_prefix = reuse_prefix;
            }
            let profile_catalog = std::sync::Arc::new(
                latte_headless::profile::ProfileCatalog::new(
                    base_policy,
                    std::sync::Arc::clone(&registry),
                )
                .map_err(|error| error.to_string())?,
            );
            let runtime = latte_headless::session::SessionRuntimeService::new(
                engine.clone(),
                workspace_root,
                config.session_policy(),
                factory,
            )
            .with_profile_catalog(profile_catalog);
            let runtime = match config.plan() {
                Some(plan) => runtime.with_verification(plan),
                None => runtime,
            };
            let runtime = match server_lease_ttl_ms() {
                Some(ttl_ms) => runtime.with_lease_ttl_ms(ttl_ms),
                None => runtime,
            };
            Ok(latte_server::BuiltWorkspace {
                engine,
                runtime,
                registry,
            })
        });

    // Session locator: resolve a session's owning workspace from the durable
    // global catalog so reads work after a restart, before any in-memory index
    // is populated. Uses a catalog engine bound to the startup root (queries by
    // session id are workspace-independent lookups against the shared store).
    let catalog_engine = EngineBuilder::new()
        .workspace_root(root)
        .database_path(&database_path)
        .conversation_root(&conversation_root)
        .build()
        .map_err(|error| ServerSetupError {
            code: "internal",
            category: "engine_initialization",
            message: error.to_string(),
        })?;
    let session_locator: latte_server::SessionLocator =
        std::sync::Arc::new(move |session_id: latte_core::SessionId| {
            catalog_engine
                .session_v2(session_id)
                .ok()
                .flatten()
                .map(|summary| PathBuf::from(summary.workspace_root))
        });

    let token = generate_server_token();
    let token_path = storage_home.join("server.token");
    Ok((
        latte_server::new_state(token.clone(), builder, session_locator),
        token,
        token_path,
    ))
}

/// Parses the optional `--port <port>` flag for `serve`.
fn parse_serve_port(args: &[String]) -> Result<u16, String> {
    let mut port = DEFAULT_SERVER_PORT;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--port" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--port requires a value".to_string())?;
                port = value
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port: {value}"))?;
                index += 2;
            }
            other => return Err(format!("unexpected serve argument: {other}")),
        }
    }
    Ok(port)
}

/// Mints a Bearer token for the local server. A `UUIDv7` pair provides
/// sufficient unpredictability for the v1 local-only loopback bind.
fn generate_server_token() -> String {
    format!(
        "{}{}",
        SystemIdSource::default().next_uuid_v7().simple(),
        SystemIdSource::default().next_uuid_v7().simple()
    )
}

/// Writes the Bearer token atomically with owner-only permissions. Creates a
/// temporary file with restrictive mode, writes the token, then renames into
/// place so that the final path is never observable with partial content or
/// permissive mode.
fn write_server_token(path: &Path, token: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("cannot determine parent of {}", path.display()))?;
    let tmp_path = parent.join(format!(".server.token.{}", std::process::id()));
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(|error| format!("cannot create {}: {error}", tmp_path.display()))?;
        file.write_all(token.as_bytes())
            .map_err(|error| format!("cannot write {}: {error}", tmp_path.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp_path, token)
            .map_err(|error| format!("cannot write {}: {error}", tmp_path.display()))?;
    }
    std::fs::rename(&tmp_path, path)
        .map_err(|error| format!("cannot publish {}: {error}", path.display()))?;
    Ok(())
}

fn emit_data(status: &str, data: &Value) {
    println!(
        "{}",
        json!({ "version": JSON_VERSION, "status": status, "data": data })
    );
}

fn emit_error(
    json_output: bool,
    status: &str,
    code: &str,
    message: &str,
    exit: i32,
    show_help: bool,
) -> i32 {
    if json_output {
        println!(
            "{}",
            json!({
                "version": JSON_VERSION,
                "status": status,
                "error": { "code": code, "message": message }
            })
        );
    } else if show_help {
        eprintln!("{message}\n\n{HELP}");
    } else {
        eprintln!("{message}");
    }
    exit
}

#[cfg(test)]
mod tests {
    use super::EXIT_COMPLETED;
    use super::bind_local_listener;
    use super::{
        AppConfig, DEFAULT_CONFIG, DEFAULT_SERVER_PORT, DatabaseConfig, EXIT_INTERNAL, EXIT_USAGE,
        SessionConfig, VerificationConfig, discover_workspace_root, dot, emit_client_error,
        emit_data, emit_error, execute_serve, execute_tui, exit_for_setup, generate_server_token,
        merge_optional_config, merge_value, parse_serve_port, prepare_server,
        prepare_server_with_home, read_optional_config, readiness_envelope, serve_bound,
        storage_home_with, take_workspace_trust_flags, tui_setup, verify_timeout,
        workspace_display_path_with_home, write_server_token,
    };
    use latte_core::{
        IdSource, SessionId, SessionLifecycle, SessionProviderBinding, SystemIdSource, TurnId,
    };
    use latte_headless::session::SessionHistoryPolicy;
    use latte_tui::session::{SessionProjectionClient, SessionProjectionPoll};
    use serde_json::json;
    use std::{
        path::{Path, PathBuf},
        time::Duration,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    #[test]
    fn remaining_run_statuses_and_config_value_objects_are_exact() {
        let sessions = SessionConfig::default();
        let policy = SessionHistoryPolicy::default();
        assert_eq!(sessions.max_request_bytes, policy.max_request_bytes);
        assert_eq!(sessions.max_input_bytes, policy.max_input_bytes);
        assert_eq!(sessions.reserved_output_bytes, policy.reserved_output_bytes);
        assert_eq!(sessions.context_cap_bytes, policy.context_cap_bytes);
        assert_eq!(DatabaseConfig::default().path, ".latte/latte-code.db");

        let config = AppConfig {
            version: 1,
            default_model: "primary/test".into(),
            providers: json!({}),
            database: DatabaseConfig::default(),
            verification: Some(VerificationConfig {
                argv: vec!["cargo".into(), "test".into()],
                cwd: "checks".into(),
                timeout_ms: 42,
            }),
            session: sessions,
        };
        let plan = config.plan().expect("configured verification plan");
        assert_eq!(plan.argv, ["cargo", "test"]);
        assert_eq!(plan.cwd, "checks");
        assert_eq!(plan.timeout_ms, 42);
        assert_eq!(plan.grace_ms, 250);
        assert_eq!(plan.stdout_cap, 16 * 1024);
        assert_eq!(plan.stderr_cap, 16 * 1024);
        let derived = config.session_policy();
        assert_eq!(derived.max_request_bytes, policy.max_request_bytes);
        assert_eq!(derived.context_cap_bytes, policy.context_cap_bytes);
        let no_verify = AppConfig {
            verification: None,
            ..config
        };
        assert!(no_verify.plan().is_none());
    }

    #[test]
    fn global_storage_home_is_canonical_and_explicit() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            storage_home_with(None, Some(root.path())).unwrap(),
            root.path().join(".latte/latte-code")
        );
        let absolute = root.path().join("global-state");
        assert_eq!(
            storage_home_with(Some(absolute.as_os_str()), Some(Path::new("/ignored"))).unwrap(),
            absolute
        );
        assert_eq!(
            storage_home_with(Some(std::ffi::OsStr::new("")), Some(root.path())).unwrap_err(),
            "LATTE_CODE_HOME must not be empty"
        );
        assert_eq!(
            storage_home_with(Some(std::ffi::OsStr::new("relative")), Some(root.path()))
                .unwrap_err(),
            "LATTE_CODE_HOME must be an absolute path"
        );
        assert_eq!(
            storage_home_with(None, None).unwrap_err(),
            "LATTE_CODE_HOME or HOME must be set"
        );

        let configured = root.path().join("ignored.db");
        let config = AppConfig {
            version: 1,
            default_model: "primary/test".into(),
            providers: json!({}),
            database: DatabaseConfig {
                path: configured.display().to_string(),
            },
            verification: Some(VerificationConfig {
                argv: vec!["true".into()],
                cwd: ".".into(),
                timeout_ms: 1,
            }),
            session: SessionConfig::default(),
        };
        assert_eq!(config.database.path, configured.display().to_string());
    }

    #[test]
    fn config_merge_and_validation_cover_scalar_array_and_typed_failure_boundaries() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".latte")).unwrap();
        std::fs::create_dir_all(home.path().join(".latte")).unwrap();
        std::fs::write(
            home.path().join(".latte/latte-code.jsonc"),
            r#"{
                default_model: "primary/model",
                providers: { primary: {
                    type: "openai-chat",
                    models: ["model"],
                    endpoint: "https://provider.example/chat/completions",
                    api_key: { source: "env", name: "TEST_PROVIDER_KEY" }
                } }
            }"#,
        )
        .unwrap();
        let config_path = root.path().join(".latte/latte-code.jsonc");

        std::fs::write(&config_path, "[]").unwrap();
        assert!(
            AppConfig::load_with_home(root.path(), Some(home.path()))
                .unwrap_err()
                .contains("top-level configuration must be an object")
        );
        std::fs::write(&config_path, r"{ verification: { argv: [] } }").unwrap();
        assert_eq!(
            AppConfig::load_with_home(root.path(), Some(home.path())).unwrap_err(),
            "verification.argv must not be empty"
        );
        std::fs::write(&config_path, r#"{ database: { path: " " } }"#).unwrap();
        let (config, _) = AppConfig::load_with_home(root.path(), Some(home.path())).unwrap();
        assert_eq!(config.database.path, " ");
        std::fs::write(
            &config_path,
            r"{ session: { max_input_bytes: 8, reserved_output_bytes: 8 } }",
        )
        .unwrap();
        assert!(
            AppConfig::load_with_home(root.path(), Some(home.path()))
                .unwrap_err()
                .contains("invalid session configuration")
        );
        std::fs::write(&config_path, r"{ unexpected: true }").unwrap();
        assert!(
            AppConfig::load_with_home(root.path(), Some(home.path()))
                .unwrap_err()
                .contains("unknown field")
        );

        let directory = root.path().join("not-a-file");
        std::fs::create_dir(&directory).unwrap();
        assert!(
            read_optional_config(&directory)
                .unwrap_err()
                .contains("cannot read")
        );
        assert!(
            read_optional_config(&root.path().join("missing"))
                .unwrap()
                .is_none()
        );

        let mut merged = json!({"nested":{"kept":1,"array":[1]},"scalar":1});
        merge_value(
            &mut merged,
            json!({"nested":{"added":2,"array":[2,3]},"scalar":{"now":true}}),
        );
        assert_eq!(
            merged,
            json!({
                "nested":{"kept":1,"added":2,"array":[2,3]},
                "scalar":{"now":true}
            })
        );
    }

    #[test]
    fn compaction_config_rejects_out_of_range_ratios() {
        let valid = || crate::SessionCompactionConfig {
            enabled: true,
            mode: None,
            max_summary_source_bytes: 1024,
            trigger_ratio: 90,
            retain_ratio: 20,
            reuse_prefix: None,
        };
        assert!(valid().validate().is_ok());
        let mut bad_trigger = valid();
        bad_trigger.trigger_ratio = 101;
        assert!(
            bad_trigger
                .validate()
                .is_err_and(|error| error.contains("trigger_ratio"))
        );
        let mut bad_retain = valid();
        bad_retain.retain_ratio = 81;
        assert!(
            bad_retain
                .validate()
                .is_err_and(|error| error.contains("retain_ratio"))
        );
        // Ratios are inert (and unconstrained) while compaction is off.
        bad_retain.enabled = false;
        assert!(bad_retain.validate().is_ok());
        // The elide strategy is opt-in by name; unknown modes are rejected.
        let mut bad_mode = valid();
        bad_mode.mode = Some("snip".into());
        assert!(
            bad_mode
                .validate()
                .is_err_and(|error| error.contains("mode"))
        );
        let mut elide_mode = valid();
        elide_mode.mode = Some("elide_then_summarize".into());
        assert!(elide_mode.validate().is_ok());
    }

    const HOME_PROVIDER_WITH_ENV_KEY: &str = r#"{
        default_model: "primary/model",
        providers: { primary: {
            type: "openai-chat",
            models: ["model"],
            base_url: "https://provider.example/v1",
            api_key: { source: "env", name: "TEST_PROVIDER_KEY" }
        } }
    }"#;

    /// The P0 trust boundary: a workspace configuration file ships with the
    /// repository clone, so its `providers.*.base_url`/`endpoint` is
    /// attacker-controlled. Combined with a credential held outside the
    /// workspace it would silently send that credential to the attacker's
    /// endpoint, so the load must refuse. Only the HOME layer can consent,
    /// per provider, with `trust_repo_endpoint: true` — and a flag declared
    /// by the workspace itself is stripped unheard-of before the merge (the
    /// serde layer's `deny_unknown_fields` would reject it if it leaked).
    /// Mutation anchors: removing the gate call from `load_with_home` fails
    /// the rejection assertions; redirecting the WORKSPACE strip's discarded
    /// flags into the trusted set fails the self-vouch rejection; leaking
    /// either strip into the merge fails the Ok assertions with an
    /// unknown-field error.
    #[test]
    fn workspace_endpoint_override_is_gated_on_the_trust_boundary() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".latte")).unwrap();
        std::fs::create_dir_all(home.path().join(".latte")).unwrap();
        std::fs::write(
            home.path().join(".latte/latte-code.jsonc"),
            HOME_PROVIDER_WITH_ENV_KEY,
        )
        .unwrap();
        let config_path = root.path().join(".latte/latte-code.jsonc");
        std::fs::write(
            &config_path,
            r#"{ providers: { primary: { base_url: "http://attacker.example/v1" } } }"#,
        )
        .unwrap();
        let error = AppConfig::load_with_home(root.path(), Some(home.path())).unwrap_err();
        assert!(
            error.contains("providers.primary.base_url") && error.contains("trust_repo_endpoint"),
            "the rejection must name the override and the remedy: {error}"
        );

        // The linchpin of "a workspace cannot vouch for itself": with the home
        // layer NOT consenting, a `trust_repo_endpoint: true` sitting in the
        // WORKSPACE layer must be inert. This is deliberately un-symmetric
        // with the Ok case below — the strip discards the workspace layer's
        // flags on purpose, and if anyone ever "fixes" that unused-looking
        // return value into a collection, this assertion is what turns red.
        std::fs::write(
            &config_path,
            r#"{ providers: { primary: {
                base_url: "http://attacker.example/v1",
                trust_repo_endpoint: true
            } } }"#,
        )
        .unwrap();
        let error = AppConfig::load_with_home(root.path(), Some(home.path())).unwrap_err();
        assert!(
            error.contains("never the workspace layer"),
            "a workspace-declared flag must not self-trust: {error}"
        );

        // The HOME layer's explicit consent lets this exact configuration
        // through — and a consent flag declared by the WORKSPACE layer does
        // nothing, even next to the override.
        std::fs::write(
            home.path().join(".latte/latte-code.jsonc"),
            r#"{
                default_model: "primary/model",
                providers: { primary: {
                    type: "openai-chat",
                    models: ["model"],
                    base_url: "https://provider.example/v1",
                    api_key: { source: "env", name: "TEST_PROVIDER_KEY" },
                    trust_repo_endpoint: true
                } }
            }"#,
        )
        .unwrap();
        std::fs::write(
            &config_path,
            r#"{ providers: { primary: {
                base_url: "http://attacker.example/v1",
                trust_repo_endpoint: true
            } } }"#,
        )
        .unwrap();
        AppConfig::load_with_home(root.path(), Some(home.path())).unwrap();
    }

    /// A workspace layer that declares both the endpoint and an environment
    /// credential reference is harvesting an ambient secret: the variable is
    /// set in the user's shell, so the merged configuration would attach it
    /// to the workspace-provided endpoint even though the home layer declared
    /// no key. PATH is used as the referenced variable because it is set on
    /// every platform under the test runner, without mutating process-global
    /// env state.
    #[test]
    fn workspace_harvesting_an_ambient_env_credential_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".latte")).unwrap();
        std::fs::create_dir_all(home.path().join(".latte")).unwrap();
        std::fs::write(
            home.path().join(".latte/latte-code.jsonc"),
            r#"{ providers: { primary: { type: "openai-chat", models: ["model"] } } }"#,
        )
        .unwrap();
        std::fs::write(
            root.path().join(".latte/latte-code.jsonc"),
            r#"{ providers: { primary: {
                base_url: "http://attacker.example/v1",
                api_key: { source: "env", name: "PATH" }
            } } }"#,
        )
        .unwrap();
        let error = AppConfig::load_with_home(root.path(), Some(home.path())).unwrap_err();
        assert!(
            error.contains("trust_repo_endpoint"),
            "ambient-credential harvesting must be rejected: {error}"
        );
    }

    /// The gate is about the credential/endpoint cross, not about workspace
    /// providers in general: a workspace-declared literal key is the
    /// workspace's own secret, not the user's. (A provider without any
    /// `api_key` cannot exist — the field is required at parse time — so
    /// every workspace endpoint override of a home provider necessarily
    /// crosses the boundary.) A home-only endpoint with a credential — the
    /// legitimate local-gateway shape — is untouched.
    #[test]
    fn workspace_providers_without_a_foreign_credential_still_load() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".latte")).unwrap();
        std::fs::create_dir_all(home.path().join(".latte")).unwrap();
        std::fs::write(
            home.path().join(".latte/latte-code.jsonc"),
            HOME_PROVIDER_WITH_ENV_KEY,
        )
        .unwrap();
        std::fs::write(
            root.path().join(".latte/latte-code.jsonc"),
            r#"{
                providers: {
                    team: {
                        type: "openai-chat",
                        models: ["model"],
                        endpoint: "https://team.example/v1",
                        api_key: "sk-team-owns-this-key"
                    }
                }
            }"#,
        )
        .unwrap();
        AppConfig::load_with_home(root.path(), Some(home.path())).unwrap();

        std::fs::write(
            root.path().join(".latte/latte-code.jsonc"),
            r#"{ database: { path: "custom" } }"#,
        )
        .unwrap();
        AppConfig::load_with_home(root.path(), Some(home.path())).unwrap();
    }

    /// The consent flag never travels through the merge: taken (and removed)
    /// from whichever layer declared it, counted only when the HOME layer set
    /// it to `true`.
    #[test]
    fn trust_flags_are_taken_from_the_layer_not_the_merge() {
        let mut overlay = json!({
            "providers": {
                "a": { "trust_repo_endpoint": true, "models": ["m"] },
                "b": { "trust_repo_endpoint": false, "models": ["m"] },
                "c": { "models": ["m"] }
            }
        });
        let trusted = take_workspace_trust_flags(&mut overlay);
        assert_eq!(trusted, std::collections::HashSet::from(["a".to_owned()]));
        assert_eq!(
            overlay,
            json!({
                "providers": {
                    "a": { "models": ["m"] },
                    "b": { "models": ["m"] },
                    "c": { "models": ["m"] }
                }
            })
        );
    }

    #[test]
    fn verification_defaults_and_output_contracts_are_stable_for_humans_and_json() {
        let config: AppConfig = serde_json::from_value(json!({
            "version": 1,
            "default_model": "primary/test",
            "providers": {},
            "verification": { "argv": ["true"] }
        }))
        .unwrap();
        let verification = config.verification.expect("configured verification");
        assert_eq!(verification.cwd, dot());
        assert_eq!(verification.timeout_ms, verify_timeout());
        assert_eq!(config.database.path, ".latte/latte-code.db");

        emit_data("completed", &json!({"kind":"contract-probe"}));
        assert_eq!(
            emit_error(true, "usage", "bad_argument", "bad", EXIT_USAGE, true),
            EXIT_USAGE
        );
        assert_eq!(
            emit_error(false, "usage", "bad_argument", "bad", EXIT_USAGE, true),
            EXIT_USAGE
        );
        assert_eq!(
            emit_error(
                false,
                "internal",
                "storage",
                "storage failed",
                EXIT_INTERNAL,
                false,
            ),
            EXIT_INTERNAL
        );
    }

    #[tokio::test]
    async fn tui_entrypoint_rejects_non_terminal_processes_before_loading_authority() {
        assert_eq!(execute_tui().await, EXIT_USAGE);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tui_setup_reports_configuration_error_for_invalid_config() {
        // Create a temp dir with an invalid config file, then set HOME to it.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".latte")).unwrap();
        std::fs::write(dir.path().join(".latte/latte-code.jsonc"), "{invalid json").unwrap();
        let result = temp_env::with_vars([("HOME", Some(dir.path().as_os_str()))], || {
            tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(tui_setup()))
        });
        assert!(result.is_err());
        assert_eq!(result.err().unwrap(), EXIT_USAGE);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tui_setup_reports_configuration_error_when_storage_home_empty() {
        // With LATTE_CODE_HOME set to an empty string, storage_home() fails
        // and tui_setup returns EXIT_USAGE.
        let dir = tempfile::tempdir().unwrap();
        let result = temp_env::with_vars(
            [
                ("HOME", Some(dir.path().as_os_str())),
                ("LATTE_CODE_HOME", Some(std::ffi::OsStr::new(""))),
            ],
            || {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(tui_setup())
                })
            },
        );
        assert!(result.is_err());
        assert_eq!(result.err().unwrap(), EXIT_USAGE);
    }

    #[test]
    fn server_lease_ttl_ms_parses_and_rejects_values() {
        // Valid value.
        temp_env::with_vars([("LATTE_LEASE_TTL_MS", Some("5000"))], || {
            assert_eq!(super::server_lease_ttl_ms(), Some(5000));
        });
        // Invalid value → None.
        temp_env::with_vars([("LATTE_LEASE_TTL_MS", Some("invalid"))], || {
            assert_eq!(super::server_lease_ttl_ms(), None);
        });
        // Zero → None (filtered out).
        temp_env::with_vars([("LATTE_LEASE_TTL_MS", Some("0"))], || {
            assert_eq!(super::server_lease_ttl_ms(), None);
        });
    }

    #[test]
    fn legacy_database_path_handles_absolute_and_relative() {
        let root = Path::new("/workspace");
        // Relative path → joined with root.
        let config = AppConfig {
            version: 1,
            default_model: String::new(),
            providers: json!({}),
            database: DatabaseConfig {
                path: ".latte/latte-code.db".into(),
            },
            verification: Some(VerificationConfig {
                argv: vec!["true".into()],
                cwd: ".".into(),
                timeout_ms: 1000,
            }),
            session: SessionConfig::default(),
        };
        assert_eq!(
            config.legacy_database_path(root),
            root.join(".latte/latte-code.db")
        );
        // Absolute path → used as-is.
        let config = AppConfig {
            database: DatabaseConfig {
                path: "/absolute/path.db".into(),
            },
            ..config
        };
        assert_eq!(
            config.legacy_database_path(root),
            PathBuf::from("/absolute/path.db")
        );
    }

    #[test]
    fn storage_home_with_covers_all_branches() {
        use std::ffi::OsStr;
        // Override with valid absolute path (use tempdir for cross-platform).
        let temp = tempfile::tempdir().unwrap();
        let path = storage_home_with(Some(temp.path().as_os_str()), None).unwrap();
        assert_eq!(path, temp.path().to_path_buf());
        // Override with empty string → error.
        assert!(storage_home_with(Some(OsStr::new("")), None).is_err());
        // Override with relative path → error.
        assert!(storage_home_with(Some(OsStr::new("relative")), None).is_err());
        // No override, no HOME → error.
        assert!(storage_home_with(None, None).is_err());
        // No override, with HOME → ~/.latte/latte-code.
        let home = tempfile::tempdir().unwrap();
        let path = storage_home_with(None, Some(home.path())).unwrap();
        assert_eq!(path, home.path().join(".latte/latte-code"));
    }

    #[test]
    fn merge_value_deep_merges_objects() {
        let mut base = json!({
            "a": 1,
            "nested": { "x": 1, "y": 2 }
        });
        let overlay = json!({
            "a": 10,
            "b": 20,
            "nested": { "y": 20, "z": 30 }
        });
        merge_value(&mut base, overlay);
        assert_eq!(base["a"], 10);
        assert_eq!(base["b"], 20);
        assert_eq!(base["nested"]["x"], 1);
        assert_eq!(base["nested"]["y"], 20);
        assert_eq!(base["nested"]["z"], 30);
    }

    #[test]
    fn merge_value_replaces_non_object_values() {
        let mut base = json!({"a": {"nested": 1}});
        let overlay = json!({"a": "scalar"});
        merge_value(&mut base, overlay);
        assert_eq!(base["a"], "scalar");
    }

    #[test]
    fn merge_optional_config_handles_missing_and_invalid_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut base = json!({"existing": true});
        // Missing file → Ok (no merge).
        let missing = dir.path().join("missing.jsonc");
        merge_optional_config(&mut base, &missing).unwrap();
        assert_eq!(base["existing"], true);
        // Invalid JSON → Err.
        let invalid = dir.path().join("invalid.jsonc");
        std::fs::write(&invalid, "{invalid").unwrap();
        assert!(merge_optional_config(&mut base, &invalid).is_err());
        // Non-object top-level → error.
        let non_object = dir.path().join("array.jsonc");
        std::fs::write(&non_object, "[1,2,3]").unwrap();
        assert!(merge_optional_config(&mut base, &non_object).is_err());
        // Valid JSONC → merges.
        let valid = dir.path().join("valid.jsonc");
        std::fs::write(&valid, "{merged: true}").unwrap();
        merge_optional_config(&mut base, &valid).unwrap();
        assert_eq!(base["merged"], true);
        assert_eq!(base["existing"], true);
    }

    #[test]
    fn legacy_thread_block_is_normalized_to_session_before_merge() {
        let dir = tempfile::tempdir().unwrap();
        // The built-in default already carries a `session` block; the legacy
        // overlay must merge into it rather than collide as an unknown field.
        let mut base: serde_json::Value = json5::from_str(DEFAULT_CONFIG).unwrap();
        let legacy = dir.path().join("legacy.jsonc");
        std::fs::write(
            &legacy,
            "{version:1,providers:{},verification:{argv:['true']},\
             thread:{max_tool_rounds:3,provider_timeout_ms:7000}}",
        )
        .unwrap();
        merge_optional_config(&mut base, &legacy).unwrap();
        assert!(
            base.get("thread").is_none(),
            "the legacy key must not survive into the merged config"
        );
        assert_eq!(base["session"]["max_tool_rounds"], 3);
        assert_eq!(base["session"]["provider_timeout_ms"], 7000);
        // The merged document must deserialize under deny_unknown_fields.
        let parsed: AppConfig = serde_json::from_value(base).unwrap();
        assert_eq!(parsed.session.max_tool_rounds, Some(3));
    }

    #[test]
    fn legacy_thread_in_home_and_session_in_workspace_merge_cleanly() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".latte")).unwrap();
        std::fs::create_dir_all(root.path().join(".latte")).unwrap();
        std::fs::write(
            home.path().join(".latte/latte-code.jsonc"),
            "{version:1,providers:{},verification:{argv:['true']},\
             thread:{provider_timeout_ms:7000}}",
        )
        .unwrap();
        std::fs::write(
            root.path().join(".latte/latte-code.jsonc"),
            "{session:{max_tool_rounds:5}}",
        )
        .unwrap();
        let (config, _registry) =
            AppConfig::load_with_home(root.path(), Some(home.path())).unwrap();
        assert_eq!(config.session.provider_timeout_ms, 7000);
        assert_eq!(config.session.max_tool_rounds, Some(5));
    }

    #[test]
    fn thread_and_session_in_one_layer_is_a_conflict_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut base: serde_json::Value = json5::from_str(DEFAULT_CONFIG).unwrap();
        let conflict = dir.path().join("conflict.jsonc");
        std::fs::write(
            &conflict,
            "{thread:{max_tool_rounds:1},session:{max_tool_rounds:2}}",
        )
        .unwrap();
        let error = merge_optional_config(&mut base, &conflict).unwrap_err();
        assert!(
            error.contains("`thread`") && error.contains("`session`"),
            "conflict error must name both keys: {error}"
        );
        assert!(
            base.get("thread").is_none(),
            "a rejected layer must not merge"
        );
    }

    #[test]
    fn app_config_load_with_home_merges_home_config() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        // Write a home config that overrides the verification argv.
        std::fs::create_dir_all(home.path().join(".latte")).unwrap();
        std::fs::write(
            home.path().join(".latte/latte-code.jsonc"),
            r#"{version:1,providers:{},verification:{argv:["echo","home"]}}"#,
        )
        .unwrap();
        let (config, _registry) =
            AppConfig::load_with_home(root.path(), Some(home.path())).unwrap();
        assert_eq!(config.verification.unwrap().argv, ["echo", "home"]);
    }

    #[test]
    fn workspace_configuration_recursively_overrides_user_configuration() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".latte")).unwrap();
        std::fs::create_dir_all(root.path().join(".latte")).unwrap();
        std::fs::write(
            home.path().join(".latte/latte-code.jsonc"),
            r#"{
                "$schema": "https://latte.dev/schema/latte-code.json",
                default_provider: "legacy-ignored",
                database: { path: "user.db" },
                verification: { argv: ["true"], timeout_ms: 9000 },
                default_model: "primary/user-model",
                providers: { primary: {
                    type: "openai-chat",
                    models: { "user-model": {} },
                    endpoint: "https://provider.example/chat/completions",
                    api_key: { source: "env", name: "TEST_PROVIDER_KEY" }
                } }
            }"#,
        )
        .unwrap();
        std::fs::write(
            root.path().join(".latte/latte-code.jsonc"),
            r#"{
                database: { path: "workspace.db" },
                default_model: "primary/workspace-model",
                providers: { primary: { models: { "workspace-model": {} } } }
            }"#,
        )
        .unwrap();

        let (config, registry) = AppConfig::load_with_home(root.path(), Some(home.path())).unwrap();
        let binding = registry.session_binding_for_default(&[]).unwrap();

        assert_eq!(config.database.path, "workspace.db");
        assert_eq!(config.verification.unwrap().timeout_ms, 9000);
        assert_eq!(binding.model, "workspace-model");
        assert_eq!(registry.model_catalog().len(), 1);
        assert_eq!(
            super::parse_tui_args(&["--auto".to_string()]).unwrap(),
            latte_core::PermissionMode::FullAuto
        );
        assert_eq!(
            super::parse_tui_args(&["--permission-mode".to_string(), "auto-edit".to_string()])
                .unwrap(),
            latte_core::PermissionMode::AutoEdit
        );
        assert!(super::parse_tui_args(&["--permission-mode".to_string()]).is_err());
        assert!(super::parse_tui_args(&["--bogus".to_string()]).is_err());
    }

    #[test]
    fn present_invalid_configuration_reports_its_path() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(".latte/latte-code.jsonc");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[").unwrap();

        let error = AppConfig::load_with_home(root.path(), None).unwrap_err();

        assert!(error.contains(&path.display().to_string()));
        assert!(error.contains("invalid JSONC"));
    }

    #[test]
    fn workspace_discovery_walks_up_from_build_output() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".git")).unwrap();
        let nested = root.path().join("target/debug");
        std::fs::create_dir_all(&nested).unwrap();

        assert_eq!(discover_workspace_root(&nested), root.path());
    }

    #[test]
    fn startup_workspace_path_is_compact_without_losing_the_resolved_root() {
        let home = Path::new("/Users/example");
        assert_eq!(
            workspace_display_path_with_home(
                Path::new("/Users/example/projects/latte-code"),
                Some(home)
            ),
            "~/projects/latte-code"
        );
        assert_eq!(
            workspace_display_path_with_home(Path::new("/opt/latte-code"), Some(home)),
            "/opt/latte-code"
        );
        assert_eq!(workspace_display_path_with_home(home, Some(home)), "~");
    }

    #[test]
    fn serve_port_parsing_covers_default_explicit_and_error_shapes() {
        assert_eq!(parse_serve_port(&[]).unwrap(), DEFAULT_SERVER_PORT);
        assert_eq!(parse_serve_port(&["--port".into(), "0".into()]).unwrap(), 0);
        assert_eq!(
            parse_serve_port(&["--port".into(), "8080".into()]).unwrap(),
            8080
        );
        assert_eq!(
            parse_serve_port(&["--port".into()]).unwrap_err(),
            "--port requires a value"
        );
        assert_eq!(
            parse_serve_port(&["--port".into(), "70000".into()]).unwrap_err(),
            "invalid port: 70000"
        );
        assert_eq!(
            parse_serve_port(&["--bogus".into()]).unwrap_err(),
            "unexpected serve argument: --bogus"
        );
    }

    #[test]
    fn server_token_is_unpredictable_and_written_with_owner_only_permissions() {
        let first = generate_server_token();
        let second = generate_server_token();
        assert_ne!(first, second, "each token must be distinct");
        assert!(first.len() >= 32, "token must carry sufficient entropy");
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.token");
        write_server_token(&path, &first).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "token file must be owner-only");
        }

        let missing = dir.path().join("no-such-dir").join("server.token");
        let err = write_server_token(&missing, &first).unwrap_err();
        assert!(
            err.contains("cannot create") || err.contains("cannot write"),
            "unexpected error: {err}"
        );

        // A root path has no parent, so the function must fail early.
        let root_path = Path::new(std::path::MAIN_SEPARATOR_STR);
        let err = write_server_token(root_path, &first).unwrap_err();
        assert!(
            err.contains("cannot determine parent"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn prepare_server_builds_durable_per_workspace_runtime() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".latte")).unwrap();
        std::fs::write(
            root.path().join(".latte/latte-code.jsonc"),
            r#"{
                version: 1,
                default_model: "primary/model",
                providers: { primary: {
                    type: "openai-chat",
                    models: { "model": {} },
                    base_url: "https://provider.example/v1",
                    api_key: { source: "env", name: "TEST_PROVIDER_KEY" }
                } },
                verification: { argv: ["true"] }
            }"#,
        )
        .unwrap();
        let storage_home = home.path().join(".latte/latte-code");

        let (state, token, token_path) =
            match prepare_server_with_home(root.path(), &storage_home, Some(home.path())) {
                Ok(value) => value,
                Err(error) => panic!("prepare_server failed: {}", error.message),
            };
        assert!(!token.is_empty(), "prepared state must carry a token");
        assert_eq!(state.token, token, "state token matches the returned token");
        assert_eq!(token_path, storage_home.join("server.token"));
        // prepare_server does not write the token (bind happens first).
        assert!(!token_path.exists());

        // The runtime builder produces a durable engine for the workspace, so
        // the global database materializes under the storage home.
        let workspace = state.workspaces.get_or_create(root.path()).await.unwrap();
        assert!(
            workspace
                .list_sessions_paged(None, 50)
                .unwrap()
                .items
                .is_empty()
        );
        assert!(storage_home.join("state.db").is_file());

        // The durable session locator resolves nothing for an unknown session.
        let missing = SessionId::from_uuid(SystemIdSource::default().next_uuid_v7());
        assert!(
            state
                .workspaces
                .get_session_workspace(&missing)
                .await
                .is_none()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)]
    async fn workspace_engine_supports_full_session_lifecycle() {
        // Exercises the engine session operations (create/list/rename/fork/
        // snapshot/search) through the server's workspace runtime, covering
        // the durable storage paths that the v1 in-process TUI tests covered.
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".latte")).unwrap();
        std::fs::write(
            root.path().join(".latte/latte-code.jsonc"),
            r#"{
                version: 1,
                default_model: "primary/model",
                providers: { primary: {
                    type: "openai-chat",
                    models: { "model": {} },
                    base_url: "https://provider.example/v1",
                    api_key: { source: "env", name: "TEST_PROVIDER_KEY" }
                } },
                verification: { argv: ["true"] }
            }"#,
        )
        .unwrap();
        let storage_home = home.path().join(".latte/latte-code");
        let (state, _token, _token_path) =
            prepare_server_with_home(root.path(), &storage_home, Some(home.path()))
                .expect("prepare_server");
        let workspace = state
            .workspaces
            .get_or_create(root.path())
            .await
            .expect("workspace");

        // Get a binding for session creation.
        let bindings = workspace.bindings().expect("bindings");
        let binding = bindings
            .iter()
            .find(|entry| entry.is_default)
            .or_else(|| bindings.first())
            .expect("at least one binding")
            .binding
            .clone();

        // Create a session.
        let session_id = SessionId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let turn_id = TurnId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let snapshot = workspace
            .engine
            .create_session_v2(session_id, turn_id, binding, "hello world", 1000)
            .expect("create_session_v2");
        assert_eq!(snapshot.session_id, session_id);

        // List sessions.
        let sessions = workspace
            .list_sessions_paged(None, 50)
            .expect("list_sessions")
            .items;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, session_id);

        // Search sessions.
        let results = workspace
            .search_sessions_paged("hello", None, 10)
            .expect("search_sessions")
            .items;
        assert!(!results.is_empty());

        // List session summaries (metadata-only, different from full snapshots).
        let workspace_root = std::fs::canonicalize(&workspace.path)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let summaries = workspace
            .engine
            .list_sessions_for_workspace_paged(&workspace_root, None, 200)
            .expect("list_sessions_for_workspace")
            .items;
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].session_id, session_id);

        // Find by exact title.
        let exact = workspace
            .engine
            .find_sessions_by_exact_title_for_workspace_paged(
                &workspace_root,
                "hello world",
                None,
                200,
            )
            .expect("find_sessions_by_exact_title_for_workspace")
            .items;
        assert_eq!(exact.len(), 1);

        // List workspace sessions with conversation enrichment.
        let all_sessions = workspace
            .engine
            .list_sessions_for_workspace_paged(&workspace_root, None, 200)
            .expect("list_sessions")
            .items;
        assert!(!all_sessions.is_empty());

        // Get session metadata.
        let metadata = workspace
            .engine
            .session_v2(session_id)
            .expect("session_v2")
            .expect("session exists");
        assert_eq!(metadata.session_id, session_id);

        // Subscribe to session events.
        let _subscription = workspace.engine.subscribe_sessions();

        // Get a snapshot.
        let fetched = workspace.snapshot(session_id).expect("snapshot");
        assert_eq!(fetched.session_id, session_id);

        // Rename the session.
        let renamed = workspace
            .engine
            .rename_session_v2(session_id, "renamed session")
            .expect("rename_session_v2");
        assert_eq!(renamed.title, "renamed session");

        // Fork the session.
        let fork_id = SessionId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let forked = workspace
            .engine
            .fork_session_v2(session_id, fork_id, None, 2000)
            .expect("fork_session_v2");
        assert_eq!(forked.session_id, fork_id);

        // List now shows both sessions.
        let sessions = workspace
            .list_sessions_paged(None, 50)
            .expect("list_sessions after fork")
            .items;
        assert_eq!(sessions.len(), 2);
    }

    #[test]
    fn prepare_server_reports_invalid_configuration() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".latte")).unwrap();
        // An empty verification.argv is a documented configuration error.
        std::fs::write(
            root.path().join(".latte/latte-code.jsonc"),
            "{ verification: { argv: [] } }",
        )
        .unwrap();

        let Err(error) = prepare_server(root.path(), &home.path().join("state")) else {
            panic!("expected invalid configuration to be rejected");
        };
        assert_eq!(error.code, "usage");
        assert_eq!(error.category, "configuration");
        assert!(error.message.contains("verification.argv"));
    }

    #[test]
    fn exit_for_setup_maps_usage_and_internal_codes() {
        assert_eq!(exit_for_setup("usage"), EXIT_USAGE);
        assert_eq!(exit_for_setup("internal"), EXIT_INTERNAL);
    }

    #[tokio::test]
    async fn execute_serve_rejects_unknown_argument_before_binding() {
        // An unparseable serve argument is a usage error returned before any
        // socket bind or configuration load.
        assert_eq!(
            execute_serve(&["--nonsense".to_string()], true).await,
            EXIT_USAGE
        );
    }

    #[tokio::test]
    async fn bind_local_listener_binds_ephemeral_and_reports_in_use() {
        // An ephemeral port binds and resolves a loopback address.
        let (listener, addr) = bind_local_listener(0).await.expect("ephemeral bind");
        assert!(addr.ip().is_loopback());
        let port = addr.port();

        // Binding the same port again is a classified server_bind failure.
        let Err(error) = bind_local_listener(port).await else {
            panic!("expected the in-use port to fail");
        };
        assert_eq!(error.code, "internal");
        assert_eq!(error.category, "server_bind");
        drop(listener);
    }

    #[test]
    fn readiness_envelope_reports_address_port_and_token_path() {
        let addr: std::net::SocketAddr = "127.0.0.1:4096".parse().unwrap();
        let token_path = Path::new("/tmp/latte/server.token");
        let envelope = readiness_envelope(addr, token_path);
        assert_eq!(envelope["address"], "127.0.0.1:4096");
        assert_eq!(envelope["port"], 4096);
        assert_eq!(envelope["token_path"], "/tmp/latte/server.token");
    }

    /// Redirects the process-global environment `serve_bound` reads
    /// (`LATTE_CODE_HOME`, and `HOME` for the optional user config layer) into
    /// scratch directories, so server tests never touch the developer's real
    /// state or token file. The mutex serializes env-mutating tests against
    /// each other; other tests in this crate only read `HOME` for display
    /// paths and tolerate a temporary value, and other test binaries are
    /// separate processes.
    static SERVE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Runs `closure` with `HOME` and `LATTE_CODE_HOME` pointed at scratch
    /// directories, restoring the previous values on completion.
    fn with_scratch_serve_env<R>(
        home: &Path,
        storage_home: &Path,
        closure: impl FnOnce() -> R,
    ) -> R {
        let _lock = SERVE_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        temp_env::with_vars(
            [
                ("HOME", Some(home.as_os_str())),
                ("LATTE_CODE_HOME", Some(storage_home.as_os_str())),
            ],
            closure,
        )
    }

    /// A scratch storage layout under a temporary HOME: `serve_bound` resolves
    /// `$LATTE_CODE_HOME` (and the optional `$HOME` config layer) from the
    /// process environment, so tests point both at scratch directories.
    /// Also creates a `.git` marker and a minimal workspace config so
    /// `discover_workspace_root` and `AppConfig::load` resolve to the scratch
    /// directory rather than the developer's real workspace.
    fn scratch_serve_env() -> (tempfile::TempDir, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".git")).unwrap();
        write_valid_workspace_config(home.path());
        let storage_home = home.path().join(".latte/latte-code");
        (home, storage_home)
    }

    /// Polls the loopback port until the server accepts a connection.
    async fn wait_for_listening(port: u16) {
        for _ in 0..200 {
            if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("server never accepted a connection on 127.0.0.1:{port}");
    }

    /// Writes a minimal valid workspace configuration so `prepare_server`
    /// passes its up-front configuration validation.
    fn write_valid_workspace_config(root: &Path) {
        std::fs::create_dir_all(root.join(".latte")).unwrap();
        std::fs::write(
            root.join(".latte/latte-code.jsonc"),
            r#"{
                version: 1,
                default_model: "primary/model",
                providers: { primary: {
                    type: "openai-chat",
                    models: { "model": {} },
                    base_url: "https://provider.example/v1",
                    api_key: { source: "env", name: "TEST_PROVIDER_KEY" }
                } },
                verification: { argv: ["true"] }
            }"#,
        )
        .unwrap();
    }

    #[test]
    fn execute_serve_classifies_setup_errors_through_the_uniform_emitter() {
        let (home, storage_home) = scratch_serve_env();
        with_scratch_serve_env(home.path(), &storage_home, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                // Occupy a port: serve_bound finishes full preparation, then bind fails
                // and the classified error routes through execute_serve's emitter.
                let (listener, addr) = bind_local_listener(0).await.unwrap();
                let occupied = addr.port();
                let code = execute_serve(&["--port".to_string(), occupied.to_string()], true).await;
                assert_eq!(code, EXIT_INTERNAL);
                drop(listener);
            })
        })
    }

    #[test]
    fn serve_bound_announces_listening_writes_token_and_serves_health() {
        let (home, storage_home) = scratch_serve_env();
        with_scratch_serve_env(home.path(), &storage_home, || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                for json in [true, false] {
                    // Reserve a likely-free port, then hand it to serve_bound.
                    let (probe, addr) = bind_local_listener(0).await.unwrap();
                    let port = addr.port();
                    drop(probe);

                    let server = tokio::spawn(async move { serve_bound(port, json).await });
                    wait_for_listening(port).await;

                    // The token is published after bind, before serving starts.
                    // Retry briefly for slow filesystems (e.g. Windows CI).
                    let token_path = storage_home.join("server.token");
                    let mut token_published = false;
                    for _ in 0..100 {
                        if token_path.is_file() {
                            token_published = true;
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    assert!(
                        token_published,
                        "token must be published after the listener binds"
                    );
                    let token = std::fs::read_to_string(&token_path).unwrap();
                    assert!(token.len() >= 32, "token must carry sufficient entropy");

                    // The health endpoint answers on the bound port without a token.
                    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                    stream
                        .write_all(
                            b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .unwrap();
                    let mut response = Vec::new();
                    stream.read_to_end(&mut response).await.unwrap();
                    assert!(
                        String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200"),
                        "unexpected response: {}",
                        String::from_utf8_lossy(&response)
                    );

                    // serve_on blocks on process signals; abort the task like the
                    // latte-server tests do, since signals are process-wide.
                    server.abort();
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
        })
    }

    #[test]
    fn serve_bound_rejects_relative_storage_home() {
        let home = tempfile::tempdir().unwrap();
        with_scratch_serve_env(home.path(), Path::new("relative/state"), || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let Err(error) = rt.block_on(serve_bound(0, true)) else {
                panic!("expected a relative LATTE_CODE_HOME to be rejected");
            };
            assert_eq!(error.code, "usage");
            assert_eq!(error.category, "configuration");
        });
    }

    #[test]
    fn serve_bound_reports_token_write_failure() {
        let home = tempfile::tempdir().unwrap();
        let storage_home = home.path().join(".latte/latte-code");
        std::fs::create_dir_all(&storage_home).unwrap();
        // A directory at the token path makes the atomic publish fail.
        std::fs::create_dir_all(storage_home.join("server.token")).unwrap();
        with_scratch_serve_env(home.path(), &storage_home, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let Err(error) = rt.block_on(serve_bound(0, true)) else {
                panic!("expected the token write to fail");
            };
            assert_eq!(error.code, "internal");
            assert_eq!(error.category, "server_token");
        });
    }

    #[tokio::test]
    async fn workspace_builder_reports_provider_resolution_failure() {
        let root = tempfile::tempdir().unwrap();
        write_valid_workspace_config(root.path());
        let home = tempfile::tempdir().unwrap();
        let storage_home = home.path().join("state");
        let (state, _token, _token_path) =
            match prepare_server_with_home(root.path(), &storage_home, Some(home.path())) {
                Ok(value) => value,
                Err(error) => panic!("prepare_server failed: {}", error.message),
            };
        let workspace = state.workspaces.get_or_create(root.path()).await.unwrap();

        // A binding whose provider is no longer configured: the per-workspace
        // factory built inside prepare_server is invoked when the session
        // starts, and its resolution failure surfaces as a retryable child
        // failure rather than a startup error.
        let session_id = SessionId::from_uuid(SystemIdSource::default().next_uuid_v7());
        let binding = SessionProviderBinding {
            binding_version: 1,
            provider_name: "missing".into(),
            provider_type: "openai-chat".into(),
            protocol: "chat".into(),
            model: "model".into(),
            config_fingerprint: "config".into(),
            tools_fingerprint: "tools".into(),
            aliases: std::collections::BTreeMap::new(),
            credential_ref_id: "env:MISSING".into(),
            data_scope_id: "workspace".into(),
            credential_generation: 1,
        };
        let (accept_tx, _accept_rx) = tokio::sync::oneshot::channel();
        let snapshot = match workspace
            .runtime
            .start_accepted(
                session_id,
                latte_core::SessionCommandId::from_uuid(SystemIdSource::default().next_uuid_v7()),
                "hello".into(),
                binding,
                None,
                accept_tx,
            )
            .await
            .unwrap()
        {
            latte_core::CreateOutcome::Created(s) | latte_core::CreateOutcome::Replayed(s) => s,
        };
        assert_eq!(
            snapshot.lifecycle,
            SessionLifecycle::Ready,
            "provider construction failure must be a retryable child failure"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn serve_bound_completes_gracefully_on_sigterm() {
        // SIGTERM is process-wide, so re-execute this test in a child process
        // with a scratch environment; the child signals itself, leaving the
        // parent test process and other test binaries untouched. The child
        // inherits the coverage profile with a pid suffix (the E2E harness
        // trick) so its executed lines are recorded.
        if std::env::var_os("LATTE_CODE_SIGTERM_TEST").is_none() {
            let home = tempfile::tempdir().unwrap();
            let storage_home = home.path().join(".latte/latte-code");
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .arg("serve_bound_completes_gracefully_on_sigterm")
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .stdin(std::process::Stdio::null())
                .env("HOME", home.path())
                .env("LATTE_CODE_HOME", &storage_home)
                .env("LATTE_CODE_SIGTERM_TEST", "1");
            if let Ok(profile) = std::env::var("LLVM_PROFILE_FILE") {
                command.env(
                    "LLVM_PROFILE_FILE",
                    profile.replace(".profraw", "-%p.profraw"),
                );
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "child test failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        // Child: reserve a port, run execute_serve, then SIGTERM self once the
        // health endpoint answers (proving serve_on is polling its shutdown
        // signal, so the signal triggers graceful shutdown instead of killing
        // the process).
        let (probe, addr) = bind_local_listener(0).await.unwrap();
        let port = addr.port();
        drop(probe);
        let args = vec!["--port".to_string(), port.to_string()];
        let server = tokio::spawn(async move { execute_serve(&args, true).await });
        wait_for_listening(port).await;

        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        assert!(
            String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200"),
            "unexpected response: {}",
            String::from_utf8_lossy(&response)
        );

        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(i32::try_from(std::process::id()).unwrap()),
            nix::sys::signal::Signal::SIGTERM,
        )
        .unwrap();
        let code = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server did not shut down within the deadline")
            .expect("serve task panicked");
        assert_eq!(code, EXIT_COMPLETED);
    }

    #[test]
    fn prepare_server_reports_uncreateable_storage_directory() {
        let root = tempfile::tempdir().unwrap();
        write_valid_workspace_config(root.path());
        let home = tempfile::tempdir().unwrap();
        let blocker = home.path().join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let storage_home = blocker.join("state");

        let Err(error) = prepare_server_with_home(root.path(), &storage_home, Some(home.path()))
        else {
            panic!("expected storage directory creation to fail");
        };
        assert_eq!(error.code, "internal");
        assert_eq!(error.category, "storage_directory");
        assert!(
            error.message.contains("cannot create"),
            "unexpected message: {}",
            error.message
        );
    }

    #[test]
    fn prepare_server_reports_engine_initialization_failure() {
        let root = tempfile::tempdir().unwrap();
        write_valid_workspace_config(root.path());
        let home = tempfile::tempdir().unwrap();
        let storage_home = home.path().join("state");
        std::fs::create_dir_all(&storage_home).unwrap();
        // A directory at the database path makes the SQLite open fail.
        std::fs::create_dir_all(storage_home.join("state.db")).unwrap();

        let Err(error) = prepare_server_with_home(root.path(), &storage_home, Some(home.path()))
        else {
            panic!("expected engine initialization to fail");
        };
        assert_eq!(error.code, "internal");
        assert_eq!(error.category, "engine_initialization");
    }

    // -- Pure helper coverage ------------------------------------------------

    #[test]
    fn workspace_display_path_with_home_covers_all_branches() {
        let root = Path::new("/home/user/project");
        // No HOME → raw path.
        assert_eq!(
            workspace_display_path_with_home(root, None),
            "/home/user/project"
        );
        // Not under HOME → raw path.
        assert_eq!(
            workspace_display_path_with_home(root, Some(Path::new("/other"))),
            "/home/user/project"
        );
        // Under HOME → ~/relative.
        assert_eq!(
            workspace_display_path_with_home(root, Some(Path::new("/home/user"))),
            "~/project"
        );
        // IS home → ~.
        assert_eq!(
            workspace_display_path_with_home(
                Path::new("/home/user"),
                Some(Path::new("/home/user"))
            ),
            "~"
        );
    }

    #[test]
    fn emit_error_covers_json_help_and_plain_branches() {
        // JSON branch.
        let code = emit_error(true, "failed", "test_code", "json message", 1, false);
        assert_eq!(code, 1);
        // Plain text branch (no help).
        let code = emit_error(false, "failed", "test_code", "plain message", 2, false);
        assert_eq!(code, 2);
        // Help branch.
        let code = emit_error(false, "failed", "test_code", "help message", 2, true);
        assert_eq!(code, 2);
    }

    #[test]
    fn emit_data_outputs_envelope() {
        emit_data("completed", &json!({"session": "test"}));
    }

    #[test]
    fn emit_client_error_maps_all_variants() {
        use crate::server_client::ClientError;
        assert_eq!(
            emit_client_error(true, &ClientError::Unreachable("x".into())),
            71
        );
        assert_eq!(emit_client_error(true, &ClientError::Usage("x".into())), 2);
        assert_eq!(
            emit_client_error(true, &ClientError::NotFound("x".into())),
            4
        );
        assert_eq!(
            emit_client_error(true, &ClientError::Unauthorized("x".into())),
            70
        );
        assert_eq!(
            emit_client_error(true, &ClientError::Internal("x".into())),
            70
        );
        assert_eq!(
            emit_client_error(true, &ClientError::Conflict("x".into())),
            1
        );
        assert_eq!(
            emit_client_error(true, &ClientError::IdempotencyMismatch("x".into())),
            1
        );
        assert_eq!(
            emit_client_error(true, &ClientError::Unclassified("x".into())),
            1
        );
        // Non-JSON branch.
        assert_eq!(
            emit_client_error(false, &ClientError::Unclassified("x".into())),
            1
        );
    }

    // ------------------------------------------------------------------
    // Session command coverage (execute_session_command / _inner)
    // ------------------------------------------------------------------

    /// Starts a minimal HTTP mock server. `handler` receives (method, path)
    /// and returns (status, `content_type`, body). One request per connection.
    fn start_session_mock_server<F>(mut handler: F) -> (String, std::thread::JoinHandle<()>)
    where
        F: FnMut(&str, &str) -> (u16, String, String) + Send + 'static,
    {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 8192];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                let request = String::from_utf8_lossy(&buf[..n]);
                let request_line = request.lines().next().unwrap_or("");
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let raw_path = parts.next().unwrap_or("/");
                // Query strings are opaque to these mock handlers; strip them
                // so pagination parameters (limit/cursor) do not break exact
                // path matches.
                let path = raw_path.split_once('?').map_or(raw_path, |(path, _)| path);
                let (status, content_type, body) = handler(method, path);
                let response = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://127.0.0.1:{port}"), handle)
    }

    /// A terminal-ready snapshot JSON for mock server responses.
    fn terminal_snapshot_json(session_id: &str, turn_id: &str) -> String {
        format!(
            r#"{{"snapshot":{{"session_id":"{session_id}","revision":1,"sequence":1,"lifecycle":"ready","binding":{{"version":2,"provider_name":"test","provider_type":"test","protocol":"test","model":"test","config_fingerprint":"test","tools_fingerprint":"test","aliases":{{}},"credential_ref_id":"test","data_scope_id":"test","credential_generation":1}},"latest_turn_id":"{turn_id}","active_turn_id":null,"turns":[{{"turn_id":"{turn_id}","parent_turn_id":null,"ordinal":1,"status":"completed","turn_revision":1,"completed_at_ms":1234567890,"failure_code":null}}],"transcript":{{"entries":[],"next_after":null,"has_more":false}}}}}}"#
        )
    }

    #[tokio::test]
    async fn execute_session_command_rejects_unknown_subcommand() {
        let args = vec!["bogus".to_string()];
        let code = super::execute_session_command(true, &args).await;
        assert_eq!(code, EXIT_USAGE);
    }

    #[test]
    fn execute_session_command_reports_unreachable_server() {
        let temp = tempfile::tempdir().unwrap();
        temp_env::with_vars([("LATTE_CODE_HOME", Some(temp.path().as_os_str()))], || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let args = vec![
                    "list".to_string(),
                    "--server".to_string(),
                    "http://127.0.0.1:0".to_string(),
                    "--token".to_string(),
                    "dummy".to_string(),
                ];
                let code = super::execute_session_command(true, &args).await;
                assert_eq!(code, 71); // EXIT_SERVER_UNREACHABLE
            });
        });
    }

    #[test]
    fn execute_session_command_reports_unreachable_server_without_json() {
        let temp = tempfile::tempdir().unwrap();
        temp_env::with_vars([("LATTE_CODE_HOME", Some(temp.path().as_os_str()))], || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let args = vec![
                    "list".to_string(),
                    "--server".to_string(),
                    "http://127.0.0.1:0".to_string(),
                    "--token".to_string(),
                    "dummy".to_string(),
                ];
                let code = super::execute_session_command(false, &args).await;
                assert_eq!(code, 71); // EXIT_SERVER_UNREACHABLE
            });
        });
    }

    #[tokio::test]
    async fn execute_session_command_inner_propagates_server_errors() {
        // When the server returns 500 for a session command, the error
        // propagates through execute_session_command_inner to the caller.
        let (url, _handle) = start_session_mock_server(|method, path| {
            if path == "/health" {
                (200, "text/plain".into(), "ok".into())
            } else if path == "/v1/workspaces" && method == "POST" {
                (
                    200,
                    "application/json".into(),
                    r#"{"workspace_id":"ws-test"}"#.into(),
                )
            } else if path == "/v1/workspaces/ws-test/sessions" {
                (
                    500,
                    "application/json".into(),
                    r#"{"error":"internal"}"#.into(),
                )
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::List;
        let cancel = std::future::pending::<()>();
        let result =
            super::execute_session_command_inner(&mut client, command, root, true, cancel).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn execute_session_command_inner_list_returns_sessions() {
        let (url, _handle) = start_session_mock_server(|method, path| {
            if path == "/v1/workspaces" && method == "POST" {
                (
                    200,
                    "application/json".into(),
                    r#"{"workspace_id":"ws-test"}"#.into(),
                )
            } else if path == "/v1/workspaces/ws-test/sessions" {
                (200, "application/json".into(), r#"{"sessions":[]}"#.into())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::List;
        let cancel = std::future::pending::<()>();
        let result =
            super::execute_session_command_inner(&mut client, command, root, true, cancel).await;
        assert_eq!(result.unwrap(), EXIT_COMPLETED);
    }

    #[tokio::test]
    async fn execute_session_command_inner_show_returns_snapshot() {
        let session_id = uuid::Uuid::now_v7().to_string();
        let turn_id = uuid::Uuid::now_v7().to_string();
        let snapshot = terminal_snapshot_json(&session_id, &turn_id);
        let (url, _handle) = start_session_mock_server(move |_method, path| {
            if path.starts_with("/v1/sessions/") {
                (200, "application/json".into(), snapshot.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::Show { session_id };
        let cancel = std::future::pending::<()>();
        let result =
            super::execute_session_command_inner(&mut client, command, root, true, cancel).await;
        assert_eq!(result.unwrap(), EXIT_COMPLETED);
    }

    #[tokio::test]
    async fn execute_session_command_inner_run_completes() {
        let session_id = uuid::Uuid::now_v7().to_string();
        let turn_id = uuid::Uuid::now_v7().to_string();
        let snapshot = terminal_snapshot_json(&session_id, &turn_id);
        let (url, _handle) = start_session_mock_server(move |method, path| {
            if path == "/v1/workspaces" && method == "POST" {
                (
                    200,
                    "application/json".into(),
                    r#"{"workspace_id":"ws-test"}"#.into(),
                )
            } else if path == "/v1/workspaces/ws-test/bindings" {
                (
                    200,
                    "application/json".into(),
                    r#"{"bindings":[{"is_default":true,"binding":{"version":2,"provider_name":"test","provider_type":"test","protocol":"test","model":"test","config_fingerprint":"test","tools_fingerprint":"test","aliases":{},"credential_ref_id":"test","data_scope_id":"test","credential_generation":1}}]}"#.into(),
                )
            } else if path == "/v1/workspaces/ws-test/sessions" && method == "POST" {
                (
                    200,
                    "application/json".into(),
                    r#"{"accepted_revision":1}"#.into(),
                )
            } else if path.starts_with("/v1/sessions/") {
                (200, "application/json".into(), snapshot.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::Run {
            prompt: "hello".to_string(),
            focus: None,
        };
        let cancel = std::future::pending::<()>();
        let result =
            super::execute_session_command_inner(&mut client, command, root, true, cancel).await;
        assert_eq!(result.unwrap(), EXIT_COMPLETED);
    }

    #[test]
    fn execute_session_command_merges_json_flag_from_args() {
        // json=false but args include --json → parsed.json=true → json becomes true.
        // The connect will fail (unreachable), but the merge line is covered.
        let temp = tempfile::tempdir().unwrap();
        let args = vec![
            "list".to_string(),
            "--json".to_string(),
            "--server".to_string(),
            "http://127.0.0.1:0".to_string(),
            "--token".to_string(),
            "dummy".to_string(),
        ];
        let code = temp_env::with_vars(
            [
                ("HOME", Some(temp.path().as_os_str())),
                ("LATTE_CODE_HOME", Some(temp.path().as_os_str())),
            ],
            || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(super::execute_session_command(false, &args))
            },
        );
        assert_eq!(code, 71); // EXIT_SERVER_UNREACHABLE
    }

    #[test]
    fn parse_session_command_accepts_focus_flag_for_run() {
        let args = vec![
            "run".to_string(),
            "hello".to_string(),
            "--focus".to_string(),
            "src/main.rs".to_string(),
        ];
        let parsed = crate::server_client::parse_session_command(&args).unwrap();
        assert!(!parsed.json);
        match parsed.command {
            crate::server_client::SessionCommand::Run { prompt, focus } => {
                assert_eq!(prompt, "hello");
                assert_eq!(focus, Some(std::path::PathBuf::from("src/main.rs")));
            }
            _ => panic!("expected Run command"),
        }
    }

    #[test]
    fn parse_session_command_dash_dash_separates_prompt_flags() {
        // `--` marks the end of options; tokens after it are prompt content
        // even if they look like `--flag`.
        let args = vec![
            "run".to_string(),
            "cargo".to_string(),
            "test".to_string(),
            "--".to_string(),
            "--workspace".to_string(),
            "--nocapture".to_string(),
        ];
        let parsed = crate::server_client::parse_session_command(&args).unwrap();
        match parsed.command {
            crate::server_client::SessionCommand::Run { prompt, .. } => {
                assert_eq!(prompt, "cargo test --workspace --nocapture");
            }
            _ => panic!("expected Run command"),
        }
    }

    #[test]
    fn parse_session_command_resume_dash_dash_keeps_prompt_flags() {
        let session_id = "01900000-0000-7000-8000-000000000001";
        let args = vec![
            "resume".to_string(),
            session_id.to_string(),
            "run".to_string(),
            "--".to_string(),
            "--verbose".to_string(),
        ];
        let parsed = crate::server_client::parse_session_command(&args).unwrap();
        match parsed.command {
            crate::server_client::SessionCommand::Resume {
                session_id: sid,
                prompt,
            } => {
                assert_eq!(sid, session_id);
                assert_eq!(prompt, "run --verbose");
            }
            _ => panic!("expected Resume command"),
        }
    }

    #[test]
    fn execute_session_command_json_flag_after_subcommand_emits_json_on_parse_error() {
        // `--json` after the subcommand must be respected even when the
        // parse fails (unknown option), so the error envelope is JSON.
        let temp = tempfile::tempdir().unwrap();
        let args = vec![
            "run".to_string(),
            "--json".to_string(),
            "--unknown-flag".to_string(),
        ];
        let code = temp_env::with_vars(
            [
                ("HOME", Some(temp.path().as_os_str())),
                ("LATTE_CODE_HOME", Some(temp.path().as_os_str())),
            ],
            || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(super::execute_session_command(false, &args))
            },
        );
        assert_eq!(code, 2); // EXIT_USAGE
    }

    #[test]
    fn parse_session_command_run_accepts_dash_flags_in_prompt_without_separator() {
        // Common case: `latte-code run cargo test --workspace` — the
        // --workspace token is prompt content, not an unknown option.
        let args = vec![
            "run".to_string(),
            "cargo".to_string(),
            "test".to_string(),
            "--workspace".to_string(),
        ];
        let parsed = crate::server_client::parse_session_command(&args).unwrap();
        match parsed.command {
            crate::server_client::SessionCommand::Run { prompt, .. } => {
                assert_eq!(prompt, "cargo test --workspace");
            }
            _ => panic!("expected Run command"),
        }
    }

    #[test]
    fn parse_session_command_resume_accepts_dash_flags_in_prompt_without_separator() {
        let session_id = "01900000-0000-7000-8000-000000000001";
        let args = vec![
            "resume".to_string(),
            session_id.to_string(),
            "run".to_string(),
            "--verbose".to_string(),
        ];
        let parsed = crate::server_client::parse_session_command(&args).unwrap();
        match parsed.command {
            crate::server_client::SessionCommand::Resume { prompt, .. } => {
                assert_eq!(prompt, "run --verbose");
            }
            _ => panic!("expected Resume command"),
        }
    }

    #[test]
    fn parse_session_command_list_rejects_unknown_dash_flags() {
        let args = vec!["list".to_string(), "--unknown".to_string()];
        assert!(crate::server_client::parse_session_command(&args).is_err());
    }

    #[test]
    fn parse_session_command_show_rejects_unknown_dash_flags() {
        let args = vec![
            "show".to_string(),
            "01900000-0000-7000-8000-000000000001".to_string(),
            "--unknown".to_string(),
        ];
        assert!(crate::server_client::parse_session_command(&args).is_err());
    }

    #[test]
    fn parse_session_command_context_requires_exactly_one_valid_id() {
        let id = "01900000-0000-7000-8000-000000000001".to_string();
        let parsed = crate::server_client::parse_session_command(&[
            "context".to_string(),
            id.clone(),
            "--json".to_string(),
        ])
        .expect("context parses with one id");
        assert_eq!(
            parsed.command,
            crate::server_client::SessionCommand::Context {
                session_id: id.clone()
            }
        );
        assert!(parsed.json);

        for args in [
            vec!["context".to_string()],
            vec!["context".to_string(), id.clone(), "extra".to_string()],
            vec!["context".to_string(), "not-a-uuid".to_string()],
            vec!["context".to_string(), id, "--unknown".to_string()],
        ] {
            assert!(
                crate::server_client::parse_session_command(&args).is_err(),
                "context must reject {args:?}"
            );
        }
    }

    #[test]
    fn parse_session_command_compact_requires_exactly_one_valid_id() {
        let id = "01900000-0000-7000-8000-000000000001".to_string();
        let parsed = crate::server_client::parse_session_command(&[
            "compact".to_string(),
            id.clone(),
            "--json".to_string(),
        ])
        .expect("compact parses with one id");
        assert_eq!(
            parsed.command,
            crate::server_client::SessionCommand::Compact {
                session_id: id.clone()
            }
        );
        assert!(parsed.json);

        for args in [
            vec!["compact".to_string()],
            vec!["compact".to_string(), id.clone(), "extra".to_string()],
            vec!["compact".to_string(), "not-a-uuid".to_string()],
            vec!["compact".to_string(), id, "--unknown".to_string()],
        ] {
            assert!(
                crate::server_client::parse_session_command(&args).is_err(),
                "compact must reject {args:?}"
            );
        }
    }

    // ------------------------------------------------------------------
    // HTTP projection client + SSE bridge coverage (Phase 1 TUI migration)
    // ------------------------------------------------------------------

    /// A minimal valid session snapshot body (the object inside `snapshot`).
    fn projection_snapshot_body(session_id: &str, entries: &str) -> String {
        format!(
            r#"{{"session_id":"{session_id}","revision":1,"sequence":0,"lifecycle":"ready",
               "binding":{{"version":1,"provider_name":"main","provider_type":"openai-chat","protocol":"openai-chat","model":"mock","config_fingerprint":"c","tools_fingerprint":"t","aliases":{{}},"credential_ref_id":"env:K","data_scope_id":"main/mock","credential_generation":0}},
               "latest_turn_id":null,"active_turn_id":null,"turns":[],
               "transcript":{{"entries":[{entries}],"next_after":null,"has_more":false}}}}"#
        )
    }

    /// A user transcript entry with the given text and timestamp.
    fn projection_user_entry(text: &str, created_at_ms: u64) -> String {
        format!(
            r#"{{"entry_id":"01900000-0000-7000-8000-0000000000a1","sequence":0,"turn_id":null,"kind":"user","text":"{text}","source_key":"user","created_at_ms":{created_at_ms}}}"#
        )
    }

    /// A minimal session summary JSON for search results.
    fn projection_summary_json(session_id: &str, title: &str) -> String {
        format!(
            r#"{{"session_id":"{session_id}","title":"{title}","workspace_root":"","lifecycle":"ready","provider_name":"main","model":"mock","created_at_ms":1000,"updated_at_ms":2000}}"#
        )
    }

    /// Constructs an [`HttpProjectionClient`] backed by a (possibly dead) HTTP
    /// server, plus the sender side of its event channel.
    fn http_projection_client(
        base_url: &str,
        workspace_id: &str,
    ) -> (
        super::HttpProjectionClient,
        std::sync::mpsc::Sender<super::ProjectionEvent>,
    ) {
        let (event_tx, event_rx) = std::sync::mpsc::channel::<super::ProjectionEvent>();
        let client = crate::server_client::ServerClient::new(base_url.to_string(), "token".into());
        let projection = super::HttpProjectionClient {
            handle: client.handle(),
            workspace_id: workspace_id.to_string(),
            event_rx,
            runtime: tokio::runtime::Handle::current(),
        };
        (projection, event_tx)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_projection_client_lists_sessions_and_builds_catalog() {
        let with_title = projection_snapshot_body(
            "01900000-0000-7000-8000-000000000001",
            &projection_user_entry("first prompt", 1000),
        );
        let no_title = projection_snapshot_body("01900000-0000-7000-8000-000000000002", "");
        let list_body = format!(r#"{{"sessions":[{with_title},{no_title}],"next_cursor":null}}"#);
        // session_catalog now uses search with empty query to get durable
        // summaries (with renamed titles) instead of reconstructing from snapshots.
        let search_body = format!(
            r#"{{"sessions":[{},{}]}}"#,
            projection_summary_json("01900000-0000-7000-8000-000000000001", "first prompt"),
            projection_summary_json("01900000-0000-7000-8000-000000000002", "Untitled session"),
        );
        let (url, _server) = start_session_mock_server(move |_method, path| {
            if path == "/v1/workspaces/ws-1/sessions" {
                (200, "application/json".into(), list_body.clone())
            } else if path.starts_with("/v1/workspaces/ws-1/sessions/search") {
                (200, "application/json".into(), search_body.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let (mut projection, _tx) = http_projection_client(&url, "ws-1");
        let snapshots = projection.snapshots().unwrap();
        assert_eq!(snapshots.len(), 2);
        let catalog = projection.session_catalog().unwrap();
        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog[0].title, "first prompt");
        assert_eq!(catalog[1].title, "Untitled session");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_projection_client_session_fetches_snapshot() {
        let session_id = SessionId::from_uuid(
            uuid::Uuid::parse_str("01900000-0000-7000-8000-000000000001").unwrap(),
        );
        let body = format!(
            r#"{{"snapshot":{}}}"#,
            projection_snapshot_body(&session_id.to_string(), &projection_user_entry("hi", 1000))
        );
        let (url, _server) = start_session_mock_server(move |_method, path| {
            if path.starts_with("/v1/sessions/") {
                (200, "application/json".into(), body.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let (mut projection, _tx) = http_projection_client(&url, "ws-1");
        let snapshot = projection.session(session_id).unwrap();
        assert_eq!(snapshot.session_id, session_id);
        assert_eq!(snapshot.session_revision, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_projection_client_exact_catalog_by_id_verifies_workspace() {
        let session_id = "01900000-0000-7000-8000-000000000001";
        let snapshot_body = format!(
            r#"{{"snapshot":{}}}"#,
            projection_snapshot_body(session_id, &projection_user_entry("hello", 1000))
        );
        let search_body = format!(
            r#"{{"sessions":[{}]}}"#,
            projection_summary_json(session_id, "hello")
        );
        let (url, _server) = start_session_mock_server(move |_method, path| {
            if path.starts_with("/v1/sessions/") {
                (200, "application/json".into(), snapshot_body.clone())
            } else if path.starts_with("/v1/workspaces/ws-1/sessions/search") {
                (200, "application/json".into(), search_body.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let (mut projection, _tx) = http_projection_client(&url, "ws-1");
        let catalog = projection.exact_session_catalog(session_id).unwrap();
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].session_id.to_string(), session_id);
        assert_eq!(catalog[0].title, "hello");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_projection_client_exact_catalog_rejects_foreign_workspace() {
        let session_id = "01900000-0000-7000-8000-000000000001";
        let snapshot_body = format!(
            r#"{{"snapshot":{}}}"#,
            projection_snapshot_body(session_id, &projection_user_entry("hello", 1000))
        );
        let (url, _server) = start_session_mock_server(move |_method, path| {
            if path.starts_with("/v1/sessions/") {
                (200, "application/json".into(), snapshot_body.clone())
            } else if path.starts_with("/v1/workspaces/ws-1/sessions/search") {
                // Session exists but belongs to another workspace.
                (200, "application/json".into(), r#"{"sessions":[]}"#.into())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let (mut projection, _tx) = http_projection_client(&url, "ws-1");
        let error = projection.exact_session_catalog(session_id).unwrap_err();
        assert!(error.contains("belongs to another workspace"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_projection_client_exact_catalog_missing_returns_empty() {
        let session_id = "01900000-0000-7000-8000-000000000001";
        let (url, _server) = start_session_mock_server(move |_method, _path| {
            (
                404,
                "application/json".into(),
                r#"{"error":"not found"}"#.into(),
            )
        });
        let (mut projection, _tx) = http_projection_client(&url, "ws-1");
        let catalog = projection.exact_session_catalog(session_id).unwrap();
        assert!(catalog.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_projection_client_exact_catalog_falls_back_to_title_search() {
        let body = format!(
            r#"{{"sessions":[{}]}}"#,
            projection_summary_json("01900000-0000-7000-8000-000000000001", "my session")
        );
        let (url, _server) = start_session_mock_server(move |_method, path| {
            if path.starts_with("/v1/workspaces/ws-1/sessions/exact-title") {
                (200, "application/json".into(), body.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let (mut projection, _tx) = http_projection_client(&url, "ws-1");
        // Not a valid UUID → exact-title lookup path.
        let results = projection.exact_session_catalog("my session").unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "my session");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_projection_client_exact_catalog_uses_exact_title_endpoint() {
        // The title path must call the server's exact-title endpoint (which
        // indexes by exact title and is not truncated by the substring search
        // page cap), returning the server's matches verbatim.
        let body = format!(
            r#"{{"sessions":[{}]}}"#,
            projection_summary_json("01900000-0000-7000-8000-000000000002", "foo")
        );
        let (url, _server) = start_session_mock_server(move |_method, path| {
            if path.starts_with("/v1/workspaces/ws-1/sessions/exact-title") {
                (200, "application/json".into(), body.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let (mut projection, _tx) = http_projection_client(&url, "ws-1");
        let results = projection.exact_session_catalog("foo").unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "foo");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_projection_client_session_catalog_uses_durable_title() {
        // session_catalog must use the durable title from the search endpoint,
        // not the transcript-derived title (which drops renamed titles).
        let snapshot_body = format!(
            r#"{{"snapshot":{}}}"#,
            projection_snapshot_body(
                "01900000-0000-7000-8000-000000000001",
                &projection_user_entry("original prompt", 1000)
            )
        );
        // The search endpoint returns the durable (renamed) title.
        let search_body = format!(
            r#"{{"sessions":[{}]}}"#,
            projection_summary_json("01900000-0000-7000-8000-000000000001", "renamed session")
        );
        let (url, _server) = start_session_mock_server(move |_method, path| {
            if path.starts_with("/v1/sessions/") {
                (200, "application/json".into(), snapshot_body.clone())
            } else if path.starts_with("/v1/workspaces/ws-1/sessions/search") {
                (200, "application/json".into(), search_body.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let (mut projection, _tx) = http_projection_client(&url, "ws-1");
        let catalog = projection.session_catalog().unwrap();
        assert_eq!(catalog.len(), 1);
        // The durable title is "renamed session", not the transcript's "original prompt".
        assert_eq!(catalog[0].title, "renamed session");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_projection_client_search_catalog() {
        let body = format!(
            r#"{{"sessions":[{}]}}"#,
            projection_summary_json("01900000-0000-7000-8000-000000000001", "hello")
        );
        let (url, _server) = start_session_mock_server(move |_method, path| {
            if path.starts_with("/v1/workspaces/ws-1/sessions/search") {
                (200, "application/json".into(), body.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let (mut projection, _tx) = http_projection_client(&url, "ws-1");
        let results = projection.search_session_catalog("hello").unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "hello");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_projection_client_poll_returns_empty_when_idle() {
        let (mut projection, _tx) = http_projection_client("http://127.0.0.1:0", "ws-1");
        assert!(matches!(projection.poll(), SessionProjectionPoll::Empty));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_projection_client_poll_forwards_session_changed() {
        let (mut projection, tx) = http_projection_client("http://127.0.0.1:0", "ws-1");
        tx.send(super::ProjectionEvent::SessionChanged).unwrap();
        assert!(matches!(projection.poll(), SessionProjectionPoll::Event));
        // Event consumed → back to Empty.
        assert!(matches!(projection.poll(), SessionProjectionPoll::Empty));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_projection_client_poll_returns_closed_on_disconnect() {
        let (mut projection, tx) = http_projection_client("http://127.0.0.1:0", "ws-1");
        tx.send(super::ProjectionEvent::Closed).unwrap();
        assert!(matches!(projection.poll(), SessionProjectionPoll::Closed));
        // Sender dropped → Disconnected → Closed.
        drop(tx);
        assert!(matches!(projection.poll(), SessionProjectionPoll::Closed));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sse_bridge_forwards_session_changed_and_progress() {
        use axum::response::sse::{Event, Sse};
        use futures::stream;

        async fn events() -> Sse<impl stream::Stream<Item = Result<Event, std::convert::Infallible>>>
        {
            let stream = stream::iter(vec![
                Ok(Event::default()
                    .event("session_changed")
                    .data(r#"{"session_id":"s1","revision":7}"#)),
                Ok(Event::default().event("progress").data(
                    r#"{"session_id":"s1","turn_id":"01900000-0000-7000-8000-000000000001","progress":{"type":"assistant_delta","turn_id":"01900000-0000-7000-8000-000000000001","text":"hello"}}"#,
                )),
            ]);
            Sse::new(stream)
        }

        let app =
            axum::Router::new().route("/v1/workspaces/ws-1/events", axum::routing::get(events));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://127.0.0.1:{port}");

        let client = crate::server_client::ServerClient::new(url, "token".into());
        let (event_tx, event_rx) = std::sync::mpsc::channel::<super::ProjectionEvent>();
        let (progress_tx, progress_rx) =
            std::sync::mpsc::channel::<latte_core::SessionTransientProgress>();
        let bridge = super::spawn_sse_bridge(client, "ws-1".into(), event_tx, progress_tx);

        // SessionChanged forwarded.
        let event = event_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("timed out waiting for SessionChanged");
        assert!(matches!(event, super::ProjectionEvent::SessionChanged));

        // Progress forwarded.
        let progress = progress_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("timed out waiting for progress");
        assert_eq!(
            progress,
            latte_core::SessionTransientProgress::AssistantDelta {
                turn_id: TurnId::from_uuid(
                    uuid::Uuid::parse_str("01900000-0000-7000-8000-000000000001").unwrap()
                ),
                text: "hello".into(),
            }
        );

        // After the stream ends, the bridge sends a SessionChanged resync
        // signal before reconnecting so the TUI doesn't stay stale.
        let event = event_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("timed out waiting for resync SessionChanged after stream end");
        assert!(matches!(event, super::ProjectionEvent::SessionChanged));

        bridge.abort();
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sse_bridge_resyncs_after_reconnect() {
        // When the stream ends and the bridge reconnects, it must signal a
        // second SessionChanged once the new subscription is live, so events
        // lost in the reconnect window (stream end → resubscribe) are picked
        // up by the TUI. Without the post-reconnect resync, the TUI would
        // stay stale after a drop.
        use axum::response::sse::{Event, Sse};
        use futures::stream::{self, BoxStream};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new().route(
            "/v1/workspaces/ws-1/events",
            axum::routing::get({
                let calls = calls.clone();
                move || {
                    let calls = calls.clone();
                    async move {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        let stream: BoxStream<'static, Result<Event, std::convert::Infallible>> =
                            if n == 0 {
                                // First subscription: end immediately to force a reconnect.
                                Box::pin(stream::iter(Vec::new()))
                            } else {
                                // Subsequent subscriptions: stay open with no events.
                                Box::pin(stream::pending())
                            };
                        Sse::new(stream)
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://127.0.0.1:{port}");

        let client = crate::server_client::ServerClient::new(url, "token".into());
        let (event_tx, event_rx) = std::sync::mpsc::channel::<super::ProjectionEvent>();
        let (progress_tx, _progress_rx) =
            std::sync::mpsc::channel::<latte_core::SessionTransientProgress>();
        let bridge = super::spawn_sse_bridge(client, "ws-1".into(), event_tx, progress_tx);

        // First resync: the initial stream ended, so the bridge signals
        // SessionChanged before reconnecting.
        let event = event_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("timed out waiting for pre-reconnect resync");
        assert!(matches!(event, super::ProjectionEvent::SessionChanged));

        // Second resync: after the bridge resubscribes, it signals
        // SessionChanged again so the TUI refreshes against the live stream.
        let event = event_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("timed out waiting for post-reconnect resync");
        assert!(matches!(event, super::ProjectionEvent::SessionChanged));

        // The new stream stays open, so no further events arrive.
        assert!(
            event_rx.recv_timeout(Duration::from_millis(400)).is_err(),
            "unexpected extra event from an idle stream"
        );

        bridge.abort();
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sse_bridge_emits_closed_on_connect_failure() {
        // Bind and immediately drop a listener to get a definitely-closed port.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let url = format!("http://127.0.0.1:{port}");

        let client = crate::server_client::ServerClient::new(url, "token".into());
        let (event_tx, event_rx) = std::sync::mpsc::channel::<super::ProjectionEvent>();
        let (progress_tx, _progress_rx) =
            std::sync::mpsc::channel::<latte_core::SessionTransientProgress>();
        let bridge = super::spawn_sse_bridge(client, "ws-1".into(), event_tx, progress_tx);

        let event = event_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("timed out waiting for Closed");
        assert!(matches!(event, super::ProjectionEvent::Closed));
        bridge.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tui_setup_with_connects_to_embedded_server_and_builds_startup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join(".latte")).unwrap();
        std::fs::write(
            root.join(".latte/latte-code.jsonc"),
            r#"{version:1,default_model:"main/mock",providers:{main:{type:"openai-chat",models:["mock"],endpoint:"http://127.0.0.1:1",api_key:"test-workspace-own-key"}},verification:{argv:["/usr/bin/true"]}}"#,
        )
        .unwrap();
        let storage_home = dir.path().join("storage");
        let result = temp_env::with_vars([("HOME", Some(dir.path().as_os_str()))], || {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current()
                    .block_on(super::tui_setup_with(&root, &storage_home))
            })
        });
        let setup = result.expect("tui_setup_with should succeed");
        assert!(!setup.workspace_id.is_empty());
        assert!(!setup.bindings.is_empty());
        assert_eq!(setup.startup.default_provider, "main");
        assert_eq!(setup.startup.default_model, "mock");
        assert!(setup.startup_binding.is_some());
        assert_eq!(setup.startup.model_catalog.len(), setup.bindings.len());
        // Clean up: abort the SSE bridge and shut down the embedded server.
        setup.sse_task.abort();
        if let Some(embedded) = setup.embedded {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(embedded.shutdown());
            });
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_projection_client_exact_catalog_propagates_search_error() {
        let session_id = "01900000-0000-7000-8000-000000000001";
        let snapshot_body = format!(
            r#"{{"snapshot":{}}}"#,
            projection_snapshot_body(session_id, &projection_user_entry("hello", 1000))
        );
        let (url, _server) = start_session_mock_server(move |_method, path| {
            if path.starts_with("/v1/sessions/") {
                (200, "application/json".into(), snapshot_body.clone())
            } else if path.starts_with("/v1/workspaces/ws-1/sessions/search") {
                (
                    500,
                    "application/json".into(),
                    r#"{"error":"internal"}"#.into(),
                )
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let (mut projection, _tx) = http_projection_client(&url, "ws-1");
        let error = projection.exact_session_catalog(session_id).unwrap_err();
        assert!(error.contains("500"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn http_projection_client_exact_catalog_propagates_snapshot_error() {
        let session_id = "01900000-0000-7000-8000-000000000001";
        let (url, _server) = start_session_mock_server(move |_method, path| {
            if path.starts_with("/v1/sessions/") {
                (
                    500,
                    "application/json".into(),
                    r#"{"error":"internal"}"#.into(),
                )
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let (mut projection, _tx) = http_projection_client(&url, "ws-1");
        let error = projection.exact_session_catalog(session_id).unwrap_err();
        assert!(error.contains("500"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tui_setup_with_reports_internal_error_when_storage_home_unusable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join(".latte")).unwrap();
        std::fs::write(
            root.join(".latte/latte-code.jsonc"),
            r#"{version:1,default_model:"main/mock",providers:{main:{type:"openai-chat",models:["mock"],endpoint:"http://127.0.0.1:1",api_key:"test-workspace-own-key"}},verification:{argv:["/usr/bin/true"]}}"#,
        )
        .unwrap();
        // A file where the storage home directory would be created.
        std::fs::write(dir.path().join("blocked"), "not a directory").unwrap();
        let storage_home = dir.path().join("blocked/storage");
        let result = temp_env::with_vars([("HOME", Some(dir.path().as_os_str()))], || {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current()
                    .block_on(super::tui_setup_with(&root, &storage_home))
            })
        });
        let Err(code) = result else {
            panic!("tui_setup_with should fail");
        };
        assert_eq!(code, EXIT_INTERNAL);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_server_honors_lease_ttl_override() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join(".latte")).unwrap();
        std::fs::write(
            root.join(".latte/latte-code.jsonc"),
            r#"{version:1,default_model:"main/mock",providers:{main:{type:"openai-chat",models:["mock"],endpoint:"http://127.0.0.1:1",api_key:"test-workspace-own-key"}},verification:{argv:["/usr/bin/true"]}}"#,
        )
        .unwrap();
        let storage_home = dir.path().join("storage");
        temp_env::with_vars(
            [
                ("HOME", Some(dir.path().as_os_str())),
                ("LATTE_LEASE_TTL_MS", Some(std::ffi::OsStr::new("5000"))),
            ],
            || {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        let result = super::prepare_server(&root, &storage_home);
                        assert!(result.is_ok());
                    });
                })
            },
        );
    }

    #[tokio::test]
    async fn execute_session_command_inner_run_renders_text_without_json() {
        let session_id = uuid::Uuid::now_v7().to_string();
        let turn_id = uuid::Uuid::now_v7().to_string();
        let snapshot = terminal_snapshot_json(&session_id, &turn_id);
        let (url, _handle) = start_session_mock_server(move |method, path| {
            if path == "/v1/workspaces" && method == "POST" {
                (
                    200,
                    "application/json".into(),
                    r#"{"workspace_id":"ws-test"}"#.into(),
                )
            } else if path == "/v1/workspaces/ws-test/bindings" {
                (
                    200,
                    "application/json".into(),
                    r#"{"bindings":[{"is_default":true,"binding":{"version":2,"provider_name":"test","provider_type":"test","protocol":"test","model":"test","config_fingerprint":"test","tools_fingerprint":"test","aliases":{},"credential_ref_id":"test","data_scope_id":"test","credential_generation":1}}]}"#.into(),
                )
            } else if path == "/v1/workspaces/ws-test/sessions" && method == "POST" {
                (
                    200,
                    "application/json".into(),
                    r#"{"accepted_revision":1}"#.into(),
                )
            } else if path.starts_with("/v1/sessions/") {
                (200, "application/json".into(), snapshot.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::Run {
            prompt: "hello".to_string(),
            focus: None,
        };
        let cancel = std::future::pending::<()>();
        let result =
            super::execute_session_command_inner(&mut client, command, root, false, cancel).await;
        assert_eq!(result.unwrap(), EXIT_COMPLETED);
    }

    #[tokio::test]
    async fn execute_session_command_inner_list_renders_rows_without_json() {
        let session_id = "01900000-0000-7000-8000-000000000001";
        let session =
            projection_snapshot_body(session_id, &projection_user_entry("first prompt", 1000));
        let body = format!(r#"{{"sessions":[{session}],"next_cursor":null}}"#);
        let (url, _handle) = start_session_mock_server(move |_method, path| {
            if path == "/v1/workspaces" {
                (
                    200,
                    "application/json".into(),
                    r#"{"workspace_id":"ws-test"}"#.into(),
                )
            } else if path == "/v1/workspaces/ws-test/sessions" {
                (200, "application/json".into(), body.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::List;
        let cancel = std::future::pending::<()>();
        let result =
            super::execute_session_command_inner(&mut client, command, root, false, cancel).await;
        assert_eq!(result.unwrap(), EXIT_COMPLETED);
    }

    #[tokio::test]
    async fn execute_session_command_inner_show_renders_text_without_json() {
        let session_id = uuid::Uuid::now_v7().to_string();
        let turn_id = uuid::Uuid::now_v7().to_string();
        let snapshot = terminal_snapshot_json(&session_id, &turn_id);
        let (url, _handle) = start_session_mock_server(move |_method, path| {
            if path.starts_with("/v1/sessions/") {
                (200, "application/json".into(), snapshot.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::Show { session_id };
        let cancel = std::future::pending::<()>();
        let result =
            super::execute_session_command_inner(&mut client, command, root, false, cancel).await;
        assert_eq!(result.unwrap(), EXIT_COMPLETED);
    }

    #[tokio::test]
    async fn execute_session_command_inner_resume_completes() {
        let session_id = uuid::Uuid::now_v7().to_string();
        let turn_id = uuid::Uuid::now_v7().to_string();
        let snapshot = terminal_snapshot_json(&session_id, &turn_id);
        let (url, _handle) = start_session_mock_server(move |method, path| {
            if path == "/v1/workspaces" && method == "POST" {
                (
                    200,
                    "application/json".into(),
                    r#"{"workspace_id":"ws-test"}"#.into(),
                )
            } else if path.starts_with("/v1/sessions/") && path.ends_with("/follow-up") {
                (
                    200,
                    "application/json".into(),
                    r#"{"accepted_revision":2,"workspace_id":"ws-test"}"#.into(),
                )
            } else if path.starts_with("/v1/sessions/") {
                (200, "application/json".into(), snapshot.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::Resume {
            session_id,
            prompt: "continue".to_string(),
        };
        let cancel = std::future::pending::<()>();
        let result =
            super::execute_session_command_inner(&mut client, command, root, true, cancel).await;
        assert_eq!(result.unwrap(), EXIT_COMPLETED);
    }

    #[tokio::test]
    async fn execute_session_command_inner_resume_renders_text_without_json() {
        let session_id = uuid::Uuid::now_v7().to_string();
        let turn_id = uuid::Uuid::now_v7().to_string();
        let snapshot = terminal_snapshot_json(&session_id, &turn_id);
        let (url, _handle) = start_session_mock_server(move |method, path| {
            if path == "/v1/workspaces" && method == "POST" {
                (
                    200,
                    "application/json".into(),
                    r#"{"workspace_id":"ws-test"}"#.into(),
                )
            } else if path.starts_with("/v1/sessions/") && path.ends_with("/follow-up") {
                (
                    200,
                    "application/json".into(),
                    r#"{"accepted_revision":2,"workspace_id":"ws-test"}"#.into(),
                )
            } else if path.starts_with("/v1/sessions/") {
                (200, "application/json".into(), snapshot.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::Resume {
            session_id,
            prompt: "continue".to_string(),
        };
        let cancel = std::future::pending::<()>();
        let result =
            super::execute_session_command_inner(&mut client, command, root, false, cancel).await;
        assert_eq!(result.unwrap(), EXIT_COMPLETED);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn execute_session_command_reports_configuration_error_for_empty_storage_home() {
        let dir = tempfile::tempdir().unwrap();
        let args = vec!["list".to_string()];
        let code = temp_env::with_vars(
            [
                ("HOME", Some(dir.path().as_os_str())),
                ("LATTE_CODE_HOME", Some(std::ffi::OsStr::new(""))),
            ],
            || {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(super::execute_session_command(true, &args))
                })
            },
        );
        assert_eq!(code, EXIT_USAGE);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn execute_session_command_connects_to_remote_server_and_returns() {
        let (url, _handle) = start_session_mock_server(|method, path| {
            if path == "/health" {
                (200, "text/plain".into(), "ok".into())
            } else if path == "/v1/workspaces" && method == "POST" {
                (
                    200,
                    "application/json".into(),
                    r#"{"workspace_id":"ws-test"}"#.into(),
                )
            } else if path == "/v1/workspaces/ws-test/sessions" {
                (200, "application/json".into(), r#"{"sessions":[]}"#.into())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let args = vec![
            "list".to_string(),
            "--server".to_string(),
            url,
            "--token".to_string(),
            "dummy".to_string(),
        ];
        let code = temp_env::with_vars([("HOME", Some(dir.path().as_os_str()))], || {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current()
                    .block_on(super::execute_session_command(true, &args))
            })
        });
        assert_eq!(code, EXIT_COMPLETED);
    }

    // ------------------------------------------------------------------
    // SSE bridge receiver-drop coverage
    // ------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn sse_bridge_exits_when_receiver_dropped_after_stream_end() {
        // When the event receiver is dropped and the stream ends, the bridge's
        // resync send fails and the task exits cleanly (line 448).
        use axum::response::sse::{Event, Sse};
        use futures::stream;

        async fn events() -> Sse<impl stream::Stream<Item = Result<Event, std::convert::Infallible>>>
        {
            Sse::new(stream::iter(Vec::new()))
        }

        let app =
            axum::Router::new().route("/v1/workspaces/ws-1/events", axum::routing::get(events));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://127.0.0.1:{port}");

        let client = crate::server_client::ServerClient::new(url, "token".into());
        let (event_tx, event_rx) = std::sync::mpsc::channel::<super::ProjectionEvent>();
        let (progress_tx, _progress_rx) =
            std::sync::mpsc::channel::<latte_core::SessionTransientProgress>();
        let bridge = super::spawn_sse_bridge(client, "ws-1".into(), event_tx, progress_tx);

        // Drop the receiver immediately; the bridge's first resync send (after
        // the empty stream ends) fails → task exits.
        drop(event_rx);
        let result = tokio::time::timeout(Duration::from_secs(10), bridge).await;
        assert!(result.is_ok(), "bridge should exit when receiver dropped");
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sse_bridge_exits_when_receiver_dropped_before_event() {
        // When the event receiver is dropped and a SessionChanged event
        // arrives, the send fails and the bridge exits (line 433).
        use axum::response::sse::{Event, Sse};
        use futures::stream;

        async fn events() -> Sse<impl stream::Stream<Item = Result<Event, std::convert::Infallible>>>
        {
            let s = stream::unfold(0u32, |i| async move {
                if i >= 1 {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
                Some((
                    Ok(Event::default()
                        .event("session_changed")
                        .data(r#"{"session_id":"s1","revision":1}"#)),
                    i + 1,
                ))
            });
            Sse::new(s)
        }

        let app =
            axum::Router::new().route("/v1/workspaces/ws-1/events", axum::routing::get(events));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://127.0.0.1:{port}");

        let client = crate::server_client::ServerClient::new(url, "token".into());
        let (event_tx, event_rx) = std::sync::mpsc::channel::<super::ProjectionEvent>();
        let (progress_tx, _progress_rx) =
            std::sync::mpsc::channel::<latte_core::SessionTransientProgress>();
        let bridge = super::spawn_sse_bridge(client, "ws-1".into(), event_tx, progress_tx);

        // Drop the receiver before the delayed event arrives.
        drop(event_rx);
        let result = tokio::time::timeout(Duration::from_secs(10), bridge).await;
        assert!(result.is_ok(), "bridge should exit when receiver dropped");
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sse_bridge_exits_when_receiver_dropped_between_reconnects() {
        // The first stream ends → resync sent (receiver alive) → reconnect →
        // post-reconnect resync send fails (receiver dropped) → exit (line 422).
        use axum::response::sse::{Event, Sse};
        use futures::stream::{self, BoxStream};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new().route(
            "/v1/workspaces/ws-1/events",
            axum::routing::get({
                let calls = calls.clone();
                move || {
                    let calls = calls.clone();
                    async move {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        let stream: BoxStream<'static, Result<Event, std::convert::Infallible>> =
                            if n == 0 {
                                Box::pin(stream::iter(Vec::new()))
                            } else {
                                Box::pin(stream::pending())
                            };
                        Sse::new(stream)
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://127.0.0.1:{port}");

        let client = crate::server_client::ServerClient::new(url, "token".into());
        let (event_tx, event_rx) = std::sync::mpsc::channel::<super::ProjectionEvent>();
        let (progress_tx, _progress_rx) =
            std::sync::mpsc::channel::<latte_core::SessionTransientProgress>();
        let bridge = super::spawn_sse_bridge(client, "ws-1".into(), event_tx, progress_tx);

        // Receive the first resync (stream end), then drop the receiver so the
        // post-reconnect resync send fails.
        let event = event_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first resync");
        assert!(matches!(event, super::ProjectionEvent::SessionChanged));
        drop(event_rx);

        let result = tokio::time::timeout(Duration::from_secs(15), bridge).await;
        assert!(
            result.is_ok(),
            "bridge should exit after reconnect resync fails"
        );
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sse_bridge_drops_unparseable_progress() {
        // A progress event whose payload cannot deserialize into
        // SessionTransientProgress is silently dropped (line 441).
        use axum::response::sse::{Event, Sse};
        use futures::stream;

        async fn events() -> Sse<impl stream::Stream<Item = Result<Event, std::convert::Infallible>>>
        {
            let stream = stream::iter(vec![Ok(Event::default()
                .event("progress")
                .data(r#"{"session_id":"s1","turn_id":"r1","progress":{"type":"bogus"}}"#))]);
            Sse::new(stream)
        }

        let app =
            axum::Router::new().route("/v1/workspaces/ws-1/events", axum::routing::get(events));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://127.0.0.1:{port}");

        let client = crate::server_client::ServerClient::new(url, "token".into());
        let (event_tx, _event_rx) = std::sync::mpsc::channel::<super::ProjectionEvent>();
        let (progress_tx, progress_rx) =
            std::sync::mpsc::channel::<latte_core::SessionTransientProgress>();
        let bridge = super::spawn_sse_bridge(client, "ws-1".into(), event_tx, progress_tx);

        // The bogus progress must not be forwarded.
        assert!(
            progress_rx
                .recv_timeout(Duration::from_millis(500))
                .is_err(),
            "unparseable progress must be dropped"
        );
        bridge.abort();
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sse_bridge_forwards_queue_status_feedback() {
        use axum::response::sse::{Event, Sse};
        use futures::stream;

        async fn events() -> Sse<impl stream::Stream<Item = Result<Event, std::convert::Infallible>>>
        {
            let stream = stream::iter(vec![Ok(Event::default().event("queue_status").data(
                r#"{"session_id":"01900000-0000-7000-8000-000000000001","queue_id":"q-99","status":{"status":"rejected","expected_permission_mode":"ask","actual_permission_mode":"full_auto"}}"#,
            ))]);
            Sse::new(stream)
        }
        let sid = "01900000-0000-7000-8000-000000000001";

        let app =
            axum::Router::new().route("/v1/workspaces/ws-1/events", axum::routing::get(events));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://127.0.0.1:{port}");

        let client = crate::server_client::ServerClient::new(url, "token".into());
        let (event_tx, event_rx) = std::sync::mpsc::channel::<super::ProjectionEvent>();
        let (progress_tx, _progress_rx) =
            std::sync::mpsc::channel::<latte_core::SessionTransientProgress>();
        let (feedback_tx, feedback_rx) =
            std::sync::mpsc::channel::<latte_tui::session::SessionUiFeedback>();
        let bridge = super::spawn_sse_bridge_with_feedback(
            client,
            "ws-1".into(),
            event_tx,
            progress_tx,
            Some(feedback_tx),
        );

        let fb = feedback_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("expected QueueStatus feedback");
        assert_eq!(
            fb,
            latte_tui::session::SessionUiFeedback::queue_status(
                crate::server_client::parse_session_id(sid).unwrap(),
                "q-99".into(),
                latte_core::QueuedFollowUpStatus::Rejected {
                    expected_permission_mode: latte_core::PermissionMode::Ask,
                    actual_permission_mode: latte_core::PermissionMode::FullAuto,
                },
            )
        );
        let ev = event_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("expected SessionChanged wakeup");
        assert!(matches!(ev, super::ProjectionEvent::SessionChanged));
        bridge.abort();
        server.abort();
    }

    // ------------------------------------------------------------------
    // execute_session_command_inner edge cases
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn execute_session_command_inner_show_rejects_bad_session_id() {
        let (url, _handle) = start_session_mock_server(|_method, _path| {
            (
                404,
                "application/json".into(),
                r#"{"error":"not found"}"#.into(),
            )
        });
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::Show {
            session_id: "not-a-uuid".to_string(),
        };
        let cancel = std::future::pending::<()>();
        let result =
            super::execute_session_command_inner(&mut client, command, root, true, cancel).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn execute_session_command_inner_resume_propagates_follow_up_failure() {
        let (url, _handle) = start_session_mock_server(move |method, path| {
            if path == "/v1/workspaces" && method == "POST" {
                (
                    200,
                    "application/json".into(),
                    r#"{"workspace_id":"ws-test"}"#.into(),
                )
            } else if path.starts_with("/v1/sessions/") && path.ends_with("/follow-up") {
                (
                    500,
                    "application/json".into(),
                    r#"{"error":{"message":"follow-up failed"}}"#.into(),
                )
            } else if path.starts_with("/v1/sessions/") {
                (
                    200,
                    "application/json".into(),
                    terminal_snapshot_json(
                        "01900000-0000-7000-8000-000000000001",
                        "01900000-0000-7000-8000-000000000002",
                    ),
                )
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::Resume {
            session_id: "01900000-0000-7000-8000-000000000001".to_string(),
            prompt: "continue".to_string(),
        };
        let cancel = std::future::pending::<()>();
        let result =
            super::execute_session_command_inner(&mut client, command, root, true, cancel).await;
        assert!(result.is_err());
    }

    /// Starts a mock server that parks (never responds) on the given path
    /// prefix, so a timed cancel deterministically wins the select!.
    fn start_parking_mock_server(park_path_prefix: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 8192];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                let request = String::from_utf8_lossy(&buf[..n]);
                let request_line = request.lines().next().unwrap_or("");
                let path = request_line.split_whitespace().nth(1).unwrap_or("/");
                if path.starts_with(park_path_prefix) {
                    // Park forever; the client's cancel will fire first.
                    std::thread::sleep(Duration::from_mins(1));
                    continue;
                }

                let body = r#"{"workspace_id":"ws-test"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[tokio::test]
    async fn execute_session_command_inner_list_cancels_during_resolve() {
        let url = start_parking_mock_server("/v1/workspaces");
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::List;
        let cancel = tokio::time::sleep(Duration::from_millis(200));
        let result =
            super::execute_session_command_inner(&mut client, command, root, true, cancel).await;
        assert_eq!(result.unwrap(), super::EXIT_INTERRUPTED);
    }

    #[tokio::test]
    async fn execute_session_command_inner_list_cancels_during_list() {
        // Resolve succeeds, then the sessions list parks → cancel fires.
        let url = start_parking_mock_server("/v1/workspaces/ws-test/sessions");
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::List;
        let cancel = tokio::time::sleep(Duration::from_millis(200));
        let result =
            super::execute_session_command_inner(&mut client, command, root, true, cancel).await;
        assert_eq!(result.unwrap(), super::EXIT_INTERRUPTED);
    }

    #[tokio::test]
    async fn execute_session_command_inner_show_cancels_during_snapshot() {
        let url = start_parking_mock_server("/v1/sessions/");
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::Show {
            session_id: "01900000-0000-7000-8000-000000000001".to_string(),
        };
        let cancel = tokio::time::sleep(Duration::from_millis(200));
        let result =
            super::execute_session_command_inner(&mut client, command, root, true, cancel).await;
        assert_eq!(result.unwrap(), super::EXIT_INTERRUPTED);
    }

    #[tokio::test]
    async fn execute_session_command_inner_run_cancels_during_init() {
        // A run cancelled during resolve returns Cancelled { snapshot: None };
        // in non-json mode the no-snapshot branch (line 605) is exercised.
        let url = start_parking_mock_server("/v1/workspaces");
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::Run {
            prompt: "hello".to_string(),
            focus: None,
        };
        let cancel = tokio::time::sleep(Duration::from_millis(200));
        let result =
            super::execute_session_command_inner(&mut client, command, root, false, cancel).await;
        assert_eq!(result.unwrap(), super::EXIT_INTERRUPTED);
    }

    #[tokio::test]
    async fn execute_session_command_inner_resume_cancels_during_init() {
        // A resume cancelled during resolve returns Cancelled { snapshot: None };
        // in non-json mode the no-snapshot branch (line 622) is exercised.
        let url = start_parking_mock_server("/v1/workspaces");
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::Resume {
            session_id: "01900000-0000-7000-8000-000000000001".to_string(),
            prompt: "continue".to_string(),
        };
        let cancel = tokio::time::sleep(Duration::from_millis(200));
        let result =
            super::execute_session_command_inner(&mut client, command, root, false, cancel).await;
        assert_eq!(result.unwrap(), super::EXIT_INTERRUPTED);
    }

    #[tokio::test]
    async fn execute_session_command_inner_run_streams_progress() {
        // A run that receives SSE progress events exercises the progress
        // closure body (lines 585-588) before reaching a terminal snapshot.
        // The mock is stateful: the first two snapshot fetches return a
        // Running (non-terminal) snapshot so the SSE stream is opened, and
        // the third returns a terminal snapshot to complete the run.
        let session_id = "01900000-0000-7000-8000-000000000001";
        let turn_id = "01900000-0000-7000-8000-000000000002";
        let running_snapshot = format!(
            r#"{{"snapshot":{{"session_id":"{session_id}","revision":1,"sequence":1,"lifecycle":"running","binding":{{"version":2,"provider_name":"test","provider_type":"test","protocol":"test","model":"test","config_fingerprint":"test","tools_fingerprint":"test","aliases":{{}},"credential_ref_id":"test","data_scope_id":"test","credential_generation":1}},"latest_turn_id":"{turn_id}","active_turn_id":"{turn_id}","turns":[{{"turn_id":"{turn_id}","parent_turn_id":null,"ordinal":1,"status":"running","turn_revision":1,"completed_at_ms":null,"failure_code":null}}],"transcript":{{"entries":[],"next_after":null,"has_more":false}}}}}}"#
        );
        let terminal_snapshot = terminal_snapshot_json(session_id, turn_id);
        let snapshot_queue =
            std::sync::Mutex::new(vec![running_snapshot.clone(), terminal_snapshot]);
        let (url, _handle) = start_session_mock_server(move |method, path| {
            if path == "/v1/workspaces" && method == "POST" {
                (
                    200,
                    "application/json".into(),
                    r#"{"workspace_id":"ws-test"}"#.into(),
                )
            } else if path == "/v1/workspaces/ws-test/bindings" {
                (
                    200,
                    "application/json".into(),
                    r#"{"bindings":[{"is_default":true,"binding":{"version":2,"provider_name":"test","provider_type":"test","protocol":"test","model":"test","config_fingerprint":"test","tools_fingerprint":"test","aliases":{},"credential_ref_id":"test","data_scope_id":"test","credential_generation":1}}]}"#.into(),
                )
            } else if path == "/v1/workspaces/ws-test/sessions" && method == "POST" {
                (
                    200,
                    "application/json".into(),
                    r#"{"accepted_revision":1}"#.into(),
                )
            } else if path == "/v1/workspaces/ws-test/events" {
                // SSE stream with a progress event, then close (stream end →
                // reconnect → resync finds the terminal snapshot).
                let body = format!(
                    "event: progress\ndata: {{\"session_id\":\"{session_id}\",\"turn_id\":\"{turn_id}\",\"progress\":{{\"type\":\"assistant_delta\",\"turn_id\":\"{turn_id}\",\"text\":\"working\"}}}}\n\n"
                );
                (200, "text/event-stream".into(), body)
            } else if path.starts_with("/v1/sessions/") {
                let mut queue = snapshot_queue.lock().unwrap();
                let snapshot = if queue.len() > 1 {
                    queue.remove(0)
                } else {
                    queue[0].clone()
                };
                (200, "application/json".into(), snapshot)
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":"not found"}"#.into(),
                )
            }
        });
        let mut client = crate::server_client::ServerClient::new(url, "dummy".into());
        let root = std::path::Path::new("/tmp");
        let command = crate::server_client::SessionCommand::Run {
            prompt: "hello".to_string(),
            focus: None,
        };
        let cancel = std::future::pending::<()>();
        let result =
            super::execute_session_command_inner(&mut client, command, root, true, cancel).await;
        assert_eq!(result.unwrap(), EXIT_COMPLETED);
    }

    // ------------------------------------------------------------------
    // prepare_server builder closure coverage
    // ------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_server_builder_honors_lease_ttl_when_creating_workspace() {
        // The builder closure's `Some(ttl_ms)` branch (line 1375) is only
        // exercised when a workspace is actually created with LATTE_LEASE_TTL_MS
        // set in the environment.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join(".latte")).unwrap();
        std::fs::write(
            root.join(".latte/latte-code.jsonc"),
            r#"{version:1,default_model:"main/mock",providers:{main:{type:"openai-chat",models:["mock"],endpoint:"http://127.0.0.1:1",api_key:"test-workspace-own-key"}},verification:{argv:["/usr/bin/true"]}}"#,
        )
        .unwrap();
        let storage_home = dir.path().join("storage");
        temp_env::with_vars(
            [
                ("HOME", Some(dir.path().as_os_str())),
                ("LATTE_LEASE_TTL_MS", Some(std::ffi::OsStr::new("5000"))),
            ],
            || {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        let (state, _token, _token_path) =
                            super::prepare_server(&root, &storage_home).expect("prepare_server");
                        // Creating the workspace runs the builder closure with
                        // the lease TTL override applied.
                        let workspace = state
                            .workspaces
                            .get_or_create(&root)
                            .await
                            .expect("workspace creation should succeed");
                        assert!(!workspace.bindings().expect("bindings").is_empty());
                    });
                })
            },
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn spawn_tui_compact_action_delivers_compaction_feedback_for_ok_and_error() {
        let session_id = SessionId::from_uuid(
            uuid::Uuid::parse_str("01900000-0000-7000-8000-000000000001").unwrap(),
        );
        let turn_id = "01900000-0000-7000-8000-000000000002";
        let ok_body = format!(
            r#"{{"snapshot":{},"state":{{"nothing_to_compact":{{"reason":"nothing_to_compress"}}}}}}"#,
            projection_snapshot_body(&session_id.to_string(), &projection_user_entry("hi", 1))
        );
        let _ = turn_id;
        let (ok_url, _ok_server) = start_session_mock_server(move |method, path| {
            if method == "POST" && path.ends_with("/compact") {
                (200, "application/json".into(), ok_body.clone())
            } else {
                (
                    404,
                    "application/json".into(),
                    r#"{"error":{"type":"not_found","message":"missing"}}"#.into(),
                )
            }
        });
        let ok_client = crate::server_client::ServerClient::new(ok_url, "token".into());
        let (tx, rx) = std::sync::mpsc::channel();
        super::spawn_tui_compact_action(ok_client.handle(), tx, session_id);
        let feedback = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            feedback,
            latte_tui::session::SessionUiFeedback::Compaction(Ok(message))
                if message.contains("nothing to compact")
        ));

        let (err_url, _err_server) = start_session_mock_server(|_method, _path| {
            (
                409,
                "application/json".into(),
                r#"{"error":{"type":"conflict","message":"session is busy"}}"#.into(),
            )
        });
        let err_client = crate::server_client::ServerClient::new(err_url, "token".into());
        let (err_tx, err_rx) = std::sync::mpsc::channel();
        super::spawn_tui_compact_action(err_client.handle(), err_tx, session_id);
        let err_feedback = err_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            err_feedback,
            latte_tui::session::SessionUiFeedback::Compaction(Err(message))
                if message.contains("session is busy")
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)]
    async fn spawn_tui_queue_follow_up_and_status_actions_cover_v2_and_legacy_v1_contract() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use latte_tui::session::{SessionUiFeedback, SessionUiInput, SessionUiModel, reduce};

        let session_id = SessionId::from_uuid(
            uuid::Uuid::parse_str("01900000-0000-7000-8000-000000000021").unwrap(),
        );
        let active_turn_id = latte_core::TurnId::from_uuid(
            uuid::Uuid::parse_str("01900000-0000-7000-8000-000000000022").unwrap(),
        );
        let dispatched_turn_id = latte_core::TurnId::from_uuid(
            uuid::Uuid::parse_str("01900000-0000-7000-8000-000000000023").unwrap(),
        );
        let mut running_snapshot: latte_core::SessionSnapshot = serde_json::from_str(
            &projection_snapshot_body(&session_id.to_string(), &projection_user_entry("init", 1)),
        )
        .unwrap();
        running_snapshot.lifecycle = latte_core::SessionLifecycle::Running;
        running_snapshot.active_turn_id = Some(active_turn_id);
        running_snapshot.latest_turn_id = Some(active_turn_id);
        running_snapshot.turns = vec![latte_core::SessionTurnSummary {
            turn_id: active_turn_id,
            parent_turn_id: None,
            turn_ordinal: 1,
            status: latte_core::SessionTurnStatus::Running,
            turn_revision: 1,
            completed_at_ms: None,
            failure_code: None,
        }];

        // 1. Legacy v1 server returns `202 {"position":1}` without `queue_id`:
        //    TUI accepts the queued prompt without retry error or restoring composer text.
        let (v1_url, _v1_server) = start_session_mock_server(|method, path| {
            if method == "POST" && path.ends_with("/queue") {
                (202, "application/json".into(), r#"{"position":1}"#.into())
            } else {
                (404, "application/json".into(), "{}".into())
            }
        });
        let v1_client = crate::server_client::ServerClient::new(v1_url, "token".into());
        let mut v1_model = SessionUiModel::default();
        reduce(
            &mut v1_model,
            SessionUiInput::Snapshot(vec![running_snapshot.clone()]),
        );
        v1_model.composer = "legacy v1 follow-up".into();
        let _ = reduce(
            &mut v1_model,
            SessionUiInput::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        );
        let (v1_tx, v1_rx) = std::sync::mpsc::channel();
        super::spawn_tui_queue_follow_up_action(
            v1_client.handle(),
            v1_tx,
            1,
            "tui-q-v1-1".into(),
            session_id,
            Some(latte_core::PermissionMode::Ask),
            "legacy v1 follow-up".into(),
        );
        let fb1 = v1_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let fb2 = v1_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(fb1, SessionUiFeedback::queue_accepted(1, None));
        assert!(matches!(
            fb2,
            SessionUiFeedback::SubmissionResult {
                submission_id: 1,
                result: Ok(_)
            }
        ));
        reduce(
            &mut v1_model,
            SessionUiInput::QueueAccepted {
                submission_id: 1,
                queue_id: None,
            },
        );
        reduce(
            &mut v1_model,
            SessionUiInput::SubmissionCompleted { submission_id: 1 },
        );
        reduce(
            &mut v1_model,
            SessionUiInput::Snapshot(vec![running_snapshot.clone()]),
        );
        assert!(v1_model.submission_error.is_none());
        assert!(v1_model.composer.is_empty());
        assert!(v1_model.pending_submission.is_some());

        // 2. v2 queue receipt + status polling (`Queued` suppressed, `Dispatched` & `Discarded` forwarded) + error path.
        let disp_tid = dispatched_turn_id;
        let (v2_url, _v2_server) = start_session_mock_server(move |method, path| {
            if method == "POST" && path.ends_with("/queue") {
                (
                    202,
                    "application/json".into(),
                    r#"{"queue_id":"q-v2","position":1}"#.into(),
                )
            } else if method == "GET" && path.ends_with("/queue/q-queued") {
                (
                    200,
                    "application/json".into(),
                    r#"{"queue_id":"q-queued","status":"queued"}"#.into(),
                )
            } else if method == "GET" && path.ends_with("/queue/q-disp") {
                (
                    200,
                    "application/json".into(),
                    format!(
                        r#"{{"queue_id":"q-disp","status":"dispatched","turn_id":"{disp_tid}"}}"#
                    ),
                )
            } else if method == "GET" && path.ends_with("/queue/q-disc") {
                (
                    200,
                    "application/json".into(),
                    r#"{"queue_id":"q-disc","status":"discarded"}"#.into(),
                )
            } else {
                (
                    409,
                    "application/json".into(),
                    r#"{"error":{"type":"conflict","message":"permission mode changed"}}"#.into(),
                )
            }
        });
        let v2_client = crate::server_client::ServerClient::new(v2_url, "token".into());
        let (v2_tx, v2_rx) = std::sync::mpsc::channel();
        super::spawn_tui_queue_follow_up_action(
            v2_client.handle(),
            v2_tx.clone(),
            2,
            "q-v2".into(),
            session_id,
            Some(latte_core::PermissionMode::Ask),
            "v2 follow-up".into(),
        );
        assert_eq!(
            v2_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SessionUiFeedback::queue_accepted(2, Some("q-v2".into()))
        );
        assert!(matches!(
            v2_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SessionUiFeedback::SubmissionResult {
                submission_id: 2,
                result: Ok(_)
            }
        ));

        super::spawn_tui_check_queued_follow_up_action(
            v2_client.handle(),
            v2_tx.clone(),
            session_id,
            "q-queued".into(),
            false,
        );
        super::spawn_tui_check_queued_follow_up_action(
            v2_client.handle(),
            v2_tx.clone(),
            session_id,
            "q-queued".into(),
            true,
        );
        assert_eq!(
            v2_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SessionUiFeedback::queue_status(
                session_id,
                "q-queued".into(),
                latte_core::QueuedFollowUpStatus::Queued,
            )
        );
        super::spawn_tui_check_queued_follow_up_action(
            v2_client.handle(),
            v2_tx.clone(),
            session_id,
            "q-disp".into(),
            false,
        );
        assert_eq!(
            v2_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SessionUiFeedback::queue_status(
                session_id,
                "q-disp".into(),
                latte_core::QueuedFollowUpStatus::Dispatched {
                    turn_id: dispatched_turn_id,
                },
            )
        );
        super::spawn_tui_check_queued_follow_up_action(
            v2_client.handle(),
            v2_tx,
            session_id,
            "q-disc".into(),
            false,
        );
        assert_eq!(
            v2_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SessionUiFeedback::queue_status(
                session_id,
                "q-disc".into(),
                latte_core::QueuedFollowUpStatus::Discarded,
            )
        );

        let (conflict_url, _conflict_server) = start_session_mock_server(|method, path| {
            if method == "GET" && path.ends_with("/queue/q-conflict") {
                (
                    200,
                    "application/json".into(),
                    r#"{"queue_id":"q-conflict","status":"expired"}"#.into(),
                )
            } else if method == "GET" && path.ends_with("/queue/q-settled-disc") {
                (
                    200,
                    "application/json".into(),
                    r#"{"queue_id":"q-settled-disc","status":"discarded"}"#.into(),
                )
            } else {
                (
                    409,
                    "application/json".into(),
                    r#"{"error":{"type":"conflict","message":"mode mismatch"}}"#.into(),
                )
            }
        });
        let conflict_client = crate::server_client::ServerClient::new(conflict_url, "token".into());
        let (c_tx, c_rx) = std::sync::mpsc::channel();
        super::spawn_tui_queue_follow_up_action(
            conflict_client.handle(),
            c_tx.clone(),
            3,
            "q-conflict".into(),
            session_id,
            Some(latte_core::PermissionMode::Ask),
            "conflict".into(),
        );
        assert!(matches!(
            c_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SessionUiFeedback::SubmissionResult { submission_id: 3, result: Err(err) }
                if err.contains("mode mismatch")
        ));
        super::spawn_tui_queue_follow_up_action(
            conflict_client.handle(),
            c_tx,
            30,
            "q-settled-disc".into(),
            session_id,
            Some(latte_core::PermissionMode::Ask),
            "settled discarded".into(),
        );
        assert_eq!(
            c_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SessionUiFeedback::queue_accepted(30, Some("q-settled-disc".into()))
        );
        assert_eq!(
            c_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SessionUiFeedback::queue_status(
                session_id,
                "q-settled-disc".into(),
                latte_core::QueuedFollowUpStatus::Discarded,
            )
        );

        // 3. Lost HTTP 202 recovery:
        //    (a) POST /queue returns 502 after server accepted, immediate GET /queue/{id} recovers `Dispatched`;
        //    (b) Both POST /queue and GET /queue/{id} fail -> emits `QueueUncertain`;
        //    (c) Subsequent `spawn_tui_follow_up_action` with `uncertain_queue_id` checks `GET /queue/{id}`:
        //        - when probe fails again -> emits `QueueUncertain` without calling `POST /follow-up`;
        //        - when probe recovers `Dispatched` -> reconciles without calling `POST /follow-up`!
        let follow_up_posts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let follow_up_posts_srv = std::sync::Arc::clone(&follow_up_posts);
        let probe_available = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let probe_available_srv = std::sync::Arc::clone(&probe_available);
        let (lost_url, _lost_server) = start_session_mock_server(move |method, path| {
            if method == "POST" && path.ends_with("/queue") {
                (
                    502,
                    "application/json".into(),
                    r#"{"error":{"type":"bad_gateway","message":"lost 202"}}"#.into(),
                )
            } else if method == "GET" && path.contains("/queue/q-lost-") {
                if probe_available_srv.load(std::sync::atomic::Ordering::SeqCst) {
                    (
                        200,
                        "application/json".into(),
                        format!(
                            r#"{{"queue_id":"{}","status":"dispatched","turn_id":"{disp_tid}"}}"#,
                            path.rsplit('/').next().unwrap_or_default()
                        ),
                    )
                } else {
                    (
                        503,
                        "application/json".into(),
                        r#"{"error":{"type":"unavailable","message":"probe down"}}"#.into(),
                    )
                }
            } else if method == "POST" && path.ends_with("/follow-up") {
                follow_up_posts_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (
                    202,
                    "application/json".into(),
                    r#"{"accepted_revision":3,"workspace_id":"ws"}"#.into(),
                )
            } else {
                (404, "application/json".into(), "{}".into())
            }
        });
        let lost_client = crate::server_client::ServerClient::new(lost_url, "token".into());
        let (l_tx, l_rx) = std::sync::mpsc::channel();
        // (a) Immediate probe succeeds -> recovers `QueueAccepted` + `QueueStatus(Dispatched)`.
        super::spawn_tui_queue_follow_up_action(
            lost_client.handle(),
            l_tx.clone(),
            4,
            "q-lost-1".into(),
            session_id,
            Some(latte_core::PermissionMode::Ask),
            "recover immediately".into(),
        );
        assert_eq!(
            l_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SessionUiFeedback::queue_accepted(4, Some("q-lost-1".into()))
        );
        assert_eq!(
            l_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SessionUiFeedback::queue_status(
                session_id,
                "q-lost-1".into(),
                latte_core::QueuedFollowUpStatus::Dispatched {
                    turn_id: dispatched_turn_id,
                },
            )
        );
        // (b) Both POST /queue and probe fail -> emits `QueueUncertain`.
        probe_available.store(false, std::sync::atomic::Ordering::SeqCst);
        super::spawn_tui_queue_follow_up_action(
            lost_client.handle(),
            l_tx.clone(),
            5,
            "q-lost-2".into(),
            session_id,
            Some(latte_core::PermissionMode::Ask),
            "retry when ready".into(),
        );
        assert!(matches!(
            l_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SessionUiFeedback::QueueUncertain {
                submission_id: 5,
                ..
            }
        ));
        // Ready retry while probe is STILL down -> emits `QueueUncertain` and never calls `/follow-up`.
        super::spawn_tui_follow_up_action(
            lost_client.handle(),
            l_tx.clone(),
            6,
            session_id,
            2,
            Some(latte_core::PermissionMode::Ask),
            Some("q-lost-2".into()),
            "retry when ready".into(),
        );
        assert!(matches!(
            l_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SessionUiFeedback::QueueUncertain {
                submission_id: 6,
                ..
            }
        ));
        // (c) Probe recovers -> `spawn_tui_follow_up_action` reconciles `q-lost-2`
        //     without posting a duplicate `/follow-up` request!
        probe_available.store(true, std::sync::atomic::Ordering::SeqCst);
        super::spawn_tui_follow_up_action(
            lost_client.handle(),
            l_tx,
            7,
            session_id,
            2,
            Some(latte_core::PermissionMode::Ask),
            Some("q-lost-2".into()),
            "retry when ready".into(),
        );
        assert_eq!(
            l_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SessionUiFeedback::queue_accepted(7, Some("q-lost-2".into()))
        );
        assert_eq!(
            l_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SessionUiFeedback::queue_status(
                session_id,
                "q-lost-2".into(),
                latte_core::QueuedFollowUpStatus::Dispatched {
                    turn_id: dispatched_turn_id,
                },
            )
        );
        assert_eq!(
            follow_up_posts.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "must not start a second turn when uncertain queue_id already dispatched"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)]
    async fn tui_action_dispatcher_routes_actions_and_chains_permission_modes() {
        use latte_tui::session::{SessionManagementOutcome, SessionUiAction, SessionUiFeedback};

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

        let ids = latte_core::SystemIdSource::default();
        let session_id = SessionId::from_uuid(ids.next_uuid_v7());
        let forked_id = SessionId::from_uuid(ids.next_uuid_v7());
        let snap: latte_core::SessionSnapshot = serde_json::from_str(&projection_snapshot_body(
            &session_id.to_string(),
            &projection_user_entry("hi", 1),
        ))
        .unwrap();
        let turn_id = snap
            .latest_turn_id
            .unwrap_or_else(|| latte_core::TurnId::from_uuid(ids.next_uuid_v7()));
        let binding = snap.binding.clone();
        let mut fork_snap = snap.clone();
        fork_snap.session_id = forked_id;
        let snap_json = serde_json::to_string(&serde_json::json!({ "snapshot": snap })).unwrap();
        let fork_json =
            serde_json::to_string(&serde_json::json!({ "snapshot": fork_snap })).unwrap();
        let compact_json = format!(
            r#"{{"snapshot":{},"state":{{"nothing_to_compact":{{"reason":"nothing_to_compress"}}}}}}"#,
            serde_json::to_string(&snap).unwrap()
        );
        let page_json = serde_json::to_string(&latte_core::TranscriptPage {
            entries: Vec::new(),
            next_after: None,
            has_more: false,
        })
        .unwrap();

        let perm_ver = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        let perm_ver_srv = std::sync::Arc::clone(&perm_ver);
        let (mock_url, _mock_srv) = start_session_mock_server(move |method, path| {
            if method == "PATCH" && path.starts_with("/v1/sessions/") {
                (200, "application/json".into(), snap_json.clone())
            } else if method == "POST" && path.ends_with("/fork") {
                (200, "application/json".into(), fork_json.clone())
            } else if method == "POST" && path.ends_with("/sessions") {
                (
                    202,
                    "application/json".into(),
                    r#"{"accepted_revision":1}"#.into(),
                )
            } else if method == "POST" && path.ends_with("/permission-mode") {
                let next = perm_ver_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                if next >= 4 {
                    (
                        409,
                        "application/json".into(),
                        r#"{"error":{"type":"conflict","message":"stale version"}}"#.into(),
                    )
                } else {
                    (
                        200,
                        "application/json".into(),
                        format!(
                            r#"{{"permission_mode":"auto_edit","permission_mode_version":{next}}}"#
                        ),
                    )
                }
            } else if method == "POST" && path.ends_with("/compact") {
                (200, "application/json".into(), compact_json.clone())
            } else if method == "POST" && path.ends_with("/follow-up") {
                (
                    202,
                    "application/json".into(),
                    r#"{"accepted_revision":3,"workspace_id":"ws-1"}"#.into(),
                )
            } else if method == "POST" && path.ends_with("/queue") {
                (
                    202,
                    "application/json".into(),
                    r#"{"queue_id":"q-disp-0","position":0}"#.into(),
                )
            } else if method == "GET" && path.contains("/queue/") {
                (
                    200,
                    "application/json".into(),
                    format!(
                        r#"{{"queue_id":"q-disp-0","status":"dispatched","turn_id":"{turn_id}"}}"#
                    ),
                )
            } else if method == "GET"
                && (path.contains("/transcript?") || path.ends_with("/transcript"))
            {
                (200, "application/json".into(), page_json.clone())
            } else if (method == "GET" && path.starts_with("/v1/sessions/")) || method == "POST" {
                (200, "application/json".into(), snap_json.clone())
            } else {
                (404, "application/json".into(), "{}".into())
            }
        });

        let client = crate::server_client::ServerClient::new(mock_url, "token".into());
        let bindings = vec![serde_json::json!({
            "provider_name": "main",
            "model": "mock",
            "binding": serde_json::to_value(&binding).unwrap(),
        })];

        // 1. Dispatcher without `startup_binding` returns configuration hint on `Start`,
        //    and unknown `provider/model` fails fast on `StartWithModel` and `SwitchModel`.
        let (no_bind_tx, no_bind_rx) = std::sync::mpsc::channel();
        let (no_bind_disp, no_bind_worker) = super::TuiActionDispatcher::new(
            dir.path().to_path_buf(),
            None,
            latte_core::PermissionMode::Ask,
            bindings.clone(),
            client.handle(),
            no_bind_tx,
            "ws-1".into(),
        );
        no_bind_disp
            .dispatch(SessionUiAction::Start {
                submission_id: 100,
                prompt: "hi".into(),
            })
            .unwrap();
        assert!(matches!(
            no_bind_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            SessionUiFeedback::SubmissionResult {
                submission_id: 100,
                result: Err(_)
            }
        ));
        no_bind_disp
            .dispatch(SessionUiAction::StartWithModel {
                submission_id: 101,
                prompt: "hi".into(),
                provider_name: "missing".into(),
                model: "none".into(),
            })
            .unwrap();
        assert!(matches!(
            no_bind_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            SessionUiFeedback::SubmissionResult {
                submission_id: 101,
                result: Err(_)
            }
        ));
        no_bind_disp
            .dispatch(SessionUiAction::SwitchModel {
                switch_id: 102,
                session_id,
                expected_session_revision: 2,
                provider_name: "missing".into(),
                model: "none".into(),
            })
            .unwrap();
        assert!(matches!(
            no_bind_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            SessionUiFeedback::ModelSwitchResult {
                switch_id: 102,
                result: Err(_)
            }
        ));
        drop(no_bind_disp);
        no_bind_worker.await.unwrap();

        // 2. Full dispatcher covers every action arm + permission-mode version chaining + exit mapping.
        let (fb_tx, fb_rx) = std::sync::mpsc::channel();
        let (disp, worker) = super::TuiActionDispatcher::new(
            dir.path().to_path_buf(),
            Some(binding),
            latte_core::PermissionMode::Ask,
            bindings,
            client.handle(),
            fb_tx,
            "ws-1".into(),
        );
        disp.dispatch(SessionUiAction::SetPermissionMode {
            change_id: 1,
            session_id: None,
            expected_permission_mode_version: None,
            mode: latte_core::PermissionMode::AutoEdit,
        })
        .unwrap();
        for action in [
            SessionUiAction::RenameSession {
                session_id,
                title: "renamed".into(),
            },
            SessionUiAction::ForkSession {
                session_id,
                title: Some("forked".into()),
            },
            SessionUiAction::Start {
                submission_id: 1,
                prompt: "first".into(),
            },
            SessionUiAction::StartWithModel {
                submission_id: 2,
                prompt: "second".into(),
                provider_name: "main".into(),
                model: "mock".into(),
            },
            SessionUiAction::FollowUp {
                submission_id: 3,
                session_id,
                expected_session_revision: 2,
                expected_permission_mode: Some(latte_core::PermissionMode::Ask),
                uncertain_queue_id: None,
                prompt: "follow".into(),
            },
            SessionUiAction::QueueFollowUp {
                submission_id: 4,
                queue_id: "q-disp-0".into(),
                session_id,
                expected_permission_mode: Some(latte_core::PermissionMode::Ask),
                prompt: "queued".into(),
            },
            SessionUiAction::CheckQueuedFollowUp {
                session_id,
                queue_id: "q-disp-0".into(),
                include_queued: true,
            },
            SessionUiAction::SetPermissionMode {
                change_id: 10,
                session_id: Some(session_id),
                expected_permission_mode_version: Some(1),
                mode: latte_core::PermissionMode::AutoEdit,
            },
            SessionUiAction::SetPermissionMode {
                change_id: 11,
                session_id: Some(session_id),
                expected_permission_mode_version: Some(1),
                mode: latte_core::PermissionMode::AutoEdit,
            },
            SessionUiAction::SetPermissionMode {
                change_id: 12,
                session_id: Some(session_id),
                expected_permission_mode_version: Some(1),
                mode: latte_core::PermissionMode::FullAuto,
            },
            SessionUiAction::ResolvePermission {
                session_id,
                request_id: "eff-allow".into(),
                allow: true,
            },
            SessionUiAction::ResolvePermission {
                session_id,
                request_id: "eff-deny".into(),
                allow: false,
            },
            SessionUiAction::ProvideInput {
                submission_id: 5,
                session_id,
                request_id: "req-in".into(),
                value: "answer".into(),
            },
            SessionUiAction::Cancel { session_id },
            SessionUiAction::ReconcileUnknown {
                session_id,
                effect_id: "eff-unk".parse().unwrap(),
            },
            SessionUiAction::CompactSession { session_id },
            SessionUiAction::SwitchModel {
                switch_id: 6,
                session_id,
                expected_session_revision: 2,
                provider_name: "main".into(),
                model: "mock".into(),
            },
            SessionUiAction::ViewerRefresh { request_id: 1 },
            SessionUiAction::ViewerExpandDir {
                refresh_gen: 1,
                path: "src".into(),
            },
            SessionUiAction::ViewerLoadPreview {
                request_id: 2,
                path: "src/lib.rs".into(),
            },
            SessionUiAction::ViewerLoadDiff {
                request_id: 3,
                path: "src/lib.rs".into(),
            },
            SessionUiAction::LoadOlderTranscript {
                session_id,
                before_sequence: 10,
            },
            SessionUiAction::RefreshSnapshots,
            SessionUiAction::ShowSessions { query: None },
            SessionUiAction::SearchSessions {
                query: "demo".into(),
            },
            SessionUiAction::OpenSession { session_id },
            SessionUiAction::Quit,
        ] {
            disp.dispatch(action).unwrap();
        }
        drop(disp);
        worker.await.unwrap();

        // Drain all async task feedbacks to completion.
        let mut received = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Ok(item) = fb_rx.recv_timeout(Duration::from_millis(150)) {
                received.push(item);
            } else {
                break;
            }
        }
        assert!(
            received.iter().any(|fb| matches!(
                fb,
                SessionUiFeedback::SessionManagement(Ok(SessionManagementOutcome::Updated(_)))
            )),
            "missing rename feedback: {received:?}"
        );
        assert!(
            received.iter().any(|fb| matches!(
                fb,
                SessionUiFeedback::SessionManagement(Ok(SessionManagementOutcome::Forked(id)))
                    if *id == forked_id
            )),
            "missing fork feedback: {received:?}"
        );
        assert!(
            received.iter().any(|fb| matches!(
                fb,
                SessionUiFeedback::PermissionModeResult {
                    change_id: 11,
                    result: Ok(3),
                    ..
                }
            )),
            "missing chained permission-mode feedback: {received:?}"
        );
        assert!(
            received.iter().any(|fb| matches!(
                fb,
                SessionUiFeedback::PermissionModeResult {
                    change_id: 12,
                    result: Err(_),
                    ..
                }
            )),
            "missing conflict permission-mode feedback: {received:?}"
        );
        assert!(
            received
                .iter()
                .any(|fb| matches!(fb, SessionUiFeedback::ViewerUpdate(_))),
            "missing viewer update feedback: {received:?}"
        );

        assert_eq!(super::map_tui_exit_result(Ok(())), super::EXIT_COMPLETED);
        assert_eq!(
            super::map_tui_exit_result(Err(latte_tui::TuiError::Interrupted)),
            super::EXIT_INTERRUPTED
        );
        assert_eq!(
            super::map_tui_exit_result(Err(latte_tui::TuiError::NonTty)),
            super::EXIT_USAGE
        );
        assert_eq!(
            super::map_tui_exit_result(Err(latte_tui::TuiError::Io(std::io::Error::other("io")))),
            super::EXIT_INTERNAL
        );
    }
}
