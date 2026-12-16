//! Unified `SQLite` storage layer (`ruum.db`) for `ruum-core`.
//!
//! Owns `app_settings`, `ssh_profiles`, `webhook_config`, `ai_config`,
//! `ai_state`, and `update_settings` inside `<config_dir>/ruum/ruum.db` using
//! `WAL` journal mode and `busy_timeout = 5000`. Watchdog tables
//! (`watchdog_config` and `watchdog_state`) remain strictly owned by
//! [`ruum_watchdog::WatchdogConfigService`], exposed via [`StorageDb::watchdog`].

use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand_core::{OsRng, RngCore as _};
use rusqlite::{
    Connection, ErrorCode, OptionalExtension as _, Row, TransactionBehavior,
    params,
};
use ruum_watchdog::WatchdogConfigService;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::docker_adapter::DockerCleanTarget;
use crate::i18n::{
    MAX_AI_FAILURE_SUMMARY_CHARS, clean_ai_failure_reason, truncate_single_line,
};
use crate::watchdog_config::{
    AcpSessionModeSetting, AiCliProvider, AiRuntimeKind, ApiProtocol,
    CleanupProposal,
};

/// Default scan power preset.
pub const DEFAULT_POWER_PRESET: &str = "balanced";

/// Default treemap rendering depth.
pub const DEFAULT_DEPTH: u32 = 3;

/// Minimum treemap rendering depth.
pub const MIN_DEPTH: u32 = 1;

/// Maximum treemap rendering depth.
pub const MAX_DEPTH: u32 = 6;

/// Default SSH authorization lease duration in minutes.
pub const DEFAULT_SSH_SESSION_DURATION_MINUTES: u64 = 15;

/// Minimum SSH authorization lease duration in minutes.
pub const MIN_SSH_SESSION_DURATION_MINUTES: u64 = 1;

/// Default SSH TCP port.
pub const DEFAULT_SSH_PORT: u16 = 22;

/// Default webhook HTTP request timeout in seconds.
pub const DEFAULT_WEBHOOK_TIMEOUT_SECS: u64 = 10;

/// Minimum webhook HTTP request timeout in seconds.
pub const MIN_WEBHOOK_TIMEOUT_SECS: u64 = 1;

/// Canonical `id` used when migrating legacy single-row `webhook_config`.
pub const DEFAULT_WEBHOOK_ID: &str = "default";

/// Canonical `name` used when migrating legacy single-row `webhook_config`.
pub const DEFAULT_WEBHOOK_NAME: &str = "Default";

/// Default Ruum Cloud gateway base URL.
pub const DEFAULT_CLOUD_GATEWAY_BASE_URL: &str =
    "https://ruum-api.jsonlee12138.com";

static NEXT_PROFILE_SEQ: AtomicU64 = AtomicU64::new(1);

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS app_settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    power_preset TEXT NOT NULL DEFAULT 'balanced',
    default_depth INTEGER NOT NULL DEFAULT 3,
    apparent_size INTEGER NOT NULL DEFAULT 0,
    include_hidden INTEGER NOT NULL DEFAULT 1,
    follow_system_appearance INTEGER NOT NULL DEFAULT 1,
    theme_mode TEXT NOT NULL DEFAULT 'system',
    ssh_session_duration_minutes INTEGER NOT NULL DEFAULT 15,
    close_to_background INTEGER NOT NULL DEFAULT 1,
    launch_at_login INTEGER NOT NULL DEFAULT 0,
    tray_show_disk_space INTEGER NOT NULL DEFAULT 0,
    updated_at_secs INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS ssh_profiles (
    id TEXT PRIMARY KEY,
    alias TEXT NOT NULL UNIQUE,
    host TEXT NOT NULL,
    port INTEGER NOT NULL DEFAULT 22,
    username TEXT NOT NULL,
    auth_mode TEXT NOT NULL CHECK (auth_mode IN ('password', 'private_key')),
    default_path TEXT,
    last_total_bytes INTEGER,
    last_available_bytes INTEGER,
    last_scanned_secs INTEGER,
    pending_script_path TEXT,
    pending_script_items INTEGER,
    pending_reclaim_bytes INTEGER,
    pending_created_secs INTEGER,
    created_at_secs INTEGER NOT NULL,
    updated_at_secs INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS webhook_config (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enabled INTEGER NOT NULL DEFAULT 0,
    url TEXT NOT NULL DEFAULT '',
    headers_json TEXT NOT NULL DEFAULT '{}',
    timeout_secs INTEGER NOT NULL DEFAULT 10,
    updated_at_secs INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS webhook_endpoints (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    url TEXT NOT NULL,
    headers_json TEXT NOT NULL DEFAULT '{}',
    timeout_secs INTEGER NOT NULL DEFAULT 10,
    created_at_secs INTEGER NOT NULL,
    updated_at_secs INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS ai_config (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    auto_analyze_on_alert INTEGER NOT NULL DEFAULT 1,
    provider TEXT NOT NULL DEFAULT 'agy',
    custom_command TEXT NOT NULL DEFAULT '',
    extra_args TEXT NOT NULL DEFAULT '',
    model TEXT,
    api_protocol TEXT NOT NULL DEFAULT 'openai',
    api_base_url TEXT NOT NULL DEFAULT '',
    setup_completed INTEGER NOT NULL DEFAULT 0,
    updated_at_secs INTEGER NOT NULL DEFAULT 0,
    runtime_kind TEXT NOT NULL DEFAULT '',
    spec_id TEXT NOT NULL DEFAULT '',
    acp_session_mode TEXT NOT NULL DEFAULT 'one_shot'
);

CREATE TABLE IF NOT EXISTS cloud_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    gateway_base_url TEXT NOT NULL DEFAULT 'https://ruum-api.jsonlee12138.com',
    device_id TEXT,
    subject_id TEXT,
    access_token TEXT,
    token_expires_at_secs INTEGER NOT NULL DEFAULT 0,
    entitlement_json TEXT,
    models_json TEXT,
    selected_model_id TEXT,
    plans_json TEXT,
    plans_cached_at_secs INTEGER NOT NULL DEFAULT 0,
    install_salt TEXT,
    last_synced_at_secs INTEGER NOT NULL DEFAULT 0,
    updated_at_secs INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS ai_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_proposal_json TEXT,
    last_error TEXT,
    last_error_at_secs INTEGER,
    updated_at_secs INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS update_settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    auto_check INTEGER NOT NULL DEFAULT 1,
    channel TEXT NOT NULL DEFAULT 'stable' CHECK (channel IN ('stable', 'beta')),
    client_id TEXT NOT NULL DEFAULT '',
    send_client_id INTEGER NOT NULL DEFAULT 1,
    skipped_version TEXT,
    last_checked_at_secs INTEGER NOT NULL DEFAULT 0,
    updated_at_secs INTEGER NOT NULL DEFAULT 0
);
";

/// UI theme mode preference persisted in `app_settings`.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    /// All selectable modes in display order.
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    /// Canonical `SQLite` / CLI string key.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    /// Parse a persisted or CLI theme mode string.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "system" | "auto" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }
}

/// Application-wide user preferences persisted in `app_settings`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub power_preset: String,
    pub default_depth: u32,
    pub apparent_size: bool,
    pub include_hidden: bool,
    pub follow_system_appearance: bool,
    pub theme_mode: ThemeMode,
    pub ssh_session_duration_minutes: u64,
    pub close_to_background: bool,
    pub launch_at_login: bool,
    pub tray_show_disk_space: bool,
    pub updated_at_secs: u64,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            power_preset: DEFAULT_POWER_PRESET.to_owned(),
            default_depth: DEFAULT_DEPTH,
            apparent_size: false,
            include_hidden: true,
            follow_system_appearance: true,
            theme_mode: ThemeMode::System,
            ssh_session_duration_minutes: DEFAULT_SSH_SESSION_DURATION_MINUTES,
            close_to_background: true,
            launch_at_login: false,
            tray_show_disk_space: false,
            updated_at_secs: 0,
        }
    }
}

impl AppSettings {
    /// Normalize fields to valid bounds and defaults.
    #[must_use]
    pub fn normalized(&self) -> Self {
        let preset = self.power_preset.trim();
        let (theme_mode, follow_system_appearance) = match self.theme_mode {
            ThemeMode::Light => (ThemeMode::Light, false),
            ThemeMode::Dark => (ThemeMode::Dark, false),
            ThemeMode::System if !self.follow_system_appearance => {
                (ThemeMode::Dark, false)
            }
            ThemeMode::System => (ThemeMode::System, true),
        };
        Self {
            power_preset: if preset.is_empty() {
                DEFAULT_POWER_PRESET.to_owned()
            } else {
                preset.to_owned()
            },
            default_depth: self.default_depth.clamp(MIN_DEPTH, MAX_DEPTH),
            apparent_size: self.apparent_size,
            include_hidden: self.include_hidden,
            follow_system_appearance,
            theme_mode,
            ssh_session_duration_minutes: self
                .ssh_session_duration_minutes
                .max(MIN_SSH_SESSION_DURATION_MINUTES),
            close_to_background: self.close_to_background,
            launch_at_login: self.launch_at_login,
            tray_show_disk_space: self.tray_show_disk_space,
            updated_at_secs: self.updated_at_secs,
        }
    }
}

/// Authentication mechanism for a saved SSH profile.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    Password,
    #[default]
    PrivateKey,
}

impl AuthMode {
    /// Canonical `SQLite` representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::PrivateKey => "private_key",
        }
    }

    /// Parse from canonical `SQLite` representation.
    pub fn parse(raw: &str) -> io::Result<Self> {
        match raw.trim() {
            "password" => Ok(Self::Password),
            "private_key" => Ok(Self::PrivateKey),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown ssh auth_mode: `{other}`"),
            )),
        }
    }
}

/// Saved remote SSH server metadata (secrets live exclusively in keychain).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshProfile {
    pub id: String,
    pub alias: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth_mode: AuthMode,
    pub default_path: Option<String>,
    pub last_total_bytes: Option<u64>,
    pub last_available_bytes: Option<u64>,
    pub last_scanned_secs: Option<u64>,
    #[serde(default)]
    pub pending_script_path: Option<String>,
    #[serde(default)]
    pub pending_script_items: Option<u64>,
    #[serde(default)]
    pub pending_reclaim_bytes: Option<u64>,
    #[serde(default)]
    pub pending_created_secs: Option<u64>,
    pub created_at_secs: u64,
    pub updated_at_secs: u64,
}

impl SshProfile {
    /// Construct a new SSH profile with an auto-assigned `id` on insert.
    #[must_use]
    pub fn new(
        alias: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        username: impl Into<String>,
        auth_mode: AuthMode,
    ) -> Self {
        Self {
            id: String::new(),
            alias: alias.into(),
            host: host.into(),
            port,
            username: username.into(),
            auth_mode,
            default_path: None,
            last_total_bytes: None,
            last_available_bytes: None,
            last_scanned_secs: None,
            pending_script_path: None,
            pending_script_items: None,
            pending_reclaim_bytes: None,
            pending_created_secs: None,
            created_at_secs: 0,
            updated_at_secs: 0,
        }
    }
}

/// Generic HTTP webhook alert configuration persisted in `webhook_config`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebhookConfig {
    pub enabled: bool,
    pub url: String,
    pub headers_json: String,
    pub timeout_secs: u64,
    pub updated_at_secs: u64,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: String::new(),
            headers_json: "{}".to_owned(),
            timeout_secs: DEFAULT_WEBHOOK_TIMEOUT_SECS,
            updated_at_secs: 0,
        }
    }
}

fn validate_webhook_url(raw: &str, allow_empty: bool) -> io::Result<String> {
    let url = raw.trim().to_owned();
    if url.is_empty() {
        if allow_empty {
            return Ok(url);
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "webhook url must not be empty",
        ));
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "webhook url must not contain whitespace or control chars",
        ));
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "webhook url must start with http:// or https://",
        ));
    }
    Ok(url)
}

fn validate_webhook_name(raw: &str) -> io::Result<String> {
    let name = raw.trim().to_owned();
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "webhook name must be non-empty and free of control chars",
        ));
    }
    Ok(name)
}

impl WebhookConfig {
    /// Validate and parse `headers_json` into a deterministic header map.
    pub fn parsed_headers(&self) -> io::Result<BTreeMap<String, String>> {
        parse_headers_json(&self.headers_json)
    }

    /// Validate fields and normalize bounds.
    pub fn validated(&self) -> io::Result<Self> {
        let _ = parse_headers_json(&self.headers_json)?;
        let url = validate_webhook_url(&self.url, true)?;
        Ok(Self {
            enabled: self.enabled,
            url,
            headers_json: self.headers_json.trim().to_owned(),
            timeout_secs: self.timeout_secs.max(MIN_WEBHOOK_TIMEOUT_SECS),
            updated_at_secs: self.updated_at_secs,
        })
    }
}

/// Named HTTP webhook endpoint persisted in `webhook_endpoints`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebhookEndpoint {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub url: String,
    pub headers_json: String,
    pub timeout_secs: u64,
    pub created_at_secs: u64,
    pub updated_at_secs: u64,
}

impl Default for WebhookEndpoint {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            enabled: true,
            url: String::new(),
            headers_json: "{}".to_owned(),
            timeout_secs: DEFAULT_WEBHOOK_TIMEOUT_SECS,
            created_at_secs: 0,
            updated_at_secs: 0,
        }
    }
}

impl WebhookEndpoint {
    /// Construct a new enabled webhook endpoint with an auto-assigned `id` on
    /// insert.
    #[must_use]
    pub fn new(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            url: url.into(),
            ..Self::default()
        }
    }

    /// Validate and parse `headers_json` into a deterministic header map.
    pub fn parsed_headers(&self) -> io::Result<BTreeMap<String, String>> {
        parse_headers_json(&self.headers_json)
    }

    /// Validate fields and normalize bounds.
    pub fn validated(&self) -> io::Result<Self> {
        let name = validate_webhook_name(&self.name)?;
        let _ = parse_headers_json(&self.headers_json)?;
        let url = validate_webhook_url(&self.url, false)?;
        Ok(Self {
            id: self.id.trim().to_owned(),
            name,
            enabled: self.enabled,
            url,
            headers_json: self.headers_json.trim().to_owned(),
            timeout_secs: self.timeout_secs.max(MIN_WEBHOOK_TIMEOUT_SECS),
            created_at_secs: self.created_at_secs,
            updated_at_secs: self.updated_at_secs,
        })
    }
}

/// Validate a JSON object string representing HTTP headers.
pub fn parse_headers_json(raw: &str) -> io::Result<BTreeMap<String, String>> {
    let parsed: serde_json::Value =
        serde_json::from_str(raw.trim()).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid webhook headers_json: {e}"),
            )
        })?;
    let obj = parsed.as_object().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "webhook headers_json must be a JSON object",
        )
    })?;
    let mut headers = BTreeMap::new();
    for (name, value) in obj {
        if !is_valid_header_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid HTTP header name in headers_json: `{name}`"),
            ));
        }
        let val_str = value.as_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("header `{name}` value must be a JSON string"),
            )
        })?;
        if val_str.chars().any(|c| c == '\r' || c == '\n' || c == '\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("header `{name}` value contains forbidden characters"),
            ));
        }
        headers.insert(name.clone(), val_str.to_owned());
    }
    Ok(headers)
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Independent AI analysis configuration persisted in `ai_config`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    pub auto_analyze_on_alert: bool,
    pub provider: AiCliProvider,
    pub custom_command: String,
    pub extra_args: String,
    pub model: Option<String>,
    pub api_protocol: ApiProtocol,
    pub api_base_url: String,
    pub setup_completed: bool,
    pub updated_at_secs: u64,
    /// Optional explicit runtime family (`adk`, `cli`, `acp`). When `None`,
    /// inferred from legacy `provider` for seamless migration.
    pub runtime_kind: Option<AiRuntimeKind>,
    /// Canonical `ai-dock` preset/CLI/ACP spec identifier (e.g. `"claude"`,
    /// `"workbuddy"`, `"deepseek"`). Empty string derives from `provider` /
    /// `api_protocol`.
    pub spec_id: String,
    /// ACP session reuse strategy when running an ACP agent.
    pub acp_session_mode: AcpSessionModeSetting,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            auto_analyze_on_alert: true,
            provider: AiCliProvider::Agy,
            custom_command: String::new(),
            extra_args: String::new(),
            model: None,
            api_protocol: ApiProtocol::OpenAi,
            api_base_url: String::new(),
            setup_completed: false,
            updated_at_secs: 0,
            runtime_kind: None,
            spec_id: String::new(),
            acp_session_mode: AcpSessionModeSetting::OneShot,
        }
    }
}

impl AiConfig {
    /// Normalize optional model and string fields.
    #[must_use]
    pub fn normalized(&self) -> Self {
        let model = self
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        Self {
            auto_analyze_on_alert: self.auto_analyze_on_alert,
            provider: self.provider,
            custom_command: self.custom_command.trim().to_owned(),
            extra_args: self.extra_args.trim().to_owned(),
            model,
            api_protocol: self.api_protocol,
            api_base_url: self.api_base_url.trim().to_owned(),
            setup_completed: self.setup_completed,
            updated_at_secs: self.updated_at_secs,
            runtime_kind: self.runtime_kind,
            spec_id: self.spec_id.trim().to_owned(),
            acp_session_mode: self.acp_session_mode,
        }
    }

    /// Resolve effective runtime family, falling back from `runtime_kind` to
    /// legacy `provider` when `None`.
    #[must_use]
    pub const fn effective_runtime_kind(&self) -> AiRuntimeKind {
        if let Some(kind) = self.runtime_kind {
            return kind;
        }
        match self.provider {
            AiCliProvider::RuumCloud | AiCliProvider::Api => AiRuntimeKind::Adk,
            AiCliProvider::Pi
            | AiCliProvider::Agy
            | AiCliProvider::Codex
            | AiCliProvider::Custom => AiRuntimeKind::Cli,
        }
    }

    /// Resolve effective `ai-dock` preset/spec identifier, falling back from
    /// explicit `spec_id` to legacy `provider` / `api_protocol`.
    #[must_use]
    pub fn effective_spec_id(&self) -> &str {
        let trimmed = self.spec_id.trim();
        if !trimmed.is_empty() {
            return trimmed;
        }
        match self.effective_runtime_kind() {
            AiRuntimeKind::Adk => match self.provider {
                AiCliProvider::RuumCloud => "ruum-cloud",
                _ => match self.api_protocol {
                    ApiProtocol::OpenAi => "openai",
                    ApiProtocol::Anthropic => "anthropic",
                    ApiProtocol::Gemini => "gemini",
                },
            },
            AiRuntimeKind::Cli => match self.provider {
                AiCliProvider::Pi => "pi",
                AiCliProvider::Codex => "codex",
                AiCliProvider::Custom => "custom",
                _ => "agy",
            },
            AiRuntimeKind::Acp => "agy",
        }
    }
}

/// Validate a Ruum Cloud gateway base URL, allowing only `https://` or
/// loopback `http://` (`127.0.0.1`, `localhost`, `[::1]`).
pub fn validate_cloud_base_url(raw: &str) -> io::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cloud gateway base URL must be non-empty without whitespace",
        ));
    }
    let parsed = url::Url::parse(trimmed).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid cloud gateway base URL: {e}"),
        )
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cloud gateway base URL must not contain embedded credentials",
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cloud gateway base URL must not contain query or fragment",
        ));
    }
    match parsed.scheme() {
        "https" => {
            if parsed.host().is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cloud gateway base URL must specify a host",
                ));
            }
        }
        "http" => {
            let is_loopback = match parsed.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                Some(url::Host::Domain(domain)) => {
                    domain.eq_ignore_ascii_case("localhost")
                }
                None => false,
            };
            if !is_loopback {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "plain http:// cloud gateway URL is restricted to loopback \
                     hosts (127.0.0.1, localhost, [::1])",
                ));
            }
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "unsupported cloud gateway scheme `{other}`; expected \
                     https or loopback http"
                ),
            ));
        }
    }
    Ok(trimmed.trim_end_matches('/').to_owned())
}

fn trim_non_empty(opt: Option<&str>) -> Option<String> {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Persistent Ruum Cloud device registration, token, entitlement, and model
/// cache stored in `cloud_state`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CloudState {
    pub gateway_base_url: String,
    pub device_id: Option<String>,
    pub subject_id: Option<String>,
    pub access_token: Option<String>,
    pub token_expires_at_secs: u64,
    pub entitlement_json: Option<String>,
    pub models_json: Option<String>,
    pub selected_model_id: Option<String>,
    pub plans_json: Option<String>,
    pub plans_cached_at_secs: u64,
    pub install_salt: Option<String>,
    pub last_synced_at_secs: u64,
    pub updated_at_secs: u64,
}

impl Default for CloudState {
    fn default() -> Self {
        Self {
            gateway_base_url: DEFAULT_CLOUD_GATEWAY_BASE_URL.to_owned(),
            device_id: None,
            subject_id: None,
            access_token: None,
            token_expires_at_secs: 0,
            entitlement_json: None,
            models_json: None,
            selected_model_id: None,
            plans_json: None,
            plans_cached_at_secs: 0,
            install_salt: None,
            last_synced_at_secs: 0,
            updated_at_secs: 0,
        }
    }
}

impl CloudState {
    /// Normalize gateway base URL and optional string fields.
    #[must_use]
    pub fn normalized(&self) -> Self {
        let base = self.gateway_base_url.trim().trim_end_matches('/');
        Self {
            gateway_base_url: if base.is_empty() {
                DEFAULT_CLOUD_GATEWAY_BASE_URL.to_owned()
            } else {
                base.to_owned()
            },
            device_id: trim_non_empty(self.device_id.as_deref()),
            subject_id: trim_non_empty(self.subject_id.as_deref()),
            access_token: trim_non_empty(self.access_token.as_deref()),
            token_expires_at_secs: self.token_expires_at_secs,
            entitlement_json: trim_non_empty(self.entitlement_json.as_deref()),
            models_json: trim_non_empty(self.models_json.as_deref()),
            selected_model_id: trim_non_empty(
                self.selected_model_id.as_deref(),
            ),
            plans_json: trim_non_empty(self.plans_json.as_deref()),
            plans_cached_at_secs: self.plans_cached_at_secs,
            install_salt: trim_non_empty(self.install_salt.as_deref()),
            last_synced_at_secs: self.last_synced_at_secs,
            updated_at_secs: self.updated_at_secs,
        }
    }
}

/// Persistent AI cleanup proposal state stored in `ai_state`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiState {
    pub last_proposal_json: Option<String>,
    pub last_error: Option<String>,
    pub last_error_at_secs: Option<u64>,
    pub updated_at_secs: u64,
}

impl AiState {
    /// Deserialize `last_proposal_json` into a [`CleanupProposal`], if present.
    pub fn parse_proposal(&self) -> io::Result<Option<CleanupProposal>> {
        let Some(raw) = self.last_proposal_json.as_deref() else {
            return Ok(None);
        };
        let proposal: CleanupProposal =
            serde_json::from_str(raw).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid last_proposal_json: {e}"),
                )
            })?;
        Ok(Some(proposal))
    }

    /// Construct an [`AiState`] from a structured [`CleanupProposal`].
    pub fn from_proposal(
        proposal: &CleanupProposal,
        updated_at_secs: u64,
    ) -> io::Result<Self> {
        let json = serde_json::to_string(proposal).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("failed to serialize cleanup proposal: {e}"),
            )
        })?;
        Ok(Self {
            last_proposal_json: Some(json),
            last_error: None,
            last_error_at_secs: None,
            updated_at_secs,
        })
    }

    /// Remove confirmed/cleaned paths and Docker targets from
    /// `last_proposal_json`, clearing `last_proposal_json` to `None` when
    /// neither filesystem items nor Docker targets remain.
    ///
    /// Returns the remaining proposal (`None` when absent or empty).
    pub fn prune_confirmed_targets(
        &mut self,
        removed_paths: &[PathBuf],
        removed_docker: &[DockerCleanTarget],
        now_secs: u64,
    ) -> io::Result<Option<CleanupProposal>> {
        let Some(mut proposal) = self.parse_proposal()? else {
            return Ok(None);
        };
        let pruned = proposal.prune_paths(removed_paths)
            + proposal.prune_docker_targets(removed_docker);
        if proposal.items.is_empty() && proposal.docker_targets.is_empty() {
            if self.last_proposal_json.is_some() {
                self.last_proposal_json = None;
                self.updated_at_secs = now_secs;
            }
            return Ok(None);
        }
        if pruned > 0 {
            let json = serde_json::to_string(&proposal).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("failed to serialize cleanup proposal: {e}"),
                )
            })?;
            self.last_proposal_json = Some(json);
            self.updated_at_secs = now_secs;
        }
        Ok(Some(proposal))
    }

    /// Remove confirmed/cleaned paths from `last_proposal_json`, clearing
    /// `last_proposal_json` to `None` when no items or Docker targets remain.
    ///
    /// Returns the remaining proposal (`None` when absent or empty).
    pub fn prune_confirmed_paths(
        &mut self,
        removed_paths: &[PathBuf],
        now_secs: u64,
    ) -> io::Result<Option<CleanupProposal>> {
        self.prune_confirmed_targets(removed_paths, &[], now_secs)
    }
}

/// Release channel preference for application and CLI update checks.
///
/// Re-exported from [`r_updater::UpdateChannel`]: `Stable` checks stable
/// releases only; `Beta` enables opt-in beta updates alongside newer stable
/// releases (`max_semver(stable, beta)`).
pub use r_updater::UpdateChannel;

/// Persistent update preferences and state stored in `update_settings`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateSettings {
    pub auto_check: bool,
    pub channel: UpdateChannel,
    pub client_id: String,
    pub send_client_id: bool,
    pub skipped_version: Option<String>,
    pub last_checked_at_secs: u64,
    pub updated_at_secs: u64,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            auto_check: true,
            channel: UpdateChannel::Stable,
            client_id: String::new(),
            send_client_id: true,
            skipped_version: None,
            last_checked_at_secs: 0,
            updated_at_secs: 0,
        }
    }
}

impl UpdateSettings {
    /// Return `true` when pre-release beta updates are allowed in addition to
    /// newer stable releases.
    #[must_use]
    pub const fn include_beta(&self) -> bool {
        self.channel.includes_beta()
    }

    /// Enable or disable opt-in beta updates while keeping newer stable
    /// updates enabled.
    pub const fn set_include_beta(&mut self, include_beta: bool) {
        self.channel = UpdateChannel::from_include_beta(include_beta);
    }

    /// Normalize string fields (`skipped_version` empty string -> `None`).
    #[must_use]
    pub fn normalized(&self) -> Self {
        let skipped_version = self
            .skipped_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        Self {
            auto_check: self.auto_check,
            channel: self.channel,
            client_id: self.client_id.trim().to_owned(),
            send_client_id: self.send_client_id,
            skipped_version,
            last_checked_at_secs: self.last_checked_at_secs,
            updated_at_secs: self.updated_at_secs,
        }
    }
}

/// Unified `SQLite` storage handle for `ruum.db`.
pub struct StorageDb {
    db_path: PathBuf,
    conn: Mutex<Connection>,
}

impl fmt::Debug for StorageDb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageDb")
            .field("db_path", &self.db_path)
            .finish_non_exhaustive()
    }
}

fn sqlite_err(err: &rusqlite::Error) -> io::Error {
    if let rusqlite::Error::SqliteFailure(ffi_err, detail) = err
        && ffi_err.code == ErrorCode::ConstraintViolation
    {
        let msg = detail.as_deref().unwrap_or("sqlite constraint violation");
        if msg.contains("UNIQUE") {
            return io::Error::new(io::ErrorKind::AlreadyExists, msg);
        }
        return io::Error::new(io::ErrorKind::InvalidInput, msg);
    }
    io::Error::other(err.to_string())
}

fn u64_to_sqlite_i64(val: u64) -> i64 {
    i64::try_from(val).unwrap_or(i64::MAX)
}

fn sqlite_i64_to_u64(val: i64) -> u64 {
    u64::try_from(val).unwrap_or(0)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn generate_profile_id() -> String {
    let now_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = NEXT_PROFILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut hasher = Sha256::new();
    hasher.update(now_nanos.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(pid.to_le_bytes());
    let d = hasher.finalize();
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-4{:01x}{:02x}-{:02x}{:02x}-\
         {:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        d[0],
        d[1],
        d[2],
        d[3],
        d[4],
        d[5],
        d[6] & 0x0f,
        d[7],
        (d[8] & 0x3f) | 0x80,
        d[9],
        d[10],
        d[11],
        d[12],
        d[13],
        d[14],
        d[15],
    )
}

struct NormalizedProfileFields {
    alias: String,
    host: String,
    port: u16,
    username: String,
    auth_mode: AuthMode,
    default_path: Option<String>,
}

fn normalize_profile_fields(
    profile: &SshProfile,
) -> io::Result<NormalizedProfileFields> {
    let alias = profile.alias.trim().to_owned();
    if alias.is_empty() || alias.chars().any(char::is_control) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ssh profile alias must be non-empty and free of control chars",
        ));
    }
    let host = profile.host.trim().to_owned();
    if host.is_empty()
        || host.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ssh profile host must be non-empty without whitespace",
        ));
    }
    if profile.port == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ssh profile port must be between 1 and 65535",
        ));
    }
    let username = profile.username.trim().to_owned();
    if username.is_empty()
        || username
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ssh profile username must be non-empty without whitespace",
        ));
    }
    let default_path = profile
        .default_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Ok(NormalizedProfileFields {
        alias,
        host,
        port: profile.port,
        username,
        auth_mode: profile.auth_mode,
        default_path,
    })
}

fn row_to_ssh_profile(row: &Row<'_>) -> rusqlite::Result<SshProfile> {
    let id: String = row.get(0)?;
    let alias: String = row.get(1)?;
    let host: String = row.get(2)?;
    let port_raw: i64 = row.get(3)?;
    let username: String = row.get(4)?;
    let auth_mode_raw: String = row.get(5)?;
    let default_path: Option<String> = row.get(6)?;
    let last_total: Option<i64> = row.get(7)?;
    let last_avail: Option<i64> = row.get(8)?;
    let last_scanned: Option<i64> = row.get(9)?;
    let pending_script_path: Option<String> = row.get(10)?;
    let pending_script_items: Option<i64> = row.get(11)?;
    let pending_reclaim_bytes: Option<i64> = row.get(12)?;
    let pending_created_secs: Option<i64> = row.get(13)?;
    let created_at: i64 = row.get(14)?;
    let updated_at: i64 = row.get(15)?;

    let port = u16::try_from(port_raw).unwrap_or(DEFAULT_SSH_PORT);
    let auth_mode = AuthMode::parse(&auth_mode_raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            Box::new(e),
        )
    })?;

    Ok(SshProfile {
        id,
        alias,
        host,
        port,
        username,
        auth_mode,
        default_path,
        last_total_bytes: last_total.and_then(|v| u64::try_from(v).ok()),
        last_available_bytes: last_avail.and_then(|v| u64::try_from(v).ok()),
        last_scanned_secs: last_scanned.and_then(|v| u64::try_from(v).ok()),
        pending_script_path,
        pending_script_items: pending_script_items
            .and_then(|v| u64::try_from(v).ok()),
        pending_reclaim_bytes: pending_reclaim_bytes
            .and_then(|v| u64::try_from(v).ok()),
        pending_created_secs: pending_created_secs
            .and_then(|v| u64::try_from(v).ok()),
        created_at_secs: sqlite_i64_to_u64(created_at),
        updated_at_secs: sqlite_i64_to_u64(updated_at),
    })
}

const SSH_PROFILE_SELECT: &str = "\
SELECT id, alias, host, port, username, auth_mode, default_path, \
       last_total_bytes, last_available_bytes, last_scanned_secs, \
       pending_script_path, pending_script_items, pending_reclaim_bytes, \
       pending_created_secs, created_at_secs, updated_at_secs \
FROM ssh_profiles";

const WEBHOOK_ENDPOINT_SELECT: &str = "\
SELECT id, name, enabled, url, headers_json, timeout_secs, \
       created_at_secs, updated_at_secs \
FROM webhook_endpoints";

fn row_to_webhook_endpoint(row: &Row<'_>) -> rusqlite::Result<WebhookEndpoint> {
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let enabled: i64 = row.get(2)?;
    let url: String = row.get(3)?;
    let headers_json: String = row.get(4)?;
    let timeout_secs: i64 = row.get(5)?;
    let created_at_secs: i64 = row.get(6)?;
    let updated_at_secs: i64 = row.get(7)?;
    Ok(WebhookEndpoint {
        id,
        name,
        enabled: enabled != 0,
        url,
        headers_json,
        timeout_secs: sqlite_i64_to_u64(timeout_secs)
            .max(MIN_WEBHOOK_TIMEOUT_SECS),
        created_at_secs: sqlite_i64_to_u64(created_at_secs),
        updated_at_secs: sqlite_i64_to_u64(updated_at_secs),
    })
}

fn migrate_ssh_profiles_pending_columns(
    conn: &Connection,
) -> rusqlite::Result<()> {
    let mut existing = std::collections::HashSet::new();
    {
        let mut stmt = conn.prepare("PRAGMA table_info(ssh_profiles)")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            existing.insert(name);
        }
    }
    for (col_name, col_type) in [
        ("pending_script_path", "TEXT"),
        ("pending_script_items", "INTEGER"),
        ("pending_reclaim_bytes", "INTEGER"),
        ("pending_created_secs", "INTEGER"),
    ] {
        if !existing.contains(col_name) {
            conn.execute(
                &format!(
                    "ALTER TABLE ssh_profiles ADD COLUMN {col_name} {col_type}"
                ),
                [],
            )?;
        }
    }
    Ok(())
}

fn migrate_ai_config_columns(conn: &Connection) -> rusqlite::Result<()> {
    let mut existing = std::collections::HashSet::new();
    {
        let mut stmt = conn.prepare("PRAGMA table_info(ai_config)")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            existing.insert(name);
        }
    }
    for (col_name, col_def) in [
        ("api_protocol", "TEXT NOT NULL DEFAULT 'openai'"),
        ("api_base_url", "TEXT NOT NULL DEFAULT ''"),
        ("runtime_kind", "TEXT NOT NULL DEFAULT ''"),
        ("spec_id", "TEXT NOT NULL DEFAULT ''"),
        ("acp_session_mode", "TEXT NOT NULL DEFAULT 'one_shot'"),
    ] {
        if !existing.contains(col_name) {
            conn.execute(
                &format!(
                    "ALTER TABLE ai_config ADD COLUMN {col_name} {col_def}"
                ),
                [],
            )?;
        }
    }
    if !existing.contains("setup_completed") {
        conn.execute(
            "ALTER TABLE ai_config ADD COLUMN setup_completed INTEGER NOT \
             NULL DEFAULT 0",
            [],
        )?;
        conn.execute(
            "UPDATE ai_config
             SET setup_completed = 1
             WHERE updated_at_secs > 0
                OR provider != 'agy'
                OR custom_command != ''
                OR extra_args != ''
                OR (model IS NOT NULL AND TRIM(model) != '')
                OR api_protocol != 'openai'
                OR api_base_url != ''
                OR auto_analyze_on_alert = 0",
            [],
        )?;
    }
    Ok(())
}

fn migrate_ai_state_error_columns(conn: &Connection) -> rusqlite::Result<()> {
    let mut existing = std::collections::HashSet::new();
    {
        let mut stmt = conn.prepare("PRAGMA table_info(ai_state)")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            existing.insert(name);
        }
    }
    for (col_name, col_def) in
        [("last_error", "TEXT"), ("last_error_at_secs", "INTEGER")]
    {
        if !existing.contains(col_name) {
            conn.execute(
                &format!(
                    "ALTER TABLE ai_state ADD COLUMN {col_name} {col_def}"
                ),
                [],
            )?;
        }
    }
    Ok(())
}

fn migrate_cloud_state_columns(conn: &Connection) -> rusqlite::Result<()> {
    let mut existing = std::collections::HashSet::new();
    {
        let mut stmt = conn.prepare("PRAGMA table_info(cloud_state)")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            existing.insert(name);
        }
    }
    for (col_name, col_def) in [
        ("plans_json", "TEXT"),
        ("plans_cached_at_secs", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !existing.contains(col_name) {
            conn.execute(
                &format!(
                    "ALTER TABLE cloud_state ADD COLUMN {col_name} {col_def}"
                ),
                [],
            )?;
        }
    }
    Ok(())
}

fn migrate_app_settings_background_columns(
    conn: &Connection,
) -> rusqlite::Result<()> {
    let mut existing = std::collections::HashSet::new();
    {
        let mut stmt = conn.prepare("PRAGMA table_info(app_settings)")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            existing.insert(name);
        }
    }
    for (col_name, col_def) in [
        ("close_to_background", "INTEGER NOT NULL DEFAULT 1"),
        ("launch_at_login", "INTEGER NOT NULL DEFAULT 0"),
        ("tray_show_disk_space", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !existing.contains(col_name) {
            conn.execute(
                &format!(
                    "ALTER TABLE app_settings ADD COLUMN {col_name} {col_def}"
                ),
                [],
            )?;
        }
    }
    if !existing.contains("theme_mode") {
        conn.execute(
            "ALTER TABLE app_settings ADD COLUMN theme_mode TEXT NOT NULL \
             DEFAULT 'system'",
            [],
        )?;
        conn.execute(
            "UPDATE app_settings
             SET theme_mode = 'dark'
             WHERE follow_system_appearance = 0",
            [],
        )?;
    }
    Ok(())
}

fn migrate_legacy_webhook_config(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO webhook_endpoints (
            id, name, enabled, url, headers_json,
            timeout_secs, created_at_secs, updated_at_secs
         )
         SELECT
            ?1,
            ?2,
            enabled,
            TRIM(url),
            headers_json,
            CASE WHEN timeout_secs < 1 THEN 1 ELSE timeout_secs END,
            updated_at_secs,
            updated_at_secs
         FROM webhook_config
         WHERE id = 1
           AND TRIM(url) <> ''
           AND NOT EXISTS (SELECT 1 FROM webhook_endpoints)",
        params![DEFAULT_WEBHOOK_ID, DEFAULT_WEBHOOK_NAME],
    )?;
    Ok(())
}

const fn is_sqlite_busy(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(ffi, _)
            if matches!(
                ffi.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            )
    )
}

const BUSY_RETRY_TIMEOUT: Duration = Duration::from_secs(30);

const fn busy_backoff(attempt: u64) -> Duration {
    let jitter_ms = 15 + ((attempt.saturating_mul(17)) % 35);
    Duration::from_millis(jitter_ms)
}

enum DbOpError {
    Sqlite(rusqlite::Error),
    Io(io::Error),
}

impl From<rusqlite::Error> for DbOpError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err)
    }
}

impl From<io::Error> for DbOpError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

fn retry_on_busy_io_with_timeout<T>(
    timeout: Duration,
    mut op: impl FnMut() -> Result<T, DbOpError>,
) -> io::Result<T> {
    let deadline = Instant::now() + timeout;
    let mut attempt = 0_u64;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(DbOpError::Sqlite(err)) if is_sqlite_busy(&err) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(sqlite_err(&err));
                }
                let remaining = deadline.saturating_duration_since(now);
                let sleep_for = busy_backoff(attempt).min(remaining);
                attempt = attempt.saturating_add(1);
                std::thread::sleep(sleep_for);
            }
            Err(DbOpError::Sqlite(err)) => return Err(sqlite_err(&err)),
            Err(DbOpError::Io(err)) => return Err(err),
        }
    }
}

fn retry_on_busy_io<T>(
    op: impl FnMut() -> Result<T, DbOpError>,
) -> io::Result<T> {
    retry_on_busy_io_with_timeout(BUSY_RETRY_TIMEOUT, op)
}

fn retry_on_busy_with_timeout<T>(
    timeout: Duration,
    mut op: impl FnMut() -> rusqlite::Result<T>,
) -> io::Result<T> {
    retry_on_busy_io_with_timeout(timeout, || Ok(op()?))
}

fn retry_on_busy<T>(op: impl FnMut() -> rusqlite::Result<T>) -> io::Result<T> {
    retry_on_busy_with_timeout(BUSY_RETRY_TIMEOUT, op)
}

impl StorageDb {
    /// Open (or create) `ruum.db` at `path`, configure `busy_timeout = 5000`
    /// before `journal_mode = WAL`, and ensure owned tables exist.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let db_path = path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let conn = retry_on_busy(|| Connection::open(&db_path))?;
        // Set busy_timeout before switching to WAL and retry transient
        // SQLITE_BUSY/SQLITE_LOCKED during initial DELETE -> WAL transition.
        retry_on_busy(|| {
            conn.execute_batch(
                "PRAGMA busy_timeout = 5000;\nPRAGMA journal_mode = WAL;",
            )?;
            conn.execute_batch(SCHEMA_SQL)?;
            migrate_app_settings_background_columns(&conn)?;
            migrate_ssh_profiles_pending_columns(&conn)?;
            migrate_ai_config_columns(&conn)?;
            migrate_ai_state_error_columns(&conn)?;
            migrate_cloud_state_columns(&conn)?;
            migrate_legacy_webhook_config(&conn)
        })?;
        Ok(Self {
            db_path,
            conn: Mutex::new(conn),
        })
    }

    /// Open the default `<config_dir>/ruum/ruum.db` database.
    pub fn open_default() -> io::Result<Self> {
        let path = ruum_watchdog::config::config_dir()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "cannot resolve ruum config directory",
                )
            })?
            .join("ruum.db");
        Self::open(path)
    }

    /// Path to the underlying `SQLite` database file.
    #[must_use]
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Open a [`WatchdogConfigService`] backed by the exact same `ruum.db`.
    pub fn watchdog(&self) -> io::Result<WatchdogConfigService> {
        WatchdogConfigService::open(&self.db_path)
    }

    fn lock_conn(&self) -> io::Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| io::Error::other("storage db mutex poisoned"))
    }

    fn with_conn_retry_io<T>(
        &self,
        mut op: impl FnMut(&mut Connection) -> Result<T, DbOpError>,
    ) -> io::Result<T> {
        let mut conn = self.lock_conn()?;
        retry_on_busy_io(|| op(&mut conn))
    }

    fn with_conn_retry<T>(
        &self,
        mut op: impl FnMut(&mut Connection) -> rusqlite::Result<T>,
    ) -> io::Result<T> {
        self.with_conn_retry_io(|conn| Ok(op(conn)?))
    }

    /// Load `app_settings`, returning defaults if no row has been saved yet.
    pub fn load_app_settings(&self) -> io::Result<AppSettings> {
        let row = self.with_conn_retry(|conn| {
            conn.query_row(
                "SELECT power_preset, default_depth, apparent_size, \
                 include_hidden, follow_system_appearance, theme_mode, \
                 ssh_session_duration_minutes, close_to_background, \
                 launch_at_login, tray_show_disk_space, updated_at_secs \
                 FROM app_settings WHERE id = 1",
                [],
                |row| {
                    let power_preset: String = row.get(0)?;
                    let default_depth: i64 = row.get(1)?;
                    let apparent_size: i64 = row.get(2)?;
                    let include_hidden: i64 = row.get(3)?;
                    let follow_system_appearance: i64 = row.get(4)?;
                    let theme_mode_raw: String = row.get(5)?;
                    let ssh_duration: i64 = row.get(6)?;
                    let close_to_background: i64 = row.get(7)?;
                    let launch_at_login: i64 = row.get(8)?;
                    let tray_show_disk_space: i64 = row.get(9)?;
                    let updated_at_secs: i64 = row.get(10)?;
                    let follow = follow_system_appearance != 0;
                    let theme_mode = ThemeMode::parse(&theme_mode_raw)
                        .unwrap_or(if follow {
                            ThemeMode::System
                        } else {
                            ThemeMode::Dark
                        });
                    Ok(AppSettings {
                        power_preset,
                        default_depth: u32::try_from(default_depth)
                            .unwrap_or(DEFAULT_DEPTH),
                        apparent_size: apparent_size != 0,
                        include_hidden: include_hidden != 0,
                        follow_system_appearance: follow,
                        theme_mode,
                        ssh_session_duration_minutes: sqlite_i64_to_u64(
                            ssh_duration,
                        ),
                        close_to_background: close_to_background != 0,
                        launch_at_login: launch_at_login != 0,
                        tray_show_disk_space: tray_show_disk_space != 0,
                        updated_at_secs: sqlite_i64_to_u64(updated_at_secs),
                    })
                },
            )
            .optional()
        })?;
        Ok(row.unwrap_or_default().normalized())
    }

    /// Persist normalized `app_settings`.
    pub fn save_app_settings(&self, settings: &AppSettings) -> io::Result<()> {
        let norm = settings.normalized();
        self.with_conn_retry(|conn| {
            conn.execute(
                "INSERT INTO app_settings (
                    id, power_preset, default_depth, apparent_size,
                    include_hidden, follow_system_appearance, theme_mode,
                    ssh_session_duration_minutes, close_to_background,
                    launch_at_login, tray_show_disk_space, updated_at_secs
                 ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(id) DO UPDATE SET
                    power_preset = excluded.power_preset,
                    default_depth = excluded.default_depth,
                    apparent_size = excluded.apparent_size,
                    include_hidden = excluded.include_hidden,
                    follow_system_appearance = excluded.follow_system_appearance,
                    theme_mode = excluded.theme_mode,
                    ssh_session_duration_minutes =
                        excluded.ssh_session_duration_minutes,
                    close_to_background = excluded.close_to_background,
                    launch_at_login = excluded.launch_at_login,
                    tray_show_disk_space = excluded.tray_show_disk_space,
                    updated_at_secs = excluded.updated_at_secs",
                params![
                    norm.power_preset,
                    i64::from(norm.default_depth),
                    i64::from(norm.apparent_size),
                    i64::from(norm.include_hidden),
                    i64::from(norm.follow_system_appearance),
                    norm.theme_mode.as_str(),
                    u64_to_sqlite_i64(norm.ssh_session_duration_minutes),
                    i64::from(norm.close_to_background),
                    i64::from(norm.launch_at_login),
                    i64::from(norm.tray_show_disk_space),
                    u64_to_sqlite_i64(norm.updated_at_secs),
                ],
            )
            .map(|_| ())
        })
    }

    /// Insert a new SSH profile, generating a unique `id` when empty.
    pub fn add_ssh_profile(
        &self,
        profile: &SshProfile,
    ) -> io::Result<SshProfile> {
        let fields = normalize_profile_fields(profile)?;
        let id = {
            let trimmed = profile.id.trim();
            if trimmed.is_empty() {
                generate_profile_id()
            } else if trimmed
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "ssh profile id must not contain whitespace or control chars",
                ));
            } else {
                trimmed.to_owned()
            }
        };

        let now = now_unix_secs();
        let created_at = if profile.created_at_secs == 0 {
            now
        } else {
            profile.created_at_secs
        };
        let updated_at = if profile.updated_at_secs == 0 {
            created_at
        } else {
            profile.updated_at_secs
        };

        let inserted = SshProfile {
            id,
            alias: fields.alias,
            host: fields.host,
            port: fields.port,
            username: fields.username,
            auth_mode: fields.auth_mode,
            default_path: fields.default_path,
            last_total_bytes: profile.last_total_bytes,
            last_available_bytes: profile.last_available_bytes,
            last_scanned_secs: profile.last_scanned_secs,
            pending_script_path: profile.pending_script_path.clone(),
            pending_script_items: profile.pending_script_items,
            pending_reclaim_bytes: profile.pending_reclaim_bytes,
            pending_created_secs: profile.pending_created_secs,
            created_at_secs: created_at,
            updated_at_secs: updated_at,
        };

        self.with_conn_retry(|conn| {
            conn.execute(
                "INSERT INTO ssh_profiles (
                    id, alias, host, port, username, auth_mode, default_path,
                    last_total_bytes, last_available_bytes, last_scanned_secs,
                    pending_script_path, pending_script_items,
                    pending_reclaim_bytes, pending_created_secs,
                    created_at_secs, updated_at_secs
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                    ?14, ?15, ?16
                 )",
                params![
                    inserted.id,
                    inserted.alias,
                    inserted.host,
                    i64::from(inserted.port),
                    inserted.username,
                    inserted.auth_mode.as_str(),
                    inserted.default_path,
                    inserted.last_total_bytes.map(u64_to_sqlite_i64),
                    inserted.last_available_bytes.map(u64_to_sqlite_i64),
                    inserted.last_scanned_secs.map(u64_to_sqlite_i64),
                    inserted.pending_script_path,
                    inserted.pending_script_items.map(u64_to_sqlite_i64),
                    inserted.pending_reclaim_bytes.map(u64_to_sqlite_i64),
                    inserted.pending_created_secs.map(u64_to_sqlite_i64),
                    u64_to_sqlite_i64(inserted.created_at_secs),
                    u64_to_sqlite_i64(inserted.updated_at_secs),
                ],
            )
            .map(|_| ())
        })?;
        Ok(inserted)
    }

    /// Update an existing SSH profile's editable metadata by `id`.
    pub fn update_ssh_profile(
        &self,
        profile: &SshProfile,
    ) -> io::Result<SshProfile> {
        let id = profile.id.trim();
        if id.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ssh profile id must not be empty when updating",
            ));
        }
        let fields = normalize_profile_fields(profile)?;
        let updated_at = if profile.updated_at_secs == 0 {
            now_unix_secs()
        } else {
            profile.updated_at_secs
        };

        let changed = self.with_conn_retry(|conn| {
            conn.execute(
                "UPDATE ssh_profiles SET
                    alias = ?2,
                    host = ?3,
                    port = ?4,
                    username = ?5,
                    auth_mode = ?6,
                    default_path = ?7,
                    updated_at_secs = ?8
                 WHERE id = ?1",
                params![
                    id,
                    fields.alias,
                    fields.host,
                    i64::from(fields.port),
                    fields.username,
                    fields.auth_mode.as_str(),
                    fields.default_path,
                    u64_to_sqlite_i64(updated_at),
                ],
            )
        })?;
        if changed == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("ssh profile `{id}` not found"),
            ));
        }
        self.get_ssh_profile_by_id(id)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("ssh profile `{id}` vanished after update"),
            )
        })
    }

    /// Fetch a saved SSH profile by primary key `id`.
    pub fn get_ssh_profile_by_id(
        &self,
        id: &str,
    ) -> io::Result<Option<SshProfile>> {
        let sql = format!("{SSH_PROFILE_SELECT} WHERE id = ?1");
        self.with_conn_retry(|conn| {
            conn.query_row(&sql, [id.trim()], row_to_ssh_profile)
                .optional()
        })
    }

    /// Fetch a saved SSH profile by unique display `alias`.
    pub fn get_ssh_profile_by_alias(
        &self,
        alias: &str,
    ) -> io::Result<Option<SshProfile>> {
        let sql = format!("{SSH_PROFILE_SELECT} WHERE alias = ?1");
        self.with_conn_retry(|conn| {
            conn.query_row(&sql, [alias.trim()], row_to_ssh_profile)
                .optional()
        })
    }

    /// Fetch a saved SSH profile matching either `id` or `alias`.
    pub fn get_ssh_profile(
        &self,
        id_or_alias: &str,
    ) -> io::Result<Option<SshProfile>> {
        let key = id_or_alias.trim();
        if key.is_empty() {
            return Ok(None);
        }
        let sql =
            format!("{SSH_PROFILE_SELECT} WHERE id = ?1 OR alias = ?1 LIMIT 1");
        self.with_conn_retry(|conn| {
            conn.query_row(&sql, [key], row_to_ssh_profile).optional()
        })
    }

    /// List all saved SSH profiles ordered deterministically by `alias`.
    pub fn list_ssh_profiles(&self) -> io::Result<Vec<SshProfile>> {
        let sql = format!(
            "{SSH_PROFILE_SELECT} \
             ORDER BY alias COLLATE NOCASE ASC, created_at_secs ASC, id ASC"
        );
        self.with_conn_retry(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], row_to_ssh_profile)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
    }

    /// Delete a saved SSH profile by `id`, returning whether a row existed.
    pub fn delete_ssh_profile(&self, id: &str) -> io::Result<bool> {
        let changed = self.with_conn_retry(|conn| {
            conn.execute("DELETE FROM ssh_profiles WHERE id = ?1", [id.trim()])
        })?;
        Ok(changed > 0)
    }

    /// Update the cached remote disk scan summary for an SSH profile.
    pub fn update_ssh_profile_scan_summary(
        &self,
        id: &str,
        total_bytes: u64,
        available_bytes: u64,
        scanned_secs: u64,
    ) -> io::Result<()> {
        let id = id.trim();
        let changed = self.with_conn_retry(|conn| {
            conn.execute(
                "UPDATE ssh_profiles SET
                    last_total_bytes = ?2,
                    last_available_bytes = ?3,
                    last_scanned_secs = ?4,
                    updated_at_secs = ?5
                 WHERE id = ?1",
                params![
                    id,
                    u64_to_sqlite_i64(total_bytes),
                    u64_to_sqlite_i64(available_bytes),
                    u64_to_sqlite_i64(scanned_secs),
                    u64_to_sqlite_i64(scanned_secs),
                ],
            )
        })?;
        if changed == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("ssh profile `{id}` not found"),
            ));
        }
        Ok(())
    }

    /// Persist a pending cleanup script attachment for an SSH profile.
    pub fn set_ssh_profile_pending_script(
        &self,
        id: &str,
        script_path: impl AsRef<Path>,
        items: u64,
        reclaim_bytes: u64,
        created_secs: u64,
    ) -> io::Result<()> {
        let id = id.trim();
        let path_str = script_path.as_ref().to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "pending script path must be valid UTF-8",
            )
        })?;
        if path_str.is_empty() || path_str.chars().any(char::is_control) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pending script path must not be empty or contain control chars",
            ));
        }
        let changed = self.with_conn_retry(|conn| {
            conn.execute(
                "UPDATE ssh_profiles SET
                    pending_script_path = ?2,
                    pending_script_items = ?3,
                    pending_reclaim_bytes = ?4,
                    pending_created_secs = ?5,
                    updated_at_secs = ?6
                 WHERE id = ?1",
                params![
                    id,
                    path_str,
                    u64_to_sqlite_i64(items),
                    u64_to_sqlite_i64(reclaim_bytes),
                    u64_to_sqlite_i64(created_secs),
                    u64_to_sqlite_i64(created_secs),
                ],
            )
        })?;
        if changed == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("ssh profile `{id}` not found"),
            ));
        }
        Ok(())
    }

    /// Clear any pending cleanup script attachment from an SSH profile.
    pub fn clear_ssh_profile_pending_script(&self, id: &str) -> io::Result<()> {
        let id = id.trim();
        let updated_at = now_unix_secs();
        let changed = self.with_conn_retry(|conn| {
            conn.execute(
                "UPDATE ssh_profiles SET
                    pending_script_path = NULL,
                    pending_script_items = NULL,
                    pending_reclaim_bytes = NULL,
                    pending_created_secs = NULL,
                    updated_at_secs = ?2
                 WHERE id = ?1",
                params![id, u64_to_sqlite_i64(updated_at)],
            )
        })?;
        if changed == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("ssh profile `{id}` not found"),
            ));
        }
        Ok(())
    }

    /// List all configured webhook endpoints ordered deterministically by
    /// `name`.
    pub fn list_webhooks(&self) -> io::Result<Vec<WebhookEndpoint>> {
        let sql = format!(
            "{WEBHOOK_ENDPOINT_SELECT} \
             ORDER BY name COLLATE NOCASE ASC, created_at_secs ASC, id ASC"
        );
        self.with_conn_retry(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], row_to_webhook_endpoint)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
    }

    /// Fetch a webhook endpoint matching either `id` or `name` (preferring
    /// exact `id` match).
    pub fn get_webhook(
        &self,
        id_or_name: &str,
    ) -> io::Result<Option<WebhookEndpoint>> {
        let key = id_or_name.trim();
        if key.is_empty() {
            return Ok(None);
        }
        let sql = format!(
            "{WEBHOOK_ENDPOINT_SELECT} \
             WHERE id = ?1 OR name = ?1 \
             ORDER BY CASE WHEN id = ?1 THEN 0 ELSE 1 END, \
                      created_at_secs ASC, id ASC \
             LIMIT 1"
        );
        self.with_conn_retry(|conn| {
            conn.query_row(&sql, [key], row_to_webhook_endpoint)
                .optional()
        })
    }

    /// Insert a new webhook endpoint, generating a unique `id` when empty.
    pub fn add_webhook(
        &self,
        endpoint: &WebhookEndpoint,
    ) -> io::Result<WebhookEndpoint> {
        let clean = endpoint.validated()?;
        let id = if clean.id.is_empty() {
            generate_profile_id()
        } else if clean
            .id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "webhook id must not contain whitespace or control chars",
            ));
        } else {
            clean.id
        };

        let now = now_unix_secs();
        let created_at = if clean.created_at_secs == 0 {
            now
        } else {
            clean.created_at_secs
        };
        let updated_at = if clean.updated_at_secs == 0 {
            created_at
        } else {
            clean.updated_at_secs
        };

        let inserted = WebhookEndpoint {
            id,
            name: clean.name,
            enabled: clean.enabled,
            url: clean.url,
            headers_json: clean.headers_json,
            timeout_secs: clean.timeout_secs,
            created_at_secs: created_at,
            updated_at_secs: updated_at,
        };

        self.with_conn_retry(|conn| {
            conn.execute(
                "INSERT INTO webhook_endpoints (
                    id, name, enabled, url, headers_json,
                    timeout_secs, created_at_secs, updated_at_secs
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    inserted.id,
                    inserted.name,
                    i64::from(inserted.enabled),
                    inserted.url,
                    inserted.headers_json,
                    u64_to_sqlite_i64(inserted.timeout_secs),
                    u64_to_sqlite_i64(inserted.created_at_secs),
                    u64_to_sqlite_i64(inserted.updated_at_secs),
                ],
            )
            .map(|_| ())
        })?;
        Ok(inserted)
    }

    /// Update an existing webhook endpoint by `id`.
    pub fn update_webhook(
        &self,
        endpoint: &WebhookEndpoint,
    ) -> io::Result<WebhookEndpoint> {
        let clean = endpoint.validated()?;
        if clean.id.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "webhook id must not be empty when updating",
            ));
        }
        let updated_at = if clean.updated_at_secs == 0 {
            now_unix_secs()
        } else {
            clean.updated_at_secs
        };

        let changed = self.with_conn_retry(|conn| {
            conn.execute(
                "UPDATE webhook_endpoints SET
                    name = ?2,
                    enabled = ?3,
                    url = ?4,
                    headers_json = ?5,
                    timeout_secs = ?6,
                    updated_at_secs = ?7
                 WHERE id = ?1",
                params![
                    clean.id,
                    clean.name,
                    i64::from(clean.enabled),
                    clean.url,
                    clean.headers_json,
                    u64_to_sqlite_i64(clean.timeout_secs),
                    u64_to_sqlite_i64(updated_at),
                ],
            )
        })?;
        if changed == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("webhook `{}` not found", clean.id),
            ));
        }
        self.get_webhook(&clean.id)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("webhook `{}` vanished after update", clean.id),
            )
        })
    }

    /// Delete a webhook endpoint by `id`, returning whether a row existed.
    pub fn delete_webhook(&self, id: &str) -> io::Result<bool> {
        let id = id.trim();
        if id.is_empty() {
            return Ok(false);
        }
        self.with_conn_retry(|conn| {
            let tx =
                conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed = tx
                .execute("DELETE FROM webhook_endpoints WHERE id = ?1", [id])?;
            if changed > 0 {
                let has_remaining: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM webhook_endpoints)",
                    [],
                    |r| r.get(0),
                )?;
                if !has_remaining {
                    tx.execute("DELETE FROM webhook_config WHERE id = 1", [])?;
                }
            }
            tx.commit()?;
            Ok(changed > 0)
        })
    }

    /// Load `webhook_config`, reading the primary endpoint in
    /// `webhook_endpoints` first and falling back to legacy `webhook_config`.
    pub fn load_webhook_config(&self) -> io::Result<WebhookConfig> {
        self.with_conn_retry(|conn| {
            let endpoint_row = conn
                .query_row(
                    "SELECT enabled, url, headers_json, timeout_secs, \
                     updated_at_secs FROM webhook_endpoints \
                     ORDER BY CASE WHEN id = ?1 THEN 0 ELSE 1 END, \
                              created_at_secs ASC, id ASC \
                     LIMIT 1",
                    [DEFAULT_WEBHOOK_ID],
                    |row| {
                        let enabled: i64 = row.get(0)?;
                        let url: String = row.get(1)?;
                        let headers_json: String = row.get(2)?;
                        let timeout_secs: i64 = row.get(3)?;
                        let updated_at_secs: i64 = row.get(4)?;
                        Ok(WebhookConfig {
                            enabled: enabled != 0,
                            url,
                            headers_json,
                            timeout_secs: sqlite_i64_to_u64(timeout_secs)
                                .max(MIN_WEBHOOK_TIMEOUT_SECS),
                            updated_at_secs: sqlite_i64_to_u64(updated_at_secs),
                        })
                    },
                )
                .optional()?;
            if let Some(cfg) = endpoint_row {
                return Ok(cfg);
            }

            let row = conn
                .query_row(
                    "SELECT enabled, url, headers_json, timeout_secs, \
                     updated_at_secs FROM webhook_config WHERE id = 1",
                    [],
                    |row| {
                        let enabled: i64 = row.get(0)?;
                        let url: String = row.get(1)?;
                        let headers_json: String = row.get(2)?;
                        let timeout_secs: i64 = row.get(3)?;
                        let updated_at_secs: i64 = row.get(4)?;
                        Ok(WebhookConfig {
                            enabled: enabled != 0,
                            url,
                            headers_json,
                            timeout_secs: sqlite_i64_to_u64(timeout_secs)
                                .max(MIN_WEBHOOK_TIMEOUT_SECS),
                            updated_at_secs: sqlite_i64_to_u64(updated_at_secs),
                        })
                    },
                )
                .optional()?;
            Ok(row.unwrap_or_default())
        })
    }

    /// Validate and persist `webhook_config`, keeping the primary
    /// `webhook_endpoints` row synchronized for backward compatibility.
    pub fn save_webhook_config(
        &self,
        config: &WebhookConfig,
    ) -> io::Result<()> {
        let clean = config.validated()?;
        self.with_conn_retry(|conn| {
            let tx =
                conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO webhook_config (
                    id, enabled, url, headers_json, timeout_secs,
                    updated_at_secs
                 ) VALUES (1, ?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(id) DO UPDATE SET
                    enabled = excluded.enabled,
                    url = excluded.url,
                    headers_json = excluded.headers_json,
                    timeout_secs = excluded.timeout_secs,
                    updated_at_secs = excluded.updated_at_secs",
                params![
                    i64::from(clean.enabled),
                    clean.url,
                    clean.headers_json,
                    u64_to_sqlite_i64(clean.timeout_secs),
                    u64_to_sqlite_i64(clean.updated_at_secs),
                ],
            )?;

            if clean.url.is_empty() {
                tx.execute(
                    "DELETE FROM webhook_endpoints WHERE id = ?1",
                    [DEFAULT_WEBHOOK_ID],
                )?;
            } else {
                let existing_id: Option<String> = tx
                    .query_row(
                        "SELECT id FROM webhook_endpoints \
                         ORDER BY CASE WHEN id = ?1 THEN 0 ELSE 1 END, \
                                  created_at_secs ASC, id ASC \
                         LIMIT 1",
                        [DEFAULT_WEBHOOK_ID],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(target_id) = existing_id {
                    tx.execute(
                        "UPDATE webhook_endpoints SET
                            enabled = ?2,
                            url = ?3,
                            headers_json = ?4,
                            timeout_secs = ?5,
                            updated_at_secs = ?6
                         WHERE id = ?1",
                        params![
                            target_id,
                            i64::from(clean.enabled),
                            clean.url,
                            clean.headers_json,
                            u64_to_sqlite_i64(clean.timeout_secs),
                            u64_to_sqlite_i64(clean.updated_at_secs),
                        ],
                    )?;
                } else {
                    tx.execute(
                        "INSERT INTO webhook_endpoints (
                            id, name, enabled, url, headers_json,
                            timeout_secs, created_at_secs, updated_at_secs
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![
                            DEFAULT_WEBHOOK_ID,
                            DEFAULT_WEBHOOK_NAME,
                            i64::from(clean.enabled),
                            clean.url,
                            clean.headers_json,
                            u64_to_sqlite_i64(clean.timeout_secs),
                            u64_to_sqlite_i64(clean.updated_at_secs),
                            u64_to_sqlite_i64(clean.updated_at_secs),
                        ],
                    )?;
                }
            }
            tx.commit()
        })
    }

    /// Load `ai_config`, returning defaults if no row has been saved yet.
    pub fn load_ai_config(&self) -> io::Result<AiConfig> {
        let row = self.with_conn_retry(|conn| {
            conn.query_row(
                "SELECT auto_analyze_on_alert, provider, custom_command, \
                 extra_args, model, api_protocol, api_base_url, \
                 setup_completed, updated_at_secs, runtime_kind, spec_id, \
                 acp_session_mode \
                 FROM ai_config WHERE id = 1",
                [],
                |row| {
                    let auto_analyze: i64 = row.get(0)?;
                    let provider_raw: String = row.get(1)?;
                    let custom_command: String = row.get(2)?;
                    let extra_args: String = row.get(3)?;
                    let model: Option<String> = row.get(4)?;
                    let protocol_raw: String = row.get(5)?;
                    let api_base_url: String = row.get(6)?;
                    let setup_completed: i64 = row.get(7)?;
                    let updated_at_secs: i64 = row.get(8)?;
                    let runtime_raw: String = row.get(9)?;
                    let spec_id: String = row.get(10)?;
                    let acp_session_raw: String = row.get(11)?;
                    let provider = AiCliProvider::from_id(&provider_raw)
                        .ok_or_else(|| {
                            rusqlite::Error::FromSqlConversionFailure(
                                1,
                                rusqlite::types::Type::Text,
                                Box::new(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    format!(
                                        "unknown ai provider: `{provider_raw}`"
                                    ),
                                )),
                            )
                        })?;
                    let api_protocol = ApiProtocol::from_id(&protocol_raw)
                        .ok_or_else(|| {
                            rusqlite::Error::FromSqlConversionFailure(
                                5,
                                rusqlite::types::Type::Text,
                                Box::new(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    format!(
                                        "unknown api protocol: `{protocol_raw}`"
                                    ),
                                )),
                            )
                        })?;
                    let runtime_kind = if runtime_raw.trim().is_empty() {
                        None
                    } else {
                        Some(AiRuntimeKind::from_id(&runtime_raw).ok_or_else(
                            || {
                                rusqlite::Error::FromSqlConversionFailure(
                                    9,
                                    rusqlite::types::Type::Text,
                                    Box::new(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        format!(
                                            "unknown ai runtime kind: \
                                             `{runtime_raw}`"
                                        ),
                                    )),
                                )
                            },
                        )?)
                    };
                    let acp_session_mode =
                        AcpSessionModeSetting::from_id(&acp_session_raw)
                            .ok_or_else(|| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    11,
                                    rusqlite::types::Type::Text,
                                    Box::new(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        format!(
                                            "unknown acp session mode: \
                                     `{acp_session_raw}`"
                                        ),
                                    )),
                                )
                            })?;
                    Ok(AiConfig {
                        auto_analyze_on_alert: auto_analyze != 0,
                        provider,
                        custom_command,
                        extra_args,
                        model,
                        api_protocol,
                        api_base_url,
                        setup_completed: setup_completed != 0,
                        updated_at_secs: sqlite_i64_to_u64(updated_at_secs),
                        runtime_kind,
                        spec_id,
                        acp_session_mode,
                    })
                },
            )
            .optional()
        })?;
        Ok(row.unwrap_or_default().normalized())
    }

    /// Persist normalized `ai_config`.
    pub fn save_ai_config(&self, config: &AiConfig) -> io::Result<()> {
        let norm = config.normalized();
        self.with_conn_retry(|conn| {
            conn.execute(
                "INSERT INTO ai_config (
                    id, auto_analyze_on_alert, provider, custom_command,
                    extra_args, model, api_protocol, api_base_url,
                    setup_completed, updated_at_secs, runtime_kind, spec_id,
                    acp_session_mode
                 ) VALUES (
                    1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12
                 )
                 ON CONFLICT(id) DO UPDATE SET
                    auto_analyze_on_alert = excluded.auto_analyze_on_alert,
                    provider = excluded.provider,
                    custom_command = excluded.custom_command,
                    extra_args = excluded.extra_args,
                    model = excluded.model,
                    api_protocol = excluded.api_protocol,
                    api_base_url = excluded.api_base_url,
                    setup_completed = excluded.setup_completed,
                    updated_at_secs = excluded.updated_at_secs,
                    runtime_kind = excluded.runtime_kind,
                    spec_id = excluded.spec_id,
                    acp_session_mode = excluded.acp_session_mode",
                params![
                    i64::from(norm.auto_analyze_on_alert),
                    norm.provider.id(),
                    norm.custom_command,
                    norm.extra_args,
                    norm.model,
                    norm.api_protocol.id(),
                    norm.api_base_url,
                    i64::from(norm.setup_completed),
                    u64_to_sqlite_i64(norm.updated_at_secs),
                    norm.runtime_kind.map_or("", AiRuntimeKind::id),
                    norm.spec_id,
                    norm.acp_session_mode.id(),
                ],
            )
            .map(|_| ())
        })
    }

    /// Load `ai_state`, returning empty state if no row has been saved yet.
    pub fn load_ai_state(&self) -> io::Result<AiState> {
        let row = self.with_conn_retry(|conn| {
            conn.query_row(
                "SELECT last_proposal_json, last_error, last_error_at_secs, \
                 updated_at_secs FROM ai_state WHERE id = 1",
                [],
                |row| {
                    let last_proposal_json: Option<String> = row.get(0)?;
                    let last_error: Option<String> = row.get(1)?;
                    let last_error_at_secs: Option<i64> = row.get(2)?;
                    let updated_at_secs: i64 = row.get(3)?;
                    Ok(AiState {
                        last_proposal_json,
                        last_error,
                        last_error_at_secs: last_error_at_secs
                            .and_then(|v| u64::try_from(v).ok()),
                        updated_at_secs: sqlite_i64_to_u64(updated_at_secs),
                    })
                },
            )
            .optional()
        })?;
        Ok(row.unwrap_or_default())
    }

    /// Persist `ai_state`, validating `last_proposal_json` when present.
    ///
    /// Saving a non-empty proposal automatically clears `last_error` and
    /// `last_error_at_secs`.
    pub fn save_ai_state(&self, state: &AiState) -> io::Result<()> {
        let clean_json = match state.last_proposal_json.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    let _: serde_json::Value = serde_json::from_str(trimmed)
                        .map_err(|e| {
                            io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("invalid ai_state proposal JSON: {e}"),
                            )
                        })?;
                    Some(trimmed.to_owned())
                }
            }
            None => None,
        };

        let (clean_error, clean_error_at) = if clean_json.is_some() {
            (None, None)
        } else {
            let err = state
                .last_error
                .as_deref()
                .map(clean_ai_failure_reason)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    truncate_single_line(&s, MAX_AI_FAILURE_SUMMARY_CHARS)
                });
            let err_at = err
                .as_ref()
                .and(state.last_error_at_secs)
                .map(u64_to_sqlite_i64);
            (err, err_at)
        };

        self.with_conn_retry(|conn| {
            conn.execute(
                "INSERT INTO ai_state (
                    id, last_proposal_json, last_error,
                    last_error_at_secs, updated_at_secs
                 )
                 VALUES (1, ?1, ?2, ?3, ?4)
                 ON CONFLICT(id) DO UPDATE SET
                    last_proposal_json = excluded.last_proposal_json,
                    last_error = excluded.last_error,
                    last_error_at_secs = excluded.last_error_at_secs,
                    updated_at_secs = excluded.updated_at_secs",
                params![
                    clean_json,
                    clean_error,
                    clean_error_at,
                    u64_to_sqlite_i64(state.updated_at_secs),
                ],
            )
            .map(|_| ())
        })
    }

    /// Record the latest AI analysis error summary without overwriting any
    /// existing `last_proposal_json`.
    pub fn record_ai_error(
        &self,
        err_summary: &str,
        now_secs: u64,
    ) -> io::Result<()> {
        let cleaned = clean_ai_failure_reason(err_summary);
        let summary = if cleaned.is_empty() {
            "AI analysis failed".to_owned()
        } else {
            truncate_single_line(&cleaned, MAX_AI_FAILURE_SUMMARY_CHARS)
        };
        let ts = u64_to_sqlite_i64(now_secs);
        self.with_conn_retry(|conn| {
            conn.execute(
                "INSERT INTO ai_state (
                    id, last_proposal_json, last_error,
                    last_error_at_secs, updated_at_secs
                 )
                 VALUES (1, NULL, ?1, ?2, ?2)
                 ON CONFLICT(id) DO UPDATE SET
                    last_error = excluded.last_error,
                    last_error_at_secs = excluded.last_error_at_secs,
                    updated_at_secs = excluded.updated_at_secs",
                params![summary, ts],
            )
            .map(|_| ())
        })
    }

    /// Clear `last_error` and `last_error_at_secs` without overwriting any
    /// existing `last_proposal_json`.
    pub fn clear_ai_error(&self, now_secs: u64) -> io::Result<()> {
        let ts = u64_to_sqlite_i64(now_secs);
        self.with_conn_retry(|conn| {
            conn.execute(
                "UPDATE ai_state
                 SET last_error = NULL,
                     last_error_at_secs = NULL,
                     updated_at_secs = ?1
                 WHERE id = 1
                   AND (last_error IS NOT NULL
                        OR last_error_at_secs IS NOT NULL)",
                params![ts],
            )
            .map(|_| ())
        })
    }

    /// Remove confirmed/cleaned paths from `ai_state.last_proposal_json`,
    /// clearing `last_proposal_json` to `None` when no items or Docker targets
    /// remain, persisting the updated state, and returning the remaining
    /// proposal.
    pub fn prune_ai_state_paths(
        &self,
        removed_paths: &[PathBuf],
        now_secs: u64,
    ) -> io::Result<Option<CleanupProposal>> {
        self.prune_ai_state_targets(removed_paths, &[], now_secs)
    }

    /// Remove confirmed/cleaned paths and Docker targets from
    /// `ai_state.last_proposal_json`, clearing `last_proposal_json` to `None`
    /// when neither remains.
    pub fn prune_ai_state_targets(
        &self,
        removed_paths: &[PathBuf],
        removed_docker: &[DockerCleanTarget],
        now_secs: u64,
    ) -> io::Result<Option<CleanupProposal>> {
        self.with_conn_retry_io(|conn| {
            let tx =
                conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let row = tx
                .query_row(
                    "SELECT last_proposal_json, last_error, \
                     last_error_at_secs, updated_at_secs \
                     FROM ai_state WHERE id = 1",
                    [],
                    |row| {
                        let last_proposal_json: Option<String> = row.get(0)?;
                        let last_error: Option<String> = row.get(1)?;
                        let last_error_at_secs: Option<i64> = row.get(2)?;
                        let updated_at_secs: i64 = row.get(3)?;
                        Ok(AiState {
                            last_proposal_json,
                            last_error,
                            last_error_at_secs: last_error_at_secs
                                .and_then(|v| u64::try_from(v).ok()),
                            updated_at_secs: sqlite_i64_to_u64(updated_at_secs),
                        })
                    },
                )
                .optional()?;

            let mut state = row.unwrap_or_default();
            let before_json = state.last_proposal_json.clone();
            let remaining = state.prune_confirmed_targets(
                removed_paths,
                removed_docker,
                now_secs,
            )?;
            if state.last_proposal_json != before_json {
                tx.execute(
                    "INSERT INTO ai_state
                        (id, last_proposal_json, updated_at_secs)
                     VALUES (1, ?1, ?2)
                     ON CONFLICT(id) DO UPDATE SET
                        last_proposal_json = excluded.last_proposal_json,
                        updated_at_secs = excluded.updated_at_secs",
                    params![
                        state.last_proposal_json,
                        u64_to_sqlite_i64(state.updated_at_secs),
                    ],
                )?;
            }
            tx.commit()?;
            Ok(remaining)
        })
    }

    /// Load `update_settings`, returning defaults if no row has been saved yet.
    pub fn load_update_settings(&self) -> io::Result<UpdateSettings> {
        let row = self.with_conn_retry(|conn| {
            conn.query_row(
                "SELECT auto_check, channel, client_id, send_client_id, \
                 skipped_version, last_checked_at_secs, updated_at_secs \
                 FROM update_settings WHERE id = 1",
                [],
                |row| {
                    let auto_check: i64 = row.get(0)?;
                    let channel_raw: String = row.get(1)?;
                    let client_id: String = row.get(2)?;
                    let send_client_id: i64 = row.get(3)?;
                    let skipped_version: Option<String> = row.get(4)?;
                    let last_checked_at_secs: i64 = row.get(5)?;
                    let updated_at_secs: i64 = row.get(6)?;
                    let channel = UpdateChannel::from_str(&channel_raw)
                        .map_err(|e| {
                            rusqlite::Error::FromSqlConversionFailure(
                                1,
                                rusqlite::types::Type::Text,
                                Box::new(e),
                            )
                        })?;
                    Ok(UpdateSettings {
                        auto_check: auto_check != 0,
                        channel,
                        client_id,
                        send_client_id: send_client_id != 0,
                        skipped_version,
                        last_checked_at_secs: sqlite_i64_to_u64(
                            last_checked_at_secs,
                        ),
                        updated_at_secs: sqlite_i64_to_u64(updated_at_secs),
                    })
                },
            )
            .optional()
        })?;
        Ok(row.unwrap_or_default().normalized())
    }

    /// Persist normalized `update_settings`.
    pub fn save_update_settings(
        &self,
        settings: &UpdateSettings,
    ) -> io::Result<()> {
        let norm = settings.normalized();
        self.with_conn_retry(|conn| {
            conn.execute(
                "INSERT INTO update_settings (
                    id, auto_check, channel, client_id, send_client_id,
                    skipped_version, last_checked_at_secs, updated_at_secs
                 ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET
                    auto_check = excluded.auto_check,
                    channel = excluded.channel,
                    client_id = excluded.client_id,
                    send_client_id = excluded.send_client_id,
                    skipped_version = excluded.skipped_version,
                    last_checked_at_secs = excluded.last_checked_at_secs,
                    updated_at_secs = excluded.updated_at_secs",
                params![
                    i64::from(norm.auto_check),
                    norm.channel.as_str(),
                    norm.client_id,
                    i64::from(norm.send_client_id),
                    norm.skipped_version,
                    u64_to_sqlite_i64(norm.last_checked_at_secs),
                    u64_to_sqlite_i64(norm.updated_at_secs),
                ],
            )
            .map(|_| ())
        })
    }

    /// Return the persisted anonymous `client_id`, lazily generating and
    /// persisting a `UUIDv4` once if it is currently empty.
    pub fn ensure_update_client_id(&self) -> io::Result<String> {
        let candidate = uuid::Uuid::new_v4().to_string();
        let now = now_unix_secs();
        self.with_conn_retry(|conn| {
            let tx =
                conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing: Option<String> = tx
                .query_row(
                    "SELECT client_id FROM update_settings WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(id) = existing
                && !id.trim().is_empty()
            {
                tx.commit()?;
                return Ok(id.trim().to_owned());
            }
            tx.execute(
                "INSERT INTO update_settings (id, client_id, updated_at_secs)
                 VALUES (1, ?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET
                    client_id = excluded.client_id,
                    updated_at_secs = excluded.updated_at_secs
                 WHERE TRIM(update_settings.client_id) = ''",
                params![candidate, u64_to_sqlite_i64(now)],
            )?;
            let persisted: String = tx.query_row(
                "SELECT client_id FROM update_settings WHERE id = 1",
                [],
                |row| row.get(0),
            )?;
            tx.commit()?;
            Ok(persisted.trim().to_owned())
        })
    }

    /// Load `cloud_state`, returning defaults if no row has been saved yet.
    pub fn load_cloud_state(&self) -> io::Result<CloudState> {
        let row = self.with_conn_retry(|conn| {
            conn.query_row(
                "SELECT gateway_base_url, device_id, subject_id, \
                 access_token, token_expires_at_secs, entitlement_json, \
                 models_json, selected_model_id, plans_json, \
                 plans_cached_at_secs, install_salt, last_synced_at_secs, \
                 updated_at_secs \
                 FROM cloud_state WHERE id = 1",
                [],
                |row| {
                    let gateway_base_url: String = row.get(0)?;
                    let device_id: Option<String> = row.get(1)?;
                    let subject_id: Option<String> = row.get(2)?;
                    let access_token: Option<String> = row.get(3)?;
                    let token_expires_at_secs: i64 = row.get(4)?;
                    let entitlement_json: Option<String> = row.get(5)?;
                    let models_json: Option<String> = row.get(6)?;
                    let selected_model_id: Option<String> = row.get(7)?;
                    let plans_json: Option<String> = row.get(8)?;
                    let plans_cached_at_secs: i64 = row.get(9)?;
                    let install_salt: Option<String> = row.get(10)?;
                    let last_synced_at_secs: i64 = row.get(11)?;
                    let updated_at_secs: i64 = row.get(12)?;
                    Ok(CloudState {
                        gateway_base_url,
                        device_id,
                        subject_id,
                        access_token,
                        token_expires_at_secs: sqlite_i64_to_u64(
                            token_expires_at_secs,
                        ),
                        entitlement_json,
                        models_json,
                        selected_model_id,
                        plans_json,
                        plans_cached_at_secs: sqlite_i64_to_u64(
                            plans_cached_at_secs,
                        ),
                        install_salt,
                        last_synced_at_secs: sqlite_i64_to_u64(
                            last_synced_at_secs,
                        ),
                        updated_at_secs: sqlite_i64_to_u64(updated_at_secs),
                    })
                },
            )
            .optional()
        })?;
        Ok(row.unwrap_or_default().normalized())
    }

    /// Validate `gateway_base_url` and persist normalized `cloud_state`.
    pub fn save_cloud_state(&self, state: &CloudState) -> io::Result<()> {
        let mut norm = state.normalized();
        norm.gateway_base_url =
            validate_cloud_base_url(&norm.gateway_base_url)?;
        self.with_conn_retry(|conn| {
            conn.execute(
                "INSERT INTO cloud_state (
                    id, gateway_base_url, device_id, subject_id,
                    access_token, token_expires_at_secs, entitlement_json,
                    models_json, selected_model_id, plans_json,
                    plans_cached_at_secs, install_salt, last_synced_at_secs,
                    updated_at_secs
                 ) VALUES (
                    1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13
                 )
                 ON CONFLICT(id) DO UPDATE SET
                    gateway_base_url = excluded.gateway_base_url,
                    device_id = excluded.device_id,
                    subject_id = excluded.subject_id,
                    access_token = excluded.access_token,
                    token_expires_at_secs = excluded.token_expires_at_secs,
                    entitlement_json = excluded.entitlement_json,
                    models_json = excluded.models_json,
                    selected_model_id = excluded.selected_model_id,
                    plans_json = excluded.plans_json,
                    plans_cached_at_secs = excluded.plans_cached_at_secs,
                    install_salt = excluded.install_salt,
                    last_synced_at_secs = excluded.last_synced_at_secs,
                    updated_at_secs = excluded.updated_at_secs",
                params![
                    norm.gateway_base_url,
                    norm.device_id,
                    norm.subject_id,
                    norm.access_token,
                    u64_to_sqlite_i64(norm.token_expires_at_secs),
                    norm.entitlement_json,
                    norm.models_json,
                    norm.selected_model_id,
                    norm.plans_json,
                    u64_to_sqlite_i64(norm.plans_cached_at_secs),
                    norm.install_salt,
                    u64_to_sqlite_i64(norm.last_synced_at_secs),
                    u64_to_sqlite_i64(norm.updated_at_secs),
                ],
            )
            .map(|_| ())
        })
    }

    /// Return the persisted `cloud_state.install_salt`, lazily generating and
    /// persisting a 32-byte random hex salt once if currently absent or empty.
    pub fn ensure_install_salt(&self) -> io::Result<String> {
        let candidate = generate_install_salt();
        let now = now_unix_secs();
        self.with_conn_retry(|conn| {
            let tx =
                conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing: Option<Option<String>> = tx
                .query_row(
                    "SELECT install_salt FROM cloud_state WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(Some(salt)) = existing
                && !salt.trim().is_empty()
            {
                tx.commit()?;
                return Ok(salt.trim().to_owned());
            }
            tx.execute(
                "INSERT INTO cloud_state (id, install_salt, updated_at_secs)
                 VALUES (1, ?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET
                    install_salt = excluded.install_salt,
                    updated_at_secs = excluded.updated_at_secs
                 WHERE cloud_state.install_salt IS NULL
                    OR TRIM(cloud_state.install_salt) = ''",
                params![candidate, u64_to_sqlite_i64(now)],
            )?;
            let persisted: String = tx.query_row(
                "SELECT install_salt FROM cloud_state WHERE id = 1",
                [],
                |row| row.get(0),
            )?;
            tx.commit()?;
            Ok(persisted.trim().to_owned())
        })
    }
}

fn generate_install_salt() -> String {
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(64);
    for b in bytes {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::removal::RemovalMode;
    use crate::watchdog_config::ProposalItem;
    use ruum_watchdog::{WatchdogConfig, WatchdogState};
    use std::sync::{Arc, Barrier};

    #[test]
    fn open_configures_wal_busy_timeout_and_owns_only_core_tables() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("nested/ruum.db");

        let db = StorageDb::open(&db_path).unwrap();
        assert_eq!(db.db_path(), db_path.as_path());
        assert!(db_path.is_file());

        let (journal_mode, busy_timeout, tables): (String, i64, Vec<String>) = {
            let conn = db.conn.lock().unwrap();
            let mode: String = conn
                .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                .unwrap();
            let timeout: i64 = conn
                .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
                .unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT name FROM sqlite_master \
                     WHERE type = 'table' ORDER BY name",
                )
                .unwrap();
            let names = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            drop(stmt);
            drop(conn);
            (mode, timeout, names)
        };

        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(busy_timeout, 5000);
        assert_eq!(
            tables,
            vec![
                "ai_config",
                "ai_state",
                "app_settings",
                "cloud_state",
                "ssh_profiles",
                "update_settings",
                "webhook_config",
                "webhook_endpoints",
            ]
        );

        // Calling watchdog() shares the exact same file and initializes
        // watchdog tables without colliding with StorageDb.
        let wd = db.watchdog().unwrap();
        assert_eq!(wd.db_path(), db.db_path());
        assert_eq!(wd.load_config().unwrap(), WatchdogConfig::default());
        assert_eq!(wd.load_state().unwrap(), WatchdogState::default());
    }

    #[test]
    fn app_settings_defaults_normalization_and_roundtrip() {
        let temp = tempfile::tempdir().unwrap();
        let db = StorageDb::open(temp.path().join("ruum.db")).unwrap();

        let defaults = db.load_app_settings().unwrap();
        assert_eq!(defaults, AppSettings::default());
        assert_eq!(defaults.power_preset, "balanced");
        assert_eq!(defaults.default_depth, 3);
        assert!(!defaults.apparent_size);
        assert!(defaults.include_hidden);
        assert!(defaults.follow_system_appearance);
        assert_eq!(defaults.theme_mode, ThemeMode::System);
        assert_eq!(defaults.ssh_session_duration_minutes, 15);
        assert!(defaults.close_to_background);
        assert!(!defaults.launch_at_login);
        assert!(!defaults.tray_show_disk_space);
        assert_eq!(defaults.updated_at_secs, 0);

        let custom = AppSettings {
            power_preset: "  ".to_owned(),
            default_depth: 99,
            apparent_size: true,
            include_hidden: false,
            follow_system_appearance: false,
            theme_mode: ThemeMode::Light,
            ssh_session_duration_minutes: 0,
            close_to_background: false,
            launch_at_login: true,
            tray_show_disk_space: true,
            updated_at_secs: 1_700_000_010,
        };
        db.save_app_settings(&custom).unwrap();

        let loaded = db.load_app_settings().unwrap();
        assert_eq!(
            loaded,
            AppSettings {
                power_preset: "balanced".to_owned(),
                default_depth: 6,
                apparent_size: true,
                include_hidden: false,
                follow_system_appearance: false,
                theme_mode: ThemeMode::Light,
                ssh_session_duration_minutes: 1,
                close_to_background: false,
                launch_at_login: true,
                tray_show_disk_space: true,
                updated_at_secs: 1_700_000_010,
            }
        );

        let custom2 = AppSettings {
            power_preset: "aggressive".to_owned(),
            default_depth: 0,
            theme_mode: ThemeMode::Dark,
            ssh_session_duration_minutes: 30,
            updated_at_secs: 1_700_000_020,
            ..loaded
        };
        db.save_app_settings(&custom2).unwrap();
        let loaded2 = db.load_app_settings().unwrap();
        assert_eq!(loaded2.power_preset, "aggressive");
        assert_eq!(loaded2.default_depth, 1);
        assert_eq!(loaded2.theme_mode, ThemeMode::Dark);
        assert!(!loaded2.follow_system_appearance);
        assert_eq!(loaded2.ssh_session_duration_minutes, 30);
    }

    #[test]
    fn ssh_profiles_crud_unique_alias_and_scan_summary() {
        let temp = tempfile::tempdir().unwrap();
        let db = StorageDb::open(temp.path().join("ruum.db")).unwrap();

        assert!(db.list_ssh_profiles().unwrap().is_empty());

        let mut prod = SshProfile::new(
            "prod-web",
            "10.0.1.25",
            2222,
            "deploy",
            AuthMode::PrivateKey,
        );
        prod.default_path = Some("/var/log".to_owned());
        prod.created_at_secs = 1_700_000_000;
        prod.updated_at_secs = 1_700_000_000;
        let inserted_prod = db.add_ssh_profile(&prod).unwrap();
        assert!(!inserted_prod.id.is_empty());
        assert_eq!(inserted_prod.alias, "prod-web");
        assert_eq!(inserted_prod.port, 2222);
        assert_eq!(inserted_prod.auth_mode, AuthMode::PrivateKey);
        assert_eq!(inserted_prod.default_path.as_deref(), Some("/var/log"));

        let mut staging = SshProfile::new(
            "alpha-staging",
            "staging.example.com",
            22,
            "ubuntu",
            AuthMode::Password,
        );
        staging.id = "custom-id-staging".to_owned();
        let inserted_staging = db.add_ssh_profile(&staging).unwrap();
        assert_eq!(inserted_staging.id, "custom-id-staging");
        assert_eq!(inserted_staging.auth_mode, AuthMode::Password);
        assert!(inserted_staging.created_at_secs > 0);

        // Duplicate alias must fail with AlreadyExists.
        let dup = SshProfile::new(
            "prod-web",
            "10.0.1.99",
            22,
            "root",
            AuthMode::Password,
        );
        let err = db.add_ssh_profile(&dup).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);

        // Invalid inputs rejected.
        let bad_port = SshProfile::new(
            "bad-port",
            "example.com",
            0,
            "user",
            AuthMode::Password,
        );
        assert_eq!(
            db.add_ssh_profile(&bad_port).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let empty_alias = SshProfile::new(
            "   ",
            "example.com",
            22,
            "user",
            AuthMode::Password,
        );
        assert_eq!(
            db.add_ssh_profile(&empty_alias).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        // Lookup by id, alias, and unified get_ssh_profile.
        assert_eq!(
            db.get_ssh_profile_by_id(&inserted_prod.id).unwrap(),
            Some(inserted_prod.clone())
        );
        assert_eq!(
            db.get_ssh_profile_by_alias("prod-web").unwrap(),
            Some(inserted_prod.clone())
        );
        assert_eq!(
            db.get_ssh_profile("alpha-staging").unwrap(),
            Some(inserted_staging)
        );
        assert_eq!(db.get_ssh_profile("missing").unwrap(), None);

        // List is ordered by alias.
        let list = db.list_ssh_profiles().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].alias, "alpha-staging");
        assert_eq!(list[1].alias, "prod-web");

        // Update scan summary.
        db.update_ssh_profile_scan_summary(
            &inserted_prod.id,
            100_000_000,
            25_000_000,
            1_700_000_500,
        )
        .unwrap();
        let after_scan = db
            .get_ssh_profile_by_id(&inserted_prod.id)
            .unwrap()
            .unwrap();
        assert_eq!(after_scan.last_total_bytes, Some(100_000_000));
        assert_eq!(after_scan.last_available_bytes, Some(25_000_000));
        assert_eq!(after_scan.last_scanned_secs, Some(1_700_000_500));
        assert_eq!(after_scan.updated_at_secs, 1_700_000_500);

        // Updating profile metadata preserves scan summary and enforces alias
        // uniqueness.
        let mut edit = after_scan;
        edit.alias = "alpha-staging".to_owned();
        assert_eq!(
            db.update_ssh_profile(&edit).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );

        edit.alias = "prod-api".to_owned();
        edit.port = 2200;
        edit.auth_mode = AuthMode::Password;
        edit.default_path = Some("   ".to_owned());
        edit.updated_at_secs = 1_700_000_900;
        let updated = db.update_ssh_profile(&edit).unwrap();
        assert_eq!(updated.alias, "prod-api");
        assert_eq!(updated.port, 2200);
        assert_eq!(updated.auth_mode, AuthMode::Password);
        assert_eq!(updated.default_path, None);
        assert_eq!(updated.last_total_bytes, Some(100_000_000));
        assert_eq!(db.get_ssh_profile_by_alias("prod-web").unwrap(), None);

        // Update/scan-summary for nonexistent ID fails with NotFound.
        let mut missing = updated;
        missing.id = "does-not-exist".to_owned();
        assert_eq!(
            db.update_ssh_profile(&missing).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            db.update_ssh_profile_scan_summary("does-not-exist", 1, 1, 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );

        // Delete profile.
        assert!(db.delete_ssh_profile(&inserted_prod.id).unwrap());
        assert!(!db.delete_ssh_profile(&inserted_prod.id).unwrap());
        assert_eq!(db.list_ssh_profiles().unwrap().len(), 1);
    }

    #[test]
    fn webhook_config_crud_and_headers_json_validation() {
        let temp = tempfile::tempdir().unwrap();
        let db = StorageDb::open(temp.path().join("ruum.db")).unwrap();

        let def = db.load_webhook_config().unwrap();
        assert_eq!(def, WebhookConfig::default());
        assert_eq!(def.parsed_headers().unwrap(), BTreeMap::new());

        let valid = WebhookConfig {
            enabled: true,
            url: "https://hooks.example.com/ruum".to_owned(),
            headers_json: r#"{"Authorization":"Bearer secret","X-Env":"prod"}"#
                .to_owned(),
            timeout_secs: 0,
            updated_at_secs: 1_700_000_123,
        };
        db.save_webhook_config(&valid).unwrap();
        let loaded = db.load_webhook_config().unwrap();
        assert!(loaded.enabled);
        assert_eq!(loaded.url, "https://hooks.example.com/ruum");
        assert_eq!(loaded.timeout_secs, 1);
        let headers = loaded.parsed_headers().unwrap();
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some("Bearer secret")
        );
        assert_eq!(headers.get("X-Env").map(String::as_str), Some("prod"));

        // Invalid headers_json & URL payloads must be rejected.
        for bad_headers in [
            "not-json",
            "[1, 2, 3]",
            r#"{"X-Count": 42}"#,
            r#"{"Bad Header": "v"}"#,
            r#"{"X-Inject": "ok\r\nEvil: 1"}"#,
            r#"{"": "v"}"#,
        ] {
            let bad = WebhookConfig {
                headers_json: bad_headers.to_owned(),
                ..valid.clone()
            };
            assert_eq!(
                db.save_webhook_config(&bad).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "expected InvalidInput for headers_json={bad_headers}"
            );
        }

        let bad_scheme = WebhookConfig {
            url: "ftp://example.com/hook".to_owned(),
            ..valid
        };
        assert_eq!(
            db.save_webhook_config(&bad_scheme).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn ai_config_and_ai_state_crud_and_provider_mapping() {
        let temp = tempfile::tempdir().unwrap();
        let db = StorageDb::open(temp.path().join("ruum.db")).unwrap();

        let def_cfg = db.load_ai_config().unwrap();
        assert_eq!(def_cfg, AiConfig::default());
        assert!(def_cfg.auto_analyze_on_alert);
        assert_eq!(def_cfg.provider, AiCliProvider::Agy);

        for provider in AiCliProvider::ALL {
            let cfg = AiConfig {
                auto_analyze_on_alert: provider != AiCliProvider::Codex,
                provider,
                custom_command: "my-ai".to_owned(),
                extra_args: "--json".to_owned(),
                model: Some("gpt-5".to_owned()),
                ..AiConfig::default()
            };
            db.save_ai_config(&cfg).unwrap();
            assert_eq!(db.load_ai_config().unwrap(), cfg);
        }

        let empty_model = AiConfig {
            model: Some("   ".to_owned()),
            ..AiConfig::default()
        };
        db.save_ai_config(&empty_model).unwrap();
        assert_eq!(db.load_ai_config().unwrap().model, None);

        // AiState defaults & proposal serialization roundtrip.
        assert_eq!(db.load_ai_state().unwrap(), AiState::default());

        let proposal = CleanupProposal {
            timestamp_secs: 1_700_000_400,
            summary: "Clear cargo target cache".to_owned(),
            items: vec![ProposalItem::new(
                PathBuf::from("/tmp/target"),
                1_024_000,
                RemovalMode::Trash,
                Some("build cache".to_owned()),
                None,
            )],
            docker_targets: Vec::new(),
            root_path: None,
        };
        let state = AiState::from_proposal(&proposal, 1_700_000_401).unwrap();
        db.save_ai_state(&state).unwrap();
        let loaded_state = db.load_ai_state().unwrap();
        assert_eq!(loaded_state, state);
        assert_eq!(loaded_state.parse_proposal().unwrap(), Some(proposal));

        // Invalid JSON in ai_state must be rejected.
        let invalid_state = AiState {
            last_proposal_json: Some("{not-json".to_owned()),
            updated_at_secs: 1,
            ..AiState::default()
        };
        assert_eq!(
            db.save_ai_state(&invalid_state).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        // Migration adds api_protocol and api_base_url to legacy ai_config tables.
        let legacy_path = temp.path().join("legacy-ai.db");
        {
            let conn = Connection::open(&legacy_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE ai_config (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    auto_analyze_on_alert INTEGER NOT NULL DEFAULT 1,
                    provider TEXT NOT NULL DEFAULT 'agy',
                    custom_command TEXT NOT NULL DEFAULT '',
                    extra_args TEXT NOT NULL DEFAULT '',
                    model TEXT,
                    updated_at_secs INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO ai_config (
                    id, auto_analyze_on_alert, provider, custom_command,
                    extra_args, model, updated_at_secs
                ) VALUES (1, 1, 'agy', '', '', 'gpt-5', 42);",
            )
            .unwrap();
        }
        let migrated_db = StorageDb::open(&legacy_path).unwrap();
        let migrated = migrated_db.load_ai_config().unwrap();
        assert_eq!(migrated.provider, AiCliProvider::Agy);
        assert_eq!(migrated.model.as_deref(), Some("gpt-5"));
        assert_eq!(migrated.api_protocol, ApiProtocol::OpenAi);
        assert_eq!(migrated.api_base_url, "");

        assert!(migrated.setup_completed);

        assert_eq!(migrated.runtime_kind, None);
        assert_eq!(migrated.spec_id, "");
        assert_eq!(migrated.acp_session_mode, AcpSessionModeSetting::OneShot);
        assert_eq!(migrated.effective_runtime_kind(), AiRuntimeKind::Cli);
        assert_eq!(migrated.effective_spec_id(), "agy");

        let api_cfg = AiConfig {
            auto_analyze_on_alert: true,
            provider: AiCliProvider::Api,
            custom_command: String::new(),
            extra_args: String::new(),
            model: Some("claude-sonnet-4-6".to_owned()),
            api_protocol: ApiProtocol::Anthropic,
            api_base_url: "https://api.xiaomimimo.com/anthropic".to_owned(),
            setup_completed: true,
            updated_at_secs: 1_700_000_999,
            runtime_kind: Some(AiRuntimeKind::Adk),
            spec_id: "anthropic".to_owned(),
            acp_session_mode: AcpSessionModeSetting::OneShot,
        };
        migrated_db.save_ai_config(&api_cfg).unwrap();
        assert_eq!(migrated_db.load_ai_config().unwrap(), api_cfg);

        let acp_cfg = AiConfig {
            provider: AiCliProvider::Custom,
            runtime_kind: Some(AiRuntimeKind::Acp),
            spec_id: "claude".to_owned(),
            acp_session_mode: AcpSessionModeSetting::Persistent,
            setup_completed: true,
            ..AiConfig::default()
        };
        migrated_db.save_ai_config(&acp_cfg).unwrap();
        assert_eq!(migrated_db.load_ai_config().unwrap(), acp_cfg);
    }

    #[test]
    fn sqlite_table_check_constraints_enforced() {
        let temp = tempfile::tempdir().unwrap();
        let db = StorageDb::open(temp.path().join("ruum.db")).unwrap();
        let conn = db.conn.lock().unwrap();

        for singleton_insert in [
            "INSERT INTO app_settings (id) VALUES (2)",
            "INSERT INTO webhook_config (id) VALUES (2)",
            "INSERT INTO ai_config (id) VALUES (2)",
            "INSERT INTO ai_state (id) VALUES (2)",
            "INSERT INTO cloud_state (id) VALUES (2)",
            "INSERT INTO update_settings (id) VALUES (2)",
        ] {
            assert!(
                conn.execute(singleton_insert, []).is_err(),
                "singleton check should reject: {singleton_insert}"
            );
        }

        assert!(
            conn.execute(
                "INSERT INTO update_settings (id, channel) \
                 VALUES (1, 'nightly')",
                [],
            )
            .is_err(),
            "update_settings channel CHECK constraint must reject invalid value"
        );

        assert!(
            conn.execute(
                "INSERT INTO ssh_profiles \
                 (id, alias, host, port, username, auth_mode, \
                  created_at_secs, updated_at_secs) \
                 VALUES ('p1', 'srv', 'h', 22, 'u', 'bogus_mode', 1, 1)",
                [],
            )
            .is_err(),
            "auth_mode CHECK constraint must reject invalid value"
        );
        drop(conn);
    }

    #[test]
    fn concurrent_storage_and_watchdog_service_access_has_no_sqlite_busy() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("shared/ruum.db");
        let thread_count = 6_usize;
        let barrier = Arc::new(Barrier::new(thread_count));

        let mut handles = Vec::with_capacity(thread_count);
        for tid in 0..thread_count {
            let path = db_path.clone();
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                let db = StorageDb::open(&path).unwrap();
                let wd = db.watchdog().unwrap();

                for iter in 0_u64..10 {
                    let ts = 1_700_000_000 + (tid as u64) * 100 + iter;
                    db.save_app_settings(&AppSettings {
                        power_preset: "balanced".to_owned(),
                        default_depth: 3,
                        apparent_size: iter % 2 == 0,
                        include_hidden: true,
                        follow_system_appearance: true,
                        ssh_session_duration_minutes: 15 + iter,
                        updated_at_secs: ts,
                        ..AppSettings::default()
                    })
                    .unwrap();

                    let alias = format!("host-{tid}-{iter}");
                    let inserted = db
                        .add_ssh_profile(&SshProfile::new(
                            alias,
                            "127.0.0.1",
                            22,
                            "tester",
                            AuthMode::PrivateKey,
                        ))
                        .unwrap();
                    db.update_ssh_profile_scan_summary(
                        &inserted.id,
                        10_000 + iter,
                        2_000 + iter,
                        ts,
                    )
                    .unwrap();

                    db.save_webhook_config(&WebhookConfig {
                        enabled: true,
                        url: "https://example.invalid/hook".to_owned(),
                        headers_json: r#"{"X-Worker":"1"}"#.to_owned(),
                        timeout_secs: 5,
                        updated_at_secs: ts,
                    })
                    .unwrap();

                    db.save_ai_config(&AiConfig {
                        auto_analyze_on_alert: true,
                        provider: AiCliProvider::Agy,
                        custom_command: String::new(),
                        extra_args: String::new(),
                        model: None,
                        updated_at_secs: ts,
                        ..AiConfig::default()
                    })
                    .unwrap();

                    db.save_ai_state(&AiState {
                        last_proposal_json: Some(format!(
                            r#"{{"iter":{iter}}}"#
                        )),
                        updated_at_secs: ts,
                        ..AiState::default()
                    })
                    .unwrap();

                    wd.save_config(&WatchdogConfig {
                        enabled: true,
                        background_service: false,
                        min_free_gb: 15 + iter,
                        poll_interval_secs: 60,
                        cooldown_secs: 300,
                        updated_at_secs: ts,
                    })
                    .unwrap();
                    wd.save_state(&WatchdogState {
                        last_checked_secs: Some(ts),
                        last_triggered_secs: Some(ts),
                        last_triggered_threshold_gb: Some(15 + iter),
                    })
                    .unwrap();

                    assert!(
                        db.load_app_settings().unwrap().updated_at_secs > 0
                    );
                    assert!(!db.list_ssh_profiles().unwrap().is_empty());
                    assert!(wd.load_config().unwrap().min_free_gb >= 15);
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn webhook_endpoints_crud_validation_and_lookup() {
        let temp = tempfile::tempdir().unwrap();
        let db = StorageDb::open(temp.path().join("ruum.db")).unwrap();

        assert!(db.list_webhooks().unwrap().is_empty());

        let mut slack =
            WebhookEndpoint::new("slack-ops", "https://hooks.example.com/1");
        slack.headers_json = r#"{"Authorization":"Bearer s1"}"#.to_owned();
        slack.timeout_secs = 0; // clamped to 1
        let added_slack = db.add_webhook(&slack).unwrap();
        assert!(!added_slack.id.is_empty());
        assert_eq!(added_slack.name, "slack-ops");
        assert!(added_slack.enabled);
        assert_eq!(added_slack.timeout_secs, 1);

        let mut pager =
            WebhookEndpoint::new("alpha-pager", "http://127.0.0.1:8080/hook");
        pager.id = "ep-pager".to_owned();
        pager.enabled = false;
        let added_pager = db.add_webhook(&pager).unwrap();
        assert_eq!(added_pager.id, "ep-pager");
        assert!(!added_pager.enabled);

        // Lookup by id and by name.
        assert_eq!(
            db.get_webhook(&added_slack.id).unwrap(),
            Some(added_slack.clone())
        );
        assert_eq!(
            db.get_webhook("slack-ops").unwrap(),
            Some(added_slack.clone())
        );
        assert_eq!(db.get_webhook("missing").unwrap(), None);

        // Deterministic list ordering by name.
        let list = db.list_webhooks().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "alpha-pager");
        assert_eq!(list[1].name, "slack-ops");

        // Update endpoint.
        let mut edit = added_pager;
        edit.enabled = true;
        edit.name = "zeta-pager".to_owned();
        edit.timeout_secs = 25;
        let updated = db.update_webhook(&edit).unwrap();
        assert!(updated.enabled);
        assert_eq!(updated.name, "zeta-pager");
        assert_eq!(updated.timeout_secs, 25);

        // Validation rejects empty name, empty url, or bad headers.
        assert_eq!(
            db.add_webhook(&WebhookEndpoint::new(" ", "https://a.example/h"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            db.add_webhook(&WebhookEndpoint::new("bad-url", ""))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        // Delete endpoints.
        assert!(db.delete_webhook(&added_slack.id).unwrap());
        assert!(!db.delete_webhook(&added_slack.id).unwrap());
        assert_eq!(db.list_webhooks().unwrap().len(), 1);
        assert!(db.delete_webhook("ep-pager").unwrap());
        assert!(db.list_webhooks().unwrap().is_empty());
    }

    #[test]
    fn legacy_webhook_config_migrates_once_into_webhook_endpoints() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("legacy.db");

        // Seed a legacy-only database with webhook_config row id=1.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE webhook_config (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    enabled INTEGER NOT NULL DEFAULT 0,
                    url TEXT NOT NULL DEFAULT '',
                    headers_json TEXT NOT NULL DEFAULT '{}',
                    timeout_secs INTEGER NOT NULL DEFAULT 10,
                    updated_at_secs INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO webhook_config
                    (id, enabled, url, headers_json, timeout_secs, updated_at_secs)
                VALUES
                    (1, 1, 'https://legacy.example/hook', '{\"X-Old\":\"1\"}', 12, 500);",
            )
            .unwrap();
        }

        let db = StorageDb::open(&db_path).unwrap();
        let endpoints = db.list_webhooks().unwrap();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].id, DEFAULT_WEBHOOK_ID);
        assert_eq!(endpoints[0].name, DEFAULT_WEBHOOK_NAME);
        assert!(endpoints[0].enabled);
        assert_eq!(endpoints[0].url, "https://legacy.example/hook");
        assert_eq!(endpoints[0].headers_json, r#"{"X-Old":"1"}"#);
        assert_eq!(endpoints[0].timeout_secs, 12);
        assert_eq!(
            db.load_webhook_config().unwrap().url,
            "https://legacy.example/hook"
        );

        // Adding a second endpoint and deleting the migrated default must NOT
        // re-migrate on reopen.
        let second = db
            .add_webhook(&WebhookEndpoint::new(
                "secondary",
                "https://second.example/hook",
            ))
            .unwrap();
        assert!(db.delete_webhook(DEFAULT_WEBHOOK_ID).unwrap());
        drop(db);

        let reopened = StorageDb::open(&db_path).unwrap();
        let after = reopened.list_webhooks().unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, second.id);

        // Deleting the last endpoint clears legacy row so reopen stays empty.
        assert!(reopened.delete_webhook(&second.id).unwrap());
        drop(reopened);
        let reopened2 = StorageDb::open(&db_path).unwrap();
        assert!(reopened2.list_webhooks().unwrap().is_empty());
    }

    #[test]
    fn ai_state_prune_confirmed_paths_updates_and_clears_when_empty() {
        let temp = tempfile::tempdir().unwrap();
        let db = StorageDb::open(temp.path().join("ruum.db")).unwrap();

        let p1 = PathBuf::from("/tmp/cache/one");
        let p2 = PathBuf::from("/tmp/cache/two");
        let proposal = CleanupProposal {
            timestamp_secs: 1_700_000_000,
            summary: "Two cache dirs".to_owned(),
            items: vec![
                ProposalItem::new(
                    p1.clone(),
                    100,
                    RemovalMode::Trash,
                    None,
                    None,
                ),
                ProposalItem::new(
                    p2.clone(),
                    200,
                    RemovalMode::Trash,
                    None,
                    None,
                ),
            ],
            docker_targets: Vec::new(),
            root_path: None,
        };
        let state = AiState::from_proposal(&proposal, 1_700_000_000).unwrap();
        db.save_ai_state(&state).unwrap();

        let rem1 = db
            .prune_ai_state_paths(std::slice::from_ref(&p1), 1_700_000_100)
            .unwrap()
            .expect("one item should remain");
        assert_eq!(rem1.items.len(), 1);
        assert_eq!(rem1.items[0].path, p2);
        let reloaded = db.load_ai_state().unwrap();
        assert_eq!(reloaded.updated_at_secs, 1_700_000_100);
        assert_eq!(reloaded.parse_proposal().unwrap().unwrap().items.len(), 1);

        let rem2 = db
            .prune_ai_state_paths(std::slice::from_ref(&p2), 1_700_000_200)
            .unwrap();
        assert_eq!(rem2, None);
        let cleared = db.load_ai_state().unwrap();
        assert_eq!(cleared.last_proposal_json, None);
        assert_eq!(cleared.updated_at_secs, 1_700_000_200);
    }

    #[test]
    fn ssh_profiles_migrates_legacy_table_and_roundtrips_pending_script() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("legacy.db");

        // Seed a legacy 12-column ssh_profiles table without pending_* columns.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE ssh_profiles (
                    id TEXT PRIMARY KEY,
                    alias TEXT NOT NULL UNIQUE,
                    host TEXT NOT NULL,
                    port INTEGER NOT NULL DEFAULT 22,
                    username TEXT NOT NULL,
                    auth_mode TEXT NOT NULL,
                    default_path TEXT,
                    last_total_bytes INTEGER,
                    last_available_bytes INTEGER,
                    last_scanned_secs INTEGER,
                    created_at_secs INTEGER NOT NULL,
                    updated_at_secs INTEGER NOT NULL
                );
                INSERT INTO ssh_profiles (
                    id, alias, host, port, username, auth_mode, default_path,
                    last_total_bytes, last_available_bytes, last_scanned_secs,
                    created_at_secs, updated_at_secs
                ) VALUES (
                    'legacy-1', 'prod', '10.0.0.10', 22, 'deploy',
                    'private_key', '~', 1000, 200, 50, 10, 20
                );",
            )
            .unwrap();
        }

        // Opening twice must be idempotent and preserve existing rows.
        let db = StorageDb::open(&db_path).unwrap();
        drop(db);
        let db = StorageDb::open(&db_path).unwrap();

        let loaded = db.get_ssh_profile_by_id("legacy-1").unwrap().unwrap();
        assert_eq!(loaded.alias, "prod");
        assert_eq!(loaded.pending_script_path, None);
        assert_eq!(loaded.pending_script_items, None);
        assert_eq!(loaded.pending_reclaim_bytes, None);
        assert_eq!(loaded.pending_created_secs, None);

        let script = temp.path().join("cleanup-scripts/prod-123.sh");
        db.set_ssh_profile_pending_script(
            "legacy-1",
            &script,
            4,
            2_048_000,
            1_700_000_123,
        )
        .unwrap();

        let with_pending =
            db.get_ssh_profile_by_id("legacy-1").unwrap().unwrap();
        assert_eq!(
            with_pending.pending_script_path.as_deref(),
            Some(script.to_string_lossy().as_ref())
        );
        assert_eq!(with_pending.pending_script_items, Some(4));
        assert_eq!(with_pending.pending_reclaim_bytes, Some(2_048_000));
        assert_eq!(with_pending.pending_created_secs, Some(1_700_000_123));

        // Updating profile metadata preserves pending script fields.
        let mut edited = with_pending;
        edited.host = "10.0.0.11".to_owned();
        let after_edit = db.update_ssh_profile(&edited).unwrap();
        assert_eq!(
            after_edit.pending_script_path.as_deref(),
            Some(script.to_string_lossy().as_ref())
        );
        assert_eq!(after_edit.pending_script_items, Some(4));

        // Clearing resets all four fields to None.
        db.clear_ssh_profile_pending_script("legacy-1").unwrap();
        let cleared = db.get_ssh_profile("prod").unwrap().unwrap();
        assert_eq!(cleared.pending_script_path, None);
        assert_eq!(cleared.pending_script_items, None);
        assert_eq!(cleared.pending_reclaim_bytes, None);
        assert_eq!(cleared.pending_created_secs, None);

        // Missing profile returns NotFound.
        let err = db
            .set_ssh_profile_pending_script("missing", &script, 1, 10, 1)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let err2 = db.clear_ssh_profile_pending_script("missing").unwrap_err();
        assert_eq!(err2.kind(), io::ErrorKind::NotFound);
    }

    fn with_contended_write_lock(
        db_path: &Path,
        hold: Duration,
        op: impl FnOnce(),
    ) {
        let lock_path = db_path.to_path_buf();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let lock_conn = Connection::open(&lock_path).unwrap();
            lock_conn
                .execute_batch("PRAGMA busy_timeout = 5000;")
                .unwrap();
            lock_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(hold);
            lock_conn.execute_batch("COMMIT;").unwrap();
        });
        locked_rx.recv().unwrap();
        op();
        handle.join().unwrap();
    }

    #[test]
    fn retry_on_busy_recovers_from_transient_busy_and_locked() {
        let mut attempts = 0_usize;
        let value = retry_on_busy(|| {
            attempts += 1;
            if attempts <= 42 {
                let code = if attempts.is_multiple_of(2) {
                    rusqlite::ffi::SQLITE_LOCKED
                } else {
                    rusqlite::ffi::SQLITE_BUSY
                };
                Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(code),
                    Some("transient lock".to_owned()),
                ))
            } else {
                Ok(77_u32)
            }
        })
        .unwrap();
        assert_eq!(value, 77);
        assert_eq!(attempts, 43);
    }

    #[test]
    fn retry_on_busy_passes_through_non_busy_error_immediately() {
        let mut attempts = 0_usize;
        let err = retry_on_busy::<()>(|| {
            attempts += 1;
            Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
                Some("UNIQUE constraint failed: ssh_profiles.alias".to_owned()),
            ))
        })
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn retry_on_busy_with_timeout_expires_after_deadline() {
        let started = Instant::now();
        let mut attempts = 0_usize;
        let err =
            retry_on_busy_with_timeout::<()>(Duration::from_millis(60), || {
                attempts += 1;
                Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some("always busy".to_owned()),
                ))
            })
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert!(attempts >= 2);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn prune_ai_state_paths_returns_io_error_without_retrying() {
        let mut attempts = 0_usize;
        let err = retry_on_busy_io::<()>(|| {
            attempts += 1;
            Err(DbOpError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid json",
            )))
        })
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let temp = tempfile::tempdir().unwrap();
        let db = StorageDb::open(temp.path().join("ruum.db")).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO ai_state (id, last_proposal_json, updated_at_secs)
                 VALUES (1, '{corrupt', 1)",
                [],
            )
            .unwrap();
        }
        let started = Instant::now();
        let prune_err = db
            .prune_ai_state_paths(&[PathBuf::from("/tmp/cache/one")], 10)
            .unwrap_err();
        assert_eq!(prune_err.kind(), io::ErrorKind::InvalidData);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn save_app_settings_retries_on_sqlite_busy_with_zero_busy_timeout() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("ruum.db");
        let db = StorageDb::open(&db_path).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch("PRAGMA busy_timeout = 0;").unwrap();
        }

        let settings = AppSettings {
            power_preset: "aggressive".to_owned(),
            default_depth: 4,
            apparent_size: true,
            include_hidden: false,
            follow_system_appearance: false,
            theme_mode: ThemeMode::Dark,
            ssh_session_duration_minutes: 20,
            updated_at_secs: 1_700_000_555,
            ..AppSettings::default()
        };
        with_contended_write_lock(&db_path, Duration::from_millis(120), || {
            db.save_app_settings(&settings).unwrap();
        });
        assert_eq!(db.load_app_settings().unwrap(), settings);
    }

    #[test]
    fn save_webhook_config_retries_on_sqlite_busy_with_zero_busy_timeout() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("ruum.db");
        let db = StorageDb::open(&db_path).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch("PRAGMA busy_timeout = 0;").unwrap();
        }

        let cfg = WebhookConfig {
            enabled: true,
            url: "https://hooks.example.com/busy".to_owned(),
            headers_json: r#"{"X-Test":"1"}"#.to_owned(),
            timeout_secs: 7,
            updated_at_secs: 1_700_000_666,
        };
        with_contended_write_lock(&db_path, Duration::from_millis(120), || {
            db.save_webhook_config(&cfg).unwrap();
        });
        assert_eq!(db.load_webhook_config().unwrap(), cfg);
    }

    #[test]
    fn prune_ai_state_paths_retries_on_sqlite_busy_with_zero_busy_timeout() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("ruum.db");
        let db = StorageDb::open(&db_path).unwrap();

        let p1 = PathBuf::from("/tmp/cache/prune-one");
        let p2 = PathBuf::from("/tmp/cache/prune-two");
        let proposal = CleanupProposal {
            timestamp_secs: 1_700_000_000,
            summary: "Busy contention prune".to_owned(),
            items: vec![
                ProposalItem::new(
                    p1.clone(),
                    128,
                    RemovalMode::Trash,
                    None,
                    None,
                ),
                ProposalItem::new(
                    p2.clone(),
                    256,
                    RemovalMode::Trash,
                    None,
                    None,
                ),
            ],
            docker_targets: Vec::new(),
            root_path: None,
        };
        let state = AiState::from_proposal(&proposal, 1_700_000_000).unwrap();
        db.save_ai_state(&state).unwrap();

        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch("PRAGMA busy_timeout = 0;").unwrap();
        }

        let mut remaining = None;
        with_contended_write_lock(&db_path, Duration::from_millis(120), || {
            remaining = db
                .prune_ai_state_paths(std::slice::from_ref(&p1), 1_700_000_777)
                .unwrap();
        });
        let rem = remaining.expect("second item should remain");
        assert_eq!(rem.items.len(), 1);
        assert_eq!(rem.items[0].path, p2);
        let loaded = db.load_ai_state().unwrap();
        assert_eq!(loaded.updated_at_secs, 1_700_000_777);
    }

    #[test]
    fn update_settings_defaults_normalization_and_roundtrip() {
        let temp = tempfile::tempdir().unwrap();
        let db = StorageDb::open(temp.path().join("ruum.db")).unwrap();

        let defaults = db.load_update_settings().unwrap();
        assert_eq!(defaults, UpdateSettings::default());
        assert!(defaults.auto_check);
        assert_eq!(defaults.channel, UpdateChannel::Stable);
        assert!(defaults.client_id.is_empty());
        assert!(defaults.send_client_id);
        assert_eq!(defaults.skipped_version, None);
        assert_eq!(defaults.last_checked_at_secs, 0);
        assert_eq!(defaults.updated_at_secs, 0);

        assert_eq!(
            "stable".parse::<UpdateChannel>().unwrap(),
            UpdateChannel::Stable
        );
        assert_eq!(
            "BETA".parse::<UpdateChannel>().unwrap(),
            UpdateChannel::Beta
        );
        assert!("nightly".parse::<UpdateChannel>().is_err());
        assert_eq!(UpdateChannel::Stable.to_string(), "stable");
        assert_eq!(UpdateChannel::Beta.to_string(), "beta");

        let custom = UpdateSettings {
            auto_check: false,
            channel: UpdateChannel::Beta,
            client_id: "  cid-123  ".to_owned(),
            send_client_id: false,
            skipped_version: Some("   ".to_owned()),
            last_checked_at_secs: 1_700_000_100,
            updated_at_secs: 1_700_000_200,
        };
        db.save_update_settings(&custom).unwrap();

        let loaded = db.load_update_settings().unwrap();
        assert_eq!(
            loaded,
            UpdateSettings {
                auto_check: false,
                channel: UpdateChannel::Beta,
                client_id: "cid-123".to_owned(),
                send_client_id: false,
                skipped_version: None,
                last_checked_at_secs: 1_700_000_100,
                updated_at_secs: 1_700_000_200,
            }
        );

        let with_skip = UpdateSettings {
            skipped_version: Some(" 0.3.0-beta.1 ".to_owned()),
            updated_at_secs: 1_700_000_300,
            ..loaded
        };
        db.save_update_settings(&with_skip).unwrap();
        assert_eq!(
            db.load_update_settings()
                .unwrap()
                .skipped_version
                .as_deref(),
            Some("0.3.0-beta.1")
        );
    }

    #[test]
    fn ensure_update_client_id_is_lazy_valid_uuid_v4_and_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let db = StorageDb::open(temp.path().join("ruum.db")).unwrap();

        // Loading before ensure leaves client_id empty.
        assert!(db.load_update_settings().unwrap().client_id.is_empty());

        let first = db.ensure_update_client_id().unwrap();
        let parsed = uuid::Uuid::parse_str(&first).expect("valid UUID");
        assert_eq!(parsed.get_version_num(), 4);

        let second = db.ensure_update_client_id().unwrap();
        assert_eq!(second, first);

        // Concurrent callers converge on the exact same UUIDv4.
        let db_path = temp.path().join("ruum.db");
        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let p = db_path.clone();
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let d = StorageDb::open(&p).unwrap();
                b.wait();
                d.ensure_update_client_id().unwrap()
            }));
        }
        for h in handles {
            assert_eq!(h.join().unwrap(), first);
        }
    }

    #[test]
    fn save_update_settings_and_ensure_client_id_retry_on_sqlite_busy() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("ruum.db");
        let db = StorageDb::open(&db_path).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute_batch("PRAGMA busy_timeout = 0;").unwrap();
        }

        let mut ensured = String::new();
        with_contended_write_lock(&db_path, Duration::from_millis(120), || {
            ensured = db.ensure_update_client_id().unwrap();
        });
        assert_eq!(
            uuid::Uuid::parse_str(&ensured).unwrap().get_version_num(),
            4
        );

        let updated = UpdateSettings {
            auto_check: false,
            channel: UpdateChannel::Beta,
            client_id: ensured.clone(),
            send_client_id: false,
            skipped_version: Some("0.2.3".to_owned()),
            last_checked_at_secs: 1_700_000_800,
            updated_at_secs: 1_700_000_801,
        };
        with_contended_write_lock(&db_path, Duration::from_millis(120), || {
            db.save_update_settings(&updated).unwrap();
        });
        assert_eq!(db.load_update_settings().unwrap(), updated);
        assert_eq!(db.ensure_update_client_id().unwrap(), ensured);
    }

    #[test]
    fn ai_state_migrates_error_columns_and_preserves_proposal_on_error() {
        let temp = tempfile::tempdir().unwrap();
        let legacy_path = temp.path().join("legacy-ai-state.db");

        let old_proposal = CleanupProposal {
            timestamp_secs: 1_700_000_100,
            summary: "Existing proposal".to_owned(),
            items: vec![ProposalItem::new(
                PathBuf::from("/tmp/old-cache"),
                2048,
                RemovalMode::Trash,
                Some("stale cache".to_owned()),
                None,
            )],
            docker_targets: Vec::new(),
            root_path: None,
        };
        let old_json = serde_json::to_string(&old_proposal).unwrap();

        {
            let conn = Connection::open(&legacy_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE ai_state (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    last_proposal_json TEXT,
                    updated_at_secs INTEGER NOT NULL DEFAULT 0
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO ai_state (id, last_proposal_json, updated_at_secs)
                 VALUES (1, ?1, 1700000100)",
                params![old_json],
            )
            .unwrap();
        }

        // Opening twice must be idempotent and keep existing proposal intact.
        let db = StorageDb::open(&legacy_path).unwrap();
        drop(db);
        let db = StorageDb::open(&legacy_path).unwrap();

        let migrated = db.load_ai_state().unwrap();
        assert_eq!(
            migrated.last_proposal_json.as_deref(),
            Some(old_json.as_str())
        );
        assert_eq!(migrated.last_error, None);
        assert_eq!(migrated.last_error_at_secs, None);
        assert_eq!(migrated.updated_at_secs, 1_700_000_100);

        // Recording an error preserves existing last_proposal_json and collapses
        // multi-line text onto a single line.
        db.record_ai_error("line 1 failed\n  line 2 detail", 1_700_000_500)
            .unwrap();
        let after_err = db.load_ai_state().unwrap();
        assert_eq!(
            after_err.last_proposal_json.as_deref(),
            Some(old_json.as_str())
        );
        assert_eq!(
            after_err.last_error.as_deref(),
            Some("line 1 failed line 2 detail")
        );
        assert_eq!(after_err.last_error_at_secs, Some(1_700_000_500));
        assert_eq!(after_err.updated_at_secs, 1_700_000_500);

        // Errors longer than 160 chars are truncated cleanly while keeping proposal.
        let long_err = "e".repeat(220);
        db.record_ai_error(&long_err, 1_700_000_600).unwrap();
        let after_long = db.load_ai_state().unwrap();
        let recorded = after_long.last_error.as_deref().unwrap();
        assert!(recorded.chars().count() <= 160);
        assert!(!recorded.contains('\n'));
        assert_eq!(after_long.last_error_at_secs, Some(1_700_000_600));
        assert_eq!(
            after_long.last_proposal_json.as_deref(),
            Some(old_json.as_str())
        );

        // Saving a new proposal clears last_error and last_error_at_secs.
        let new_proposal = CleanupProposal {
            timestamp_secs: 1_700_000_700,
            summary: "Fresh proposal".to_owned(),
            items: Vec::new(),
            docker_targets: Vec::new(),
            root_path: None,
        };
        let fresh_state =
            AiState::from_proposal(&new_proposal, 1_700_000_700).unwrap();
        db.save_ai_state(&fresh_state).unwrap();
        let cleared = db.load_ai_state().unwrap();
        assert_eq!(cleared.last_error, None);
        assert_eq!(cleared.last_error_at_secs, None);
        assert_eq!(cleared.parse_proposal().unwrap(), Some(new_proposal));

        // clear_ai_error clears error without dropping existing proposal.
        db.record_ai_error("temporary remote timeout", 1_700_000_800)
            .unwrap();
        assert!(db.load_ai_state().unwrap().last_error.is_some());
        db.clear_ai_error(1_700_000_900).unwrap();
        let after_clear = db.load_ai_state().unwrap();
        assert_eq!(after_clear.last_error, None);
        assert_eq!(after_clear.last_error_at_secs, None);
        assert!(after_clear.last_proposal_json.is_some());

        // Recording an error on an empty ai_state row creates row id=1 safely.
        let empty_db = StorageDb::open(temp.path().join("empty.db")).unwrap();
        empty_db
            .record_ai_error("initial failure", 1_700_001_000)
            .unwrap();
        let empty_loaded = empty_db.load_ai_state().unwrap();
        assert_eq!(empty_loaded.last_proposal_json, None);
        assert_eq!(empty_loaded.last_error.as_deref(), Some("initial failure"));
        assert_eq!(empty_loaded.last_error_at_secs, Some(1_700_001_000));
    }

    #[test]
    fn app_settings_migrates_legacy_table_and_roundtrips_background_fields() {
        let temp = tempfile::tempdir().unwrap();
        let legacy_path = temp.path().join("legacy_settings.db");

        {
            let conn = Connection::open(&legacy_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE app_settings (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    power_preset TEXT NOT NULL DEFAULT 'balanced',
                    default_depth INTEGER NOT NULL DEFAULT 3,
                    apparent_size INTEGER NOT NULL DEFAULT 0,
                    include_hidden INTEGER NOT NULL DEFAULT 1,
                    follow_system_appearance INTEGER NOT NULL DEFAULT 1,
                    ssh_session_duration_minutes INTEGER NOT NULL DEFAULT 15,
                    updated_at_secs INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO app_settings (
                    id, power_preset, default_depth, apparent_size,
                    include_hidden, follow_system_appearance,
                    ssh_session_duration_minutes, updated_at_secs
                ) VALUES (1, 'miser', 4, 1, 0, 0, 25, 1700000123);",
            )
            .unwrap();
        }

        // Opening twice must be idempotent and retain existing preferences
        // while supplying default background / tray values.
        let db = StorageDb::open(&legacy_path).unwrap();
        drop(db);
        let db = StorageDb::open(&legacy_path).unwrap();

        let migrated = db.load_app_settings().unwrap();
        assert_eq!(migrated.power_preset, "miser");
        assert_eq!(migrated.default_depth, 4);
        assert!(migrated.apparent_size);
        assert!(!migrated.include_hidden);
        assert!(!migrated.follow_system_appearance);
        assert_eq!(migrated.theme_mode, ThemeMode::Dark);
        assert_eq!(migrated.ssh_session_duration_minutes, 25);
        assert!(migrated.close_to_background);
        assert!(!migrated.launch_at_login);
        assert!(!migrated.tray_show_disk_space);
        assert_eq!(migrated.updated_at_secs, 1_700_000_123);

        let updated = AppSettings {
            theme_mode: ThemeMode::Light,
            close_to_background: false,
            launch_at_login: true,
            tray_show_disk_space: true,
            updated_at_secs: 1_700_000_999,
            ..migrated
        };
        db.save_app_settings(&updated).unwrap();
        let reloaded = db.load_app_settings().unwrap();
        assert_eq!(reloaded.theme_mode, ThemeMode::Light);
        assert!(!reloaded.follow_system_appearance);
        assert!(!reloaded.close_to_background);
        assert!(reloaded.launch_at_login);
        assert!(reloaded.tray_show_disk_space);
        assert_eq!(reloaded.updated_at_secs, 1_700_000_999);
    }

    #[test]
    fn ai_config_setup_completed_defaults_and_legacy_migration() {
        let temp = tempfile::tempdir().unwrap();

        // Fresh DB defaults setup_completed to false.
        let fresh_db = StorageDb::open(temp.path().join("fresh.db")).unwrap();
        let fresh_cfg = fresh_db.load_ai_config().unwrap();
        assert!(!fresh_cfg.setup_completed);

        // Save setup_completed = true and verify roundtrip.
        let completed_cfg = AiConfig {
            setup_completed: true,
            provider: AiCliProvider::RuumCloud,
            updated_at_secs: 1_700_000_010,
            ..AiConfig::default()
        };
        fresh_db.save_ai_config(&completed_cfg).unwrap();
        assert_eq!(fresh_db.load_ai_config().unwrap(), completed_cfg);

        // Legacy DB with untouched default row stays setup_completed = false.
        let untouched_path = temp.path().join("legacy-untouched.db");
        {
            let conn = Connection::open(&untouched_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE ai_config (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    auto_analyze_on_alert INTEGER NOT NULL DEFAULT 1,
                    provider TEXT NOT NULL DEFAULT 'agy',
                    custom_command TEXT NOT NULL DEFAULT '',
                    extra_args TEXT NOT NULL DEFAULT '',
                    model TEXT,
                    api_protocol TEXT NOT NULL DEFAULT 'openai',
                    api_base_url TEXT NOT NULL DEFAULT '',
                    updated_at_secs INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO ai_config (id) VALUES (1);",
            )
            .unwrap();
        }
        let untouched_db = StorageDb::open(&untouched_path).unwrap();
        assert!(!untouched_db.load_ai_config().unwrap().setup_completed);

        // Legacy DBs matching any configured signal migrate to setup_completed = true.
        let cases = [
            (
                "updated_at",
                "INSERT INTO ai_config (id, updated_at_secs) VALUES (1, 10)",
            ),
            (
                "provider",
                "INSERT INTO ai_config (id, provider) VALUES (1, 'pi')",
            ),
            (
                "custom_command",
                "INSERT INTO ai_config (id, custom_command) VALUES (1, 'my-cli')",
            ),
            (
                "extra_args",
                "INSERT INTO ai_config (id, extra_args) VALUES (1, '--fast')",
            ),
            (
                "model",
                "INSERT INTO ai_config (id, model) VALUES (1, 'gpt-5')",
            ),
            (
                "api_protocol",
                "INSERT INTO ai_config (id, api_protocol) VALUES (1, 'anthropic')",
            ),
            (
                "api_base_url",
                "INSERT INTO ai_config (id, api_base_url) VALUES (1, 'https://api.example.com')",
            ),
            (
                "auto_analyze_off",
                "INSERT INTO ai_config (id, auto_analyze_on_alert) VALUES (1, 0)",
            ),
        ];
        for (name, insert_sql) in cases {
            let db_path = temp.path().join(format!("legacy-{name}.db"));
            {
                let conn = Connection::open(&db_path).unwrap();
                conn.execute_batch(
                    "CREATE TABLE ai_config (
                        id INTEGER PRIMARY KEY CHECK (id = 1),
                        auto_analyze_on_alert INTEGER NOT NULL DEFAULT 1,
                        provider TEXT NOT NULL DEFAULT 'agy',
                        custom_command TEXT NOT NULL DEFAULT '',
                        extra_args TEXT NOT NULL DEFAULT '',
                        model TEXT,
                        api_protocol TEXT NOT NULL DEFAULT 'openai',
                        api_base_url TEXT NOT NULL DEFAULT '',
                        updated_at_secs INTEGER NOT NULL DEFAULT 0
                    );",
                )
                .unwrap();
                conn.execute(insert_sql, []).unwrap();
            }
            let db = StorageDb::open(&db_path).unwrap();
            assert!(
                db.load_ai_config().unwrap().setup_completed,
                "legacy case `{name}` should migrate setup_completed = true"
            );
            // Re-opening must be idempotent even if explicitly reset to false.
            let mut reset = db.load_ai_config().unwrap();
            reset.setup_completed = false;
            db.save_ai_config(&reset).unwrap();
            drop(db);
            let reopened = StorageDb::open(&db_path).unwrap();
            assert!(
                !reopened.load_ai_config().unwrap().setup_completed,
                "reopen must not clobber explicit setup_completed = false"
            );
        }
    }

    #[test]
    fn cloud_state_crud_install_salt_and_base_url_validation() {
        let temp = tempfile::tempdir().unwrap();
        let db = StorageDb::open(temp.path().join("cloud.db")).unwrap();

        let def = db.load_cloud_state().unwrap();
        assert_eq!(def.gateway_base_url, DEFAULT_CLOUD_GATEWAY_BASE_URL);
        assert_eq!(def.device_id, None);
        assert_eq!(def.plans_json, None);
        assert_eq!(def.plans_cached_at_secs, 0);
        assert_eq!(def.install_salt, None);
        assert_eq!(def.token_expires_at_secs, 0);

        let salt1 = db.ensure_install_salt().unwrap();
        assert_eq!(salt1.len(), 64);
        assert!(
            salt1
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );
        let salt2 = db.ensure_install_salt().unwrap();
        assert_eq!(salt1, salt2);

        let updated = CloudState {
            gateway_base_url: "http://127.0.0.1:8787".to_owned(),
            device_id: Some("dev_0123456789abcdef0123456789abcdef".to_owned()),
            subject_id: Some("sub_123".to_owned()),
            access_token: Some("jwt.token.here".to_owned()),
            token_expires_at_secs: 1_700_000_900,
            entitlement_json: Some(r#"{"isPaid":false}"#.to_owned()),
            models_json: Some(r#"{"data":[]}"#.to_owned()),
            selected_model_id: Some("ruum-free".to_owned()),
            plans_json: Some(r#"{"capabilityStatus":"ENABLED"}"#.to_owned()),
            plans_cached_at_secs: 1_700_000_050,
            install_salt: Some(salt1),
            last_synced_at_secs: 1_700_000_100,
            updated_at_secs: 1_700_000_100,
        };
        db.save_cloud_state(&updated).unwrap();
        assert_eq!(db.load_cloud_state().unwrap(), updated);

        // Allowed URLs.
        assert_eq!(
            validate_cloud_base_url("https://ruum-api.jsonlee12138.com/")
                .unwrap(),
            "https://ruum-api.jsonlee12138.com"
        );
        assert_eq!(
            validate_cloud_base_url("http://127.0.0.1:8787").unwrap(),
            "http://127.0.0.1:8787"
        );
        assert_eq!(
            validate_cloud_base_url("http://localhost:8787/").unwrap(),
            "http://localhost:8787"
        );
        assert_eq!(
            validate_cloud_base_url("http://[::1]:8787").unwrap(),
            "http://[::1]:8787"
        );

        // Rejected URLs.
        for bad in [
            "",
            "   ",
            "http://example.com",
            "http://192.168.1.10:8787",
            "ftp://ruum-api.jsonlee12138.com",
            "https://user:pass@ruum-api.jsonlee12138.com",
            "https://ruum-api.jsonlee12138.com?q=1",
        ] {
            assert!(
                validate_cloud_base_url(bad).is_err(),
                "expected URL validation failure for `{bad}`"
            );
        }
    }

    #[test]
    fn cloud_state_migrates_legacy_table_and_roundtrips_plans_cache() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("legacy-cloud.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE cloud_state (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    gateway_base_url TEXT NOT NULL DEFAULT 'https://ruum-api.jsonlee12138.com',
                    device_id TEXT,
                    subject_id TEXT,
                    access_token TEXT,
                    token_expires_at_secs INTEGER NOT NULL DEFAULT 0,
                    entitlement_json TEXT,
                    models_json TEXT,
                    selected_model_id TEXT,
                    install_salt TEXT,
                    last_synced_at_secs INTEGER NOT NULL DEFAULT 0,
                    updated_at_secs INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO cloud_state (
                    id, gateway_base_url, device_id, subject_id, selected_model_id
                ) VALUES (
                    1, 'https://ruum-api.jsonlee12138.com', 'dev_legacy',
                    'sub_legacy', 'ruum-pro'
                );",
            )
            .unwrap();
        }

        let db = StorageDb::open(&db_path).unwrap();
        let loaded = db.load_cloud_state().unwrap();
        assert_eq!(loaded.device_id.as_deref(), Some("dev_legacy"));
        assert_eq!(loaded.subject_id.as_deref(), Some("sub_legacy"));
        assert_eq!(loaded.selected_model_id.as_deref(), Some("ruum-pro"));
        assert_eq!(loaded.plans_json, None);
        assert_eq!(loaded.plans_cached_at_secs, 0);

        let mut updated = loaded;
        updated.plans_json =
            Some("  {\"capabilityStatus\":\"ENABLED\"}  ".to_owned());
        updated.plans_cached_at_secs = 1_700_123_456;
        db.save_cloud_state(&updated).unwrap();

        let reloaded = db.load_cloud_state().unwrap();
        assert_eq!(
            reloaded.plans_json.as_deref(),
            Some("{\"capabilityStatus\":\"ENABLED\"}")
        );
        assert_eq!(reloaded.plans_cached_at_secs, 1_700_123_456);

        // Re-opening must be idempotent and preserve cached plans.
        drop(db);
        let reopened = StorageDb::open(&db_path).unwrap();
        let after_reopen = reopened.load_cloud_state().unwrap();
        assert_eq!(
            after_reopen.plans_json.as_deref(),
            Some("{\"capabilityStatus\":\"ENABLED\"}")
        );
        assert_eq!(after_reopen.plans_cached_at_secs, 1_700_123_456);

        // Blank plans_json normalizes to None.
        let mut cleared = after_reopen;
        cleared.plans_json = Some("   \n\t ".to_owned());
        cleared.plans_cached_at_secs = 0;
        reopened.save_cloud_state(&cleared).unwrap();
        assert_eq!(reopened.load_cloud_state().unwrap().plans_json, None);
    }

    #[test]
    fn ai_state_prune_confirmed_targets_retains_docker_and_clears_when_empty() {
        use crate::docker_adapter::DockerCleanTarget;

        let p1 = PathBuf::from("/tmp/cache/one");
        let proposal = CleanupProposal {
            timestamp_secs: 100,
            summary: "Mixed".to_owned(),
            items: vec![ProposalItem::new(
                p1.clone(),
                100,
                RemovalMode::Trash,
                None,
                None,
            )],
            docker_targets: vec![DockerCleanTarget::BuildCache],
            root_path: Some(PathBuf::from("/tmp")),
        };
        let mut state = AiState::from_proposal(&proposal, 100).unwrap();

        // Removing the only file item keeps the proposal because BuildCache remains.
        let rem = state
            .prune_confirmed_paths(std::slice::from_ref(&p1), 110)
            .unwrap()
            .expect("docker target must keep proposal alive");
        assert!(rem.items.is_empty());
        assert_eq!(rem.docker_targets, vec![DockerCleanTarget::BuildCache]);
        assert!(state.last_proposal_json.is_some());

        // Removing the remaining Docker target clears last_proposal_json.
        let after = state
            .prune_confirmed_targets(&[], &[DockerCleanTarget::BuildCache], 120)
            .unwrap();
        assert_eq!(after, None);
        assert_eq!(state.last_proposal_json, None);
    }
}
