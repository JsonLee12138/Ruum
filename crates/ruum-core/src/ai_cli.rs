//! External AI CLI assistant invocation, PATH discovery, and subprocess
//! runners (`Pi`, `Agy`, `Codex`, and `Custom`).
//!
//! Unified backend routing, prompt construction, and proposal validation live
//! in [`crate::ai`].

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::ai::prompt::{
    PromptContext, PromptToolMode, build_cli_analysis_prompt_with_context,
    build_tree_analysis_prompt_parts, collect_candidates_from_tree,
    collect_tree_candidates_for_os,
};
use crate::ai::proposal::{
    parse_and_validate_proposal_with_tree_detailed,
    validate_proposal_against_tree_with_locale_detailed,
};
use crate::ai::{
    AI_CANCELLED_SENTINEL, AiBackendKind, AiExecutionAdapter,
    AiExecutionContext, DiscoveredModel, ModelSpeedResult,
    ai_config_from_legacy, first_line_snippet, is_ai_cancelled_error,
    resolve_local_tree_for_analysis,
};
use crate::docker_adapter::DockerProbeStatus;
use crate::i18n::Locale;
use crate::storage::AiConfig;
use crate::trash_adapter::{TrashAdapterFactory, TrashOs};
use crate::tree::Node;
use crate::watchdog_config::{AiCliProvider, CleanupProposal, WatchdogConfig};

/// Default timeout for full AI analysis CLI runs (seconds).
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 300;
/// Short timeout for quick CLI probes, model listing, and speed checks.
pub const SHORT_COMMAND_TIMEOUT_SECS: u64 = 60;
/// Loose zombie-safety timeout for Direct API & CLI model speed checks (seconds).
pub const BENCHMARK_TIMEOUT_SECS: u64 = DEFAULT_COMMAND_TIMEOUT_SECS;

/// Result of running a subprocess command.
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

/// Abstract runner for external CLI commands.
pub trait CommandRunner: Send + Sync {
    fn run(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> io::Result<CommandOutput>;

    /// Executes a command while watching an optional cooperative cancellation flag.
    fn run_cancellable(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
        cancel: Option<&AtomicBool>,
    ) -> io::Result<CommandOutput> {
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                AI_CANCELLED_SENTINEL,
            ));
        }
        self.run(program, args, envs)
    }
}

fn is_windows_batch_script(program: &Path) -> bool {
    program
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
        })
}

// Leave generous headroom below cmd.exe's 8,191-char command-line cap
// after adding `cmd.exe /d /c`, the script path, flags, and quoting.
const WINDOWS_BATCH_MAX_ARG_CHARS: usize = 5_500;

fn sanitize_windows_batch_arg(arg: &str) -> String {
    arg.replace("\r\n", " ").replace(['\r', '\n'], " ")
}

fn compact_windows_batch_arg(arg: &str, max_chars: usize) -> String {
    const TAIL_MARKER: &str = "OUTPUT LANGUAGE REQUIREMENT:";
    const SEPARATOR: &str =
        " ... (snapshot trimmed for Windows batch limit) ... ";

    let sanitized = sanitize_windows_batch_arg(arg);
    let total_chars = sanitized.chars().count();
    if total_chars <= max_chars {
        return sanitized;
    }

    let sep_chars = SEPARATOR.chars().count();
    let Some(available) = max_chars.checked_sub(sep_chars) else {
        return sanitized.chars().take(max_chars).collect();
    };
    if available < 16 {
        return sanitized.chars().take(max_chars).collect();
    }

    let max_tail = available / 2;
    let tail: String = sanitized
        .rfind(TAIL_MARKER)
        .and_then(|idx| {
            let candidate = &sanitized[idx..];
            (candidate.chars().count() <= max_tail)
                .then(|| candidate.to_owned())
        })
        .unwrap_or_else(|| {
            let fallback_len = (available / 4).min(max_tail);
            let skip = total_chars.saturating_sub(fallback_len);
            sanitized.chars().skip(skip).collect()
        });

    let tail_chars = tail.chars().count();
    let head_budget = available.saturating_sub(tail_chars);
    let head: String = sanitized.chars().take(head_budget).collect();
    format!("{head}{SEPARATOR}{tail}")
}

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

        let quoted =
            match_start > 0 && content.as_bytes()[match_start - 1] == b'"';
        let tail = &content[path_start..];
        let path_len = if quoted {
            let Some(end_quote) = tail.find('"') else {
                continue;
            };
            if tail[..end_quote].contains(['\r', '\n']) {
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

fn unwrap_npm_cmd_shim_with(
    program: &Path,
    is_windows: bool,
    enriched_path: &str,
) -> Option<(PathBuf, PathBuf)> {
    const MAX_SHIM_BYTES: u64 = 32_768;

    if !is_windows || !is_windows_batch_script(program) {
        return None;
    }
    let meta = fs::metadata(program).ok()?;
    if meta.len() > MAX_SHIM_BYTES {
        return None;
    }
    let shim_dir = program.parent()?;
    let content = fs::read_to_string(program).ok()?;
    let js_path = extract_npm_shim_script_path(&content, shim_dir)?;
    let node_exe = resolve_with_windows_exts(Some(shim_dir), "node", true)
        .or_else(|| resolve_cli_executable_with("node", true, enriched_path))?;
    Some((node_exe, js_path))
}

/// Run an external command with piped output, non-interactive defaults, timeout,
/// and optional cooperative cancellation flag.
fn run_command_with_timeout_and_cancel(
    program: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> io::Result<CommandOutput> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            AI_CANCELLED_SENTINEL,
        ));
    }
    let (effective_program, effective_args): (PathBuf, Vec<String>) =
        if cfg!(windows) && is_windows_batch_script(program) {
            let path_env = envs
                .iter()
                .rev()
                .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
                .map_or_else(enriched_path_var, |(_, v)| (*v).to_string());
            if let Some((node_exe, js_script)) =
                unwrap_npm_cmd_shim_with(program, true, &path_env)
            {
                let mut node_args = Vec::with_capacity(args.len() + 1);
                node_args.push(js_script.to_string_lossy().into_owned());
                node_args.extend(args.iter().copied().map(str::to_owned));
                (node_exe, node_args)
            } else {
                (
                    program.to_path_buf(),
                    args.iter()
                        .copied()
                        .map(|arg| {
                            compact_windows_batch_arg(
                                arg,
                                WINDOWS_BATCH_MAX_ARG_CHARS,
                            )
                        })
                        .collect(),
                )
            }
        } else {
            (
                program.to_path_buf(),
                args.iter().copied().map(str::to_owned).collect(),
            )
        };

    let mut cmd = Command::new(&effective_program);
    cmd.args(&effective_args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    // Discourage interactive TUI prompts or ANSI progress spinners.
    cmd.env("TERM", "dumb");
    cmd.env("NO_COLOR", "1");
    for (k, v) in envs {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let start = Instant::now();
    let mut backoff = Duration::from_millis(2);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            let _ = child.kill();
            let _ = child.wait();
            drop((stdout_handle, stderr_handle));
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                AI_CANCELLED_SENTINEL,
            ));
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            // Skip joining reader threads on timeout: grandchildren (e.g.
            // `sleep 3` spawned by `dash` via `sh -c`) can keep the pipe
            // write end open after the direct child is killed, blocking join.
            drop((stdout_handle, stderr_handle));
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "command `{}` timed out after {}s",
                    program.display(),
                    timeout.as_secs()
                ),
            ));
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_millis(25));
    };

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();

    Ok(CommandOutput {
        status_code: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
    })
}

/// Default system command runner using [`std::process::Command`] with timeout.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultCommandRunner;

impl CommandRunner for DefaultCommandRunner {
    fn run(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> io::Result<CommandOutput> {
        run_command_with_timeout_and_cancel(
            program,
            args,
            envs,
            Duration::from_secs(DEFAULT_COMMAND_TIMEOUT_SECS),
            None,
        )
    }

    fn run_cancellable(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
        cancel: Option<&AtomicBool>,
    ) -> io::Result<CommandOutput> {
        run_command_with_timeout_and_cancel(
            program,
            args,
            envs,
            Duration::from_secs(DEFAULT_COMMAND_TIMEOUT_SECS),
            cancel,
        )
    }
}

/// System command runner with a configurable execution timeout.
#[derive(Clone, Copy, Debug)]
pub struct TimedCommandRunner {
    pub timeout: Duration,
}

impl TimedCommandRunner {
    #[must_use]
    pub const fn new(timeout: Duration) -> Self {
        Self { timeout }
    }
}

impl CommandRunner for TimedCommandRunner {
    fn run(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> io::Result<CommandOutput> {
        run_command_with_timeout_and_cancel(
            program,
            args,
            envs,
            self.timeout,
            None,
        )
    }

    fn run_cancellable(
        &self,
        program: &Path,
        args: &[&str],
        envs: &[(&str, &str)],
        cancel: Option<&AtomicBool>,
    ) -> io::Result<CommandOutput> {
        run_command_with_timeout_and_cancel(
            program,
            args,
            envs,
            self.timeout,
            cancel,
        )
    }
}

fn candidate_bin_dirs_for(
    is_macos: bool,
    is_linux: bool,
    is_windows: bool,
    home: Option<PathBuf>,
    local_app: Option<PathBuf>,
    app_data: Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = home {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".cargo/bin"));
    }
    if is_macos {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
    } else if is_linux {
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs.push(PathBuf::from("/usr/bin"));
        dirs.push(PathBuf::from("/home/linuxbrew/.linuxbrew/bin"));
    } else if is_windows {
        if let Some(local) = local_app.filter(|p| !p.as_os_str().is_empty()) {
            dirs.push(local.join("Programs"));
        }
        if let Some(roaming) = app_data.filter(|p| !p.as_os_str().is_empty()) {
            dirs.push(roaming.join("npm"));
        }
    }
    dirs
}

/// Candidate directories checked when probing CLI assistants.
#[must_use]
pub fn candidate_bin_dirs() -> Vec<PathBuf> {
    candidate_bin_dirs_for(
        cfg!(target_os = "macos"),
        cfg!(target_os = "linux"),
        cfg!(windows),
        std::env::home_dir(),
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
        std::env::var_os("APPDATA").map(PathBuf::from),
    )
}

/// Build an enriched `PATH` environment variable string.
#[must_use]
pub fn enriched_path_var() -> String {
    let mut entries = Vec::new();
    let current_path = std::env::var("PATH").unwrap_or_default();
    let sep = if cfg!(windows) { ';' } else { ':' };

    for candidate in candidate_bin_dirs() {
        let cand_str = candidate.display().to_string();
        if candidate.is_dir() && !entries.contains(&cand_str) {
            entries.push(cand_str);
        }
    }
    for item in current_path.split(sep) {
        let s = item.trim();
        if !s.is_empty() && !entries.iter().any(|e| e == s) {
            entries.push(s.to_string());
        }
    }
    entries.join(&sep.to_string())
}

fn resolve_with_windows_exts(
    base_dir: Option<&Path>,
    name: &str,
    check_win_exts: bool,
) -> Option<PathBuf> {
    let exact = match base_dir {
        Some(dir) => dir.join(name),
        None => PathBuf::from(name),
    };
    if exact.is_file() {
        return Some(exact);
    }
    if check_win_exts {
        for ext in ["exe", "cmd", "bat"] {
            let suffixed = format!("{name}.{ext}");
            let cand = match base_dir {
                Some(dir) => dir.join(&suffixed),
                None => PathBuf::from(&suffixed),
            };
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn resolve_cli_executable_with(
    command_or_name: &str,
    is_windows: bool,
    enriched_path: &str,
) -> Option<PathBuf> {
    let trimmed = command_or_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    if path.is_absolute() || path.components().count() > 1 {
        return resolve_with_windows_exts(None, trimmed, is_windows);
    }

    let sep = if is_windows { ';' } else { ':' };
    for dir_str in enriched_path.split(sep) {
        if dir_str.trim().is_empty() {
            continue;
        }
        let dir = Path::new(dir_str);
        if let Some(found) =
            resolve_with_windows_exts(Some(dir), trimmed, is_windows)
        {
            return Some(found);
        }
    }
    None
}

/// Locate a command binary in the enriched `PATH` or as a direct path.
#[must_use]
pub fn resolve_cli_executable(command_or_name: &str) -> Option<PathBuf> {
    resolve_cli_executable_with(
        command_or_name,
        cfg!(windows),
        &enriched_path_var(),
    )
}

/// Concrete invocation arguments for an AI CLI assistant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliInvocation {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl CliInvocation {
    #[must_use]
    pub const fn new(program: PathBuf, args: Vec<String>) -> Self {
        Self { program, args }
    }
}

/// Build the concrete invocation for an [`AiConfig`].
pub fn build_invocation_for_config(
    config: &AiConfig,
    prompt: &str,
) -> Result<CliInvocation, String> {
    let has_custom = !config.custom_command.trim().is_empty();
    let (base_cmd, provider) = if has_custom {
        (config.custom_command.trim(), config.provider)
    } else {
        match config.provider {
            AiCliProvider::Pi => ("pi", AiCliProvider::Pi),
            AiCliProvider::Agy => ("agy", AiCliProvider::Agy),
            AiCliProvider::Codex => ("codex", AiCliProvider::Codex),
            AiCliProvider::Custom => {
                return Err(
                    "custom AI provider selected but no command specified"
                        .to_string(),
                );
            }
            AiCliProvider::Api => {
                return Err(
                    "direct API provider does not use an external CLI \
                     executable"
                        .to_string(),
                );
            }
            AiCliProvider::RuumCloud => {
                return Err(
                    "Ruum Cloud provider does not use an external CLI \
                     executable"
                        .to_string(),
                );
            }
        }
    };

    let program = resolve_cli_executable(base_cmd).ok_or_else(|| {
        format!(
            "executable `{base_cmd}` not found in PATH or standard bin \
             directories"
        )
    })?;

    let mut args = Vec::new();
    match provider {
        AiCliProvider::Agy => {
            args.push("-p".to_string());
            args.push(prompt.to_string());
            args.push("--disable-slash-commands".to_string());
            args.push("--settings".to_string());
            args.push(r#"{"permissions":{"allow":["mcp(*)"]}}"#.to_string());
            if let Some(ref m) = config.model {
                args.push("--model".to_string());
                args.push(m.clone());
            }
        }
        AiCliProvider::Pi => {
            args.push("-p".to_string());
            args.push(prompt.to_string());
            args.push("--no-session".to_string());
            if let Some(ref m) = config.model {
                args.push("--model".to_string());
                args.push(m.clone());
            }
        }
        AiCliProvider::Codex => {
            args.push("exec".to_string());
            args.push(prompt.to_string());
            args.push("--skip-git-repo-check".to_string());
            args.push("--ephemeral".to_string());
            if let Some(ref m) = config.model {
                args.push("--model".to_string());
                args.push(m.clone());
            }
        }
        AiCliProvider::Custom => {
            args.push(prompt.to_string());
            if let Some(ref m) = config.model {
                args.push("--model".to_string());
                args.push(m.clone());
            }
        }
        AiCliProvider::Api => {
            return Err("direct API provider does not build CLI invocations"
                .to_string());
        }
        AiCliProvider::RuumCloud => {
            return Err("Ruum Cloud provider does not build CLI invocations"
                .to_string());
        }
    }

    if !config.extra_args.trim().is_empty() {
        for token in config.extra_args.split_whitespace() {
            args.push(token.to_string());
        }
    }

    Ok(CliInvocation::new(program, args))
}

/// Build the concrete invocation for the configured AI provider.
pub fn build_invocation(
    config: &WatchdogConfig,
    prompt: &str,
) -> Result<CliInvocation, String> {
    build_invocation_for_config(&ai_config_from_legacy(config), prompt)
}

/// Probe whether an AI CLI executable can be located.
pub fn probe_cli(
    provider: AiCliProvider,
    custom_command: &str,
) -> Result<PathBuf, String> {
    let custom = custom_command.trim();
    if !custom.is_empty() {
        return resolve_cli_executable(custom).ok_or_else(|| {
            format!("executable `{custom}` could not be found")
        });
    }
    let name = match provider {
        AiCliProvider::Pi => "pi",
        AiCliProvider::Agy => "agy",
        AiCliProvider::Codex => "codex",
        AiCliProvider::Custom => {
            return Err("custom command is empty".to_string());
        }
        AiCliProvider::Api => {
            return Err(
                "direct API provider does not use an external CLI executable"
                    .to_string(),
            );
        }
        AiCliProvider::RuumCloud => {
            return Err(
                "Ruum Cloud provider does not use an external CLI executable"
                    .to_string(),
            );
        }
    };
    resolve_cli_executable(name)
        .ok_or_else(|| format!("executable `{name}` could not be found"))
}

/// Strip `\r` progress-rewrite prefixes and ANSI escape sequences from a line.
#[must_use]
pub(crate) fn clean_terminal_line(line: &str) -> String {
    let latest = line.rsplit('\r').next().unwrap_or("");
    let mut out = String::with_capacity(latest.len());
    let mut chars = latest.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for seq_ch in chars.by_ref() {
                        if ('@'..='~').contains(&seq_ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    for seq_ch in chars.by_ref() {
                        if seq_ch == '\x07' {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if !ch.is_control() || ch == '\t' {
            out.push(ch);
        }
    }
    out
}

fn is_plausible_model_id(token: &str) -> bool {
    !token.is_empty()
        && !token.ends_with(':')
        && !token.ends_with("...")
        && token.bytes().any(|b| b.is_ascii_alphanumeric())
        && token.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'-' | b'_' | b'.' | b'/' | b':')
        })
}

fn push_unique_model(
    out: &mut Vec<DiscoveredModel>,
    seen: &mut HashSet<String>,
    model: DiscoveredModel,
) {
    if seen.insert(model.id.clone()) {
        out.push(model);
    }
}

/// Parse `agy models` stdout into structured model choices.
#[must_use]
pub fn parse_agy_models(raw: &str) -> Vec<DiscoveredModel> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();

    for line in raw.lines() {
        let cleaned = clean_terminal_line(line);
        let trimmed = cleaned.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || trimmed.starts_with('=')
            || trimmed.starts_with('─')
            || trimmed.contains("Fetching")
            || trimmed.contains("Loading")
            || trimmed.ends_with("...")
        {
            continue;
        }

        let Some((id, rest)) = trimmed.split_once(char::is_whitespace) else {
            if is_plausible_model_id(trimmed)
                && !trimmed.eq_ignore_ascii_case("model")
            {
                push_unique_model(
                    &mut models,
                    &mut seen,
                    DiscoveredModel {
                        id: trimmed.to_string(),
                        label: trimmed.to_string(),
                        provider: None,
                    },
                );
            }
            continue;
        };

        let label = rest.trim();
        if id.eq_ignore_ascii_case("model") || id.eq_ignore_ascii_case("id") {
            continue;
        }
        if !is_plausible_model_id(id) {
            continue;
        }
        push_unique_model(
            &mut models,
            &mut seen,
            DiscoveredModel {
                id: id.to_string(),
                label: if label.is_empty() {
                    id.to_string()
                } else {
                    label.to_string()
                },
                provider: None,
            },
        );
    }

    models
}

/// Parse `pi --list-models` tabular stdout into `provider/model` entries.
#[must_use]
pub fn parse_pi_models(raw: &str) -> Vec<DiscoveredModel> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();

    for line in raw.lines() {
        let cleaned = clean_terminal_line(line);
        let trimmed = cleaned.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || trimmed.starts_with('=')
        {
            continue;
        }

        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        if cols.len() < 2 {
            continue;
        }
        let provider = cols[0];
        let model_name = cols[1];
        if provider.eq_ignore_ascii_case("provider")
            && model_name.eq_ignore_ascii_case("model")
        {
            continue;
        }
        if !is_plausible_model_id(provider)
            || !is_plausible_model_id(model_name)
        {
            continue;
        }

        let prefix = format!("{provider}/");
        let full_id = if model_name.starts_with(&prefix) {
            model_name.to_string()
        } else {
            format!("{provider}/{model_name}")
        };

        push_unique_model(
            &mut models,
            &mut seen,
            DiscoveredModel {
                id: full_id,
                label: format!("{model_name} ({provider})"),
                provider: Some(provider.to_string()),
            },
        );
    }

    models
}

/// Extract top-level `key = "value"` string fields from Codex `config.toml`.
fn parse_codex_config_toml(raw: &str) -> (Option<String>, Option<String>) {
    let mut in_root = true;
    let mut default_model = None;
    let mut catalog_path = None;

    for raw_line in raw.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_root = false;
            continue;
        }
        if !in_root {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"').trim_matches('\'').trim();
        if val.is_empty() {
            continue;
        }
        if key == "model" {
            default_model = Some(val.to_string());
        } else if key == "model_catalog_json" {
            catalog_path = Some(val.to_string());
        }
    }

    (default_model, catalog_path)
}

/// Parse Codex `models_cache.json` or custom `model_catalog_json` payload.
#[must_use]
pub fn parse_codex_models_json(raw: &str) -> Vec<DiscoveredModel> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(entries) = val
        .get("models")
        .and_then(serde_json::Value::as_array)
        .or_else(|| val.as_array())
    else {
        return Vec::new();
    };

    let mut visible = Vec::new();
    let mut hidden = Vec::new();
    let mut seen_visible = HashSet::new();
    let mut seen_hidden = HashSet::new();

    for entry in entries {
        let Some(id) = entry
            .get("slug")
            .or_else(|| entry.get("id"))
            .or_else(|| entry.get("model"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let display_name = entry
            .get("display_name")
            .or_else(|| entry.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);

        let is_hidden = entry
            .get("visibility")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|v| v.eq_ignore_ascii_case("hide"));

        let item = DiscoveredModel {
            id: id.to_string(),
            label: display_name.to_string(),
            provider: Some("codex".to_string()),
        };

        if is_hidden {
            push_unique_model(&mut hidden, &mut seen_hidden, item);
        } else {
            push_unique_model(&mut visible, &mut seen_visible, item);
        }
    }

    if visible.is_empty() { hidden } else { visible }
}

/// Read Codex models safely from `~/.codex` without launching the interactive TUI.
#[must_use]
pub fn discover_codex_models_in_dir(codex_dir: &Path) -> Vec<DiscoveredModel> {
    let config_raw =
        fs::read_to_string(codex_dir.join("config.toml")).unwrap_or_default();
    let (default_model, catalog_opt) = parse_codex_config_toml(&config_raw);

    let mut json_models = Vec::new();
    if let Some(catalog) = catalog_opt {
        let p = Path::new(&catalog);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else {
            codex_dir.join(p)
        };
        if let Ok(raw) = fs::read_to_string(resolved) {
            json_models.extend(parse_codex_models_json(&raw));
        }
    }
    if let Ok(raw) = fs::read_to_string(codex_dir.join("models_cache.json")) {
        json_models.extend(parse_codex_models_json(&raw));
    }

    let mut result = Vec::new();
    let mut seen = HashSet::new();

    if let Some(ref def_id) = default_model {
        let def_label =
            json_models.iter().find(|m| &m.id == def_id).map_or_else(
                || format!("{def_id} (configured)"),
                |m| m.label.clone(),
            );
        push_unique_model(
            &mut result,
            &mut seen,
            DiscoveredModel {
                id: def_id.clone(),
                label: def_label,
                provider: Some("codex".to_string()),
            },
        );
    }

    for model in json_models {
        push_unique_model(&mut result, &mut seen, model);
    }

    result
}

fn cli_test_connection(
    config: &AiConfig,
    runner: &dyn CommandRunner,
) -> Result<String, String> {
    let probe_path = probe_cli(config.provider, &config.custom_command)?;
    let path_env = enriched_path_var();
    let envs = [("PATH", path_env.as_str())];

    let test_args = ["--version"];
    let output = runner.run(&probe_path, &test_args, &envs).map_err(|e| {
        format!("failed to execute `{}`: {e}", probe_path.display())
    })?;

    if output.success() {
        let text = output.stdout.trim();
        let display = if text.is_empty() {
            output.stderr.trim()
        } else {
            text
        };
        Ok(format!(
            "CLI ready at {}: {}",
            probe_path.display(),
            display.lines().next().unwrap_or("ok")
        ))
    } else {
        Err(format!(
            "CLI at {} exited with code {}: {}",
            probe_path.display(),
            output.status_code,
            output.stderr.trim()
        ))
    }
}

fn cli_discover_models(
    config: &AiConfig,
    runner: &dyn CommandRunner,
) -> Result<(Vec<DiscoveredModel>, Option<String>), String> {
    let custom = config.custom_command.trim();
    match config.provider {
        AiCliProvider::Agy => {
            let program = if custom.is_empty() {
                probe_cli(AiCliProvider::Agy, "")?
            } else {
                resolve_cli_executable(custom).ok_or_else(|| {
                    format!("executable `{custom}` could not be found")
                })?
            };
            let path_env = enriched_path_var();
            let envs = [("PATH", path_env.as_str())];
            let out = runner
                .run(&program, &["models"], &envs)
                .map_err(|e| format!("failed to list agy models: {e}"))?;
            if !out.success() {
                return Err(format!(
                    "`agy models` exited with code {}: {}",
                    out.status_code,
                    out.stderr.trim()
                ));
            }
            let models = parse_agy_models(&out.stdout);
            let note = models
                .is_empty()
                .then(|| "No models parsed from `agy models`.".to_string());
            Ok((models, note))
        }
        AiCliProvider::Pi => {
            let program = if custom.is_empty() {
                probe_cli(AiCliProvider::Pi, "")?
            } else {
                resolve_cli_executable(custom).ok_or_else(|| {
                    format!("executable `{custom}` could not be found")
                })?
            };
            let path_env = enriched_path_var();
            let envs = [("PATH", path_env.as_str())];
            let out = runner
                .run(&program, &["--list-models", "--offline"], &envs)
                .or_else(|_| runner.run(&program, &["--list-models"], &envs))
                .map_err(|e| format!("failed to list pi models: {e}"))?;
            let out = if out.success() {
                out
            } else {
                runner
                    .run(&program, &["--list-models"], &envs)
                    .map_err(|e| format!("failed to list pi models: {e}"))?
            };
            if !out.success() {
                return Err(format!(
                    "`pi --list-models` exited with code {}: {}",
                    out.status_code,
                    out.stderr.trim()
                ));
            }
            let models = parse_pi_models(&out.stdout);
            let note = models.is_empty().then(|| {
                "No models parsed from `pi --list-models`.".to_string()
            });
            Ok((models, note))
        }
        AiCliProvider::Codex => {
            // Codex CLI has no non-interactive `models` subcommand (`codex
            // models` launches the TUI), so read local `~/.codex` config/cache.
            let models = std::env::home_dir()
                .map(|h| discover_codex_models_in_dir(&h.join(".codex")))
                .unwrap_or_default();
            let note = if models.is_empty() {
                Some(
                    "No models found in ~/.codex/config.toml or \
                     models_cache.json; enter a model ID manually if needed."
                        .to_string(),
                )
            } else {
                Some("Loaded from ~/.codex config & cache.".to_string())
            };
            Ok((models, note))
        }
        AiCliProvider::Custom => Ok((
            Vec::new(),
            Some(
                "Model discovery is unavailable for custom commands; enter a \
                 model override manually if needed."
                    .to_string(),
            ),
        )),
        AiCliProvider::Api => {
            Err("direct API provider must use DirectApiAiAdapter".to_string())
        }
        AiCliProvider::RuumCloud => {
            Err("Ruum Cloud provider must use RuumCloudAiAdapter".to_string())
        }
    }
}

fn cli_benchmark_model(
    config: &AiConfig,
    model_override: Option<&str>,
    runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> ModelSpeedResult {
    let mut cfg = config.clone();
    if let Some(override_id) = model_override {
        let trimmed = override_id.trim();
        cfg.model = (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    let model_name = cfg
        .model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| "(default)".to_string());

    let cancel_flag = ctx.cancel.as_ref().map(ruum_adk::CancelToken::flag);
    if cancel_flag
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Acquire))
    {
        return ModelSpeedResult {
            model: model_name,
            elapsed_ms: 0,
            ok: false,
            detail: AI_CANCELLED_SENTINEL.to_owned(),
        };
    }

    let invocation =
        match build_invocation_for_config(&cfg, "Reply with only OK.") {
            Ok(inv) => inv,
            Err(err) => {
                return ModelSpeedResult {
                    model: model_name,
                    elapsed_ms: 0,
                    ok: false,
                    detail: err,
                };
            }
        };

    let path_env = enriched_path_var();
    let envs = [("PATH", path_env.as_str())];
    let arg_refs: Vec<&str> =
        invocation.args.iter().map(String::as_str).collect();

    let start = Instant::now();
    let run_res = runner.run_cancellable(
        &invocation.program,
        &arg_refs,
        &envs,
        cancel_flag.as_deref(),
    );
    let elapsed_ms =
        u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);

    match run_res {
        Ok(out) if out.success() => {
            let reply = first_line_snippet(&out.stdout, 60);
            ModelSpeedResult {
                model: model_name,
                elapsed_ms,
                ok: true,
                detail: if reply.is_empty() {
                    "OK".to_string()
                } else {
                    reply
                },
            }
        }
        Ok(out) => {
            let err_snippet = first_line_snippet(&out.stderr, 80);
            let detail = if err_snippet.is_empty() {
                format!("exited with code {}", out.status_code)
            } else {
                format!("exit {}: {err_snippet}", out.status_code)
            };
            ModelSpeedResult {
                model: model_name,
                elapsed_ms,
                ok: false,
                detail,
            }
        }
        Err(err) => {
            let cancelled = cancel_flag
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
                || (err.kind() == io::ErrorKind::Interrupted
                    && is_ai_cancelled_error(&err.to_string()));
            ModelSpeedResult {
                model: model_name,
                elapsed_ms,
                ok: false,
                detail: if cancelled {
                    AI_CANCELLED_SENTINEL.to_owned()
                } else {
                    err.to_string()
                },
            }
        }
    }
}

fn cli_run_analysis_with_tree(
    config: &AiConfig,
    home_dir: &Path,
    current_exe: &Path,
    now_secs: u64,
    existing_tree: Option<&Node>,
    runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> Result<CleanupProposal, String> {
    let cancel_flag = ctx.cancel.as_ref().map(ruum_adk::CancelToken::flag);
    if cancel_flag
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Acquire))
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
    let resolved_tree =
        resolve_local_tree_for_analysis(home_dir, existing_tree, ctx)?;
    let effective_tree = existing_tree.or(resolved_tree.as_deref());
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
    let prompt = build_cli_analysis_prompt_with_context(
        &prompt_ctx,
        current_exe,
        &candidates,
        docker_summary,
        effective_tree,
    );
    let invocation = build_invocation_for_config(config, &prompt)?;
    let path_env = enriched_path_var();
    let envs = [("PATH", path_env.as_str())];

    let arg_refs: Vec<&str> =
        invocation.args.iter().map(String::as_str).collect();
    let output = runner
        .run_cancellable(
            &invocation.program,
            &arg_refs,
            &envs,
            cancel_flag.as_deref(),
        )
        .map_err(|e| {
            if cancel_flag
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
                || (e.kind() == io::ErrorKind::Interrupted
                    && is_ai_cancelled_error(&e.to_string()))
            {
                AI_CANCELLED_SENTINEL.to_owned()
            } else {
                format!(
                    "failed to execute `{}`: {e}",
                    invocation.program.display()
                )
            }
        })?;

    if !output.success() {
        let stderr = output.stderr.trim();
        let detail = if stderr.is_empty() {
            first_line_snippet(&output.stdout, 140)
        } else {
            stderr.to_string()
        };
        return Err(format!(
            "AI CLI exited with code {}: {detail}",
            output.status_code,
        ));
    }

    let raw = if output.stdout.trim().is_empty() {
        &output.stderr
    } else {
        &output.stdout
    };
    parse_and_validate_proposal_with_tree_detailed(
        raw,
        home_dir,
        user_home,
        effective_tree,
        docker,
        locale,
        now_secs,
        crate::removal::is_trash_target,
    )
    .map_err(|err| {
        err.report_and_into_message(
            config.provider.id(),
            None,
            config.model.as_deref().unwrap_or("(default)"),
            None,
            0,
        )
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "in-memory CLI tree analysis needs explicit root, home, tree, docker, target OS, and execution context"
)]
fn cli_run_tree_analysis(
    config: &AiConfig,
    root_path: &Path,
    home_path: Option<&Path>,
    tree: &Node,
    docker: &DockerProbeStatus,
    target_os: TrashOs,
    now_secs: u64,
    runner: &dyn CommandRunner,
    ctx: &AiExecutionContext,
) -> Result<CleanupProposal, String> {
    let cancel_flag = ctx.cancel.as_ref().map(ruum_adk::CancelToken::flag);
    if cancel_flag
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Acquire))
    {
        return Err(AI_CANCELLED_SENTINEL.to_owned());
    }
    let locale = ctx.locale.unwrap_or_else(Locale::current);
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
    let (instruction, user_prompt) = build_tree_analysis_prompt_parts(
        &prompt_ctx,
        PromptToolMode::SnapshotOnly,
        &candidates,
        Some(tree),
    );
    let prompt = format!("{instruction}\n\n{user_prompt}");
    let invocation = build_invocation_for_config(config, &prompt)?;
    let path_env = enriched_path_var();
    let envs = [("PATH", path_env.as_str())];

    let arg_refs: Vec<&str> =
        invocation.args.iter().map(String::as_str).collect();
    let output = runner
        .run_cancellable(
            &invocation.program,
            &arg_refs,
            &envs,
            cancel_flag.as_deref(),
        )
        .map_err(|e| {
            if cancel_flag
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
                || (e.kind() == io::ErrorKind::Interrupted
                    && is_ai_cancelled_error(&e.to_string()))
            {
                AI_CANCELLED_SENTINEL.to_owned()
            } else {
                format!(
                    "failed to execute `{}`: {e}",
                    invocation.program.display()
                )
            }
        })?;

    if !output.success() {
        let stderr = output.stderr.trim();
        let detail = if stderr.is_empty() {
            first_line_snippet(&output.stdout, 140)
        } else {
            stderr.to_string()
        };
        return Err(format!(
            "AI CLI exited with code {}: {detail}",
            output.status_code,
        ));
    }

    let raw = if output.stdout.trim().is_empty() {
        &output.stderr
    } else {
        &output.stdout
    };
    validate_proposal_against_tree_with_locale_detailed(
        raw, root_path, home_path, tree, docker, target_os, locale, now_secs,
    )
    .map_err(|err| {
        err.report_and_into_message(
            config.provider.id(),
            None,
            config.model.as_deref().unwrap_or("(default)"),
            None,
            0,
        )
    })
}

/// Adapter routing `agy`, `pi`, `codex`, and `custom` through external CLIs.
#[derive(Clone, Copy, Debug, Default)]
pub struct CliAiAdapter;

impl AiExecutionAdapter for CliAiAdapter {
    fn kind(&self) -> AiBackendKind {
        AiBackendKind::Cli
    }

    fn test_connection(
        &self,
        config: &AiConfig,
        runner: &dyn CommandRunner,
        _ctx: &AiExecutionContext,
    ) -> Result<String, String> {
        cli_test_connection(config, runner)
    }

    fn discover_models(
        &self,
        config: &AiConfig,
        runner: &dyn CommandRunner,
        _ctx: &AiExecutionContext,
    ) -> Result<(Vec<DiscoveredModel>, Option<String>), String> {
        cli_discover_models(config, runner)
    }

    fn benchmark_model(
        &self,
        config: &AiConfig,
        model_override: Option<&str>,
        runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> ModelSpeedResult {
        cli_benchmark_model(config, model_override, runner, ctx)
    }

    fn run_analysis_with_tree(
        &self,
        config: &AiConfig,
        home_dir: &Path,
        current_exe: &Path,
        now_secs: u64,
        existing_tree: Option<&Node>,
        runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<CleanupProposal, String> {
        cli_run_analysis_with_tree(
            config,
            home_dir,
            current_exe,
            now_secs,
            existing_tree,
            runner,
            ctx,
        )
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
        runner: &dyn CommandRunner,
        ctx: &AiExecutionContext,
    ) -> Result<CleanupProposal, String> {
        cli_run_tree_analysis(
            config, root_path, home_path, tree, docker, target_os, now_secs,
            runner, ctx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockCommandRunner {
        calls: Mutex<Vec<(PathBuf, Vec<String>)>>,
        next_output: Mutex<Option<CommandOutput>>,
    }

    impl MockCommandRunner {
        fn with_output(output: CommandOutput) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                next_output: Mutex::new(Some(output)),
            }
        }
    }

    impl CommandRunner for MockCommandRunner {
        fn run(
            &self,
            program: &Path,
            args: &[&str],
            _envs: &[(&str, &str)],
        ) -> io::Result<CommandOutput> {
            self.calls.lock().unwrap().push((
                program.to_path_buf(),
                args.iter().map(|s| (*s).to_string()).collect(),
            ));
            let value = self.next_output.lock().unwrap().take();
            if let Some(out) = value {
                Ok(out)
            } else {
                Ok(CommandOutput {
                    status_code: 0,
                    stdout: "mock stdout".to_string(),
                    stderr: String::new(),
                })
            }
        }
    }

    #[test]
    fn enriched_path_lookup_and_executable_resolution() {
        let path = enriched_path_var();
        assert!(!path.is_empty());

        // Standard commands like 'sh' or 'cargo' should resolve if present
        let resolved = resolve_cli_executable("sh");
        if cfg!(unix) {
            assert!(resolved.is_some());
        }
    }

    #[test]
    fn windows_candidate_bin_dirs_and_extension_resolution() {
        let dirs = candidate_bin_dirs_for(
            false,
            false,
            true,
            Some(PathBuf::from(r"C:\Users\tester")),
            Some(PathBuf::from(r"C:\Users\tester\AppData\Local")),
            Some(PathBuf::from(r"C:\Users\tester\AppData\Roaming")),
        );
        assert!(dirs.contains(
            &PathBuf::from(r"C:\Users\tester\AppData\Local").join("Programs")
        ));
        assert!(dirs.contains(
            &PathBuf::from(r"C:\Users\tester\AppData\Roaming").join("npm")
        ));

        let temp = tempfile::tempdir().unwrap();
        let npm_dir = temp.path().join("npm");
        fs::create_dir_all(&npm_dir).unwrap();
        let cmd_path = npm_dir.join("codex.cmd");
        let bat_path = npm_dir.join("pi.bat");
        let exe_path = npm_dir.join("agy.exe");
        fs::write(&cmd_path, b"@echo off\n").unwrap();
        fs::write(&bat_path, b"@echo off\n").unwrap();
        fs::write(&exe_path, b"").unwrap();

        let path_str = npm_dir.to_string_lossy().to_string();
        assert_eq!(
            resolve_cli_executable_with("agy", true, &path_str),
            Some(exe_path)
        );
        assert_eq!(
            resolve_cli_executable_with("codex", true, &path_str),
            Some(cmd_path.clone())
        );
        assert_eq!(
            resolve_cli_executable_with("pi", true, &path_str),
            Some(bat_path)
        );
        // Non-Windows ignores .cmd/.bat/.exe fallback
        assert_eq!(
            resolve_cli_executable_with("codex", false, &path_str),
            None
        );
        // Direct path with extension fallback
        let direct_codex = npm_dir.join("codex");
        assert_eq!(
            resolve_cli_executable_with(
                &direct_codex.to_string_lossy(),
                true,
                ""
            ),
            Some(cmd_path)
        );
    }

    #[test]
    fn build_invocation_all_providers() {
        let temp = tempfile::tempdir().unwrap();
        let fake_bin = temp.path().join("my-cli");
        fs::write(&fake_bin, b"#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755))
                .unwrap();
        }

        let custom_str = fake_bin.to_string_lossy().to_string();

        // 1. Agy
        let cfg_agy = WatchdogConfig {
            ai_provider: AiCliProvider::Agy,
            custom_command: custom_str.clone(),
            model: Some("claude-3-5".to_string()),
            extra_args: "--verbose".to_string(),
            ..WatchdogConfig::default()
        };
        let inv_agy = build_invocation(&cfg_agy, "analyze this").unwrap();
        assert_eq!(inv_agy.program, fake_bin);
        assert_eq!(
            inv_agy.args,
            vec![
                "-p",
                "analyze this",
                "--disable-slash-commands",
                "--settings",
                r#"{"permissions":{"allow":["mcp(*)"]}}"#,
                "--model",
                "claude-3-5",
                "--verbose"
            ]
        );

        // 2. Pi
        let cfg_pi = WatchdogConfig {
            ai_provider: AiCliProvider::Pi,
            custom_command: custom_str.clone(),
            model: None,
            extra_args: String::new(),
            ..WatchdogConfig::default()
        };
        let inv_pi = build_invocation(&cfg_pi, "clean it").unwrap();
        assert_eq!(inv_pi.program, fake_bin);
        assert_eq!(inv_pi.args, vec!["-p", "clean it", "--no-session"]);

        // 3. Codex
        let cfg_codex = WatchdogConfig {
            ai_provider: AiCliProvider::Codex,
            custom_command: custom_str.clone(),
            model: Some("o3-mini".to_string()),
            extra_args: String::new(),
            ..WatchdogConfig::default()
        };
        let inv_codex = build_invocation(&cfg_codex, "inspect").unwrap();
        assert_eq!(inv_codex.program, fake_bin);
        assert_eq!(
            inv_codex.args,
            vec![
                "exec",
                "inspect",
                "--skip-git-repo-check",
                "--ephemeral",
                "--model",
                "o3-mini"
            ]
        );

        // 4. Custom
        let cfg_custom = WatchdogConfig {
            ai_provider: AiCliProvider::Custom,
            custom_command: custom_str,
            model: None,
            extra_args: "--dry-run".to_string(),
            ..WatchdogConfig::default()
        };
        let inv_custom = build_invocation(&cfg_custom, "prompt").unwrap();
        assert_eq!(inv_custom.program, fake_bin);
        assert_eq!(inv_custom.args, vec!["prompt", "--dry-run"]);
    }

    #[test]
    fn test_connection_success_and_error() {
        let temp = tempfile::tempdir().unwrap();
        let fake_bin = temp.path().join("fake-ai");
        fs::write(&fake_bin, b"#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755))
                .unwrap();
        }

        let cfg = WatchdogConfig {
            ai_provider: AiCliProvider::Custom,
            custom_command: fake_bin.to_string_lossy().to_string(),
            ..WatchdogConfig::default()
        };

        // 1. Success
        let runner_ok = MockCommandRunner::with_output(CommandOutput {
            status_code: 0,
            stdout: "fake-ai v1.2.3".to_string(),
            stderr: String::new(),
        });
        let res = crate::ai::test_connection(&cfg, &runner_ok).unwrap();
        assert!(res.contains("fake-ai v1.2.3"));

        // 2. Failure exit code
        let runner_err = MockCommandRunner::with_output(CommandOutput {
            status_code: 1,
            stdout: String::new(),
            stderr: "permission denied".to_string(),
        });
        let err = crate::ai::test_connection(&cfg, &runner_err).unwrap_err();
        assert!(err.contains("permission denied"));
    }

    #[test]
    fn parse_agy_models_strips_spinners_and_ansi() {
        let raw = "\x1b[36m⠋ Fetching available models...\x1b[0m\r\
                   \x1b[2Kgemini-4-hydrogen-high  Gemini 4 Hydrogen (High)\n\
                   claude-sonnet-4-6  Claude Sonnet 4.6\n\
                   gemini-4-hydrogen-high  Gemini 4 Hydrogen (High)\n\
                   Loading...\n";
        let models = parse_agy_models(raw);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gemini-4-hydrogen-high");
        assert_eq!(models[0].label, "Gemini 4 Hydrogen (High)");
        assert_eq!(models[1].id, "claude-sonnet-4-6");
        assert_eq!(models[1].label, "Claude Sonnet 4.6");
    }

    #[test]
    fn parse_pi_models_table() {
        let raw = "provider      model             context  max-out  thinking  images\n\
                   openai-codex  gpt-6-sol         272K     128K     yes       yes\n\
                   anthropic     claude-opus-4-6   200K     64K      yes       yes\n";
        let models = parse_pi_models(raw);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "openai-codex/gpt-6-sol");
        assert_eq!(models[0].provider.as_deref(), Some("openai-codex"));
        assert_eq!(models[1].id, "anthropic/claude-opus-4-6");
    }

    #[test]
    fn discover_codex_models_reads_config_and_cache() {
        let temp = tempfile::tempdir().unwrap();
        let codex_dir = temp.path();
        fs::write(
            codex_dir.join("config.toml"),
            "model = \"gpt-6-sol\"\n[features]\nfoo = true\n",
        )
        .unwrap();
        fs::write(
            codex_dir.join("models_cache.json"),
            r#"{"models":[
              {"slug":"gpt-6-sol","display_name":"GPT 6 Sol","visibility":"list"},
              {"slug":"o4-mini","display_name":"o4 Mini","visibility":"list"},
              {"slug":"internal-hidden","display_name":"Hidden","visibility":"hide"}
            ]}"#,
        )
        .unwrap();

        let models = discover_codex_models_in_dir(codex_dir);
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["gpt-6-sol", "o4-mini"]);
        assert_eq!(models[0].label, "GPT 6 Sol");
    }

    #[cfg(unix)]
    #[test]
    fn timed_command_runner_kills_hung_process() {
        let runner = TimedCommandRunner::new(Duration::from_millis(80));
        let start = Instant::now();
        let err = runner
            .run(Path::new("/bin/sh"), &["-c", "sleep 3"], &[])
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn windows_batch_detection_arg_sanitization_and_npm_shim_unwrap() {
        assert!(is_windows_batch_script(Path::new("codex.cmd")));
        assert!(is_windows_batch_script(Path::new("CODEX.CMD")));
        assert!(is_windows_batch_script(Path::new("pi.bat")));
        assert!(is_windows_batch_script(Path::new("PI.BAT")));
        assert!(!is_windows_batch_script(Path::new("codex.exe")));
        assert!(!is_windows_batch_script(Path::new("codex")));
        assert!(!is_windows_batch_script(Path::new("codex.js")));

        let raw_prompt =
            "line1\r\nline2\n\"quoted\" %TEMP% <json>{\"a\":1}\rline3";
        let sanitized = sanitize_windows_batch_arg(raw_prompt);
        assert!(!sanitized.contains('\r'));
        assert!(!sanitized.contains('\n'));
        assert_eq!(
            sanitized,
            "line1 line2 \"quoted\" %TEMP% <json>{\"a\":1} line3"
        );

        let temp = tempfile::tempdir().unwrap();
        let shim_dir = temp.path().join("npm");
        let node_path_dir = temp.path().join("nodejs");
        fs::create_dir_all(&shim_dir).unwrap();
        fs::create_dir_all(&node_path_dir).unwrap();

        let codex_js = shim_dir.join("node_modules/@openai/codex/bin/codex.js");
        let pi_mjs = shim_dir.join("node_modules/pi/cli.mjs");
        let agy_cjs = shim_dir.join("node_modules/agy/entry.cjs");
        let escape_js = temp.path().join("escape.js");
        let helper_exe = shim_dir.join("helper.exe");
        for file in [&codex_js, &pi_mjs, &agy_cjs, &escape_js, &helper_exe] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"// stub\n").unwrap();
        }

        let path_node = node_path_dir.join("node.exe");
        fs::write(&path_node, b"").unwrap();
        let path_str = node_path_dir.to_string_lossy().into_owned();

        let codex_cmd = shim_dir.join("codex.cmd");
        fs::write(
            &codex_cmd,
            "@IF EXIST \"%~dp0\\node.exe\" (\r\n\
               \"%~dp0\\node.exe\" \"%~dp0\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n\
             ) ELSE (\r\n\
               node \"%~dp0\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n\
             )\r\n",
        )
        .unwrap();

        assert_eq!(
            unwrap_npm_cmd_shim_with(&codex_cmd, false, &path_str),
            None
        );
        assert_eq!(
            unwrap_npm_cmd_shim_with(&codex_cmd, true, &path_str),
            Some((path_node, codex_js))
        );

        let local_node = shim_dir.join("node.exe");
        fs::write(&local_node, b"").unwrap();

        let pi_cmd = shim_dir.join("pi.cmd");
        fs::write(
            &pi_cmd,
            "@ECHO off\r\n\"%DP0%\\node_modules\\pi\\cli.mjs\" %*\r\n",
        )
        .unwrap();
        assert_eq!(
            unwrap_npm_cmd_shim_with(&pi_cmd, true, ""),
            Some((local_node.clone(), pi_mjs))
        );

        let agy_bat = shim_dir.join("agy.bat");
        fs::write(
            &agy_bat,
            "@ECHO off\r\n\"%dp0%\\node_modules\\agy\\entry.cjs\" %*\r\n",
        )
        .unwrap();
        assert_eq!(
            unwrap_npm_cmd_shim_with(&agy_bat, true, ""),
            Some((local_node, agy_cjs))
        );

        let escape_cmd = shim_dir.join("escape.cmd");
        fs::write(&escape_cmd, "\"%~dp0\\..\\escape.js\" %*\r\n").unwrap();
        assert_eq!(unwrap_npm_cmd_shim_with(&escape_cmd, true, ""), None);

        let missing_cmd = shim_dir.join("missing.cmd");
        fs::write(&missing_cmd, "\"%~dp0\\node_modules\\missing.js\" %*\r\n")
            .unwrap();
        assert_eq!(unwrap_npm_cmd_shim_with(&missing_cmd, true, ""), None);

        let non_js_cmd = shim_dir.join("non-js.cmd");
        fs::write(&non_js_cmd, "\"%~dp0\\helper.exe\" %*\r\n").unwrap();
        assert_eq!(unwrap_npm_cmd_shim_with(&non_js_cmd, true, ""), None);

        let huge_cmd = shim_dir.join("huge.cmd");
        let mut huge = String::from("\"%~dp0\\node_modules\\pi\\cli.mjs\"\r\n");
        huge.push_str(&"REM padding\r\n".repeat(4_000));
        fs::write(&huge_cmd, huge).unwrap();
        assert_eq!(unwrap_npm_cmd_shim_with(&huge_cmd, true, ""), None);

        assert_eq!(unwrap_npm_cmd_shim_with(&helper_exe, true, ""), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_real_cmd_executes_with_sanitized_multiline_prompt() {
        let temp = tempfile::tempdir().unwrap();
        let cmd_path = temp.path().join("echo-prompt.cmd");
        fs::write(&cmd_path, "@echo off\r\necho %*\r\n").unwrap();

        let prompt =
            "line1\r\nline2\n\"quoted\" %TEMP% <json>{\"ok\":true}</json>";
        let output = DefaultCommandRunner
            .run(&cmd_path, &[prompt], &[("TEMP", "RUUM_SAFE_TEMP")])
            .unwrap();
        assert!(output.success(), "stderr: {}", output.stderr);
        assert!(output.stdout.contains("line1"), "stdout: {}", output.stdout);
        assert!(output.stdout.contains("line2"), "stdout: {}", output.stdout);
        assert!(
            output.stdout.contains("quoted"),
            "stdout: {}",
            output.stdout
        );
        assert!(
            output.stdout.contains("<json>"),
            "stdout: {}",
            output.stdout
        );
        assert!(
            output.stdout.contains("%TEMP%")
                || output.stdout.contains("RUUM_SAFE_TEMP"),
            "stdout: {}",
            output.stdout
        );
    }

    #[test]
    fn compact_windows_batch_arg_preserves_short_and_compacts_long() {
        let short = "line1\r\nline2\nshort";
        assert_eq!(compact_windows_batch_arg(short, 500), "line1 line2 short");

        let filler = "文档/缓存 ".repeat(2_000);
        let tail = "OUTPUT LANGUAGE REQUIREMENT: Reply in 中文\nJSON: {}";
        let long_prompt = format!("HEADER_START\n{filler}\n{tail}");
        let compacted = compact_windows_batch_arg(&long_prompt, 5_500);
        assert!(
            compacted.chars().count() <= 5_500,
            "compacted len: {}",
            compacted.chars().count()
        );
        assert!(compacted.starts_with("HEADER_START "));
        assert!(compacted.contains("OUTPUT LANGUAGE REQUIREMENT:"));
        assert!(compacted.contains("JSON: {}"));
        assert!(!compacted.contains('\n'));
        assert!(!compacted.contains('\r'));

        let no_marker = "x".repeat(500);
        let fallback = compact_windows_batch_arg(&no_marker, 120);
        assert!(fallback.chars().count() <= 120);
        assert!(fallback.contains("trimmed for Windows batch limit"));

        assert_eq!(
            compact_windows_batch_arg(&no_marker, 10).chars().count(),
            10
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_real_cmd_executes_with_long_prompt_within_cmd_limit() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("invoked.txt");
        let cmd_path = temp.path().join("long-prompt.cmd");
        fs::write(
            &cmd_path,
            format!(
                "@echo off\r\necho ok> \"{}\"\r\necho {{\"proposals\":[]}}\r\n",
                marker.display()
            ),
        )
        .unwrap();

        let body = "A".repeat(12_000);
        let prompt = format!(
            "HEADER\n{body}\nOUTPUT LANGUAGE REQUIREMENT: English\nSCHEMA"
        );
        let output = DefaultCommandRunner
            .run(&cmd_path, &[&prompt], &[])
            .unwrap();
        assert!(output.success(), "stderr: {}", output.stderr);
        assert!(marker.exists(), "batch script should execute");
    }
}
