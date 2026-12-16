//! Watchdog configuration, persistent state and proposal models.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::confirm::removal_mode_serde;
use crate::docker_adapter::DockerCleanTarget;
use crate::i18n::Locale;
use crate::removal::RemovalMode;

/// Minimum allowable free-space threshold in gigabytes.
pub const MIN_FREE_GB_FLOOR: u64 = 1;

/// Default free-space threshold in gigabytes.
pub const DEFAULT_MIN_FREE_GB: u64 = 20;

/// Minimum allowable watchdog polling interval in seconds.
pub const MIN_POLL_INTERVAL_SECS: u64 = 30;

/// Default watchdog polling interval in seconds (5 minutes).
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 300;

/// Minimum allowable notification / AI analysis cooldown in seconds (5 minutes).
pub const MIN_COOLDOWN_SECS: u64 = 300;

/// Default notification / AI analysis cooldown in seconds (6 hours).
pub const DEFAULT_COOLDOWN_SECS: u64 = 21_600;

/// Supported AI providers (external CLI assistants and direct API mode).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AiCliProvider {
    #[serde(rename = "ruum-cloud", alias = "ruum_cloud")]
    RuumCloud,
    Pi,
    #[default]
    Agy,
    Codex,
    Custom,
    Api,
}

impl AiCliProvider {
    /// All available providers for UI and iteration.
    pub const ALL: [Self; 6] = [
        Self::RuumCloud,
        Self::Agy,
        Self::Pi,
        Self::Codex,
        Self::Custom,
        Self::Api,
    ];

    /// Canonical short identifier.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::RuumCloud => "ruum-cloud",
            Self::Pi => "pi",
            Self::Agy => "agy",
            Self::Codex => "codex",
            Self::Custom => "custom",
            Self::Api => "api",
        }
    }

    /// Parse an AI provider from its canonical short identifier.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "ruum-cloud" | "ruum_cloud" => Some(Self::RuumCloud),
            "pi" => Some(Self::Pi),
            "agy" => Some(Self::Agy),
            "codex" => Some(Self::Codex),
            "custom" => Some(Self::Custom),
            "api" => Some(Self::Api),
            _ => None,
        }
    }

    /// Human-friendly display label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        self.label_in(Locale::En)
    }

    /// Localized display label for this AI provider.
    #[must_use]
    pub const fn label_in(self, locale: Locale) -> &'static str {
        match (self, locale) {
            (Self::RuumCloud, Locale::En) => "Ruum Cloud AI (Built-in)",
            (Self::RuumCloud, Locale::Zh) => "Ruum 云端 AI（内置）",
            (Self::RuumCloud, Locale::Ja) => "Ruum クラウド AI（内蔵）",
            (Self::RuumCloud, Locale::Ko) => "Ruum 클라우드 AI (내장)",
            (Self::Pi, _) => "Pi",
            (Self::Agy, _) => "Agy",
            (Self::Codex, _) => "Codex",
            (Self::Custom, Locale::En) => "Custom",
            (Self::Custom, Locale::Zh) => "自定义",
            (Self::Custom, Locale::Ja) => "カスタム",
            (Self::Custom, Locale::Ko) => "사용자 지정",
            (Self::Api, _) => "API",
        }
    }
}

/// Wire protocol spoken when [`AiCliProvider::Api`] is selected.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub enum ApiProtocol {
    #[default]
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "gemini")]
    Gemini,
}

impl ApiProtocol {
    /// All supported direct API wire protocols.
    pub const ALL: [Self; 3] = [Self::OpenAi, Self::Anthropic, Self::Gemini];

    /// Canonical lowercase identifier stored in `SQLite` and JSON.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }

    /// Parse a wire protocol from its identifier (`openai`, `anthropic`, or
    /// `gemini`).
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "openai" => Some(Self::OpenAi),
            "anthropic" => Some(Self::Anthropic),
            "gemini" | "google" => Some(Self::Gemini),
            _ => None,
        }
    }

    /// Official default base URL for this wire protocol.
    #[must_use]
    pub const fn default_base_url(self) -> &'static str {
        match self {
            Self::OpenAi => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
            Self::Gemini => "https://generativelanguage.googleapis.com",
        }
    }

    /// Human-friendly display label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        self.label_in(Locale::En)
    }

    /// Localized display label for this protocol.
    #[must_use]
    pub const fn label_in(self, _locale: Locale) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::Anthropic => "Claude",
            Self::Gemini => "Gemini",
        }
    }
}

/// High-level execution runtime family selected in AI configuration.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AiRuntimeKind {
    /// In-process ADK runtime (Ruum Cloud or direct API protocols).
    #[default]
    Adk,
    /// Headless external CLI assistant.
    Cli,
    /// Agent Client Protocol agent.
    Acp,
}

impl AiRuntimeKind {
    /// All supported runtime families for iteration.
    pub const ALL: [Self; 3] = [Self::Adk, Self::Cli, Self::Acp];

    /// Canonical lowercase identifier stored in `SQLite` and JSON.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Adk => "adk",
            Self::Cli => "cli",
            Self::Acp => "acp",
        }
    }

    /// Parse a runtime family identifier case-insensitively.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "adk" | "api" => Some(Self::Adk),
            "cli" => Some(Self::Cli),
            "acp" => Some(Self::Acp),
            _ => None,
        }
    }

    /// Human-friendly display label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        self.label_in(Locale::En)
    }

    /// Localized display label for this runtime family.
    #[must_use]
    pub const fn label_in(self, locale: Locale) -> &'static str {
        match (self, locale) {
            (Self::Adk, _) => "API / ADK",
            (Self::Cli, _) => "CLI",
            (Self::Acp, _) => "ACP",
        }
    }
}

/// Session reuse mode when running an ACP agent.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AcpSessionModeSetting {
    /// Start a fresh isolated ACP session per request.
    #[default]
    OneShot,
    /// Keep a persistent ACP session warm across requests.
    Persistent,
}

impl AcpSessionModeSetting {
    /// All supported ACP session modes.
    pub const ALL: [Self; 2] = [Self::OneShot, Self::Persistent];

    /// Canonical lowercase identifier stored in `SQLite` and JSON.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::OneShot => "one_shot",
            Self::Persistent => "persistent",
        }
    }

    /// Parse an ACP session mode identifier case-insensitively.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "one_shot" | "one-shot" | "oneshot" | "" => Some(Self::OneShot),
            "persistent" => Some(Self::Persistent),
            _ => None,
        }
    }

    /// Human-friendly display label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        self.label_in(Locale::En)
    }

    /// Localized display label for this session mode.
    #[must_use]
    pub const fn label_in(self, locale: Locale) -> &'static str {
        match (self, locale) {
            (Self::OneShot, Locale::En) => "One-shot",
            (Self::OneShot, Locale::Zh) => "单次隔离",
            (Self::OneShot, Locale::Ja) => "ワンショット",
            (Self::OneShot, Locale::Ko) => "일회성",
            (Self::Persistent, Locale::En) => "Persistent",
            (Self::Persistent, Locale::Zh) => "持久会话",
            (Self::Persistent, Locale::Ja) => "永続セッション",
            (Self::Persistent, Locale::Ko) => "영구 세션",
        }
    }
}

/// Watchdog background monitoring configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchdogConfig {
    pub enabled: bool,
    pub background_service: bool,
    pub min_free_gb: u64,
    pub poll_interval_secs: u64,
    pub cooldown_secs: u64,
    pub ai_auto_analyze: bool,
    pub ai_provider: AiCliProvider,
    pub custom_command: String,
    pub extra_args: String,
    pub model: Option<String>,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            background_service: false,
            min_free_gb: DEFAULT_MIN_FREE_GB,
            poll_interval_secs: DEFAULT_POLL_INTERVAL_SECS,
            cooldown_secs: DEFAULT_COOLDOWN_SECS,
            ai_auto_analyze: true,
            ai_provider: AiCliProvider::default(),
            custom_command: String::new(),
            extra_args: String::new(),
            model: None,
        }
    }
}

impl WatchdogConfig {
    /// Normalize threshold and interval to safe minimum bounds.
    #[must_use]
    pub fn normalized(&self) -> Self {
        let mut cfg = self.clone();
        if cfg.min_free_gb < MIN_FREE_GB_FLOOR {
            cfg.min_free_gb = MIN_FREE_GB_FLOOR;
        }
        if cfg.poll_interval_secs < MIN_POLL_INTERVAL_SECS {
            cfg.poll_interval_secs = MIN_POLL_INTERVAL_SECS;
        }
        if cfg.cooldown_secs < MIN_COOLDOWN_SECS {
            cfg.cooldown_secs = MIN_COOLDOWN_SECS;
        }
        cfg
    }
}

/// A single proposed path to clean up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalItem {
    pub path: PathBuf,
    pub bytes: u64,
    #[serde(with = "removal_mode_serde")]
    pub mode: RemovalMode,
    pub reason: Option<String>,
    pub git_warning: Option<String>,
}

impl ProposalItem {
    #[must_use]
    pub const fn new(
        path: PathBuf,
        bytes: u64,
        mode: RemovalMode,
        reason: Option<String>,
        git_warning: Option<String>,
    ) -> Self {
        Self {
            path,
            bytes,
            mode,
            reason,
            git_warning,
        }
    }
}

/// A structured proposal generated by AI CLI analysis.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupProposal {
    pub timestamp_secs: u64,
    pub summary: String,
    pub items: Vec<ProposalItem>,
    #[serde(default)]
    pub docker_targets: Vec<DockerCleanTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_path: Option<PathBuf>,
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    crate::removal::normalize(dunce::simplified(path))
}

fn docker_target_matches(
    left: &DockerCleanTarget,
    right: &DockerCleanTarget,
) -> bool {
    match (left, right) {
        (DockerCleanTarget::BuildCache, DockerCleanTarget::BuildCache) => true,
        (
            DockerCleanTarget::Container { id: a, .. },
            DockerCleanTarget::Container { id: b, .. },
        ) => a == b,
        (
            DockerCleanTarget::Image {
                id: a_id,
                reference: a_ref,
                ..
            },
            DockerCleanTarget::Image {
                id: b_id,
                reference: b_ref,
                ..
            },
        ) => {
            a_id == b_id
                && match (a_ref.as_deref(), b_ref.as_deref()) {
                    (Some(ar), Some(br)) => ar == br,
                    _ => true,
                }
        }
        _ => false,
    }
}

impl CleanupProposal {
    /// Remove proposed items whose path matches or is nested under any path in
    /// `removed_paths`. Returns the number of pruned items.
    pub fn prune_paths(&mut self, removed_paths: &[PathBuf]) -> usize {
        if removed_paths.is_empty() || self.items.is_empty() {
            return 0;
        }
        let normalized_removed: Vec<PathBuf> = removed_paths
            .iter()
            .map(|p| normalize_lexical_path(p))
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        if normalized_removed.is_empty() {
            return 0;
        }
        let before = self.items.len();
        self.items.retain(|item| {
            let item_norm = normalize_lexical_path(&item.path);
            !normalized_removed
                .iter()
                .any(|rem| item_norm == *rem || item_norm.starts_with(rem))
        });
        before.saturating_sub(self.items.len())
    }

    /// Remove cleaned Docker targets from `docker_targets`. Returns the number
    /// of pruned entries.
    pub fn prune_docker_targets(
        &mut self,
        removed_targets: &[DockerCleanTarget],
    ) -> usize {
        if removed_targets.is_empty() || self.docker_targets.is_empty() {
            return 0;
        }
        let before = self.docker_targets.len();
        self.docker_targets.retain(|target| {
            !removed_targets
                .iter()
                .any(|rem| docker_target_matches(target, rem))
        });
        before.saturating_sub(self.docker_targets.len())
    }
}

/// Persistent runtime state of the watchdog.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchdogState {
    pub last_checked_secs: Option<u64>,
    pub last_triggered_secs: Option<u64>,
    pub last_triggered_threshold_gb: Option<u64>,
    pub last_proposal: Option<CleanupProposal>,
}

fn config_dir_for(
    is_macos: bool,
    is_windows: bool,
    home: Option<PathBuf>,
    appdata: Option<PathBuf>,
    xdg_config_home: Option<PathBuf>,
) -> Option<PathBuf> {
    if is_macos {
        home.map(|h| h.join("Library/Application Support/ruum"))
    } else if is_windows {
        appdata
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| home.map(|h| h.join("AppData").join("Roaming")))
            .map(|base| base.join("ruum"))
    } else {
        xdg_config_home
            .filter(|p| {
                !p.as_os_str().is_empty()
                    && (p.is_absolute() || p.to_string_lossy().starts_with('/'))
            })
            .or_else(|| home.map(|h| h.join(".config")))
            .map(|base| base.join("ruum"))
    }
}

/// Cross-platform base configuration directory for ruum:
/// `<config_dir>/ruum`
#[must_use]
pub fn config_dir() -> Option<PathBuf> {
    config_dir_for(
        cfg!(target_os = "macos"),
        cfg!(windows),
        std::env::home_dir(),
        std::env::var_os("APPDATA").map(PathBuf::from),
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
    )
}

/// Path to `watchdog.json`.
#[must_use]
pub fn watchdog_config_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("watchdog.json"))
}

/// Path to `watchdog-state.json`.
#[must_use]
pub fn watchdog_state_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("watchdog-state.json"))
}

/// Path to `watchdog.pid`.
#[must_use]
pub fn watchdog_pid_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("watchdog.pid"))
}

/// Path to `ipc.token`.
#[must_use]
pub fn ipc_token_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("ipc.token"))
}

const SHARING_RETRY_BACKOFFS_MS: [u64; 5] = [10, 20, 40, 80, 160];

fn is_transient_sharing_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
        || err.raw_os_error() == Some(32)
}

fn persist_with_retry(
    mut temp: tempfile::NamedTempFile,
    path: &Path,
) -> io::Result<()> {
    for delay_ms in SHARING_RETRY_BACKOFFS_MS {
        match temp.persist(path) {
            Ok(_) => return Ok(()),
            Err(persist_err) => {
                if !is_transient_sharing_error(&persist_err.error) {
                    return Err(persist_err.error);
                }
                temp = persist_err.file;
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
        }
    }
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn read_to_string_with_retry(path: &Path) -> io::Result<String> {
    for delay_ms in SHARING_RETRY_BACKOFFS_MS {
        match fs::read_to_string(path) {
            Ok(content) => return Ok(content),
            Err(err) if is_transient_sharing_error(&err) => {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            Err(err) => return Err(err),
        }
    }
    fs::read_to_string(path)
}

/// Atomically load watchdog configuration, falling back to defaults if absent.
pub fn load_config(path: &Path) -> io::Result<WatchdogConfig> {
    match read_to_string_with_retry(path) {
        Ok(content) => {
            let cfg: WatchdogConfig = serde_json::from_str(&content)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(cfg.normalized())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            Ok(WatchdogConfig::default())
        }
        Err(err) => Err(err),
    }
}

/// Atomically save watchdog configuration using a sibling temporary file.
pub fn save_config(path: &Path, config: &WatchdogConfig) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "no parent directory")
    })?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut temp, config)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    persist_with_retry(temp, path)
}

/// Atomically load watchdog state, falling back to empty state if absent.
pub fn load_state(path: &Path) -> io::Result<WatchdogState> {
    match read_to_string_with_retry(path) {
        Ok(content) => {
            let state: WatchdogState = serde_json::from_str(&content)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(state)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            Ok(WatchdogState::default())
        }
        Err(err) => Err(err),
    }
}

/// Atomically save watchdog state using a sibling temporary file.
pub fn save_state(path: &Path, state: &WatchdogState) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "no parent directory")
    })?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut temp, state)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    persist_with_retry(temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_and_normalization() {
        let def = WatchdogConfig::default();
        assert!(!def.enabled);
        assert!(!def.background_service);
        assert_eq!(def.min_free_gb, DEFAULT_MIN_FREE_GB);
        assert_eq!(def.poll_interval_secs, DEFAULT_POLL_INTERVAL_SECS);
        assert_eq!(def.cooldown_secs, DEFAULT_COOLDOWN_SECS);
        assert!(def.ai_auto_analyze);
        assert_eq!(def.ai_provider, AiCliProvider::Agy);
        assert_eq!(def.custom_command, "");
        assert_eq!(def.extra_args, "");
        assert_eq!(def.model, None);

        // Clamping to floor values
        let zeroed = WatchdogConfig {
            min_free_gb: 0,
            poll_interval_secs: 5,
            cooldown_secs: 0,
            ..def
        };
        let norm = zeroed.normalized();
        assert_eq!(norm.min_free_gb, MIN_FREE_GB_FLOOR);
        assert_eq!(norm.poll_interval_secs, MIN_POLL_INTERVAL_SECS);
        assert_eq!(norm.cooldown_secs, MIN_COOLDOWN_SECS);

        let low_cooldown = WatchdogConfig {
            cooldown_secs: 60,
            ..WatchdogConfig::default()
        };
        assert_eq!(low_cooldown.normalized().cooldown_secs, MIN_COOLDOWN_SECS);
    }

    #[test]
    fn ai_cli_provider_properties() {
        for provider in AiCliProvider::ALL {
            let json = serde_json::to_string(&provider).unwrap();
            let parsed: AiCliProvider = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, provider);
            assert_eq!(json, format!("\"{}\"", provider.id()));
            assert!(!provider.label().is_empty());
        }
    }

    #[test]
    fn config_atomic_save_and_load() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("nested/watchdog.json");

        // Absent file returns default
        let loaded = load_config(&path).unwrap();
        assert_eq!(loaded, WatchdogConfig::default());

        // Modify and save
        let custom = WatchdogConfig {
            enabled: true,
            min_free_gb: 42,
            ai_provider: AiCliProvider::Pi,
            custom_command: "my-pi".to_string(),
            ..WatchdogConfig::default()
        };
        save_config(&path, &custom).unwrap();

        let reloaded = load_config(&path).unwrap();
        assert_eq!(reloaded, custom);

        // Corrupt file fails with InvalidData
        fs::write(&path, "not-valid-json").unwrap();
        assert_eq!(
            load_config(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn state_atomic_save_and_load() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("nested/watchdog-state.json");

        let loaded = load_state(&path).unwrap();
        assert_eq!(loaded, WatchdogState::default());

        let proposal = CleanupProposal {
            timestamp_secs: 1_700_000_000,
            summary: "Reclaim build artifacts".to_string(),
            items: vec![ProposalItem::new(
                PathBuf::from("/home/user/rust-thing/target"),
                1024 * 1024 * 500,
                RemovalMode::Trash,
                Some("cargo build cache".to_string()),
                None,
            )],
            docker_targets: Vec::new(),
            root_path: None,
        };
        let state = WatchdogState {
            last_checked_secs: Some(1_700_000_100),
            last_triggered_secs: Some(1_700_000_100),
            last_triggered_threshold_gb: Some(20),
            last_proposal: Some(proposal),
        };
        save_state(&path, &state).unwrap();

        let reloaded = load_state(&path).unwrap();
        assert_eq!(reloaded, state);
    }

    #[test]
    fn partial_legacy_json_preserves_fields_and_defaults_missing() {
        let cfg: WatchdogConfig =
            serde_json::from_str(r#"{"enabled":true,"min_free_gb":15}"#)
                .unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.min_free_gb, 15);
        assert_eq!(cfg.cooldown_secs, DEFAULT_COOLDOWN_SECS);
        assert_eq!(cfg.poll_interval_secs, DEFAULT_POLL_INTERVAL_SECS);
        assert!(cfg.ai_auto_analyze);

        let state: WatchdogState =
            serde_json::from_str(r#"{"last_checked_secs":123}"#).unwrap();
        assert_eq!(state.last_checked_secs, Some(123));
        assert_eq!(state.last_triggered_secs, None);
        assert_eq!(state.last_triggered_threshold_gb, None);
        assert_eq!(state.last_proposal, None);
    }

    #[test]
    fn config_dir_and_paths() {
        if let Some(dir) = config_dir() {
            assert!(dir.ends_with("ruum"));
            assert_eq!(
                watchdog_config_path().unwrap(),
                dir.join("watchdog.json")
            );
            assert_eq!(
                watchdog_state_path().unwrap(),
                dir.join("watchdog-state.json")
            );
            assert_eq!(watchdog_pid_path().unwrap(), dir.join("watchdog.pid"));
            assert_eq!(ipc_token_path().unwrap(), dir.join("ipc.token"));
        }
    }

    #[test]
    fn config_dir_for_covers_all_platforms_and_fallbacks() {
        let home = Some(PathBuf::from("/users/tester"));
        assert_eq!(
            config_dir_for(true, false, home.clone(), None, None),
            Some(PathBuf::from(
                "/users/tester/Library/Application Support/ruum"
            ))
        );
        assert_eq!(
            config_dir_for(
                false,
                true,
                home.clone(),
                Some(PathBuf::from("C:/AppData/Roaming")),
                None
            ),
            Some(PathBuf::from("C:/AppData/Roaming/ruum"))
        );
        assert_eq!(
            config_dir_for(
                false,
                true,
                home.clone(),
                Some(PathBuf::new()),
                None
            ),
            Some(PathBuf::from("/users/tester/AppData/Roaming/ruum"))
        );
        assert_eq!(
            config_dir_for(
                false,
                false,
                home.clone(),
                None,
                Some(PathBuf::from("/custom/xdg"))
            ),
            Some(PathBuf::from("/custom/xdg/ruum"))
        );
        assert_eq!(
            config_dir_for(false, false, home, None, None),
            Some(PathBuf::from("/users/tester/.config/ruum"))
        );
    }

    #[test]
    fn cleanup_proposal_prune_paths_handles_exact_nested_and_siblings() {
        let mut proposal = CleanupProposal {
            timestamp_secs: 100,
            summary: "test".to_owned(),
            items: vec![
                ProposalItem::new(
                    PathBuf::from("/tmp/cache/a"),
                    10,
                    RemovalMode::Trash,
                    None,
                    None,
                ),
                ProposalItem::new(
                    PathBuf::from("/tmp/cache/a/nested.bin"),
                    20,
                    RemovalMode::Trash,
                    None,
                    None,
                ),
                ProposalItem::new(
                    PathBuf::from("/tmp/cache2/keep"),
                    30,
                    RemovalMode::Trash,
                    None,
                    None,
                ),
            ],
            docker_targets: Vec::new(),
            root_path: None,
        };

        // Sibling directory `/tmp/cache/a` must not prune `/tmp/cache2/keep`.
        let pruned = proposal.prune_paths(&[PathBuf::from("/tmp/cache/a/")]);
        assert_eq!(pruned, 2);
        assert_eq!(proposal.items.len(), 1);
        assert_eq!(proposal.items[0].path, PathBuf::from("/tmp/cache2/keep"));

        // Empty removed list is a no-op.
        assert_eq!(proposal.prune_paths(&[]), 0);
        assert_eq!(proposal.items.len(), 1);

        // Removing the remaining item empties items.
        assert_eq!(
            proposal.prune_paths(&[PathBuf::from("/tmp/cache2/keep")]),
            1
        );
        assert!(proposal.items.is_empty());
    }

    #[test]
    fn cleanup_proposal_docker_targets_legacy_json_compat() {
        use crate::docker_adapter::DockerCleanTarget;

        let legacy_json = r#"{
            "timestamp_secs": 42,
            "summary": "Legacy proposal",
            "items": []
        }"#;
        let legacy: CleanupProposal =
            serde_json::from_str(legacy_json).expect("legacy json");
        assert!(legacy.docker_targets.is_empty());

        let with_docker = CleanupProposal {
            timestamp_secs: 42,
            summary: "With docker".to_owned(),
            items: Vec::new(),
            docker_targets: vec![
                DockerCleanTarget::Container {
                    id: "abcdef123456".to_owned(),
                    name: "old-app".to_owned(),
                },
                DockerCleanTarget::Image {
                    id: "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned(),
                    reference: Some("alpine:3.18".to_owned()),
                    dangling: false,
                },
                DockerCleanTarget::BuildCache,
            ],
            root_path: None,
        };
        let encoded = serde_json::to_string(&with_docker).expect("serialize");
        let decoded: CleanupProposal =
            serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, with_docker);
    }

    #[test]
    fn transient_sharing_error_classification() {
        let perm = io::Error::new(io::ErrorKind::PermissionDenied, "locked");
        assert!(is_transient_sharing_error(&perm));

        let sharing = io::Error::from_raw_os_error(32);
        assert!(is_transient_sharing_error(&sharing));

        let not_found = io::Error::new(io::ErrorKind::NotFound, "missing");
        assert!(!is_transient_sharing_error(&not_found));

        let invalid = io::Error::new(io::ErrorKind::InvalidInput, "bad path");
        assert!(!is_transient_sharing_error(&invalid));
    }

    #[test]
    fn persist_and_read_with_retry_roundtrip_state() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("watchdog-state.json");

        // Absent file falls back to default state without error.
        let initial = load_state(&state_path).unwrap();
        assert_eq!(initial, WatchdogState::default());

        let state1 = WatchdogState {
            last_checked_secs: Some(1_700_000_010),
            last_triggered_secs: Some(1_700_000_000),
            last_triggered_threshold_gb: Some(25),
            last_proposal: None,
        };
        save_state(&state_path, &state1).unwrap();
        assert_eq!(load_state(&state_path).unwrap(), state1);

        // Overwrite existing target via persist_with_retry.
        let mut temp = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        let state2 = WatchdogState {
            last_checked_secs: Some(1_700_000_099),
            ..state1
        };
        serde_json::to_writer_pretty(&mut temp, &state2).unwrap();
        persist_with_retry(temp, &state_path).unwrap();

        let raw = read_to_string_with_retry(&state_path).unwrap();
        assert!(raw.contains("1700000099"));
        assert_eq!(load_state(&state_path).unwrap(), state2);
    }

    #[test]
    fn api_provider_and_protocol_ids_and_defaults() {
        assert_eq!(AiCliProvider::Api.id(), "api");
        assert_eq!(AiCliProvider::from_id("API"), Some(AiCliProvider::Api));
        assert_eq!(AiCliProvider::Api.label_in(Locale::En), "API");
        assert_eq!(AiCliProvider::Api.label_in(Locale::Zh), "API");

        assert_eq!(ApiProtocol::default(), ApiProtocol::OpenAi);
        assert_eq!(ApiProtocol::OpenAi.id(), "openai");
        assert_eq!(ApiProtocol::Anthropic.id(), "anthropic");
        assert_eq!(ApiProtocol::Gemini.id(), "gemini");
        assert_eq!(ApiProtocol::from_id("OpenAI"), Some(ApiProtocol::OpenAi));
        assert_eq!(
            ApiProtocol::from_id("anthropic"),
            Some(ApiProtocol::Anthropic)
        );
        assert_eq!(ApiProtocol::from_id("gemini"), Some(ApiProtocol::Gemini));
        assert_eq!(ApiProtocol::from_id("google"), Some(ApiProtocol::Gemini));
        assert_eq!(ApiProtocol::from_id("unknown"), None);
        assert_eq!(
            ApiProtocol::OpenAi.default_base_url(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            ApiProtocol::Anthropic.default_base_url(),
            "https://api.anthropic.com"
        );
        assert_eq!(
            ApiProtocol::Gemini.default_base_url(),
            "https://generativelanguage.googleapis.com"
        );
        for proto in ApiProtocol::ALL {
            let encoded = serde_json::to_string(&proto).unwrap();
            assert_eq!(encoded, format!("\"{}\"", proto.id()));
            let decoded: ApiProtocol = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, proto);
            assert!(!proto.label_in(Locale::En).is_empty());
        }

        assert_eq!(AiRuntimeKind::from_id("ADK"), Some(AiRuntimeKind::Adk));
        assert_eq!(AiRuntimeKind::from_id("cli"), Some(AiRuntimeKind::Cli));
        assert_eq!(AiRuntimeKind::from_id("ACP"), Some(AiRuntimeKind::Acp));
        assert_eq!(AiRuntimeKind::from_id("bad"), None);
        assert_eq!(
            AcpSessionModeSetting::from_id("one_shot"),
            Some(AcpSessionModeSetting::OneShot)
        );
        assert_eq!(
            AcpSessionModeSetting::from_id("persistent"),
            Some(AcpSessionModeSetting::Persistent)
        );
        assert_eq!(AcpSessionModeSetting::from_id("invalid"), None);
    }

    #[test]
    fn ruum_cloud_provider_id_aliases_and_labels() {
        assert_eq!(AiCliProvider::ALL.len(), 6);
        assert!(AiCliProvider::ALL.contains(&AiCliProvider::RuumCloud));
        assert_eq!(AiCliProvider::RuumCloud.id(), "ruum-cloud");
        assert_eq!(
            AiCliProvider::from_id("ruum-cloud"),
            Some(AiCliProvider::RuumCloud)
        );
        assert_eq!(
            AiCliProvider::from_id("RUUM_CLOUD"),
            Some(AiCliProvider::RuumCloud)
        );
        assert_eq!(
            serde_json::from_str::<AiCliProvider>("\"ruum_cloud\"").unwrap(),
            AiCliProvider::RuumCloud
        );
        assert_eq!(
            AiCliProvider::RuumCloud.label_in(Locale::En),
            "Ruum Cloud AI (Built-in)"
        );
        assert_eq!(
            AiCliProvider::RuumCloud.label_in(Locale::Zh),
            "Ruum 云端 AI（内置）"
        );
    }

    #[test]
    fn cleanup_proposal_prune_docker_targets_and_root_path_serde() {
        use crate::docker_adapter::DockerCleanTarget;

        let shared_id = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned();
        let mut proposal = CleanupProposal {
            timestamp_secs: 42,
            summary: "Docker tags".to_owned(),
            items: Vec::new(),
            docker_targets: vec![
                DockerCleanTarget::Image {
                    id: shared_id.clone(),
                    reference: Some("repo/app:v1".to_owned()),
                    dangling: false,
                },
                DockerCleanTarget::Image {
                    id: shared_id.clone(),
                    reference: Some("repo/app:v2".to_owned()),
                    dangling: false,
                },
                DockerCleanTarget::BuildCache,
            ],
            root_path: Some(PathBuf::from("/Volumes/Work")),
        };

        let encoded = serde_json::to_string(&proposal).unwrap();
        assert!(encoded.contains("\"/Volumes/Work\""));
        let decoded: CleanupProposal = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, proposal);

        let removed =
            proposal.prune_docker_targets(&[DockerCleanTarget::Image {
                id: shared_id,
                reference: Some("repo/app:v1".to_owned()),
                dangling: false,
            }]);
        assert_eq!(removed, 1);
        assert_eq!(proposal.docker_targets.len(), 2);
    }
}
