//! `r-updater` — Reusable tri-platform signed self-update engine for Rust
//! desktop (Tauri, GPUI, iced, egui) and CLI applications.
//!
//! # Opt-in Beta Semantics
//!
//! Beta updates work as an **opt-in allowance** rather than a mutually
//! exclusive channel switch:
//! - [`UpdateChannel::Stable`] (`include_beta = false`): only stable releases.
//! - [`UpdateChannel::Beta`] (`include_beta = true`): the highest `SemVer` across
//!   both `stable` and `beta` (`0.3.0-beta.2 < 0.3.0 < 0.4.0-beta.1`). Users on
//!   a beta release automatically graduate to newer stable releases.
//!
//! # Tauri / Generic Rust Usage
//!
//! ```no_run
//! use r_updater::{AppIdentity, Updater};
//!
//! let updater = Updater::new(
//!     AppIdentity::simple(
//!         "acme",
//!         "https://updates.acme.dev",
//!         "<base64-ed25519-public-key>",
//!         "acme-org/acme",
//!     ),
//!     env!("CARGO_PKG_VERSION"),
//! );
//! let result = updater.check(true, "en", "gui", None)?;
//! // `UpdateCheckResult` derives `serde::Serialize` so it can be returned
//! // directly from `#[tauri::command]` handlers.
//! # Ok::<(), std::io::Error>(())
//! ```

pub mod client;
pub mod config;
pub mod platform;
pub mod types;
pub mod verify;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub use crate::client::{
    check_for_updates_with_identity, download_and_verify_asset_with_identity,
    select_manifest_asset,
};
pub use crate::config::{
    AppIdentity, UPDATE_CHECK_INTERVAL_SECS, UpdateChannel,
};
pub use crate::platform::{
    ApplyServices, LinuxUpdateAdapter, MacOsUpdateAdapter, UpdateAdapter,
    UpdateFactory, WindowsUpdateAdapter, atomic_install_file,
    normalize_windows_str, recommended_upgrade_command_with_identity,
    windows_paths_equal,
};
pub use crate::types::{
    ApplyOutcome, CommandOutput, CommandRunner, DefaultCommandRunner,
    DefaultDetachedSpawner, DetachedSpawner, InstallKind, Manifest,
    ManifestAsset, NoopLifecycleHook, UpdateArch, UpdateCheckRequest,
    UpdateCheckResult, UpdateEnv, UpdateLifecycleHook, UpdateOs,
};
pub use crate::verify::{
    compare_semver, is_auto_check_disabled_for, is_auto_check_disabled_with,
    is_check_due, is_loopback_http_url, is_newer_version, parse_semver,
    resolve_effective_public_key_for_url, resolve_update_base_url_for,
    resolve_update_base_url_with, resolve_update_public_key_with,
    validate_asset_path, validate_safe_filename, validate_update_url,
    verify_manifest_signature,
};

/// High-level reusable updater facade configured for a single [`AppIdentity`].
///
/// Framework-agnostic (sync, pure Rust, `serde`-serializable DTOs) so it drops
/// cleanly into GPUI, Tauri (`tauri::async_runtime::spawn_blocking`), iced,
/// egui, or headless CLI binaries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Updater {
    identity: AppIdentity,
    current_version: String,
    compile_time_base_url: Option<String>,
    compile_time_public_key: Option<String>,
}

impl Updater {
    /// Create an updater bound to `identity` and the running `current_version`.
    #[must_use]
    pub fn new(
        identity: AppIdentity,
        current_version: impl Into<String>,
    ) -> Self {
        Self {
            identity,
            current_version: current_version.into(),
            compile_time_base_url: None,
            compile_time_public_key: None,
        }
    }

    /// Attach optional compile-time `option_env!(...)` overrides for the update
    /// service base URL and Ed25519 verifying key.
    #[must_use]
    pub fn with_compile_time_overrides(
        mut self,
        base_url: Option<&str>,
        public_key: Option<&str>,
    ) -> Self {
        self.compile_time_base_url = base_url.map(ToOwned::to_owned);
        self.compile_time_public_key = public_key.map(ToOwned::to_owned);
        self
    }

    #[must_use]
    pub const fn identity(&self) -> &AppIdentity {
        &self.identity
    }

    #[must_use]
    pub fn current_version(&self) -> &str {
        &self.current_version
    }

    #[must_use]
    pub fn current_env(&self) -> UpdateEnv {
        UpdateEnv::current_for(&self.identity)
    }

    #[must_use]
    pub fn adapter(&self) -> Box<dyn UpdateAdapter> {
        UpdateFactory::create_with_identity(self.identity.clone())
    }

    #[must_use]
    pub fn adapter_for(&self, os: UpdateOs) -> Box<dyn UpdateAdapter> {
        UpdateFactory::create_for_identity(os, self.identity.clone())
    }

    #[must_use]
    pub fn detect_install_kind(&self, env: &UpdateEnv) -> InstallKind {
        let os = env.os.unwrap_or_else(UpdateFactory::current_os);
        self.adapter_for(os).detect_install_kind(env)
    }

    #[must_use]
    pub fn resolve_base_url(&self) -> String {
        resolve_update_base_url_for(
            &self.identity,
            self.compile_time_base_url.as_deref(),
        )
    }

    #[must_use]
    pub fn resolve_public_key_for(&self, base_url: &str) -> String {
        resolve_effective_public_key_for_url(
            &self.identity,
            base_url,
            self.compile_time_public_key.as_deref(),
        )
    }

    /// Check for updates using the current host environment.
    ///
    /// When `include_beta` is `true`, both stable and beta releases are
    /// considered and the highest `SemVer` release wins.
    pub fn check(
        &self,
        include_beta: bool,
        lang: &str,
        entry: &str,
        client_id: Option<&str>,
    ) -> io::Result<UpdateCheckResult> {
        let env = self.current_env();
        let os = env.os.unwrap_or_else(UpdateFactory::current_os);
        let arch = env.arch.unwrap_or_else(UpdateArch::current);
        let install_kind = self.adapter_for(os).detect_install_kind(&env);
        let base_url = self.resolve_base_url();
        let pubkey = self.resolve_public_key_for(&base_url);
        let req = UpdateCheckRequest {
            channel: UpdateChannel::from_include_beta(include_beta),
            current_version: &self.current_version,
            os,
            arch,
            install_kind,
            lang,
            entry,
            client_id,
            base_url: &base_url,
            public_key_b64: &pubkey,
            github_repo: &self.identity.default_github_repo,
            github_fallback_base: None,
        };
        check_for_updates_with_identity(&self.identity, &req, &env)
    }

    /// Check for updates with an explicit request and environment snapshot.
    pub fn check_with_env(
        &self,
        req: &UpdateCheckRequest<'_>,
        env: &UpdateEnv,
    ) -> io::Result<UpdateCheckResult> {
        check_for_updates_with_identity(&self.identity, req, env)
    }

    /// Stream-download and SHA-256 verify a release asset.
    pub fn download_and_verify<F>(
        &self,
        base_url: &str,
        asset: &ManifestAsset,
        dest_dir: &Path,
        cancel: &AtomicBool,
        on_progress: F,
    ) -> io::Result<PathBuf>
    where
        F: FnMut(u64, u64),
    {
        download_and_verify_asset_with_identity(
            &self.identity,
            &self.current_version,
            base_url,
            asset,
            dest_dir,
            cancel,
            on_progress,
        )
    }

    /// Apply a downloaded update using the platform adapter and optional
    /// lifecycle hook.
    pub fn apply(
        &self,
        env: &UpdateEnv,
        kind: InstallKind,
        downloaded_file: &Path,
        manifest: &Manifest,
        runner: &dyn CommandRunner,
        hook: &dyn UpdateLifecycleHook,
    ) -> io::Result<ApplyOutcome> {
        let os = env.os.unwrap_or_else(UpdateFactory::current_os);
        self.adapter_for(os).apply_update_with_hook(
            env,
            kind,
            downloaded_file,
            manifest,
            runner,
            hook,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use ed25519_dalek::{Signer as _, SigningKey};
    use std::collections::BTreeMap;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;

    type ScriptedHttpResponse = (String, Vec<(String, String)>, Vec<u8>);

    fn test_keypair() -> (SigningKey, String) {
        let sk = SigningKey::from_bytes(&[11_u8; 32]);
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
                filename: format!("acme-{version}-aarch64-macos.zip"),
                path: format!(
                    "releases/v{version}/acme-{version}-aarch64-macos.zip"
                ),
                fallback_url: format!(
                    "https://github.com/acme-org/acme/releases/download/v{version}/acme-{version}-aarch64-macos.zip"
                ),
                sha256: "a".repeat(64),
                size: 128,
            },
        );
        Manifest {
            schema_version: 1,
            version: version.to_owned(),
            tag: format!("v{version}"),
            channel: channel.to_owned(),
            published_at: "2026-12-01T00:00:00Z".to_owned(),
            release_url: format!(
                "https://github.com/acme-org/acme/releases/tag/v{version}"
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
    fn opt_in_beta_single_request_when_worker_advertises_policy() {
        let (sk, pk_b64) = test_keypair();
        let stable = sample_manifest("0.3.0", "stable");
        let raw = serde_json::to_vec_pretty(&stable).unwrap();
        let sig = sign_bytes(&sk, &raw);
        let id = AppIdentity::simple(
            "acme",
            "https://updates.acme.dev",
            &pk_b64,
            "acme-org/acme",
        );

        let (port, srv) = spawn_scripted_http(vec![(
            "200 OK".to_owned(),
            vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("X-Acme-Signature".to_owned(), sig),
                ("X-Acme-Channel".to_owned(), "stable".to_owned()),
                (
                    "X-Acme-Channel-Policy".to_owned(),
                    "include-beta".to_owned(),
                ),
            ],
            raw,
        )]);
        let base_url = format!("http://127.0.0.1:{port}");
        let updater = Updater::new(id, "0.3.0-beta.2");
        let res = updater
            .check_with_env(
                &UpdateCheckRequest {
                    channel: UpdateChannel::Beta,
                    current_version: "0.3.0-beta.2",
                    os: UpdateOs::MacOs,
                    arch: UpdateArch::Aarch64,
                    install_kind: InstallKind::MacAppBundle,
                    lang: "en",
                    entry: "gui",
                    client_id: Some("cid-1"),
                    base_url: &base_url,
                    public_key_b64: &pk_b64,
                    github_repo: "acme-org/acme",
                    github_fallback_base: None,
                },
                &UpdateEnv::default(),
            )
            .unwrap();
        let reqs = srv.join().unwrap();
        assert_eq!(reqs.len(), 1, "upgraded worker must use single round-trip");
        assert!(reqs[0].contains("channel=beta"));
        assert!(
            reqs[0]
                .to_ascii_lowercase()
                .contains("x-acme-client-id: cid-1")
        );
        assert!(res.update_available);
        assert_eq!(res.latest_version, "0.3.0");
        assert_eq!(res.resolved_channel, Some(UpdateChannel::Stable));
        assert_eq!(res.effective_channel(), UpdateChannel::Stable);
        assert!(!res.is_prerelease());
        // Stable target should not force --channel beta in upgrade command.
        assert!(!res.upgrade_command.contains("--channel beta"));
    }

    #[test]
    fn opt_in_beta_merges_stable_locally_against_legacy_worker() {
        let (sk, pk_b64) = test_keypair();
        let beta = sample_manifest("0.3.0-beta.2", "beta");
        let stable = sample_manifest("0.3.0", "stable");
        let beta_raw = serde_json::to_vec_pretty(&beta).unwrap();
        let beta_sig = sign_bytes(&sk, &beta_raw);
        let stable_raw = serde_json::to_vec_pretty(&stable).unwrap();
        let stable_sig = sign_bytes(&sk, &stable_raw);
        let id = AppIdentity::simple(
            "acme",
            "https://updates.acme.dev",
            &pk_b64,
            "acme-org/acme",
        );

        // Legacy Worker omits X-Acme-Channel-Policy header: client probes
        // `stable` too and upgrades to `0.3.0`.
        let (port, srv) = spawn_scripted_http(vec![
            (
                "200 OK".to_owned(),
                vec![
                    ("Content-Type".to_owned(), "application/json".to_owned()),
                    ("X-Acme-Signature".to_owned(), beta_sig),
                ],
                beta_raw,
            ),
            (
                "200 OK".to_owned(),
                vec![
                    ("Content-Type".to_owned(), "application/json".to_owned()),
                    ("X-Acme-Signature".to_owned(), stable_sig),
                ],
                stable_raw,
            ),
        ]);
        let base_url = format!("http://127.0.0.1:{port}");
        let res = check_for_updates_with_identity(
            &id,
            &UpdateCheckRequest {
                channel: UpdateChannel::Beta,
                current_version: "0.3.0-beta.2",
                os: UpdateOs::MacOs,
                arch: UpdateArch::Aarch64,
                install_kind: InstallKind::MacAppBundle,
                lang: "en",
                entry: "gui",
                client_id: None,
                base_url: &base_url,
                public_key_b64: &pk_b64,
                github_repo: "acme-org/acme",
                github_fallback_base: None,
            },
            &UpdateEnv::default(),
        )
        .unwrap();
        let reqs = srv.join().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0].contains("channel=beta"));
        assert!(reqs[1].contains("channel=stable"));
        assert!(res.update_available);
        assert_eq!(res.latest_version, "0.3.0");
        assert_eq!(res.effective_channel(), UpdateChannel::Stable);
    }

    #[test]
    fn opt_in_beta_falls_back_to_github_latest_on_worker_outage() {
        let (sk, pk_b64) = test_keypair();
        let stable = sample_manifest("0.3.0", "stable");
        let stable_raw = serde_json::to_vec_pretty(&stable).unwrap();
        let stable_sig = sign_bytes(&sk, &stable_raw);
        let id = AppIdentity::simple(
            "acme",
            "https://updates.acme.dev",
            &pk_b64,
            "acme-org/acme",
        );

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
                stable_raw,
            ),
            (
                "200 OK".to_owned(),
                vec![("Content-Type".to_owned(), "text/plain".to_owned())],
                stable_sig.into_bytes(),
            ),
        ]);
        let w_base = format!("http://127.0.0.1:{w_port}");
        let gh_base = format!("http://127.0.0.1:{gh_port}");
        let res = check_for_updates_with_identity(
            &id,
            &UpdateCheckRequest {
                channel: UpdateChannel::Beta,
                current_version: "0.3.0-beta.1",
                os: UpdateOs::MacOs,
                arch: UpdateArch::Aarch64,
                install_kind: InstallKind::MacAppBundle,
                lang: "en",
                entry: "gui",
                client_id: None,
                base_url: &w_base,
                public_key_b64: &pk_b64,
                github_repo: "acme-org/acme",
                github_fallback_base: Some(&gh_base),
            },
            &UpdateEnv::default(),
        )
        .unwrap();
        w_srv.join().unwrap();
        gh_srv.join().unwrap();
        assert!(res.used_fallback);
        assert!(res.update_available);
        assert_eq!(res.latest_version, "0.3.0");
        assert_eq!(res.effective_channel(), UpdateChannel::Stable);
    }

    #[test]
    fn tauri_single_binary_app_identity_detects_macos_bundle() {
        let mut id = AppIdentity::simple(
            "acme",
            "https://updates.acme.dev",
            "pk",
            "acme-org/acme",
        );
        id.macos_app_bundle = "Acme Studio.app".to_owned();
        id.macos_bundle_exe = "acme".to_owned();
        let adapter = MacOsUpdateAdapter::new(id);
        let env = UpdateEnv {
            exe_path: PathBuf::from(
                "/Applications/Acme Studio.app/Contents/MacOS/acme",
            ),
            ..UpdateEnv::default()
        };
        assert_eq!(
            adapter.detect_install_kind(&env),
            InstallKind::MacAppBundle
        );
        assert!(adapter.can_self_update(&env, InstallKind::MacAppBundle));
    }
}
