//! Generic OS subprocess command runner and PATH executable discovery utilities.

use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::ai::AI_CANCELLED_SENTINEL;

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

#[cfg(test)]
mod tests {
    use super::*;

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
