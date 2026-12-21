//! Cross-platform detection and scoped native command cleanup for
//! package-manager and toolchain caches (`pnpm`, `uv`, `npm`, `pip`, `go`,
//! `bun`).
//!
//! Zero `service`-feature or C `-sys` dependencies so `ruum-scan`
//! (`default-features = false`) and `removal.rs`/`export.rs` share the exact
//! same matching and tool-home guard rules.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::removal_adapter::strip_windows_extended_prefix_path;

/// Idle timeout for a native package-manager cleanup invocation.
pub const TOOL_CLEAN_IDLE_TIMEOUT: Duration = Duration::from_mins(3);
/// Hard upper cap on total runtime for any single native cleanup command.
pub const TOOL_CLEAN_MAX_TIMEOUT: Duration = Duration::from_mins(10);

/// Operating system family for tool cache matching and CLI resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolCleanerOs {
    MacOs,
    Linux,
    Windows,
}

/// Environment inputs needed to match tool cache paths and discover binaries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolCleanerEnv {
    pub home: Option<PathBuf>,
    pub path: Option<OsString>,
    pub local_appdata: Option<PathBuf>,
    pub appdata: Option<PathBuf>,
    pub xdg_cache_home: Option<PathBuf>,
    pub xdg_data_home: Option<PathBuf>,
    pub pnpm_home: Option<PathBuf>,
    pub cargo_home: Option<PathBuf>,
    pub bun_install: Option<PathBuf>,
    pub uv_cache_dir: Option<PathBuf>,
    pub npm_config_cache: Option<PathBuf>,
    pub gomodcache: Option<PathBuf>,
    pub gocache: Option<PathBuf>,
    pub gopath: Option<PathBuf>,
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

impl ToolCleanerEnv {
    /// Capture the current process environment once per probe or cleanup run.
    #[must_use]
    pub fn current() -> Self {
        Self {
            home: std::env::home_dir(),
            path: std::env::var_os("PATH"),
            local_appdata: non_empty_env_path("LOCALAPPDATA"),
            appdata: non_empty_env_path("APPDATA"),
            xdg_cache_home: non_empty_env_path("XDG_CACHE_HOME"),
            xdg_data_home: non_empty_env_path("XDG_DATA_HOME"),
            pnpm_home: non_empty_env_path("PNPM_HOME"),
            cargo_home: non_empty_env_path("CARGO_HOME"),
            bun_install: non_empty_env_path("BUN_INSTALL"),
            uv_cache_dir: non_empty_env_path("UV_CACHE_DIR"),
            npm_config_cache: non_empty_env_path("npm_config_cache")
                .or_else(|| non_empty_env_path("NPM_CONFIG_CACHE")),
            gomodcache: non_empty_env_path("GOMODCACHE"),
            gocache: non_empty_env_path("GOCACHE"),
            gopath: non_empty_env_path("GOPATH"),
        }
    }

    /// Minimal environment with only `home` (for remote trees and AI prompts).
    #[must_use]
    pub fn with_home(home: Option<&Path>) -> Self {
        Self {
            home: home.map(Path::to_path_buf),
            ..Self::default()
        }
    }
}

/// Supported package-manager and toolchain cache cleaners.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolKind {
    Pnpm,
    Uv,
    Npm,
    Pip,
    GoModCache,
    GoBuildCache,
    Bun,
}

/// Semantic effect of the native command on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolCleanIntent {
    /// Removes only unreferenced / dangling cache entries; keeps dir intact.
    Prune,
    /// Empties the scoped cache using the tool's own locking and permissions.
    Purge,
}

/// Validated, path-scoped native cleanup specification for a marked directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCleanSpec {
    pub tool: ToolKind,
    pub intent: ToolCleanIntent,
    /// Exact directory marked by the user.
    pub target_dir: PathBuf,
    /// Parent cache root passed to `--cache` when `target_dir` is `_cacache`.
    pub scoped_arg_dir: PathBuf,
}

impl ToolCleanSpec {
    /// Short command badge displayed in Review and AI Confirmation rows.
    #[must_use]
    pub const fn display_command(&self) -> &'static str {
        match self.tool {
            ToolKind::Pnpm => "pnpm store prune",
            ToolKind::Uv => "uv cache prune",
            ToolKind::Npm => "npm cache clean",
            ToolKind::Pip => "pip cache purge",
            ToolKind::GoModCache => "go clean -modcache",
            ToolKind::GoBuildCache => "go clean -cache",
            ToolKind::Bun => "bun pm cache rm",
        }
    }

    /// Returns `true` when the command prunes unreferenced entries in-place
    /// rather than deleting the whole directory.
    #[must_use]
    pub const fn is_prune(&self) -> bool {
        matches!(self.intent, ToolCleanIntent::Prune)
    }
}

/// Outcome of attempting native CLI cleanup for a matched target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolCleanOutcome {
    /// Native command succeeded (`status == 0`).
    Cleaned,
    /// Native CLI was absent, failed, timed out, or could not accept the path;
    /// caller should fall back to normal file/trash removal.
    FallbackNeeded(String),
    /// Cooperative cancellation was triggered; caller must NOT fall back.
    Cancelled,
}

/// Captured output of a tool CLI invocation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolCommandOutput {
    pub status_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Activity-idle and total runtime caps for a tool cleanup invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolCommandTimeouts {
    pub idle: Duration,
    pub max: Duration,
}

impl Default for ToolCommandTimeouts {
    fn default() -> Self {
        Self {
            idle: TOOL_CLEAN_IDLE_TIMEOUT,
            max: TOOL_CLEAN_MAX_TIMEOUT,
        }
    }
}

/// Subprocess execution abstraction for deterministic offline testing.
pub trait ToolCommandRunner: Send + Sync {
    fn run_cancellable(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, OsString)],
        current_dir: &Path,
        timeouts: ToolCommandTimeouts,
        cancel: Option<&AtomicBool>,
    ) -> io::Result<ToolCommandOutput>;
}

/// Production [`ToolCommandRunner`] with safe non-interactive defaults.
///
/// Spawns with `stdin = null`, `CREATE_NO_WINDOW`, a neutral working
/// directory, npm `.cmd` shim unwrapping on Windows, and cooperative
/// cancellation without blocking `.join()` on timeout/cancel.
#[derive(Clone, Copy, Debug, Default)]
pub struct StdToolCommandRunner;

impl ToolCommandRunner for StdToolCommandRunner {
    fn run_cancellable(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, OsString)],
        current_dir: &Path,
        timeouts: ToolCommandTimeouts,
        cancel: Option<&AtomicBool>,
    ) -> io::Result<ToolCommandOutput> {
        run_tool_command_cancellable(
            program,
            args,
            envs,
            current_dir,
            timeouts,
            cancel,
        )
    }
}

/// Pure remote POSIX shell command specification for `export.rs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteToolShellSpec {
    pub tool: ToolKind,
    pub is_prune: bool,
    pub display_command: &'static str,
    pub bin_names: &'static [&'static str],
    pub env_overrides: Vec<(&'static str, String)>,
    pub args: Vec<String>,
}

/// OS-specific tool cache matching, tool-home root listing, binary discovery,
/// and scoped command execution.
pub trait ToolCleanerAdapter: Send + Sync + std::fmt::Debug {
    fn os_kind(&self) -> ToolCleanerOs;

    /// Pure lexical O(1) path matcher (zero filesystem I/O).
    fn match_path(
        &self,
        path: &Path,
        env: &ToolCleanerEnv,
    ) -> Option<ToolCleanSpec> {
        match_path_for_os(path, self.os_kind(), env)
    }

    /// Directories holding tool binaries, global packages, or credentials that
    /// must never be deleted as a whole.
    fn tool_home_roots(&self, env: &ToolCleanerEnv) -> Vec<PathBuf> {
        tool_home_roots_for_os(self.os_kind(), env)
    }

    /// Build an enriched `PATH` containing standard developer toolchain dirs.
    fn enriched_path(&self, env: &ToolCleanerEnv) -> OsString {
        enriched_path_for_os(self.os_kind(), env)
    }

    /// Ordered candidate executable paths for `tool`.
    fn candidate_binaries(
        &self,
        tool: ToolKind,
        env: &ToolCleanerEnv,
    ) -> Vec<PathBuf> {
        candidate_binaries_for_os(self.os_kind(), tool, env)
    }

    /// Locate the first usable executable for `tool`.
    fn resolve_binary(
        &self,
        tool: ToolKind,
        env: &ToolCleanerEnv,
    ) -> Option<PathBuf> {
        self.candidate_binaries(tool, env)
            .into_iter()
            .find(|path| is_usable_executable(self.os_kind(), path))
    }

    /// Execute the scoped native cleanup command using [`StdToolCommandRunner`].
    fn clean(
        &self,
        spec: &ToolCleanSpec,
        env: &ToolCleanerEnv,
        cancel: Option<&AtomicBool>,
    ) -> ToolCleanOutcome {
        self.clean_with(spec, env, &StdToolCommandRunner, cancel)
    }

    /// Execute the scoped native cleanup command with an injected runner.
    fn clean_with(
        &self,
        spec: &ToolCleanSpec,
        env: &ToolCleanerEnv,
        runner: &dyn ToolCommandRunner,
        cancel: Option<&AtomicBool>,
    ) -> ToolCleanOutcome {
        execute_tool_clean(self, spec, env, runner, cancel)
    }
}

/// macOS tool cleaner adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MacOsToolCleanerAdapter;

/// Linux tool cleaner adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinuxToolCleanerAdapter;

/// Windows tool cleaner adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowsToolCleanerAdapter;

/// Factory returning the [`ToolCleanerAdapter`] for the active or requested OS.
#[derive(Clone, Copy, Debug, Default)]
pub struct ToolCleanerFactory;

impl ToolCleanerFactory {
    #[must_use]
    pub const fn current_os() -> ToolCleanerOs {
        if cfg!(target_os = "macos") {
            ToolCleanerOs::MacOs
        } else if cfg!(windows) {
            ToolCleanerOs::Windows
        } else {
            ToolCleanerOs::Linux
        }
    }

    #[must_use]
    pub fn create_for(os: ToolCleanerOs) -> Box<dyn ToolCleanerAdapter> {
        match os {
            ToolCleanerOs::MacOs => Box::new(MacOsToolCleanerAdapter),
            ToolCleanerOs::Linux => Box::new(LinuxToolCleanerAdapter),
            ToolCleanerOs::Windows => Box::new(WindowsToolCleanerAdapter),
        }
    }

    #[must_use]
    pub fn create() -> Box<dyn ToolCleanerAdapter> {
        Self::create_for(Self::current_os())
    }
}

impl ToolCleanerAdapter for MacOsToolCleanerAdapter {
    fn os_kind(&self) -> ToolCleanerOs {
        ToolCleanerOs::MacOs
    }
}

impl ToolCleanerAdapter for LinuxToolCleanerAdapter {
    fn os_kind(&self) -> ToolCleanerOs {
        ToolCleanerOs::Linux
    }
}

impl ToolCleanerAdapter for WindowsToolCleanerAdapter {
    fn os_kind(&self) -> ToolCleanerOs {
        ToolCleanerOs::Windows
    }
}

// ── Pure cross-OS lexical path matching ────────────────────────────────────

/// Normalized lexical path for pure cross-OS segment comparison (never calls
/// host `Path::join` or `Path::components`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct LexicalPath {
    key: String,
    display: String,
    segments_key: Vec<String>,
}

fn normalize_for_os(raw: &str, os: ToolCleanerOs) -> Option<LexicalPath> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    match os {
        ToolCleanerOs::MacOs | ToolCleanerOs::Linux => {
            if !trimmed.starts_with('/') {
                return None;
            }
            let mut parts: Vec<&str> = Vec::new();
            for seg in trimmed.split('/') {
                match seg {
                    "" | "." => {}
                    ".." => {
                        parts.pop();
                    }
                    part => parts.push(part),
                }
            }
            let display = if parts.is_empty() {
                "/".to_owned()
            } else {
                format!("/{}", parts.join("/"))
            };
            let segments_key = parts
                .iter()
                .map(|s| {
                    if os == ToolCleanerOs::MacOs {
                        s.to_ascii_lowercase()
                    } else {
                        (*s).to_owned()
                    }
                })
                .collect();
            let key = if os == ToolCleanerOs::MacOs {
                display.to_ascii_lowercase()
            } else {
                display.clone()
            };
            Some(LexicalPath {
                key,
                display,
                segments_key,
            })
        }
        ToolCleanerOs::Windows => {
            let stripped = trimmed
                .strip_prefix(r"\\?\")
                .or_else(|| trimmed.strip_prefix("//?/"))
                .unwrap_or(trimmed);
            let [drive_byte, b':', b'\\' | b'/', ..] = stripped.as_bytes()
            else {
                return None;
            };
            if !drive_byte.is_ascii_alphabetic() {
                return None;
            }
            let drive = char::from(*drive_byte).to_ascii_uppercase();
            let mut parts: Vec<&str> = Vec::new();
            for seg in stripped.get(3..).unwrap_or_default().split(['\\', '/'])
            {
                match seg {
                    "" | "." => {}
                    ".." => {
                        parts.pop();
                    }
                    part => parts.push(part),
                }
            }
            let display = if parts.is_empty() {
                format!("{drive}:\\")
            } else {
                format!("{drive}:\\{}", parts.join("\\"))
            };
            let mut segments_key = Vec::with_capacity(parts.len() + 1);
            segments_key.push(format!("{drive}:").to_ascii_lowercase());
            for part in parts {
                segments_key.push(part.to_ascii_lowercase());
            }
            let key = display.to_ascii_lowercase();
            Some(LexicalPath {
                key,
                display,
                segments_key,
            })
        }
    }
}

fn join_for_os(base: &str, child: &str, os: ToolCleanerOs) -> String {
    let sep = if os == ToolCleanerOs::Windows {
        '\\'
    } else {
        '/'
    };
    let clean_base = base.trim_end_matches(['/', '\\']);
    if clean_base.is_empty() {
        format!("{sep}{child}")
    } else {
        format!("{clean_base}{sep}{child}")
    }
}

fn append_segments_for_os(
    base: &Path,
    segs: &[&str],
    os: ToolCleanerOs,
) -> Option<LexicalPath> {
    let mut joined = base.to_str()?.to_owned();
    for seg in segs {
        joined = join_for_os(&joined, seg, os);
    }
    normalize_for_os(&joined, os)
}

fn parent_display_for_os(path: &LexicalPath, os: ToolCleanerOs) -> String {
    let sep = if os == ToolCleanerOs::Windows {
        '\\'
    } else {
        '/'
    };
    if let Some(pos) = path.display.rfind(sep) {
        if os == ToolCleanerOs::Windows && pos <= 2 {
            path.display[..=pos].to_owned()
        } else if pos == 0 {
            "/".to_owned()
        } else {
            path.display[..pos].to_owned()
        }
    } else {
        path.display.clone()
    }
}

fn path_matches_base_plus(
    target: &LexicalPath,
    base: Option<&Path>,
    segs: &[&str],
    os: ToolCleanerOs,
) -> bool {
    let Some(base_path) = base else {
        return false;
    };
    let Some(expected) = append_segments_for_os(base_path, segs, os) else {
        return false;
    };
    target.key == expected.key
}

fn is_macos_data_volume_equivalent(
    target: &LexicalPath,
    expected: &LexicalPath,
) -> bool {
    if target.key == expected.key {
        return true;
    }
    target
        .key
        .strip_prefix("/system/volumes/data")
        .is_some_and(|rest| rest == expected.key)
}

fn matches_expected(
    target: &LexicalPath,
    base: Option<&Path>,
    segs: &[&str],
    os: ToolCleanerOs,
) -> bool {
    let Some(base_path) = base else {
        return false;
    };
    let Some(expected) = append_segments_for_os(base_path, segs, os) else {
        return false;
    };
    if os == ToolCleanerOs::MacOs {
        is_macos_data_volume_equivalent(target, &expected)
    } else {
        target.key == expected.key
    }
}

fn is_pnpm_store_target(
    target: &LexicalPath,
    os: ToolCleanerOs,
    env: &ToolCleanerEnv,
) -> bool {
    let home = env.home.as_deref();
    if path_matches_base_plus(target, env.pnpm_home.as_deref(), &["store"], os)
    {
        return true;
    }
    if matches_expected(target, home, &[".pnpm-store"], os) {
        return true;
    }
    match os {
        ToolCleanerOs::MacOs => {
            matches_expected(target, home, &["Library", "pnpm", "store"], os)
                || matches_expected(
                    target,
                    env.xdg_data_home.as_deref(),
                    &["pnpm", "store"],
                    os,
                )
        }
        ToolCleanerOs::Linux => {
            matches_expected(
                target,
                home,
                &[".local", "share", "pnpm", "store"],
                os,
            ) || matches_expected(
                target,
                env.xdg_data_home.as_deref(),
                &["pnpm", "store"],
                os,
            )
        }
        ToolCleanerOs::Windows => {
            matches_expected(
                target,
                env.local_appdata.as_deref(),
                &["pnpm", "store"],
                os,
            ) || matches_expected(
                target,
                home,
                &["AppData", "Local", "pnpm", "store"],
                os,
            )
        }
    }
}

fn is_uv_cache_target(
    target: &LexicalPath,
    os: ToolCleanerOs,
    env: &ToolCleanerEnv,
) -> bool {
    let home = env.home.as_deref();
    if matches_expected(target, env.uv_cache_dir.as_deref(), &[], os) {
        return true;
    }
    match os {
        ToolCleanerOs::MacOs => {
            matches_expected(target, home, &["Library", "Caches", "uv"], os)
                || matches_expected(target, home, &[".cache", "uv"], os)
        }
        ToolCleanerOs::Linux => {
            matches_expected(target, env.xdg_cache_home.as_deref(), &["uv"], os)
                || matches_expected(target, home, &[".cache", "uv"], os)
        }
        ToolCleanerOs::Windows => {
            matches_expected(
                target,
                env.local_appdata.as_deref(),
                &["uv", "cache"],
                os,
            ) || matches_expected(
                target,
                home,
                &["AppData", "Local", "uv", "cache"],
                os,
            )
        }
    }
}

fn npm_cache_root_for_target(
    target: &LexicalPath,
    os: ToolCleanerOs,
    env: &ToolCleanerEnv,
) -> Option<PathBuf> {
    let home = env.home.as_deref();
    if matches_expected(target, env.npm_config_cache.as_deref(), &[], os) {
        return Some(PathBuf::from(&target.display));
    }
    if matches_expected(
        target,
        env.npm_config_cache.as_deref(),
        &["_cacache"],
        os,
    ) {
        return Some(PathBuf::from(parent_display_for_os(target, os)));
    }
    match os {
        ToolCleanerOs::MacOs | ToolCleanerOs::Linux => {
            if matches_expected(target, home, &[".npm"], os) {
                return Some(PathBuf::from(&target.display));
            }
            if matches_expected(target, home, &[".npm", "_cacache"], os) {
                return Some(PathBuf::from(parent_display_for_os(target, os)));
            }
            None
        }
        ToolCleanerOs::Windows => {
            if matches_expected(
                target,
                env.local_appdata.as_deref(),
                &["npm-cache"],
                os,
            ) {
                return Some(PathBuf::from(&target.display));
            }
            if matches_expected(
                target,
                env.local_appdata.as_deref(),
                &["npm-cache", "_cacache"],
                os,
            ) {
                return Some(PathBuf::from(parent_display_for_os(target, os)));
            }
            if matches_expected(
                target,
                home,
                &["AppData", "Local", "npm-cache"],
                os,
            ) || matches_expected(target, home, &[".npm"], os)
            {
                return Some(PathBuf::from(&target.display));
            }
            if matches_expected(
                target,
                home,
                &["AppData", "Local", "npm-cache", "_cacache"],
                os,
            ) || matches_expected(target, home, &[".npm", "_cacache"], os)
            {
                return Some(PathBuf::from(parent_display_for_os(target, os)));
            }
            None
        }
    }
}

fn is_pip_cache_target(
    target: &LexicalPath,
    os: ToolCleanerOs,
    env: &ToolCleanerEnv,
) -> bool {
    let home = env.home.as_deref();
    match os {
        ToolCleanerOs::MacOs => {
            matches_expected(target, home, &["Library", "Caches", "pip"], os)
                || matches_expected(target, home, &[".cache", "pip"], os)
        }
        ToolCleanerOs::Linux => {
            matches_expected(
                target,
                env.xdg_cache_home.as_deref(),
                &["pip"],
                os,
            ) || matches_expected(target, home, &[".cache", "pip"], os)
        }
        ToolCleanerOs::Windows => {
            matches_expected(
                target,
                env.local_appdata.as_deref(),
                &["pip", "Cache"],
                os,
            ) || matches_expected(
                target,
                home,
                &["AppData", "Local", "pip", "Cache"],
                os,
            )
        }
    }
}

fn is_go_mod_cache_target(
    target: &LexicalPath,
    os: ToolCleanerOs,
    env: &ToolCleanerEnv,
) -> bool {
    let home = env.home.as_deref();
    matches_expected(target, env.gomodcache.as_deref(), &[], os)
        || matches_expected(target, env.gopath.as_deref(), &["pkg", "mod"], os)
        || matches_expected(target, home, &["go", "pkg", "mod"], os)
}

fn is_go_build_cache_target(
    target: &LexicalPath,
    os: ToolCleanerOs,
    env: &ToolCleanerEnv,
) -> bool {
    let home = env.home.as_deref();
    if matches_expected(target, env.gocache.as_deref(), &[], os) {
        return true;
    }
    match os {
        ToolCleanerOs::MacOs => {
            matches_expected(
                target,
                home,
                &["Library", "Caches", "go-build"],
                os,
            ) || matches_expected(target, home, &[".cache", "go-build"], os)
        }
        ToolCleanerOs::Linux => {
            matches_expected(
                target,
                env.xdg_cache_home.as_deref(),
                &["go-build"],
                os,
            ) || matches_expected(target, home, &[".cache", "go-build"], os)
        }
        ToolCleanerOs::Windows => {
            matches_expected(
                target,
                env.local_appdata.as_deref(),
                &["go-build"],
                os,
            ) || matches_expected(
                target,
                home,
                &["AppData", "Local", "go-build"],
                os,
            )
        }
    }
}

fn is_bun_cache_target(
    target: &LexicalPath,
    os: ToolCleanerOs,
    env: &ToolCleanerEnv,
) -> bool {
    let home = env.home.as_deref();
    matches_expected(
        target,
        env.bun_install.as_deref(),
        &["install", "cache"],
        os,
    ) || matches_expected(target, home, &[".bun", "install", "cache"], os)
}

/// Match a marked directory against known package-manager/toolchain cache
/// roots using pure lexical comparison for `os` (zero filesystem I/O).
#[must_use]
pub fn match_path_for_os(
    path: &Path,
    os: ToolCleanerOs,
    env: &ToolCleanerEnv,
) -> Option<ToolCleanSpec> {
    let raw = path.to_str()?;
    let norm = normalize_for_os(raw, os)?;
    let target_dir = PathBuf::from(&norm.display);

    if is_pnpm_store_target(&norm, os, env) {
        return Some(ToolCleanSpec {
            tool: ToolKind::Pnpm,
            intent: ToolCleanIntent::Prune,
            scoped_arg_dir: target_dir.clone(),
            target_dir,
        });
    }
    if is_uv_cache_target(&norm, os, env) {
        return Some(ToolCleanSpec {
            tool: ToolKind::Uv,
            intent: ToolCleanIntent::Prune,
            scoped_arg_dir: target_dir.clone(),
            target_dir,
        });
    }
    if let Some(cache_root) = npm_cache_root_for_target(&norm, os, env) {
        return Some(ToolCleanSpec {
            tool: ToolKind::Npm,
            intent: ToolCleanIntent::Purge,
            target_dir,
            scoped_arg_dir: cache_root,
        });
    }
    if is_pip_cache_target(&norm, os, env) {
        return Some(ToolCleanSpec {
            tool: ToolKind::Pip,
            intent: ToolCleanIntent::Purge,
            scoped_arg_dir: target_dir.clone(),
            target_dir,
        });
    }
    if is_go_mod_cache_target(&norm, os, env) {
        return Some(ToolCleanSpec {
            tool: ToolKind::GoModCache,
            intent: ToolCleanIntent::Purge,
            scoped_arg_dir: target_dir.clone(),
            target_dir,
        });
    }
    if is_go_build_cache_target(&norm, os, env) {
        return Some(ToolCleanSpec {
            tool: ToolKind::GoBuildCache,
            intent: ToolCleanIntent::Purge,
            scoped_arg_dir: target_dir.clone(),
            target_dir,
        });
    }
    if is_bun_cache_target(&norm, os, env) {
        return Some(ToolCleanSpec {
            tool: ToolKind::Bun,
            intent: ToolCleanIntent::Purge,
            scoped_arg_dir: target_dir.clone(),
            target_dir,
        });
    }
    None
}

/// Return tool-home root directories that hold executables, global packages,
/// or credentials for `os` (e.g. `PNPM_HOME`, `~/.cargo`, `~/.bun`).
#[must_use]
pub fn tool_home_roots_for_os(
    os: ToolCleanerOs,
    env: &ToolCleanerEnv,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push_lex = |base: Option<&Path>, segs: &[&str]| {
        if let Some(base_path) = base
            && let Some(lex) = append_segments_for_os(base_path, segs, os)
        {
            push_unique(&mut out, PathBuf::from(lex.display));
        }
    };

    let home = env.home.as_deref();
    push_lex(env.pnpm_home.as_deref(), &[]);
    push_lex(env.cargo_home.as_deref(), &[]);
    push_lex(env.bun_install.as_deref(), &[]);
    push_lex(home, &[".cargo"]);
    push_lex(home, &[".bun"]);

    match os {
        ToolCleanerOs::MacOs => {
            push_lex(home, &["Library", "pnpm"]);
            push_lex(env.xdg_data_home.as_deref(), &["pnpm"]);
        }
        ToolCleanerOs::Linux => {
            push_lex(home, &[".local", "share", "pnpm"]);
            push_lex(env.xdg_data_home.as_deref(), &["pnpm"]);
        }
        ToolCleanerOs::Windows => {
            push_lex(env.local_appdata.as_deref(), &["pnpm"]);
            push_lex(home, &["AppData", "Local", "pnpm"]);
        }
    }

    out
}

/// Build the POSIX remote tool specification for `export.rs`.
#[must_use]
pub fn remote_tool_command_for_os(
    path: &Path,
    home: Option<&Path>,
    os: ToolCleanerOs,
) -> Option<RemoteToolShellSpec> {
    if os == ToolCleanerOs::Windows {
        return None;
    }
    let env = ToolCleanerEnv::with_home(home);
    let spec = match_path_for_os(path, os, &env)?;
    let arg_dir = spec.scoped_arg_dir.to_string_lossy().into_owned();
    let (bin_names, env_overrides, args): (
        &'static [&'static str],
        Vec<(&'static str, String)>,
        Vec<String>,
    ) = match spec.tool {
        ToolKind::Pnpm => (
            &["pnpm"],
            Vec::new(),
            vec![
                "store".into(),
                "prune".into(),
                "--store-dir".into(),
                arg_dir,
            ],
        ),
        ToolKind::Uv => (
            &["uv"],
            Vec::new(),
            vec![
                "cache".into(),
                "prune".into(),
                "--cache-dir".into(),
                arg_dir,
                "--no-progress".into(),
                "--color".into(),
                "never".into(),
            ],
        ),
        ToolKind::Npm => (
            &["npm"],
            Vec::new(),
            vec![
                "cache".into(),
                "clean".into(),
                "--force".into(),
                "--cache".into(),
                arg_dir,
            ],
        ),
        ToolKind::Pip => (
            &["pip3", "pip"],
            Vec::new(),
            vec![
                "--cache-dir".into(),
                arg_dir,
                "cache".into(),
                "purge".into(),
                "--no-input".into(),
            ],
        ),
        ToolKind::GoModCache => (
            &["go"],
            vec![("GOMODCACHE", arg_dir)],
            vec!["clean".into(), "-modcache".into()],
        ),
        ToolKind::GoBuildCache => (
            &["go"],
            vec![("GOCACHE", arg_dir)],
            vec!["clean".into(), "-cache".into()],
        ),
        ToolKind::Bun => (
            &["bun"],
            vec![("BUN_INSTALL_CACHE_DIR", arg_dir)],
            vec!["pm".into(), "cache".into(), "rm".into()],
        ),
    };

    Some(RemoteToolShellSpec {
        tool: spec.tool,
        is_prune: spec.is_prune(),
        display_command: spec.display_command(),
        bin_names,
        env_overrides,
        args,
    })
}

// ── Binary discovery & enriched PATH ────────────────────────────────────────

fn push_joined_for_os(
    dirs: &mut Vec<PathBuf>,
    base: Option<&Path>,
    segs: &[&str],
    os: ToolCleanerOs,
) {
    if let Some(base_path) = base
        && let Some(lex) = append_segments_for_os(base_path, segs, os)
    {
        push_unique(dirs, PathBuf::from(lex.display));
    }
}

fn candidate_bin_dirs_for_os(
    os: ToolCleanerOs,
    env: &ToolCleanerEnv,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let home = env.home.as_deref();

    match os {
        ToolCleanerOs::MacOs => {
            push_unique(&mut dirs, PathBuf::from("/opt/homebrew/bin"));
            push_unique(&mut dirs, PathBuf::from("/usr/local/bin"));
            push_unique(&mut dirs, PathBuf::from("/usr/bin"));
            push_joined_for_os(&mut dirs, env.pnpm_home.as_deref(), &[], os);
            push_joined_for_os(&mut dirs, home, &["Library", "pnpm"], os);
            push_joined_for_os(
                &mut dirs,
                home,
                &[".local", "share", "pnpm"],
                os,
            );
            push_joined_for_os(&mut dirs, home, &[".local", "bin"], os);
            push_joined_for_os(&mut dirs, home, &[".cargo", "bin"], os);
            push_joined_for_os(&mut dirs, home, &[".bun", "bin"], os);
            push_joined_for_os(&mut dirs, home, &[".volta", "bin"], os);
            push_joined_for_os(
                &mut dirs,
                home,
                &[".local", "share", "mise", "shims"],
                os,
            );
            for nvm_bin in nvm_node_bin_dirs(home, os) {
                push_unique(&mut dirs, nvm_bin);
            }
        }
        ToolCleanerOs::Linux => {
            push_unique(&mut dirs, PathBuf::from("/usr/local/bin"));
            push_unique(&mut dirs, PathBuf::from("/usr/bin"));
            push_unique(
                &mut dirs,
                PathBuf::from("/home/linuxbrew/.linuxbrew/bin"),
            );
            push_joined_for_os(&mut dirs, env.pnpm_home.as_deref(), &[], os);
            push_joined_for_os(
                &mut dirs,
                home,
                &[".local", "share", "pnpm"],
                os,
            );
            push_joined_for_os(
                &mut dirs,
                env.xdg_data_home.as_deref(),
                &["pnpm"],
                os,
            );
            push_joined_for_os(&mut dirs, home, &[".local", "bin"], os);
            push_joined_for_os(&mut dirs, home, &[".cargo", "bin"], os);
            push_joined_for_os(&mut dirs, home, &[".bun", "bin"], os);
            push_joined_for_os(&mut dirs, home, &[".volta", "bin"], os);
            push_joined_for_os(
                &mut dirs,
                home,
                &[".local", "share", "mise", "shims"],
                os,
            );
            for nvm_bin in nvm_node_bin_dirs(home, os) {
                push_unique(&mut dirs, nvm_bin);
            }
        }
        ToolCleanerOs::Windows => {
            push_joined_for_os(&mut dirs, env.appdata.as_deref(), &["npm"], os);
            push_joined_for_os(
                &mut dirs,
                env.local_appdata.as_deref(),
                &["pnpm"],
                os,
            );
            push_joined_for_os(&mut dirs, env.pnpm_home.as_deref(), &[], os);
            push_joined_for_os(&mut dirs, home, &[".cargo", "bin"], os);
            push_joined_for_os(&mut dirs, home, &[".local", "bin"], os);
            push_joined_for_os(&mut dirs, home, &[".bun", "bin"], os);
            push_joined_for_os(&mut dirs, home, &[".volta", "bin"], os);
            push_joined_for_os(
                &mut dirs,
                env.local_appdata.as_deref(),
                &["Programs"],
                os,
            );
            push_joined_for_os(
                &mut dirs,
                home,
                &["AppData", "Roaming", "npm"],
                os,
            );
            push_joined_for_os(
                &mut dirs,
                home,
                &["AppData", "Local", "pnpm"],
                os,
            );
        }
    }
    dirs
}

fn nvm_node_bin_dirs(home: Option<&Path>, os: ToolCleanerOs) -> Vec<PathBuf> {
    if os == ToolCleanerOs::Windows {
        return Vec::new();
    }
    let Some(home_path) = home else {
        return Vec::new();
    };
    let nvm_versions = home_path.join(".nvm/versions/node");
    let Ok(entries) = fs::read_dir(&nvm_versions) else {
        return Vec::new();
    };
    let mut versions: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let bin = entry.path().join("bin");
            bin.is_dir().then_some((name, bin))
        })
        .collect();
    // Deterministic descending order so newer Node versions win first.
    versions.sort_by(|a, b| b.0.cmp(&a.0));
    versions.into_iter().map(|(_, p)| p).collect()
}

fn split_path_entries_for_os(
    path_os: &OsString,
    os: ToolCleanerOs,
) -> Vec<PathBuf> {
    let sep = if os == ToolCleanerOs::Windows {
        ';'
    } else {
        ':'
    };
    let text = path_os.to_string_lossy();
    text.split(sep)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn join_path_entries_for_os(
    entries: &[PathBuf],
    os: ToolCleanerOs,
) -> OsString {
    let sep = if os == ToolCleanerOs::Windows {
        ";"
    } else {
        ":"
    };
    let strings: Vec<String> = entries
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    OsString::from(strings.join(sep))
}

fn enriched_path_for_os(os: ToolCleanerOs, env: &ToolCleanerEnv) -> OsString {
    let mut entries: Vec<PathBuf> = Vec::new();
    if let Some(ref existing) = env.path {
        for dir in split_path_entries_for_os(existing, os) {
            push_unique(&mut entries, dir);
        }
    }
    for dir in candidate_bin_dirs_for_os(os, env) {
        push_unique(&mut entries, dir);
    }
    join_path_entries_for_os(&entries, os)
}

const fn binary_names_for_tool(
    tool: ToolKind,
    os: ToolCleanerOs,
) -> &'static [&'static str] {
    match (tool, os) {
        (ToolKind::Pnpm, ToolCleanerOs::Windows) => {
            &["pnpm.exe", "pnpm.cmd", "pnpm.bat"]
        }
        (ToolKind::Pnpm, _) => &["pnpm"],
        (ToolKind::Uv, ToolCleanerOs::Windows) => &["uv.exe"],
        (ToolKind::Uv, _) => &["uv"],
        (ToolKind::Npm, ToolCleanerOs::Windows) => {
            &["npm.exe", "npm.cmd", "npm.bat"]
        }
        (ToolKind::Npm, _) => &["npm"],
        (ToolKind::Pip, ToolCleanerOs::Windows) => &["pip.exe", "pip3.exe"],
        (ToolKind::Pip, _) => &["pip3", "pip"],
        (
            ToolKind::GoModCache | ToolKind::GoBuildCache,
            ToolCleanerOs::Windows,
        ) => &["go.exe"],
        (ToolKind::GoModCache | ToolKind::GoBuildCache, _) => &["go"],
        (ToolKind::Bun, ToolCleanerOs::Windows) => &["bun.exe"],
        (ToolKind::Bun, _) => &["bun"],
    }
}

fn candidate_binaries_for_os(
    os: ToolCleanerOs,
    tool: ToolKind,
    env: &ToolCleanerEnv,
) -> Vec<PathBuf> {
    let names = binary_names_for_tool(tool, os);
    let mut dirs = Vec::new();
    if let Some(ref existing) = env.path {
        for dir in split_path_entries_for_os(existing, os) {
            push_unique(&mut dirs, dir);
        }
    }
    for dir in candidate_bin_dirs_for_os(os, env) {
        push_unique(&mut dirs, dir);
    }

    let mut out = Vec::new();
    for dir in &dirs {
        let dir_str = dir.to_string_lossy();
        for name in names {
            let joined = join_for_os(&dir_str, name, os);
            push_unique(&mut out, PathBuf::from(joined));
        }
    }
    out
}

fn push_unique(out: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !out.contains(&candidate) {
        out.push(candidate);
    }
}

fn is_usable_executable(os: ToolCleanerOs, path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if os == ToolCleanerOs::Windows {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

// ── Execution engine & Windows shim unwrapping ──────────────────────────────

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

fn is_safe_cli_dir_arg(path_str: &str) -> bool {
    !path_str.is_empty()
        && !path_str.starts_with('-')
        && !path_str.chars().any(char::is_control)
}

fn execute_tool_clean<A: ToolCleanerAdapter + ?Sized>(
    adapter: &A,
    spec: &ToolCleanSpec,
    env: &ToolCleanerEnv,
    runner: &dyn ToolCommandRunner,
    cancel: Option<&AtomicBool>,
) -> ToolCleanOutcome {
    if is_cancelled(cancel) {
        return ToolCleanOutcome::Cancelled;
    }

    let Some(binary) = adapter.resolve_binary(spec.tool, env) else {
        return ToolCleanOutcome::FallbackNeeded(format!(
            "{} CLI not found",
            spec.display_command()
        ));
    };

    let clean_dir = if adapter.os_kind() == ToolCleanerOs::Windows {
        strip_windows_extended_prefix_path(&spec.scoped_arg_dir)
    } else {
        spec.scoped_arg_dir.clone()
    };
    let Some(dir_str) = clean_dir.to_str() else {
        return ToolCleanOutcome::FallbackNeeded(
            "non-UTF-8 path cannot be passed to native CLI".to_owned(),
        );
    };
    if adapter.os_kind() == ToolCleanerOs::Windows
        && dir_str.starts_with(r"\\?\")
    {
        return ToolCleanOutcome::FallbackNeeded(
            "path exceeds MAX_PATH for native CLI".to_owned(),
        );
    }
    if !is_safe_cli_dir_arg(dir_str) {
        return ToolCleanOutcome::FallbackNeeded(
            "unsafe characters in cache path".to_owned(),
        );
    }

    let mut args_owned: Vec<String> = Vec::new();
    let mut extra_envs: Vec<(&'static str, OsString)> = vec![
        ("PATH", adapter.enriched_path(env)),
        ("CI", OsString::from("1")),
        ("COREPACK_ENABLE_DOWNLOAD_PROMPT", OsString::from("0")),
        ("GOTOOLCHAIN", OsString::from("local")),
    ];

    match spec.tool {
        ToolKind::Pnpm => {
            args_owned.extend([
                "store".to_owned(),
                "prune".to_owned(),
                "--store-dir".to_owned(),
                dir_str.to_owned(),
            ]);
        }
        ToolKind::Uv => {
            args_owned.extend([
                "cache".to_owned(),
                "prune".to_owned(),
                "--cache-dir".to_owned(),
                dir_str.to_owned(),
                "--no-progress".to_owned(),
                "--color".to_owned(),
                "never".to_owned(),
            ]);
        }
        ToolKind::Npm => {
            args_owned.extend([
                "cache".to_owned(),
                "clean".to_owned(),
                "--force".to_owned(),
                "--cache".to_owned(),
                dir_str.to_owned(),
            ]);
        }
        ToolKind::Pip => {
            args_owned.extend([
                "--cache-dir".to_owned(),
                dir_str.to_owned(),
                "cache".to_owned(),
                "purge".to_owned(),
                "--no-input".to_owned(),
            ]);
        }
        ToolKind::GoModCache => {
            extra_envs.push(("GOMODCACHE", OsString::from(dir_str)));
            args_owned.extend(["clean".to_owned(), "-modcache".to_owned()]);
        }
        ToolKind::GoBuildCache => {
            extra_envs.push(("GOCACHE", OsString::from(dir_str)));
            args_owned.extend(["clean".to_owned(), "-cache".to_owned()]);
        }
        ToolKind::Bun => {
            extra_envs.push(("BUN_INSTALL_CACHE_DIR", OsString::from(dir_str)));
            args_owned.extend([
                "pm".to_owned(),
                "cache".to_owned(),
                "rm".to_owned(),
            ]);
        }
    }

    let arg_refs: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let neutral_dir = std::env::temp_dir();

    match runner.run_cancellable(
        &binary,
        &arg_refs,
        &extra_envs,
        &neutral_dir,
        ToolCommandTimeouts::default(),
        cancel,
    ) {
        Ok(out) if out.status_code == 0 => ToolCleanOutcome::Cleaned,
        Ok(out) => {
            if is_cancelled(cancel) {
                return ToolCleanOutcome::Cancelled;
            }
            let detail = out
                .stderr
                .lines()
                .chain(out.stdout.lines())
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("non-zero exit");
            ToolCleanOutcome::FallbackNeeded(format!(
                "{} exited with {}: {detail}",
                spec.display_command(),
                out.status_code
            ))
        }
        Err(err) if err.kind() == io::ErrorKind::Interrupted => {
            ToolCleanOutcome::Cancelled
        }
        Err(err) => {
            if is_cancelled(cancel) {
                ToolCleanOutcome::Cancelled
            } else {
                ToolCleanOutcome::FallbackNeeded(format!(
                    "{} failed: {err}",
                    spec.display_command()
                ))
            }
        }
    }
}

#[cfg(windows)]
fn is_windows_batch_script(program: &Path) -> bool {
    program
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
        })
}

#[cfg(any(windows, test))]
fn extract_npm_shim_script_path(
    content: &str,
    shim_dir: &Path,
) -> Option<PathBuf> {
    const PREFIXES: [&str; 4] = ["%~dp0\\", "%dp0%\\", "%~dp0/", "%dp0%/"];
    let lower = content.to_ascii_lowercase();
    let mut cursor = 0;

    while cursor < lower.len() {
        let rest = &lower[cursor..];
        let next = PREFIXES
            .iter()
            .filter_map(|prefix| rest.find(prefix).map(|pos| (pos, *prefix)))
            .min_by_key(|(pos, _)| *pos);
        let Some((rel_pos, prefix)) = next else {
            break;
        };
        let match_start = cursor + rel_pos;
        let path_start = match_start + prefix.len();
        cursor = path_start;

        let quoted = match_start
            .checked_sub(1)
            .and_then(|p| content.as_bytes().get(p))
            == Some(&b'"');
        let Some(tail) = content.get(path_start..) else {
            break;
        };
        let path_len = if quoted {
            let Some(end_quote) = tail.find('"') else {
                continue;
            };
            if tail
                .get(..end_quote)
                .is_some_and(|s| s.contains(['\r', '\n']))
            {
                continue;
            }
            end_quote
        } else {
            tail.find(|c: char| {
                c.is_ascii_whitespace() || matches!(c, '"' | '&' | '|' | ')')
            })
            .unwrap_or(tail.len())
        };

        let rel_path = &tail[..path_len];
        if rel_path.ends_with(['\\', '/']) {
            continue;
        }

        let mut candidate = shim_dir.to_path_buf();
        let mut has_segment = false;
        let mut rejected = false;
        for seg in rel_path.split(['\\', '/']) {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                rejected = true;
                break;
            }
            candidate.push(seg);
            has_segment = true;
        }
        let is_js = candidate
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("js")
                    || ext.eq_ignore_ascii_case("cjs")
                    || ext.eq_ignore_ascii_case("mjs")
            });
        if !rejected && has_segment && is_js && candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

#[cfg(windows)]
fn resolve_node_executable(
    shim_dir: &Path,
    path_env: &OsString,
) -> Option<PathBuf> {
    let beside_shim = shim_dir.join("node.exe");
    if beside_shim.is_file() {
        return Some(beside_shim);
    }
    for dir in std::env::split_paths(path_env) {
        let candidate = dir.join("node.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(windows)]
fn unwrap_npm_cmd_shim(
    program: &Path,
    envs: &[(&str, OsString)],
) -> Option<(PathBuf, PathBuf)> {
    const MAX_SHIM_BYTES: u64 = 32_768;

    if !is_windows_batch_script(program) {
        return None;
    }
    let meta = fs::metadata(program).ok()?;
    if meta.len() > MAX_SHIM_BYTES {
        return None;
    }
    let shim_dir = program.parent()?;
    let content = fs::read_to_string(program).ok()?;
    let js_path = extract_npm_shim_script_path(&content, shim_dir)?;
    let path_env = envs
        .iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
        .map(|(_, v)| v.clone())
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    let node_exe = resolve_node_executable(shim_dir, &path_env)?;
    Some((node_exe, js_path))
}

fn spawn_activity_reader<R: io::Read + Send + 'static>(
    pipe: Option<R>,
    start: Instant,
    last_activity_ns: Arc<AtomicU64>,
) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let Some(mut reader) = pipe else {
            return Vec::new();
        };
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if let Some(read) = chunk.get(..n) {
                        buf.extend_from_slice(read);
                    }
                    let elapsed = u64::try_from(start.elapsed().as_nanos())
                        .unwrap_or(u64::MAX);
                    last_activity_ns.fetch_max(elapsed, Ordering::AcqRel);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        buf
    })
}

fn run_tool_command_cancellable(
    program: &Path,
    args: &[&str],
    envs: &[(&str, OsString)],
    current_dir: &Path,
    timeouts: ToolCommandTimeouts,
    cancel: Option<&AtomicBool>,
) -> io::Result<ToolCommandOutput> {
    if is_cancelled(cancel) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "tool command cancelled",
        ));
    }

    let (effective_program, effective_args): (PathBuf, Vec<String>) = {
        #[cfg(windows)]
        {
            if let Some((node_exe, js_script)) =
                unwrap_npm_cmd_shim(program, envs)
            {
                let mut v = Vec::with_capacity(args.len() + 1);
                v.push(js_script.to_string_lossy().into_owned());
                v.extend(args.iter().map(|s| (*s).to_owned()));
                (node_exe, v)
            } else {
                (
                    program.to_path_buf(),
                    args.iter().map(|s| (*s).to_owned()).collect(),
                )
            }
        }
        #[cfg(not(windows))]
        {
            (
                program.to_path_buf(),
                args.iter().map(|s| (*s).to_owned()).collect(),
            )
        }
    };

    let mut cmd = Command::new(&effective_program);
    cmd.args(&effective_args);
    cmd.current_dir(current_dir);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let start = Instant::now();
    let last_activity_ns = Arc::new(AtomicU64::new(0));
    let stdout_handle = spawn_activity_reader(
        stdout_pipe,
        start,
        Arc::clone(&last_activity_ns),
    );
    let stderr_handle = spawn_activity_reader(
        stderr_pipe,
        start,
        Arc::clone(&last_activity_ns),
    );

    let max_runtime = timeouts.max.max(timeouts.idle);
    let mut backoff = Duration::from_millis(2);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if is_cancelled(cancel) {
            let _ = child.kill();
            let _ = child.wait();
            drop((stdout_handle, stderr_handle));
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "tool command cancelled",
            ));
        }
        let total_elapsed = start.elapsed();
        let total_ns =
            u64::try_from(total_elapsed.as_nanos()).unwrap_or(u64::MAX);
        let last_ns = last_activity_ns.load(Ordering::Acquire);
        let idle_elapsed =
            Duration::from_nanos(total_ns.saturating_sub(last_ns));
        if idle_elapsed >= timeouts.idle || total_elapsed >= max_runtime {
            let _ = child.kill();
            let _ = child.wait();
            drop((stdout_handle, stderr_handle));
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "tool cleanup command timed out",
            ));
        }
        let remaining_idle = timeouts.idle.saturating_sub(idle_elapsed);
        let remaining_total = max_runtime.saturating_sub(total_elapsed);
        std::thread::sleep(backoff.min(remaining_idle).min(remaining_total));
        backoff = (backoff * 2).min(Duration::from_millis(25));
    };

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();

    Ok(ToolCommandOutput {
        status_code: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct RecordedToolCall {
        program: PathBuf,
        args: Vec<String>,
        envs: Vec<(String, OsString)>,
        current_dir: PathBuf,
    }

    type ToolResponder = Box<
        dyn Fn(&Path, &[&str]) -> io::Result<ToolCommandOutput> + Send + Sync,
    >;

    struct MockToolRunner {
        calls: Mutex<Vec<RecordedToolCall>>,
        responder: ToolResponder,
    }

    impl MockToolRunner {
        fn ok() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                responder: Box::new(|_, _| {
                    Ok(ToolCommandOutput {
                        status_code: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                }),
            }
        }

        fn with_responder<F>(f: F) -> Self
        where
            F: Fn(&Path, &[&str]) -> io::Result<ToolCommandOutput>
                + Send
                + Sync
                + 'static,
        {
            Self {
                calls: Mutex::new(Vec::new()),
                responder: Box::new(f),
            }
        }
    }

    impl ToolCommandRunner for MockToolRunner {
        fn run_cancellable(
            &self,
            program: &Path,
            args: &[&str],
            envs: &[(&str, OsString)],
            current_dir: &Path,
            _timeouts: ToolCommandTimeouts,
            cancel: Option<&AtomicBool>,
        ) -> io::Result<ToolCommandOutput> {
            if is_cancelled(cancel) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "cancelled",
                ));
            }
            self.calls.lock().expect("lock").push(RecordedToolCall {
                program: program.to_path_buf(),
                args: args.iter().map(|s| (*s).to_owned()).collect(),
                envs: envs
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), v.clone()))
                    .collect(),
                current_dir: current_dir.to_path_buf(),
            });
            (self.responder)(program, args)
        }
    }

    #[test]
    fn cross_os_lexical_matching_handles_pnpm_store_and_rejects_root_or_sub() {
        let mac_env = ToolCleanerEnv::with_home(Some(Path::new("/Users/a")));
        let mac = ToolCleanerFactory::create_for(ToolCleanerOs::MacOs);
        assert_eq!(
            mac.match_path(Path::new("/Users/a/Library/pnpm/store"), &mac_env)
                .map(|s| s.tool),
            Some(ToolKind::Pnpm)
        );
        // Case-insensitive + trailing slash + Data volume on macOS.
        assert_eq!(
            mac.match_path(
                Path::new("/System/Volumes/Data/Users/a/library/pnpm/store/"),
                &mac_env,
            )
            .map(|s| s.tool),
            Some(ToolKind::Pnpm)
        );
        // PNPM_HOME root and store/v10 subdirs must NOT match.
        assert!(
            mac.match_path(Path::new("/Users/a/Library/pnpm"), &mac_env)
                .is_none()
        );
        assert!(
            mac.match_path(
                Path::new("/Users/a/Library/pnpm/store/v10"),
                &mac_env
            )
            .is_none()
        );

        let linux_env =
            ToolCleanerEnv::with_home(Some(Path::new("/home/alice")));
        let linux = ToolCleanerFactory::create_for(ToolCleanerOs::Linux);
        assert_eq!(
            linux
                .match_path(
                    Path::new("/home/alice/.local/share/pnpm/store"),
                    &linux_env
                )
                .map(|s| s.tool),
            Some(ToolKind::Pnpm)
        );
        // Case-sensitive on Linux.
        assert!(
            linux
                .match_path(
                    Path::new("/home/alice/.local/share/PNPM/store"),
                    &linux_env
                )
                .is_none()
        );

        let win_env = ToolCleanerEnv {
            home: Some(PathBuf::from(r"C:\Users\Alice")),
            local_appdata: Some(PathBuf::from(r"C:\Users\Alice\AppData\Local")),
            ..ToolCleanerEnv::default()
        };
        let win = ToolCleanerFactory::create_for(ToolCleanerOs::Windows);
        assert_eq!(
            win.match_path(
                Path::new(r"\\?\C:/Users/alice/AppData/Local/pnpm/store\"),
                &win_env,
            )
            .map(|s| s.tool),
            Some(ToolKind::Pnpm)
        );
        assert!(
            win.match_path(
                Path::new(r"C:\Users\Alice\AppData\Local\pnpm"),
                &win_env,
            )
            .is_none()
        );
    }

    #[test]
    fn cross_os_lexical_matching_covers_uv_npm_pip_go_bun_and_overrides() {
        let env = ToolCleanerEnv {
            home: Some(PathBuf::from("/Users/dev")),
            uv_cache_dir: Some(PathBuf::from("/Volumes/Fast/uv-cache")),
            gomodcache: Some(PathBuf::from("/Volumes/Fast/gomod")),
            gocache: Some(PathBuf::from("/Volumes/Fast/gocache")),
            bun_install: Some(PathBuf::from("/Volumes/Fast/bun")),
            ..ToolCleanerEnv::default()
        };
        let mac = ToolCleanerFactory::create_for(ToolCleanerOs::MacOs);

        assert_eq!(
            mac.match_path(Path::new("/Volumes/Fast/uv-cache"), &env)
                .map(|s| (s.tool, s.intent)),
            Some((ToolKind::Uv, ToolCleanIntent::Prune))
        );
        assert_eq!(
            mac.match_path(Path::new("/Users/dev/Library/Caches/uv"), &env)
                .map(|s| s.tool),
            Some(ToolKind::Uv)
        );
        let npm_sub = mac
            .match_path(Path::new("/Users/dev/.npm/_cacache"), &env)
            .expect("npm _cacache");
        assert_eq!(npm_sub.tool, ToolKind::Npm);
        assert_eq!(npm_sub.scoped_arg_dir, PathBuf::from("/Users/dev/.npm"));

        assert_eq!(
            mac.match_path(Path::new("/Users/dev/Library/Caches/pip"), &env)
                .map(|s| s.tool),
            Some(ToolKind::Pip)
        );
        assert_eq!(
            mac.match_path(Path::new("/Users/dev/go/pkg/mod"), &env)
                .map(|s| s.tool),
            Some(ToolKind::GoModCache)
        );
        assert_eq!(
            mac.match_path(Path::new("/Volumes/Fast/gomod"), &env)
                .map(|s| s.tool),
            Some(ToolKind::GoModCache)
        );
        assert_eq!(
            mac.match_path(Path::new("/Volumes/Fast/gocache"), &env)
                .map(|s| s.tool),
            Some(ToolKind::GoBuildCache)
        );
        assert_eq!(
            mac.match_path(
                Path::new("/Users/dev/Library/Caches/go-build"),
                &env
            )
            .map(|s| s.tool),
            Some(ToolKind::GoBuildCache)
        );
        assert_eq!(
            mac.match_path(Path::new("/Volumes/Fast/bun/install/cache"), &env)
                .map(|s| s.tool),
            Some(ToolKind::Bun)
        );
        assert_eq!(
            mac.match_path(Path::new("/Users/dev/.bun/install/cache"), &env)
                .map(|s| s.tool),
            Some(ToolKind::Bun)
        );
    }

    #[test]
    fn clean_with_injects_scoped_args_neutral_cwd_and_safety_envs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin");
        let exe_name = if cfg!(windows) { "uv.exe" } else { "uv" };
        let uv_bin = bin_dir.join(exe_name);
        fs::write(&uv_bin, b"stub").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&uv_bin, fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }

        let cache_dir = dir.path().join("Library/Caches/uv");
        let env = ToolCleanerEnv {
            home: Some(dir.path().to_path_buf()),
            path: Some(bin_dir.as_os_str().to_os_string()),
            ..ToolCleanerEnv::default()
        };
        let adapter = ToolCleanerFactory::create();
        let spec = ToolCleanSpec {
            tool: ToolKind::Uv,
            intent: ToolCleanIntent::Prune,
            target_dir: cache_dir.clone(),
            scoped_arg_dir: cache_dir.clone(),
        };
        let runner = MockToolRunner::ok();
        let outcome = adapter.clean_with(&spec, &env, &runner, None);
        assert_eq!(outcome, ToolCleanOutcome::Cleaned);

        let calls = runner.calls.lock().expect("lock");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].program, uv_bin);
        assert_eq!(
            calls[0].args,
            vec![
                "cache",
                "prune",
                "--cache-dir",
                &cache_dir.to_string_lossy(),
                "--no-progress",
                "--color",
                "never",
            ]
        );
        assert_eq!(calls[0].current_dir, std::env::temp_dir());
        assert!(calls[0].envs.iter().any(|(k, v)| k == "CI" && v == "1"));
        assert!(
            calls[0]
                .envs
                .iter()
                .any(|(k, v)| k == "GOTOOLCHAIN" && v == "local")
        );
        drop(calls);
    }

    #[test]
    fn windows_long_extended_path_falls_back_without_invoking_cli() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin");
        fs::write(bin_dir.join("uv.exe"), b"stub").expect("write");

        let long_seg = "a".repeat(270);
        let long_path = PathBuf::from(format!(r"\\?\C:\Users\{long_seg}\uv"));
        let env = ToolCleanerEnv {
            path: Some(bin_dir.as_os_str().to_os_string()),
            ..ToolCleanerEnv::default()
        };
        let adapter = ToolCleanerFactory::create_for(ToolCleanerOs::Windows);
        let spec = ToolCleanSpec {
            tool: ToolKind::Uv,
            intent: ToolCleanIntent::Prune,
            target_dir: long_path.clone(),
            scoped_arg_dir: long_path,
        };
        let runner = MockToolRunner::ok();
        let outcome = adapter.clean_with(&spec, &env, &runner, None);
        assert!(matches!(outcome, ToolCleanOutcome::FallbackNeeded(_)));
        assert!(runner.calls.lock().expect("lock").is_empty());
    }

    #[test]
    fn extract_npm_shim_script_path_unwraps_cmd_shims_safely() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nm = dir.path().join("node_modules/npm/bin");
        fs::create_dir_all(&nm).expect("mkdir");
        let cli_js = nm.join("npm-cli.js");
        fs::write(&cli_js, b"").expect("write");

        let shim =
            "\"%_prog%\"  \"%dp0%\\node_modules\\npm\\bin\\npm-cli.js\" %*\r\n";
        assert_eq!(
            extract_npm_shim_script_path(shim, dir.path()),
            Some(cli_js)
        );

        let traversal = "\"%dp0%\\..\\evil.js\"";
        assert_eq!(extract_npm_shim_script_path(traversal, dir.path()), None);
    }

    #[test]
    fn cancelled_tool_clean_returns_cancelled_and_never_falls_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin");
        let bin = bin_dir.join(if cfg!(windows) { "pnpm.exe" } else { "pnpm" });
        fs::write(&bin, b"stub").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let env = ToolCleanerEnv {
            path: Some(bin_dir.as_os_str().to_os_string()),
            ..ToolCleanerEnv::default()
        };
        let spec = ToolCleanSpec {
            tool: ToolKind::Pnpm,
            intent: ToolCleanIntent::Prune,
            target_dir: dir.path().join("store"),
            scoped_arg_dir: dir.path().join("store"),
        };
        let cancel = AtomicBool::new(true);
        let runner = MockToolRunner::with_responder(|_, _| {
            Ok(ToolCommandOutput {
                status_code: 1,
                stdout: String::new(),
                stderr: "should not run".to_owned(),
            })
        });
        let outcome = ToolCleanerFactory::create().clean_with(
            &spec,
            &env,
            &runner,
            Some(&cancel),
        );
        assert_eq!(outcome, ToolCleanOutcome::Cancelled);
        assert!(runner.calls.lock().expect("lock").is_empty());
    }
}
