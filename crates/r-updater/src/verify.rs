//! Cryptographic verification, `SemVer` comparison, URL/path guards, and
//! environment resolution helpers.

use std::cmp::Ordering;
use std::io;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signature, VerifyingKey};

use crate::config::{AppIdentity, UPDATE_CHECK_INTERVAL_SECS};
use crate::types::Manifest;

/// Resolve an update service base URL (`runtime > compile_time > default`),
/// filtering empty/whitespace strings and trimming trailing slashes.
#[must_use]
pub fn resolve_update_base_url_with(
    runtime: Option<&str>,
    compile_time: Option<&str>,
    default_base_url: &str,
) -> String {
    let pick = |opt: Option<&str>| -> Option<String> {
        opt.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
    };
    pick(runtime)
        .or_else(|| pick(compile_time))
        .unwrap_or_else(|| {
            default_base_url.trim().trim_end_matches('/').to_owned()
        })
}

/// Resolve the base URL for `identity` from `<ENV_PREFIX>_UPDATE_BASE_URL`.
#[must_use]
pub fn resolve_update_base_url_for(
    identity: &AppIdentity,
    compile_time: Option<&str>,
) -> String {
    let runtime = std::env::var(identity.env_var_name("UPDATE_BASE_URL")).ok();
    resolve_update_base_url_with(
        runtime.as_deref(),
        compile_time,
        &identity.default_base_url,
    )
}

/// Resolve the Ed25519 verifying key (`compile_time > default`).
#[must_use]
pub fn resolve_update_public_key_with<'a>(
    compile_time: Option<&'a str>,
    default_public_key: &'a str,
) -> &'a str {
    compile_time
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_public_key)
}

/// Resolve the effective verifying key for `base_url`.
///
/// In release builds this always returns the configured verifying key. Only in
/// `debug_assertions` AND when `base_url` points to a local loopback test
/// server (`127.0.0.1` / `localhost` / `[::1]`) does
/// `<ENV_PREFIX>_TEST_UPDATE_PUBLIC_KEY` apply for mock-server E2E tests.
#[must_use]
pub fn resolve_effective_public_key_for_url(
    identity: &AppIdentity,
    base_url: &str,
    compile_time_key: Option<&str>,
) -> String {
    #[cfg(debug_assertions)]
    if is_loopback_http_url(base_url)
        && let Ok(test_pk) =
            std::env::var(identity.env_var_name("TEST_UPDATE_PUBLIC_KEY"))
    {
        let trimmed = test_pk.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    let _ = base_url;
    resolve_update_public_key_with(
        compile_time_key,
        &identity.default_public_key,
    )
    .to_owned()
}

/// Pure helper evaluating whether automatic background update checks are
/// disabled.
#[must_use]
pub fn is_auto_check_disabled_with(
    env_val: Option<&str>,
    is_test: bool,
) -> bool {
    if is_test {
        return true;
    }
    env_val.is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Return `true` when `<ENV_PREFIX>_NO_UPDATE_CHECK` is truthy or `is_test`.
#[must_use]
pub fn is_auto_check_disabled_for(
    identity: &AppIdentity,
    is_test: bool,
) -> bool {
    let env_val = std::env::var(identity.env_var_name("NO_UPDATE_CHECK")).ok();
    is_auto_check_disabled_with(env_val.as_deref(), is_test)
}

/// Pure schedule check for periodic background update polling.
#[must_use]
pub const fn is_check_due(
    auto_check: bool,
    disabled: bool,
    last_checked_at_secs: u64,
    now_secs: u64,
) -> bool {
    !disabled
        && auto_check
        && now_secs.saturating_sub(last_checked_at_secs)
            >= UPDATE_CHECK_INTERVAL_SECS
}

/// Verify Ed25519 signature over raw UTF-8 `manifest.json` bytes using
/// `verify_strict`, then deserialize and validate `schema_version == 1`.
pub fn verify_manifest_signature(
    raw_bytes: &[u8],
    sig_b64: &str,
    pubkey_b64: &str,
) -> io::Result<Manifest> {
    let pub_decoded = BASE64.decode(pubkey_b64.trim()).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid base64 public key: {e}"),
        )
    })?;
    let pub_bytes: [u8; 32] =
        pub_decoded.try_into().map_err(|v: Vec<u8>| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Ed25519 public key must be 32 bytes, got {} bytes",
                    v.len()
                ),
            )
        })?;
    let verifying_key = VerifyingKey::from_bytes(&pub_bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid Ed25519 public key: {e}"),
        )
    })?;

    let sig_decoded = BASE64.decode(sig_b64.trim()).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid base64 signature: {e}"),
        )
    })?;
    let sig_bytes: [u8; 64] =
        sig_decoded.try_into().map_err(|v: Vec<u8>| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Ed25519 signature must be 64 bytes, got {} bytes",
                    v.len()
                ),
            )
        })?;
    let signature = Signature::from_bytes(&sig_bytes);

    verifying_key
        .verify_strict(raw_bytes, &signature)
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("manifest Ed25519 signature verification failed: {e}"),
            )
        })?;

    let manifest: Manifest =
        serde_json::from_slice(raw_bytes).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid manifest JSON: {e}"),
            )
        })?;
    if manifest.schema_version != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "unsupported manifest schema_version {}",
                manifest.schema_version
            ),
        ));
    }
    let _ = parse_semver(&manifest.version)?;
    Ok(manifest)
}

/// Parse a `SemVer` string (stripping an optional leading `v`).
pub fn parse_semver(raw: &str) -> io::Result<semver::Version> {
    let clean = raw.trim().trim_start_matches('v');
    semver::Version::parse(clean).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid SemVer `{raw}`: {e}"),
        )
    })
}

/// Compare two `SemVer` strings (`0.2.2-beta.1 < 0.2.2 < 0.2.3-beta.1`).
pub fn compare_semver(a: &str, b: &str) -> io::Result<Ordering> {
    Ok(parse_semver(a)?.cmp(&parse_semver(b)?))
}

/// Return `true` when `candidate_version` is strictly newer than
/// `current_version` under `SemVer` precedence.
pub fn is_newer_version(
    current_version: &str,
    candidate_version: &str,
) -> io::Result<bool> {
    Ok(
        compare_semver(candidate_version, current_version)?
            == Ordering::Greater,
    )
}

/// Return `true` if `raw` is a loopback `http://` URL (for local tests).
#[must_use]
pub fn is_loopback_http_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    matches!(
        parsed.host_str(),
        Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
    )
}

/// Validate that a download/check URL uses `https://` (or loopback `http://`
/// for local tests) and contains no whitespace or control characters.
pub fn validate_update_url(raw: &str) -> io::Result<url::Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "update URL must not be empty or contain whitespace/control chars",
        ));
    }
    let parsed = url::Url::parse(trimmed).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid update URL `{trimmed}`: {e}"),
        )
    })?;
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if is_loopback_http_url(trimmed) => Ok(parsed),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("insecure or unsupported update URL scheme `{other}`"),
        )),
    }
}

/// Validate a manifest asset `path` (`releases/...` without `..` or control
/// characters).
pub fn validate_asset_path(raw: &str) -> io::Result<&str> {
    let path = raw.trim();
    if !path.starts_with("releases/")
        || path.ends_with('/')
        || path.contains("..")
        || path.contains("//")
        || path.contains('\\')
        || !path.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-')
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid manifest asset path `{raw}`"),
        ));
    }
    Ok(path)
}

/// Validate a saved asset filename against path traversal and control chars.
pub fn validate_safe_filename(raw: &str) -> io::Result<&str> {
    let name = raw.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains("..")
        || name.contains('/')
        || name.contains('\\')
        || name.chars().any(char::is_control)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsafe asset filename `{raw}`"),
        ));
    }
    Ok(name)
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}
