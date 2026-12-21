//! HTTP update checks (with opt-in beta merging and GitHub fallback) and
//! streaming SHA-256 asset downloads.

use std::cmp::Ordering as CmpOrdering;
use std::fs::{self, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::config::{AppIdentity, UpdateChannel};
use crate::platform::{
    LinuxDistroFamily, UpdateFactory, parse_linux_distro_family,
};
use crate::types::{
    InstallKind, Manifest, ManifestAsset, UpdateArch, UpdateCheckRequest,
    UpdateCheckResult, UpdateEnv, UpdateOs,
};
use crate::verify::{
    compare_semver, hex_lower, is_newer_version, validate_asset_path,
    validate_safe_filename, validate_update_url, verify_manifest_signature,
};

const DOWNLOAD_CHUNK_BYTES: usize = 64 * 1024;
const MAX_MANIFEST_BYTES: u64 = 2 * 1024 * 1024;
const REQUEST_TIMEOUT_SECS: u64 = 15;
const DOWNLOAD_TIMEOUT_SECS: u64 = 300;

fn build_http_agent(
    identity: &AppIdentity,
    current_version: &str,
    timeout_secs: u64,
) -> ureq::Agent {
    let ua = format!(
        "{}/{}",
        identity.user_agent_prefix.trim(),
        current_version.trim()
    );
    let cfg = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .user_agent(ua)
        .build();
    ureq::Agent::new_with_config(cfg)
}

enum WorkerFetchResult {
    Verified {
        manifest: Manifest,
        server_merged_beta: bool,
    },
    NoRelease {
        server_merged_beta: bool,
    },
    FallbackEligible(io::Error),
    Fatal(io::Error),
}

#[derive(Deserialize)]
struct WorkerErrorBody {
    error: Option<String>,
}

fn parse_worker_error(body: &[u8]) -> Option<String> {
    serde_json::from_slice::<WorkerErrorBody>(body)
        .ok()
        .and_then(|parsed| parsed.error)
        .map(|err| err.trim().to_owned())
        .filter(|err| !err.is_empty())
}

fn is_no_release_404_body(body: &[u8]) -> bool {
    parse_worker_error(body).is_some_and(|err| err == "manifest not found")
}

fn is_fatal_publication_502_body(body: &[u8]) -> bool {
    parse_worker_error(body).is_some_and(|err| {
        matches!(
            err.as_str(),
            "incomplete manifest publication"
                | "invalid manifest signature"
                | "invalid manifest version"
        )
    })
}

fn has_include_beta_policy(
    headers: &ureq::http::HeaderMap,
    policy_header_lower: &str,
) -> bool {
    headers
        .get(policy_header_lower)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("include-beta"))
}

fn fetch_worker_manifest(
    agent: &ureq::Agent,
    identity: &AppIdentity,
    req: &UpdateCheckRequest<'_>,
    query_channel: UpdateChannel,
) -> WorkerFetchResult {
    let base = req.base_url.trim().trim_end_matches('/');
    let mut check_url = match validate_update_url(&format!("{base}/v1/check")) {
        Ok(u) => u,
        Err(e) => return WorkerFetchResult::Fatal(e),
    };
    {
        let mut qp = check_url.query_pairs_mut();
        qp.append_pair("channel", query_channel.as_str());
        qp.append_pair("os", req.os.as_str());
        qp.append_pair("arch", req.arch.as_str());
        qp.append_pair("pkg", req.install_kind.pkg_param());
        qp.append_pair("ver", req.current_version);
        qp.append_pair("lang", req.lang);
        qp.append_pair("entry", req.entry);
    }

    let client_id_header = identity.header_name("Client-Id");
    let sig_header_lower = identity.header_name_lower("Signature");
    let policy_header_lower = identity.header_name_lower("Channel-Policy");

    let mut request = agent.get(check_url.as_str());
    if let Some(cid) = req.client_id.map(str::trim).filter(|s| !s.is_empty()) {
        request = request.header(&client_id_header, cid);
    }

    match request.config().http_status_as_error(false).build().call() {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let server_merged_beta =
                has_include_beta_policy(resp.headers(), &policy_header_lower);
            if status == 204 {
                return WorkerFetchResult::NoRelease { server_merged_beta };
            }
            if status == 404 {
                let body_bytes = resp
                    .into_body()
                    .with_config()
                    .limit(16 * 1024)
                    .read_to_vec()
                    .unwrap_or_default();
                if is_no_release_404_body(&body_bytes) {
                    return WorkerFetchResult::NoRelease { server_merged_beta };
                }
                return WorkerFetchResult::Fatal(io::Error::other(
                    "worker returned HTTP 404",
                ));
            }
            if status == 502 {
                let body_bytes = resp
                    .into_body()
                    .with_config()
                    .limit(16 * 1024)
                    .read_to_vec()
                    .unwrap_or_default();
                if is_fatal_publication_502_body(&body_bytes) {
                    let detail = parse_worker_error(&body_bytes)
                        .unwrap_or_else(|| "bad gateway".to_owned());
                    return WorkerFetchResult::Fatal(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("worker returned HTTP 502 ({detail})"),
                    ));
                }
                return WorkerFetchResult::FallbackEligible(io::Error::other(
                    "worker returned HTTP 502",
                ));
            }
            if (500..=599).contains(&status) {
                return WorkerFetchResult::FallbackEligible(io::Error::other(
                    format!("worker returned HTTP {status}"),
                ));
            }
            if !resp.status().is_success() {
                return WorkerFetchResult::Fatal(io::Error::other(format!(
                    "worker returned HTTP {status}"
                )));
            }
            let Some(sig) = resp
                .headers()
                .get(&sig_header_lower)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            else {
                return WorkerFetchResult::Fatal(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "worker response missing {} header",
                        identity.header_name("Signature")
                    ),
                ));
            };
            let raw_bytes = match resp
                .into_body()
                .with_config()
                .limit(MAX_MANIFEST_BYTES)
                .read_to_vec()
            {
                Ok(b) => b,
                Err(e) => {
                    return WorkerFetchResult::FallbackEligible(
                        io::Error::other(format!(
                            "failed reading worker response body: {e}"
                        )),
                    );
                }
            };
            match verify_manifest_signature(
                &raw_bytes,
                &sig,
                req.public_key_b64,
            ) {
                Ok(manifest) => WorkerFetchResult::Verified {
                    manifest,
                    server_merged_beta,
                },
                Err(e) => WorkerFetchResult::Fatal(e),
            }
        }
        Err(ureq::Error::StatusCode(code)) => {
            let err = io::Error::other(format!("worker returned HTTP {code}"));
            if (500..=599).contains(&code) {
                WorkerFetchResult::FallbackEligible(err)
            } else {
                WorkerFetchResult::Fatal(err)
            }
        }
        Err(ureq::Error::Timeout(reason)) => {
            WorkerFetchResult::FallbackEligible(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("worker request timed out: {reason:?}"),
            ))
        }
        Err(e) => WorkerFetchResult::FallbackEligible(io::Error::other(
            format!("worker request failed: {e}"),
        )),
    }
}

fn fetch_github_fallback_manifest(
    agent: &ureq::Agent,
    req: &UpdateCheckRequest<'_>,
) -> io::Result<Manifest> {
    let gh_base = req
        .github_fallback_base
        .unwrap_or("https://github.com")
        .trim()
        .trim_end_matches('/');
    let manifest_url = validate_update_url(&format!(
        "{gh_base}/{}/releases/latest/download/manifest.json",
        req.github_repo.trim()
    ))?;
    let sig_url = validate_update_url(&format!(
        "{gh_base}/{}/releases/latest/download/manifest.json.sig",
        req.github_repo.trim()
    ))?;

    let manifest_resp =
        agent.get(manifest_url.as_str()).call().map_err(|e| {
            io::Error::other(format!(
                "GitHub fallback manifest fetch failed: {e}"
            ))
        })?;
    let raw_bytes = manifest_resp
        .into_body()
        .with_config()
        .limit(MAX_MANIFEST_BYTES)
        .read_to_vec()
        .map_err(|e| {
            io::Error::other(format!(
                "GitHub fallback manifest read failed: {e}"
            ))
        })?;

    let sig_resp = agent.get(sig_url.as_str()).call().map_err(|e| {
        io::Error::other(format!("GitHub fallback signature fetch failed: {e}"))
    })?;
    let sig_bytes = sig_resp
        .into_body()
        .with_config()
        .limit(4096)
        .read_to_vec()
        .map_err(|e| {
            io::Error::other(format!(
                "GitHub fallback signature read failed: {e}"
            ))
        })?;
    let sig_str = std::str::from_utf8(&sig_bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("GitHub signature is not UTF-8: {e}"),
        )
    })?;

    verify_manifest_signature(&raw_bytes, sig_str, req.public_key_b64)
}

/// Select the preferred manifest asset for `(kind, os, arch, distro)`.
#[must_use]
pub fn select_manifest_asset(
    kind: InstallKind,
    os: UpdateOs,
    arch: UpdateArch,
    linux_os_release: Option<&str>,
    manifest: &Manifest,
) -> (Option<String>, Option<ManifestAsset>) {
    if os == UpdateOs::Linux && kind == InstallKind::LinuxSystemPackage {
        let preferred_key = match parse_linux_distro_family(linux_os_release) {
            LinuxDistroFamily::Debian => {
                Some(format!("linux-{}-deb", arch.as_str()))
            }
            LinuxDistroFamily::Fedora => {
                Some(format!("linux-{}-rpm", arch.as_str()))
            }
            LinuxDistroFamily::Arch | LinuxDistroFamily::Other => None,
        };
        if let Some(key) = preferred_key
            && let Some(asset) = manifest.assets.get(&key).cloned()
        {
            return (Some(key), Some(asset));
        }
    }
    let fallback_key = kind.asset_key(os, arch);
    let fallback_asset = fallback_key
        .as_ref()
        .and_then(|k| manifest.assets.get(k))
        .cloned();
    (fallback_key, fallback_asset)
}

fn pick_higher_manifest(
    beta_manifest: Manifest,
    stable_manifest: Manifest,
) -> io::Result<Manifest> {
    match compare_semver(&beta_manifest.version, &stable_manifest.version)? {
        CmpOrdering::Greater => Ok(beta_manifest),
        CmpOrdering::Less | CmpOrdering::Equal => Ok(stable_manifest),
    }
}

fn resolve_manifest_with_fallback(
    agent: &ureq::Agent,
    identity: &AppIdentity,
    req: &UpdateCheckRequest<'_>,
) -> io::Result<Option<(Manifest, bool)>> {
    let primary = fetch_worker_manifest(agent, identity, req, req.channel);
    if !req.channel.includes_beta() {
        return match primary {
            WorkerFetchResult::Verified { manifest, .. } => {
                Ok(Some((manifest, false)))
            }
            WorkerFetchResult::NoRelease { .. } => Ok(None),
            WorkerFetchResult::Fatal(e) => Err(e),
            WorkerFetchResult::FallbackEligible(_) => {
                Ok(Some((fetch_github_fallback_manifest(agent, req)?, true)))
            }
        };
    }

    // Opt-in beta (`UpdateChannel::Beta`): prefer whichever of `stable` and
    // `beta` has the higher SemVer. Upgraded Workers merge both slots in one
    // round-trip and advertise `X-*-Channel-Policy: include-beta`; against
    // older Workers without that header, probe `stable` locally as a safety
    // net so opt-in beta users still receive newer stable releases.
    match primary {
        WorkerFetchResult::Verified {
            manifest,
            server_merged_beta: true,
        } => Ok(Some((manifest, false))),
        WorkerFetchResult::Verified {
            manifest: beta_manifest,
            server_merged_beta: false,
        } => {
            if !beta_manifest.is_prerelease() {
                return Ok(Some((beta_manifest, false)));
            }
            match fetch_worker_manifest(
                agent,
                identity,
                req,
                UpdateChannel::Stable,
            ) {
                WorkerFetchResult::Verified {
                    manifest: stable_manifest,
                    ..
                } => Ok(Some((
                    pick_higher_manifest(beta_manifest, stable_manifest)?,
                    false,
                ))),
                WorkerFetchResult::Fatal(e) => Err(e),
                WorkerFetchResult::NoRelease { .. }
                | WorkerFetchResult::FallbackEligible(_) => {
                    Ok(Some((beta_manifest, false)))
                }
            }
        }
        WorkerFetchResult::NoRelease {
            server_merged_beta: true,
        } => Ok(None),
        WorkerFetchResult::NoRelease {
            server_merged_beta: false,
        } => match fetch_worker_manifest(
            agent,
            identity,
            req,
            UpdateChannel::Stable,
        ) {
            WorkerFetchResult::Verified { manifest, .. } => {
                Ok(Some((manifest, false)))
            }
            WorkerFetchResult::NoRelease { .. } => Ok(None),
            WorkerFetchResult::Fatal(e) => Err(e),
            WorkerFetchResult::FallbackEligible(_) => {
                Ok(Some((fetch_github_fallback_manifest(agent, req)?, true)))
            }
        },
        WorkerFetchResult::Fatal(e) => Err(e),
        WorkerFetchResult::FallbackEligible(primary_err) => {
            // Opt-in beta still includes stable releases, so fall back to
            // GitHub `releases/latest` when the primary Worker is unreachable.
            fetch_github_fallback_manifest(agent, req)
                .map(|m| Some((m, true)))
                .map_err(|fb_err| {
                    io::Error::new(
                        fb_err.kind(),
                        format!(
                            "primary update service unavailable ({primary_err}); \
                             GitHub fallback failed ({fb_err})"
                        ),
                    )
                })
        }
    }
}

/// Check for updates against the primary Worker, automatically merging
/// `stable` + `beta` under opt-in beta, falling back to GitHub Releases on
/// network/5xx failure, and verifying the Ed25519 signature.
pub fn check_for_updates_with_identity(
    identity: &AppIdentity,
    req: &UpdateCheckRequest<'_>,
    env: &UpdateEnv,
) -> io::Result<UpdateCheckResult> {
    let agent =
        build_http_agent(identity, req.current_version, REQUEST_TIMEOUT_SECS);
    let mut env_for_cmd = env.clone();
    env_for_cmd.os = Some(req.os);
    env_for_cmd.arch = Some(req.arch);
    let adapter = UpdateFactory::create_for_identity(req.os, identity.clone());
    let can_self_update =
        adapter.can_self_update(&env_for_cmd, req.install_kind);

    let Some((manifest, used_fallback)) =
        resolve_manifest_with_fallback(&agent, identity, req)?
    else {
        let upgrade_command = adapter.recommended_upgrade_command_with_channel(
            &env_for_cmd,
            req.install_kind,
            req.channel,
            req.base_url,
            None,
        );
        return Ok(UpdateCheckResult {
            current_version: req.current_version.to_owned(),
            latest_version: req.current_version.to_owned(),
            update_available: false,
            channel: req.channel,
            resolved_channel: None,
            install_kind: req.install_kind,
            manifest: None,
            selected_asset_key: None,
            selected_asset: None,
            upgrade_command,
            can_self_update,
            used_fallback: false,
        });
    };

    let update_available =
        is_newer_version(req.current_version, &manifest.version)?;
    let resolved_channel = Some(manifest.release_channel());
    let (selected_asset_key, selected_asset) = select_manifest_asset(
        req.install_kind,
        req.os,
        req.arch,
        env_for_cmd.linux_os_release.as_deref(),
        &manifest,
    );
    let upgrade_command = adapter.recommended_upgrade_command_with_channel(
        &env_for_cmd,
        req.install_kind,
        req.channel,
        req.base_url,
        Some(&manifest),
    );

    Ok(UpdateCheckResult {
        current_version: req.current_version.to_owned(),
        latest_version: manifest.version.clone(),
        update_available,
        channel: req.channel,
        resolved_channel,
        install_kind: req.install_kind,
        manifest: Some(manifest),
        selected_asset_key,
        selected_asset,
        upgrade_command,
        can_self_update,
        used_fallback,
    })
}

fn stream_download_single<F>(
    agent: &ureq::Agent,
    url: &url::Url,
    part_path: &Path,
    expected_size: u64,
    expected_sha256: &str,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> io::Result<()>
where
    F: FnMut(u64, u64),
{
    if cancel.load(Ordering::Relaxed) {
        let _ = fs::remove_file(part_path);
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "download cancelled",
        ));
    }

    let resp = agent.get(url.as_str()).call().map_err(|e| {
        io::Error::other(format!("download request failed: {e}"))
    })?;
    if !resp.status().is_success() {
        return Err(io::Error::other(format!(
            "download returned HTTP {}",
            resp.status().as_u16()
        )));
    }
    let header_len = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let total = if expected_size > 0 {
        expected_size
    } else {
        header_len.unwrap_or(0)
    };

    let _ = fs::remove_file(part_path);
    let mut out = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(part_path)?;

    let mut reader = resp.into_body().into_reader();
    let mut buf = vec![0_u8; DOWNLOAD_CHUNK_BYTES];
    let mut hasher = Sha256::new();
    let mut downloaded = 0_u64;

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(out);
            let _ = fs::remove_file(part_path);
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "download cancelled",
            ));
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                drop(out);
                let _ = fs::remove_file(part_path);
                return Err(e);
            }
        };
        if cancel.load(Ordering::Relaxed) {
            drop(out);
            let _ = fs::remove_file(part_path);
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "download cancelled",
            ));
        }
        let Some(chunk) = buf.get(..n) else {
            break;
        };
        if let Err(e) = out.write_all(chunk) {
            drop(out);
            let _ = fs::remove_file(part_path);
            return Err(e);
        }
        hasher.update(chunk);
        downloaded = downloaded.saturating_add(n as u64);
        on_progress(downloaded, total);
    }

    out.flush()?;
    drop(out);

    if expected_size > 0 && downloaded != expected_size {
        let _ = fs::remove_file(part_path);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "downloaded size mismatch: expected {expected_size} bytes, \
                 got {downloaded} bytes"
            ),
        ));
    }

    let actual_sha256 = hex_lower(&hasher.finalize());
    if actual_sha256 != expected_sha256 {
        let _ = fs::remove_file(part_path);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "SHA-256 mismatch: expected {expected_sha256}, \
                 got {actual_sha256}"
            ),
        ));
    }

    Ok(())
}

/// Stream-download an asset in 64 KiB chunks into `dest_dir`.
///
/// Falls back to `asset.fallback_url` when the primary URL fails, verifies
/// `size` and `sha256`, and removes `.part` on failure or cancellation.
pub fn download_and_verify_asset_with_identity<F>(
    identity: &AppIdentity,
    current_version: &str,
    base_url: &str,
    asset: &ManifestAsset,
    dest_dir: &Path,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> io::Result<PathBuf>
where
    F: FnMut(u64, u64),
{
    let safe_name = validate_safe_filename(&asset.filename)?;
    let safe_path = validate_asset_path(&asset.path)?;
    let expected_sha = asset.sha256.trim().to_ascii_lowercase();
    if expected_sha.len() != 64
        || !expected_sha.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "manifest asset sha256 must be 64 hex characters",
        ));
    }

    let primary_raw = format!(
        "{}/v1/download/{safe_path}",
        base_url.trim().trim_end_matches('/')
    );
    let primary_url = validate_update_url(&primary_raw)?;
    let fallback_url = validate_update_url(&asset.fallback_url)?;

    fs::create_dir_all(dest_dir)?;
    let final_path = dest_dir.join(safe_name);
    let part_path = dest_dir.join(format!("{safe_name}.part"));
    let agent =
        build_http_agent(identity, current_version, DOWNLOAD_TIMEOUT_SECS);

    let primary_res = stream_download_single(
        &agent,
        &primary_url,
        &part_path,
        asset.size,
        &expected_sha,
        cancel,
        &mut on_progress,
    );

    if let Err(primary_err) = primary_res {
        if primary_err.kind() == io::ErrorKind::Interrupted
            || cancel.load(Ordering::Relaxed)
        {
            return Err(primary_err);
        }
        stream_download_single(
            &agent,
            &fallback_url,
            &part_path,
            asset.size,
            &expected_sha,
            cancel,
            &mut on_progress,
        )
        .map_err(|fb_err| {
            io::Error::new(
                fb_err.kind(),
                format!(
                    "primary download failed ({primary_err}); fallback failed \
                     ({fb_err})"
                ),
            )
        })?;
    }

    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    fs::rename(&part_path, &final_path)?;
    Ok(final_path)
}
