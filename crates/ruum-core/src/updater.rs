//! Ruum self-update facade built on the reusable [`r_updater`] crate.
//!
//! Supplies Ruum's [`AppIdentity`], [`RuumWatchdogHook`] lifecycle integration,
//! Windows installed CLI sync, and backward-compatible facade functions.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};

use crate::ai_cli::{CommandOutput, CommandRunner};
use crate::cli_install::{CliInstallOs, resolve_cli_binary_for};
use crate::storage::UpdateChannel;
use crate::watchdog_service::{
    CommandServiceRunner, ServiceAdapterFactory, ServiceOs, ServiceStatus,
};

pub use r_updater::{
    AppIdentity, ApplyOutcome, InstallKind, Manifest, ManifestAsset,
    UPDATE_CHECK_INTERVAL_SECS, UpdateArch, UpdateCheckRequest,
    UpdateCheckResult, UpdateEnv, UpdateOs, Updater, compare_semver,
    is_auto_check_disabled_with, is_newer_version, parse_semver,
    validate_asset_path, validate_safe_filename, validate_update_url,
    verify_manifest_signature,
};

/// Default Cloudflare Worker update base URL.
pub const DEFAULT_UPDATE_BASE_URL: &str =
    "https://ruum-updates.jsonlee12138.com";

/// Default Ed25519 verifying public key (standard base64, 32 bytes).
pub const DEFAULT_UPDATE_PUBLIC_KEY: &str =
    "Jm8/Ndh4zGAobjvWnV/meTVCuhNOCzJbV6/QUVTP0ng=";

/// Default GitHub repository slug used for fallback release manifests.
pub const DEFAULT_GITHUB_REPO: &str = "JsonLee12138/Ruum";

const RUUM_INNO_UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{E8F4B9A2-6D1C-4B3A-9E7F-2C5A1D8E4B60}_is1";
const RUUM_MSI_REGISTRY_KEY: &str = r"HKLM\Software\JsonLee12138\ruum";

/// Build Ruum's [`AppIdentity`] descriptor for [`r_updater`].
#[must_use]
pub fn ruum_app_identity() -> AppIdentity {
    AppIdentity {
        app_name: "ruum".to_owned(),
        cli_bin_name: Some("ruum".to_owned()),
        gui_bin_name: "ruum-gui".to_owned(),
        macos_app_bundle: "ruum.app".to_owned(),
        macos_bundle_exe: "ruum-gui".to_owned(),
        linux_desktop_file: "ruum.desktop".to_owned(),
        windows_install_subdir: "ruum".to_owned(),
        windows_inno_uninstall_key: Some(RUUM_INNO_UNINSTALL_KEY.to_owned()),
        windows_msi_registry_key: Some(RUUM_MSI_REGISTRY_KEY.to_owned()),
        env_prefix: "RUUM".to_owned(),
        header_prefix: "X-Ruum".to_owned(),
        default_base_url: DEFAULT_UPDATE_BASE_URL.to_owned(),
        default_public_key: DEFAULT_UPDATE_PUBLIC_KEY.to_owned(),
        default_github_repo: DEFAULT_GITHUB_REPO.to_owned(),
        arch_aur_package: Some("ruum-bin".to_owned()),
        user_agent_prefix: "ruum".to_owned(),
    }
}

/// Construct a pre-configured [`Updater`] for the running Ruum build.
#[must_use]
pub fn ruum_updater() -> Updater {
    Updater::new(ruum_app_identity(), env!("CARGO_PKG_VERSION"))
        .with_compile_time_overrides(
            option_env!("RUUM_UPDATE_BASE_URL"),
            option_env!("RUUM_UPDATE_PUBLIC_KEY"),
        )
}

/// Capture the current process [`UpdateEnv`] using Ruum's [`AppIdentity`].
#[must_use]
pub fn current_update_env() -> UpdateEnv {
    UpdateEnv::current_for(&ruum_app_identity())
}

struct AiCliRunnerBridge<'a>(&'a dyn CommandRunner);

impl r_updater::CommandRunner for AiCliRunnerBridge<'_> {
    fn run(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> io::Result<r_updater::CommandOutput> {
        let out = self.0.run(program, args, envs)?;
        Ok(r_updater::CommandOutput {
            status_code: out.status_code,
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }
}

struct CoreRunnerBridge<'a>(&'a dyn r_updater::CommandRunner);

impl CommandRunner for CoreRunnerBridge<'_> {
    fn run(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> io::Result<CommandOutput> {
        let out = self.0.run(program, args, envs)?;
        Ok(CommandOutput {
            status_code: out.status_code,
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }
}

/// Lifecycle hook stopping and restarting Ruum's watchdog around self-update
/// binary replacement.
#[derive(Clone, Copy, Debug, Default)]
pub struct RuumWatchdogHook;

impl r_updater::UpdateLifecycleHook for RuumWatchdogHook {
    fn before_apply(
        &self,
        os: UpdateOs,
        env: &UpdateEnv,
        runner: &dyn r_updater::CommandRunner,
    ) -> bool {
        let bridge = CoreRunnerBridge(runner);
        let appdata = match os {
            UpdateOs::Windows => env.local_appdata.as_deref(),
            UpdateOs::MacOs | UpdateOs::Linux => None,
        };
        let pid_path = default_watchdog_pid_path_for(
            os,
            env.home.as_deref(),
            None,
            appdata,
        );
        stop_running_watchdog_with(
            os,
            pid_path.as_deref(),
            env.home.as_deref(),
            appdata,
            &bridge,
        )
    }

    fn restart_after_apply(
        &self,
        os: UpdateOs,
        target_exe: &Path,
        env: &UpdateEnv,
        runner: &dyn r_updater::CommandRunner,
    ) {
        let bridge = CoreRunnerBridge(runner);
        let appdata = match os {
            UpdateOs::Windows => env.local_appdata.as_deref(),
            UpdateOs::MacOs | UpdateOs::Linux => None,
        };
        restart_watchdog_with(
            os,
            target_exe,
            env.home.as_deref(),
            appdata,
            &bridge,
        );
    }
}

/// Ruum OS-specific update adapter wrapping [`r_updater::UpdateAdapter`] with
/// [`RuumWatchdogHook`] and [`crate::ai_cli::CommandRunner`].
pub trait UpdateAdapter: Send + Sync + fmt::Debug {
    fn os_kind(&self) -> UpdateOs;
    fn detect_install_kind(&self, env: &UpdateEnv) -> InstallKind;
    fn can_self_update(&self, env: &UpdateEnv, kind: InstallKind) -> bool;
    fn recommended_upgrade_command(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        base_url: &str,
        manifest: Option<&Manifest>,
    ) -> String;
    fn recommended_upgrade_command_with_channel(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        channel: UpdateChannel,
        base_url: &str,
        manifest: Option<&Manifest>,
    ) -> String {
        recommended_upgrade_command_with_env(
            self.os_kind(),
            env,
            kind,
            channel,
            base_url,
            manifest,
        )
    }
    fn apply_update(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        downloaded_file: &Path,
        manifest: &Manifest,
        runner: &dyn CommandRunner,
    ) -> io::Result<ApplyOutcome>;
}

/// Ruum macOS update adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MacOsUpdateAdapter;

impl MacOsUpdateAdapter {
    fn inner() -> r_updater::MacOsUpdateAdapter {
        r_updater::MacOsUpdateAdapter::new(ruum_app_identity())
    }
}

impl UpdateAdapter for MacOsUpdateAdapter {
    fn os_kind(&self) -> UpdateOs {
        UpdateOs::MacOs
    }

    fn detect_install_kind(&self, env: &UpdateEnv) -> InstallKind {
        r_updater::UpdateAdapter::detect_install_kind(&Self::inner(), env)
    }

    fn can_self_update(&self, env: &UpdateEnv, kind: InstallKind) -> bool {
        r_updater::UpdateAdapter::can_self_update(&Self::inner(), env, kind)
    }

    fn recommended_upgrade_command(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        base_url: &str,
        manifest: Option<&Manifest>,
    ) -> String {
        recommended_upgrade_command_with_env(
            UpdateOs::MacOs,
            env,
            kind,
            UpdateChannel::Stable,
            base_url,
            manifest,
        )
    }

    fn apply_update(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        downloaded_file: &Path,
        manifest: &Manifest,
        runner: &dyn CommandRunner,
    ) -> io::Result<ApplyOutcome> {
        let bridge = AiCliRunnerBridge(runner);
        r_updater::UpdateAdapter::apply_update_with_hook(
            &Self::inner(),
            env,
            kind,
            downloaded_file,
            manifest,
            &bridge,
            &RuumWatchdogHook,
        )
    }
}

/// Ruum Linux update adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinuxUpdateAdapter;

impl LinuxUpdateAdapter {
    fn inner() -> r_updater::LinuxUpdateAdapter {
        r_updater::LinuxUpdateAdapter::new(ruum_app_identity())
    }
}

impl UpdateAdapter for LinuxUpdateAdapter {
    fn os_kind(&self) -> UpdateOs {
        UpdateOs::Linux
    }

    fn detect_install_kind(&self, env: &UpdateEnv) -> InstallKind {
        r_updater::UpdateAdapter::detect_install_kind(&Self::inner(), env)
    }

    fn can_self_update(&self, env: &UpdateEnv, kind: InstallKind) -> bool {
        r_updater::UpdateAdapter::can_self_update(&Self::inner(), env, kind)
    }

    fn recommended_upgrade_command(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        base_url: &str,
        manifest: Option<&Manifest>,
    ) -> String {
        recommended_upgrade_command_with_env(
            UpdateOs::Linux,
            env,
            kind,
            UpdateChannel::Stable,
            base_url,
            manifest,
        )
    }

    fn apply_update(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        downloaded_file: &Path,
        manifest: &Manifest,
        runner: &dyn CommandRunner,
    ) -> io::Result<ApplyOutcome> {
        let bridge = AiCliRunnerBridge(runner);
        r_updater::UpdateAdapter::apply_update_with_hook(
            &Self::inner(),
            env,
            kind,
            downloaded_file,
            manifest,
            &bridge,
            &RuumWatchdogHook,
        )
    }
}

/// Ruum Windows update adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowsUpdateAdapter;

impl WindowsUpdateAdapter {
    fn inner() -> r_updater::WindowsUpdateAdapter {
        r_updater::WindowsUpdateAdapter::new(ruum_app_identity())
    }
}

impl UpdateAdapter for WindowsUpdateAdapter {
    fn os_kind(&self) -> UpdateOs {
        UpdateOs::Windows
    }

    fn detect_install_kind(&self, env: &UpdateEnv) -> InstallKind {
        r_updater::UpdateAdapter::detect_install_kind(&Self::inner(), env)
    }

    fn can_self_update(&self, env: &UpdateEnv, kind: InstallKind) -> bool {
        r_updater::UpdateAdapter::can_self_update(&Self::inner(), env, kind)
    }

    fn recommended_upgrade_command(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        base_url: &str,
        manifest: Option<&Manifest>,
    ) -> String {
        recommended_upgrade_command_with_env(
            UpdateOs::Windows,
            env,
            kind,
            UpdateChannel::Stable,
            base_url,
            manifest,
        )
    }

    fn apply_update(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        downloaded_file: &Path,
        manifest: &Manifest,
        runner: &dyn CommandRunner,
    ) -> io::Result<ApplyOutcome> {
        let bridge = AiCliRunnerBridge(runner);
        r_updater::UpdateAdapter::apply_update_with_hook(
            &Self::inner(),
            env,
            kind,
            downloaded_file,
            manifest,
            &bridge,
            &RuumWatchdogHook,
        )
    }
}

/// Factory selecting Ruum's [`UpdateAdapter`] for the host or a requested OS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UpdateFactory;

impl UpdateFactory {
    /// Detect the current operating system family.
    #[must_use]
    pub const fn current_os() -> UpdateOs {
        r_updater::UpdateFactory::current_os()
    }

    /// Instantiate the adapter for a specific target OS.
    #[must_use]
    pub fn create_for(os: UpdateOs) -> Box<dyn UpdateAdapter> {
        match os {
            UpdateOs::MacOs => Box::new(MacOsUpdateAdapter),
            UpdateOs::Linux => Box::new(LinuxUpdateAdapter),
            UpdateOs::Windows => Box::new(WindowsUpdateAdapter),
        }
    }

    /// Instantiate the adapter for the current host OS.
    #[must_use]
    pub fn create() -> Box<dyn UpdateAdapter> {
        Self::create_for(Self::current_os())
    }
}

/// Resolve the update service base URL with explicit runtime & compile-time
/// inputs.
#[must_use]
pub fn resolve_update_base_url_with(
    runtime: Option<&str>,
    compile_time: Option<&str>,
) -> String {
    r_updater::resolve_update_base_url_with(
        runtime,
        compile_time,
        DEFAULT_UPDATE_BASE_URL,
    )
}

/// Resolve the update service base URL (`RUUM_UPDATE_BASE_URL` runtime >
/// compile-time > [`DEFAULT_UPDATE_BASE_URL`]).
#[must_use]
pub fn resolve_update_base_url() -> String {
    ruum_updater().resolve_base_url()
}

/// Resolve the Ed25519 verifying key with explicit compile-time input.
#[must_use]
pub fn resolve_update_public_key_with(compile_time: Option<&str>) -> &str {
    r_updater::resolve_update_public_key_with(
        compile_time,
        DEFAULT_UPDATE_PUBLIC_KEY,
    )
}

/// Resolve the compile-time or embedded Ed25519 verifying public key.
#[must_use]
pub fn resolve_update_public_key() -> &'static str {
    r_updater::resolve_update_public_key_with(
        option_env!("RUUM_UPDATE_PUBLIC_KEY"),
        DEFAULT_UPDATE_PUBLIC_KEY,
    )
}

/// Resolve the verifying key for `base_url`.
#[must_use]
pub fn resolve_effective_public_key_for_url(base_url: &str) -> String {
    ruum_updater().resolve_public_key_for(base_url)
}

/// Return `true` when `RUUM_NO_UPDATE_CHECK` is truthy or running under
/// `cfg!(test)`.
#[must_use]
pub fn is_auto_check_disabled() -> bool {
    r_updater::is_auto_check_disabled_for(&ruum_app_identity(), cfg!(test))
}

/// Return `true` when automatic background checking should run now.
#[must_use]
pub fn should_auto_check(
    settings: &crate::storage::UpdateSettings,
    now_secs: u64,
) -> bool {
    r_updater::is_check_due(
        settings.auto_check,
        is_auto_check_disabled(),
        settings.last_checked_at_secs,
        now_secs,
    )
}

/// Check for updates against the primary Worker, automatically falling back to
/// GitHub Releases on network/5xx failure and verifying the Ed25519 signature.
pub fn check_for_updates(
    req: &UpdateCheckRequest<'_>,
) -> io::Result<UpdateCheckResult> {
    let env_for_cmd = UpdateEnv {
        os: Some(req.os),
        arch: Some(req.arch),
        ..current_update_env()
    };
    check_for_updates_with_env(req, &env_for_cmd)
}

/// Check for updates using an explicit [`UpdateEnv`].
pub fn check_for_updates_with_env(
    req: &UpdateCheckRequest<'_>,
    env: &UpdateEnv,
) -> io::Result<UpdateCheckResult> {
    r_updater::check_for_updates_with_identity(&ruum_app_identity(), req, env)
}

/// Stream-download an asset in 64 KiB chunks into `dest_dir`.
pub fn download_and_verify_asset<F>(
    base_url: &str,
    asset: &ManifestAsset,
    dest_dir: &Path,
    cancel: &AtomicBool,
    on_progress: F,
) -> io::Result<PathBuf>
where
    F: FnMut(u64, u64),
{
    ruum_updater().download_and_verify(
        base_url,
        asset,
        dest_dir,
        cancel,
        on_progress,
    )
}

/// Format a one-line CLI / package-manager upgrade command for the given
/// [`InstallKind`].
#[must_use]
pub fn recommended_upgrade_command_for(
    os: UpdateOs,
    linux_os_release: Option<&str>,
    kind: InstallKind,
    base_url: &str,
    manifest: Option<&Manifest>,
) -> String {
    let env = UpdateEnv {
        os: Some(os),
        arch: Some(UpdateArch::current()),
        linux_os_release: linux_os_release.map(ToOwned::to_owned),
        ..UpdateEnv::default()
    };
    recommended_upgrade_command_with_env(
        os,
        &env,
        kind,
        UpdateChannel::Stable,
        base_url,
        manifest,
    )
}

/// Format a one-line upgrade command using full [`UpdateEnv`] and explicit
/// [`UpdateChannel`].
#[must_use]
pub fn recommended_upgrade_command_with_env(
    os: UpdateOs,
    env: &UpdateEnv,
    kind: InstallKind,
    channel: UpdateChannel,
    base_url: &str,
    manifest: Option<&Manifest>,
) -> String {
    r_updater::recommended_upgrade_command_with_identity(
        &ruum_app_identity(),
        os,
        env,
        kind,
        channel,
        base_url,
        manifest,
    )
}

/// Format a one-line upgrade command using default host OS & distro detection.
#[must_use]
pub fn recommended_upgrade_command(
    kind: InstallKind,
    base_url: &str,
    manifest: Option<&Manifest>,
) -> String {
    let env = current_update_env();
    recommended_upgrade_command_with_env(
        UpdateFactory::current_os(),
        &env,
        kind,
        UpdateChannel::Stable,
        base_url,
        manifest,
    )
}

/// Stop a running `ruum` watchdog process WITHOUT calling
/// `ServiceAdapter::uninstall` (preserves `HKCU\...\Run` / plist / systemd
/// enablement). Returns `true` if a running watchdog was stopped.
pub fn stop_running_watchdog_with(
    os: UpdateOs,
    pid_path: Option<&Path>,
    home: Option<&Path>,
    xdg_or_appdata: Option<&Path>,
    runner: &dyn CommandRunner,
) -> bool {
    let mut stopped = false;

    match os {
        UpdateOs::MacOs => {
            let svc = ServiceAdapterFactory::create_for(ServiceOs::MacOs);
            let bridge = CommandServiceRunner::new(runner);
            let s_env = ruum_watchdog::ServiceEnv {
                home: home.map(Path::to_path_buf),
                xdg_config_home: None,
                appdata: None,
            };
            let plist = home.map(|h| {
                h.join("Library/LaunchAgents/com.ruum.watchdog.plist")
            });
            if plist.as_ref().is_some_and(|p| p.is_file())
                && let Some(ref plist_path) = plist
            {
                if svc.status(&bridge, &s_env).ok()
                    == Some(ServiceStatus::Active)
                {
                    let plist_str = plist_path.to_string_lossy();
                    let _ = runner.run(
                        Path::new("launchctl"),
                        &["unload", plist_str.as_ref()],
                        &[],
                    );
                    stopped = true;
                }
            } else if home.is_some()
                && svc.status(&bridge, &s_env).ok()
                    == Some(ServiceStatus::Active)
            {
                let _ = svc.uninstall(&bridge, &s_env);
                stopped = true;
            }
            if stop_pid_file_unix(pid_path, runner) {
                stopped = true;
            }
        }
        UpdateOs::Linux => {
            let svc = ServiceAdapterFactory::create_for(ServiceOs::Linux);
            let bridge = CommandServiceRunner::new(runner);
            let s_env = ruum_watchdog::ServiceEnv {
                home: home.map(Path::to_path_buf),
                xdg_config_home: xdg_or_appdata.map(Path::to_path_buf),
                appdata: None,
            };
            if svc.status(&bridge, &s_env).ok() == Some(ServiceStatus::Active) {
                let _ = runner.run(
                    Path::new("systemctl"),
                    &["--user", "stop", "ruum-watchdog.service"],
                    &[],
                );
                stopped = true;
            }
            if stop_pid_file_unix(pid_path, runner) {
                stopped = true;
            }
        }
        UpdateOs::Windows => {
            if let Some(path) = pid_path
                && let Some(pid) = read_valid_pid(path)
            {
                let filter = format!("PID eq {pid}");
                let alive = runner
                    .run(
                        Path::new("tasklist"),
                        &["/FI", &filter, "/FO", "CSV", "/NH"],
                        &[],
                    )
                    .is_ok_and(|out| {
                        out.success()
                            && out.stdout.to_ascii_lowercase().contains("ruum")
                    });
                if alive {
                    let pid_str = pid.to_string();
                    let _ = runner.run(
                        Path::new("taskkill"),
                        &["/PID", &pid_str, "/T", "/F"],
                        &[],
                    );
                    stopped = true;
                }
                let _ = fs::remove_file(path);
            }
        }
    }

    stopped
}

/// Restart the watchdog process after an aborted/rolled-back update or after
/// syncing Windows CLI binaries.
pub fn restart_watchdog_with(
    os: UpdateOs,
    exe_path: &Path,
    home: Option<&Path>,
    _xdg_or_appdata: Option<&Path>,
    runner: &dyn CommandRunner,
) {
    match os {
        UpdateOs::MacOs => {
            if let Some(h) = home {
                let plist =
                    h.join("Library/LaunchAgents/com.ruum.watchdog.plist");
                if plist.is_file() {
                    let plist_str = plist.to_string_lossy();
                    let _ = runner.run(
                        Path::new("launchctl"),
                        &["load", plist_str.as_ref()],
                        &[],
                    );
                }
            }
        }
        UpdateOs::Linux => {
            let _ = runner.run(
                Path::new("systemctl"),
                &["--user", "start", "ruum-watchdog.service"],
                &[],
            );
        }
        UpdateOs::Windows => {
            let exe_str = exe_path.to_string_lossy();
            let ps_cmd = "Start-Process -WindowStyle Hidden \
                          -FilePath $env:RUUM_EXE \
                          -ArgumentList 'watchdog','run'";
            let _ = runner.run(
                Path::new("powershell.exe"),
                &[
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    ps_cmd,
                ],
                &[("RUUM_EXE", exe_str.as_ref())],
            );
        }
    }
}

/// Synchronize `%LOCALAPPDATA%\Programs\ruum\bin\ruum.exe` (installed via
/// `cli_install`) when it exists and its SHA-256 differs from the running
/// installation's `ruum.exe`.
pub fn sync_windows_cli_with(
    env: &UpdateEnv,
    pid_path: Option<&Path>,
    runner: &dyn CommandRunner,
) -> io::Result<bool> {
    let identity = ruum_app_identity();
    let win_adapter = r_updater::WindowsUpdateAdapter::new(identity.clone());
    let Some(bin_dir) = win_adapter.cli_bin_dir(env) else {
        return Ok(false);
    };
    let dst_cli = bin_dir.join("ruum.exe");
    if !dst_cli.is_file() {
        return Ok(false);
    }

    let Ok(src_cli) =
        resolve_cli_binary_for(CliInstallOs::Windows, &env.exe_path)
    else {
        return Ok(false);
    };
    if !src_cli.is_file() || r_updater::windows_paths_equal(&src_cli, &dst_cli)
    {
        return Ok(false);
    }

    let src_hash = sha256_file(&src_cli)?;
    let dst_hash = sha256_file(&dst_cli)?;
    if src_hash == dst_hash {
        return Ok(false);
    }

    let was_running = stop_running_watchdog_with(
        UpdateOs::Windows,
        pid_path,
        env.home.as_deref(),
        env.local_appdata.as_deref(),
        runner,
    );

    r_updater::atomic_install_file(&identity, &src_cli, &dst_cli, false)?;

    if let Some(src_dir) = src_cli.parent() {
        let src_gui = src_dir.join("ruum-gui.exe");
        let dst_gui = bin_dir.join("ruum-gui.exe");
        if src_gui.is_file()
            && (!dst_gui.is_file()
                || sha256_file(&src_gui).ok() != sha256_file(&dst_gui).ok())
        {
            let _ = r_updater::atomic_install_file(
                &identity, &src_gui, &dst_gui, false,
            );
        }
        let src_pack = src_dir.join(crate::payload::PACK_FILE_NAME);
        let dst_pack = bin_dir.join(crate::payload::PACK_FILE_NAME);
        if src_pack.is_file()
            && (!dst_pack.is_file()
                || sha256_file(&src_pack).ok() != sha256_file(&dst_pack).ok())
        {
            let _ = r_updater::atomic_install_file(
                &identity, &src_pack, &dst_pack, false,
            );
        }
    }

    if was_running {
        restart_watchdog_with(
            UpdateOs::Windows,
            &dst_cli,
            env.home.as_deref(),
            env.local_appdata.as_deref(),
            runner,
        );
    }

    Ok(true)
}

/// On Windows startup, sync `%LOCALAPPDATA%\Programs\ruum\bin\ruum.exe` if
/// present and out of date compared to the current binary.
pub fn sync_installed_windows_cli_if_needed() -> io::Result<bool> {
    if !cfg!(windows) {
        return Ok(false);
    }
    let env = current_update_env();
    let pid_path = ruum_watchdog::config::watchdog_pid_path();
    sync_windows_cli_with(
        &env,
        pid_path.as_deref(),
        &crate::ai_cli::DefaultCommandRunner,
    )
}

fn default_watchdog_pid_path_for(
    os: UpdateOs,
    home: Option<&Path>,
    xdg: Option<&Path>,
    appdata: Option<&Path>,
) -> Option<PathBuf> {
    match os {
        UpdateOs::MacOs => home
            .map(|h| h.join("Library/Application Support/ruum/watchdog.pid")),
        UpdateOs::Windows => appdata
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| home.map(|h| h.join("AppData").join("Roaming")))
            .map(|b| b.join("ruum").join("watchdog.pid")),
        UpdateOs::Linux => xdg
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| home.map(|h| h.join(".config")))
            .map(|b| b.join("ruum").join("watchdog.pid")),
    }
}

fn read_valid_pid(pid_path: &Path) -> Option<u32> {
    fs::read_to_string(pid_path)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&pid| pid > 0)
}

fn stop_pid_file_unix(
    pid_path: Option<&Path>,
    runner: &dyn CommandRunner,
) -> bool {
    let Some(path) = pid_path else {
        return false;
    };
    let Some(pid) = read_valid_pid(path) else {
        return false;
    };
    let pid_str = pid.to_string();
    let alive = runner
        .run(Path::new("kill"), &["-0", &pid_str], &[])
        .is_ok_and(|o| o.success());
    if !alive {
        let _ = fs::remove_file(path);
        return false;
    }
    let _ = runner.run(Path::new("kill"), &["-TERM", &pid_str], &[]);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let still_alive = runner
            .run(Path::new("kill"), &["-0", &pid_str], &[])
            .is_ok_and(|o| o.success());
        if !still_alive {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = fs::remove_file(path);
    true
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use ed25519_dalek::{Signer as _, SigningKey};
    use r_updater::DetachedSpawner;
    use std::collections::{BTreeMap, VecDeque};
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;
    use std::sync::Mutex;

    type RecordedCall = (PathBuf, Vec<String>, Vec<(String, String)>);

    #[derive(Default)]
    struct MockRunner {
        calls: Mutex<Vec<RecordedCall>>,
        handlers: Mutex<VecDeque<CommandOutput>>,
        fail_program: Option<String>,
        create_app_on_ditto: bool,
        omit_info_plist_on_ditto: bool,
        tarball_with_install_sh: bool,
    }

    impl MockRunner {
        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for MockRunner {
        fn run(
            &self,
            program: &Path,
            args: &[&str],
            envs: &[(&str, &str)],
        ) -> io::Result<CommandOutput> {
            self.calls.lock().unwrap().push((
                program.to_path_buf(),
                args.iter().map(|s| (*s).to_string()).collect(),
                envs.iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                    .collect(),
            ));

            if let Some(fail) = &self.fail_program
                && program.to_string_lossy() == fail.as_str()
            {
                return Ok(CommandOutput {
                    status_code: 1,
                    stdout: String::new(),
                    stderr: format!("mock {fail} failed"),
                });
            }

            if self.create_app_on_ditto
                && program == Path::new("ditto")
                && args.first().copied() == Some("-xk")
                && let Some(dest) = args.get(2)
            {
                let app = Path::new(dest).join("ruum.app");
                fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
                fs::write(app.join("Contents/MacOS/ruum-gui"), b"new-gui")
                    .unwrap();
                fs::write(app.join("Contents/MacOS/ruum"), b"new-cli").unwrap();
                if !self.omit_info_plist_on_ditto {
                    fs::write(app.join("Contents/Info.plist"), b"<plist/>")
                        .unwrap();
                }
            }

            if self.tarball_with_install_sh
                && program == Path::new("tar")
                && let Some(idx) = args.iter().position(|a| *a == "-C")
                && let Some(dest) = args.get(idx + 1)
            {
                let root = Path::new(dest).join("ruum-0.3.0-x86_64-linux");
                fs::create_dir_all(&root).unwrap();
                fs::write(root.join("ruum"), b"new-linux-cli").unwrap();
                fs::write(root.join("ruum-gui"), b"new-linux-gui").unwrap();
                fs::write(root.join("install.sh"), b"#!/bin/sh\nexit 0\n")
                    .unwrap();
            }

            let next = self.handlers.lock().unwrap().pop_front();
            if let Some(out) = next {
                return Ok(out);
            }

            Ok(CommandOutput {
                status_code: 0,
                stdout: "active\n".to_owned(),
                stderr: String::new(),
            })
        }
    }

    #[derive(Clone, Debug)]
    struct SpawnCall {
        program: PathBuf,
        args: Vec<String>,
        envs: Vec<(String, String)>,
        hide_window: bool,
    }
    type ScriptedHttpResponse = (String, Vec<(String, String)>, Vec<u8>);

    #[derive(Default)]
    struct MockSpawner {
        calls: Mutex<Vec<SpawnCall>>,
        fail_spawn: bool,
    }

    impl MockSpawner {
        fn calls(&self) -> Vec<SpawnCall> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl DetachedSpawner for MockSpawner {
        fn spawn_detached(
            &self,
            program: &Path,
            args: &[&str],
            envs: &[(&str, &str)],
            _remove_envs: &[&str],
            hide_window: bool,
        ) -> io::Result<()> {
            self.calls.lock().unwrap().push(SpawnCall {
                program: program.to_path_buf(),
                args: args.iter().map(|s| (*s).to_string()).collect(),
                envs: envs
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                    .collect(),
                hide_window,
            });
            if self.fail_spawn {
                return Err(io::Error::other("mock spawn failed"));
            }
            Ok(())
        }
    }

    fn test_keypair() -> (SigningKey, String) {
        let seed = [7_u8; 32];
        let sk = SigningKey::from_bytes(&seed);
        let pk_b64 = BASE64.encode(sk.verifying_key().to_bytes());
        (sk, pk_b64)
    }

    fn sign_bytes(sk: &SigningKey, bytes: &[u8]) -> String {
        BASE64.encode(sk.sign(bytes).to_bytes())
    }

    fn sample_manifest(version: &str, channel: &str) -> Manifest {
        let mut assets = BTreeMap::new();
        assets.insert(
            "macos-aarch64-app_zip".to_owned(),
            ManifestAsset {
                filename: format!("ruum-{version}-aarch64-macos.zip"),
                path: format!(
                    "releases/v{version}/ruum-{version}-aarch64-macos.zip"
                ),
                fallback_url: format!(
                    "https://github.com/JsonLee12138/Ruum/releases/download/v{version}/ruum-{version}-aarch64-macos.zip"
                ),
                sha256: "a".repeat(64),
                size: 1024,
            },
        );
        Manifest {
            schema_version: 1,
            version: version.to_owned(),
            tag: format!("v{version}"),
            channel: channel.to_owned(),
            published_at: "2026-11-20T00:00:00Z".to_owned(),
            release_url: format!(
                "https://github.com/JsonLee12138/Ruum/releases/tag/v{version}"
            ),
            notes: format!("Release {version}"),
            assets,
        }
    }

    fn spawn_scripted_http(
        responses: Vec<ScriptedHttpResponse>,
    ) -> (u16, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut recorded = Vec::new();
            for (status, headers, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_text = String::new();
                loop {
                    let mut line = String::new();
                    let n = reader.read_line(&mut line).unwrap();
                    if n == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                    req_text.push_str(&line);
                }
                recorded.push(req_text);
                let mut head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in headers {
                    use std::fmt::Write as _;
                    let _ = write!(head, "{k}: {v}\r\n");
                }
                head.push_str("\r\n");
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(&body).unwrap();
                stream.flush().unwrap();
            }
            recorded
        });
        (port, handle)
    }

    #[test]
    fn env_resolution_precedence_and_empty_string_filtering() {
        assert_eq!(
            resolve_update_base_url_with(Some(""), Some(""),),
            DEFAULT_UPDATE_BASE_URL
        );
        assert_eq!(
            resolve_update_base_url_with(
                Some("  "),
                Some("https://compile.example/"),
            ),
            "https://compile.example"
        );
        assert_eq!(
            resolve_update_base_url_with(
                Some("https://runtime.example///"),
                Some("https://compile.example"),
            ),
            "https://runtime.example"
        );
        assert_eq!(
            resolve_update_public_key_with(Some("   ")),
            DEFAULT_UPDATE_PUBLIC_KEY
        );
        assert_eq!(resolve_update_public_key_with(Some("abc=")), "abc=");
        assert!(is_auto_check_disabled_with(None, true));
        assert!(is_auto_check_disabled_with(Some("1"), false));
        assert!(is_auto_check_disabled_with(Some("TRUE"), false));
        assert!(!is_auto_check_disabled_with(Some("0"), false));
        assert!(!is_auto_check_disabled_with(None, false));
    }

    #[test]
    fn factory_creates_all_three_adapters_unconditionally() {
        for os in [UpdateOs::MacOs, UpdateOs::Linux, UpdateOs::Windows] {
            let adapter = UpdateFactory::create_for(os);
            assert_eq!(adapter.os_kind(), os);
        }
    }

    #[test]
    fn macos_detects_all_app_bundles_and_cli_standalone_and_development() {
        let adapter = UpdateFactory::create_for(UpdateOs::MacOs);
        let app_env = UpdateEnv {
            exe_path: PathBuf::from(
                "/Applications/ruum.app/Contents/MacOS/ruum-gui",
            ),
            ..UpdateEnv::default()
        };
        assert_eq!(
            adapter.detect_install_kind(&app_env),
            InstallKind::MacAppBundle
        );
        assert!(adapter.can_self_update(&app_env, InstallKind::MacAppBundle));

        let cli_env = UpdateEnv {
            exe_path: PathBuf::from("/Users/alice/.local/bin/ruum"),
            is_cli_binary: true,
            ..UpdateEnv::default()
        };
        assert_eq!(
            adapter.detect_install_kind(&cli_env),
            InstallKind::CliStandalone
        );
        assert!(!adapter.can_self_update(&cli_env, InstallKind::CliStandalone));

        let dev_env = UpdateEnv {
            exe_path: PathBuf::from("/Users/alice/Ruum/target/debug/ruum-gui"),
            ..UpdateEnv::default()
        };
        assert_eq!(
            adapter.detect_install_kind(&dev_env),
            InstallKind::Development
        );
    }

    #[test]
    fn windows_detects_inno_msi_portable_cli_standalone_and_development() {
        let adapter = UpdateFactory::create_for(UpdateOs::Windows);
        let dev_env = UpdateEnv {
            exe_path: PathBuf::from(r"C:\src\ruum\target\release\ruum-gui.exe"),
            ..UpdateEnv::default()
        };
        assert_eq!(
            adapter.detect_install_kind(&dev_env),
            InstallKind::Development
        );

        let cli_env = UpdateEnv {
            exe_path: PathBuf::from(
                r"C:\Users\alice\AppData\Local\Programs\ruum\bin\ruum.exe",
            ),
            local_appdata: Some(PathBuf::from(r"C:\Users\alice\AppData\Local")),
            is_cli_binary: true,
            ..UpdateEnv::default()
        };
        assert_eq!(
            adapter.detect_install_kind(&cli_env),
            InstallKind::CliStandalone
        );

        let inno_env = UpdateEnv {
            exe_path: PathBuf::from(r"C:\Program Files\ruum\ruum-gui.exe"),
            inno_installed: Some(true),
            msi_installed: Some(false),
            ..UpdateEnv::default()
        };
        assert_eq!(
            adapter.detect_install_kind(&inno_env),
            InstallKind::WindowsInno
        );
        assert!(adapter.can_self_update(&inno_env, InstallKind::WindowsInno));

        let msi_env = UpdateEnv {
            exe_path: PathBuf::from(r"C:\Program Files\ruum\ruum-gui.exe"),
            inno_installed: Some(false),
            msi_installed: Some(true),
            ..UpdateEnv::default()
        };
        assert_eq!(
            adapter.detect_install_kind(&msi_env),
            InstallKind::WindowsMsi
        );
        assert!(adapter.can_self_update(&msi_env, InstallKind::WindowsMsi));

        let portable_env = UpdateEnv {
            exe_path: PathBuf::from(r"D:\tools\ruum\ruum-gui.exe"),
            inno_installed: Some(false),
            msi_installed: Some(false),
            ..UpdateEnv::default()
        };
        assert_eq!(
            adapter.detect_install_kind(&portable_env),
            InstallKind::WindowsPortable
        );
        assert!(
            !adapter
                .can_self_update(&portable_env, InstallKind::WindowsPortable)
        );
    }

    #[test]
    fn linux_detects_appimage_system_pkg_tarball_cli_standalone_and_dev() {
        let tmp = tempfile::tempdir().unwrap();
        let appimage = tmp.path().join("ruum.AppImage");
        fs::write(&appimage, b"img").unwrap();
        let adapter = UpdateFactory::create_for(UpdateOs::Linux);

        let appimage_env = UpdateEnv {
            exe_path: PathBuf::from("/tmp/.mount_ruum/usr/bin/ruum-gui"),
            appimage_env: Some(appimage),
            ..UpdateEnv::default()
        };
        assert_eq!(
            adapter.detect_install_kind(&appimage_env),
            InstallKind::LinuxAppImage
        );
        assert!(
            adapter.can_self_update(&appimage_env, InstallKind::LinuxAppImage)
        );

        let sys_env = UpdateEnv {
            exe_path: PathBuf::from("/usr/bin/ruum-gui"),
            ..UpdateEnv::default()
        };
        assert_eq!(
            adapter.detect_install_kind(&sys_env),
            InstallKind::LinuxSystemPackage
        );
        assert!(
            !adapter.can_self_update(&sys_env, InstallKind::LinuxSystemPackage)
        );

        let cli_env = UpdateEnv {
            exe_path: tmp.path().join("bin/ruum"),
            is_cli_binary: true,
            home: Some(tmp.path().join("home")),
            ..UpdateEnv::default()
        };
        assert_eq!(
            adapter.detect_install_kind(&cli_env),
            InstallKind::CliStandalone
        );
    }

    #[test]
    fn verify_manifest_signature_rejects_tampered_and_reformatted_bytes() {
        let (sk, pk_b64) = test_keypair();
        let manifest = sample_manifest("0.3.0", "stable");
        let raw = serde_json::to_vec_pretty(&manifest).unwrap();
        let sig = sign_bytes(&sk, &raw);
        let verified = verify_manifest_signature(&raw, &sig, &pk_b64).unwrap();
        assert_eq!(verified, manifest);

        let compact = serde_json::to_vec(&manifest).unwrap();
        assert!(verify_manifest_signature(&compact, &sig, &pk_b64).is_err());

        let mut tampered = raw.clone();
        tampered[10] ^= 0xff;
        assert!(verify_manifest_signature(&tampered, &sig, &pk_b64).is_err());

        let wrong_pk = BASE64.encode([9_u8; 32]);
        assert!(verify_manifest_signature(&raw, &sig, &wrong_pk).is_err());

        let mut bad_schema = manifest;
        bad_schema.schema_version = 2;
        let bad_raw = serde_json::to_vec(&bad_schema).unwrap();
        let bad_sig = sign_bytes(&sk, &bad_raw);
        assert!(
            verify_manifest_signature(&bad_raw, &bad_sig, &pk_b64).is_err()
        );
    }

    #[test]
    fn semver_comparison_handles_prereleases_correctly() {
        assert!(is_newer_version("0.2.2-beta.1", "0.2.2").unwrap());
        assert!(is_newer_version("0.2.2", "0.2.3-beta.1").unwrap());
        assert!(is_newer_version("0.2.2-beta.1", "0.2.2-beta.2").unwrap());
        assert!(!is_newer_version("0.2.2", "0.2.2").unwrap());
        assert!(!is_newer_version("0.2.3", "0.2.2").unwrap());
        assert!(!is_newer_version("0.2.2", "0.2.2-beta.1").unwrap());
    }

    #[test]
    fn check_for_updates_worker_success_client_id_and_github_fallback_on_5xx() {
        let (sk, pk_b64) = test_keypair();
        let manifest = sample_manifest("0.3.0", "stable");
        let raw = serde_json::to_vec_pretty(&manifest).unwrap();
        let sig = sign_bytes(&sk, &raw);

        let (port, srv) = spawn_scripted_http(vec![(
            "200 OK".to_owned(),
            vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("X-Ruum-Signature".to_owned(), sig.clone()),
            ],
            raw.clone(),
        )]);
        let base_url = format!("http://127.0.0.1:{port}");
        let res = check_for_updates(&UpdateCheckRequest {
            channel: UpdateChannel::Stable,
            current_version: "0.2.2",
            os: UpdateOs::MacOs,
            arch: UpdateArch::Aarch64,
            install_kind: InstallKind::MacAppBundle,
            lang: "en",
            entry: "gui",
            client_id: Some("cid-xyz"),
            base_url: &base_url,
            public_key_b64: &pk_b64,
            github_repo: DEFAULT_GITHUB_REPO,
            github_fallback_base: None,
        })
        .unwrap();
        let reqs = srv.join().unwrap();
        assert!(reqs[0].contains("GET /v1/check?channel=stable"));
        assert!(
            reqs[0]
                .to_ascii_lowercase()
                .contains("x-ruum-client-id: cid-xyz")
        );
        assert!(res.update_available);
        assert_eq!(res.latest_version, "0.3.0");
        assert!(!res.used_fallback);

        let (w_port, w_srv) = spawn_scripted_http(vec![(
            "503 Service Unavailable".to_owned(),
            vec![],
            b"down".to_vec(),
        )]);
        let (gh_port, gh_srv) = spawn_scripted_http(vec![
            (
                "200 OK".to_owned(),
                vec![(
                    "Content-Type".to_owned(),
                    "application/json".to_owned(),
                )],
                raw,
            ),
            (
                "200 OK".to_owned(),
                vec![("Content-Type".to_owned(), "text/plain".to_owned())],
                sig.into_bytes(),
            ),
        ]);
        let w_base = format!("http://127.0.0.1:{w_port}");
        let gh_base = format!("http://127.0.0.1:{gh_port}");
        let fb_res = check_for_updates(&UpdateCheckRequest {
            channel: UpdateChannel::Stable,
            current_version: "0.2.2",
            os: UpdateOs::MacOs,
            arch: UpdateArch::Aarch64,
            install_kind: InstallKind::CliStandalone,
            lang: "zh",
            entry: "cli",
            client_id: None,
            base_url: &w_base,
            public_key_b64: &pk_b64,
            github_repo: DEFAULT_GITHUB_REPO,
            github_fallback_base: Some(&gh_base),
        })
        .unwrap();
        w_srv.join().unwrap();
        gh_srv.join().unwrap();
        assert!(fb_res.used_fallback);
        assert!(fb_res.update_available);
        assert!(fb_res.upgrade_command.contains("--cli-only"));
    }

    #[test]
    fn check_for_updates_treats_204_and_legacy_404_as_no_release() {
        let (_sk, pk_b64) = test_keypair();
        let (p204, srv204) = spawn_scripted_http(vec![
            ("204 No Content".to_owned(), vec![], Vec::new()),
            (
                "404 Not Found".to_owned(),
                vec![(
                    "Content-Type".to_owned(),
                    "application/json".to_owned(),
                )],
                br#"{"error":"manifest not found"}"#.to_vec(),
            ),
            // Legacy Worker fallback probe for stable also returns 204.
            ("204 No Content".to_owned(), vec![], Vec::new()),
            (
                "404 Not Found".to_owned(),
                vec![("Content-Type".to_owned(), "text/html".to_owned())],
                b"<html>Not Found</html>".to_vec(),
            ),
            (
                "502 Bad Gateway".to_owned(),
                vec![(
                    "Content-Type".to_owned(),
                    "application/json".to_owned(),
                )],
                br#"{"error":"incomplete manifest publication"}"#.to_vec(),
            ),
        ]);
        let base = format!("http://127.0.0.1:{p204}");

        let res_204 = check_for_updates(&UpdateCheckRequest {
            channel: UpdateChannel::Stable,
            current_version: "0.2.2",
            os: UpdateOs::MacOs,
            arch: UpdateArch::Aarch64,
            install_kind: InstallKind::MacAppBundle,
            lang: "en",
            entry: "gui",
            client_id: None,
            base_url: &base,
            public_key_b64: &pk_b64,
            github_repo: DEFAULT_GITHUB_REPO,
            github_fallback_base: None,
        })
        .unwrap();
        assert!(!res_204.update_available);
        assert!(res_204.manifest.is_none());

        let res_legacy_404 = check_for_updates(&UpdateCheckRequest {
            channel: UpdateChannel::Beta,
            current_version: "0.2.2",
            os: UpdateOs::Linux,
            arch: UpdateArch::X86_64,
            install_kind: InstallKind::LinuxAppImage,
            lang: "en",
            entry: "cli",
            client_id: None,
            base_url: &base,
            public_key_b64: &pk_b64,
            github_repo: DEFAULT_GITHUB_REPO,
            github_fallback_base: None,
        })
        .unwrap();
        assert!(!res_legacy_404.update_available);
        assert!(res_legacy_404.manifest.is_none());

        let err_404 = check_for_updates(&UpdateCheckRequest {
            channel: UpdateChannel::Stable,
            current_version: "0.2.2",
            os: UpdateOs::Linux,
            arch: UpdateArch::X86_64,
            install_kind: InstallKind::CliStandalone,
            lang: "en",
            entry: "cli",
            client_id: None,
            base_url: &base,
            public_key_b64: &pk_b64,
            github_repo: DEFAULT_GITHUB_REPO,
            github_fallback_base: None,
        })
        .unwrap_err();
        assert!(err_404.to_string().contains("404"), "{err_404}");

        let err_502 = check_for_updates(&UpdateCheckRequest {
            channel: UpdateChannel::Beta,
            current_version: "0.2.2",
            os: UpdateOs::Linux,
            arch: UpdateArch::X86_64,
            install_kind: InstallKind::CliStandalone,
            lang: "en",
            entry: "cli",
            client_id: None,
            base_url: &base,
            public_key_b64: &pk_b64,
            github_repo: DEFAULT_GITHUB_REPO,
            github_fallback_base: None,
        })
        .unwrap_err();
        assert!(err_502.to_string().contains("502"), "{err_502}");

        srv204.join().unwrap();
    }

    #[test]
    fn download_and_verify_asset_streaming_sha256_fallback_cancel_and_guards() {
        let tmp = tempfile::tempdir().unwrap();
        let payload = vec![0x5a_u8; 160 * 1024];
        let expected_sha = hex_lower(&Sha256::digest(&payload));

        let (p_port, p_srv) = spawn_scripted_http(vec![(
            "500 Internal Server Error".to_owned(),
            vec![],
            b"err".to_vec(),
        )]);
        let (fb_port, fb_srv) = spawn_scripted_http(vec![(
            "200 OK".to_owned(),
            vec![(
                "Content-Type".to_owned(),
                "application/octet-stream".to_owned(),
            )],
            payload.clone(),
        )]);
        let asset = ManifestAsset {
            filename: "ruum-0.3.0.zip".to_owned(),
            path: "releases/v0.3.0/ruum-0.3.0.zip".to_owned(),
            fallback_url: format!("http://127.0.0.1:{fb_port}/ruum-0.3.0.zip"),
            sha256: expected_sha,
            size: payload.len() as u64,
        };
        let cancel = AtomicBool::new(false);
        let mut last_seen = 0_u64;
        let saved = download_and_verify_asset(
            &format!("http://127.0.0.1:{p_port}"),
            &asset,
            tmp.path(),
            &cancel,
            |dl, _tot| last_seen = dl,
        )
        .unwrap();
        p_srv.join().unwrap();
        fb_srv.join().unwrap();
        assert_eq!(last_seen, payload.len() as u64);
        assert_eq!(fs::read(saved).unwrap(), payload);
    }

    #[test]
    fn apply_update_macos_bundle_writable_jxa_and_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let app_dir = tmp.path().join("Applications/ruum.app");
        fs::create_dir_all(app_dir.join("Contents/MacOS")).unwrap();
        fs::write(app_dir.join("Contents/MacOS/ruum-gui"), b"old-gui").unwrap();
        fs::write(app_dir.join("Contents/MacOS/ruum"), b"old-cli").unwrap();
        fs::write(app_dir.join("Contents/Info.plist"), b"<plist/>").unwrap();
        let zip_path = tmp.path().join("ruum-0.3.0.zip");
        fs::write(&zip_path, b"zip-bytes").unwrap();

        let manifest = sample_manifest("0.3.0", "stable");
        let adapter = MacOsUpdateAdapter::inner();

        let home_dir = tmp.path().join("home");
        let plist_path =
            home_dir.join("Library/LaunchAgents/com.ruum.watchdog.plist");
        fs::create_dir_all(plist_path.parent().unwrap()).unwrap();
        fs::write(&plist_path, b"<plist/>").unwrap();

        let runner = MockRunner {
            create_app_on_ditto: true,
            ..MockRunner::default()
        };
        let spawner = MockSpawner::default();
        let env = UpdateEnv {
            os: Some(UpdateOs::MacOs),
            exe_path: app_dir.join("Contents/MacOS/ruum-gui"),
            home: Some(home_dir),
            writable_override: Some(true),
            ..UpdateEnv::default()
        };
        let bridge = AiCliRunnerBridge(&runner);
        let outcome = adapter
            .apply_with_services(
                &env,
                InstallKind::MacAppBundle,
                &zip_path,
                &manifest,
                &r_updater::ApplyServices {
                    runner: &bridge,
                    hook: &RuumWatchdogHook,
                    spawner: &spawner,
                },
            )
            .unwrap();
        assert!(matches!(
            outcome,
            ApplyOutcome::RestartRequired {
                spawned_relaunch: true,
                ..
            }
        ));
        assert_eq!(
            fs::read(app_dir.join("Contents/MacOS/ruum-gui")).unwrap(),
            b"new-gui"
        );
        assert_eq!(spawner.calls()[0].program, PathBuf::from("open"));

        let wd_calls = runner.calls();
        let unload_idx = wd_calls
            .iter()
            .position(|c| {
                c.0 == Path::new("launchctl")
                    && c.1.first().map(String::as_str) == Some("unload")
            })
            .expect("launchctl unload must run");
        let load_idx = wd_calls
            .iter()
            .position(|c| {
                c.0 == Path::new("launchctl")
                    && c.1.first().map(String::as_str) == Some("load")
            })
            .expect("launchctl load must restart watchdog on success");
        assert!(unload_idx < load_idx);

        // Non-writable bundle invokes osascript JXA.
        let ro_runner = MockRunner {
            create_app_on_ditto: true,
            ..MockRunner::default()
        };
        let ro_spawner = MockSpawner::default();
        let ro_env = UpdateEnv {
            writable_override: Some(false),
            ..env.clone()
        };
        let ro_bridge = AiCliRunnerBridge(&ro_runner);
        adapter
            .apply_with_services(
                &ro_env,
                InstallKind::MacAppBundle,
                &zip_path,
                &manifest,
                &r_updater::ApplyServices {
                    runner: &ro_bridge,
                    hook: &RuumWatchdogHook,
                    spawner: &ro_spawner,
                },
            )
            .unwrap();
        let calls = ro_runner.calls();
        let osa = calls
            .iter()
            .find(|c| c.0 == Path::new("osascript"))
            .expect("osascript invoked");
        assert!(osa.2.iter().any(|(k, _)| k == "R_UPDATER_APP_SRC"));
        assert!(osa.2.iter().any(|(k, _)| k == "R_UPDATER_APP_DST"));
        assert!(osa.2.iter().any(|(k, _)| k == "R_UPDATER_APP_BAK"));

        // Invalid archive missing Info.plist aborts without replacing app.
        let bad_runner = MockRunner {
            create_app_on_ditto: true,
            omit_info_plist_on_ditto: true,
            ..MockRunner::default()
        };
        let bad_spawner = MockSpawner::default();
        let bad_bridge = AiCliRunnerBridge(&bad_runner);
        let err = adapter
            .apply_with_services(
                &env,
                InstallKind::MacAppBundle,
                &zip_path,
                &manifest,
                &r_updater::ApplyServices {
                    runner: &bad_bridge,
                    hook: &RuumWatchdogHook,
                    spawner: &bad_spawner,
                },
            )
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(bad_spawner.calls().is_empty());
    }

    #[test]
    fn apply_update_windows_inno_msi_and_sync_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let app_dir = tmp.path().join("install");
        let cli_bin_dir = tmp.path().join("localappdata/Programs/ruum/bin");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&cli_bin_dir).unwrap();
        fs::write(app_dir.join("ruum.exe"), b"new-cli-bytes").unwrap();
        fs::write(app_dir.join("ruum-gui.exe"), b"new-gui-bytes").unwrap();
        fs::write(
            app_dir.join(crate::payload::PACK_FILE_NAME),
            b"new-pack-bytes",
        )
        .unwrap();
        fs::write(cli_bin_dir.join("ruum.exe"), b"old-cli-bytes").unwrap();

        let pid_path = tmp.path().join("watchdog.pid");
        fs::write(&pid_path, "4242\n").unwrap();

        let ok_cmd = || CommandOutput {
            status_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        };
        let runner = MockRunner {
            handlers: Mutex::new(VecDeque::from(vec![
                CommandOutput {
                    status_code: 0,
                    stdout: "\"ruum.exe\",\"4242\"\n".to_owned(),
                    stderr: String::new(),
                },
                ok_cmd(),
                ok_cmd(),
            ])),
            ..MockRunner::default()
        };

        let env = UpdateEnv {
            os: Some(UpdateOs::Windows),
            exe_path: app_dir.join("ruum-gui.exe"),
            home: Some(tmp.path().join("home")),
            local_appdata: Some(tmp.path().join("localappdata")),
            inno_installed: Some(true),
            ..UpdateEnv::default()
        };

        assert!(sync_windows_cli_with(&env, Some(&pid_path), &runner).unwrap());
        assert_eq!(
            fs::read(cli_bin_dir.join("ruum.exe")).unwrap(),
            b"new-cli-bytes"
        );
        assert!(
            !sync_windows_cli_with(&env, Some(&pid_path), &runner).unwrap()
        );

        let adapter = WindowsUpdateAdapter::inner();
        let manifest = sample_manifest("0.3.0", "stable");
        let setup_exe = tmp.path().join("ruum-0.3.0-x86_64-windows-setup.exe");
        let msi_file = tmp.path().join("ruum-0.3.0-x86_64-windows.msi");
        let spawner = MockSpawner::default();
        let noop_runner = MockRunner::default();
        let noop_bridge = AiCliRunnerBridge(&noop_runner);

        let inno_res = adapter
            .apply_with_services(
                &env,
                InstallKind::WindowsInno,
                &setup_exe,
                &manifest,
                &r_updater::ApplyServices {
                    runner: &noop_bridge,
                    hook: &RuumWatchdogHook,
                    spawner: &spawner,
                },
            )
            .unwrap();
        assert!(matches!(inno_res, ApplyOutcome::InstallerLaunched { .. }));

        let msi_res = adapter
            .apply_with_services(
                &env,
                InstallKind::WindowsMsi,
                &msi_file,
                &manifest,
                &r_updater::ApplyServices {
                    runner: &noop_bridge,
                    hook: &RuumWatchdogHook,
                    spawner: &spawner,
                },
            )
            .unwrap();
        assert!(matches!(msi_res, ApplyOutcome::InstallerLaunched { .. }));

        let spawned = spawner.calls();
        assert_eq!(spawned[0].program, setup_exe);
        assert_eq!(
            spawned[0].args,
            vec!["/SILENT", "/CLOSEAPPLICATIONS", "/RESTARTAPPLICATIONS"]
        );
        assert_eq!(spawned[1].program, PathBuf::from("powershell.exe"));
        assert!(spawned[1].hide_window);
        assert!(
            spawned[1]
                .envs
                .iter()
                .any(|(k, _)| k == "R_UPDATER_OLD_PID")
        );
        assert!(
            spawned[1]
                .envs
                .iter()
                .any(|(k, _)| k == "R_UPDATER_MSI_PATH")
        );
    }

    #[test]
    fn linux_upgrade_commands_handle_beta_distros_tarball_and_validation() {
        let adapter = UpdateFactory::create_for(UpdateOs::Linux);
        let mut deb_rpm_manifest = sample_manifest("0.4.0-beta.1", "beta");
        deb_rpm_manifest.assets.insert(
            "linux-x86_64-deb".to_owned(),
            ManifestAsset {
                filename: "ruum-0.4.0-beta.1-x86_64-linux.deb".to_owned(),
                path:
                    "releases/v0.4.0-beta.1/ruum-0.4.0-beta.1-x86_64-linux.deb"
                        .to_owned(),
                fallback_url: "https://github.com/JsonLee12138/Ruum/releases/\
                               download/v0.4.0-beta.1/\
                               ruum-0.4.0-beta.1-x86_64-linux.deb"
                    .to_owned(),
                sha256: "ABCDEF0123456789".repeat(4),
                size: 2048,
            },
        );
        deb_rpm_manifest.assets.insert(
            "linux-x86_64-rpm".to_owned(),
            ManifestAsset {
                filename: "ruum-0.4.0-beta.1-x86_64-linux.rpm".to_owned(),
                path:
                    "releases/v0.4.0-beta.1/ruum-0.4.0-beta.1-x86_64-linux.rpm"
                        .to_owned(),
                fallback_url: "https://github.com/JsonLee12138/Ruum/releases/\
                               download/v0.4.0-beta.1/\
                               ruum-0.4.0-beta.1-x86_64-linux.rpm"
                    .to_owned(),
                sha256: "0123456789abcdef".repeat(4),
                size: 4096,
            },
        );

        let arch_env = UpdateEnv {
            os: Some(UpdateOs::Linux),
            arch: Some(UpdateArch::X86_64),
            exe_path: PathBuf::from("/usr/bin/ruum-gui"),
            linux_os_release: Some("ID=omarchy\nID_LIKE=arch\n".to_owned()),
            ..UpdateEnv::default()
        };
        // Opt-in beta with stable manifest uses `yay -S ruum-bin` (not forced to beta).
        assert_eq!(
            adapter.recommended_upgrade_command_with_channel(
                &arch_env,
                InstallKind::LinuxSystemPackage,
                UpdateChannel::Beta,
                DEFAULT_UPDATE_BASE_URL,
                Some(&sample_manifest("0.4.0", "stable")),
            ),
            "yay -S ruum-bin"
        );
        // Opt-in beta with beta manifest uses install.sh --channel beta.
        assert_eq!(
            adapter.recommended_upgrade_command_with_channel(
                &arch_env,
                InstallKind::LinuxSystemPackage,
                UpdateChannel::Beta,
                DEFAULT_UPDATE_BASE_URL,
                Some(&deb_rpm_manifest),
            ),
            format!(
                "curl -fsSL {DEFAULT_UPDATE_BASE_URL}/install.sh | \
                 sh -s -- --channel beta"
            )
        );

        let deb_env = UpdateEnv {
            linux_os_release: Some("ID=ubuntu\nID_LIKE=debian\n".to_owned()),
            ..arch_env.clone()
        };
        let deb_cmd = adapter.recommended_upgrade_command_with_channel(
            &deb_env,
            InstallKind::LinuxSystemPackage,
            UpdateChannel::Beta,
            DEFAULT_UPDATE_BASE_URL,
            Some(&deb_rpm_manifest),
        );
        assert!(deb_cmd.contains("sudo apt install -y"));
        assert!(deb_cmd.contains("ruum-0.4.0-beta.1-x86_64-linux.deb"));

        let fed_env = UpdateEnv {
            linux_os_release: Some("ID=\"fedora\"\n".to_owned()),
            ..arch_env
        };
        let fed_cmd = adapter.recommended_upgrade_command_with_channel(
            &fed_env,
            InstallKind::LinuxSystemPackage,
            UpdateChannel::Beta,
            DEFAULT_UPDATE_BASE_URL,
            Some(&deb_rpm_manifest),
        );
        assert!(fed_cmd.contains("sudo dnf install -y"));
        assert!(fed_cmd.contains("ruum-0.4.0-beta.1-x86_64-linux.rpm"));
    }
}
