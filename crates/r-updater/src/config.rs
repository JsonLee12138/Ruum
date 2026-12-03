//! Configuration and app identity descriptors for [`crate::Updater`].

use std::fmt;
use std::io;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Default automatic background update check interval (24 hours).
pub const UPDATE_CHECK_INTERVAL_SECS: u64 = 86_400;

/// Release channel preference stored in user settings and query parameters.
///
/// Semantics follow the opt-in beta model (like mobile OS beta updates):
/// - [`Self::Stable`]: only stable releases (`stable`).
/// - [`Self::Beta`]: allow pre-release beta builds **in addition to** newer
///   stable releases (`max_semver(stable, beta)`).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

impl UpdateChannel {
    /// Canonical lowercase wire representation (`"stable"` or `"beta"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
        }
    }

    /// Return `true` when pre-release beta updates are allowed alongside
    /// newer stable releases.
    #[must_use]
    pub const fn includes_beta(self) -> bool {
        matches!(self, Self::Beta)
    }

    /// Construct from a boolean opt-in flag (`true` -> `Beta`, `false` -> `Stable`).
    #[must_use]
    pub const fn from_include_beta(include_beta: bool) -> Self {
        if include_beta {
            Self::Beta
        } else {
            Self::Stable
        }
    }
}

impl fmt::Display for UpdateChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for UpdateChannel {
    type Err = io::Error;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "stable" => Ok(Self::Stable),
            "beta" => Ok(Self::Beta),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "unknown update channel `{other}`; expected stable or beta"
                ),
            )),
        }
    }
}

/// Application-specific identity and packaging metadata used by `r-updater`.
///
/// Keeping all product names, bundle layouts, environment prefixes, header
/// prefixes, and installer metadata in this struct makes `r-updater` usable by
/// any Rust desktop (Tauri, GPUI, iced, egui) or CLI application.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppIdentity {
    /// Lowercase product slug (e.g. `"ruum"` or `"acme"`).
    pub app_name: String,
    /// Optional headless CLI binary basename without `.exe` (e.g. `Some("ruum")`).
    /// For single-binary GUI apps (such as many Tauri apps), set this to `None`
    /// or the same name as `gui_bin_name`.
    pub cli_bin_name: Option<String>,
    /// Desktop GUI binary basename without `.exe` (e.g. `"ruum-gui"` or `"acme"`).
    pub gui_bin_name: String,
    /// macOS `.app` bundle directory name (e.g. `"ruum.app"` or `"Acme.app"`).
    pub macos_app_bundle: String,
    /// Expected executable inside `<macos_app_bundle>/Contents/MacOS/`.
    pub macos_bundle_exe: String,
    /// Linux `.desktop` entry filename (e.g. `"ruum.desktop"`).
    pub linux_desktop_file: String,
    /// Windows `%LOCALAPPDATA%\Programs\<subdir>\bin` and `%ProgramFiles%\<subdir>\`
    /// directory name.
    pub windows_install_subdir: String,
    /// Optional Inno Setup `Uninstall` registry subkey relative to `HKCU`/`HKLM`,
    /// e.g. `Software\Microsoft\Windows\CurrentVersion\Uninstall\{GUID}_is1`.
    pub windows_inno_uninstall_key: Option<String>,
    /// Optional MSI marker registry key queried via `reg.exe query <key> /v installed`.
    pub windows_msi_registry_key: Option<String>,
    /// Uppercase environment variable prefix (e.g. `"RUUM"` -> `RUUM_UPDATE_BASE_URL`,
    /// `RUUM_NO_UPDATE_CHECK`, `RUUM_CHANNEL`).
    pub env_prefix: String,
    /// HTTP header prefix matching the update Worker (e.g. `"X-Ruum"` ->
    /// `X-Ruum-Signature`, `X-Ruum-Client-Id`, `X-Ruum-Channel`,
    /// `X-Ruum-Channel-Policy`).
    pub header_prefix: String,
    /// Default update service base URL (e.g. `"https://updates.example.com"`).
    pub default_base_url: String,
    /// Default base64-encoded 32-byte Ed25519 verifying key.
    pub default_public_key: String,
    /// Default GitHub `"owner/repo"` slug for fallback manifest/asset fetches.
    pub default_github_repo: String,
    /// Optional Arch Linux AUR package name for `yay -S <pkg>` hints.
    pub arch_aur_package: Option<String>,
    /// User-Agent product prefix (e.g. `"ruum"` -> `ruum/0.2.7`).
    pub user_agent_prefix: String,
}

impl AppIdentity {
    /// Build a sensible default identity for a standard desktop app (including
    /// single-binary Tauri apps where CLI and GUI share one binary name).
    #[must_use]
    pub fn simple(
        app_name: impl Into<String>,
        default_base_url: impl Into<String>,
        default_public_key: impl Into<String>,
        default_github_repo: impl Into<String>,
    ) -> Self {
        let slug = app_name.into();
        let env_prefix = slug
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect::<String>();
        let mut chars = slug.chars();
        let header_suffix = chars.next().map_or_else(
            || "App".to_owned(),
            |first| {
                let mut s = first.to_uppercase().to_string();
                s.push_str(chars.as_str());
                s
            },
        );
        Self {
            cli_bin_name: Some(slug.clone()),
            gui_bin_name: slug.clone(),
            macos_app_bundle: format!("{slug}.app"),
            macos_bundle_exe: slug.clone(),
            linux_desktop_file: format!("{slug}.desktop"),
            windows_install_subdir: slug.clone(),
            windows_inno_uninstall_key: None,
            windows_msi_registry_key: None,
            env_prefix,
            header_prefix: format!("X-{header_suffix}"),
            default_base_url: default_base_url.into(),
            default_public_key: default_public_key.into(),
            default_github_repo: default_github_repo.into(),
            arch_aur_package: None,
            user_agent_prefix: slug.clone(),
            app_name: slug,
        }
    }

    #[must_use]
    pub fn env_var_name(&self, suffix: &str) -> String {
        format!("{}_{suffix}", self.env_prefix)
    }

    #[must_use]
    pub fn header_name(&self, suffix: &str) -> String {
        format!("{}-{suffix}", self.header_prefix)
    }

    #[must_use]
    pub fn header_name_lower(&self, suffix: &str) -> String {
        self.header_name(suffix).to_ascii_lowercase()
    }

    #[must_use]
    pub fn cli_or_gui_bin(&self) -> &str {
        self.cli_bin_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.gui_bin_name)
    }

    #[must_use]
    pub fn exe_is_cli_binary(&self, exe_path: &std::path::Path) -> bool {
        let Some(cli) = self.cli_bin_name.as_deref() else {
            return false;
        };
        if cli.eq_ignore_ascii_case(&self.gui_bin_name) {
            return false;
        }
        let cli_exe = format!("{cli}.exe");
        exe_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| {
                name.eq_ignore_ascii_case(cli)
                    || name.eq_ignore_ascii_case(&cli_exe)
            })
    }
}
