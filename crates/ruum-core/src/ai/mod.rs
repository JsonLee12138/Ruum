//! Unified AI execution router, prompt builder, and proposal validator across
//! CLI assistants, Direct APIs (`OpenAI` / `Anthropic`), and Ruum Cloud.

pub mod api;
pub mod cloud;
pub mod prompt;
pub mod proposal;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use zeroize::Zeroizing;

pub use crate::AiProgressStage;
use crate::ai_cli::{CliAiAdapter, CommandRunner};
use crate::credentials::LazyCredentialStore;
use crate::docker_adapter::DockerProbeStatus;
use crate::i18n::Locale;
use crate::mcp::{McpServer, local_read_only_tool_definitions};
use crate::scan::{ScanHandle, ScanOptions};
use crate::scan_cache::{
    EXTERNAL_SCAN_CANCELLED, LocalScanCoordinator, SCAN_CACHE_TTL,
    SCAN_CANCELLED_SENTINEL, normalize_local_cache_key,
};
use crate::space::SpaceInfo;
use crate::storage::AiConfig;
use crate::trash_adapter::TrashOs;
use crate::tree::Node;
use crate::watchdog_config::{AiCliProvider, CleanupProposal, WatchdogConfig};

pub use self::api::DirectApiAiAdapter;
pub use self::cloud::RuumCloudAiAdapter;
pub use self::prompt::{
    ReclaimCandidateSummary, TreeCandidate, TreeCandidates,
    build_analysis_prompt, build_analysis_prompt_with_candidates,
    build_tree_analysis_prompt, collect_reclaimable_candidates,
    collect_reclaimable_candidates_with_home, collect_tree_candidates,
    collect_tree_candidates_for_os,
};
pub use self::proposal::{
    extract_json, parse_and_validate_proposal,
    parse_and_validate_proposal_full, parse_and_validate_proposal_with_tree,
    validate_proposal_against_tree, validate_proposal_against_tree_with_locale,
};
/// Re-exported cooperative cancellation token shared across Core, ADK, and GUI.
pub use ruum_adk::CancelToken;

/// Environment variable checked as a headless fallback for direct API keys.
pub const ENV_AI_API_KEY: &str = "RUUM_AI_API_KEY";

/// Sentinel model identifier sent to Ruum Cloud when Auto routing is active.
pub const CLOUD_AUTO_MODEL_ID: &str = "auto";

/// Sentinel error string returned when an AI operation is cooperatively cancelled.
pub const AI_CANCELLED_SENTINEL: &str = SCAN_CANCELLED_SENTINEL;

/// Pre-warm the cached Ruum Cloud JWT once under the shared single-flight lock.
pub fn prewarm_cloud_jwt_for_context(ctx: &AiExecutionContext) {
    if let Ok(client) = cloud::build_cloud_client_from_context(ctx) {
        let _ = client.ensure_valid_jwt();
    }
}

/// Returns `true` when `RUUM_AI_API_KEY` is present and non-empty.
#[must_use]
pub fn env_api_key_present() -> bool {
    std::env::var(ENV_AI_API_KEY).is_ok_and(|val| !val.trim().is_empty())
}

pub(crate) fn ai_config_from_legacy(config: &WatchdogConfig) -> AiConfig {
    AiConfig {
        auto_analyze_on_alert: config.ai_auto_analyze,
        provider: config.ai_provider,
        custom_command: config.custom_command.clone(),
        extra_args: config.extra_args.clone(),
        model: config.model.clone(),
        ..AiConfig::default()
    }
}

/// Returns `true` when `err` represents cooperative cancellation (must stay silent).
#[must_use]
pub fn is_ai_cancelled_error(err: &str) -> bool {
    let trimmed = err.trim();
    trimmed == AI_CANCELLED_SENTINEL || trimmed.contains(AI_CANCELLED_SENTINEL)
}

/// Return a compact single-line diagnostic snippet bounded by character count.
pub(crate) fn first_line_snippet(text: &str, max_chars: usize) -> String {
    let line = text
        .lines()
        .map(crate::ai_cli::clean_terminal_line)
        .map(|s| s.trim().to_string())
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    if line.chars().count() <= max_chars {
        line
    } else {
        let prefix: String = line.chars().take(max_chars).collect();
        format!("{prefix}…")
    }
}

/// An AI model discovered from a backend or its local configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredModel {
    /// Model identifier passed to `--model` (e.g. `gemini-4-hydrogen-high`).
    pub id: String,
    /// Human-readable display label.
    pub label: String,
    /// Optional upstream provider (populated for multi-provider CLIs like Pi).
    pub provider: Option<String>,
}

/// Combined result of probing connectivity and available models.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionTestResult {
    /// Readiness & version summary.
    pub version_message: String,
    /// Models discovered for selection.
    pub models: Vec<DiscoveredModel>,
    /// Optional note when model discovery fell back or is unsupported.
    pub model_note: Option<String>,
}

/// Latency & health outcome for a single model speed probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelSpeedResult {
    /// Model identifier that was benchmarked (or `(default)`).
    pub model: String,
    /// Round-trip execution time in milliseconds.
    pub elapsed_ms: u64,
    /// Whether the probe exited cleanly.
    pub ok: bool,
    /// Short response snippet or failure reason.
    pub detail: String,
}

/// Discriminant of the AI execution backend backing a provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiBackendKind {
    Cli,
    DirectApi,
    RuumCloud,
}

/// Execution-time credential, locale, root, and HTTP overrides for AI operations.
#[derive(Clone, Default)]
pub struct AiExecutionContext {
    pub api_key: Option<Zeroizing<String>>,
    pub credential_store: Option<LazyCredentialStore>,
    pub allow_insecure_http: bool,
    pub db_path: Option<PathBuf>,
    pub cloud_base_url: Option<String>,
    pub locale: Option<Locale>,
    pub user_home: Option<PathBuf>,
    pub volume_space: Option<SpaceInfo>,
    pub local_docker: Option<DockerProbeStatus>,
    pub local_scan_coordinator: Option<Arc<LocalScanCoordinator>>,
    pub event_key: Option<String>,
    pub cancel: Option<CancelToken>,
    pub stage_slot: Option<Arc<AtomicU8>>,
    pub on_stage: Option<Arc<dyn Fn(AiProgressStage) + Send + Sync>>,
    pub skip_analysis: bool,
    pub disable_fallback_scan: bool,
}

impl AiExecutionContext {
    /// Override the direct API key (used by GUI drafts and offline tests).
    #[must_use]
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        let raw = key.into();
        let trimmed = raw.trim();
        self.api_key =
            (!trimmed.is_empty()).then(|| Zeroizing::new(trimmed.to_owned()));
        self
    }

    /// Inject a custom [`LazyCredentialStore`] instead of opening the default
    /// desktop store.
    #[must_use]
    pub fn with_credential_store(mut self, store: LazyCredentialStore) -> Self {
        self.credential_store = Some(store);
        self
    }

    /// Allow non-loopback `http://` endpoints when explicitly requested.
    #[must_use]
    pub const fn with_allow_insecure_http(mut self, allow: bool) -> Self {
        self.allow_insecure_http = allow;
        self
    }

    /// Inject an explicit `SQLite` database path for `RuumCloud` state access.
    #[must_use]
    pub fn with_db_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.db_path = Some(path.into());
        self
    }

    /// Override the Ruum Cloud gateway base URL (primarily for offline tests).
    #[must_use]
    pub fn with_cloud_base_url(mut self, url: impl Into<String>) -> Self {
        let raw = url.into();
        let trimmed = raw.trim();
        self.cloud_base_url = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        self
    }

    /// Override the UI/output [`Locale`] used for AI summaries, reasons, and warnings.
    #[must_use]
    pub const fn with_locale(mut self, locale: Locale) -> Self {
        self.locale = Some(locale);
        self
    }

    /// Provide the real user home directory when analyzing non-home roots.
    #[must_use]
    pub fn with_user_home(mut self, home: impl Into<PathBuf>) -> Self {
        let p = home.into();
        if !p.as_os_str().is_empty() {
            self.user_home = Some(p);
        }
        self
    }

    /// Provide pre-measured [`SpaceInfo`] for the analyzed volume.
    #[must_use]
    pub const fn with_volume_space(mut self, space: SpaceInfo) -> Self {
        self.volume_space = Some(space);
        self
    }

    /// Provide a read-only local [`DockerProbeStatus`] snapshot for local analysis.
    #[must_use]
    pub fn with_local_docker(mut self, docker: DockerProbeStatus) -> Self {
        self.local_docker = Some(docker);
        self
    }

    /// Attach a shared [`LocalScanCoordinator`] so AI analysis and its
    /// in-process MCP server reuse 60s cached trees and coalesce onto running
    /// scans.
    #[must_use]
    pub fn with_local_scan_coordinator(
        mut self,
        coordinator: Arc<LocalScanCoordinator>,
    ) -> Self {
        self.local_scan_coordinator = Some(coordinator);
        self
    }

    /// Attach a canonical Option B event key (`X-Ruum-Event-Key`) for Cloud runs.
    #[must_use]
    pub fn with_event_key(mut self, key: impl Into<String>) -> Self {
        let raw = key.into();
        let trimmed = raw.trim();
        self.event_key = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        self
    }

    /// Attach a cooperative [`CancelToken`] aborting in-flight AI work.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Attach an atomic slot tracking live [`AiProgressStage`] transitions.
    #[must_use]
    pub fn with_stage_slot(mut self, slot: Arc<AtomicU8>) -> Self {
        self.stage_slot = Some(slot);
        self
    }

    /// Attach a synchronous stage callback invoked on [`AiProgressStage`] updates.
    #[must_use]
    pub fn with_on_stage(
        mut self,
        on_stage: Arc<dyn Fn(AiProgressStage) + Send + Sync>,
    ) -> Self {
        self.on_stage = Some(on_stage);
        self
    }

    /// Record and broadcast an [`AiProgressStage`] transition to any attached sink.
    pub fn report_stage(&self, stage: AiProgressStage) {
        if let Some(ref slot) = self.stage_slot {
            slot.store(stage.as_raw(), Ordering::Release);
        }
        if let Some(ref cb) = self.on_stage {
            cb(stage);
        }
    }

    /// Skip the AI analysis step while still running Watchdog space/webhook checks.
    #[must_use]
    pub const fn with_skip_analysis(mut self, skip: bool) -> Self {
        self.skip_analysis = skip;
        self
    }

    /// Prevent `resolve_local_tree_for_analysis` from spawning a fresh disk
    /// scan when neither `existing_tree` nor the 60s coordinator cache hits
    /// (used by mock UI button tests without an isolated sandbox home).
    #[must_use]
    pub const fn with_disable_fallback_scan(mut self, disable: bool) -> Self {
        self.disable_fallback_scan = disable;
        self
    }
}

impl fmt::Debug for AiExecutionContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiExecutionContext")
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("has_credential_store", &self.credential_store.is_some())
            .field("allow_insecure_http", &self.allow_insecure_http)
            .field("db_path", &self.db_path)
            .field("cloud_base_url", &self.cloud_base_url)
            .field("locale", &self.locale)
            .field("user_home", &self.user_home)
            .field("volume_space", &self.volume_space)
            .field("has_local_docker", &self.local_docker.is_some())
            .field(
                "has_local_scan_coordinator",
                &self.local_scan_coordinator.is_some(),
            )
            .field("event_key", &self.event_key)
            .field("has_cancel", &self.cancel.is_some())
            .field("has_stage_slot", &self.stage_slot.is_some())
            .field("has_on_stage", &self.on_stage.is_some())
            .field("skip_analysis", &self.skip_analysis)
            .field("disable_fallback_scan", &self.disable_fallback_scan)
            .finish()
    }
}

/// OS/backend-agnostic execution contract for AI probing and analysis.
pub trait AiExecutionAdapter: Send + Sync {
    fn kind(&self) -> AiBackendKind;

    fn test_connection(
        &self,
        config: &AiConfig,
        runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<String, String>;

    fn discover_models(
        &self,
        config: &AiConfig,
        runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<(Vec<DiscoveredModel>, Option<String>), String>;

    fn benchmark_model(
        &self,
        config: &AiConfig,
        model_override: Option<&str>,
        runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> ModelSpeedResult;

    #[allow(
        clippy::too_many_arguments,
        reason = "local analysis adapter requires root, exe path, timestamp, optional scanned tree, runner, and context"
    )]
    fn run_analysis_with_tree(
        &self,
        config: &AiConfig,
        home_dir: &Path,
        current_exe: &Path,
        now_secs: u64,
        existing_tree: Option<&Node>,
        runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<CleanupProposal, String>;

    #[allow(
        clippy::too_many_arguments,
        reason = "in-memory tree analysis adapter requires root, home, tree, docker, target OS, timestamp, runner, and context"
    )]
    fn run_tree_analysis(
        &self,
        config: &AiConfig,
        root_path: &Path,
        home_path: Option<&Path>,
        tree: &Node,
        docker: &DockerProbeStatus,
        target_os: TrashOs,
        now_secs: u64,
        runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<CleanupProposal, String>;
}

/// Factory selecting the [`AiExecutionAdapter`] for a configured provider.
#[derive(Clone, Copy, Debug, Default)]
pub struct AiBackendFactory;

impl AiBackendFactory {
    /// Return the backend kind corresponding to `provider`.
    #[must_use]
    pub const fn kind_for(provider: AiCliProvider) -> AiBackendKind {
        match provider {
            AiCliProvider::Pi
            | AiCliProvider::Agy
            | AiCliProvider::Codex
            | AiCliProvider::Custom => AiBackendKind::Cli,
            AiCliProvider::Api => AiBackendKind::DirectApi,
            AiCliProvider::RuumCloud => AiBackendKind::RuumCloud,
        }
    }

    /// Construct the [`AiExecutionAdapter`] for `provider`.
    #[must_use]
    pub fn create(provider: AiCliProvider) -> Box<dyn AiExecutionAdapter> {
        match Self::kind_for(provider) {
            AiBackendKind::Cli => Box::new(CliAiAdapter),
            AiBackendKind::DirectApi => Box::new(DirectApiAiAdapter),
            AiBackendKind::RuumCloud => Box::new(RuumCloudAiAdapter),
        }
    }
}

/// Run a short non-destructive connection test against an [`AiConfig`].
pub fn test_connection_for_config(
    config: &AiConfig,
    runner: &dyn CommandRunner,
) -> Result<String, String> {
    test_connection_for_config_with_context(
        config,
        runner,
        &AiExecutionContext::default(),
    )
}

/// Run a short non-destructive connection test against an [`AiConfig`] with an
/// explicit [`AiExecutionContext`].
pub fn test_connection_for_config_with_context(
    config: &AiConfig,
    runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> Result<String, String> {
    AiBackendFactory::create(config.provider)
        .test_connection(config, runner, ctx)
}

/// Run a short non-destructive connection test against the configured backend.
pub fn test_connection(
    config: &WatchdogConfig,
    runner: &dyn CommandRunner,
) -> Result<String, String> {
    test_connection_for_config(&ai_config_from_legacy(config), runner)
}

/// Discover models available for an [`AiConfig`].
pub fn discover_models_for_config(
    config: &AiConfig,
    runner: &dyn CommandRunner,
) -> Result<(Vec<DiscoveredModel>, Option<String>), String> {
    discover_models_for_config_with_context(
        config,
        runner,
        &AiExecutionContext::default(),
    )
}

/// Discover models available for an [`AiConfig`] with an explicit
/// [`AiExecutionContext`].
pub fn discover_models_for_config_with_context(
    config: &AiConfig,
    runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> Result<(Vec<DiscoveredModel>, Option<String>), String> {
    AiBackendFactory::create(config.provider)
        .discover_models(config, runner, ctx)
}

/// Discover models available for a legacy [`WatchdogConfig`].
pub fn discover_models(
    config: &WatchdogConfig,
    runner: &dyn CommandRunner,
) -> Result<(Vec<DiscoveredModel>, Option<String>), String> {
    discover_models_for_config(&ai_config_from_legacy(config), runner)
}

/// Probe connectivity and discover selectable models in one step for [`AiConfig`].
pub fn test_connection_and_discover_for_config(
    config: &AiConfig,
    runner: &dyn CommandRunner,
) -> Result<ConnectionTestResult, String> {
    test_connection_and_discover_for_config_with_context(
        config,
        runner,
        &AiExecutionContext::default(),
    )
}

/// Probe connectivity and discover selectable models in one step for [`AiConfig`]
/// with an explicit [`AiExecutionContext`].
pub fn test_connection_and_discover_for_config_with_context(
    config: &AiConfig,
    runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> Result<ConnectionTestResult, String> {
    let adapter = AiBackendFactory::create(config.provider);
    let version_message = adapter.test_connection(config, runner, ctx)?;
    let (models, model_note) =
        match adapter.discover_models(config, runner, ctx) {
            Ok((list, note)) => (list, note),
            Err(err) => (Vec::new(), Some(err)),
        };
    Ok(ConnectionTestResult {
        version_message,
        models,
        model_note,
    })
}

/// Probe connectivity and discover selectable models in one step.
pub fn test_connection_and_discover(
    config: &WatchdogConfig,
    runner: &dyn CommandRunner,
) -> Result<ConnectionTestResult, String> {
    test_connection_and_discover_for_config(
        &ai_config_from_legacy(config),
        runner,
    )
}

/// Run a lightweight round-trip latency test for a specific AI model using
/// [`AiConfig`].
pub fn benchmark_model_for_config(
    config: &AiConfig,
    model_override: Option<&str>,
    runner: &dyn CommandRunner,
) -> ModelSpeedResult {
    benchmark_model_for_config_with_context(
        config,
        model_override,
        runner,
        &AiExecutionContext::default(),
    )
}

/// Run a lightweight round-trip latency test for a specific AI model using
/// [`AiConfig`] and an explicit [`AiExecutionContext`].
pub fn benchmark_model_for_config_with_context(
    config: &AiConfig,
    model_override: Option<&str>,
    runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> ModelSpeedResult {
    AiBackendFactory::create(config.provider).benchmark_model(
        config,
        model_override,
        runner,
        ctx,
    )
}

/// Probe multiple models concurrently across up to `max_concurrency` workers.
pub fn benchmark_models_concurrently(
    config: &AiConfig,
    model_ids: &[String],
    max_concurrency: usize,
    runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
    on_result: impl Fn(ModelSpeedResult) + Send + Sync,
) -> Vec<ModelSpeedResult> {
    if model_ids.is_empty() {
        return Vec::new();
    }
    if config.provider == AiCliProvider::RuumCloud {
        prewarm_cloud_jwt_for_context(ctx);
    }
    let worker_count = max_concurrency.max(1).min(model_ids.len());
    let queue = Mutex::new(VecDeque::from(model_ids.to_vec()));
    let results = Mutex::new(Vec::with_capacity(model_ids.len()));
    let adapter = AiBackendFactory::create(config.provider);

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    if ctx
                        .cancel
                        .as_ref()
                        .is_some_and(CancelToken::is_cancelled)
                    {
                        break;
                    }
                    let next = {
                        let Ok(mut guard) = queue.lock() else {
                            break;
                        };
                        guard.pop_front()
                    };
                    let Some(model_id) = next else {
                        break;
                    };
                    let res = adapter.benchmark_model(
                        config,
                        Some(&model_id),
                        runner,
                        ctx,
                    );
                    on_result(res.clone());
                    if let Ok(mut out) = results.lock() {
                        out.push(res);
                    }
                }
            });
        }
    });

    results.into_inner().unwrap_or_default()
}

/// Run a lightweight round-trip latency test for a specific AI model.
pub fn benchmark_model(
    config: &WatchdogConfig,
    model_override: Option<&str>,
    runner: &dyn CommandRunner,
) -> ModelSpeedResult {
    benchmark_model_for_config(
        &ai_config_from_legacy(config),
        model_override,
        runner,
    )
}

/// Run AI analysis locally against an in-memory scanned [`Node`] tree and
/// [`DockerProbeStatus`] without requiring AI CLI installation on the remote
/// host or touching the host filesystem for validation.
#[allow(
    clippy::too_many_arguments,
    reason = "in-memory tree analysis needs explicit root, home, tree, docker, and target OS"
)]
pub fn run_tree_analysis_for_config(
    config: &AiConfig,
    root_path: &Path,
    home_path: Option<&Path>,
    tree: &Node,
    docker: &DockerProbeStatus,
    target_os: TrashOs,
    now_secs: u64,
    runner: &dyn CommandRunner,
) -> Result<CleanupProposal, String> {
    run_tree_analysis_for_config_with_context(
        config,
        root_path,
        home_path,
        tree,
        docker,
        target_os,
        now_secs,
        runner,
        &AiExecutionContext::default(),
    )
}

/// Run AI analysis locally against an in-memory scanned [`Node`] tree with an
/// explicit [`AiExecutionContext`].
#[allow(
    clippy::too_many_arguments,
    reason = "in-memory tree analysis needs explicit root, home, tree, docker, target OS, and execution context"
)]
pub fn run_tree_analysis_for_config_with_context(
    config: &AiConfig,
    root_path: &Path,
    home_path: Option<&Path>,
    tree: &Node,
    docker: &DockerProbeStatus,
    target_os: TrashOs,
    now_secs: u64,
    runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> Result<CleanupProposal, String> {
    AiBackendFactory::create(config.provider).run_tree_analysis(
        config, root_path, home_path, tree, docker, target_os, now_secs,
        runner, ctx,
    )
}

pub(crate) fn resolve_local_tree_for_analysis(
    target_root: &Path,
    existing_tree: Option<&Node>,
    ctx: &AiExecutionContext,
) -> Result<Option<Arc<Node>>, String> {
    if existing_tree.is_some() {
        return Ok(None);
    }
    let cancel_flag = ctx
        .cancel
        .as_ref()
        .map_or_else(|| Arc::new(AtomicBool::new(false)), CancelToken::flag);
    if cancel_flag.load(Ordering::Acquire) {
        return Err(AI_CANCELLED_SENTINEL.to_owned());
    }

    if let Some(ref coord) = ctx.local_scan_coordinator {
        let key = normalize_local_cache_key(target_root);
        if let Some(fresh) = coord.get_fresh_or_ancestor(&key) {
            return Ok(Some(fresh));
        }
        if ctx.disable_fallback_scan {
            return Ok(None);
        }
        if !target_root.is_dir() {
            return Ok(None);
        }
        ctx.report_stage(AiProgressStage::Scanning);
        for attempt in 0..2 {
            let root_owned = target_root.to_path_buf();
            let res = coord.get_or_scan_with_ancestor(
                &key,
                &cancel_flag,
                SCAN_CACHE_TTL,
                move |worker_cancel| {
                    let handle =
                        ScanHandle::spawn(root_owned, ScanOptions::default());
                    handle
                        .wait_cancellable(&worker_cancel)
                        .map(Arc::new)
                        .map_err(|err| {
                            if worker_cancel.load(Ordering::Acquire)
                                || err.kind() == io::ErrorKind::Interrupted
                            {
                                AI_CANCELLED_SENTINEL.to_owned()
                            } else {
                                err.to_string()
                            }
                        })
                },
            );
            match res {
                Ok(tree) => return Ok(Some(tree)),
                Err(err)
                    if err == EXTERNAL_SCAN_CANCELLED
                        && !cancel_flag.load(Ordering::Acquire)
                        && attempt == 0 => {}
                Err(err) if is_ai_cancelled_error(&err) => {
                    return Err(AI_CANCELLED_SENTINEL.to_owned());
                }
                Err(_) => return Ok(None),
            }
        }
        return Ok(None);
    }

    if ctx.disable_fallback_scan {
        return Ok(None);
    }
    if !target_root.is_dir() {
        return Ok(None);
    }
    ctx.report_stage(AiProgressStage::Scanning);
    let handle =
        ScanHandle::spawn(target_root.to_path_buf(), ScanOptions::default());
    match handle.wait_cancellable(&cancel_flag) {
        Ok(node) => Ok(Some(Arc::new(node))),
        Err(err)
            if cancel_flag.load(Ordering::Acquire)
                || err.kind() == io::ErrorKind::Interrupted =>
        {
            Err(AI_CANCELLED_SENTINEL.to_owned())
        }
        Err(_) => Ok(None),
    }
}

/// Run an AI diagnostic analysis for an [`AiConfig`], optionally reusing a
/// scanned tree.
pub fn run_analysis_with_tree_for_config(
    config: &AiConfig,
    home_dir: &Path,
    current_exe: &Path,
    now_secs: u64,
    existing_tree: Option<&Node>,
    runner: &dyn CommandRunner,
) -> Result<CleanupProposal, String> {
    run_analysis_with_tree_for_config_with_context(
        config,
        home_dir,
        current_exe,
        now_secs,
        existing_tree,
        runner,
        &AiExecutionContext::default(),
    )
}

/// Run an AI diagnostic analysis for an [`AiConfig`] with an explicit
/// [`AiExecutionContext`].
pub fn run_analysis_with_tree_for_config_with_context(
    config: &AiConfig,
    home_dir: &Path,
    current_exe: &Path,
    now_secs: u64,
    existing_tree: Option<&Node>,
    runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> Result<CleanupProposal, String> {
    AiBackendFactory::create(config.provider).run_analysis_with_tree(
        config,
        home_dir,
        current_exe,
        now_secs,
        existing_tree,
        runner,
        ctx,
    )
}

/// Run an AI diagnostic analysis directly from an [`AiConfig`].
pub fn run_analysis_for_config(
    config: &AiConfig,
    home_dir: &Path,
    current_exe: &Path,
    now_secs: u64,
    runner: &dyn CommandRunner,
) -> Result<CleanupProposal, String> {
    run_analysis_with_tree_for_config(
        config,
        home_dir,
        current_exe,
        now_secs,
        None,
        runner,
    )
}

/// Run an AI diagnostic analysis, optionally reusing a scanned tree.
pub fn run_analysis_with_tree(
    config: &WatchdogConfig,
    home_dir: &Path,
    current_exe: &Path,
    now_secs: u64,
    existing_tree: Option<&Node>,
    runner: &dyn CommandRunner,
) -> Result<CleanupProposal, String> {
    run_analysis_with_tree_for_config(
        &ai_config_from_legacy(config),
        home_dir,
        current_exe,
        now_secs,
        existing_tree,
        runner,
    )
}

/// Run an AI diagnostic analysis using the injected command runner.
pub fn run_analysis(
    config: &WatchdogConfig,
    home_dir: &Path,
    current_exe: &Path,
    now_secs: u64,
    runner: &dyn CommandRunner,
) -> Result<CleanupProposal, String> {
    run_analysis_with_context(
        config,
        home_dir,
        current_exe,
        now_secs,
        runner,
        &AiExecutionContext::default(),
    )
}

/// Run an AI diagnostic analysis from a legacy [`WatchdogConfig`] with an
/// explicit [`AiExecutionContext`].
pub fn run_analysis_with_context(
    config: &WatchdogConfig,
    home_dir: &Path,
    current_exe: &Path,
    now_secs: u64,
    runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> Result<CleanupProposal, String> {
    run_analysis_with_tree_for_config_with_context(
        &ai_config_from_legacy(config),
        home_dir,
        current_exe,
        now_secs,
        None,
        runner,
        ctx,
    )
}

struct BlockingSlot<T> {
    result: Option<T>,
    waker: Option<Waker>,
}

struct BlockingThreadFuture<T> {
    slot: Arc<Mutex<BlockingSlot<T>>>,
    on_poison: fn() -> T,
}

impl<T> Future for BlockingThreadFuture<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Ok(mut guard) = self.slot.lock() else {
            return Poll::Ready((self.on_poison)());
        };
        if let Some(res) = guard.result.take() {
            return Poll::Ready(res);
        }
        guard.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

pub(super) fn spawn_blocking_thread<T: Send + 'static>(
    thread_name: &str,
    on_poison: fn() -> T,
    on_spawn_err: fn(io::Error) -> T,
    work: impl FnOnce() -> T + Send + 'static,
) -> Pin<Box<dyn Future<Output = T> + Send>> {
    let slot = Arc::new(Mutex::new(BlockingSlot {
        result: None,
        waker: None,
    }));
    let worker_slot = Arc::clone(&slot);
    let spawn_res = std::thread::Builder::new()
        .name(thread_name.to_owned())
        .spawn(move || {
            let outcome = work();
            if let Ok(mut guard) = worker_slot.lock() {
                guard.result = Some(outcome);
                let waker = guard.waker.take();
                drop(guard);
                if let Some(w) = waker {
                    w.wake();
                }
            }
        });
    if let Err(err) = spawn_res
        && let Ok(mut guard) = slot.lock()
    {
        guard.result = Some(on_spawn_err(err));
    }
    Box::pin(BlockingThreadFuture { slot, on_poison })
}

struct LocalMcpToolExecutor {
    tool_name: String,
    server: Arc<Mutex<McpServer>>,
}

impl ruum_adk::AdkToolExecutor for LocalMcpToolExecutor {
    fn execute<'life0, 'async_trait>(
        &'life0 self,
        args: serde_json::Value,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<serde_json::Value, String>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        let tool_name = self.tool_name.clone();
        let server = Arc::clone(&self.server);
        spawn_blocking_thread(
            "ruum-mcp-tool",
            || Err("local MCP tool result mutex poisoned".to_owned()),
            |err| Err(format!("failed to spawn local MCP worker: {err}")),
            move || {
                // Execute synchronous disk/git tools off the Tokio runtime so
                // concurrent or timed-out tool calls never stall async workers.
                match server.lock() {
                    Ok(mut guard) => {
                        guard.dispatch_local_read_only_tool(&tool_name, &args)
                    }
                    Err(_) => Err("local MCP server mutex poisoned".to_owned()),
                }
            },
        )
    }
}

pub(super) fn build_local_mcp_adk_tools(
    server: &Arc<Mutex<McpServer>>,
) -> Vec<(ruum_adk::AdkToolDef, Arc<dyn ruum_adk::AdkToolExecutor>)> {
    local_read_only_tool_definitions()
        .into_iter()
        .filter_map(|schema| {
            let name = schema.get("name")?.as_str()?.to_owned();
            let description = schema
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let parameters_schema = schema
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({ "type": "object" }));
            let def = ruum_adk::AdkToolDef {
                name: name.clone(),
                description,
                parameters_schema,
            };
            let exec: Arc<dyn ruum_adk::AdkToolExecutor> =
                Arc::new(LocalMcpToolExecutor {
                    tool_name: name,
                    server: Arc::clone(server),
                });
            Some((def, exec))
        })
        .collect()
}
