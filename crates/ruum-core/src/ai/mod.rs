//! Unified AI execution router, prompt builder, and proposal validator.
//!
//! Covers ADK (`Ruum Cloud` and Direct `OpenAI` / `Anthropic` / `Gemini`
//! APIs), headless CLI assistants, and ACP agents via [`ai_dock`].

mod cloud_preset;
pub mod prompt;
pub mod proposal;
#[cfg(test)]
mod tests;

use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use ai_dock::{
    AiError, AiEvent, AiRegistry, AiRegistryBuilder, AiStage,
    ApiProtocol as DockApiProtocol, BlockingAiDock, CapabilityPolicy,
    InProcessTool, IsolationPolicy, McpServerSpec, PermissionPolicy,
    ProviderProfile, SessionMode, TaskDispatch, TaskInput, ToolDef,
    ToolExecutor,
};
use zeroize::Zeroizing;

pub use ai_dock::{
    AcpSpec, CancelToken, CliSpec, DetectOptions, DetectionReport,
    InstallStatus, LocalToolKind, ProvisionBundle, ProvisionReceipt,
    ProvisionStatus, ProvisionTarget,
};

pub use crate::AiProgressStage;
use crate::ai_cli::CommandRunner;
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
use crate::trash_adapter::{TrashAdapterFactory, TrashOs};
use crate::tree::Node;
use crate::watchdog_config::{
    AcpSessionModeSetting, AiCliProvider, AiRuntimeKind, ApiProtocol,
    CleanupProposal, WatchdogConfig,
};

use self::cloud_preset::{
    CloudTaskKind, build_cloud_client_from_context, format_cloud_ai_error,
    format_cloud_api_err, prepare_cloud_inference_model_in,
    register_ruum_cloud_preset,
};
use self::prompt::{
    MAX_SNAPSHOT_BLOCK_BYTES, PromptContext, PromptSystemScope, PromptToolMode,
    PromptTreeContext, build_cli_analysis_prompt_with_context,
    build_direct_api_analysis_prompt_parts_scoped,
    build_direct_api_analysis_prompt_parts_with_mode,
    build_tree_analysis_prompt_parts, build_tree_analysis_prompt_parts_scoped,
    build_v2_prompt_parts_scoped, collect_candidates_from_tree,
    collect_tree_candidates_for_os, format_candidates_block_with_tree,
    format_docker_snapshot_block,
};
use self::proposal::{
    parse_and_validate_proposal_with_tree_detailed,
    validate_proposal_against_tree_with_locale_detailed,
};

pub use self::prompt::{
    ReclaimCandidateSummary, TreeCandidate, TreeCandidates,
    build_analysis_prompt, build_analysis_prompt_with_candidates,
    build_tree_analysis_prompt, collect_reclaimable_candidates,
    collect_reclaimable_candidates_with_home, collect_tree_candidates,
    collect_tree_candidates_for_os as collect_tree_candidates_for_os_legacy,
};
pub use self::proposal::{
    extract_json, parse_and_validate_proposal,
    parse_and_validate_proposal_full, parse_and_validate_proposal_with_tree,
    validate_proposal_against_tree, validate_proposal_against_tree_with_locale,
};

/// Environment variable checked as a headless fallback for direct API keys.
pub const ENV_AI_API_KEY: &str = "RUUM_AI_API_KEY";

/// Sentinel model identifier sent to Ruum Cloud when Auto routing is active.
pub const CLOUD_AUTO_MODEL_ID: &str = "auto";

/// Sentinel error string returned when an AI operation is cooperatively cancelled.
pub const AI_CANCELLED_SENTINEL: &str = SCAN_CANCELLED_SENTINEL;

/// Default maximum agentic tool iterations for local analysis.
const MAX_LOCAL_ANALYSIS_ITERATIONS: u32 = 12;

/// Persistent ACP session idle eviction timeout (10 minutes).
const ACP_PERSISTENT_IDLE_TIMEOUT: Duration = Duration::from_mins(10);

/// Build the baseline `ai-dock` registry containing all built-in ADK presets,
/// common third-party presets, CLI specs, and ACP specs.
#[must_use]
pub fn default_ai_registry() -> AiRegistry {
    AiRegistry::with_builtins()
        .with_common_api_presets()
        .build()
}

/// Probe all registered CLI assistants on the local machine.
pub fn detect_local_cli_tools(
    opts: DetectOptions,
) -> Result<Vec<DetectionReport>, String> {
    let dock = BlockingAiDock::new(default_ai_registry())
        .map_err(|e| e.to_string())?;
    Ok(dock.detect_cli_tools(opts))
}

/// Probe all registered ACP agents on the local machine.
pub fn detect_local_acp_agents(
    opts: DetectOptions,
) -> Result<Vec<DetectionReport>, String> {
    let dock = BlockingAiDock::new(default_ai_registry())
        .map_err(|e| e.to_string())?;
    Ok(dock.detect_acp_agents(opts))
}

/// Build Ruum's read-only local MCP server [`ProvisionBundle`] targeting
/// `current_exe`.
#[must_use]
pub fn ruum_provision_bundle(current_exe: &Path) -> ProvisionBundle {
    ProvisionBundle::new("ruum").with_mcp_server(McpServerSpec::stdio(
        "ruum-readonly",
        current_exe.to_string_lossy().into_owned(),
        ["mcp", "--read-only"],
    ))
}

/// Check whether Ruum's read-only MCP bundle is provisioned in `target`.
pub fn check_ai_provision(
    target: &ProvisionTarget,
    current_exe: &Path,
) -> Result<ProvisionStatus, String> {
    let dock = BlockingAiDock::new(default_ai_registry())
        .map_err(|e| e.to_string())?;
    dock.check_provision(target, &ruum_provision_bundle(current_exe))
        .map_err(|e| e.to_string())
}

/// Idempotently install/synchronize Ruum's read-only MCP bundle into `target`.
pub fn provision_ai_target(
    target: &ProvisionTarget,
    current_exe: &Path,
) -> Result<ProvisionReceipt, String> {
    let dock = BlockingAiDock::new(default_ai_registry())
        .map_err(|e| e.to_string())?;
    dock.provision(target, &ruum_provision_bundle(current_exe))
        .map_err(|e| e.to_string())
}

/// Cleanly remove Ruum's provisioned MCP artifacts from `target`.
pub fn unprovision_ai_target(
    target: &ProvisionTarget,
) -> Result<ProvisionReceipt, String> {
    let dock = BlockingAiDock::new(default_ai_registry())
        .map_err(|e| e.to_string())?;
    dock.unprovision(target, "ruum").map_err(|e| e.to_string())
}

/// Pre-warm the cached Ruum Cloud JWT once under the shared single-flight lock.
pub fn prewarm_cloud_jwt_for_context(ctx: &AiExecutionContext) {
    if let Ok(client) = build_cloud_client_from_context(ctx) {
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

impl From<ai_dock::DiscoveredModel> for DiscoveredModel {
    fn from(m: ai_dock::DiscoveredModel) -> Self {
        Self {
            id: m.id,
            label: m.label,
            provider: m.provider,
        }
    }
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

impl From<ai_dock::ModelSpeedResult> for ModelSpeedResult {
    fn from(res: ai_dock::ModelSpeedResult) -> Self {
        Self {
            model: res.model,
            elapsed_ms: res.elapsed_ms,
            ok: res.ok,
            detail: res.detail,
        }
    }
}

/// Discriminant of the AI execution backend backing a provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiBackendKind {
    Cli,
    DirectApi,
    RuumCloud,
    Acp,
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

/// Factory selecting the [`AiExecutionAdapter`] for a configured provider or
/// runtime family.
#[derive(Clone, Copy, Debug, Default)]
pub struct AiBackendFactory;

impl AiBackendFactory {
    /// Return the backend kind corresponding to legacy `provider`.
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

    /// Return the backend kind corresponding to a full [`AiConfig`].
    #[must_use]
    pub const fn kind_for_config(config: &AiConfig) -> AiBackendKind {
        match config.effective_runtime_kind() {
            AiRuntimeKind::Adk => {
                if matches!(config.provider, AiCliProvider::RuumCloud) {
                    AiBackendKind::RuumCloud
                } else {
                    AiBackendKind::DirectApi
                }
            }
            AiRuntimeKind::Cli => AiBackendKind::Cli,
            AiRuntimeKind::Acp => AiBackendKind::Acp,
        }
    }

    /// Construct the [`AiExecutionAdapter`] for `provider`.
    #[must_use]
    pub fn create(provider: AiCliProvider) -> Box<dyn AiExecutionAdapter> {
        Box::new(AiDockExecutionAdapter {
            kind: Self::kind_for(provider),
        })
    }

    /// Construct the [`AiExecutionAdapter`] for `config`.
    #[must_use]
    pub fn create_for_config(config: &AiConfig) -> Box<dyn AiExecutionAdapter> {
        Box::new(AiDockExecutionAdapter {
            kind: Self::kind_for_config(config),
        })
    }
}

struct AiDockExecutionAdapter {
    kind: AiBackendKind,
}

impl AiExecutionAdapter for AiDockExecutionAdapter {
    fn kind(&self) -> AiBackendKind {
        self.kind
    }

    fn test_connection(
        &self,
        config: &AiConfig,
        runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<String, String> {
        test_connection_for_config_with_context(config, runner, ctx)
    }

    fn discover_models(
        &self,
        config: &AiConfig,
        runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<(Vec<DiscoveredModel>, Option<String>), String> {
        discover_models_for_config_with_context(config, runner, ctx)
    }

    fn benchmark_model(
        &self,
        config: &AiConfig,
        model_override: Option<&str>,
        runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> ModelSpeedResult {
        benchmark_model_for_config_with_context(
            config,
            model_override,
            runner,
            ctx,
        )
    }

    fn run_analysis_with_tree(
        &self,
        config: &AiConfig,
        home_dir: &Path,
        current_exe: &Path,
        now_secs: u64,
        existing_tree: Option<&Node>,
        runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<CleanupProposal, String> {
        run_analysis_with_tree_for_config_with_context(
            config,
            home_dir,
            current_exe,
            now_secs,
            existing_tree,
            runner,
            ctx,
        )
    }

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
    ) -> Result<CleanupProposal, String> {
        run_tree_analysis_for_config_with_context(
            config, root_path, home_path, tree, docker, target_os, now_secs,
            runner, ctx,
        )
    }
}

const fn map_dock_protocol(protocol: ApiProtocol) -> DockApiProtocol {
    match protocol {
        ApiProtocol::OpenAi => DockApiProtocol::OpenAi,
        ApiProtocol::Anthropic => DockApiProtocol::Anthropic,
        ApiProtocol::Gemini => DockApiProtocol::Gemini,
    }
}

fn is_ruum_cloud(config: &AiConfig) -> bool {
    config.effective_runtime_kind() == AiRuntimeKind::Adk
        && (config.provider == AiCliProvider::RuumCloud
            || config.effective_spec_id() == "ruum-cloud")
}

fn resolve_direct_api_key(ctx: &AiExecutionContext) -> Result<String, String> {
    if let Some(ref k) = ctx.api_key {
        let trimmed = k.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    if let Some(ref store) = ctx.credential_store {
        if let Some(k) = store.get_ai_api_key()? {
            let trimmed = k.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
        }
    } else if let Some(ref db_path) = ctx.db_path
        && let Some(dir) = db_path.parent()
        && !dir.as_os_str().is_empty()
    {
        let store = LazyCredentialStore::platform(dir);
        if let Some(k) = store.get_ai_api_key()? {
            let trimmed = k.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
        }
    } else if let Ok(store) = LazyCredentialStore::open_default()
        && let Some(k) = store.get_ai_api_key()?
    {
        let trimmed = k.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    if let Ok(env_val) = std::env::var(ENV_AI_API_KEY) {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    Ok(String::new())
}

fn split_extra_args(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in raw.trim().chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(ch);
    }
    if escaped {
        current.push('\\');
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Convert a persisted [`AiConfig`] and [`AiExecutionContext`] into an
/// `ai-dock` [`ProviderProfile`].
pub fn profile_from_ai_config(
    config: &AiConfig,
    ctx: &AiExecutionContext,
) -> Result<ProviderProfile, String> {
    let model = config
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let custom_cmd = {
        let trimmed = config.custom_command.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    let spec_id = config.effective_spec_id().to_owned();

    match config.effective_runtime_kind() {
        AiRuntimeKind::Adk => {
            if is_ruum_cloud(config) {
                return Ok(ProviderProfile::AdkApi {
                    preset_id: "ruum-cloud".to_owned(),
                    protocol_override: Some(DockApiProtocol::OpenAi),
                    base_url_override: None,
                    api_key: None,
                    model,
                    extra_headers: Vec::new(),
                });
            }
            let raw_key = resolve_direct_api_key(ctx)?;
            let preset_id = if spec_id == "custom" || spec_id.is_empty() {
                config.api_protocol.id().to_owned()
            } else {
                spec_id
            };
            let base_url_override = {
                let trimmed = config.api_base_url.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            };
            Ok(ProviderProfile::AdkApi {
                preset_id,
                protocol_override: Some(map_dock_protocol(config.api_protocol)),
                base_url_override,
                api_key: (!raw_key.is_empty()).then_some(raw_key),
                model,
                extra_headers: Vec::new(),
            })
        }
        AiRuntimeKind::Cli => Ok(ProviderProfile::Cli {
            spec_id: if custom_cmd.is_some() && spec_id.is_empty() {
                "custom".to_owned()
            } else {
                spec_id
            },
            command_override: custom_cmd,
            args_override: None,
            model,
            working_dir: None,
            extra_args: split_extra_args(&config.extra_args),
            env: Vec::new(),
        }),
        AiRuntimeKind::Acp => {
            let session_mode = match config.acp_session_mode {
                AcpSessionModeSetting::OneShot => SessionMode::OneShot,
                AcpSessionModeSetting::Persistent => SessionMode::Persistent {
                    session_key: format!("ruum-acp-{spec_id}"),
                    idle_timeout: Some(ACP_PERSISTENT_IDLE_TIMEOUT),
                },
            };
            let extra = split_extra_args(&config.extra_args);
            Ok(ProviderProfile::Acp {
                spec_id: if custom_cmd.is_some() && spec_id.is_empty() {
                    "custom".to_owned()
                } else {
                    spec_id
                },
                command_override: custom_cmd,
                args_override: (!extra.is_empty()).then_some(extra),
                model,
                session_mode_override: Some(session_mode),
                permission_policy_override: Some(
                    PermissionPolicy::AllowReadOnly,
                ),
            })
        }
    }
}

fn build_registry_with_ctx(
    config: &AiConfig,
    ctx: &AiExecutionContext,
    cloud_opts: Option<(
        &Arc<crate::cloud_client::CloudClient>,
        CloudTaskKind,
        bool,
    )>,
) -> Result<AiRegistry, String> {
    let locale = ctx.locale.unwrap_or_else(Locale::current);
    let mut builder: AiRegistryBuilder =
        AiRegistry::with_builtins().with_common_api_presets();

    if ctx.allow_insecure_http {
        for preset in AiRegistry::with_builtins()
            .with_common_api_presets()
            .build()
            .api_presets()
            .iter()
            .cloned()
        {
            builder = builder
                .register_api_preset(preset.with_allow_insecure_http(true));
        }
    }

    if is_ruum_cloud(config) {
        let (client, task, pre_is_paid) = if let Some((c, t, paid)) = cloud_opts
        {
            (Arc::clone(c), t, paid)
        } else {
            let client = Arc::new(build_cloud_client_from_context(ctx)?);
            (client, CloudTaskKind::LocalAnalysis, false)
        };
        builder = register_ruum_cloud_preset(
            builder,
            client,
            task,
            ctx.event_key.clone(),
            pre_is_paid,
            locale,
        )?;
    }

    Ok(builder.build())
}

fn format_ai_error(
    config: &AiConfig,
    err: &AiError,
    ctx: &AiExecutionContext,
) -> String {
    if matches!(err, AiError::Cancelled) {
        return AI_CANCELLED_SENTINEL.to_owned();
    }
    let locale = ctx.locale.unwrap_or_else(Locale::current);
    if is_ruum_cloud(config) {
        return format_cloud_ai_error(err, locale);
    }
    err.to_string()
}

fn attach_stage_callback(
    dispatch: TaskDispatch,
    ctx: &AiExecutionContext,
) -> TaskDispatch {
    let slot = ctx.stage_slot.clone();
    let cb = ctx.on_stage.clone();
    if slot.is_none() && cb.is_none() {
        return dispatch;
    }
    dispatch.with_on_event(move |ev: AiEvent| {
        if let AiEvent::Stage(stage) = ev {
            let mapped = match stage {
                AiStage::Queued => AiProgressStage::Queued,
                AiStage::Connecting => AiProgressStage::Connecting,
                AiStage::Thinking | AiStage::ToolRunning => {
                    AiProgressStage::Thinking
                }
                AiStage::Generating | AiStage::Completed => {
                    AiProgressStage::Generating
                }
            };
            if let Some(ref s) = slot {
                s.store(mapped.as_raw(), Ordering::Release);
            }
            if let Some(ref handler) = cb {
                handler(mapped);
            }
        }
    })
}

fn backend_telemetry_label(config: &AiConfig) -> &str {
    if is_ruum_cloud(config) {
        "ruum_cloud"
    } else if config.effective_runtime_kind() == AiRuntimeKind::Adk {
        "direct_api"
    } else {
        config.effective_spec_id()
    }
}

fn api_protocol_telemetry_label(config: &AiConfig) -> Option<&str> {
    (config.effective_runtime_kind() == AiRuntimeKind::Adk
        && !is_ruum_cloud(config))
    .then(|| config.api_protocol.id())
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

/// Run a short non-destructive connection test with optional credential/HTTP overrides.
pub fn test_connection_for_config_with_context(
    config: &AiConfig,
    _runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> Result<String, String> {
    if is_ruum_cloud(config) {
        let locale = ctx.locale.unwrap_or_else(Locale::current);
        let client = build_cloud_client_from_context(ctx)?;
        let ent = client
            .fetch_entitlement(false)
            .map_err(|e| format_cloud_api_err(&e, locale))?;
        let models = client
            .fetch_virtual_models()
            .map_err(|e| format_cloud_api_err(&e, locale))?;
        let avail = models.iter().filter(|m| m.available).count();
        let status_label = if ent.is_paid {
            "paid plan active".to_owned()
        } else {
            format!("trial remaining: {}", ent.trial_remaining)
        };
        return Ok(format!(
            "Ruum Cloud ready ({status_label}, {avail}/{} model(s) available)",
            models.len()
        ));
    }

    let registry = build_registry_with_ctx(config, ctx, None)?;
    let dock = BlockingAiDock::new(registry).map_err(|e| e.to_string())?;
    let profile = profile_from_ai_config(config, ctx)?;
    let res = dock
        .test_connection(&profile)
        .map_err(|e| format_ai_error(config, &e, ctx))?;
    if !res.ok {
        return Err(res.summary);
    }
    if let Some(ver) = res.version.filter(|v| !res.summary.contains(v)) {
        Ok(format!("{} ({ver})", res.summary))
    } else {
        Ok(res.summary)
    }
}

/// Legacy compatibility wrapper delegating [`WatchdogConfig`] connection tests.
pub fn test_connection(
    config: &WatchdogConfig,
    runner: &dyn CommandRunner,
) -> Result<String, String> {
    test_connection_for_config(&ai_config_from_legacy(config), runner)
}

/// Query available model identifiers for the configured [`AiConfig`].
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

/// Query available model identifiers with optional credential/HTTP overrides.
pub fn discover_models_for_config_with_context(
    config: &AiConfig,
    _runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> Result<(Vec<DiscoveredModel>, Option<String>), String> {
    let registry = build_registry_with_ctx(config, ctx, None)?;
    let dock = BlockingAiDock::new(registry).map_err(|e| e.to_string())?;
    let profile = profile_from_ai_config(config, ctx)?;
    let res = dock
        .discover_models(&profile)
        .map_err(|e| format_ai_error(config, &e, ctx))?;
    let mapped: Vec<DiscoveredModel> =
        res.models.into_iter().map(Into::into).collect();
    let note = if is_ruum_cloud(config)
        && !mapped.iter().any(|m| !m.label.ends_with(", locked)"))
    {
        Some(
            "No Ruum Cloud models are currently available; purchase a plan or \
             redeem a code to unlock."
                .to_owned(),
        )
    } else {
        res.note
    };
    Ok((mapped, note))
}

/// Legacy compatibility wrapper querying models from a [`WatchdogConfig`].
pub fn discover_models(
    config: &WatchdogConfig,
    runner: &dyn CommandRunner,
) -> Result<(Vec<DiscoveredModel>, Option<String>), String> {
    discover_models_for_config(&ai_config_from_legacy(config), runner)
}

/// Test backend connectivity and immediately collect its model list.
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

/// Test backend connectivity and collect its model list with overrides.
pub fn test_connection_and_discover_for_config_with_context(
    config: &AiConfig,
    runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> Result<ConnectionTestResult, String> {
    let version_message =
        test_connection_for_config_with_context(config, runner, ctx)?;
    let (models, model_note) =
        match discover_models_for_config_with_context(config, runner, ctx) {
            Ok((m, note)) => (m, note),
            Err(err) => (Vec::new(), Some(err)),
        };
    Ok(ConnectionTestResult {
        version_message,
        models,
        model_note,
    })
}

/// Legacy compatibility wrapper testing connectivity + discovering models.
pub fn test_connection_and_discover(
    config: &WatchdogConfig,
    runner: &dyn CommandRunner,
) -> Result<ConnectionTestResult, String> {
    test_connection_and_discover_for_config(
        &ai_config_from_legacy(config),
        runner,
    )
}

/// Run a lightweight round-trip latency test for a specific AI model.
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

/// Run a lightweight round-trip latency test with optional overrides.
pub fn benchmark_model_for_config_with_context(
    config: &AiConfig,
    model_override: Option<&str>,
    runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> ModelSpeedResult {
    let requested = model_override
        .or(config.model.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if is_ruum_cloud(config) {
                "(auto)"
            } else {
                "(default)"
            }
        })
        .to_owned();
    if ctx.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
        return ModelSpeedResult {
            model: requested,
            elapsed_ms: 0,
            ok: false,
            detail: AI_CANCELLED_SENTINEL.to_owned(),
        };
    }

    let list = if let Some(m) =
        model_override.map(str::trim).filter(|s| !s.is_empty())
    {
        vec![m.to_owned()]
    } else if let Some(m) = config
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        vec![m.to_owned()]
    } else {
        vec![String::new()]
    };
    let mut results =
        benchmark_models_concurrently(config, &list, 1, runner, ctx, |_| {});
    results.pop().unwrap_or_else(|| ModelSpeedResult {
        model: requested,
        elapsed_ms: 0,
        ok: false,
        detail: "Benchmark produced no result".to_owned(),
    })
}

/// Probe multiple models concurrently across up to `max_concurrency` workers.
pub fn benchmark_models_concurrently(
    config: &AiConfig,
    model_ids: &[String],
    max_concurrency: usize,
    _runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
    on_result: impl Fn(ModelSpeedResult) + Send + Sync,
) -> Vec<ModelSpeedResult> {
    if model_ids.is_empty() {
        return Vec::new();
    }
    if ctx.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Vec::new();
    }
    if is_ruum_cloud(config) {
        prewarm_cloud_jwt_for_context(ctx);
    }

    let registry = match build_registry_with_ctx(config, ctx, None) {
        Ok(reg) => reg,
        Err(err) => {
            let out: Vec<ModelSpeedResult> = model_ids
                .iter()
                .map(|m| ModelSpeedResult {
                    model: m.clone(),
                    elapsed_ms: 0,
                    ok: false,
                    detail: err.clone(),
                })
                .collect();
            for r in &out {
                on_result(r.clone());
            }
            return out;
        }
    };
    let dock = match BlockingAiDock::new(registry) {
        Ok(d) => d,
        Err(err) => {
            let out: Vec<ModelSpeedResult> = model_ids
                .iter()
                .map(|m| ModelSpeedResult {
                    model: m.clone(),
                    elapsed_ms: 0,
                    ok: false,
                    detail: err.to_string(),
                })
                .collect();
            for r in &out {
                on_result(r.clone());
            }
            return out;
        }
    };
    let profile = match profile_from_ai_config(config, ctx) {
        Ok(p) => p,
        Err(err) => {
            let out: Vec<ModelSpeedResult> = model_ids
                .iter()
                .map(|m| ModelSpeedResult {
                    model: m.clone(),
                    elapsed_ms: 0,
                    ok: false,
                    detail: err.clone(),
                })
                .collect();
            for r in &out {
                on_result(r.clone());
            }
            return out;
        }
    };

    let raw_results = dock.benchmark_models(
        &profile,
        model_ids,
        max_concurrency.max(1),
        ctx.cancel.as_ref(),
        |res| on_result(ModelSpeedResult::from(res.clone())),
    );
    raw_results
        .into_iter()
        .map(|mut res| {
            if !res.ok && res.detail.eq_ignore_ascii_case("operation cancelled")
            {
                AI_CANCELLED_SENTINEL.clone_into(&mut res.detail);
            }
            ModelSpeedResult::from(res)
        })
        .collect()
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

/// Resolve a complete local directory tree for AI analysis under Invariant #12.
pub(crate) fn resolve_local_tree_for_analysis(
    target_root: &Path,
    existing_tree: Option<&Node>,
    ctx: &AiExecutionContext,
) -> Result<Option<Arc<Node>>, String> {
    if existing_tree.is_some() {
        return Ok(None);
    }
    let cancel_flag = ctx.cancel.as_ref().map_or_else(
        || Arc::new(AtomicBool::new(false)),
        CancelToken::as_atomic_flag,
    );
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

/// Run AI analysis locally against an in-memory scanned [`Node`] tree and
/// [`DockerProbeStatus`] without touching the host filesystem for validation.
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

/// Run AI analysis locally against an in-memory scanned [`Node`] tree with
/// optional credential/HTTP/locale overrides.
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
    _runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> Result<CleanupProposal, String> {
    if ctx.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Err(AI_CANCELLED_SENTINEL.to_owned());
    }

    let locale = ctx.locale.unwrap_or_else(Locale::current);
    let runtime_kind = config.effective_runtime_kind();
    let is_cloud = is_ruum_cloud(config);
    let mut profile = profile_from_ai_config(config, ctx)?;

    let registry = if is_cloud {
        let client = Arc::new(build_cloud_client_from_context(ctx)?);
        let prep =
            prepare_cloud_inference_model_in(&client, config, None, locale)?;
        if let ProviderProfile::AdkApi { ref mut model, .. } = profile {
            *model = Some(prep.model_id);
        }
        build_registry_with_ctx(
            config,
            ctx,
            Some((&client, CloudTaskKind::TreeAnalysis, prep.is_paid)),
        )?
    } else {
        build_registry_with_ctx(config, ctx, None)?
    };

    let candidates = collect_tree_candidates_for_os(
        root_path, home_path, tree, docker, target_os,
    );
    let prompt_ctx = PromptContext {
        target_os,
        target_root: root_path,
        user_home: home_path.or(ctx.user_home.as_deref()),
        volume_space: ctx.volume_space,
        locale,
        now_secs,
    };

    let (instruction, prompt) = if is_cloud {
        let (inst, pr) = build_tree_analysis_prompt_parts_scoped(
            &prompt_ctx,
            PromptToolMode::SnapshotOnly,
            PromptSystemScope::CloudDelta,
            &candidates,
            Some(tree),
        );
        let merged = if inst.trim().is_empty() {
            pr
        } else {
            format!("{inst}\n\n{pr}")
        };
        (String::new(), merged)
    } else if runtime_kind == AiRuntimeKind::Adk {
        build_tree_analysis_prompt_parts(
            &prompt_ctx,
            PromptToolMode::SnapshotOnly,
            &candidates,
            Some(tree),
        )
    } else {
        let (inst, pr) = build_tree_analysis_prompt_parts(
            &prompt_ctx,
            PromptToolMode::SnapshotOnly,
            &candidates,
            Some(tree),
        );
        (String::new(), format!("{inst}\n\n{pr}"))
    };

    let mut task = TaskDispatch::new("ruum-tree-analysis", instruction)
        .with_input(TaskInput::text(prompt))
        .with_isolation(IsolationPolicy::Isolated)
        .with_permissions(PermissionPolicy::DenyAll)
        .with_capability_policy(CapabilityPolicy::BestEffort)
        .with_max_iterations(1);
    if let Some(ref cancel) = ctx.cancel {
        task = task.with_cancel(cancel.clone());
    }
    task = attach_stage_callback(task, ctx);

    ctx.report_stage(AiProgressStage::Connecting);
    let dock = BlockingAiDock::new(registry).map_err(|e| e.to_string())?;
    let res = dock
        .dispatch(&profile, task)
        .map_err(|e| format_ai_error(config, &e, ctx))?;

    validate_proposal_against_tree_with_locale_detailed(
        &res.text, root_path, home_path, tree, docker, target_os, locale,
        now_secs,
    )
    .map_err(|err| {
        err.report_and_into_message(
            backend_telemetry_label(config),
            api_protocol_telemetry_label(config),
            &res.model,
            res.finish_reason.as_deref(),
            res.tool_calls_made,
        )
    })
}

/// Run an AI diagnostic analysis for an [`AiConfig`], optionally reusing a
/// scanned tree.
#[allow(
    clippy::too_many_arguments,
    reason = "analysis runner requires config, root, exe, timestamp, optional tree, runner, and context"
)]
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

/// Run an AI diagnostic analysis with explicit credential/HTTP/locale overrides.
#[allow(
    clippy::too_many_arguments,
    reason = "analysis runner requires config, root, exe, timestamp, optional tree, runner, and context"
)]
pub fn run_analysis_with_tree_for_config_with_context(
    config: &AiConfig,
    home_dir: &Path,
    current_exe: &Path,
    now_secs: u64,
    existing_tree: Option<&Node>,
    _runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> Result<CleanupProposal, String> {
    if ctx.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Err(AI_CANCELLED_SENTINEL.to_owned());
    }

    let locale = ctx.locale.unwrap_or_else(Locale::current);
    let user_home = ctx.user_home.as_deref();
    let docker = ctx
        .local_docker
        .as_ref()
        .unwrap_or(&DockerProbeStatus::NotInstalled);
    let docker_summary = match docker {
        DockerProbeStatus::Available(s) => Some(s),
        DockerProbeStatus::NotInstalled
        | DockerProbeStatus::DaemonStopped
        | DockerProbeStatus::PermissionDenied { .. } => None,
    };
    let volume_space = ctx
        .volume_space
        .or_else(|| crate::space::space_info(home_dir).ok());

    let runtime_kind = config.effective_runtime_kind();
    let is_cloud = is_ruum_cloud(config);
    let mut profile = profile_from_ai_config(config, ctx)?;

    // Resolve local tree BEFORE deciding tool mode so already-scanned runs stay
    // single-turn (0 tools). Cloud quota/model checks happen upfront to block
    // unavailable accounts client-side before streaming begins.
    let cloud_client_opt = if is_cloud {
        let client = Arc::new(build_cloud_client_from_context(ctx)?);
        let prep =
            prepare_cloud_inference_model_in(&client, config, None, locale)?;
        if let ProviderProfile::AdkApi { ref mut model, .. } = profile {
            *model = Some(prep.model_id);
        }
        Some((client, prep.is_paid))
    } else {
        None
    };

    let resolved_tree =
        resolve_local_tree_for_analysis(home_dir, existing_tree, ctx)?;
    let effective_tree = existing_tree.or(resolved_tree.as_deref());
    let has_tree_snapshot = effective_tree.is_some();

    let task_kind = if has_tree_snapshot {
        CloudTaskKind::TreeAnalysis
    } else {
        CloudTaskKind::LocalAnalysis
    };
    let registry = if let Some((ref client, pre_is_paid)) = cloud_client_opt {
        build_registry_with_ctx(
            config,
            ctx,
            Some((client, task_kind, pre_is_paid)),
        )?
    } else {
        build_registry_with_ctx(config, ctx, None)?
    };

    let candidates = effective_tree.map_or_else(Vec::new, |tree| {
        collect_candidates_from_tree(home_dir, user_home, tree, now_secs)
    });
    let prompt_ctx = PromptContext {
        target_os: TrashAdapterFactory::current_os(),
        target_root: home_dir,
        user_home,
        volume_space,
        locale,
        now_secs,
    };

    let (instruction, prompt) = if is_cloud {
        let (inst, pr) = if has_tree_snapshot {
            let tree_ctx = effective_tree.map(|t| PromptTreeContext {
                target_root: prompt_ctx.target_root,
                user_home: prompt_ctx.user_home,
                tree: t,
                target_os: prompt_ctx.target_os,
                is_local: true,
                now_secs: prompt_ctx.now_secs,
            });
            let cand_block = format_candidates_block_with_tree(
                &candidates,
                now_secs,
                tree_ctx.as_ref(),
            );
            let docker_budget = MAX_SNAPSHOT_BLOCK_BYTES
                .saturating_sub(cand_block.len())
                .max(2048);
            let docker_block =
                format_docker_snapshot_block(docker_summary, docker_budget);
            build_v2_prompt_parts_scoped(
                &prompt_ctx,
                PromptToolMode::SnapshotOnly,
                PromptSystemScope::CloudDelta,
                &cand_block,
                &docker_block,
            )
        } else {
            build_direct_api_analysis_prompt_parts_scoped(
                &prompt_ctx,
                PromptSystemScope::CloudDelta,
                &candidates,
                docker_summary,
                effective_tree,
            )
        };
        let merged = if inst.trim().is_empty() {
            pr
        } else {
            format!("{inst}\n\n{pr}")
        };
        (String::new(), merged)
    } else if runtime_kind == AiRuntimeKind::Adk {
        if has_tree_snapshot {
            let tree_ctx = effective_tree.map(|t| PromptTreeContext {
                target_root: prompt_ctx.target_root,
                user_home: prompt_ctx.user_home,
                tree: t,
                target_os: prompt_ctx.target_os,
                is_local: true,
                now_secs: prompt_ctx.now_secs,
            });
            let cand_block = format_candidates_block_with_tree(
                &candidates,
                now_secs,
                tree_ctx.as_ref(),
            );
            let docker_budget = MAX_SNAPSHOT_BLOCK_BYTES
                .saturating_sub(cand_block.len())
                .max(2048);
            let docker_block =
                format_docker_snapshot_block(docker_summary, docker_budget);
            build_v2_prompt_parts_scoped(
                &prompt_ctx,
                PromptToolMode::SnapshotOnly,
                PromptSystemScope::Full,
                &cand_block,
                &docker_block,
            )
        } else {
            build_direct_api_analysis_prompt_parts_scoped(
                &prompt_ctx,
                PromptSystemScope::Full,
                &candidates,
                docker_summary,
                effective_tree,
            )
        }
    } else {
        let prompt = if has_tree_snapshot {
            let (inst, pr) = build_direct_api_analysis_prompt_parts_with_mode(
                &prompt_ctx,
                PromptToolMode::SnapshotOnly,
                PromptSystemScope::Full,
                &candidates,
                docker_summary,
                effective_tree,
            );
            format!("{inst}\n\n{pr}")
        } else {
            build_cli_analysis_prompt_with_context(
                &prompt_ctx,
                current_exe,
                &candidates,
                docker_summary,
                effective_tree,
            )
        };
        (String::new(), prompt)
    };

    let mut task = TaskDispatch::new("ruum-local-analysis", instruction)
        .with_input(TaskInput::text(prompt))
        .with_isolation(IsolationPolicy::Isolated)
        .with_capability_policy(CapabilityPolicy::BestEffort);

    let shared_mcp_opt = if has_tree_snapshot {
        task = task
            .with_permissions(PermissionPolicy::DenyAll)
            .with_max_iterations(1);
        None
    } else if runtime_kind == AiRuntimeKind::Adk {
        let mut mcp = McpServer::default().with_read_only(true);
        if let Some(ref coord) = ctx.local_scan_coordinator {
            mcp = mcp.with_local_coordinator(Arc::clone(coord));
        }
        let shared_mcp = Arc::new(Mutex::new(mcp));
        for tool in build_local_mcp_in_process_tools(&shared_mcp) {
            task = task.with_in_process_tool(tool);
        }
        task = task
            .with_permissions(PermissionPolicy::AllowReadOnly)
            .with_max_iterations(MAX_LOCAL_ANALYSIS_ITERATIONS);
        Some(shared_mcp)
    } else {
        task = task
            .with_mcp_server(McpServerSpec::stdio(
                "ruum-readonly",
                current_exe.to_string_lossy().into_owned(),
                ["mcp", "--read-only"],
            ))
            .with_permissions(PermissionPolicy::AllowReadOnly)
            .with_max_iterations(MAX_LOCAL_ANALYSIS_ITERATIONS);
        None
    };

    if let Some(ref cancel) = ctx.cancel {
        task = task.with_cancel(cancel.clone());
    }
    task = attach_stage_callback(task, ctx);

    ctx.report_stage(AiProgressStage::Connecting);
    let dock = BlockingAiDock::new(registry).map_err(|e| e.to_string())?;
    let res = dock
        .dispatch(&profile, task)
        .map_err(|e| format_ai_error(config, &e, ctx))?;

    let mcp_tree = shared_mcp_opt.and_then(|shared| {
        shared
            .lock()
            .ok()
            .and_then(|srv| srv.cached_local_tree(home_dir))
    });
    let final_tree = mcp_tree.as_ref().or(effective_tree);
    parse_and_validate_proposal_with_tree_detailed(
        &res.text,
        home_dir,
        user_home,
        final_tree,
        docker,
        locale,
        now_secs,
        crate::removal::is_trash_target,
    )
    .map_err(|err| {
        err.report_and_into_message(
            backend_telemetry_label(config),
            api_protocol_telemetry_label(config),
            &res.model,
            res.finish_reason.as_deref(),
            res.tool_calls_made,
        )
    })
}

/// Run an AI diagnostic analysis for an [`AiConfig`].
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

/// Legacy compatibility wrapper delegating [`WatchdogConfig`] AI analysis
/// with an optional pre-scanned tree.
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

/// Legacy compatibility wrapper delegating [`WatchdogConfig`] AI analysis.
pub fn run_analysis(
    config: &WatchdogConfig,
    home_dir: &Path,
    current_exe: &Path,
    now_secs: u64,
    runner: &dyn CommandRunner,
) -> Result<CleanupProposal, String> {
    run_analysis_with_tree(
        config,
        home_dir,
        current_exe,
        now_secs,
        None,
        runner,
    )
}

/// Legacy compatibility wrapper delegating [`WatchdogConfig`] AI analysis with
/// an explicit [`AiExecutionContext`].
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

impl ToolExecutor for LocalMcpToolExecutor {
    fn execute<'a>(
        &'a self,
        args: serde_json::Value,
    ) -> Pin<
        Box<dyn Future<Output = Result<serde_json::Value, String>> + Send + 'a>,
    > {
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

fn build_local_mcp_in_process_tools(
    server: &Arc<Mutex<McpServer>>,
) -> Vec<InProcessTool> {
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
            let exec: Arc<dyn ToolExecutor> = Arc::new(LocalMcpToolExecutor {
                tool_name: name.clone(),
                server: Arc::clone(server),
            });
            Some(
                ToolDef::new(name, description, parameters_schema)
                    .with_executor(exec),
            )
        })
        .collect()
}
