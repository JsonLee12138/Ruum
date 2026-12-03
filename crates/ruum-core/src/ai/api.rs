//! Direct OpenAI/Anthropic API execution adapter (`AiCliProvider::Api`).

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use crate::ai_cli::{
    BENCHMARK_TIMEOUT_SECS, CommandRunner, DEFAULT_COMMAND_TIMEOUT_SECS,
    SHORT_COMMAND_TIMEOUT_SECS,
};
use crate::credentials::LazyCredentialStore;
use crate::docker_adapter::DockerProbeStatus;
use crate::i18n::Locale;
use crate::mcp::McpServer;
use crate::storage::AiConfig;
use crate::trash_adapter::{TrashAdapterFactory, TrashOs};
use crate::tree::Node;
use crate::watchdog_config::{ApiProtocol, CleanupProposal};

use super::prompt::{
    PromptContext, PromptSystemScope, PromptToolMode,
    build_direct_api_analysis_prompt_parts_with_mode,
    build_tree_analysis_prompt_parts, collect_candidates_from_tree,
    collect_tree_candidates_for_os,
};
use super::proposal::{
    parse_and_validate_proposal_with_tree_detailed,
    validate_proposal_against_tree_with_locale_detailed,
};
use super::{
    AI_CANCELLED_SENTINEL, AiBackendKind, AiExecutionAdapter,
    AiExecutionContext, DiscoveredModel, ENV_AI_API_KEY, ModelSpeedResult,
    build_local_mcp_adk_tools, resolve_local_tree_for_analysis,
};

/// Adapter routing [`crate::watchdog_config::AiCliProvider::Api`] through
/// `crates/ruum-adk` and an in-process read-only [`McpServer`].
#[derive(Clone, Copy, Debug, Default)]
pub struct DirectApiAiAdapter;

fn read_env_api_key() -> Option<Zeroizing<String>> {
    let val = std::env::var(ENV_AI_API_KEY).ok()?;
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(Zeroizing::new(trimmed.to_owned()))
}

fn resolve_api_key(
    ctx: &AiExecutionContext,
) -> Result<Zeroizing<String>, String> {
    if let Some(ref key) = ctx.api_key {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            return Ok(Zeroizing::new(trimmed.to_owned()));
        }
    }
    if let Some(ref store) = ctx.credential_store {
        if let Some(key) = store.get_ai_api_key()? {
            return Ok(key);
        }
        if let Some(env_key) = read_env_api_key() {
            return Ok(env_key);
        }
    } else {
        if let Some(env_key) = read_env_api_key() {
            return Ok(env_key);
        }
        let store = LazyCredentialStore::open_default()?;
        if let Some(key) = store.get_ai_api_key()? {
            return Ok(key);
        }
    }
    Err(
        "API key is not configured for direct API provider (set it in \
         Settings, via `ruum config ai set --api-key-stdin`, or via \
         RUUM_AI_API_KEY)"
            .to_owned(),
    )
}

const fn map_protocol(protocol: ApiProtocol) -> ruum_adk::AiProtocol {
    match protocol {
        ApiProtocol::OpenAi => ruum_adk::AiProtocol::OpenAi,
        ApiProtocol::Anthropic => ruum_adk::AiProtocol::Anthropic,
    }
}

fn build_adk_model_config(
    config: &AiConfig,
    ctx: &AiExecutionContext,
    model_override: Option<&str>,
    timeout: Duration,
    max_tokens: Option<u32>,
) -> Result<ruum_adk::AdkModelConfig, String> {
    let api_key = resolve_api_key(ctx)?;
    let mut cfg = ruum_adk::AdkModelConfig::new(
        map_protocol(config.api_protocol),
        api_key.as_str(),
    )
    .with_timeout(timeout)
    .with_allow_insecure_http(ctx.allow_insecure_http);
    let base_url = config.api_base_url.trim();
    if !base_url.is_empty() {
        cfg = cfg.with_base_url(base_url);
    }
    if let Some(model) = model_override
        .or(config.model.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cfg = cfg.with_model(model);
    }
    if let Some(limit) = max_tokens {
        cfg = cfg.with_max_tokens(limit);
    }
    Ok(cfg)
}

fn sanitize_adk_error(err: &ruum_adk::AdkClientError, api_key: &str) -> String {
    if matches!(err, ruum_adk::AdkClientError::Cancelled) {
        return AI_CANCELLED_SENTINEL.to_owned();
    }
    ruum_adk::sanitize_error_message(&err.to_string(), api_key)
}

impl AiExecutionAdapter for DirectApiAiAdapter {
    fn kind(&self) -> AiBackendKind {
        AiBackendKind::DirectApi
    }

    fn test_connection(
        &self,
        config: &AiConfig,
        _runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<String, String> {
        let adk_cfg = build_adk_model_config(
            config,
            ctx,
            None,
            Duration::from_secs(SHORT_COMMAND_TIMEOUT_SECS),
            Some(16),
        )?;
        let key_ref = adk_cfg.api_key.as_str();
        let client = ruum_adk::BlockingAdkClient::new()
            .map_err(|err| sanitize_adk_error(&err, key_ref))?;
        let probe = client
            .test_connection(&adk_cfg)
            .map_err(|err| sanitize_adk_error(&err, key_ref))?;
        Ok(format!("{} ({})", probe.message, probe.endpoint))
    }

    fn discover_models(
        &self,
        config: &AiConfig,
        _runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<(Vec<DiscoveredModel>, Option<String>), String> {
        let adk_cfg = build_adk_model_config(
            config,
            ctx,
            None,
            Duration::from_secs(SHORT_COMMAND_TIMEOUT_SECS),
            None,
        )?;
        let key_ref = adk_cfg.api_key.as_str();
        let client = ruum_adk::BlockingAdkClient::new()
            .map_err(|err| sanitize_adk_error(&err, key_ref))?;
        let models = client
            .list_models(&adk_cfg)
            .map_err(|err| sanitize_adk_error(&err, key_ref))?;
        let proto_id = config.api_protocol.id().to_owned();
        let mapped: Vec<DiscoveredModel> = models
            .into_iter()
            .map(|m| DiscoveredModel {
                id: m.id,
                label: m.label,
                provider: Some(proto_id.clone()),
            })
            .collect();
        let note = mapped.is_empty().then(|| {
            "No models returned by /models; enter a model ID manually if needed."
                .to_owned()
        });
        Ok((mapped, note))
    }

    fn benchmark_model(
        &self,
        config: &AiConfig,
        model_override: Option<&str>,
        _runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> ModelSpeedResult {
        let requested_model = model_override
            .or(config.model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("(none)")
            .to_owned();
        if ctx
            .cancel
            .as_ref()
            .is_some_and(ruum_adk::CancelToken::is_cancelled)
        {
            return ModelSpeedResult {
                model: requested_model,
                elapsed_ms: 0,
                ok: false,
                detail: AI_CANCELLED_SENTINEL.to_owned(),
            };
        }
        let adk_cfg = match build_adk_model_config(
            config,
            ctx,
            model_override,
            Duration::from_secs(BENCHMARK_TIMEOUT_SECS),
            None,
        ) {
            Ok(cfg) => cfg,
            Err(err) => {
                return ModelSpeedResult {
                    model: requested_model,
                    elapsed_ms: 0,
                    ok: false,
                    detail: err,
                };
            }
        };
        let key_ref = adk_cfg.api_key.as_str();
        let client = match ruum_adk::BlockingAdkClient::new() {
            Ok(c) => c,
            Err(err) => {
                return ModelSpeedResult {
                    model: requested_model,
                    elapsed_ms: 0,
                    ok: false,
                    detail: sanitize_adk_error(&err, key_ref),
                };
            }
        };

        let start = Instant::now();
        let res = client.probe_model(&adk_cfg, ctx.cancel.as_ref());
        let elapsed_ms =
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        match res {
            Ok(probe) => ModelSpeedResult {
                model: probe.model,
                elapsed_ms: probe.ttft_ms,
                ok: true,
                detail: probe.detail,
            },
            Err(err) => ModelSpeedResult {
                model: requested_model,
                elapsed_ms,
                ok: false,
                detail: sanitize_adk_error(&err, key_ref),
            },
        }
    }

    fn run_analysis_with_tree(
        &self,
        config: &AiConfig,
        home_dir: &Path,
        _current_exe: &Path,
        now_secs: u64,
        existing_tree: Option<&Node>,
        _runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<CleanupProposal, String> {
        if ctx
            .cancel
            .as_ref()
            .is_some_and(ruum_adk::CancelToken::is_cancelled)
        {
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

        let adk_cfg = build_adk_model_config(
            config,
            ctx,
            None,
            Duration::from_secs(DEFAULT_COMMAND_TIMEOUT_SECS),
            None,
        )?;
        let key_ref = adk_cfg.api_key.as_str();
        let client = ruum_adk::BlockingAdkClient::new()
            .map_err(|err| sanitize_adk_error(&err, key_ref))?;

        let resolved_tree =
            resolve_local_tree_for_analysis(home_dir, existing_tree, ctx)?;
        let effective_tree = existing_tree.or(resolved_tree.as_deref());
        // Align with RuumCloud: when a complete scanned tree snapshot is
        // already available, run single-turn inference with 0 tools so models
        // never emit raw text pseudo-tool-calls instead of the proposal JSON.
        let has_tree_snapshot = effective_tree.is_some();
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
        let tool_mode = if has_tree_snapshot {
            PromptToolMode::SnapshotOnly
        } else {
            PromptToolMode::DirectTools
        };
        let (instruction, prompt) =
            build_direct_api_analysis_prompt_parts_with_mode(
                &prompt_ctx,
                tool_mode,
                PromptSystemScope::Full,
                &candidates,
                docker_summary,
                effective_tree,
            );

        let mut req = ruum_adk::AdkAgentRequest::new(instruction, prompt);
        let shared_mcp_opt = if has_tree_snapshot {
            req.tools = Vec::new();
            req.max_iterations = 1;
            req.fallback_without_tools_on_unsupported = false;
            None
        } else {
            let mut mcp = McpServer::default().with_read_only(true);
            if let Some(ref coord) = ctx.local_scan_coordinator {
                mcp = mcp.with_local_coordinator(Arc::clone(coord));
            }
            let shared_mcp = Arc::new(Mutex::new(mcp));
            req.tools = build_local_mcp_adk_tools(&shared_mcp);
            Some(shared_mcp)
        };
        req.cancel.clone_from(&ctx.cancel);

        let resp = client
            .run_agent(&adk_cfg, req)
            .map_err(|err| sanitize_adk_error(&err, key_ref))?;
        let mcp_tree = shared_mcp_opt.and_then(|shared| {
            shared
                .lock()
                .ok()
                .and_then(|srv| srv.cached_local_tree(home_dir))
        });
        let final_tree = mcp_tree.as_ref().or(effective_tree);
        parse_and_validate_proposal_with_tree_detailed(
            &resp.text,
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
                "direct_api",
                Some(config.api_protocol.id()),
                &resp.model,
                resp.finish_reason,
                resp.tool_calls_made,
            )
        })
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
        _runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<CleanupProposal, String> {
        if ctx
            .cancel
            .as_ref()
            .is_some_and(ruum_adk::CancelToken::is_cancelled)
        {
            return Err(AI_CANCELLED_SENTINEL.to_owned());
        }
        let locale = ctx.locale.unwrap_or_else(Locale::current);
        let adk_cfg = build_adk_model_config(
            config,
            ctx,
            None,
            Duration::from_secs(DEFAULT_COMMAND_TIMEOUT_SECS),
            None,
        )?;
        let key_ref = adk_cfg.api_key.as_str();
        let client = ruum_adk::BlockingAdkClient::new()
            .map_err(|err| sanitize_adk_error(&err, key_ref))?;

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
        let (instruction, prompt) = build_tree_analysis_prompt_parts(
            &prompt_ctx,
            PromptToolMode::SnapshotOnly,
            &candidates,
            Some(tree),
        );

        // Remote / in-memory analysis runs single-turn inference with zero
        // local disk or SSH tools mounted.
        let mut req = ruum_adk::AdkAgentRequest::new(instruction, prompt);
        req.max_iterations = 1;
        req.fallback_without_tools_on_unsupported = false;
        req.cancel.clone_from(&ctx.cancel);

        let resp = client
            .run_agent(&adk_cfg, req)
            .map_err(|err| sanitize_adk_error(&err, key_ref))?;
        validate_proposal_against_tree_with_locale_detailed(
            &resp.text, root_path, home_path, tree, docker, target_os, locale,
            now_secs,
        )
        .map_err(|err| {
            err.report_and_into_message(
                "direct_api",
                Some(config.api_protocol.id()),
                &resp.model,
                resp.finish_reason,
                resp.tool_calls_made,
            )
        })
    }
}
