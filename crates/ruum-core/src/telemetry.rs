//! Sanitized Sentry telemetry via the `ruum-server` Sentry tunnel.
//!
//! Disabled by default (zero network requests, zero background threads) unless
//! `RUUM_SENTRY_DSN` is explicitly provided at runtime or build time. All
//! outgoing events pass through mandatory PII/secret redaction and expected
//! noise filtering (`AI_CANCELLED_SENTINEL`, HTTP 401/402), and are delivered
//! as uncompressed UTF-8 envelopes whose line-1 JSON header includes `"dsn"`
//! for `ruum-server` `/v1/sentry-tunnel` validation.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use sentry::protocol::{Context, Event, Frame, Level, Stacktrace, Value};
use sentry::{
    ClientInitGuard, ClientOptions, Envelope, Transport, TransportFactory,
    TransportOptions,
};
use ureq::Agent;

use crate::ai::is_ai_cancelled_error;
use crate::ai::proposal::ProposalParseDiagnostics;

/// Runtime (and optional compile-time) environment variable providing the
/// Sentry DSN. Unset or empty disables telemetry completely.
pub const ENV_SENTRY_DSN: &str = "RUUM_SENTRY_DSN";

/// Optional override for the Sentry tunnel endpoint.
pub const ENV_SENTRY_TUNNEL_URL: &str = "RUUM_SENTRY_TUNNEL_URL";

/// Optional environment tag (e.g. `production`, `development`).
pub const ENV_SENTRY_ENV: &str = "RUUM_SENTRY_ENV";

/// Default `ruum-server` Sentry tunnel endpoint (`JSO-411`).
pub const DEFAULT_SENTRY_TUNNEL_URL: &str =
    "https://ruum-api.jsonlee12138.com/v1/sentry-tunnel";

/// Maximum raw envelope size accepted by `ruum-server` `/v1/sentry-tunnel`
/// (`256 KiB`).
pub const MAX_TUNNEL_BODY_BYTES: usize = 256 * 1024;

const TUNNEL_TIMEOUT: Duration = Duration::from_secs(10);
const TRANSPORT_QUEUE_CAPACITY: usize = 32;
const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const REDACTED: &str = "<REDACTED>";

/// Runtime configuration for sanitized Sentry telemetry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TelemetryConfig {
    /// Sentry DSN; `None` disables Sentry with zero network activity.
    pub dsn: Option<String>,
    /// Tunnel endpoint receiving raw uncompressed Sentry envelopes.
    pub tunnel_url: String,
    /// Optional Sentry environment name.
    pub environment: Option<String>,
}

impl TelemetryConfig {
    /// Resolve configuration from runtime environment variables with optional
    /// build-time `option_env!` fallbacks. Never hardcodes any DSN or secret.
    #[must_use]
    pub fn from_env() -> Self {
        let dsn =
            read_non_empty_env(ENV_SENTRY_DSN, option_env!("RUUM_SENTRY_DSN"));
        let tunnel_url = read_non_empty_env(
            ENV_SENTRY_TUNNEL_URL,
            option_env!("RUUM_SENTRY_TUNNEL_URL"),
        )
        .unwrap_or_else(|| DEFAULT_SENTRY_TUNNEL_URL.to_owned());
        let environment =
            read_non_empty_env(ENV_SENTRY_ENV, option_env!("RUUM_SENTRY_ENV"));
        Self {
            dsn,
            tunnel_url,
            environment,
        }
    }
}

fn read_non_empty_env(
    key: &str,
    compile_time_default: Option<&'static str>,
) -> Option<String> {
    if let Ok(val) = std::env::var(key) {
        let trimmed = val.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    compile_time_default
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Process-lifetime guard holding the active Sentry client (if configured).
pub struct TelemetryGuard {
    guard: Option<ClientInitGuard>,
}

impl fmt::Debug for TelemetryGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelemetryGuard")
            .field("enabled", &self.is_enabled())
            .finish()
    }
}

impl TelemetryGuard {
    /// Returns `true` when Sentry was initialized with a valid DSN.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.guard.as_ref().is_some_and(ClientInitGuard::is_enabled)
    }

    /// Flush queued envelopes up to `timeout`.
    pub fn flush(&self, timeout: Duration) -> bool {
        self.guard
            .as_ref()
            .is_none_or(|guard| guard.flush(Some(timeout)))
    }
}

/// Initialize sanitized Sentry telemetry from the process environment.
///
/// When `RUUM_SENTRY_DSN` is unset or empty, this is a pure no-op that spawns
/// no threads and makes zero network requests.
#[must_use]
pub fn init_telemetry() -> TelemetryGuard {
    init_telemetry_with_config(&TelemetryConfig::from_env())
}

/// Initialize sanitized Sentry telemetry with an explicit [`TelemetryConfig`].
#[must_use]
pub fn init_telemetry_with_config(cfg: &TelemetryConfig) -> TelemetryGuard {
    let Some(raw_dsn) =
        cfg.dsn.as_deref().map(str::trim).filter(|s| !s.is_empty())
    else {
        return TelemetryGuard { guard: None };
    };
    if raw_dsn.parse::<sentry::types::Dsn>().is_err() {
        return TelemetryGuard { guard: None };
    }

    let mut options = ClientOptions::new()
        .dsn(raw_dsn)
        .release(format!("ruum@{}", env!("CARGO_PKG_VERSION")))
        .send_default_pii(false)
        .traces_sample_rate(0.0)
        .shutdown_timeout(DEFAULT_SHUTDOWN_TIMEOUT)
        .transport(TunnelTransportFactory::new(cfg.tunnel_url.clone()))
        .before_send(before_send_filter_and_redact);
    if let Some(ref env_name) = cfg.environment {
        options = options.environment(env_name.clone());
    }

    let guard = sentry::init(options);
    TelemetryGuard { guard: Some(guard) }
}

/// Structured context attached when capturing an AI proposal parse failure.
#[derive(Clone, Debug)]
pub struct AiParseFailureContext<'a> {
    pub provider: &'a str,
    pub api_protocol: Option<&'a str>,
    pub model: &'a str,
    pub finish_reason: Option<&'a str>,
    pub tool_calls_made: usize,
    pub diagnostics: &'a ProposalParseDiagnostics,
}

/// Capture an AI proposal parse failure with safe metadata and a redacted
/// error-centered snippet. Pure no-op when Sentry is not initialized.
pub fn capture_ai_proposal_parse_failure(ctx: &AiParseFailureContext<'_>) {
    let redacted_msg = redact_pii_text(&ctx.diagnostics.message);
    let redacted_snippet = redact_pii_text(&ctx.diagnostics.snippet);
    let redacted_model = redact_pii_text(ctx.model);
    let finish_reason = ctx.finish_reason.unwrap_or("none");

    let mut tags = BTreeMap::new();
    tags.insert("provider".to_owned(), ctx.provider.to_owned());
    if let Some(proto) = ctx.api_protocol {
        tags.insert("api_protocol".to_owned(), proto.to_owned());
    }
    tags.insert("model".to_owned(), redacted_model);
    tags.insert("finish_reason".to_owned(), finish_reason.to_owned());
    tags.insert(
        "parse_stage".to_owned(),
        ctx.diagnostics.parse_stage.to_owned(),
    );
    if let Some(kind) = ctx.diagnostics.serde_error_kind {
        tags.insert("serde_error_kind".to_owned(), kind.to_owned());
    }
    tags.insert(
        "has_unescaped_win_backslash".to_owned(),
        ctx.diagnostics.has_unescaped_win_backslash.to_string(),
    );

    let mut extra = BTreeMap::new();
    extra.insert(
        "tool_calls_made".to_owned(),
        Value::from(ctx.tool_calls_made),
    );
    extra.insert(
        "output_len".to_owned(),
        Value::from(ctx.diagnostics.output_len),
    );
    if let Some(line) = ctx.diagnostics.line {
        extra.insert("line".to_owned(), Value::from(line));
    }
    if let Some(col) = ctx.diagnostics.column {
        extra.insert("column".to_owned(), Value::from(col));
    }
    extra.insert("snippet".to_owned(), Value::String(redacted_snippet));

    let event = Event {
        level: Level::Error,
        message: Some(format!("AI proposal parse failed: {redacted_msg}")),
        tags,
        extra,
        ..Default::default()
    };
    let _ = sentry::capture_event(event);
}

enum TransportCommand {
    Send(Vec<u8>),
    Flush(mpsc::Sender<()>),
}

struct TunnelTransportFactory {
    tunnel_url: String,
}

impl TunnelTransportFactory {
    const fn new(tunnel_url: String) -> Self {
        Self { tunnel_url }
    }
}

impl TransportFactory for TunnelTransportFactory {
    fn create_transport_with_options(
        &self,
        options: TransportOptions,
    ) -> Arc<dyn Transport> {
        Arc::new(TunnelTransport::new(
            self.tunnel_url.clone(),
            options.dsn,
            options.user_agent.into_owned(),
        ))
    }
}

/// Non-blocking Sentry transport posting raw uncompressed UTF-8 envelopes to
/// the configured `ruum-server` `/v1/sentry-tunnel` URL.
struct TunnelTransport {
    dsn: sentry::types::Dsn,
    tx: Mutex<Option<SyncSender<TransportCommand>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl TunnelTransport {
    fn new(
        tunnel_url: String,
        dsn: sentry::types::Dsn,
        user_agent: String,
    ) -> Self {
        let (tx, rx) =
            mpsc::sync_channel::<TransportCommand>(TRANSPORT_QUEUE_CAPACITY);
        let worker = std::thread::Builder::new()
            .name("ruum-sentry-tunnel".to_owned())
            .spawn(move || {
                let agent_config = Agent::config_builder()
                    .timeout_global(Some(TUNNEL_TIMEOUT))
                    .user_agent(user_agent)
                    .http_status_as_error(false)
                    .build();
                let agent = Agent::new_with_config(agent_config);
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        TransportCommand::Send(body) => {
                            let _ = agent
                                .post(&tunnel_url)
                                .header(
                                    "Content-Type",
                                    "application/x-sentry-envelope",
                                )
                                .send(&body[..]);
                        }
                        TransportCommand::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            })
            .ok();

        Self {
            dsn,
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(worker),
        }
    }

    fn serialize_envelope_for_tunnel(
        &self,
        envelope: Envelope,
    ) -> Option<Vec<u8>> {
        // `sentry-core` omits `dsn` from envelope headers by default because
        // direct transports authenticate via `X-Sentry-Auth`. The `ruum-server`
        // tunnel validates `"dsn"` on line 1 of the uncompressed UTF-8 body.
        let headers = envelope
            .headers()
            .clone()
            .with_dsn(self.dsn.clone())
            .with_sent_at(SystemTime::now());
        let envelope = envelope.with_headers(headers);
        let mut body = Vec::new();
        envelope.to_writer(&mut body).ok()?;
        if body.is_empty() || body.len() > MAX_TUNNEL_BODY_BYTES {
            return None;
        }
        Some(body)
    }
}

impl Transport for TunnelTransport {
    fn send_envelope(&self, envelope: Envelope) {
        let Some(body) = self.serialize_envelope_for_tunnel(envelope) else {
            return;
        };
        if let Ok(guard) = self.tx.lock()
            && let Some(ref sender) = *guard
        {
            // Non-blocking enqueue so UI/worker threads never stall on telemetry.
            let _ = sender.try_send(TransportCommand::Send(body));
        }
    }

    fn flush(&self, timeout: Duration) -> bool {
        let (ack_tx, ack_rx) = mpsc::channel();
        let sent = if let Ok(guard) = self.tx.lock() {
            guard.as_ref().is_some_and(|sender| {
                sender.send(TransportCommand::Flush(ack_tx)).is_ok()
            })
        } else {
            false
        };
        if !sent {
            return true;
        }
        ack_rx.recv_timeout(timeout).is_ok()
    }

    fn shutdown(&self, timeout: Duration) -> bool {
        let flushed = self.flush(timeout);
        if let Ok(mut guard) = self.tx.lock() {
            let _ = guard.take();
        }
        if let Ok(mut worker_guard) = self.worker.lock()
            && let Some(handle) = worker_guard.take()
            && flushed
        {
            let _ = handle.join();
        }
        flushed
    }
}

/// Filter expected non-actionable noise (cancelled runs, HTTP 401/402) and
/// redact all user paths, API keys, bearer tokens, and URL credentials.
pub fn before_send_filter_and_redact(
    mut event: Event<'static>,
) -> Option<Event<'static>> {
    if is_expected_noise_event(&event) {
        return None;
    }
    redact_event(&mut event);
    Some(event)
}

fn is_expected_noise_text(text: &str) -> bool {
    const EXPECTED_HTTP_401_402: [&str; 14] = [
        "http 401",
        "http/1.1 401",
        "status 401",
        "status: 401",
        "status code 401",
        "401 unauthorized",
        "auth_token_expired",
        "http 402",
        "http/1.1 402",
        "status 402",
        "status: 402",
        "status code 402",
        "402 payment required",
        "quota_exceeded",
    ];
    if is_ai_cancelled_error(text) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    EXPECTED_HTTP_401_402
        .iter()
        .any(|needle| lower.contains(needle))
}

fn is_expected_noise_event(event: &Event<'_>) -> bool {
    if let Some(status) = event.tags.get("http.status_code")
        && matches!(status.trim(), "401" | "402")
    {
        return true;
    }
    if let Some(ref msg) = event.message
        && is_expected_noise_text(msg)
    {
        return true;
    }
    if let Some(ref log) = event.logentry
        && is_expected_noise_text(&log.message)
    {
        return true;
    }
    for exc in &event.exception.values {
        if let Some(ref val) = exc.value
            && is_expected_noise_text(val)
        {
            return true;
        }
    }
    false
}

fn redact_event(event: &mut Event<'static>) {
    if let Some(ref mut msg) = event.message {
        *msg = redact_pii_text(msg);
    }
    if let Some(ref mut log) = event.logentry {
        log.message = redact_pii_text(&log.message);
        for param in &mut log.params {
            redact_json_value(param);
        }
    }
    if let Some(ref mut culprit) = event.culprit {
        *culprit = redact_pii_text(culprit);
    }
    if let Some(ref mut tx) = event.transaction {
        *tx = redact_pii_text(tx);
    }
    // Strip desktop hostnames (which frequently contain the user's name).
    event.server_name = None;
    for exc in &mut event.exception.values {
        exc.ty = redact_pii_text(&exc.ty);
        if let Some(ref mut val) = exc.value {
            *val = redact_pii_text(val);
        }
        if let Some(ref mut st) = exc.stacktrace {
            redact_stacktrace(st);
        }
    }
    if let Some(ref mut st) = event.stacktrace {
        redact_stacktrace(st);
    }
    for crumb in &mut event.breadcrumbs.values {
        if let Some(ref mut msg) = crumb.message {
            *msg = redact_pii_text(msg);
        }
        for val in crumb.data.values_mut() {
            redact_json_value(val);
        }
    }
    for val in event.extra.values_mut() {
        redact_json_value(val);
    }
    for val in event.tags.values_mut() {
        *val = redact_pii_text(val);
    }
    for ctx in event.contexts.values_mut() {
        redact_context(ctx);
    }
    if let Some(ref mut req) = event.request {
        if let Some(ref mut url) = req.url
            && let Ok(parsed) = redact_pii_text(url.as_str()).parse()
        {
            *url = parsed;
        }
        if let Some(ref mut qs) = req.query_string {
            *qs = redact_pii_text(qs);
        }
        if let Some(ref mut data) = req.data {
            *data = redact_pii_text(data);
        }
        for val in req.headers.values_mut() {
            *val = redact_pii_text(val);
        }
    }
}

fn redact_stacktrace(st: &mut Stacktrace) {
    for frame in &mut st.frames {
        redact_frame(frame);
    }
}

fn redact_frame(frame: &mut Frame) {
    if let Some(ref mut filename) = frame.filename {
        *filename = redact_pii_text(filename);
    }
    if let Some(ref mut abs_path) = frame.abs_path {
        *abs_path = redact_pii_text(abs_path);
    }
    if let Some(ref mut line) = frame.context_line {
        *line = redact_pii_text(line);
    }
    for line in &mut frame.pre_context {
        *line = redact_pii_text(line);
    }
    for line in &mut frame.post_context {
        *line = redact_pii_text(line);
    }
    for val in frame.vars.values_mut() {
        redact_json_value(val);
    }
}

fn redact_context(ctx: &mut Context) {
    if let Context::Other(map) = ctx {
        for val in map.values_mut() {
            redact_json_value(val);
        }
    }
}

fn redact_json_value(val: &mut Value) {
    match val {
        Value::String(s) => *s = redact_pii_text(s),
        Value::Array(items) => {
            for item in items {
                redact_json_value(item);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                redact_json_value(v);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Redact Windows/macOS/Linux user directory names, `sk-*` keys, `Bearer`
/// tokens, URL embedded credentials, and sensitive query/KV parameters.
#[must_use]
pub fn redact_pii_text(input: &str) -> String {
    let step1 = redact_windows_user_paths(input);
    let step2 = redact_unix_user_paths(&step1);
    let step3 = redact_url_credentials(&step2);
    let step4 = redact_bearer_tokens(&step3);
    let step5 = redact_sk_tokens(&step4);
    redact_sensitive_kv_params(&step5)
}

const fn is_path_segment_hard_stop(ch: char) -> bool {
    matches!(
        ch,
        '"' | '\''
            | '`'
            | '\r'
            | '\n'
            | '\t'
            | '}'
            | ']'
            | ','
            | ';'
            | ')'
            | '>'
    )
}

/// Compute the byte length of the username component immediately following
/// `Users\` / `Users/` / `home/`. Supports Unicode/CJK usernames and spaces
/// when a trailing path separator follows before any structural terminator.
fn username_span_len(rest: &str, sep_chars: &[char]) -> usize {
    let mut first_sep: Option<usize> = None;
    let mut first_ws: Option<usize> = None;
    let mut hard_stop: Option<usize> = None;

    for (idx, ch) in rest.char_indices() {
        if sep_chars.contains(&ch) {
            first_sep = Some(idx);
            break;
        }
        if is_path_segment_hard_stop(ch) {
            hard_stop = Some(idx);
            break;
        }
        if ch == ' ' && first_ws.is_none() {
            first_ws = Some(idx);
        }
    }

    if let Some(sep_idx) = first_sep {
        sep_idx
    } else if let Some(ws_idx) = first_ws {
        ws_idx
    } else {
        hard_stop.unwrap_or(rest.len())
    }
}

fn redact_windows_user_paths(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0_usize;

    while i < input.len() {
        if i + 9 <= bytes.len()
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
        {
            let rest_after_colon = &input[i + 2..];
            let sep = if rest_after_colon.starts_with(r"\\") {
                Some(r"\\")
            } else if rest_after_colon.starts_with('\\') {
                Some(r"\")
            } else if rest_after_colon.starts_with('/') {
                Some("/")
            } else {
                None
            };
            if let Some(sep_str) = sep {
                let after_sep1 = &rest_after_colon[sep_str.len()..];
                if after_sep1.len() >= 5 + sep_str.len()
                    && after_sep1
                        .get(..5)
                        .is_some_and(|s| s.eq_ignore_ascii_case("users"))
                    && after_sep1[5..].starts_with(sep_str)
                {
                    let prefix_len = 2 + sep_str.len() + 5 + sep_str.len();
                    let after_users = &input[i + prefix_len..];
                    if after_users.starts_with(REDACTED) {
                        out.push_str(&input[i..i + prefix_len]);
                        out.push_str(REDACTED);
                        i += prefix_len + REDACTED.len();
                        continue;
                    }
                    let uname_len =
                        username_span_len(after_users, &['\\', '/']);
                    if uname_len > 0 {
                        out.push_str(&input[i..i + prefix_len]);
                        out.push_str(REDACTED);
                        i += prefix_len + uname_len;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_unix_user_paths(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0_usize;

    while i < input.len() {
        let prev_is_colon = i > 0 && input.as_bytes()[i - 1] == b':';
        if !prev_is_colon {
            let matched_prefix = if input[i..].starts_with("/Users/") {
                Some("/Users/")
            } else if input[i..].starts_with("/home/") {
                Some("/home/")
            } else {
                None
            };
            if let Some(prefix) = matched_prefix {
                let after_prefix = &input[i + prefix.len()..];
                if after_prefix.starts_with(REDACTED) {
                    out.push_str(prefix);
                    out.push_str(REDACTED);
                    i += prefix.len() + REDACTED.len();
                    continue;
                }
                let uname_len = username_span_len(after_prefix, &['/']);
                if uname_len > 0 {
                    out.push_str(prefix);
                    out.push_str(REDACTED);
                    i += prefix.len() + uname_len;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_url_credentials(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(scheme_pos) = rest.find("://") {
        let authority_start = scheme_pos + 3;
        out.push_str(&rest[..authority_start]);
        rest = &rest[authority_start..];

        let authority_end = rest
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '/' | '?' | '#' | '"' | '\'' | ')' | ']' | '}'
                    )
            })
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str(REDACTED);
            out.push('@');
            out.push_str(&authority[at_pos + 1..]);
        } else {
            out.push_str(authority);
        }
        rest = &rest[authority_end..];
    }
    out.push_str(rest);
    out
}

const fn is_token_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(ch, '-' | '_' | '.' | '+' | '/' | '=')
}

fn redact_bearer_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0_usize;

    while i < input.len() {
        let boundary = i == 0
            || !input[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if boundary
            && input
                .get(i..i + 6)
                .is_some_and(|s| s.eq_ignore_ascii_case("bearer"))
        {
            let after_word = &input[i + 6..];
            let ws_len: usize = after_word
                .chars()
                .take_while(|c| matches!(c, ' ' | '\t'))
                .map(char::len_utf8)
                .sum();
            if ws_len > 0 {
                let after_ws = &after_word[ws_len..];
                let tok_len: usize = after_ws
                    .chars()
                    .take_while(|&c| is_token_char(c))
                    .map(char::len_utf8)
                    .sum();
                if tok_len > 0 {
                    out.push_str(&input[i..i + 6 + ws_len]);
                    out.push_str(REDACTED);
                    i += 6 + ws_len + tok_len;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_sk_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0_usize;

    while i < input.len() {
        let boundary = i == 0
            || !input[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if boundary && input[i..].starts_with("sk-") {
            let after_prefix = &input[i + 3..];
            let tok_len: usize = after_prefix
                .chars()
                .take_while(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '-' | '_')
                })
                .map(char::len_utf8)
                .sum();
            if tok_len >= 8 {
                out.push_str(REDACTED);
                i += 3 + tok_len;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

const fn is_param_value_stop(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '&' | '#' | '"' | '\'' | '`' | ')' | ']' | '}' | ',' | ';' | '>'
        )
}

fn redact_sensitive_kv_params(input: &str) -> String {
    const SENSITIVE_KEYS: [&str; 9] = [
        "authorization",
        "access_token",
        "auth_token",
        "api_key",
        "apikey",
        "password",
        "secret",
        "token",
        "key",
    ];

    let mut out = String::with_capacity(input.len());
    let mut i = 0_usize;

    while i < input.len() {
        let boundary = i == 0
            || !input[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if boundary {
            let mut matched = false;
            for key in SENSITIVE_KEYS {
                let end_key = i + key.len();
                if let Some(slice) = input.get(i..end_key)
                    && slice.eq_ignore_ascii_case(key)
                    && input.get(end_key..=end_key) == Some("=")
                {
                    let after_eq = &input[end_key + 1..];
                    if after_eq.starts_with(REDACTED) {
                        out.push_str(&input[i..=end_key]);
                        out.push_str(REDACTED);
                        i = end_key + 1 + REDACTED.len();
                        matched = true;
                        break;
                    }
                    let val_len: usize = after_eq
                        .chars()
                        .take_while(|&c| !is_param_value_stop(c))
                        .map(char::len_utf8)
                        .sum();
                    if val_len > 0 {
                        out.push_str(&input[i..=end_key]);
                        out.push_str(REDACTED);
                        i = end_key + 1 + val_len;
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use sentry::protocol::{Breadcrumb, Exception, Values};

    use super::*;

    #[test]
    fn disabled_when_dsn_unset_makes_zero_network_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let cfg = TelemetryConfig {
            dsn: None,
            tunnel_url: format!("http://{addr}/v1/sentry-tunnel"),
            environment: Some("test".to_owned()),
        };
        let guard = init_telemetry_with_config(&cfg);
        assert!(!guard.is_enabled());
        assert!(guard.flush(Duration::from_millis(50)));
        assert!(
            listener.accept().is_err(),
            "disabled telemetry must make zero network requests"
        );
    }

    #[test]
    fn tunnel_transport_posts_uncompressed_envelope_with_line1_dsn_and_handles_errors()
     {
        let dsn_str = "https://publickey123@o4512538023100416.ingest.us.sentry.io/4512538043088896";
        let parsed_dsn: sentry::types::Dsn = dsn_str.parse().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let received = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let recv_clone = Arc::clone(&received);
        let req_count = Arc::new(AtomicUsize::new(0));
        let count_clone = Arc::clone(&req_count);

        let server = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut raw = Vec::new();
                let mut buf = [0_u8; 4096];
                let mut header_end = None;
                let mut content_len = 0_usize;
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) =
                            raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim()
                                    .eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(he) = header_end
                        && raw.len() >= he + content_len
                    {
                        break;
                    }
                }
                let he = header_end.unwrap_or(raw.len());
                let headers = String::from_utf8_lossy(&raw[..he]).into_owned();
                let body = String::from_utf8_lossy(&raw[he..]).into_owned();
                recv_clone.lock().unwrap().push((headers, body));
                count_clone.fetch_add(1, Ordering::SeqCst);

                let status = if idx == 0 {
                    "200 OK"
                } else {
                    "500 Internal Server Error"
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let transport = TunnelTransport::new(
            format!("http://{addr}/v1/sentry-tunnel"),
            parsed_dsn,
            "ruum-test/0.1".to_owned(),
        );

        let ev1 = Event {
            message: Some("first tunnel event".to_owned()),
            ..Default::default()
        };
        transport.send_envelope(Envelope::from(ev1));

        // Second event gets HTTP 500 from mock tunnel and must never panic.
        let ev2 = Event {
            message: Some("second tunnel event".to_owned()),
            ..Default::default()
        };
        transport.send_envelope(Envelope::from(ev2));

        assert!(transport.shutdown(Duration::from_secs(5)));
        server.join().unwrap();

        assert_eq!(req_count.load(Ordering::SeqCst), 2);
        let (hdrs, body) = received.lock().unwrap()[0].clone();
        assert!(
            hdrs.starts_with("POST /v1/sentry-tunnel "),
            "unexpected request line: {hdrs}"
        );
        assert!(
            hdrs.to_ascii_lowercase()
                .contains("content-type: application/x-sentry-envelope"),
            "missing envelope content-type: {hdrs}"
        );
        assert!(
            !hdrs.to_ascii_lowercase().contains("content-encoding: gzip"),
            "envelope body must be uncompressed: {hdrs}"
        );

        let line1 = body.lines().next().expect("envelope line 1");
        let line1_json: serde_json::Value = serde_json::from_str(line1)
            .expect("line 1 must be valid UTF-8 JSON");
        let line1_dsn_str = line1_json
            .get("dsn")
            .and_then(serde_json::Value::as_str)
            .expect("line 1 envelope header must contain dsn");
        let parsed_line1_url = url::Url::parse(line1_dsn_str)
            .expect("line 1 dsn must be valid URL");
        assert_eq!(parsed_line1_url.scheme(), "https");
        assert_eq!(parsed_line1_url.username(), "publickey123");
        assert_eq!(
            parsed_line1_url.host_str(),
            Some("o4512538023100416.ingest.us.sentry.io")
        );
        assert_eq!(parsed_line1_url.path(), "/4512538043088896");
        assert!(body.contains("first tunnel event"));
    }

    #[test]
    fn capture_ai_proposal_parse_failure_sends_redacted_structured_event() {
        let dsn_str = "https://publickey123@o4512538023100416.ingest.us.sentry.io/4512538043088896";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let received_body = Arc::new(Mutex::new(String::new()));
        let body_clone = Arc::clone(&received_body);

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut raw = Vec::new();
            let mut buf = [0_u8; 4096];
            let mut header_end = None;
            let mut content_len = 0_usize;
            loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none()
                    && let Some(pos) =
                        raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&raw[..pos]);
                    for line in hdr.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(he) = header_end
                    && raw.len() >= he + content_len
                {
                    break;
                }
            }
            let he = header_end.unwrap_or(raw.len());
            *body_clone.lock().unwrap() =
                String::from_utf8_lossy(&raw[he..]).into_owned();
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            );
        });

        let options = ClientOptions::new()
            .dsn(dsn_str)
            .release(format!("ruum@{}", env!("CARGO_PKG_VERSION")))
            .send_default_pii(false)
            .traces_sample_rate(0.0)
            .transport(TunnelTransportFactory::new(format!(
                "http://{addr}/v1/sentry-tunnel"
            )))
            .before_send(before_send_filter_and_redact);
        let client = Arc::new(sentry::Client::from(options));
        let hub = Arc::new(sentry::Hub::new(
            Some(Arc::clone(&client)),
            Arc::new(sentry::Scope::default()),
        ));

        let diag = ProposalParseDiagnostics {
            parse_stage: "json_syntax",
            serde_error_kind: Some("syntax"),
            line: Some(4),
            column: Some(12),
            output_len: 512,
            has_unescaped_win_backslash: true,
            snippet: r#"{"path":"C:\Users\纾宜\AppData\Local\Temp","k":"sk-test1234567890abcdef"}"#
                .to_owned(),
            message: r"JSON syntax error at line 4 col 12: invalid escape | C:\Users\纾宜\Temp"
                .to_owned(),
        };

        sentry::Hub::run(hub, || {
            capture_ai_proposal_parse_failure(&AiParseFailureContext {
                provider: "direct_api",
                api_protocol: Some("openai"),
                model: "gpt-4o-mini",
                finish_reason: Some("stop"),
                tool_calls_made: 0,
                diagnostics: &diag,
            });
        });

        assert!(client.close(Some(Duration::from_secs(5))));
        server.join().unwrap();

        let body = received_body.lock().unwrap().clone();
        assert!(body.contains("direct_api"));
        assert!(body.contains("json_syntax"));
        assert!(body.contains("has_unescaped_win_backslash"));
        assert!(!body.contains("纾宜"), "username must be redacted: {body}");
        assert!(
            !body.contains("sk-test1234567890abcdef"),
            "sk token must be redacted: {body}"
        );
        assert!(body.contains("<REDACTED>"));
    }

    #[test]
    fn redact_pii_text_sanitizes_paths_secrets_and_url_credentials() {
        assert_eq!(
            redact_pii_text(r"C:\Users\纾宜\AppData\Local\Temp\node_modules"),
            r"C:\Users\<REDACTED>\AppData\Local\Temp\node_modules"
        );
        assert_eq!(
            redact_pii_text(r"C:\\Users\\纾宜\\AppData\\Local\\Temp"),
            r"C:\\Users\\<REDACTED>\\AppData\\Local\\Temp"
        );
        assert_eq!(
            redact_pii_text("C:/Users/纾宜/AppData/Local/Temp"),
            "C:/Users/<REDACTED>/AppData/Local/Temp"
        );
        assert_eq!(
            redact_pii_text(r"D:\Users\John Doe\Desktop\file.txt"),
            r"D:\Users\<REDACTED>\Desktop\file.txt"
        );
        assert_eq!(
            redact_pii_text("/Users/alice/Library/Caches/foo"),
            "/Users/<REDACTED>/Library/Caches/foo"
        );
        assert_eq!(
            redact_pii_text("/home/bob/.cache/pip"),
            "/home/<REDACTED>/.cache/pip"
        );
        assert_eq!(
            redact_pii_text(
                "auth failed sk-test1234567890abcdef and sk-ant-api03-abcdef123456"
            ),
            "auth failed <REDACTED> and <REDACTED>"
        );
        assert_eq!(
            redact_pii_text("header Bearer secret_tok_999 failed"),
            "header Bearer <REDACTED> failed"
        );
        assert_eq!(
            redact_pii_text(
                "https://alice:hunter2@proxy.example.com/v1?api_key=abc123&apikey=def456&token=tok789&key=k000&model=gpt-4"
            ),
            "https://<REDACTED>@proxy.example.com/v1?api_key=<REDACTED>&apikey=<REDACTED>&token=<REDACTED>&key=<REDACTED>&model=gpt-4"
        );

        // Redaction must be strictly idempotent across double passes
        // (capture construction + before_send).
        let sample = r"C:\Users\纾宜\AppData\Local\Temp /Users/alice/x /home/bob/y sk-test1234567890abcdef Bearer secret_tok_999 https://u:p@h.test/?api_key=k";
        let once = redact_pii_text(sample);
        let twice = redact_pii_text(&once);
        assert_eq!(once, twice, "redact_pii_text must be idempotent");
        assert!(!twice.contains("<REDACTED>>"));
    }

    #[test]
    fn before_send_redacts_all_fields_and_drops_expected_noise() {
        // 1. Expected noise must be dropped.
        for noisy in [
            crate::ai::AI_CANCELLED_SENTINEL,
            "model error: HTTP 401 Unauthorized",
            "cloud error: status 402 payment required",
            "upstream returned 402 Payment Required (quota_exceeded)",
        ] {
            let ev = Event {
                message: Some(noisy.to_owned()),
                ..Default::default()
            };
            assert!(
                before_send_filter_and_redact(ev).is_none(),
                "expected event to be dropped: {noisy}"
            );
        }

        // 2. Actionable error event is kept and redacted across every field.
        let mut tags = BTreeMap::new();
        tags.insert(
            "path_hint".to_owned(),
            r"C:\Users\纾宜\AppData\Local\Temp".to_owned(),
        );
        let mut extra = BTreeMap::new();
        extra.insert(
            "snippet".to_owned(),
            Value::String(
                r#"{"path":"C:\Users\纾宜\Temp","key":"sk-test1234567890abcdef"}"#
                    .to_owned(),
            ),
        );
        let mut ctx_map = BTreeMap::new();
        ctx_map.insert(
            "endpoint".to_owned(),
            Value::String(
                "https://u:p@api.example.com/v1?api_key=mysecret".to_owned(),
            ),
        );
        let mut contexts = BTreeMap::new();
        contexts.insert("ai".to_owned(), Context::Other(ctx_map));

        let mut crumb_data = BTreeMap::new();
        crumb_data.insert(
            "auth".to_owned(),
            Value::String("Bearer secret_tok_999".to_owned()),
        );
        let crumb = Breadcrumb {
            message: Some("read /Users/alice/secret".to_owned()),
            data: crumb_data,
            ..Default::default()
        };

        let exc = Exception {
            ty: "ParseError".to_owned(),
            value: Some(
                r"failed at C:\Users\纾宜\Temp with sk-proj-secret12345678"
                    .to_owned(),
            ),
            ..Default::default()
        };

        let ev = Event {
            message: Some(
                r"parse failed for C:\Users\纾宜\Temp Bearer secret_tok_999"
                    .to_owned(),
            ),
            tags,
            extra,
            contexts,
            breadcrumbs: Values::from(vec![crumb]),
            exception: Values::from(vec![exc]),
            ..Default::default()
        };

        let out = before_send_filter_and_redact(ev)
            .expect("actionable event must be kept");
        let serialized = serde_json::to_string(&out).unwrap();
        assert!(
            !serialized.contains("纾宜"),
            "CJK username leaked: {serialized}"
        );
        assert!(
            !serialized.contains("alice"),
            "macOS username leaked: {serialized}"
        );
        assert!(
            !serialized.contains("sk-test1234567890abcdef"),
            "sk key leaked: {serialized}"
        );
        assert!(
            !serialized.contains("sk-proj-secret12345678"),
            "sk-proj key leaked: {serialized}"
        );
        assert!(
            !serialized.contains("secret_tok_999"),
            "Bearer token leaked: {serialized}"
        );
        assert!(
            !serialized.contains("u:p@"),
            "URL creds leaked: {serialized}"
        );
        assert!(
            !serialized.contains("mysecret"),
            "api_key query leaked: {serialized}"
        );
        assert!(serialized.contains("<REDACTED>"));
    }
}
