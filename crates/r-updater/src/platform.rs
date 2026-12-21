//! Tri-platform install-kind detection, self-update execution, and upgrade
//! command formatting behind [`UpdateAdapter`] and [`UpdateFactory`].

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::config::{AppIdentity, UpdateChannel};
use crate::types::{
    ApplyOutcome, CommandRunner, DefaultDetachedSpawner, DetachedSpawner,
    InstallKind, Manifest, ManifestAsset, NoopLifecycleHook, UpdateArch,
    UpdateEnv, UpdateLifecycleHook, UpdateOs,
};
use crate::verify::{
    resolve_update_base_url_for, validate_asset_path, validate_safe_filename,
    validate_update_url,
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

const MACOS_ADMIN_UPDATE_JXA: &str = "\
ObjC.import('Foundation');\
const env = $.NSProcessInfo.processInfo.environment;\
const src = ObjC.unwrap(env.objectForKey('R_UPDATER_APP_SRC'));\
const dst = ObjC.unwrap(env.objectForKey('R_UPDATER_APP_DST'));\
const bak = ObjC.unwrap(env.objectForKey('R_UPDATER_APP_BAK'));\
if (!src || !dst || !bak) { throw new Error('missing R_UPDATER_APP_* env'); }\
const q = (s) => \"'\" + String(s).replace(/'/g, \"'\\\\''\") + \"'\";\
const app = Application.currentApplication();\
app.includeStandardAdditions = true;\
const cmd = 'rm -rf ' + q(bak) + ' && if [ -e ' + q(dst) + ' ]; then mv ' + q(dst) + ' ' + q(bak) + '; fi && ' +\
'if ditto ' + q(src) + ' ' + q(dst) + '; then rm -rf ' + q(bak) + '; else ' +\
'rm -rf ' + q(dst) + '; if [ -e ' + q(bak) + ' ]; then mv ' + q(bak) + ' ' + q(dst) + '; fi; exit 1; fi';\
app.doShellScript(cmd, { administratorPrivileges: true });";

const WIN_MSI_WAIT_AND_INSTALL_PS: &str = "\
$oldPid = [int]$env:R_UPDATER_OLD_PID;\
$msiPath = $env:R_UPDATER_MSI_PATH;\
$guiExe = $env:R_UPDATER_GUI_EXE;\
$deadline = (Get-Date).AddSeconds(30);\
while ($oldPid -gt 0 -and (Get-Date) -lt $deadline) {\
  if (-not (Get-Process -Id $oldPid -ErrorAction SilentlyContinue)) { break }\
  Start-Sleep -Milliseconds 250;\
}\
$proc = Start-Process -FilePath 'msiexec.exe' -ArgumentList @('/i', $msiPath, '/passive') -Wait -PassThru;\
if ($proc.ExitCode -eq 0 -and $guiExe -and (Test-Path -LiteralPath $guiExe)) {\
  Start-Process -FilePath $guiExe;\
}";

/// Runtime collaborators passed when applying an update (enables deterministic
/// injection of mock command runners, lifecycle hooks, and detached spawners).
pub struct ApplyServices<'a> {
    pub runner: &'a dyn CommandRunner,
    pub hook: &'a dyn UpdateLifecycleHook,
    pub spawner: &'a dyn DetachedSpawner,
}

impl fmt::Debug for ApplyServices<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApplyServices")
            .field("hook", &self.hook)
            .finish_non_exhaustive()
    }
}

/// OS-specific update detection and application adapter.
pub trait UpdateAdapter: Send + Sync + fmt::Debug {
    fn os_kind(&self) -> UpdateOs;
    fn identity(&self) -> &AppIdentity;
    fn detect_install_kind(&self, env: &UpdateEnv) -> InstallKind;
    fn can_self_update(&self, env: &UpdateEnv, kind: InstallKind) -> bool;

    fn recommended_upgrade_command(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        base_url: &str,
        manifest: Option<&Manifest>,
    ) -> String {
        self.recommended_upgrade_command_with_channel(
            env,
            kind,
            UpdateChannel::Stable,
            base_url,
            manifest,
        )
    }

    fn recommended_upgrade_command_with_channel(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        channel: UpdateChannel,
        base_url: &str,
        manifest: Option<&Manifest>,
    ) -> String {
        recommended_upgrade_command_with_identity(
            self.identity(),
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
    ) -> io::Result<ApplyOutcome> {
        self.apply_update_with_hook(
            env,
            kind,
            downloaded_file,
            manifest,
            runner,
            &NoopLifecycleHook,
        )
    }

    fn apply_update_with_hook(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        downloaded_file: &Path,
        manifest: &Manifest,
        runner: &dyn CommandRunner,
        hook: &dyn UpdateLifecycleHook,
    ) -> io::Result<ApplyOutcome>;
}

/// macOS update adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacOsUpdateAdapter {
    identity: AppIdentity,
}

impl MacOsUpdateAdapter {
    #[must_use]
    pub const fn new(identity: AppIdentity) -> Self {
        Self { identity }
    }

    /// Locate the enclosing `.app` bundle root for `exe_path`.
    #[must_use]
    pub fn app_bundle_root(&self, exe_path: &Path) -> Option<PathBuf> {
        let canonical = dunce::canonicalize(exe_path)
            .unwrap_or_else(|_| exe_path.to_path_buf());
        let segments = normalized_segments(&canonical);
        let bundle_name = &self.identity.macos_app_bundle;
        for (idx, seg) in segments.iter().enumerate() {
            if seg.eq_ignore_ascii_case(bundle_name)
                && segments
                    .get(idx + 1)
                    .is_some_and(|s| s.eq_ignore_ascii_case("Contents"))
                && segments
                    .get(idx + 2)
                    .is_some_and(|s| s.eq_ignore_ascii_case("MacOS"))
            {
                let mut cur = canonical.as_path();
                loop {
                    if cur
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case(bundle_name))
                    {
                        return Some(cur.to_path_buf());
                    }
                    cur = cur.parent()?;
                }
            }
        }
        None
    }

    pub fn apply_with_services(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        downloaded_file: &Path,
        manifest: &Manifest,
        services: &ApplyServices<'_>,
    ) -> io::Result<ApplyOutcome> {
        let runner = services.runner;
        let hook = services.hook;
        let spawner = services.spawner;
        let base_url = resolve_update_base_url_for(&self.identity, None);
        if kind != InstallKind::MacAppBundle {
            return Ok(manual_action_outcome(
                self, env, kind, &base_url, manifest,
            ));
        }

        let bundle_name = &self.identity.macos_app_bundle;
        let current_app =
            self.app_bundle_root(&env.exe_path).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "cannot locate {bundle_name} ancestor for {}",
                        env.exe_path.display()
                    ),
                )
            })?;
        let app_parent = current_app.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{bundle_name} has no parent directory"),
            )
        })?;
        let writable =
            is_dir_writable(&self.identity, app_parent, env.writable_override);

        let stage_dir = if writable {
            tempfile::Builder::new()
                .prefix(&format!(".{}-update-stage-", self.identity.app_name))
                .tempdir_in(app_parent)?
        } else {
            tempfile::Builder::new()
                .prefix(&format!("{}-update-stage-", self.identity.app_name))
                .tempdir()?
        };

        let zip_str = downloaded_file.to_string_lossy();
        let stage_str = stage_dir.path().to_string_lossy();
        let extract_out = runner.run(
            Path::new("ditto"),
            &["-xk", zip_str.as_ref(), stage_str.as_ref()],
            &[],
        )?;
        if !extract_out.success() {
            return Err(io::Error::other(format!(
                "ditto extract failed: {}",
                extract_out.stderr.trim()
            )));
        }

        let new_app = locate_app_bundle(stage_dir.path(), bundle_name)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("extracted archive does not contain {bundle_name}"),
                )
            })?;
        validate_macos_app_bundle(&new_app, &self.identity.macos_bundle_exe)?;

        if current_app.join("Contents/_CodeSignature").exists() {
            let new_app_str = new_app.to_string_lossy();
            let cs_out = runner.run(
                Path::new("codesign"),
                &["--verify", "--deep", "--strict", new_app_str.as_ref()],
                &[],
            )?;
            if !cs_out.success() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "codesign verification failed: {}",
                        cs_out.stderr.trim()
                    ),
                ));
            }
        }

        let was_running = hook.before_apply(UpdateOs::MacOs, env, runner);
        let restart_bin = current_app
            .join("Contents/MacOS")
            .join(self.identity.cli_or_gui_bin());

        let backup_app = app_parent.join(format!("{bundle_name}.bak"));
        let replace_res = if writable {
            replace_macos_app_writable(
                &new_app,
                &current_app,
                &backup_app,
                runner,
            )
        } else {
            let new_str = new_app.to_string_lossy();
            let dst_str = current_app.to_string_lossy();
            let bak_str = backup_app.to_string_lossy();
            runner
                .run(
                    Path::new("osascript"),
                    &["-l", "JavaScript", "-e", MACOS_ADMIN_UPDATE_JXA],
                    &[
                        ("R_UPDATER_APP_SRC", new_str.as_ref()),
                        ("R_UPDATER_APP_DST", dst_str.as_ref()),
                        ("R_UPDATER_APP_BAK", bak_str.as_ref()),
                    ],
                )
                .and_then(|out| {
                    if out.success() {
                        Ok(())
                    } else {
                        Err(io::Error::other(format!(
                            "osascript app update failed: {}",
                            out.stderr.trim()
                        )))
                    }
                })
        };

        if let Err(err) = replace_res {
            if was_running {
                hook.restart_after_apply(
                    UpdateOs::MacOs,
                    &restart_bin,
                    env,
                    runner,
                );
            }
            return Err(err);
        }

        if was_running {
            hook.restart_after_apply(
                UpdateOs::MacOs,
                &restart_bin,
                env,
                runner,
            );
        }

        let app_str = current_app.to_string_lossy();
        let spawned_relaunch = spawner
            .spawn_detached(
                Path::new("open"),
                &["-n", app_str.as_ref()],
                &[],
                &[],
                false,
            )
            .is_ok();

        Ok(ApplyOutcome::RestartRequired {
            message: format!(
                "Updated {bundle_name} to v{}; restarting...",
                manifest.version
            ),
            spawned_relaunch,
        })
    }
}

impl UpdateAdapter for MacOsUpdateAdapter {
    fn os_kind(&self) -> UpdateOs {
        UpdateOs::MacOs
    }

    fn identity(&self) -> &AppIdentity {
        &self.identity
    }

    fn detect_install_kind(&self, env: &UpdateEnv) -> InstallKind {
        let canonical = dunce::canonicalize(&env.exe_path)
            .unwrap_or_else(|_| env.exe_path.clone());
        if is_dev_build_path(&canonical) || is_dev_build_path(&env.exe_path) {
            return InstallKind::Development;
        }
        if self.app_bundle_root(&canonical).is_some() {
            return InstallKind::MacAppBundle;
        }
        InstallKind::CliStandalone
    }

    fn can_self_update(&self, _env: &UpdateEnv, kind: InstallKind) -> bool {
        kind == InstallKind::MacAppBundle
    }

    fn apply_update_with_hook(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        downloaded_file: &Path,
        manifest: &Manifest,
        runner: &dyn CommandRunner,
        hook: &dyn UpdateLifecycleHook,
    ) -> io::Result<ApplyOutcome> {
        self.apply_with_services(
            env,
            kind,
            downloaded_file,
            manifest,
            &ApplyServices {
                runner,
                hook,
                spawner: &DefaultDetachedSpawner,
            },
        )
    }
}

/// Linux update adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinuxUpdateAdapter {
    identity: AppIdentity,
}

impl LinuxUpdateAdapter {
    #[must_use]
    pub const fn new(identity: AppIdentity) -> Self {
        Self { identity }
    }

    fn has_desktop_entry(&self, env: &UpdateEnv) -> bool {
        let desktop = &self.identity.linux_desktop_file;
        if let Some(home) = &env.home
            && home
                .join(".local/share/applications")
                .join(desktop)
                .is_file()
        {
            return true;
        }
        if let Some(bin_dir) = env.exe_path.parent()
            && let Some(prefix) = bin_dir.parent()
            && prefix.join("share/applications").join(desktop).is_file()
        {
            return true;
        }
        false
    }

    pub fn apply_with_services(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        downloaded_file: &Path,
        manifest: &Manifest,
        services: &ApplyServices<'_>,
    ) -> io::Result<ApplyOutcome> {
        let runner = services.runner;
        let hook = services.hook;
        let spawner = services.spawner;
        let base_url = resolve_update_base_url_for(&self.identity, None);
        let app = &self.identity.app_name;
        let primary_bin = self.identity.cli_or_gui_bin();
        let gui_bin = &self.identity.gui_bin_name;

        match kind {
            InstallKind::LinuxAppImage => {
                let Some(appimage_path) = env.appimage_env.as_deref() else {
                    return Ok(manual_action_outcome(
                        self, env, kind, &base_url, manifest,
                    ));
                };
                let Some(parent) = appimage_path.parent() else {
                    return Ok(manual_action_outcome(
                        self, env, kind, &base_url, manifest,
                    ));
                };
                if !is_dir_writable(
                    &self.identity,
                    parent,
                    env.writable_override,
                ) {
                    return Ok(manual_action_outcome(
                        self, env, kind, &base_url, manifest,
                    ));
                }

                let was_running =
                    hook.before_apply(UpdateOs::Linux, env, runner);

                let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp_path = parent.join(format!(
                    ".{app}.AppImage.new.{}.{seq}",
                    std::process::id()
                ));
                let replace_res = (|| -> io::Result<()> {
                    fs::copy(downloaded_file, &tmp_path)?;
                    set_executable_mode(&tmp_path)?;
                    fs::rename(&tmp_path, appimage_path)?;
                    Ok(())
                })();
                if let Err(err) = replace_res {
                    let _ = fs::remove_file(&tmp_path);
                    if was_running {
                        hook.restart_after_apply(
                            UpdateOs::Linux,
                            appimage_path,
                            env,
                            runner,
                        );
                    }
                    return Err(err);
                }

                if was_running {
                    hook.restart_after_apply(
                        UpdateOs::Linux,
                        appimage_path,
                        env,
                        runner,
                    );
                }

                let (relaunch_envs, remove_envs) = appimage_relaunch_env(env);
                let env_refs: Vec<(&str, &str)> = relaunch_envs
                    .iter()
                    .map(|(k, v)| (*k, v.as_str()))
                    .collect();
                let spawned_relaunch = spawner
                    .spawn_detached(
                        appimage_path,
                        &[],
                        &env_refs,
                        &remove_envs,
                        false,
                    )
                    .is_ok();
                Ok(ApplyOutcome::RestartRequired {
                    message: format!(
                        "Updated AppImage to v{}; restarting...",
                        manifest.version
                    ),
                    spawned_relaunch,
                })
            }
            InstallKind::LinuxTarball => {
                let Some(exe_dir) = env.exe_path.parent() else {
                    return Ok(manual_action_outcome(
                        self, env, kind, &base_url, manifest,
                    ));
                };
                if !is_dir_writable(
                    &self.identity,
                    exe_dir,
                    env.writable_override,
                ) {
                    return Ok(manual_action_outcome(
                        self, env, kind, &base_url, manifest,
                    ));
                }

                let stage = tempfile::Builder::new()
                    .prefix(&format!("{app}-tar-stage-"))
                    .tempdir()?;
                let tar_str = downloaded_file.to_string_lossy();
                let stage_str = stage.path().to_string_lossy();
                let tar_out = runner.run(
                    Path::new("tar"),
                    &["-xzf", tar_str.as_ref(), "-C", stage_str.as_ref()],
                    &[],
                )?;
                if !tar_out.success() {
                    return Err(io::Error::other(format!(
                        "tar extract failed: {}",
                        tar_out.stderr.trim()
                    )));
                }

                let src_dir = locate_tarball_root(
                    stage.path(),
                    primary_bin,
                    gui_bin,
                )
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "tarball does not contain `{primary_bin}` binary"
                        ),
                    )
                })?;

                let was_running =
                    hook.before_apply(UpdateOs::Linux, env, runner);

                // Replace binaries atomically via temp file + rename first so
                // running inodes are unlinked (preventing ETXTBSY).
                let update_res = (|| -> io::Result<()> {
                    let src_primary = src_dir.join(primary_bin);
                    let dst_primary = exe_dir.join(primary_bin);
                    if src_primary.is_file() {
                        atomic_install_file(
                            &self.identity,
                            &src_primary,
                            &dst_primary,
                            true,
                        )?;
                    }
                    if gui_bin != primary_bin {
                        let src_gui = src_dir.join(gui_bin);
                        let dst_gui = exe_dir.join(gui_bin);
                        if src_gui.is_file() {
                            atomic_install_file(
                                &self.identity,
                                &src_gui,
                                &dst_gui,
                                true,
                            )?;
                        }
                    }
                    let install_sh = src_dir.join("install.sh");
                    if install_sh.is_file() {
                        let prefix_dir = exe_dir.parent().unwrap_or(exe_dir);
                        let bin_str = exe_dir.to_string_lossy();
                        let prefix_str = prefix_dir.to_string_lossy();
                        let sh_str = install_sh.to_string_lossy();
                        let out = runner.run(
                            Path::new("sh"),
                            &[sh_str.as_ref()],
                            &[
                                ("BINDIR", bin_str.as_ref()),
                                ("PREFIX", prefix_str.as_ref()),
                            ],
                        )?;
                        if !out.success() {
                            return Err(io::Error::other(format!(
                                "tarball install.sh failed: {}",
                                out.stderr.trim()
                            )));
                        }
                    }
                    Ok(())
                })();

                let restart_bin = exe_dir.join(primary_bin);
                if let Err(err) = update_res {
                    if was_running {
                        hook.restart_after_apply(
                            UpdateOs::Linux,
                            &restart_bin,
                            env,
                            runner,
                        );
                    }
                    return Err(err);
                }

                if was_running {
                    hook.restart_after_apply(
                        UpdateOs::Linux,
                        &restart_bin,
                        env,
                        runner,
                    );
                }

                let relaunch_target = if exe_dir.join(gui_bin).is_file() {
                    exe_dir.join(gui_bin)
                } else {
                    env.exe_path.clone()
                };
                let spawned_relaunch = spawner
                    .spawn_detached(&relaunch_target, &[], &[], &[], false)
                    .is_ok();

                Ok(ApplyOutcome::RestartRequired {
                    message: format!(
                        "Updated {app} to v{}; restarting...",
                        manifest.version
                    ),
                    spawned_relaunch,
                })
            }
            InstallKind::LinuxSystemPackage
            | InstallKind::CliStandalone
            | InstallKind::Development
            | InstallKind::MacAppBundle
            | InstallKind::WindowsInno
            | InstallKind::WindowsMsi
            | InstallKind::WindowsPortable => {
                Ok(manual_action_outcome(self, env, kind, &base_url, manifest))
            }
        }
    }
}

impl UpdateAdapter for LinuxUpdateAdapter {
    fn os_kind(&self) -> UpdateOs {
        UpdateOs::Linux
    }

    fn identity(&self) -> &AppIdentity {
        &self.identity
    }

    fn detect_install_kind(&self, env: &UpdateEnv) -> InstallKind {
        if let Some(appimage) = &env.appimage_env
            && appimage.is_file()
        {
            return InstallKind::LinuxAppImage;
        }
        if is_dev_build_path(&env.exe_path) {
            return InstallKind::Development;
        }
        let segments = normalized_segments(&env.exe_path);
        if matches!(
            segments.as_slice(),
            [first, second, ..]
                if first == "usr" && (second == "bin" || second == "lib")
        ) {
            return InstallKind::LinuxSystemPackage;
        }
        if !env.is_cli_binary {
            return InstallKind::LinuxTarball;
        }
        if let Some(parent) = env.exe_path.parent()
            && parent.join(&self.identity.gui_bin_name).is_file()
        {
            return InstallKind::LinuxTarball;
        }
        if self.has_desktop_entry(env) {
            return InstallKind::LinuxTarball;
        }
        InstallKind::CliStandalone
    }

    fn can_self_update(&self, env: &UpdateEnv, kind: InstallKind) -> bool {
        match kind {
            InstallKind::LinuxAppImage => env
                .appimage_env
                .as_deref()
                .and_then(Path::parent)
                .is_some_and(|p| {
                    is_dir_writable(&self.identity, p, env.writable_override)
                }),
            InstallKind::LinuxTarball => {
                env.exe_path.parent().is_some_and(|p| {
                    is_dir_writable(&self.identity, p, env.writable_override)
                })
            }
            _ => false,
        }
    }

    fn apply_update_with_hook(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        downloaded_file: &Path,
        manifest: &Manifest,
        runner: &dyn CommandRunner,
        hook: &dyn UpdateLifecycleHook,
    ) -> io::Result<ApplyOutcome> {
        self.apply_with_services(
            env,
            kind,
            downloaded_file,
            manifest,
            &ApplyServices {
                runner,
                hook,
                spawner: &DefaultDetachedSpawner,
            },
        )
    }
}

/// Windows update adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsUpdateAdapter {
    identity: AppIdentity,
}

impl WindowsUpdateAdapter {
    #[must_use]
    pub const fn new(identity: AppIdentity) -> Self {
        Self { identity }
    }

    /// Resolve `%LOCALAPPDATA%\Programs\<subdir>\bin` for `env`.
    #[must_use]
    pub fn cli_bin_dir(&self, env: &UpdateEnv) -> Option<PathBuf> {
        env.local_appdata
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| {
                env.home.as_ref().map(|h| h.join("AppData").join("Local"))
            })
            .map(|base| {
                base.join("Programs")
                    .join(&self.identity.windows_install_subdir)
                    .join("bin")
            })
    }

    fn is_cli_standalone_path(&self, env: &UpdateEnv) -> bool {
        if !env.is_cli_binary {
            return false;
        }
        if let Some(bin_dir) = self.cli_bin_dir(env)
            && let Some(exe_parent) = env.exe_path.parent()
            && windows_paths_equal(exe_parent, &bin_dir)
        {
            return true;
        }
        let norm = normalize_windows_str(&env.exe_path);
        let expected_suffix = format!(
            "\\programs\\{}\\bin\\{}.exe",
            self.identity.windows_install_subdir.to_ascii_lowercase(),
            self.identity.cli_or_gui_bin().to_ascii_lowercase()
        );
        norm.to_ascii_lowercase().ends_with(&expected_suffix)
    }

    fn is_under_program_files(&self, env: &UpdateEnv) -> bool {
        if let Some(pf) = &env.program_files {
            let pf_norm = normalize_windows_str(pf).to_ascii_lowercase();
            let exe_norm =
                normalize_windows_str(&env.exe_path).to_ascii_lowercase();
            let prefix = format!(
                "{}\\{}\\",
                pf_norm.trim_end_matches('\\'),
                self.identity.windows_install_subdir.to_ascii_lowercase()
            );
            if exe_norm.starts_with(&prefix) {
                return true;
            }
        }
        false
    }

    #[cfg(windows)]
    fn probe_inno_registry(&self, exe_path: &Path) -> bool {
        use std::os::windows::process::CommandExt as _;
        use std::process::{Command, Stdio};
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let Some(subkey) = self.identity.windows_inno_uninstall_key.as_deref()
        else {
            return false;
        };
        let exe_dir = exe_path
            .parent()
            .map(normalize_windows_str)
            .unwrap_or_default();
        for hive in ["HKCU", "HKLM"] {
            let full = format!("{hive}\\{subkey}");
            let Ok(out) = Command::new("reg.exe")
                .args(["query", &full, "/v", "InstallLocation"])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .output()
            else {
                continue;
            };
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                if exe_dir.is_empty()
                    || text
                        .to_ascii_lowercase()
                        .contains(&exe_dir.to_ascii_lowercase())
                {
                    return true;
                }
            }
        }
        false
    }

    #[cfg_attr(
        not(windows),
        expect(
            clippy::unused_self,
            reason = "Windows reads self.identity registry keys"
        )
    )]
    #[cfg(not(windows))]
    const fn probe_inno_registry(&self, _exe_path: &Path) -> bool {
        false
    }

    #[cfg(windows)]
    fn probe_msi_registry(&self) -> bool {
        use std::os::windows::process::CommandExt as _;
        use std::process::{Command, Stdio};
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let Some(reg_key) = self.identity.windows_msi_registry_key.as_deref()
        else {
            return false;
        };
        Command::new("reg.exe")
            .args(["query", reg_key, "/v", "installed"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[cfg_attr(
        not(windows),
        expect(
            clippy::unused_self,
            reason = "Windows reads self.identity registry keys"
        )
    )]
    #[cfg(not(windows))]
    const fn probe_msi_registry(&self) -> bool {
        false
    }

    pub fn apply_with_services(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        downloaded_file: &Path,
        manifest: &Manifest,
        services: &ApplyServices<'_>,
    ) -> io::Result<ApplyOutcome> {
        let runner = services.runner;
        let hook = services.hook;
        let spawner = services.spawner;
        let base_url = resolve_update_base_url_for(&self.identity, None);
        let cli_exe_name = format!("{}.exe", self.identity.cli_or_gui_bin());
        let gui_exe_name = format!("{}.exe", self.identity.gui_bin_name);

        match kind {
            InstallKind::WindowsInno => {
                let was_running =
                    hook.before_apply(UpdateOs::Windows, env, runner);
                if let Err(err) = spawner.spawn_detached(
                    downloaded_file,
                    &["/SILENT", "/CLOSEAPPLICATIONS", "/RESTARTAPPLICATIONS"],
                    &[],
                    &[],
                    false,
                ) {
                    if was_running {
                        let cli_exe = env.exe_path.parent().map_or_else(
                            || env.exe_path.clone(),
                            |p| p.join(&cli_exe_name),
                        );
                        hook.restart_after_apply(
                            UpdateOs::Windows,
                            &cli_exe,
                            env,
                            runner,
                        );
                    }
                    return Err(err);
                }
                Ok(ApplyOutcome::InstallerLaunched {
                    message: format!(
                        "Launched Inno installer for v{}; please wait for restart.",
                        manifest.version
                    ),
                })
            }
            InstallKind::WindowsMsi => {
                let was_running =
                    hook.before_apply(UpdateOs::Windows, env, runner);
                let pid_str = std::process::id().to_string();
                let msi_str = downloaded_file.to_string_lossy();
                let gui_exe = env.exe_path.parent().map_or_else(
                    || env.exe_path.clone(),
                    |p| p.join(&gui_exe_name),
                );
                let gui_str = gui_exe.to_string_lossy();
                if let Err(err) = spawner.spawn_detached(
                    Path::new("powershell.exe"),
                    &[
                        "-NoProfile",
                        "-NonInteractive",
                        "-WindowStyle",
                        "Hidden",
                        "-Command",
                        WIN_MSI_WAIT_AND_INSTALL_PS,
                    ],
                    &[
                        ("R_UPDATER_OLD_PID", pid_str.as_str()),
                        ("R_UPDATER_MSI_PATH", msi_str.as_ref()),
                        ("R_UPDATER_GUI_EXE", gui_str.as_ref()),
                    ],
                    &[],
                    true,
                ) {
                    if was_running {
                        let cli_exe = env.exe_path.parent().map_or_else(
                            || env.exe_path.clone(),
                            |p| p.join(&cli_exe_name),
                        );
                        hook.restart_after_apply(
                            UpdateOs::Windows,
                            &cli_exe,
                            env,
                            runner,
                        );
                    }
                    return Err(err);
                }
                Ok(ApplyOutcome::InstallerLaunched {
                    message: format!(
                        "Launched MSI installer for v{}; restarting when complete.",
                        manifest.version
                    ),
                })
            }
            InstallKind::WindowsPortable
            | InstallKind::CliStandalone
            | InstallKind::Development
            | InstallKind::MacAppBundle
            | InstallKind::LinuxAppImage
            | InstallKind::LinuxTarball
            | InstallKind::LinuxSystemPackage => {
                Ok(manual_action_outcome(self, env, kind, &base_url, manifest))
            }
        }
    }
}

impl UpdateAdapter for WindowsUpdateAdapter {
    fn os_kind(&self) -> UpdateOs {
        UpdateOs::Windows
    }

    fn identity(&self) -> &AppIdentity {
        &self.identity
    }

    fn detect_install_kind(&self, env: &UpdateEnv) -> InstallKind {
        if is_dev_build_path(&env.exe_path) {
            return InstallKind::Development;
        }
        if self.is_cli_standalone_path(env) {
            return InstallKind::CliStandalone;
        }
        match env.inno_installed {
            Some(true) => return InstallKind::WindowsInno,
            None if self.probe_inno_registry(&env.exe_path) => {
                return InstallKind::WindowsInno;
            }
            _ => {}
        }
        match env.msi_installed {
            Some(true) => return InstallKind::WindowsMsi,
            None if self.probe_msi_registry()
                || self.is_under_program_files(env) =>
            {
                return InstallKind::WindowsMsi;
            }
            _ => {}
        }
        InstallKind::WindowsPortable
    }

    fn can_self_update(&self, _env: &UpdateEnv, kind: InstallKind) -> bool {
        matches!(kind, InstallKind::WindowsInno | InstallKind::WindowsMsi)
    }

    fn apply_update_with_hook(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        downloaded_file: &Path,
        manifest: &Manifest,
        runner: &dyn CommandRunner,
        hook: &dyn UpdateLifecycleHook,
    ) -> io::Result<ApplyOutcome> {
        self.apply_with_services(
            env,
            kind,
            downloaded_file,
            manifest,
            &ApplyServices {
                runner,
                hook,
                spawner: &DefaultDetachedSpawner,
            },
        )
    }
}

/// Factory selecting the [`UpdateAdapter`] for the host or a requested OS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UpdateFactory;

impl UpdateFactory {
    /// Detect the current operating system family.
    #[must_use]
    pub const fn current_os() -> UpdateOs {
        if cfg!(target_os = "macos") {
            UpdateOs::MacOs
        } else if cfg!(windows) {
            UpdateOs::Windows
        } else {
            UpdateOs::Linux
        }
    }

    /// Instantiate the adapter for a specific target OS and [`AppIdentity`].
    #[must_use]
    pub fn create_for_identity(
        os: UpdateOs,
        identity: AppIdentity,
    ) -> Box<dyn UpdateAdapter> {
        match os {
            UpdateOs::MacOs => Box::new(MacOsUpdateAdapter::new(identity)),
            UpdateOs::Linux => Box::new(LinuxUpdateAdapter::new(identity)),
            UpdateOs::Windows => Box::new(WindowsUpdateAdapter::new(identity)),
        }
    }

    /// Instantiate the adapter for the current host OS and [`AppIdentity`].
    #[must_use]
    pub fn create_with_identity(
        identity: AppIdentity,
    ) -> Box<dyn UpdateAdapter> {
        Self::create_for_identity(Self::current_os(), identity)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinuxDistroFamily {
    Arch,
    Debian,
    Fedora,
    Other,
}

fn is_beta_release(
    channel: UpdateChannel,
    manifest: Option<&Manifest>,
) -> bool {
    manifest.map_or_else(|| channel.includes_beta(), Manifest::is_prerelease)
}

fn is_shell_safe_url(raw: &str) -> bool {
    if validate_update_url(raw).is_err() {
        return false;
    }
    !raw.trim().bytes().any(|b| {
        matches!(
            b,
            b'\''
                | b'"'
                | b'$'
                | b'`'
                | b';'
                | b'&'
                | b'|'
                | b'('
                | b')'
                | b'<'
                | b'>'
                | b'*'
                | b'?'
                | b'{'
                | b'}'
                | b'['
                | b']'
                | b'\\'
                | b'#'
                | b'~'
                | b'!'
        )
    })
}

fn sanitize_shell_base_url(identity: &AppIdentity, base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if is_shell_safe_url(trimmed) {
        trimmed.to_owned()
    } else {
        identity
            .default_base_url
            .trim()
            .trim_end_matches('/')
            .to_owned()
    }
}

fn is_shell_safe_filename(raw: &str) -> bool {
    validate_safe_filename(raw).is_ok()
        && raw.trim().bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
        })
}

fn validated_sha256_lower(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    (lower.len() == 64 && lower.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(lower)
}

fn classify_distro_token(token: &str) -> Option<LinuxDistroFamily> {
    match token.trim().to_ascii_lowercase().as_str() {
        "arch" | "omarchy" | "manjaro" | "endeavouros" | "cachyos"
        | "garuda" | "artix" => Some(LinuxDistroFamily::Arch),
        "debian" | "ubuntu" | "linuxmint" | "pop" | "kali" | "elementary"
        | "zorin" | "raspbian" => Some(LinuxDistroFamily::Debian),
        "fedora" | "rhel" | "centos" | "rocky" | "almalinux" | "ol"
        | "nobara" => Some(LinuxDistroFamily::Fedora),
        _ => None,
    }
}

fn parse_os_release_field<'a>(raw: &'a str, key: &str) -> Option<&'a str> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(key)
            && let Some(val) = rest.strip_prefix('=')
        {
            let unquoted = val
                .trim()
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| {
                    val.trim()
                        .strip_prefix('\'')
                        .and_then(|s| s.strip_suffix('\''))
                })
                .unwrap_or_else(|| val.trim());
            if !unquoted.is_empty() {
                return Some(unquoted);
            }
        }
    }
    None
}

pub(crate) fn parse_linux_distro_family(
    os_release: Option<&str>,
) -> LinuxDistroFamily {
    let Some(raw) = os_release else {
        return LinuxDistroFamily::Other;
    };
    if let Some(id_val) = parse_os_release_field(raw, "ID") {
        for token in id_val.split_whitespace() {
            if let Some(family) = classify_distro_token(token) {
                return family;
            }
        }
    }
    if let Some(id_like) = parse_os_release_field(raw, "ID_LIKE") {
        for token in id_like.split_whitespace() {
            if let Some(family) = classify_distro_token(token) {
                return family;
            }
        }
    }
    LinuxDistroFamily::Other
}

fn is_usr_local_unwritable(identity: &AppIdentity, env: &UpdateEnv) -> bool {
    let segs = normalized_segments(&env.exe_path);
    let under_usr_local = matches!(
        segs.as_slice(),
        [first, second, ..]
            if first.eq_ignore_ascii_case("usr")
                && second.eq_ignore_ascii_case("local")
    );
    under_usr_local
        && env.exe_path.parent().is_some_and(|p| {
            !is_dir_writable(identity, p, env.writable_override)
        })
}

fn format_install_sh_command(
    base: &str,
    cli_only: bool,
    is_beta: bool,
    sudo_prefix: Option<&str>,
) -> String {
    let mut flags = Vec::new();
    if cli_only {
        flags.push("--cli-only");
    }
    if let Some(prefix) = sudo_prefix {
        flags.push("--prefix");
        flags.push(prefix);
    }
    if is_beta {
        flags.push("--channel");
        flags.push("beta");
    }
    let sh_cmd = if sudo_prefix.is_some() {
        "sudo sh"
    } else {
        "sh"
    };
    if flags.is_empty() {
        format!("curl -fsSL {base}/install.sh | {sh_cmd}")
    } else {
        format!(
            "curl -fsSL {base}/install.sh | {sh_cmd} -s -- {}",
            flags.join(" ")
        )
    }
}

fn build_linux_pkg_install_command(
    base: &str,
    asset: &ManifestAsset,
    install_cmd: &str,
) -> Option<String> {
    let safe_path = validate_asset_path(&asset.path).ok()?;
    if !is_shell_safe_url(&asset.fallback_url)
        || !is_shell_safe_filename(&asset.filename)
    {
        return None;
    }
    let sha256 = validated_sha256_lower(&asset.sha256)?;
    let primary_url = format!("{base}/v1/download/{safe_path}");
    if !is_shell_safe_url(&primary_url) {
        return None;
    }
    let filename = asset.filename.trim();
    let fallback_url = asset.fallback_url.trim();
    Some(format!(
        "sh -c 'd=$(mktemp -d) && trap \"rm -rf \\\"$d\\\"\" EXIT && \
         chmod 755 \"$d\" && f=\"$d/{filename}\" && \
         (if command -v curl >/dev/null 2>&1; then \
         curl -fsSL {primary_url} -o \"$f\" || \
         curl -fsSL {fallback_url} -o \"$f\"; \
         else wget -qO \"$f\" {primary_url} || \
         wget -qO \"$f\" {fallback_url}; fi) && \
         printf \"%s  %s\\n\" {sha256} \"$f\" | sha256sum -c - && \
         {install_cmd} \"$f\"'"
    ))
}

fn linux_system_pkg_upgrade_command(
    identity: &AppIdentity,
    os_release: Option<&str>,
    arch: UpdateArch,
    base_url: &str,
    is_beta: bool,
    manifest: Option<&Manifest>,
) -> String {
    let arch_s = arch.as_str();
    match parse_linux_distro_family(os_release) {
        LinuxDistroFamily::Arch => {
            if is_beta {
                format_install_sh_command(base_url, false, true, None)
            } else if let Some(aur_pkg) = identity.arch_aur_package.as_deref() {
                format!("yay -S {aur_pkg}")
            } else {
                format_install_sh_command(base_url, false, false, None)
            }
        }
        LinuxDistroFamily::Debian => {
            let key = format!("linux-{arch_s}-deb");
            if let Some(asset) = manifest.and_then(|m| m.assets.get(&key))
                && let Some(cmd) = build_linux_pkg_install_command(
                    base_url,
                    asset,
                    "sudo apt install -y",
                )
            {
                return cmd;
            }
            format_install_sh_command(base_url, false, is_beta, None)
        }
        LinuxDistroFamily::Fedora => {
            let key = format!("linux-{arch_s}-rpm");
            if let Some(asset) = manifest.and_then(|m| m.assets.get(&key))
                && let Some(cmd) = build_linux_pkg_install_command(
                    base_url,
                    asset,
                    "sudo dnf install -y",
                )
            {
                return cmd;
            }
            format_install_sh_command(base_url, false, is_beta, None)
        }
        LinuxDistroFamily::Other => {
            format_install_sh_command(base_url, false, is_beta, None)
        }
    }
}

/// Format a one-line upgrade command using [`AppIdentity`], [`UpdateEnv`], and
/// [`UpdateChannel`].
#[must_use]
pub fn recommended_upgrade_command_with_identity(
    identity: &AppIdentity,
    os: UpdateOs,
    env: &UpdateEnv,
    kind: InstallKind,
    channel: UpdateChannel,
    base_url: &str,
    manifest: Option<&Manifest>,
) -> String {
    let base = sanitize_shell_base_url(identity, base_url);
    let is_beta = is_beta_release(channel, manifest);
    let channel_env = identity.env_var_name("CHANNEL");

    match kind {
        InstallKind::CliStandalone => match os {
            UpdateOs::Windows => {
                if is_beta {
                    format!(
                        "$env:{channel_env}='beta'; irm {base}/install.ps1 | iex"
                    )
                } else {
                    format!("irm {base}/install.ps1 | iex")
                }
            }
            UpdateOs::MacOs | UpdateOs::Linux => {
                format_install_sh_command(&base, true, is_beta, None)
            }
        },
        InstallKind::WindowsInno
        | InstallKind::WindowsMsi
        | InstallKind::WindowsPortable => {
            if is_beta {
                format!(
                    "$env:{channel_env}='beta'; irm {base}/install.ps1 | iex"
                )
            } else {
                format!("irm {base}/install.ps1 | iex")
            }
        }
        InstallKind::LinuxSystemPackage => {
            let arch = env.arch.unwrap_or_else(UpdateArch::current);
            linux_system_pkg_upgrade_command(
                identity,
                env.linux_os_release.as_deref(),
                arch,
                &base,
                is_beta,
                manifest,
            )
        }
        InstallKind::LinuxTarball => {
            let sudo_prefix =
                is_usr_local_unwritable(identity, env).then_some("/usr/local");
            format_install_sh_command(&base, false, is_beta, sudo_prefix)
        }
        InstallKind::MacAppBundle | InstallKind::LinuxAppImage => {
            format_install_sh_command(&base, false, is_beta, None)
        }
        InstallKind::Development => {
            "git pull && cargo build --release".to_owned()
        }
    }
}

fn manual_action_outcome(
    adapter: &dyn UpdateAdapter,
    env: &UpdateEnv,
    kind: InstallKind,
    base_url: &str,
    manifest: &Manifest,
) -> ApplyOutcome {
    ApplyOutcome::ManualActionRequired {
        command: adapter.recommended_upgrade_command(
            env,
            kind,
            base_url,
            Some(manifest),
        ),
        url: Some(manifest.release_url.clone()),
    }
}

enum LdLibraryPathAction {
    KeepUnchanged,
    Set(String),
    Remove,
}

fn normalize_posix_path_str(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let trimmed = replaced.trim_end_matches('/');
    if trimmed.is_empty() && replaced.starts_with('/') {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

// Build `$APPDIR/usr/lib` using pure `/` POSIX semantics rather than host
// `Path::join` so Windows hosts never inject `\` when matching Linux
// `LD_LIBRARY_PATH` entries.
fn appdir_stale_lib_dir(appdir: &Path) -> Option<String> {
    let base = normalize_posix_path_str(&appdir.to_string_lossy());
    if base.is_empty() {
        None
    } else if base == "/" {
        Some("/usr/lib".to_owned())
    } else {
        Some(format!("{base}/usr/lib"))
    }
}

fn clean_appdir_ld_library_path(
    raw: &str,
    appdir: &Path,
) -> LdLibraryPathAction {
    let Some(stale_dir) = appdir_stale_lib_dir(appdir) else {
        return LdLibraryPathAction::KeepUnchanged;
    };
    let mut found_stale = false;
    let mut kept = Vec::new();
    for entry in raw.split(':') {
        if entry.is_empty() {
            continue;
        }
        if normalize_posix_path_str(entry) == stale_dir {
            found_stale = true;
        } else {
            kept.push(entry);
        }
    }
    if !found_stale {
        LdLibraryPathAction::KeepUnchanged
    } else if kept.is_empty() {
        LdLibraryPathAction::Remove
    } else {
        LdLibraryPathAction::Set(kept.join(":"))
    }
}

fn appimage_relaunch_env(
    env: &UpdateEnv,
) -> (Vec<(&'static str, String)>, Vec<&'static str>) {
    let mut set_envs = Vec::new();
    let mut remove_envs = vec!["APPDIR", "APPIMAGE", "ARGV0", "OWD"];
    if let (Some(appdir), Some(raw_ld)) =
        (env.appdir_env.as_deref(), env.ld_library_path.as_deref())
    {
        match clean_appdir_ld_library_path(raw_ld, appdir) {
            LdLibraryPathAction::KeepUnchanged => {}
            LdLibraryPathAction::Set(cleaned) => {
                set_envs.push(("LD_LIBRARY_PATH", cleaned));
            }
            LdLibraryPathAction::Remove => {
                remove_envs.push("LD_LIBRARY_PATH");
            }
        }
    }
    (set_envs, remove_envs)
}

fn normalized_segments(path: &Path) -> Vec<String> {
    let raw = path.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or_else(|| raw.as_ref());
    stripped
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn is_dev_build_path(path: &Path) -> bool {
    let segs = normalized_segments(path);
    segs.windows(2).any(|w| {
        matches!(
            w,
            [first, second]
                if first.eq_ignore_ascii_case("target")
                    && (second.eq_ignore_ascii_case("debug")
                        || second.eq_ignore_ascii_case("release"))
        )
    })
}

/// Normalize a Windows path string for case-insensitive lexical comparison.
#[must_use]
pub fn normalize_windows_str(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or_else(|| raw.as_ref());
    stripped
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_owned()
}

/// Case-insensitive Windows lexical path equality.
#[must_use]
pub fn windows_paths_equal(a: &Path, b: &Path) -> bool {
    normalize_windows_str(a).eq_ignore_ascii_case(&normalize_windows_str(b))
}

fn is_dir_writable(
    identity: &AppIdentity,
    dir: &Path,
    override_val: Option<bool>,
) -> bool {
    if let Some(forced) = override_val {
        return forced;
    }
    if !dir.is_dir() {
        return false;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(
        ".{}-write-probe.{}.{seq}",
        identity.app_name,
        std::process::id()
    ));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(f) => {
            drop(f);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn locate_app_bundle(stage_dir: &Path, bundle_name: &str) -> Option<PathBuf> {
    let direct = stage_dir.join(bundle_name);
    if direct.is_dir() {
        return Some(direct);
    }
    let entries = fs::read_dir(stage_dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(bundle_name))
            {
                return Some(p);
            }
            let nested = p.join(bundle_name);
            if nested.is_dir() {
                return Some(nested);
            }
        }
    }
    None
}

fn validate_macos_app_bundle(
    app_dir: &Path,
    bundle_exe: &str,
) -> io::Result<()> {
    if !app_dir.join("Contents/MacOS").join(bundle_exe).is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("macOS update bundle missing Contents/MacOS/{bundle_exe}"),
        ));
    }
    if !app_dir.join("Contents/Info.plist").is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "macOS update bundle missing Contents/Info.plist",
        ));
    }
    Ok(())
}

fn replace_macos_app_writable(
    new_app: &Path,
    current_app: &Path,
    backup_app: &Path,
    runner: &dyn CommandRunner,
) -> io::Result<()> {
    if backup_app.exists() {
        fs::remove_dir_all(backup_app)?;
    }
    if current_app.exists() {
        fs::rename(current_app, backup_app)?;
    }
    let move_res = fs::rename(new_app, current_app).or_else(|_| {
        let new_str = new_app.to_string_lossy();
        let dst_str = current_app.to_string_lossy();
        let out = runner.run(
            Path::new("ditto"),
            &[new_str.as_ref(), dst_str.as_ref()],
            &[],
        )?;
        if out.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "ditto copy failed: {}",
                out.stderr.trim()
            )))
        }
    });
    if let Err(err) = move_res {
        if current_app.exists() {
            let _ = fs::remove_dir_all(current_app);
        }
        if backup_app.exists() {
            let _ = fs::rename(backup_app, current_app);
        }
        return Err(err);
    }
    if backup_app.exists() {
        let _ = fs::remove_dir_all(backup_app);
    }
    Ok(())
}

fn locate_tarball_root(
    stage_dir: &Path,
    primary_bin: &str,
    gui_bin: &str,
) -> Option<PathBuf> {
    let has_bin = |dir: &Path| {
        dir.join(primary_bin).is_file() || dir.join(gui_bin).is_file()
    };
    if has_bin(stage_dir) {
        return Some(stage_dir.to_path_buf());
    }
    let entries = fs::read_dir(stage_dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() && has_bin(&p) {
            return Some(p);
        }
    }
    None
}

#[cfg_attr(
    not(unix),
    expect(
        clippy::missing_const_for_fn,
        clippy::unnecessary_wraps,
        reason = "Unix-only chmod; non-Unix keeps uniform Result signature"
    )
)]
fn set_executable_mode(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Atomically copy `src` into `dst` via a sibling temp file + rename.
pub fn atomic_install_file(
    identity: &AppIdentity,
    src: &Path,
    dst: &Path,
    executable: bool,
) -> io::Result<()> {
    let parent = dst.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "no parent directory")
    })?;
    fs::create_dir_all(parent)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{}-upd.{}.{seq}",
        identity.app_name,
        std::process::id()
    ));
    let res = (|| -> io::Result<()> {
        fs::copy(src, &tmp)?;
        if executable {
            set_executable_mode(&tmp)?;
        }
        if dst.exists() {
            let _ = fs::remove_file(dst);
        }
        fs::rename(&tmp, dst)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appimage_relaunch_env_normalizes_mixed_and_trailing_slashes() {
        let base_expected_remove = vec!["APPDIR", "APPIMAGE", "ARGV0", "OWD"];

        for appdir in [
            "/tmp/.mount_abc",
            "/tmp/.mount_abc/",
            "/tmp/.mount_abc//",
            r"\tmp\.mount_abc",
            r"/tmp/.mount_abc\",
            r"\tmp\.mount_abc\/",
        ] {
            let with_custom = UpdateEnv {
                appdir_env: Some(PathBuf::from(appdir)),
                ld_library_path: Some(
                    "/tmp/.mount_abc/usr/lib:/opt/custom/lib".to_owned(),
                ),
                ..UpdateEnv::default()
            };
            let (set_envs, remove_envs) = appimage_relaunch_env(&with_custom);
            assert_eq!(
                set_envs,
                vec![("LD_LIBRARY_PATH", "/opt/custom/lib".to_owned())],
                "appdir={appdir}"
            );
            assert_eq!(remove_envs, base_expected_remove, "appdir={appdir}");

            let solo_trailing = UpdateEnv {
                appdir_env: Some(PathBuf::from(appdir)),
                ld_library_path: Some("/tmp/.mount_abc/usr/lib/".to_owned()),
                ..UpdateEnv::default()
            };
            let (set_solo, remove_solo) = appimage_relaunch_env(&solo_trailing);
            assert!(set_solo.is_empty(), "appdir={appdir}");
            assert_eq!(
                remove_solo,
                vec!["APPDIR", "APPIMAGE", "ARGV0", "OWD", "LD_LIBRARY_PATH"],
                "appdir={appdir}"
            );
        }

        // Unrelated LD_LIBRARY_PATH stays untouched.
        let unrelated = UpdateEnv {
            appdir_env: Some(PathBuf::from(r"/tmp/.mount_abc\")),
            ld_library_path: Some("/opt/custom/lib:/usr/local/lib".to_owned()),
            ..UpdateEnv::default()
        };
        let (set_unrel, remove_unrel) = appimage_relaunch_env(&unrelated);
        assert!(set_unrel.is_empty());
        assert_eq!(remove_unrel, base_expected_remove);
    }
}
