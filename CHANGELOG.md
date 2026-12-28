# Changelog

All notable changes to Ruum are documented in this file.

## [0.2.11] - 2026-12-28

### Features

- Add one-click **Empty Trash** across macOS, Linux, and Windows at the end of the local Explore navigation bar and on the post-cleanup summary screen after Trash-mode removals, with a confirmation dialog, background execution, live free-space refresh, and localized copy (`En` / `Zh` / `Ja` / `Ko`).
- Replace automatic background rescanning on the cleanup completion screen with an explicit **Return and Rescan (`Enter`)** action that triggers a fresh scan upon returning to Explore (including via the sidebar), and remove the redundant top-bar rescan icon button.

### Fixes

- Fix stale scan-cache and concurrency issues after file cleanups: immediately invalidate cached snapshots even when cleanup targets partially or fully fail, prevent older in-flight scans from overwriting post-cleanup state, avoid reusing stale trees when switching display metrics or widening roots, and accurately prune nested marks on symlinked paths (such as macOS `/var`).

## [0.2.11-beta.1] - 2026-12-19

### Improvements

- Trigger `ruum-site` Cloudflare Deploy Hook automatically after release publishing.

## [0.2.10] - 2026-12-16

### Features

- Add **ACP Agents** and expanded **Local CLI** AI providers in **Settings › AI** and `ruum config ai set` (including Claude Code, Codex, Gemini, Kimi, Qwen, Trae, WorkBuddy/CodeBuddy, OpenCode, Cursor, Copilot, Pi, and custom commands), with automatic local installation detection that surfaces only installed usable tools, plus configurable ACP session modes (`One-Shot` / `Persistent`).
- Add **Gemini** API protocol support alongside OpenAI and Anthropic in Direct API settings and `ruum config ai set --api-protocol gemini`, and add an optional standalone **Sync Ruum MCP** action for local ACP/CLI tools.

### Fixes

- Fix floating toast notifications and update banners overflowing horizontally or clipping close/action buttons when displaying long messages.
- Improve local CLI and ACP binary discovery in GUI launches (inheriting login-shell `PATH` and sibling tool paths) and harden connection testing and model discovery across local tools.

## [0.2.9] - 2026-12-11

### Features

- Clean developer and package-manager caches (`pnpm`, `uv`, `npm`, `pip`, `go`, and `bun`) using their native cleanup commands first—both in local Review/AI confirmations and generated remote SSH scripts—with inline command badges, Trash-mode confirmation prompts, accurate reclaimed-space accounting, and automatic fallback when a CLI is unavailable or fails.
- Add live three-state theme switching (**System** / **Light** / **Dark**) with instant hot-switching across the app, Settings, and CLI.
- Add inline Explore search/filter (`Cmd+F` / `Ctrl+F` with CJK IME support) and direct mouse-click controls across Explore actions, selection reveal, zoom reset, and help overlays.

### Fixes

- Protect tool-home directories (`PNPM_HOME`, `~/.cargo`, `~/.bun`) from accidental whole-directory deletion so only their safe cache subdirectories (`pnpm/store`, `.cargo/registry/{cache,src}`, `.cargo/git/{db,checkouts}`, `.bun/install/cache`) are suggested or removed, preventing `pnpm` and other toolchains from breaking during cleanup.
- Improve read-only `go/pkg/mod` fallback removal on Unix and keep Linux/Windows apps resident in the system tray when close-to-background is enabled, while syncing tray-triggered AI analysis progress with the main window.

## [0.2.8] - 2026-12-04

### Features

- Extract the tri-platform signed self-update engine into the reusable `r-updater` crate and update worker core with opt-in Beta semantics that automatically graduate Beta users to newer stable releases.
- Add optional, privacy-redacted Sentry telemetry routed through the `ruum-server` `/v1/sentry-tunnel` endpoint (disabled by default unless `RUUM_SENTRY_DSN` is provided, with mandatory path/credential scrubbing and noise filtering for cancelled/401/402 errors).

### Fixes

- Fix DirectApi AI analysis failing with `no valid JSON object found in AI output: {` by repairing unescaped Windows backslashes, handling partial/truncated JSON and `MaxTokens` finish reasons cleanly, surfacing flattened parse diagnostics, and avoiding redundant local tool loops when reusing an existing scan tree.

## [0.2.7] - 2026-12-03

### Fixes

- Fix duplicate OS keychain authorization prompts by pre-authorizing saved credentials once when the main window opens (keeping background and login-autostart launches silent) and coalescing concurrent credential access across AI, SSH, and background monitoring.
- Prevent duplicate AI analysis runs by disabling the Explore, Remote SSH, and system tray analysis triggers while an analysis is already in progress.
- Keep Ruum Cloud trial quota, model availability, and upgrade status up to date automatically after each AI analysis or entitlement change, and avoid falsely blocking analysis when cached trial or paid access is still available.

## [0.2.6] - 2026-12-02

### Features

- Align AI cleanup analysis with the Explore view's categories, reclaimable items, and Worth-a-Look highlights, prioritizing safe build caches, installer packages, and stale temporary files while preserving personal documents and source code.
- Reuse recent local disk scans during AI analysis to eliminate duplicate full-disk scans and speed up repeated runs.
- Improve AI streaming stability and surface diagnostic trace IDs when a Ruum Cloud stream ends unexpectedly.

### Fixes

- Fix AI analysis occasionally missing obvious cleanup candidates (such as installers in `Downloads` or nested build outputs) or proposing generic parent directories instead of targeted disposable artifacts.
- Fix custom Windows `.cmd`/`.bat` AI CLI commands failing when long analysis prompts exceed `cmd.exe`'s command-line length limit.

## [0.2.5] - 2026-11-27

### Features

- Add **Ruum Cloud** AI provider with QR-code sign-in, model selection, and guided setup.
- Add live AI analysis progress stages, cancellable analysis, and cached scan reuse for faster repeated inspections.
- Add a **Run in Terminal** action alongside **Copy Command** in the software update modal (with automatic clipboard fallback when no terminal emulator is found), and support Beta-channel Linux upgrade commands across Arch/Omarchy, Debian/Ubuntu, Fedora/RHEL, and tarball installs.

### Fixes

- Unify disk-space monitoring with General background and login-autostart settings, remove the redundant Watchdog enable/disable toggle, and show the active tray or foreground monitoring status on the Watchdog page.
- Fix model speed-test click propagation in AI settings and improve Windows long-path `node_modules` removal reliability.

## [0.2.5-beta.3] - 2026-11-27

### Features & Fixes

- **app,core,updater:** Add a **Run in Terminal** action alongside **Copy Command** in the update modal (with automatic clipboard fallback when no terminal emulator is found), powered by tri-platform `TerminalAdapter::launch_run_command` with AppImage env scrubbing and `0o700` self-cleaning launcher scripts.
- **core,updater:** Make Linux upgrade command generation and asset selection Beta-aware across Arch/Omarchy (`yay` on stable, `install.sh --channel beta` on beta), Debian/Ubuntu (`.deb` SHA-256 verified install), Fedora/RHEL (`.rpm` SHA-256 verified install), and non-writable `/usr/local` tarball installs.

## [0.2.5-beta.2] - 2026-11-26

### Changes

- Prepare release `0.2.5-beta.2`.

## [0.2.5-beta.1] - 2026-11-25

### Changes

- Prepare release `0.2.5-beta.1`.

## [0.2.4] - 2026-11-24

### Features

- **adk,core,app,cli:** Add reusable `ruum-adk` direct AI API crate (`OpenAI` & `Anthropic`/Claude protocols with pure `rustls`, custom `base_url` normalization, `/models` discovery, multi-turn `LlmAgent` tool loop, and sync `BlockingAdkClient`) alongside `AiBackendFactory` / `DirectApiAiAdapter` and an in-process 6-tool read-only local MCP bridge (`list_volumes`, `scan_directory`, `inspect_subtree`, `find_reclaimable`, `check_git_safety`, `plan_removal`).
- **app,cli,core:** Add `API` provider support in **Settings › AI** (`OpenAI` / `Claude` protocol selector, `Base URL`, masked `API Key` stored lazily in `ruum.ai` keychain, draft connection test / model listing / latency benchmark across `en`/`zh`/`ja`/`ko`) and extend `ruum config ai get/set` with `--provider api`, `--api-protocol`, `--api-base-url`, `--api-key`, `--api-key-stdin`, and redacted output.
- **app,core,watchdog:** Add native background mode (`ruum-gui --background`) and tri-platform login autostart (`SMAppService` / `LaunchAgents` on macOS, XDG `.desktop` on Linux, `HKCU\...\Run` on Windows), allowing the app to hide Dock/taskbar entries when windows close while keeping the system tray active.
- **app:** Add tri-platform system tray / menu-bar disk-space gauge (`TrayGaugeAdapter` with Retina capsule + menu-bar title on macOS, taskbar theme-adaptive icon on Windows, and dual-contrast badge + panel title on Linux).
- **app,core,watchdog:** Add AI failure desktop notifications, an in-app cleanup progress modal, expanded Docker cleanup adapters, and a redesigned Home layout.

### Fixes & Performance

- **xtask:** Extend macOS `hdiutil` retry backoff up to 31s to prevent transient `.dmg` creation locks during releases.
- **ci,release,xtask:** Slim `xtask` dependencies (`service` feature disabled), optimize dev/CI caching and glibc isolation for Linux portable builds, migrate macOS `x86_64` releases to `macos-15` cross-compilation with Rosetta 2 verification, omit `.wixpdb`, and parallelize R2 release uploads.

### Docs

- **readme:** Add sponsor links and GitHub `FUNDING.yml` across `en`/`zh`/`ja`/`ko` READMEs.

## [0.2.4-beta.3] - 2026-11-24

### Performance & CI

- **ci,release,xtask:** Slim `xtask`, fix CI cache eviction, add Windows release icon checks, migrate macOS `x86_64` releases to `macos-15` cross-compilation (`--target` in `cargo xtask bundle`), omit `.wixpdb`, and parallelize R2 uploads.

### Docs

- **readme:** Add sponsor links and GitHub `FUNDING.yml` across `en`/`zh`/`ja`/`ko` READMEs.

## [0.2.4-beta.2] - 2026-11-24

### Features

- **app,core,watchdog:** Add AI failure notifications, cleanup progress modal, native background mode (`--background`) with tri-platform login autostart, system tray / menu-bar disk-space gauge, Docker cleanup improvements, and Home layout overhaul.

## [0.2.4-beta.1] - 2026-11-23

### Features

- **adk,core:** Add reusable `ruum-adk` direct AI API crate (`OpenAI` & `Anthropic`/Claude protocols with pure `rustls`, custom `base_url` normalization, `/models` discovery, multi-turn `LlmAgent` tool loop, and sync `BlockingAdkClient`) alongside `AiBackendFactory` / `DirectApiAiAdapter` and an in-process 6-tool read-only local MCP bridge (`list_volumes`, `scan_directory`, `inspect_subtree`, `find_reclaimable`, `check_git_safety`, `plan_removal`).
- **app,cli,core:** Add `API` provider support in **Settings › AI** (`OpenAI` / `Claude` protocol selector, `Base URL`, masked `API Key` stored lazily in `ruum.ai` keychain, draft connection test / model listing / latency benchmark across `en`/`zh`/`ja`/`ko`) and extend `ruum config ai get/set` with `--provider api`, `--api-protocol`, `--api-base-url`, `--api-key`, `--api-key-stdin`, and redacted output.

### Fixes

- **xtask:** Extend macOS `hdiutil` retry backoff up to 31s to prevent transient `.dmg` creation locks during releases.

## [0.2.3] - 2026-11-20

### Features

- **app,core,cli:** Add non-intrusive update UX (rail entry, once-per-version toast, Changelog modal with on-demand download, tray/menu integration, and **Settings › Updates** with `Stable` / `Beta` channels across `en`/`zh`/`ja`/`ko`), Ed25519 + SHA256 verified updater, tri-platform desktop installers, and `ruum update [check]` / `ruum config update`.
- **release,infra:** Add Cloudflare Worker + private R2 edge distribution (`https://ruum-updates.jsonlee12138.com`), `install.sh` / `install.ps1` installers, signed manifests, and Linux AppImage `gh-releases-zsync` (`.AppImage.zsync`) support.

### Fixes

- **core,remote,updater:** Fall back to cached `~/.cache/ruum/ssh/*/ruum-scan` helpers when local builds omit the embedded Linux scanner pack, sync `ruum-scan-linux.pack` on Windows CLI updates, treat empty release channels (`204 No Content` / `manifest not found`) as up to date, localize update errors, and normalize AppImage `LD_LIBRARY_PATH` cleanup with pure `/` POSIX semantics across all hosts.

### Tooling & Docs

- **xtask,ci,docs:** Add `cargo xtask cross-lint` (`cargo-xwin` Windows MSVC cross-clippy) and `cargo xtask release-tag` (enforcing clean tree, `--locked`, lint, optional cross-lint, and passing `CI` before tagging), and sync `README` (`en`/`zh`/`ja`/`ko`) and `infra/update-worker/README.md`.

## [0.2.3-beta.3] - 2026-11-20

### Fixes

- **core,updater:** Normalize AppImage `LD_LIBRARY_PATH` and `$APPDIR/usr/lib` matching with pure `/` POSIX semantics instead of host `Path::join`, fixing Windows unit test failures and ensuring cross-host separator consistency.

### Tooling

- **xtask,ci:** Add `cargo xtask cross-lint` (`cargo-xwin` Windows MSVC cross-clippy over the full workspace) and `cargo xtask release-tag` (enforcing clean tree, `--locked`, lint, optional cross-lint, and passing GitHub Actions `CI` before tagging/pushing).

## [0.2.3-beta.2] - 2026-11-20

### Fixes

- **core,remote:** Fall back to cached `~/.cache/ruum/ssh/*/ruum-scan` helpers when local builds omit the embedded Linux scanner pack, surface clearer missing-scanner diagnostics, and sync `ruum-scan-linux.pack` alongside Windows CLI updates.
- **core,worker,app:** Treat empty release channels (`204 No Content` / `manifest not found`) as up to date instead of an error, and translate update errors into localized user-friendly messages across `en`/`zh`/`ja`/`ko`.
- **app:** Simplify **Settings › Updates** copy by removing internal protocol/crypto jargon and the technical privacy note card.

### Packaging & Docs

- **release:** Embed `gh-releases-zsync` update metadata in Linux AppImages (`appimagetool -u`) and publish `.AppImage.zsync` alongside `.AppImage` while keeping built-in in-app updates intact (with clean relaunch env handling).
- **docs:** Sync `README` guides (`en`/`zh`/`ja`/`ko`) and `infra/update-worker/README.md` for tri-platform scanner packs, AppImage `zsync`, and empty-channel behavior.

## [0.2.3-beta.1] - 2026-11-20

### Features

- **app:** Add non-intrusive three-tier update UX (left icon-rail update entry, once-per-version floating toast, structured Changelog modal with on-demand download & background hide, system tray / macOS menu integration, and **Settings › Updates** with `Stable` / `Beta` channels across `en`/`zh`/`ja`/`ko`).
- **core,cli:** Add Ed25519 + SHA256 verified update engine with tri-platform desktop installers (`macOS` `.app`, `Windows` Inno/MSI, `Linux` AppImage/tarball), GitHub Releases fallback, SQLite `update_settings`, and `ruum update [check]` / `ruum config update`.
- **release,infra:** Add Cloudflare Worker + private R2 edge distribution (`https://ruum-updates.jsonlee12138.com`) with one-line `install.sh [--cli-only]` / `install.ps1` installers and signed `manifest.json` generation in `release.yml`.

## [0.2.2] - 2026-11-20

### Fixes

- **core,watchdog:** Retry SQLite reads and writes on `SQLITE_BUSY` and promote `0.2.2-beta.1` fixes to stable.
- **core,remote:** Wrap SSH commands in single-line `/bin/sh -c` and unify `/bin/sh -s`.

## [0.2.2-beta.1] - 2026-11-19

### Fixes

- **core,watchdog:** Retry SQLite reads and writes on `SQLITE_BUSY`.
- **core,remote:** Wrap SSH commands in single-line `/bin/sh -c` and unify `/bin/sh -s`.

## [0.2.1] - 2026-11-19

### Features

- **app,core:** Add Docker usage views, client-side window chrome, and shared keychain cache.

### Fixes

- **app:** Wrap Explore top bar on narrow windows across all locales.
- **core,watchdog:** Harden Docker idle timeout and watchdog Windows file retries.
- **packaging,ci:** Bundle AppImage shared libraries, PNG `.DirIcon`, AppData metadata, and canonical naming.

### Improvements

- **readme:** Align localized AppImage filename examples across `en`/`zh`/`ja`/`ko` docs.

## [0.2.1-beta.1] - 2026-11-19

### Features

- **app,core:** Add Docker usage views, client-side window chrome, and shared keychain cache.

### Fixes

- **app:** Wrap Explore top bar on narrow windows across all locales.
- **core,watchdog:** Harden Docker idle timeout and watchdog Windows file retries.

### Improvements

- **rules:** Add CI/release and cross-platform engineering guardrails.

## [0.2.0] - 2026-11-18

### Features

- Add standalone `ruum` CLI, `ruum-watchdog` crate, SQLite storage, and multi-webhook notification support.

### Fixes

- **scan,core:** Guard scan deadline loops against spurious wakeups and resolve Windows clippy lints.
- **ci,bundle:** Fix Windows `cli_e2e` lints and retry transient macOS `hdiutil` locks.
- **core,release:** Use pure-Rust `secret-service` on Linux and fix Windows lint/E2E tests.

## [0.1.0] - 2026-11-17

### Features

- **packaging,ci:** Add tri-platform installers, Homebrew Cask template, and release workflow.
- **core,app:** Add tri-platform watchdog service, CLI installer, clickable native system notifications, and updated app icon/tray menu.

### Fixes

- **core,app:** Support safe tri-platform trash cleanup via `TrashAdapter` and resolve Linux/Windows clippy and timeout pipe hangs.
- **settings:** Isolate model list scroll from outer settings page.
- **release,xtask:** Pin WiX 5.0.2 with `DOTNET_ROLL_FORWARD`, harden Inno Setup >= 6.3 detection, and fix Linux `nfpm` staging.

### Improvements

- **docs:** Rewrite tutorial README and add localized `zh`/`ja`/`ko` guides.

## [0.1.1] - 2026-11-16

### Features

- **app,core:** Rename project to `ruum`, add headless `ruum mcp` stdio server, OS-native permanent deletion auth, watchdog daemon, navigation icon rail, settings pages, multi-language localization (`en`/`zh`/`ja`/`ko`), system tray menu, and 60% initial window sizing.
