# `r-updater`

Reusable, framework-agnostic, tri-platform (macOS / Linux / Windows) signed self-update engine for Rust desktop (Tauri, GPUI, iced, egui) and CLI applications.

## Key Properties

- **Opt-in Beta Semantics**: Like mobile OS beta updates, allowing beta (`include_beta = true` / `UpdateChannel::Beta`) evaluates both `stable` and `beta` and picks the highest SemVer (`0.3.0-beta.2 < 0.3.0 < 0.4.0-beta.1`), so beta testers automatically upgrade to newer stable releases.
- **Zero GUI Framework Coupling**: Pure synchronous Rust with `serde`-serializable DTOs (`UpdateCheckResult`, `Manifest`, `ApplyOutcome`, `InstallKind`), ready to return directly from Tauri `#[tauri::command]` handlers (via `tauri::async_runtime::spawn_blocking`), GPUI background executors, or CLI tools.
- **Cryptographic Integrity**: Strict Ed25519 manifest signature verification (`verify_strict` over raw bytes), HTTPS-only URL guards, streaming SHA-256 asset verification, and GitHub Releases fallback.
- **Tri-Platform Factory + Adapter**: macOS `.app` bundle (with `codesign` check + JXA privilege fallback), Linux AppImage / Tarball / distro package hints, and Windows Inno / MSI / Portable installers — plus an optional `UpdateLifecycleHook` for host daemon stop/restart.

## Quick Start (Tauri / Any Rust App)

```rust
use r_updater::{AppIdentity, Updater};

fn make_updater() -> Updater {
    let mut id = AppIdentity::simple(
        "acme",
        "https://updates.acme.dev",
        "<base64-ed25519-public-key>",
        "acme-org/acme",
    );
    id.macos_app_bundle = "Acme.app".to_owned();
    Updater::new(id, env!("CARGO_PKG_VERSION"))
}

// In a Tauri command:
// #[tauri::command]
// async fn check_updates(include_beta: bool) -> Result<r_updater::UpdateCheckResult, String> {
//     tauri::async_runtime::spawn_blocking(move || {
//         make_updater().check(include_beta, "en", "gui", None)
//     })
//     .await
//     .map_err(|e| e.to_string())?
//     .map_err(|e| e.to_string())
// }
```

Pairs directly with the reusable Cloudflare Worker factory in `infra/update-worker/src/core.mjs` (`createUpdateWorker(config)`).
