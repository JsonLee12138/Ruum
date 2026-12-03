//! Shared types, DTOs, subprocess traits, and lifecycle hooks for `r-updater`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::config::{AppIdentity, UpdateChannel};
use crate::platform::UpdateFactory;

/// Operating system family for update detection and execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateOs {
    MacOs,
    Linux,
    Windows,
}

impl UpdateOs {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MacOs => "macos",
            Self::Linux => "linux",
            Self::Windows => "windows",
        }
    }
}

/// CPU architecture for update asset selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateArch {
    Aarch64,
    X86_64,
}

impl UpdateArch {
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_arch = "aarch64") {
            Self::Aarch64
        } else {
            Self::X86_64
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Aarch64 => "aarch64",
            Self::X86_64 => "x86_64",
        }
    }
}

/// Detected installation form determining update strategy and asset key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallKind {
    MacAppBundle,
    WindowsInno,
    WindowsMsi,
    WindowsPortable,
    LinuxAppImage,
    LinuxTarball,
    LinuxSystemPackage,
    CliStandalone,
    Development,
}

impl InstallKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MacAppBundle => "mac_app_bundle",
            Self::WindowsInno => "windows_inno",
            Self::WindowsMsi => "windows_msi",
            Self::WindowsPortable => "windows_portable",
            Self::LinuxAppImage => "linux_appimage",
            Self::LinuxTarball => "linux_tarball",
            Self::LinuxSystemPackage => "linux_system_package",
            Self::CliStandalone => "cli_standalone",
            Self::Development => "development",
        }
    }

    #[must_use]
    pub const fn pkg_param(self) -> &'static str {
        match self {
            Self::MacAppBundle => "app_zip",
            Self::WindowsInno => "inno",
            Self::WindowsMsi => "msi",
            Self::WindowsPortable => "portable_zip",
            Self::LinuxAppImage => "appimage",
            Self::LinuxTarball => "tarball",
            Self::LinuxSystemPackage => "system_pkg",
            Self::CliStandalone => "cli",
            Self::Development => "dev",
        }
    }

    /// Resolve the canonical manifest asset key for `(os, arch, self)`.
    #[must_use]
    pub fn asset_key(self, os: UpdateOs, arch: UpdateArch) -> Option<String> {
        let arch_s = arch.as_str();
        match (os, self) {
            (
                UpdateOs::MacOs,
                Self::MacAppBundle | Self::CliStandalone | Self::Development,
            ) => Some(format!("macos-{arch_s}-app_zip")),
            (UpdateOs::Windows, Self::WindowsInno) => {
                Some(format!("windows-{arch_s}-inno"))
            }
            (UpdateOs::Windows, Self::WindowsMsi) => {
                Some(format!("windows-{arch_s}-msi"))
            }
            (
                UpdateOs::Windows,
                Self::WindowsPortable | Self::CliStandalone | Self::Development,
            ) => Some(format!("windows-{arch_s}-portable_zip")),
            (UpdateOs::Linux, Self::LinuxAppImage) => {
                Some(format!("linux-{arch_s}-appimage"))
            }
            (
                UpdateOs::Linux,
                Self::LinuxTarball
                | Self::LinuxSystemPackage
                | Self::CliStandalone
                | Self::Development,
            ) => Some(format!("linux-{arch_s}-tarball")),
            _ => None,
        }
    }
}

/// Captured environment inputs for deterministic cross-OS install detection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateEnv {
    pub os: Option<UpdateOs>,
    pub arch: Option<UpdateArch>,
    pub exe_path: PathBuf,
    pub appimage_env: Option<PathBuf>,
    pub appdir_env: Option<PathBuf>,
    pub ld_library_path: Option<String>,
    pub inno_installed: Option<bool>,
    pub msi_installed: Option<bool>,
    pub is_cli_binary: bool,
    pub home: Option<PathBuf>,
    pub local_appdata: Option<PathBuf>,
    pub program_files: Option<PathBuf>,
    pub writable_override: Option<bool>,
    pub linux_os_release: Option<String>,
}

fn non_empty_path_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

impl UpdateEnv {
    /// Capture the current process environment once for a given [`AppIdentity`].
    #[must_use]
    pub fn current_for(identity: &AppIdentity) -> Self {
        let exe_path = std::env::current_exe().unwrap_or_default();
        let is_cli_binary = identity.exe_is_cli_binary(&exe_path);
        let linux_os_release = if cfg!(target_os = "linux") {
            fs::read_to_string("/etc/os-release").ok()
        } else {
            None
        };
        Self {
            os: Some(UpdateFactory::current_os()),
            arch: Some(UpdateArch::current()),
            exe_path,
            appimage_env: non_empty_path_env("APPIMAGE"),
            appdir_env: non_empty_path_env("APPDIR"),
            ld_library_path: std::env::var("LD_LIBRARY_PATH")
                .ok()
                .filter(|s| !s.is_empty()),
            inno_installed: None,
            msi_installed: None,
            is_cli_binary,
            home: std::env::home_dir(),
            local_appdata: non_empty_path_env("LOCALAPPDATA"),
            program_files: non_empty_path_env("ProgramFiles"),
            writable_override: None,
            linux_os_release,
        }
    }
}

/// Asset entry inside [`Manifest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestAsset {
    pub filename: String,
    pub path: String,
    pub fallback_url: String,
    pub sha256: String,
    pub size: u64,
}

/// Signed release manifest (`schema_version = 1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub version: String,
    pub tag: String,
    pub channel: String,
    pub published_at: String,
    pub release_url: String,
    pub notes: String,
    pub assets: BTreeMap<String, ManifestAsset>,
}

impl Manifest {
    /// Return `true` if this manifest describes a pre-release / beta build.
    #[must_use]
    pub fn is_prerelease(&self) -> bool {
        self.channel.trim().eq_ignore_ascii_case("beta")
            || self.version.trim().contains('-')
    }

    /// Resolve the release's own channel (`Beta` if prerelease, else `Stable`).
    #[must_use]
    pub fn release_channel(&self) -> UpdateChannel {
        if self.is_prerelease() {
            UpdateChannel::Beta
        } else {
            UpdateChannel::Stable
        }
    }
}

/// Parameters for checking updates against the update service / GitHub fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateCheckRequest<'a> {
    pub channel: UpdateChannel,
    pub current_version: &'a str,
    pub os: UpdateOs,
    pub arch: UpdateArch,
    pub install_kind: InstallKind,
    pub lang: &'a str,
    pub entry: &'a str,
    pub client_id: Option<&'a str>,
    pub base_url: &'a str,
    pub public_key_b64: &'a str,
    pub github_repo: &'a str,
    pub github_fallback_base: Option<&'a str>,
}

/// Structured result of an update check (directly serializable for Tauri/CLI IPC).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    /// Requested preference (`Stable` = stable only, `Beta` = allow beta + newer stable).
    pub channel: UpdateChannel,
    /// Actual release channel of the returned `manifest` (`Stable` or `Beta`),
    /// which may be `Stable` even when `channel == Beta` (opt-in beta receiving
    /// a newer stable release).
    #[serde(default)]
    pub resolved_channel: Option<UpdateChannel>,
    pub install_kind: InstallKind,
    pub manifest: Option<Manifest>,
    pub selected_asset_key: Option<String>,
    pub selected_asset: Option<ManifestAsset>,
    pub upgrade_command: String,
    pub can_self_update: bool,
    pub used_fallback: bool,
}

impl UpdateCheckResult {
    /// Actual release channel for display (`resolved_channel`, falling back to
    /// `manifest.release_channel()`, then the requested preference).
    #[must_use]
    pub fn effective_channel(&self) -> UpdateChannel {
        self.resolved_channel
            .or_else(|| self.manifest.as_ref().map(Manifest::release_channel))
            .unwrap_or(self.channel)
    }

    /// Return `true` when the offered update is a pre-release / beta build.
    #[must_use]
    pub fn is_prerelease(&self) -> bool {
        self.manifest.as_ref().map_or_else(
            || self.latest_version.trim().contains('-'),
            Manifest::is_prerelease,
        )
    }
}

/// Result of applying (or instructing) an update.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApplyOutcome {
    RestartRequired {
        message: String,
        spawned_relaunch: bool,
    },
    InstallerLaunched {
        message: String,
    },
    ManualActionRequired {
        command: String,
        url: Option<String>,
    },
}

/// Result of executing an external helper command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    pub status_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    #[must_use]
    pub const fn success(&self) -> bool {
        self.status_code == 0
    }
}

/// Abstract subprocess runner used by platform update adapters.
pub trait CommandRunner: Send + Sync {
    fn run(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> io::Result<CommandOutput>;
}

/// Default production subprocess runner (`CREATE_NO_WINDOW` on Windows).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultCommandRunner;

impl CommandRunner for DefaultCommandRunner {
    fn run(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> io::Result<CommandOutput> {
        let mut cmd = Command::new(program);
        cmd.args(args).stdin(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            std::os::windows::process::CommandExt::creation_flags(
                &mut cmd,
                CREATE_NO_WINDOW,
            );
        }
        let out = cmd.output()?;
        Ok(CommandOutput {
            status_code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// Optional host-application lifecycle hook invoked around binary replacement
/// (for example, stopping and restarting a background daemon/service before
/// replacing executables on disk).
pub trait UpdateLifecycleHook: Send + Sync + fmt::Debug {
    /// Called immediately before replacing binaries or launching an installer.
    /// Returns `true` if a background service was stopped and should be
    /// restarted after replacement (or on rollback).
    fn before_apply(
        &self,
        _os: UpdateOs,
        _env: &UpdateEnv,
        _runner: &dyn CommandRunner,
    ) -> bool {
        false
    }

    /// Called after replacement succeeds or fails when `before_apply` returned
    /// `true`. `target_exe` points to the binary/bundle path to restart from.
    fn restart_after_apply(
        &self,
        _os: UpdateOs,
        _target_exe: &Path,
        _env: &UpdateEnv,
        _runner: &dyn CommandRunner,
    ) {
    }
}

/// Default no-op lifecycle hook for applications without background daemons.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopLifecycleHook;

impl UpdateLifecycleHook for NoopLifecycleHook {}

/// Spawner abstraction for detached relaunch / installer processes.
pub trait DetachedSpawner: Send + Sync {
    fn spawn_detached(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
        remove_envs: &[&str],
        hide_window: bool,
    ) -> io::Result<()>;
}

/// Default detached process spawner (`process_group(0)` on Unix,
/// `CREATE_NEW_PROCESS_GROUP` + optional `CREATE_NO_WINDOW` on Windows).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultDetachedSpawner;

impl DetachedSpawner for DefaultDetachedSpawner {
    fn spawn_detached(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
        remove_envs: &[&str],
        hide_window: bool,
    ) -> io::Result<()> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for key in remove_envs {
            cmd.env_remove(key);
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }
        #[cfg(unix)]
        {
            let _ = hide_window;
            std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        }
        #[cfg(windows)]
        {
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let flags = if hide_window {
                CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
            } else {
                CREATE_NEW_PROCESS_GROUP
            };
            std::os::windows::process::CommandExt::creation_flags(
                &mut cmd, flags,
            );
        }
        let _child = cmd.spawn()?;
        Ok(())
    }
}
