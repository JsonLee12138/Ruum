//! Managed Ruum Cloud AI backend adapter (`AiCliProvider::RuumCloud`).

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::AiProgressStage;
use crate::ai_cli::CommandRunner;
use crate::cloud_client::{
    CloudApiError, CloudClient, select_best_available_model,
};
use crate::credentials::LazyCredentialStore;
use crate::docker_adapter::DockerProbeStatus;
use crate::i18n::{Locale, format_cloud_error_message};
use crate::mcp::McpServer;
use crate::storage::{AiConfig, StorageDb};
use crate::trash_adapter::{TrashAdapterFactory, TrashOs};
use crate::tree::Node;
use crate::watchdog_config::CleanupProposal;

use super::prompt::{
    MAX_SNAPSHOT_BLOCK_BYTES, PromptContext, PromptSystemScope, PromptToolMode,
    PromptTreeContext, build_direct_api_analysis_prompt_parts_scoped,
    build_tree_analysis_prompt_parts_scoped, build_v2_prompt_parts_scoped,
    collect_candidates_from_tree, collect_tree_candidates_for_os,
    format_candidates_block_with_tree, format_docker_snapshot_block,
};
use super::proposal::{
    parse_and_validate_proposal_with_tree_detailed,
    validate_proposal_against_tree_with_locale_detailed,
};
use super::{
    AI_CANCELLED_SENTINEL, AiBackendKind, AiExecutionAdapter,
    AiExecutionContext, CLOUD_AUTO_MODEL_ID, DiscoveredModel, ModelSpeedResult,
    build_local_mcp_adk_tools, first_line_snippet,
    resolve_local_tree_for_analysis, spawn_blocking_thread,
};

/// Adapter routing [`crate::watchdog_config::AiCliProvider::RuumCloud`] through
/// [`CloudClient`] and [`ruum_adk::RuumCloudLlm`].
#[derive(Clone, Copy, Debug, Default)]
pub struct RuumCloudAiAdapter;

fn format_cloud_api_err(err: &CloudApiError, locale: Locale) -> String {
    err.format_localized(locale)
}

fn format_cloud_adk_err(
    err: &ruum_adk::AdkClientError,
    locale: Locale,
) -> String {
    match err {
        ruum_adk::AdkClientError::Cancelled => AI_CANCELLED_SENTINEL.to_owned(),
        ruum_adk::AdkClientError::CloudGateway {
            status,
            code,
            message,
            trace_id,
            is_timeout,
        } => format_cloud_error_message(
            code.as_deref(),
            *status,
            message,
            trace_id.as_deref(),
            *is_timeout,
            locale,
        ),
        other => other.to_string(),
    }
}

pub(super) fn build_cloud_client_from_context(
    ctx: &AiExecutionContext,
) -> Result<CloudClient, String> {
    let locale = ctx.locale.unwrap_or_else(Locale::current);
    let db = match ctx.db_path {
        Some(ref path) => Arc::new(
            StorageDb::open(path)
                .map_err(|e| format!("failed to open Ruum database: {e}"))?,
        ),
        None => Arc::new(
            StorageDb::open_default()
                .map_err(|e| format!("failed to open Ruum database: {e}"))?,
        ),
    };
    let cred_store = if let Some(ref store) = ctx.credential_store {
        store.clone()
    } else if let Some(ref db_path) = ctx.db_path
        && let Some(dir) = db_path.parent()
        && !dir.as_os_str().is_empty()
    {
        LazyCredentialStore::platform(dir)
    } else {
        LazyCredentialStore::open_default()?
    };
    let mut client = CloudClient::new(db, cred_store);
    if let Some(ref base) = ctx.cloud_base_url {
        client = client
            .with_base_url(base)
            .map_err(|e| format_cloud_api_err(&e, locale))?;
    }
    Ok(client)
}

fn resolve_cloud_preferred_model<'a>(
    model_override: Option<&'a str>,
    config: &'a AiConfig,
    cached_selected: Option<&'a str>,
) -> Option<&'a str> {
    let candidate = model_override
        .or(config.model.as_deref())
        .or(cached_selected)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match candidate {
        Some(id) if id.eq_ignore_ascii_case(CLOUD_AUTO_MODEL_ID) => {
            Some(CLOUD_AUTO_MODEL_ID)
        }
        other => other,
    }
}

struct PreparedCloudInference {
    base_url: String,
    model_id: String,
    is_paid: bool,
}

#[cfg(test)]
pub(super) fn prepare_cloud_inference_model(
    client: &CloudClient,
    config: &AiConfig,
    model_override: Option<&str>,
) -> Result<(String, String), String> {
    prepare_cloud_inference_model_in(
        client,
        config,
        model_override,
        Locale::current(),
    )
    .map(|prep| (prep.base_url, prep.model_id))
}

fn prepare_cloud_inference_model_in(
    client: &CloudClient,
    config: &AiConfig,
    model_override: Option<&str>,
    locale: Locale,
) -> Result<PreparedCloudInference, String> {
    let ent = client
        .fetch_entitlement(false)
        .map_err(|e| format_cloud_api_err(&e, locale))?;
    if ent.decision.eq_ignore_ascii_case("DENY")
        || (!ent.is_paid && ent.trial_remaining == 0)
    {
        let _ = client.fetch_virtual_models();
        return Err(CloudApiError::new(
            Some(402),
            Some("ENTITLEMENT_PAYMENT_REQUIRED"),
            "Free trial exhausted or plan expired",
            None,
        )
        .format_localized(locale));
    }
    let models = client
        .fetch_virtual_models()
        .map_err(|e| format_cloud_api_err(&e, locale))?;
    if !models.iter().any(|m| m.available) {
        return Err(CloudApiError::new(
            Some(403),
            Some("INFERENCE_MODEL_NOT_ALLOWED"),
            "No available Ruum Cloud models for your current plan",
            None,
        )
        .format_localized(locale));
    }
    let cached_selected = client.cached_selected_model_id();
    let preferred = resolve_cloud_preferred_model(
        model_override,
        config,
        cached_selected.as_deref(),
    );
    let chosen_id = if let Some(pref) = preferred
        && models.iter().any(|m| m.id == pref && m.available)
    {
        pref.to_owned()
    } else {
        CLOUD_AUTO_MODEL_ID.to_owned()
    };
    let base_url = client
        .resolved_base_url()
        .map_err(|e| format_cloud_api_err(&e, locale))?;
    Ok(PreparedCloudInference {
        base_url,
        model_id: chosen_id,
        is_paid: ent.is_paid,
    })
}

/// Synchronize cached `entitlement_json` and `models_json` after an inference
/// attempt so trial consumption and mid-request `402`/`403` rejections update
/// the local Settings view instead of leaving stale `3/3` counters behind.
fn sync_cloud_state_after_inference(
    client: &CloudClient,
    pre_is_paid: bool,
    err: Option<&ruum_adk::AdkClientError>,
) {
    match err {
        None => {
            if !pre_is_paid && let Ok(updated) = client.fetch_entitlement(false)
            {
                let exhausted = updated.decision.eq_ignore_ascii_case("DENY")
                    || (!updated.is_paid && updated.trial_remaining == 0);
                if exhausted {
                    let _ = client.fetch_virtual_models();
                }
            }
        }
        Some(ruum_adk::AdkClientError::CloudGateway {
            status, code, ..
        }) => {
            let needs_refresh = *status == Some(402)
                || matches!(
                    code.as_deref(),
                    Some(
                        "ENTITLEMENT_PAYMENT_REQUIRED"
                            | "ENTITLEMENT_DENIED"
                            | "INFERENCE_MODEL_NOT_ALLOWED"
                    )
                );
            if needs_refresh {
                let _ = client.fetch_entitlement(true);
                let _ = client.fetch_virtual_models();
            }
        }
        Some(_) => {}
    }
}

fn map_cloud_api_to_gateway_error(
    err: CloudApiError,
) -> ruum_adk::CloudGatewayError {
    ruum_adk::CloudGatewayError {
        status: err.http_status,
        code: err.code,
        message: err.message,
        trace_id: err.trace_id,
        retry_after_secs: err.retry_after_secs,
        is_timeout: err.is_timeout,
    }
}

struct CoreCloudTokenProvider {
    client: Arc<CloudClient>,
}

impl ruum_adk::CloudTokenProvider for CoreCloudTokenProvider {
    fn current_token<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<String, ruum_adk::CloudGatewayError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        let client = Arc::clone(&self.client);
        spawn_blocking_thread(
            "ruum-cloud-jwt",
            || {
                Err(ruum_adk::CloudGatewayError {
                    status: None,
                    code: Some("CLOUD_INTERNAL_ERROR".to_owned()),
                    message: "cloud token future mutex poisoned".to_owned(),
                    trace_id: None,
                    retry_after_secs: None,
                    is_timeout: false,
                })
            },
            |err| {
                Err(ruum_adk::CloudGatewayError {
                    status: None,
                    code: Some("CLOUD_INTERNAL_ERROR".to_owned()),
                    message: format!(
                        "failed to spawn cloud token worker: {err}"
                    ),
                    trace_id: None,
                    retry_after_secs: None,
                    is_timeout: false,
                })
            },
            move || {
                client
                    .ensure_valid_jwt()
                    .map_err(map_cloud_api_to_gateway_error)
            },
        )
    }

    fn refresh_token<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<String, ruum_adk::CloudGatewayError>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        let client = Arc::clone(&self.client);
        spawn_blocking_thread(
            "ruum-cloud-refresh",
            || {
                Err(ruum_adk::CloudGatewayError {
                    status: None,
                    code: Some("CLOUD_INTERNAL_ERROR".to_owned()),
                    message: "cloud refresh future mutex poisoned".to_owned(),
                    trace_id: None,
                    retry_after_secs: None,
                    is_timeout: false,
                })
            },
            |err| {
                Err(ruum_adk::CloudGatewayError {
                    status: None,
                    code: Some("CLOUD_INTERNAL_ERROR".to_owned()),
                    message: format!(
                        "failed to spawn cloud refresh worker: {err}"
                    ),
                    trace_id: None,
                    retry_after_secs: None,
                    is_timeout: false,
                })
            },
            move || {
                let state = client
                    .refresh_access_token()
                    .map_err(map_cloud_api_to_gateway_error)?;
                state
                    .access_token
                    .ok_or_else(|| ruum_adk::CloudGatewayError {
                        status: None,
                        code: Some("AUTH_TOKEN_MISSING".to_owned()),
                        message: "cloud token refresh returned no access token"
                            .to_owned(),
                        trace_id: None,
                        retry_after_secs: None,
                        is_timeout: false,
                    })
            },
        )
    }
}

fn cloud_stage_callback(
    ctx: &AiExecutionContext,
) -> ruum_adk::CloudStageCallback {
    let slot = ctx.stage_slot.clone();
    let cb = ctx.on_stage.clone();
    Arc::new(move |stage: ruum_adk::CloudStreamStage| {
        let mapped = match stage {
            ruum_adk::CloudStreamStage::Queued => AiProgressStage::Queued,
            ruum_adk::CloudStreamStage::Connecting => {
                AiProgressStage::Connecting
            }
            ruum_adk::CloudStreamStage::Thinking => AiProgressStage::Thinking,
            ruum_adk::CloudStreamStage::Generating => {
                AiProgressStage::Generating
            }
        };
        if let Some(ref s) = slot {
            s.store(mapped.as_raw(), Ordering::Release);
        }
        if let Some(ref handler) = cb {
            handler(mapped);
        }
    })
}

impl AiExecutionAdapter for RuumCloudAiAdapter {
    fn kind(&self) -> AiBackendKind {
        AiBackendKind::RuumCloud
    }

    fn test_connection(
        &self,
        _config: &AiConfig,
        _runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<String, String> {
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
        Ok(format!(
            "Ruum Cloud ready ({status_label}, {avail}/{} model(s) available)",
            models.len()
        ))
    }

    fn discover_models(
        &self,
        _config: &AiConfig,
        _runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<(Vec<DiscoveredModel>, Option<String>), String> {
        let locale = ctx.locale.unwrap_or_else(Locale::current);
        let client = build_cloud_client_from_context(ctx)?;
        let models = client
            .fetch_virtual_models()
            .map_err(|e| format_cloud_api_err(&e, locale))?;
        let any_available = models.iter().any(|m| m.available);
        let mapped = models
            .into_iter()
            .map(|m| {
                let title = m
                    .display_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&m.id);
                let tier_tag = if m.tier.trim().is_empty() {
                    "cloud"
                } else {
                    m.tier.trim()
                };
                let label = if m.available {
                    format!("{title} ({tier_tag})")
                } else {
                    format!("{title} ({tier_tag}, locked)")
                };
                DiscoveredModel {
                    id: m.id,
                    label,
                    provider: Some("ruum-cloud".to_owned()),
                }
            })
            .collect();
        let note = (!any_available).then(|| {
            "No Ruum Cloud models are currently available; purchase a plan or \
             redeem a code to unlock."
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
        let locale = ctx.locale.unwrap_or_else(Locale::current);
        let requested_model = model_override
            .or(config.model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("(auto)")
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
        let client = match build_cloud_client_from_context(ctx) {
            Ok(c) => Arc::new(c),
            Err(err) => {
                return ModelSpeedResult {
                    model: requested_model,
                    elapsed_ms: 0,
                    ok: false,
                    detail: err,
                };
            }
        };

        let cached_selected = client.cached_selected_model_id();
        let preferred = resolve_cloud_preferred_model(
            model_override,
            config,
            cached_selected.as_deref(),
        )
        .filter(|id| *id != CLOUD_AUTO_MODEL_ID);
        let chosen_id = if let Some(explicit) = preferred {
            explicit.to_owned()
        } else {
            let models = match client.fetch_virtual_models() {
                Ok(m) => m,
                Err(err) => {
                    return ModelSpeedResult {
                        model: requested_model,
                        elapsed_ms: 0,
                        ok: false,
                        detail: format_cloud_api_err(&err, locale),
                    };
                }
            };
            let Some(chosen) = select_best_available_model(&models, None)
            else {
                return ModelSpeedResult {
                    model: requested_model,
                    elapsed_ms: 0,
                    ok: false,
                    detail: "No available Ruum Cloud models for benchmark."
                        .to_owned(),
                };
            };
            chosen.id.clone()
        };
        let base_url = match client.resolved_base_url() {
            Ok(u) => u,
            Err(err) => {
                return ModelSpeedResult {
                    model: chosen_id,
                    elapsed_ms: 0,
                    ok: false,
                    detail: format_cloud_api_err(&err, locale),
                };
            }
        };
        let adk = match ruum_adk::BlockingAdkClient::new() {
            Ok(c) => c,
            Err(err) => {
                return ModelSpeedResult {
                    model: chosen_id,
                    elapsed_ms: 0,
                    ok: false,
                    detail: err.to_string(),
                };
            }
        };
        let token_provider: Arc<dyn ruum_adk::CloudTokenProvider> =
            Arc::new(CoreCloudTokenProvider {
                client: Arc::clone(&client),
            });
        let mut cloud_cfg = ruum_adk::RuumCloudConfig::new(
            base_url,
            chosen_id.clone(),
            ruum_adk::RuumTask::LocalAnalysis,
            token_provider,
        )
        .with_client_version(env!("CARGO_PKG_VERSION"));
        if let Some(ref cancel) = ctx.cancel {
            cloud_cfg = cloud_cfg.with_cancel(cancel.clone());
        }

        let start = Instant::now();
        let probe_res = adk.probe_cloud_model(&cloud_cfg);
        let elapsed_ms =
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        match probe_res {
            Ok(probe) => ModelSpeedResult {
                model: probe.model,
                elapsed_ms: probe.ttft_ms,
                ok: true,
                detail: probe.detail,
            },
            Err(ruum_adk::AdkClientError::Cancelled) => ModelSpeedResult {
                model: chosen_id,
                elapsed_ms: 0,
                ok: false,
                detail: AI_CANCELLED_SENTINEL.to_owned(),
            },
            Err(ruum_adk::AdkClientError::CloudGateway {
                status: Some(404),
                ..
            }) => {
                // Only paid plans may fall back to `/v1/chat/completions` when an
                // older gateway lacks `/v1/models/probe`; trial quota must stay intact.
                let is_paid = client
                    .fetch_entitlement(false)
                    .is_ok_and(|ent| ent.is_paid);
                if !is_paid {
                    return ModelSpeedResult {
                        model: chosen_id,
                        elapsed_ms,
                        ok: false,
                        detail: "Model speed test requires gateway probe \
                                 support during free trial."
                            .to_owned(),
                    };
                }
                let mut req = ruum_adk::AdkAgentRequest::new(
                    "Reply concisely.",
                    "Reply with only OK.",
                );
                req.max_iterations = 1;
                req.fallback_without_tools_on_unsupported = false;
                if let Some(ref cancel) = ctx.cancel {
                    req.cancel = Some(cancel.clone());
                }
                let fb_start = Instant::now();
                let res = adk.run_cloud_agent(&cloud_cfg, req);
                let fb_ms = u64::try_from(fb_start.elapsed().as_millis())
                    .unwrap_or(u64::MAX);
                match res {
                    Ok(resp) => {
                        let reply = first_line_snippet(&resp.text, 60);
                        ModelSpeedResult {
                            model: resp.model,
                            elapsed_ms: fb_ms,
                            ok: true,
                            detail: if reply.is_empty() {
                                "OK".to_owned()
                            } else {
                                reply
                            },
                        }
                    }
                    Err(err) => ModelSpeedResult {
                        model: chosen_id,
                        elapsed_ms: fb_ms,
                        ok: false,
                        detail: format_cloud_adk_err(&err, locale),
                    },
                }
            }
            Err(err) => ModelSpeedResult {
                model: chosen_id,
                elapsed_ms,
                ok: false,
                detail: format_cloud_adk_err(&err, locale),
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

        let client = Arc::new(build_cloud_client_from_context(ctx)?);
        let prep =
            prepare_cloud_inference_model_in(&client, config, None, locale)?;
        let pre_is_paid = prep.is_paid;
        let adk = ruum_adk::BlockingAdkClient::new()
            .map_err(|err| format_cloud_adk_err(&err, locale))?;

        let resolved_tree =
            resolve_local_tree_for_analysis(home_dir, existing_tree, ctx)?;
        let effective_tree = existing_tree.or(resolved_tree.as_deref());
        // Evaluate AFTER local tree resolution/scan so CLI/Watchdog runs that
        // already produced a complete `Node` tree stay single-turn (`0` tools).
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
        let (instruction, prompt) = if has_tree_snapshot {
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
        // Inline delta instruction into the initial user turn because
        // `ruum-server`'s `buildServerGuardedMessages` replaces client `system`
        // messages with its own Explore-aligned rubric.
        let merged_prompt = if instruction.trim().is_empty() {
            prompt
        } else {
            format!("{instruction}\n\n{prompt}")
        };

        let mut req = ruum_adk::AdkAgentRequest::new("", merged_prompt);
        let shared_mcp_opt = if has_tree_snapshot {
            req.tools = Vec::new();
            req.max_iterations = 1;
            None
        } else {
            let mut mcp = McpServer::default().with_read_only(true);
            if let Some(ref coord) = ctx.local_scan_coordinator {
                mcp = mcp.with_local_coordinator(Arc::clone(coord));
            }
            let shared_mcp = Arc::new(Mutex::new(mcp));
            req.tools = build_local_mcp_adk_tools(&shared_mcp);
            req.max_iterations = ruum_adk::MAX_CLOUD_ITERATIONS;
            Some(shared_mcp)
        };
        req.fallback_without_tools_on_unsupported = false;
        req.cancel.clone_from(&ctx.cancel);

        let task = if has_tree_snapshot {
            ruum_adk::RuumTask::TreeAnalysis
        } else {
            ruum_adk::RuumTask::LocalAnalysis
        };
        let token_provider: Arc<dyn ruum_adk::CloudTokenProvider> =
            Arc::new(CoreCloudTokenProvider {
                client: Arc::clone(&client),
            });
        let mut cloud_cfg = ruum_adk::RuumCloudConfig::new(
            prep.base_url,
            prep.model_id,
            task,
            token_provider,
        )
        .with_client_version(env!("CARGO_PKG_VERSION"))
        .with_on_stage(cloud_stage_callback(ctx));
        if let Some(ref key) = ctx.event_key {
            cloud_cfg = cloud_cfg.with_event_key(key);
        }
        if let Some(ref cancel) = ctx.cancel {
            cloud_cfg = cloud_cfg.with_cancel(cancel.clone());
        }

        ctx.report_stage(AiProgressStage::Connecting);
        let resp = match adk.run_cloud_agent(&cloud_cfg, req) {
            Ok(resp) => {
                sync_cloud_state_after_inference(&client, pre_is_paid, None);
                resp
            }
            Err(err) => {
                sync_cloud_state_after_inference(
                    &client,
                    pre_is_paid,
                    Some(&err),
                );
                return Err(format_cloud_adk_err(&err, locale));
            }
        };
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
                "ruum_cloud",
                None,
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
        let client = Arc::new(build_cloud_client_from_context(ctx)?);
        let prep =
            prepare_cloud_inference_model_in(&client, config, None, locale)?;
        let pre_is_paid = prep.is_paid;
        let adk = ruum_adk::BlockingAdkClient::new()
            .map_err(|err| format_cloud_adk_err(&err, locale))?;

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
        let (instruction, prompt) = build_tree_analysis_prompt_parts_scoped(
            &prompt_ctx,
            PromptToolMode::SnapshotOnly,
            PromptSystemScope::CloudDelta,
            &candidates,
            Some(tree),
        );
        // Inline delta instruction into the initial user turn because
        // `ruum-server` supplies the guarded system prompt.
        let merged_prompt = if instruction.trim().is_empty() {
            prompt
        } else {
            format!("{instruction}\n\n{prompt}")
        };

        // Remote / in-memory analysis runs single-turn inference with zero
        // local disk or SSH tools mounted.
        let mut req = ruum_adk::AdkAgentRequest::new("", merged_prompt);
        req.max_iterations = 1;
        req.fallback_without_tools_on_unsupported = false;
        req.cancel.clone_from(&ctx.cancel);

        let token_provider: Arc<dyn ruum_adk::CloudTokenProvider> =
            Arc::new(CoreCloudTokenProvider {
                client: Arc::clone(&client),
            });
        let mut cloud_cfg = ruum_adk::RuumCloudConfig::new(
            prep.base_url,
            prep.model_id,
            ruum_adk::RuumTask::TreeAnalysis,
            token_provider,
        )
        .with_client_version(env!("CARGO_PKG_VERSION"))
        .with_on_stage(cloud_stage_callback(ctx));
        if let Some(ref key) = ctx.event_key {
            cloud_cfg = cloud_cfg.with_event_key(key);
        }
        if let Some(ref cancel) = ctx.cancel {
            cloud_cfg = cloud_cfg.with_cancel(cancel.clone());
        }

        ctx.report_stage(AiProgressStage::Connecting);
        let resp = match adk.run_cloud_agent(&cloud_cfg, req) {
            Ok(resp) => {
                sync_cloud_state_after_inference(&client, pre_is_paid, None);
                resp
            }
            Err(err) => {
                sync_cloud_state_after_inference(
                    &client,
                    pre_is_paid,
                    Some(&err),
                );
                return Err(format_cloud_adk_err(&err, locale));
            }
        };
        validate_proposal_against_tree_with_locale_detailed(
            &resp.text, root_path, home_path, tree, docker, target_os, locale,
            now_secs,
        )
        .map_err(|err| {
            err.report_and_into_message(
                "ruum_cloud",
                None,
                &resp.model,
                resp.finish_reason,
                resp.tool_calls_made,
            )
        })
    }
}
