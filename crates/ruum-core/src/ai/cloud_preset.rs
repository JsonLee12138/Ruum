//! Ruum Cloud preset & gateway hooks built on [`ai_dock::ApiPreset`].

use std::sync::Arc;

use ai_dock::{
    AiError, AiEvent, AiRegistryBuilder, AiStage, ApiAuth, ApiCallContext,
    ApiPreset, ApiProbeHooks, ApiProtocol as DockApiProtocol,
    ApiRequestContext, ApiRequestHook, AuthContext, DiscoveredModel,
    ModelSpeedResult, TaskResult,
};
use http::HeaderValue;
use http::header::{AUTHORIZATION, HeaderName};

use super::{AI_CANCELLED_SENTINEL, AiExecutionContext, CLOUD_AUTO_MODEL_ID};
use crate::cloud_client::{
    CloudApiError, CloudClient, select_best_available_model,
};
use crate::credentials::LazyCredentialStore;
use crate::i18n::{Locale, format_cloud_error_message};
use crate::storage::{AiConfig, StorageDb};

/// Gateway inference task kind sent via `X-Ruum-Task`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CloudTaskKind {
    LocalAnalysis,
    TreeAnalysis,
}

impl CloudTaskKind {
    pub(super) const fn as_header_value(self) -> &'static str {
        match self {
            Self::LocalAnalysis => "local_analysis",
            Self::TreeAnalysis => "tree_analysis",
        }
    }
}

pub(super) struct PreparedCloudInference {
    #[cfg(test)]
    pub(super) base_url: String,
    pub(super) model_id: String,
    pub(super) is_paid: bool,
}

pub(super) fn format_cloud_api_err(
    err: &CloudApiError,
    locale: Locale,
) -> String {
    err.format_localized(locale)
}

/// Extract structured `(code, message, trace_id)` when `ai-dock` surfaces a
/// Ruum Cloud JSON error body inside `AiError::Http` or `AiError::Unauthorized`.
fn parse_embedded_cloud_error(
    raw: &str,
) -> (Option<String>, String, Option<String>) {
    let trimmed = raw.trim();
    if let Some(json_start) = trimmed.find('{')
        && let Ok(val) =
            serde_json::from_str::<serde_json::Value>(&trimmed[json_start..])
    {
        let code = val
            .get("code")
            .or_else(|| val.get("error").and_then(|e| e.get("code")))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let msg = val
            .get("message")
            .or_else(|| val.get("error").and_then(|e| e.get("message")))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let trace_id = val
            .get("traceId")
            .or_else(|| val.get("trace_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if code.is_some() || msg.is_some() || trace_id.is_some() {
            return (code, msg.unwrap_or_else(|| raw.to_owned()), trace_id);
        }
    }
    (None, raw.to_owned(), None)
}

pub(super) fn format_cloud_ai_error(err: &AiError, locale: Locale) -> String {
    match err {
        AiError::Cancelled => AI_CANCELLED_SENTINEL.to_owned(),
        AiError::Timeout(_) => format_cloud_error_message(
            None,
            None,
            &err.to_string(),
            None,
            true,
            locale,
        ),
        AiError::Unauthorized { status, message } => {
            let (code, msg, trace_id) = parse_embedded_cloud_error(message);
            format_cloud_error_message(
                code.as_deref(),
                Some(*status),
                &msg,
                trace_id.as_deref(),
                false,
                locale,
            )
        }
        AiError::Http { status, message } => {
            let (code, msg, trace_id) = parse_embedded_cloud_error(message);
            format_cloud_error_message(
                code.as_deref(),
                *status,
                &msg,
                trace_id.as_deref(),
                matches!(*status, Some(408 | 504)),
                locale,
            )
        }
        AiError::Runtime(message) if message.contains("request timed out:") => {
            format_cloud_error_message(
                None,
                Some(504),
                message,
                None,
                true,
                locale,
            )
        }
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

pub(super) fn resolve_cloud_preferred_model<'a>(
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

pub(super) fn prepare_cloud_inference_model_in(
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
    #[cfg(test)]
    let base_url = client
        .resolved_base_url()
        .map_err(|e| format_cloud_api_err(&e, locale))?;
    Ok(PreparedCloudInference {
        #[cfg(test)]
        base_url,
        model_id: chosen_id,
        is_paid: ent.is_paid,
    })
}

fn cloud_api_err_to_ai_error(err: &CloudApiError, locale: Locale) -> AiError {
    let message = format_cloud_api_err(err, locale);
    match err.http_status {
        Some(status @ (401 | 403)) => AiError::Unauthorized { status, message },
        status => AiError::Http { status, message },
    }
}

fn sync_cloud_state_after_inference(
    client: &CloudClient,
    pre_is_paid: bool,
    succeeded: bool,
    is_402: bool,
    error_code: Option<&str>,
) {
    if succeeded {
        if !pre_is_paid && let Ok(updated) = client.fetch_entitlement(false) {
            let exhausted = updated.decision.eq_ignore_ascii_case("DENY")
                || (!updated.is_paid && updated.trial_remaining == 0);
            if exhausted {
                let _ = client.fetch_virtual_models();
            }
        }
        return;
    }
    let needs_refresh = is_402
        || matches!(
            error_code,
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

struct RuumCloudAuth {
    client: Arc<CloudClient>,
    locale: Locale,
}

#[async_trait::async_trait]
impl ApiAuth for RuumCloudAuth {
    async fn apply_auth(
        &self,
        headers: &mut http::HeaderMap,
        _ctx: &AuthContext<'_>,
    ) -> Result<(), AiError> {
        let client = Arc::clone(&self.client);
        let jwt =
            tokio::task::spawn_blocking(move || client.ensure_valid_jwt())
                .await
                .map_err(|err| {
                    AiError::Runtime(format!("cloud token task failed: {err}"))
                })?
                .map_err(|err| cloud_api_err_to_ai_error(&err, self.locale))?;
        let val =
            HeaderValue::from_str(&format!("Bearer {jwt}")).map_err(|err| {
                AiError::InvalidConfig(format!("invalid bearer token: {err}"))
            })?;
        headers.insert(AUTHORIZATION, val);
        Ok(())
    }

    async fn on_unauthorized(
        &self,
        status: u16,
        body: &str,
    ) -> Result<bool, AiError> {
        if status != 401 {
            return Ok(false);
        }
        let (code, _, _) = parse_embedded_cloud_error(body);
        if matches!(code.as_deref(), Some("AUTH_DEVICE_REVOKED")) {
            return Ok(false);
        }
        let client = Arc::clone(&self.client);
        let refreshed =
            tokio::task::spawn_blocking(move || client.refresh_access_token())
                .await
                .map_err(|err| {
                    AiError::Runtime(format!(
                        "cloud refresh task failed: {err}"
                    ))
                })?
                .map_err(|err| cloud_api_err_to_ai_error(&err, self.locale))?;
        Ok(refreshed.access_token.is_some())
    }
}

struct RuumCloudRequestHook {
    task: CloudTaskKind,
    event_key: Option<String>,
}

#[async_trait::async_trait]
impl ApiRequestHook for RuumCloudRequestHook {
    async fn before_request(
        &self,
        ctx: &mut ApiRequestContext<'_>,
    ) -> Result<(), AiError> {
        if let Ok(ver) = HeaderValue::from_str(env!("CARGO_PKG_VERSION")) {
            ctx.headers
                .insert(HeaderName::from_static("x-ruum-client-version"), ver);
        }
        if let Ok(sess) = HeaderValue::from_str(ctx.session_id) {
            ctx.headers
                .insert(HeaderName::from_static("x-ruum-session"), sess);
        }
        ctx.headers.insert(
            HeaderName::from_static("x-ruum-task"),
            HeaderValue::from_static(self.task.as_header_value()),
        );
        if let Some(ref key) = self.event_key
            && !key.trim().is_empty()
            && let Ok(val) = HeaderValue::from_str(key.trim())
        {
            ctx.headers
                .insert(HeaderName::from_static("x-ruum-event-key"), val);
        }

        // Remove any empty system message; `ruum-server` supplies the guarded
        // server system rubric and expects user-inlined instructions.
        if let Some(msgs) =
            ctx.body.get_mut("messages").and_then(|v| v.as_array_mut())
        {
            msgs.retain(|m| {
                let is_system =
                    m.get("role").and_then(|r| r.as_str()) == Some("system");
                if !is_system {
                    return true;
                }
                m.get("content")
                    .and_then(|c| c.as_str())
                    .is_some_and(|s| !s.trim().is_empty())
            });
        }
        Ok(())
    }

    fn on_sse_comment(&self, comment: &str, emit: &dyn Fn(AiEvent)) {
        let trimmed = comment.trim();
        let Some(rest) = trimmed.strip_prefix("ruum-stage") else {
            return;
        };
        let payload = rest.trim();
        let Ok(val) = serde_json::from_str::<serde_json::Value>(payload) else {
            return;
        };
        let Some(stage_name) = val.get("stage").and_then(|v| v.as_str()) else {
            return;
        };
        let mapped = match stage_name {
            "queued" => AiStage::Queued,
            "connecting" => AiStage::Connecting,
            "thinking" => AiStage::Thinking,
            "generating" => AiStage::Generating,
            _ => return,
        };
        emit(AiEvent::Stage(mapped));
    }

    fn should_retry_http(&self, status: u16, body: &str) -> bool {
        if status == 429 {
            let (code, _, _) = parse_embedded_cloud_error(body);
            if let Some(ref c) = code
                && (c == "INFERENCE_FUP_LIMIT_EXCEEDED"
                    || c == "INFERENCE_MODEL_NOT_ALLOWED"
                    || c.starts_with("ENTITLEMENT_"))
            {
                return false;
            }
            if body.contains("ruum_gateway_error")
                && !body.contains("RATE_LIMIT")
            {
                return false;
            }
        }
        true
    }
}

struct RuumCloudProbeHooks {
    client: Arc<CloudClient>,
    pre_is_paid: bool,
    locale: Locale,
}

#[async_trait::async_trait]
impl ApiProbeHooks for RuumCloudProbeHooks {
    async fn discover_models(
        &self,
        _ctx: &ApiCallContext<'_>,
    ) -> Option<Result<Vec<DiscoveredModel>, AiError>> {
        let client = Arc::clone(&self.client);
        let locale = self.locale;
        let res =
            tokio::task::spawn_blocking(move || client.fetch_virtual_models())
                .await;
        Some(match res {
            Ok(Ok(models)) => Ok(models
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
                .collect()),
            Ok(Err(err)) => Err(cloud_api_err_to_ai_error(&err, locale)),
            Err(err) => Err(AiError::Runtime(format!(
                "cloud model discovery task failed: {err}"
            ))),
        })
    }

    async fn probe_model(
        &self,
        _ctx: &ApiCallContext<'_>,
        model: &str,
    ) -> Option<Result<ModelSpeedResult, AiError>> {
        let client = Arc::clone(&self.client);
        let locale = self.locale;
        let requested = model.trim().to_owned();
        let outcome = tokio::task::spawn_blocking(move || {
            let chosen = if requested.is_empty()
                || requested.eq_ignore_ascii_case(CLOUD_AUTO_MODEL_ID)
            {
                let models = client.fetch_virtual_models()?;
                select_best_available_model(&models, None)
                    .map(|m| m.id.clone())
                    .ok_or_else(|| {
                        CloudApiError::new(
                            Some(403),
                            Some("INFERENCE_MODEL_NOT_ALLOWED"),
                            "No available Ruum Cloud models for benchmark.",
                            None,
                        )
                    })?
            } else {
                requested
            };
            match client.probe_virtual_model(&chosen) {
                Ok(probe) => Ok(Some(ModelSpeedResult {
                    model: probe.model,
                    elapsed_ms: probe.ttft_ms,
                    ttft_ms: Some(probe.ttft_ms),
                    ok: probe.ok,
                    budget_exhausted: probe.budget_exhausted,
                    detail: probe
                        .detail
                        .or(probe.message)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| {
                            format!("OK ({} ms)", probe.ttft_ms)
                        }),
                })),
                Err(err) if err.http_status == Some(404) => {
                    // Only paid plans may fall back to `/v1/chat/completions`
                    // when an older gateway lacks `/v1/models/probe`; trial
                    // quota must stay intact.
                    let is_paid = client
                        .fetch_entitlement(false)
                        .is_ok_and(|ent| ent.is_paid);
                    if is_paid { Ok(None) } else { Err(err) }
                }
                Err(err) => Err(err),
            }
        })
        .await;

        match outcome {
            Ok(Ok(Some(res))) => Some(Ok(res)),
            Ok(Ok(None)) => None,
            Ok(Err(err)) => Some(Err(cloud_api_err_to_ai_error(&err, locale))),
            Err(err) => Some(Err(AiError::Runtime(format!(
                "cloud model probe task failed: {err}"
            )))),
        }
    }

    async fn after_run(&self, outcome: &Result<TaskResult, AiError>) {
        let client = Arc::clone(&self.client);
        let pre_is_paid = self.pre_is_paid;
        let succeeded = outcome.is_ok();
        let (is_402, error_code) = match outcome {
            Err(AiError::Http { status, message }) => {
                let (code, _, _) = parse_embedded_cloud_error(message);
                (*status == Some(402), code)
            }
            Err(AiError::Unauthorized { message, .. }) => {
                let (code, _, _) = parse_embedded_cloud_error(message);
                (false, code)
            }
            Ok(_) | Err(_) => (false, None),
        };
        let _ = tokio::task::spawn_blocking(move || {
            sync_cloud_state_after_inference(
                &client,
                pre_is_paid,
                succeeded,
                is_402,
                error_code.as_deref(),
            );
        })
        .await;
    }
}

/// Register the `"ruum-cloud"` [`ApiPreset`] in an `ai-dock` registry builder.
pub(super) fn register_ruum_cloud_preset(
    builder: AiRegistryBuilder,
    client: Arc<CloudClient>,
    task: CloudTaskKind,
    event_key: Option<String>,
    pre_is_paid: bool,
    locale: Locale,
) -> Result<AiRegistryBuilder, String> {
    let base = client
        .resolved_base_url()
        .map_err(|e| format_cloud_api_err(&e, locale))?;
    // `ai-dock` appends `/chat/completions` to OpenAi preset base URLs directly
    // without inserting `/v1`, so normalize the cloud gateway onto `/v1`.
    let api_v1_base = format!("{}/v1", base.trim_end_matches('/'));
    let preset =
        ApiPreset::new("ruum-cloud", "Ruum Cloud", DockApiProtocol::OpenAi)
            .with_base_url(api_v1_base)
            .with_allow_insecure_http(true)
            .with_locked_endpoint(true)
            .with_requires_api_key(false)
            .with_auth(Arc::new(RuumCloudAuth {
                client: Arc::clone(&client),
                locale,
            }))
            .with_request_hook(Arc::new(RuumCloudRequestHook {
                task,
                event_key,
            }))
            .with_probe_hooks(Arc::new(RuumCloudProbeHooks {
                client,
                pre_is_paid,
                locale,
            }));
    Ok(builder.register_api_preset(preset))
}
