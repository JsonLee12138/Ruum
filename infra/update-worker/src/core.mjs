const VALID_CHANNELS = new Set(["stable", "beta"]);
const SAFE_FIELD_RE = /^[A-Za-z0-9._+-]{1,64}$/;
const SAFE_COUNTRY_RE = /^[A-Za-z]{2,3}$/;
const SAFE_DOWNLOAD_PATH_RE = /^releases\/[A-Za-z0-9._\/-]+$/;
const SAFE_ORIGIN_RE = /^https?:\/\/[A-Za-z0-9.:-]+$/;
const SEMVER_RE =
  /^v?(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$/;

export const DEFAULT_WORKER_CONFIG = {
  appName: "ruum",
  displayName: "Ruum",
  serviceName: "ruum-update-worker",
  defaultBaseUrl: "https://ruum-updates.jsonlee12138.com",
  defaultGithubRepo: "JsonLee12138/Ruum",
  headerPrefix: "X-Ruum",
  envPrefix: "RUUM",
  cacheHost: "cache.ruum.internal",
  bucketBinding: "RELEASES_BUCKET",
  macosAppBundle: "ruum.app",
  cliBin: "ruum",
  guiBin: "ruum-gui",
  macosResources: ["ruum-scan-linux.pack"],
  windowsExtraFiles: ["ruum-scan-linux.pack"],
  windowsInstallSubdir: "ruum",
};

export function normalizeWorkerConfig(overrides = {}) {
  const appName = (overrides.appName ?? DEFAULT_WORKER_CONFIG.appName).trim();
  const envPrefix = (
    overrides.envPrefix ?? appName.toUpperCase().replace(/[^A-Z0-9]+/g, "_")
  ).trim();
  const headerPrefix = (
    overrides.headerPrefix ??
    `X-${appName.charAt(0).toUpperCase()}${appName.slice(1)}`
  ).trim();
  return {
    ...DEFAULT_WORKER_CONFIG,
    serviceName: `${appName}-update-worker`,
    cacheHost: `cache.${appName.toLowerCase()}.internal`,
    macosAppBundle: `${appName}.app`,
    cliBin: appName,
    guiBin: `${appName}-gui`,
    windowsInstallSubdir: appName,
    macosResources: [],
    windowsExtraFiles: [],
    ...overrides,
    appName,
    envPrefix,
    headerPrefix,
  };
}

/**
 * Parse a SemVer 2.0.0 version string (optional leading `v`).
 * Returns `null` if invalid.
 */
export function parseSemver(raw) {
  if (typeof raw !== "string") return null;
  const match = SEMVER_RE.exec(raw.trim());
  if (!match) return null;
  const major = Number(match[1]);
  const minor = Number(match[2]);
  const patch = Number(match[3]);
  if (
    !Number.isSafeInteger(major) ||
    !Number.isSafeInteger(minor) ||
    !Number.isSafeInteger(patch)
  ) {
    return null;
  }
  const prerelease = match[4] ? match[4].split(".") : [];
  for (const id of prerelease) {
    if (/^0\d+$/.test(id)) return null;
  }
  return { major, minor, patch, prerelease };
}

/**
 * Compare two SemVer 2.0.0 strings matching Rust `semver::Version` precedence:
 * returns `-1` if `a < b`, `0` if equal, `1` if `a > b`, or `null` if either
 * input is not a valid SemVer string.
 *
 * Prerelease builds always sort below the corresponding stable release
 * (`0.3.0-beta.2 < 0.3.0`), and numeric prerelease identifiers compare
 * numerically (`0.3.0-beta.2 < 0.3.0-beta.10`).
 */
export function compareSemver(aRaw, bRaw) {
  const a = typeof aRaw === "string" ? parseSemver(aRaw) : aRaw;
  const b = typeof bRaw === "string" ? parseSemver(bRaw) : bRaw;
  if (!a || !b) return null;

  if (a.major !== b.major) return a.major > b.major ? 1 : -1;
  if (a.minor !== b.minor) return a.minor > b.minor ? 1 : -1;
  if (a.patch !== b.patch) return a.patch > b.patch ? 1 : -1;

  const aPre = a.prerelease;
  const bPre = b.prerelease;
  if (aPre.length === 0 && bPre.length === 0) return 0;
  if (aPre.length === 0) return 1;
  if (bPre.length === 0) return -1;

  const len = Math.min(aPre.length, bPre.length);
  for (let i = 0; i < len; i++) {
    const ai = aPre[i];
    const bi = bPre[i];
    if (ai === bi) continue;
    const aNum = /^\d+$/.test(ai);
    const bNum = /^\d+$/.test(bi);
    if (aNum && bNum) {
      const av = BigInt(ai);
      const bv = BigInt(bi);
      if (av !== bv) return av > bv ? 1 : -1;
      continue;
    }
    if (aNum !== bNum) {
      // SemVer 2.0.0 §11.4.3: numeric identifiers always have lower precedence
      // than non-numeric identifiers.
      return aNum ? -1 : 1;
    }
    return ai > bi ? 1 : -1;
  }

  if (aPre.length === bPre.length) return 0;
  return aPre.length > bPre.length ? 1 : -1;
}

export function sanitizeField(value, maxLen = 64) {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  if (!trimmed || trimmed.length > maxLen) return null;
  if (
    trimmed.includes("..") ||
    trimmed.includes("/") ||
    trimmed.includes("\\")
  ) {
    return null;
  }
  if (!SAFE_FIELD_RE.test(trimmed)) return null;
  return trimmed;
}

export function sanitizeCountry(request) {
  const raw = request?.cf?.country;
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim().toUpperCase();
  return SAFE_COUNTRY_RE.test(trimmed) ? trimmed : null;
}

export function validateDownloadPath(rawSegment) {
  if (!rawSegment) return null;
  let decoded;
  try {
    decoded = decodeURIComponent(rawSegment);
  } catch {
    return null;
  }
  if (
    !decoded ||
    decoded.includes("..") ||
    decoded.includes("//") ||
    decoded.endsWith("/") ||
    !SAFE_DOWNLOAD_PATH_RE.test(decoded)
  ) {
    return null;
  }
  return decoded;
}

function jsonResponse(payload, status = 200) {
  return new Response(JSON.stringify(payload), {
    status,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Cache-Control": "no-store",
    },
  });
}

function logEvent(record) {
  console.log(JSON.stringify(record));
}

function guessContentType(filename) {
  if (filename.endsWith(".json")) return "application/json; charset=utf-8";
  if (filename.endsWith(".sig") || filename.endsWith(".sha256")) {
    return "text/plain; charset=utf-8";
  }
  return "application/octet-stream";
}

function safeOrigin(url, env, config) {
  if (SAFE_ORIGIN_RE.test(url.origin)) return url.origin;
  const fallback =
    typeof env?.PUBLIC_BASE_URL === "string"
      ? env.PUBLIC_BASE_URL.trim().replace(/\/+$/, "")
      : "";
  return SAFE_ORIGIN_RE.test(fallback) ? fallback : config.defaultBaseUrl;
}

function safeGithubRepo(env, config) {
  const raw =
    typeof env?.GITHUB_REPO === "string" ? env.GITHUB_REPO.trim() : "";
  return /^[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+$/.test(raw)
    ? raw
    : config.defaultGithubRepo;
}

function parseIncludeBetaQuery(url) {
  const includeBetaRaw = url.searchParams.get("include_beta");
  if (includeBetaRaw !== null) {
    const normalized = includeBetaRaw.trim().toLowerCase();
    if (["1", "true", "yes", "on"].includes(normalized)) {
      return { valid: true, channel: "beta", includeBeta: true };
    }
    if (["0", "false", "no", "off"].includes(normalized)) {
      return { valid: true, channel: "stable", includeBeta: false };
    }
    return { valid: false, channel: null, includeBeta: false };
  }
  const rawChannel = url.searchParams.get("channel") ?? "stable";
  if (!VALID_CHANNELS.has(rawChannel)) {
    return { valid: false, channel: null, includeBeta: false };
  }
  return {
    valid: true,
    channel: rawChannel,
    includeBeta: rawChannel === "beta",
  };
}

export function renderInstallSh(
  origin,
  githubRepo,
  rawConfig = DEFAULT_WORKER_CONFIG
) {
  const cfg = normalizeWorkerConfig(rawConfig);
  const app = cfg.appName;
  const display = cfg.displayName;
  const envPrefix = cfg.envPrefix;
  const appBundle = cfg.macosAppBundle;
  const cliBin = cfg.cliBin;
  const guiBin = cfg.guiBin;
  const macosResInstall = (cfg.macosResources ?? [])
    .map(
      (res) => `    if [ -f "\$APP_PARENT/${appBundle}/Contents/Resources/${res}" ]; then
      install -m 644 "\$APP_PARENT/${appBundle}/Contents/Resources/${res}" "\$BINDIR/${res}"
    fi`
    )
    .join("\n");
  const macosResNote =
    (cfg.macosResources ?? []).length > 0
      ? " (and bundled helper resources on macOS)"
      : "";

  return `#!/bin/sh
# ${display} installer (macOS / Linux)
# Supports: --cli-only, --version <V>, --channel <stable|beta>, --include-beta, --prefix <DIR>, --yes
set -eu

BASE_URL="\${${envPrefix}_UPDATE_BASE_URL:-${origin}}"
GITHUB_REPO="${githubRepo}"
CHANNEL="stable"
REQ_VERSION=""
PREFIX="\${${envPrefix}_INSTALL_DIR:-\$HOME/.local}"
CLI_ONLY=0
YES=0

usage() {
  cat <<'EOF'
Usage: install.sh [OPTIONS]
  --cli-only              Install only the headless ${cliBin} CLI${macosResNote}
  --version <V>           Install a specific version (e.g. 0.2.2)
  --channel <stable|beta> Release policy: stable (default) or beta (allow beta + newer stable)
  --include-beta          Allow pre-release beta builds in addition to newer stable releases
  --prefix <DIR>          Install prefix (default: \$HOME/.local, or ${envPrefix}_INSTALL_DIR)
  --yes, -y               Non-interactive mode
  -h, --help              Show this help message
EOF
}

while [ "\$#" -gt 0 ]; do
  case "\$1" in
    --cli-only)
      CLI_ONLY=1
      shift
      ;;
    --version)
      [ "\$#" -ge 2 ] || { echo "error: --version requires a value" >&2; exit 2; }
      REQ_VERSION="\$2"
      shift 2
      ;;
    --version=*)
      REQ_VERSION="\${1#*=}"
      shift
      ;;
    --channel)
      [ "\$#" -ge 2 ] || { echo "error: --channel requires a value" >&2; exit 2; }
      CHANNEL="\$2"
      shift 2
      ;;
    --channel=*)
      CHANNEL="\${1#*=}"
      shift
      ;;
    --include-beta)
      CHANNEL="beta"
      shift
      ;;
    --prefix)
      [ "\$#" -ge 2 ] || { echo "error: --prefix requires a value" >&2; exit 2; }
      PREFIX="\$2"
      shift 2
      ;;
    --prefix=*)
      PREFIX="\${1#*=}"
      shift
      ;;
    --yes|-y)
      YES=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: \$1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

case "\$CHANNEL" in
  stable|beta) ;;
  *)
    echo "error: invalid channel '\$CHANNEL' (expected stable or beta)" >&2
    exit 2
    ;;
esac

UNAME_S=\$(uname -s)
case "\$UNAME_S" in
  Linux)  OS="linux"; PKG="tarball" ;;
  Darwin) OS="macos"; PKG="app_zip" ;;
  *)
    echo "error: unsupported OS '\$UNAME_S' (use install.ps1 on Windows)" >&2
    exit 1
    ;;
esac

UNAME_M=\$(uname -m)
case "\$UNAME_M" in
  x86_64|amd64)  ARCH="x86_64" ;;
  arm64|aarch64) ARCH="aarch64" ;;
  *)
    echo "error: unsupported architecture '\$UNAME_M'" >&2
    exit 1
    ;;
esac

if [ "\$OS" = "macos" ]; then
  ASSET_KEY="macos-\${ARCH}-app_zip"
else
  ASSET_KEY="linux-\${ARCH}-tarball"
fi

BINDIR="\$PREFIX/bin"
BASE_URL="\${BASE_URL%/}"

fetch_text() {
  url="\$1"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "\$url"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO- "\$url"
  else
    echo "error: curl or wget is required" >&2
    return 1
  fi
}

download_file() {
  url="\$1"
  dest="\$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL -o "\$dest" "\$url"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "\$dest" "\$url"
  else
    echo "error: curl or wget is required" >&2
    return 1
  fi
}

sha256_of() {
  file="\$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "\$file" | awk '{print tolower(\$1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "\$file" | awk '{print tolower(\$1)}'
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 "\$file" | awk '{print tolower(\$NF)}'
  else
    echo "error: sha256sum, shasum, or openssl is required to verify download" >&2
    return 1
  fi
}

# Pure POSIX awk JSON extractor so minimal containers without jq/python3 work.
extract_json_field() {
  awk -v target="\$1" -v field="\$2" '
  BEGIN {
    raw = ""
  }
  {
    raw = raw " " \$0
  }
  END {
    n = length(raw)
    i = 1
    depth = 0
    in_assets = 0
    in_target = 0
    expect_val = 0
    cur_key = ""
    result = ""

    while (i <= n) {
      ch = substr(raw, i, 1)
      if (ch == " " || ch == "\\t" || ch == "\\r" || ch == "\\n") {
        i++
        continue
      }
      if (ch == "{") {
        depth++
        if (expect_val && depth == 2 && cur_key == "assets") {
          in_assets = 1
        } else if (expect_val && in_assets && depth == 3 && cur_key == target) {
          in_target = 1
        }
        expect_val = 0
        i++
        continue
      }
      if (ch == "}") {
        if (in_target && depth == 3) in_target = 0
        if (in_assets && depth == 2) in_assets = 0
        depth--
        expect_val = 0
        i++
        continue
      }
      if (ch == ":") {
        expect_val = 1
        i++
        continue
      }
      if (ch == ",") {
        expect_val = 0
        i++
        continue
      }
      if (ch == "\\"") {
        i++
        str = ""
        while (i <= n) {
          c = substr(raw, i, 1)
          if (c == "\\\\") {
            i++
            if (i <= n) {
              str = str substr(raw, i, 1)
            }
            i++
            continue
          }
          if (c == "\\"") {
            i++
            break
          }
          str = str c
          i++
        }
        if (expect_val) {
          if (target == "" && depth == 1 && cur_key == field) {
            result = str
          } else if (target != "" && in_target && depth == 3 && cur_key == field) {
            result = str
          }
          expect_val = 0
        } else {
          cur_key = str
        }
        continue
      }
      expect_val = 0
      i++
    }
    printf "%s", result
  }'
}

TMPDIR_INSTALL=\$(mktemp -d 2>/dev/null || mktemp -d -t ${app}-install)
trap 'rm -rf "\$TMPDIR_INSTALL"' EXIT INT TERM

CHECK_URL="\${BASE_URL}/v1/check?channel=\${CHANNEL}&os=\${OS}&arch=\${ARCH}&pkg=\${PKG}&ver=\${REQ_VERSION}&entry=install_sh"
MANIFEST_JSON=\$(fetch_text "\$CHECK_URL") || {
  echo "error: failed to fetch release metadata from \$CHECK_URL" >&2
  exit 1
}

CLEAN_REQ_VER=\${REQ_VERSION#v}
if [ -z "\$MANIFEST_JSON" ] && [ -z "\$CLEAN_REQ_VER" ]; then
  echo "error: no release published yet for channel '\$CHANNEL'" >&2
  exit 1
fi

MANIFEST_VERSION=\$(printf '%s' "\$MANIFEST_JSON" | extract_json_field "" "version")
ASSET_PATH=\$(printf '%s' "\$MANIFEST_JSON" | extract_json_field "\$ASSET_KEY" "path")
FALLBACK_URL=\$(printf '%s' "\$MANIFEST_JSON" | extract_json_field "\$ASSET_KEY" "fallback_url")
EXPECTED_SHA256=\$(printf '%s' "\$MANIFEST_JSON" | extract_json_field "\$ASSET_KEY" "sha256" | tr 'A-F' 'a-f')
ASSET_FILENAME=\$(printf '%s' "\$MANIFEST_JSON" | extract_json_field "\$ASSET_KEY" "filename")

if [ -n "\$CLEAN_REQ_VER" ] && [ "\$CLEAN_REQ_VER" != "\$MANIFEST_VERSION" ]; then
  TARGET_VERSION="\$CLEAN_REQ_VER"
  if [ "\$OS" = "macos" ]; then
    ASSET_FILENAME="${app}-\${TARGET_VERSION}-\${ARCH}-macos.zip"
  else
    ASSET_FILENAME="${app}-\${TARGET_VERSION}-\${ARCH}-linux.tar.gz"
  fi
  ASSET_PATH="releases/v\${TARGET_VERSION}/\${ASSET_FILENAME}"
  FALLBACK_URL="https://github.com/\${GITHUB_REPO}/releases/download/v\${TARGET_VERSION}/\${ASSET_FILENAME}"
  SHA_TEXT=\$(fetch_text "\${BASE_URL}/v1/download/\${ASSET_PATH}.sha256" 2>/dev/null || fetch_text "\${FALLBACK_URL}.sha256" 2>/dev/null || true)
  EXPECTED_SHA256=\$(printf '%s' "\$SHA_TEXT" | awk 'NR==1 {print tolower(\$1)}')
else
  TARGET_VERSION="\$MANIFEST_VERSION"
fi

if [ -z "\$ASSET_PATH" ] || [ -z "\$EXPECTED_SHA256" ]; then
  echo "error: release asset '\$ASSET_KEY' not found in manifest" >&2
  exit 1
fi

PRIMARY_URL="\${BASE_URL}/v1/download/\${ASSET_PATH}"
ARCHIVE_NAME=\${ASSET_FILENAME:-\$(basename "\$ASSET_PATH")}
ARCHIVE_FILE="\$TMPDIR_INSTALL/\$ARCHIVE_NAME"

echo "Downloading ${app} \${TARGET_VERSION} (\${OS}/\${ARCH})..."
if ! download_file "\$PRIMARY_URL" "\$ARCHIVE_FILE"; then
  if [ -n "\$FALLBACK_URL" ]; then
    echo "Primary download failed, falling back to GitHub Releases..."
    download_file "\$FALLBACK_URL" "\$ARCHIVE_FILE"
  else
    echo "error: download failed from \$PRIMARY_URL" >&2
    exit 1
  fi
fi

ACTUAL_SHA256=\$(sha256_of "\$ARCHIVE_FILE")
if [ "\$ACTUAL_SHA256" != "\$EXPECTED_SHA256" ]; then
  echo "error: sha256 mismatch for \$ARCHIVE_NAME (expected \$EXPECTED_SHA256, got \$ACTUAL_SHA256)" >&2
  exit 1
fi

EXTRACT_DIR="\$TMPDIR_INSTALL/extract"
mkdir -p "\$EXTRACT_DIR"

if [ "\$OS" = "macos" ]; then
  if command -v ditto >/dev/null 2>&1; then
    ditto -xk "\$ARCHIVE_FILE" "\$EXTRACT_DIR"
  else
    unzip -q "\$ARCHIVE_FILE" -d "\$EXTRACT_DIR"
  fi
  APP_SRC=\$(find "\$EXTRACT_DIR" -maxdepth 2 -type d -name "${appBundle}" | head -n 1)
  if [ -z "\$APP_SRC" ] || [ ! -f "\$APP_SRC/Contents/MacOS/${cliBin}" ]; then
    echo "error: invalid macOS archive layout (${appBundle} missing)" >&2
    exit 1
  fi

  if [ "\$CLI_ONLY" -eq 1 ]; then
    APP_PARENT=\$(dirname "\$APP_SRC")
    mkdir -p "\$BINDIR"
    install -m 755 "\$APP_PARENT/${appBundle}/Contents/MacOS/${cliBin}" "\$BINDIR/${cliBin}"
${macosResInstall}
    echo "Installed headless ${cliBin} CLI to \$BINDIR/${cliBin}"
  else
    APPS_DIR="\${${envPrefix}_APPS_DIR:-\$HOME/Applications}"
    mkdir -p "\$APPS_DIR" "\$BINDIR"
    DEST_APP="\$APPS_DIR/${appBundle}"
    BACKUP_APP="\$APPS_DIR/${appBundle}.bak"
    rm -rf "\$BACKUP_APP"
    if [ -d "\$DEST_APP" ]; then
      mv "\$DEST_APP" "\$BACKUP_APP"
    fi
    if ditto "\$APP_SRC" "\$DEST_APP" 2>/dev/null || cp -R "\$APP_SRC" "\$DEST_APP"; then
      rm -rf "\$BACKUP_APP"
    else
      rm -rf "\$DEST_APP"
      if [ -d "\$BACKUP_APP" ]; then
        mv "\$BACKUP_APP" "\$DEST_APP"
      fi
      echo "error: failed to install ${appBundle} into \$APPS_DIR" >&2
      exit 1
    fi
    ln -sf "\$APPS_DIR/${appBundle}/Contents/MacOS/${cliBin}" "\$BINDIR/${cliBin}"
    echo "Installed ${app} \${TARGET_VERSION} to \$DEST_APP and linked \$BINDIR/${cliBin}"
  fi
else
  tar -xzf "\$ARCHIVE_FILE" -C "\$EXTRACT_DIR"
  BIN_SRC=\$(find "\$EXTRACT_DIR" -maxdepth 2 -type f -name "${cliBin}" | head -n 1)
  if [ -z "\$BIN_SRC" ]; then
    echo "error: invalid Linux archive layout (${cliBin} binary missing)" >&2
    exit 1
  fi
  SRC_DIR=\$(dirname "\$BIN_SRC")

  if [ "\$CLI_ONLY" -eq 1 ]; then
    mkdir -p "\$BINDIR"
    install -m 755 "\$SRC_DIR/${cliBin}" "\$BINDIR/${cliBin}"
    echo "Installed headless ${cliBin} CLI to \$BINDIR/${cliBin}"
  elif [ -f "\$SRC_DIR/install.sh" ]; then
    PREFIX="\$PREFIX" BINDIR="\$BINDIR" sh "\$SRC_DIR/install.sh"
  else
    mkdir -p "\$BINDIR"
    install -m 755 "\$SRC_DIR/${cliBin}" "\$BINDIR/${cliBin}"
    if [ -f "\$SRC_DIR/${guiBin}" ]; then
      install -m 755 "\$SRC_DIR/${guiBin}" "\$BINDIR/${guiBin}"
    fi
    echo "Installed ${app} \${TARGET_VERSION} to \$BINDIR"
  fi
fi

case ":\${PATH:-}:" in
  *:"\$BINDIR":*) ;;
  *)
    echo "Note: add \$BINDIR to PATH, e.g.: export PATH=\\"\$BINDIR:\\\$PATH\\""
    ;;
esac

if [ "\$YES" -eq 1 ]; then
  true
fi
`;
}

export function renderInstallPs1(
  origin,
  githubRepo,
  rawConfig = DEFAULT_WORKER_CONFIG
) {
  const cfg = normalizeWorkerConfig(rawConfig);
  const app = cfg.appName;
  const display = cfg.displayName;
  const envPrefix = cfg.envPrefix;
  const cliExe = `${cfg.cliBin}.exe`;
  const guiExe = `${cfg.guiBin}.exe`;
  const subdir = cfg.windowsInstallSubdir;
  const copyFiles = [cliExe];
  if (guiExe !== cliExe) copyFiles.push(guiExe);
  for (const extra of cfg.windowsExtraFiles ?? []) {
    if (!copyFiles.includes(extra)) copyFiles.push(extra);
  }
  const copyListPs = copyFiles.map((f) => `"${f}"`).join(", ");

  return `# ${display} installer for Windows (PowerShell)
# Usage: install.ps1 [-Channel stable|beta] [-IncludeBeta] [-Version <V>] [-InstallDir <DIR>]
param(
  [string]$Channel = $(if ($env:${envPrefix}_CHANNEL) { $env:${envPrefix}_CHANNEL } else { "stable" }),
  [switch]$IncludeBeta,
  [string]$Version = $(if ($env:${envPrefix}_VERSION) { $env:${envPrefix}_VERSION } else { "" }),
  [string]$InstallDir = $(if ($env:${envPrefix}_INSTALL_DIR) { $env:${envPrefix}_INSTALL_DIR } else { "" })
)

$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 -bor [Net.ServicePointManager]::SecurityProtocol

if ($IncludeBeta) {
  $Channel = "beta"
}

if ($Channel -notin @("stable", "beta")) {
  throw "Invalid channel '$Channel'. Expected 'stable' or 'beta'."
}

$BaseUrl = if ($env:${envPrefix}_UPDATE_BASE_URL) {
  $env:${envPrefix}_UPDATE_BASE_URL.TrimEnd("/")
} else {
  "${origin}"
}
$GithubRepo = "${githubRepo}"

$Arch = $null
try {
  $osArch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
  if ($osArch -eq "Arm64") { $Arch = "aarch64" }
  elseif ($osArch -eq "X64") { $Arch = "x86_64" }
} catch {}
if (-not $Arch) {
  $procArch = ($env:PROCESSOR_ARCHITECTURE + "").ToUpperInvariant()
  if ($procArch -eq "ARM64") { $Arch = "aarch64" }
  elseif ($procArch -eq "AMD64") { $Arch = "x86_64" }
  else { throw "Unsupported Windows architecture: $procArch" }
}

$TargetDir = if (-not [string]::IsNullOrWhiteSpace($InstallDir)) {
  $InstallDir
} else {
  if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
    throw "LOCALAPPDATA is not set; specify -InstallDir"
  }
  Join-Path $env:LOCALAPPDATA "Programs\\${subdir}\\bin"
}

$CheckUrl = "$BaseUrl/v1/check?channel=$Channel&os=windows&arch=$Arch&pkg=portable_zip&ver=$Version&entry=install_ps1"
$Manifest = Invoke-RestMethod -Uri $CheckUrl -UseBasicParsing
$AssetKey = "windows-$Arch-portable_zip"

$CleanReqVer = $Version.TrimStart("v")
if (-not $Manifest -or [string]::IsNullOrWhiteSpace([string]$Manifest)) {
  if ([string]::IsNullOrWhiteSpace($CleanReqVer)) {
    throw "no release published yet for channel '$Channel'"
  }
  $Manifest = [pscustomobject]@{ version = ""; assets = [pscustomobject]@{} }
}
$TargetVersion = $Manifest.version
$AssetPath = $null
$FallbackUrl = $null
$ExpectedSha256 = $null

if (-not [string]::IsNullOrWhiteSpace($CleanReqVer) -and ($CleanReqVer -ne $Manifest.version)) {
  $TargetVersion = $CleanReqVer
  $ZipName = "${app}-$TargetVersion-$Arch-windows.zip"
  $AssetPath = "releases/v$TargetVersion/$ZipName"
  $FallbackUrl = "https://github.com/$GithubRepo/releases/download/v$TargetVersion/$ZipName"
  try {
    $shaRaw = Invoke-RestMethod -Uri "$BaseUrl/v1/download/$AssetPath.sha256" -UseBasicParsing
  } catch {
    $shaRaw = Invoke-RestMethod -Uri "$FallbackUrl.sha256" -UseBasicParsing
  }
  $ExpectedSha256 = (($shaRaw -split "\\s+")[0]).Trim().ToLowerInvariant()
} else {
  $Asset = $Manifest.assets.$AssetKey
  if (-not $Asset) {
    throw "Release asset '$AssetKey' not found in manifest."
  }
  $AssetPath = $Asset.path
  $FallbackUrl = $Asset.fallback_url
  $ExpectedSha256 = ([string]$Asset.sha256).Trim().ToLowerInvariant()
}

if ([string]::IsNullOrWhiteSpace($AssetPath) -or [string]::IsNullOrWhiteSpace($ExpectedSha256)) {
  throw "Missing asset path or sha256 for '$AssetKey'."
}

$TempRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("${app}-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $TempRoot | Out-Null

try {
  $ZipPath = Join-Path $TempRoot "${app}.zip"
  $PrimaryUrl = "$BaseUrl/v1/download/$AssetPath"
  Write-Host "Downloading ${app} $TargetVersion (windows/$Arch)..."
  try {
    Invoke-WebRequest -Uri $PrimaryUrl -OutFile $ZipPath -UseBasicParsing
  } catch {
    if (-not [string]::IsNullOrWhiteSpace($FallbackUrl)) {
      Write-Host "Primary download failed, falling back to GitHub Releases..."
      Invoke-WebRequest -Uri $FallbackUrl -OutFile $ZipPath -UseBasicParsing
    } else {
      throw
    }
  }

  $ActualSha256 = (Get-FileHash -LiteralPath $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
  if ($ActualSha256 -ne $ExpectedSha256) {
    throw "SHA256 mismatch (expected $ExpectedSha256, got $ActualSha256)."
  }

  $ExtractDir = Join-Path $TempRoot "extract"
  Expand-Archive -LiteralPath $ZipPath -DestinationPath $ExtractDir -Force

  # Release archives wrap files inside ${app}-$VERSION-$ARCH-windows/ subdirectory.
  $MainExe = Get-ChildItem -Path $ExtractDir -Filter "${cliExe}" -Recurse -File | Select-Object -First 1
  if (-not $MainExe) {
    throw "Invalid archive layout: ${cliExe} not found."
  }
  $SourceDir = $MainExe.DirectoryName

  New-Item -ItemType Directory -Force -Path $TargetDir | Out-Null
  foreach ($FileName in @(${copyListPs})) {
    $SrcFile = Join-Path $SourceDir $FileName
    if (Test-Path -LiteralPath $SrcFile -PathType Leaf) {
      Copy-Item -LiteralPath $SrcFile -Destination (Join-Path $TargetDir $FileName) -Force
    }
  }

  $NormTarget = $TargetDir.Replace("/", "\\").TrimEnd("\\")
  $CurrentUserPath = [Environment]::GetEnvironmentVariable("Path", "User")
  $Parts = @()
  if (-not [string]::IsNullOrWhiteSpace($CurrentUserPath)) {
    $Parts = @($CurrentUserPath -split ";" | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
  }
  $AlreadyOnPath = $false
  foreach ($Part in $Parts) {
    if ($Part.Trim().Trim('"').Replace("/", "\\").TrimEnd("\\") -ieq $NormTarget) {
      $AlreadyOnPath = $true
      break
    }
  }
  if (-not $AlreadyOnPath) {
    $UpdatedPath = ($Parts + @($TargetDir)) -join ";"
    [Environment]::SetEnvironmentVariable("Path", $UpdatedPath, "User")
    $env:Path = "$TargetDir;$env:Path"
    Write-Host "Added $TargetDir to User Path."
  }

  Write-Host "Installed ${app} $TargetVersion to $TargetDir"
} finally {
  if (Test-Path -LiteralPath $TempRoot) {
    Remove-Item -Recurse -Force -LiteralPath $TempRoot -ErrorAction SilentlyContinue
  }
}
`;
}

async function readChannelCandidate(bucket, channelName) {
  const manifestKey = `channels/${channelName}/manifest.json`;
  const sigKey = `channels/${channelName}/manifest.json.sig`;
  const [manifestObj, sigObj] = await Promise.all([
    bucket.get(manifestKey),
    bucket.get(sigKey),
  ]);

  if (!manifestObj && !sigObj) {
    return { status: "missing", channel: channelName };
  }
  if (!manifestObj || !sigObj) {
    return {
      status: "error",
      error: "incomplete manifest publication",
      channel: channelName,
    };
  }

  // Raw bytes passthrough: never re-serialize manifest.json so Ed25519
  // signatures stay byte-for-byte valid. Parse only to compare SemVer.
  const manifestBytes = await manifestObj.arrayBuffer();
  const signature = (await sigObj.text()).trim();
  if (!signature || /[\r\n]/.test(signature)) {
    return {
      status: "error",
      error: "invalid manifest signature",
      channel: channelName,
    };
  }

  let parsedVersion = null;
  try {
    const parsed = JSON.parse(new TextDecoder().decode(manifestBytes));
    if (typeof parsed?.version === "string" && parseSemver(parsed.version)) {
      parsedVersion = parsed.version.trim();
    }
  } catch {
    parsedVersion = null;
  }

  return {
    status: "ok",
    channel: channelName,
    version: parsedVersion,
    manifestBytes,
    signature,
  };
}

/**
 * Pick the highest SemVer candidate between `stable` and `beta` when beta
 * opt-in is enabled. Ties prefer `stable` so a stable release supersedes its
 * prereleases (`0.3.0 > 0.3.0-beta.2`) and never strands opt-in beta users on
 * an older beta.
 */
export function selectLatestCandidate(stableCandidate, betaCandidate) {
  if (stableCandidate.status === "error") return stableCandidate;
  if (betaCandidate.status === "error") return betaCandidate;

  const hasStable = stableCandidate.status === "ok";
  const hasBeta = betaCandidate.status === "ok";
  if (!hasStable && !hasBeta) {
    return { status: "missing" };
  }
  if (hasStable && !hasBeta) return stableCandidate;
  if (!hasStable && hasBeta) return betaCandidate;

  if (!stableCandidate.version || !betaCandidate.version) {
    return { status: "error", error: "invalid manifest version" };
  }
  const cmp = compareSemver(betaCandidate.version, stableCandidate.version);
  if (cmp === null) {
    return { status: "error", error: "invalid manifest version" };
  }
  return cmp > 0 ? betaCandidate : stableCandidate;
}

/**
 * Create a reusable Cloudflare Worker `{ fetch }` handler for any project
 * hosting signed release manifests + binaries in R2.
 */
export function createUpdateWorker(overrides = {}) {
  const config = normalizeWorkerConfig(overrides);
  const sigHeader = `${config.headerPrefix}-Signature`;
  const channelHeader = `${config.headerPrefix}-Channel`;
  const policyHeader = `${config.headerPrefix}-Channel-Policy`;
  const clientIdHeader = `${config.headerPrefix}-Client-Id`;

  async function handleCheck(request, url, env, ctx) {
    const parsedQuery = parseIncludeBetaQuery(url);
    if (!parsedQuery.valid) {
      return jsonResponse({ error: "invalid channel" }, 400);
    }
    const { channel, includeBeta } = parsedQuery;
    const policy = includeBeta ? "include-beta" : "stable-only";

    const telemetry = {
      event: "update_check",
      channel,
      include_beta: includeBeta,
      os: sanitizeField(url.searchParams.get("os"), 32),
      arch: sanitizeField(url.searchParams.get("arch"), 32),
      pkg: sanitizeField(url.searchParams.get("pkg"), 32),
      ver: sanitizeField(url.searchParams.get("ver"), 32),
      lang: sanitizeField(url.searchParams.get("lang"), 16),
      entry: sanitizeField(url.searchParams.get("entry"), 32),
      client_id: sanitizeField(request.headers.get(clientIdHeader), 64),
      country: sanitizeCountry(request),
    };

    const cache = globalThis.caches?.default ?? null;
    const cacheKey = new Request(
      `https://${config.cacheHost}/v1/manifest/${channel}`,
      { method: "GET" }
    );

    if (cache) {
      const cached = await cache.match(cacheKey);
      if (cached) {
        logEvent({ ...telemetry, cache_hit: true });
        return cached;
      }
    }

    const bucket = env?.[config.bucketBinding];
    if (!bucket) {
      return jsonResponse({ error: "releases bucket not configured" }, 500);
    }

    let selected;
    if (includeBeta) {
      const [stableCand, betaCand] = await Promise.all([
        readChannelCandidate(bucket, "stable"),
        readChannelCandidate(bucket, "beta"),
      ]);
      selected = selectLatestCandidate(stableCand, betaCand);
    } else {
      selected = await readChannelCandidate(bucket, "stable");
    }

    if (selected.status === "missing") {
      logEvent({ ...telemetry, cache_hit: false, no_release: true });
      return new Response(null, {
        status: 204,
        headers: {
          [channelHeader]: channel,
          [policyHeader]: policy,
          "Cache-Control": "public, max-age=60",
        },
      });
    }

    if (selected.status === "error") {
      return jsonResponse({ error: selected.error }, 502);
    }

    const response = new Response(selected.manifestBytes, {
      status: 200,
      headers: {
        "Content-Type": "application/json; charset=utf-8",
        "Cache-Control": "public, max-age=300",
        [sigHeader]: selected.signature,
        [channelHeader]: selected.channel,
        [policyHeader]: policy,
      },
    });

    if (cache) {
      const putPromise = cache.put(cacheKey, response.clone());
      if (ctx && typeof ctx.waitUntil === "function") {
        ctx.waitUntil(putPromise);
      } else {
        await putPromise;
      }
    }

    logEvent({
      ...telemetry,
      resolved_channel: selected.channel,
      cache_hit: false,
    });
    return response;
  }

  async function handleDownload(request, url, env) {
    const rawPath = url.pathname.slice("/v1/download/".length);
    const objectKey = validateDownloadPath(rawPath);
    if (!objectKey) {
      return jsonResponse({ error: "invalid download path" }, 400);
    }

    const bucket = env?.[config.bucketBinding];
    if (!bucket) {
      return jsonResponse({ error: "releases bucket not configured" }, 500);
    }

    const rangeHeader = request.headers.get("Range");
    const ifNoneMatch = request.headers.get("If-None-Match");
    const getOptions = {};
    if (rangeHeader) getOptions.range = request.headers;
    if (ifNoneMatch) getOptions.onlyIf = request.headers;

    const object =
      Object.keys(getOptions).length > 0
        ? await bucket.get(objectKey, getOptions)
        : await bucket.get(objectKey);

    if (!object) {
      return jsonResponse({ error: "asset not found" }, 404);
    }

    const etag = object.httpEtag || (object.etag ? `"${object.etag}"` : null);
    const filename = objectKey.split("/").pop() || "artifact";
    const country = sanitizeCountry(request);

    if (!object.body) {
      const headers = new Headers({
        "Cache-Control": "public, max-age=31536000, immutable",
      });
      if (etag) headers.set("ETag", etag);
      logEvent({
        event: "asset_download",
        path: objectKey,
        filename,
        status: 304,
        range: Boolean(rangeHeader),
        country,
      });
      return new Response(null, { status: 304, headers });
    }

    const headers = new Headers({
      "Content-Type":
        object.httpMetadata?.contentType || guessContentType(filename),
      "Cache-Control": "public, max-age=31536000, immutable",
      "Content-Disposition": `attachment; filename="${filename}"`,
      "Accept-Ranges": "bytes",
    });
    if (etag) headers.set("ETag", etag);

    let status = 200;
    if (rangeHeader && object.range && typeof object.size === "number") {
      status = 206;
      const { offset, length } = object.range;
      headers.set(
        "Content-Range",
        `bytes ${offset}-${offset + length - 1}/${object.size}`
      );
      headers.set("Content-Length", String(length));
    } else if (typeof object.size === "number") {
      headers.set("Content-Length", String(object.size));
    }

    logEvent({
      event: "asset_download",
      path: objectKey,
      filename,
      status,
      range: Boolean(rangeHeader),
      country,
    });

    return new Response(request.method === "HEAD" ? null : object.body, {
      status,
      headers,
    });
  }

  return {
    config,
    async fetch(request, env = {}, ctx = null) {
      if (request.method !== "GET" && request.method !== "HEAD") {
        return jsonResponse({ error: "method not allowed" }, 405);
      }

      const url = new URL(request.url);
      const { pathname } = url;

      if (pathname === "/health") {
        return jsonResponse({ ok: true, service: config.serviceName }, 200);
      }

      if (pathname === "/v1/check") {
        return handleCheck(request, url, env, ctx);
      }

      if (pathname.startsWith("/v1/download/")) {
        return handleDownload(request, url, env);
      }

      if (pathname === "/install.sh") {
        const origin = safeOrigin(url, env, config);
        const repo = safeGithubRepo(env, config);
        logEvent({
          event: "install_script",
          target: "posix",
          country: sanitizeCountry(request),
        });
        return new Response(renderInstallSh(origin, repo, config), {
          status: 200,
          headers: {
            "Content-Type": "text/x-shellscript; charset=utf-8",
            "Cache-Control": "no-store",
          },
        });
      }

      if (pathname === "/install.ps1") {
        const origin = safeOrigin(url, env, config);
        const repo = safeGithubRepo(env, config);
        logEvent({
          event: "install_script",
          target: "windows",
          country: sanitizeCountry(request),
        });
        return new Response(renderInstallPs1(origin, repo, config), {
          status: 200,
          headers: {
            "Content-Type": "text/plain; charset=utf-8",
            "Cache-Control": "no-store",
          },
        });
      }

      return jsonResponse({ error: "not found" }, 404);
    },
  };
}
