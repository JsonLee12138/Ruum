//! Candidate discovery, Explore-aligned treemap digest rendering, and
//! prompt construction shared across all AI backends.

use std::cmp::Ordering as CmpOrdering;
use std::collections::{BinaryHeap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::classify::{Category, Reclaim};
use crate::docker_adapter::{DockerProbeStatus, DockerUsageSummary};
use crate::i18n::{Locale, ai_output_language_spec};
use crate::identity::HostIdentity;
use crate::insights::{self, Finding};
use crate::remote::Header;
use crate::removal::RemovalMode;
use crate::scan::ScanOptions;
use crate::size::human_bytes;
use crate::space::SpaceInfo;
use crate::tool_cleaner::{ToolCleanerEnv, ToolCleanerFactory, ToolCleanerOs};
use crate::trash_adapter::{TrashAdapterFactory, TrashEnv, TrashOs};
use crate::tree::{Node, NodeKind, path_of};

use super::proposal::{
    find_child_for_os, infer_os_from_root, join_lexical_for_os,
    normalize_lexical_for_os, path_from_crumbs_for_os, platform_for_os,
    relative_segments_for_os, resolve_node_in_tree,
};

/// Compact pre-scanned reclaimable candidate embedded in the analysis prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReclaimCandidateSummary {
    pub path: PathBuf,
    pub bytes: u64,
    pub is_dir: bool,
    pub files: Option<u64>,
    pub modified_secs: Option<i64>,
    pub accessed_secs: Option<i64>,
    pub category: &'static str,
    pub finding: String,
    pub git_summary: Option<String>,
    pub from_worth_a_look: bool,
}

/// One high-usage or reclaimable candidate collected purely from an in-memory
/// [`Node`] tree without touching the host filesystem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeCandidate {
    pub path: PathBuf,
    pub bytes: u64,
    pub is_dir: bool,
    pub files: Option<u64>,
    pub modified_secs: Option<i64>,
    pub category: &'static str,
    pub finding: String,
    pub from_worth_a_look: bool,
}

/// Combined memory-tree candidates and Docker snapshot summary for AI prompts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TreeCandidates {
    pub items: Vec<TreeCandidate>,
    pub docker: Option<DockerUsageSummary>,
}

pub(super) const MAX_SNAPSHOT_BLOCK_BYTES: usize = 20 * 1024;
const MAX_DOCKER_IMAGES_IN_PROMPT: usize = 8;
const MAX_DOCKER_CONTAINERS_IN_PROMPT: usize = 8;
pub(super) const DAY_SECS: i64 = 86_400;
const MAX_AI_CANDIDATES: usize = 18;
const WORTH_A_LOOK_SOFT_FLOOR: usize = 6;
const MAX_STANDALONE_LARGE_FILES: usize = 6;
const MAX_UMBRELLA_SUB_ENTRIES: usize = 5;
const LARGE_TREE_THRESHOLD_BYTES: u64 = 128 * 1024 * 1024;
const LARGE_FILE_MIN_BYTES_NORMAL: u64 = 100 * 1024 * 1024;
const LARGE_FILE_MIN_BYTES_SMALL_TREE: u64 = 10 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub(crate) struct PromptContext<'a> {
    pub target_os: TrashOs,
    pub target_root: &'a Path,
    pub user_home: Option<&'a Path>,
    pub volume_space: Option<SpaceInfo>,
    pub locale: Locale,
    pub now_secs: u64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum PromptToolMode<'a> {
    CliMcp { current_exe: &'a Path },
    DirectTools,
    SnapshotOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromptSystemScope {
    Full,
    CloudDelta,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PromptTreeContext<'a> {
    pub target_root: &'a Path,
    pub user_home: Option<&'a Path>,
    pub tree: &'a Node,
    pub target_os: TrashOs,
    pub is_local: bool,
    pub now_secs: u64,
}

struct UmbrellaSubEntry {
    path: String,
    bytes: u64,
    is_dir: bool,
    files: u64,
    modified_secs: Option<i64>,
    category: &'static str,
    finding: String,
    git_summary: Option<String>,
}

fn format_finding_label(finding: &Finding) -> String {
    match finding {
        Finding::Reclaimable(reclaim) => reclaim.label().to_owned(),
        Finding::Worktrees { count, oldest_days } => {
            format!("worktrees ({count} trees, oldest {oldest_days}d)")
        }
        Finding::StaleExperiments { count } => {
            format!("stale experiments ({count})")
        }
    }
}

fn sanitize_prompt_text(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn path_has_control_chars(path: &Path) -> bool {
    path.to_string_lossy().chars().any(char::is_control)
}

fn format_thousands(n: u64) -> String {
    let raw = n.to_string();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    for (idx, ch) in raw.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn format_relative_age(ts_secs: i64, now_secs: u64) -> String {
    if ts_secs <= 0 {
        return "n/a".to_owned();
    }
    let now_i64 = i64::try_from(now_secs).unwrap_or(i64::MAX);
    let age = now_i64.saturating_sub(ts_secs);
    if age < 3600 {
        "<1h ago".to_owned()
    } else if age < DAY_SECS {
        format!("{}h ago", age / 3600)
    } else {
        format!("{}d ago", age / DAY_SECS)
    }
}

fn system_time_to_unix_secs(
    time: io::Result<std::time::SystemTime>,
) -> Option<i64> {
    time.ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .filter(|&s| s > 0)
}

fn metadata_unix_times(path: &Path) -> (Option<i64>, Option<i64>) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return (None, None);
    };
    (
        system_time_to_unix_secs(meta.modified()),
        system_time_to_unix_secs(meta.accessed()),
    )
}

pub(super) fn filter_accessed_secs(
    atime: Option<i64>,
    is_dir: bool,
    now_secs: u64,
) -> Option<i64> {
    let ts = atime?;
    let now_i64 = i64::try_from(now_secs).unwrap_or(i64::MAX);
    if ts <= 0 || ts > now_i64.saturating_add(60) {
        return None;
    }
    // Suppress recent directory `atime` updates caused by scanning or indexing.
    if is_dir && now_i64.saturating_sub(ts) < DAY_SECS {
        return None;
    }
    Some(ts)
}

struct HeapTreeNode<'a> {
    bytes: u64,
    path: PathBuf,
    rel: Vec<&'a str>,
    node: &'a Node,
    depth: usize,
}

impl PartialEq for HeapTreeNode<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes && self.path == other.path
    }
}

impl Eq for HeapTreeNode<'_> {}

impl PartialOrd for HeapTreeNode<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapTreeNode<'_> {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        // Largest bytes popped first; lexicographical path breaks ties stably.
        self.bytes
            .cmp(&other.bytes)
            .then_with(|| other.path.cmp(&self.path))
    }
}

struct LexicalHeapNode<'a> {
    bytes: u64,
    path: String,
    rel: Vec<&'a str>,
    node: &'a Node,
    depth: usize,
}

impl PartialEq for LexicalHeapNode<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes && self.path == other.path
    }
}

impl Eq for LexicalHeapNode<'_> {}

impl PartialOrd for LexicalHeapNode<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for LexicalHeapNode<'_> {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.bytes
            .cmp(&other.bytes)
            .then_with(|| other.path.cmp(&self.path))
    }
}

fn should_prune_candidate_dir(rel_segments: &[&str], node: &Node) -> bool {
    const ALWAYS_PRUNED: [&str; 38] = [
        ".git",
        ".ssh",
        ".gnupg",
        ".aws",
        ".kube",
        ".orbstack",
        ".docker",
        ".colima",
        ".lima",
        ".pki",
        ".mozilla",
        ".password-store",
        ".config",
        "Applications",
        "System",
        "Windows",
        "Program Files",
        "Program Files (x86)",
        "ProgramData",
        "System Volume Information",
        "Recovery",
        "proc",
        "sys",
        "dev",
        "run",
        "Volumes",
        "mnt",
        "media",
        "Keychains",
        "Mail",
        "Messages",
        "Photos Library.photoslibrary",
        "Mobile Documents",
        "CloudStorage",
        "Application Support",
        "Containers",
        "Group Containers",
        "Dropbox",
    ];
    const ALWAYS_PRUNED_CLOUD: [&str; 4] =
        ["Google Drive", "iCloudDrive", "OrbStack", "OneDrive"];

    if !node.is_dir()
        || node.category == Category::Container
        || node.category == Category::Synced
    {
        return true;
    }

    let name = node.name.as_ref();
    if ALWAYS_PRUNED
        .iter()
        .chain(ALWAYS_PRUNED_CLOUD.iter())
        .any(|skip| name.eq_ignore_ascii_case(skip))
    {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("onedrive") || lower.starts_with("dropbox (") {
        return true;
    }

    // macOS `Library`: allow `Caches`, `Logs` (excluding Apple/Ruum state),
    // and traverse `pnpm` solely down to `store` (never `global`/`nodejs`).
    if let Some(lib_idx) = rel_segments
        .iter()
        .position(|seg| seg.eq_ignore_ascii_case("Library"))
        && let Some(sub1) = rel_segments.get(lib_idx + 1)
    {
        if sub1.eq_ignore_ascii_case("pnpm") {
            if let Some(sub2) = rel_segments.get(lib_idx + 2)
                && !sub2.eq_ignore_ascii_case("store")
            {
                return true;
            }
            return false;
        }
        if !sub1.eq_ignore_ascii_case("Caches")
            && !sub1.eq_ignore_ascii_case("Logs")
        {
            return true;
        }
        if let Some(sub2) = rel_segments.get(lib_idx + 2) {
            let sub2_lower = sub2.to_ascii_lowercase();
            if sub2_lower.starts_with("com.apple.")
                || matches!(
                    sub2_lower.as_str(),
                    "cloudkit"
                        | "familycircle"
                        | "geoservices"
                        | "ruum"
                        | "io.github.tobi.ruum"
                )
            {
                return true;
            }
        }
    }

    // Windows `AppData`: only allow selected regenerable caches under `Local`.
    if let Some(ad_idx) = rel_segments
        .iter()
        .position(|seg| seg.eq_ignore_ascii_case("AppData"))
        && let Some(sub1) = rel_segments.get(ad_idx + 1)
    {
        if !sub1.eq_ignore_ascii_case("Local") {
            return true;
        }
        if let Some(sub2) = rel_segments.get(ad_idx + 2) {
            const ALLOWED_APPDATA_LOCAL: [&str; 8] = [
                "Temp",
                "npm-cache",
                "pnpm",
                "uv",
                "go-build",
                "Yarn",
                "pip",
                "CrashDumps",
            ];
            if !ALLOWED_APPDATA_LOCAL
                .iter()
                .any(|ok| sub2.eq_ignore_ascii_case(ok))
            {
                return true;
            }
            if sub2.eq_ignore_ascii_case("pnpm")
                && let Some(sub3) = rel_segments.get(ad_idx + 3)
                && !sub3.eq_ignore_ascii_case("store")
            {
                return true;
            }
            if sub2.eq_ignore_ascii_case("uv")
                && let Some(sub3) = rel_segments.get(ad_idx + 3)
                && !sub3.eq_ignore_ascii_case("cache")
            {
                return true;
            }
        }
    }

    // Linux `~/.local/share`: allow `Trash` and traverse `pnpm` solely down to
    // `store`.
    if let Some(local_idx) = rel_segments
        .iter()
        .position(|seg| seg.eq_ignore_ascii_case(".local"))
        && rel_segments
            .get(local_idx + 1)
            .is_some_and(|seg| seg.eq_ignore_ascii_case("share"))
        && let Some(sub2) = rel_segments.get(local_idx + 2)
    {
        if sub2.eq_ignore_ascii_case("pnpm") {
            if let Some(sub3) = rel_segments.get(local_idx + 3)
                && !sub3.eq_ignore_ascii_case("store")
            {
                return true;
            }
            return false;
        }
        if !sub2.eq_ignore_ascii_case("Trash") {
            return true;
        }
    }

    false
}

fn should_prune_personal_dir(rel_segments: &[&str], node: &Node) -> bool {
    const PERSONAL_DIRS: [&str; 6] = [
        "Documents",
        "Desktop",
        "Pictures",
        "Movies",
        "Music",
        "Public",
    ];

    if should_prune_candidate_dir(rel_segments, node) {
        return true;
    }
    let name = node.name.as_ref();
    if PERSONAL_DIRS
        .iter()
        .any(|dir| name.eq_ignore_ascii_case(dir))
    {
        return true;
    }
    // `classify` tags `Downloads` and its children as `Category::Documents`.
    // Keep `Downloads` traversable so Fix #2 inspects disposable installers
    // and Fix #3 surfaces unpacked `Downloads` subdirectories as `->` rows.
    if rel_segments
        .first()
        .is_some_and(|seg| seg.eq_ignore_ascii_case("Downloads"))
        || name.eq_ignore_ascii_case("Downloads")
    {
        return node.category == Category::Git;
    }
    node.reclaim.is_none()
        && matches!(
            node.category,
            Category::Media | Category::Documents | Category::Git
        )
}

fn is_cache_log_or_temp_context(rel_segments: &[&str], node: &Node) -> bool {
    if node.reclaim.is_some() || node.category == Category::Cache {
        return true;
    }
    rel_segments.iter().any(|seg| {
        seg.eq_ignore_ascii_case("Caches")
            || seg.eq_ignore_ascii_case("Logs")
            || seg.eq_ignore_ascii_case(".cache")
            || seg.eq_ignore_ascii_case("Temp")
            || seg.eq_ignore_ascii_case("tmp")
    })
}

fn is_disposable_large_file(rel_segments: &[&str], node: &Node) -> bool {
    const DISPOSABLE_EXTS: [&str; 29] = [
        ".dmg",
        ".pkg",
        ".iso",
        ".msi",
        ".img",
        ".apk",
        ".deb",
        ".rpm",
        ".appimage",
        ".zip",
        ".tar",
        ".tgz",
        ".tar.gz",
        ".tar.bz2",
        ".tar.xz",
        ".tar.zst",
        ".gz",
        ".bz2",
        ".xz",
        ".zst",
        ".7z",
        ".rar",
        ".log",
        ".old",
        ".bak",
        ".tmp",
        ".dmp",
        ".hdmp",
        ".mdmp",
    ];
    const EXTRA_DUMP_EXTS: [&str; 7] =
        [".core", ".crash", ".ips", ".vmdk", ".ova", ".ovf", ".wim"];

    if is_cache_log_or_temp_context(rel_segments, node) {
        return true;
    }
    let lower = node.name.to_ascii_lowercase();
    if DISPOSABLE_EXTS
        .iter()
        .chain(EXTRA_DUMP_EXTS.iter())
        .any(|ext| lower.ends_with(ext))
    {
        return true;
    }
    if Path::new(&lower)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        && rel_segments.iter().any(|seg| {
            seg.eq_ignore_ascii_case("Downloads")
                || seg.eq_ignore_ascii_case("Temp")
                || seg.eq_ignore_ascii_case("tmp")
        })
    {
        return true;
    }
    false
}

fn is_shared_umbrella_dir(rel_segments: &[&str]) -> bool {
    let len = rel_segments.len();
    if len == 0 {
        return true;
    }
    if len == 1 {
        const TOP_UMBRELLAS: [&str; 12] = [
            "Library",
            "AppData",
            ".local",
            ".cargo",
            ".bun",
            "Downloads",
            "Documents",
            "Desktop",
            "Pictures",
            "Movies",
            "Music",
            "Public",
        ];
        return TOP_UMBRELLAS
            .iter()
            .any(|u| rel_segments[0].eq_ignore_ascii_case(u));
    }
    let last2 = (rel_segments[len - 2], rel_segments[len - 1]);
    (last2.0.eq_ignore_ascii_case("Library")
        && (last2.1.eq_ignore_ascii_case("Caches")
            || last2.1.eq_ignore_ascii_case("Logs")
            || last2.1.eq_ignore_ascii_case("pnpm")))
        || (last2.0.eq_ignore_ascii_case("AppData")
            && last2.1.eq_ignore_ascii_case("Local"))
        || (last2.0.eq_ignore_ascii_case(".local")
            && last2.1.eq_ignore_ascii_case("share"))
        || (len >= 3
            && rel_segments[len - 3].eq_ignore_ascii_case("AppData")
            && rel_segments[len - 2].eq_ignore_ascii_case("Local")
            && (rel_segments[len - 1].eq_ignore_ascii_case("pnpm")
                || rel_segments[len - 1].eq_ignore_ascii_case("uv")))
        || (len >= 3
            && rel_segments[len - 3].eq_ignore_ascii_case(".local")
            && rel_segments[len - 2].eq_ignore_ascii_case("share")
            && rel_segments[len - 1].eq_ignore_ascii_case("pnpm"))
}

fn is_shared_umbrella_reclaim_parent(rel_segments: &[&str]) -> bool {
    let len = rel_segments.len();
    if len >= 2
        && rel_segments[len - 2].eq_ignore_ascii_case("Library")
        && (rel_segments[len - 1].eq_ignore_ascii_case("Caches")
            || rel_segments[len - 1].eq_ignore_ascii_case("Logs"))
    {
        return true;
    }
    len >= 3
        && rel_segments[len - 3].eq_ignore_ascii_case("AppData")
        && rel_segments[len - 2].eq_ignore_ascii_case("Local")
        && rel_segments[len - 1].eq_ignore_ascii_case("Temp")
}

fn is_downloads_rel(rel_segments: &[&str]) -> bool {
    rel_segments.len() == 1 && rel_segments[0].eq_ignore_ascii_case("Downloads")
}

fn downloads_has_notable_subdir(tree: &Node, downloads_node: &Node) -> bool {
    let min_sub_bytes = if tree.bytes >= LARGE_TREE_THRESHOLD_BYTES {
        16 * 1024 * 1024
    } else {
        1024
    };
    downloads_node.children.iter().any(|child| {
        child.is_dir()
            && child.bytes >= min_sub_bytes
            && !should_prune_personal_dir(&["Downloads", &child.name], child)
    })
}

fn is_known_leaf_artifact_dir(name: &str, node: &Node) -> bool {
    const LEAF_ARTIFACT_NAMES: [&str; 12] = [
        "target",
        "node_modules",
        ".venv",
        "__pycache__",
        ".pytest_cache",
        ".mypy_cache",
        "DerivedData",
        ".cache",
        ".npm",
        ".pnpm-store",
        ".gradle",
        ".nuget",
    ];
    node.reclaim.is_some()
        || LEAF_ARTIFACT_NAMES
            .iter()
            .any(|art| name.eq_ignore_ascii_case(art))
}

fn collect_standalone_large_file_candidates(
    target_root: &Path,
    user_home: Option<&Path>,
    tree: &Node,
    leaf_reclaim_dirs: &HashSet<PathBuf>,
    now_secs: u64,
) -> Vec<ReclaimCandidateSummary> {
    let min_file_bytes = if tree.bytes >= LARGE_TREE_THRESHOLD_BYTES {
        LARGE_FILE_MIN_BYTES_NORMAL
    } else {
        LARGE_FILE_MIN_BYTES_SMALL_TREE
    };
    if tree.bytes < min_file_bytes {
        return Vec::new();
    }

    let mut heap: BinaryHeap<HeapTreeNode<'_>> = BinaryHeap::new();
    heap.push(HeapTreeNode {
        bytes: tree.bytes,
        path: target_root.to_path_buf(),
        rel: Vec::new(),
        node: tree,
        depth: 0,
    });

    let mut visited_dirs = 0_usize;
    let mut raw_files: Vec<(PathBuf, &Node)> = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();

    while let Some(current) = heap.pop() {
        if current.bytes < min_file_bytes || visited_dirs >= 12_000 {
            continue;
        }
        visited_dirs += 1;

        for child in &current.node.children {
            if child.bytes < min_file_bytes
                || child.kind == NodeKind::Symlink
                || child.kind == NodeKind::Other
            {
                continue;
            }
            let child_path = current.path.join(child.name.as_ref());
            let norm = crate::removal::normalize(&child_path);
            let mut child_rel = current.rel.clone();
            child_rel.push(child.name.as_ref());
            if child.is_dir() {
                if should_prune_personal_dir(&child_rel, child) {
                    continue;
                }
                if leaf_reclaim_dirs.contains(&norm)
                    && !is_shared_umbrella_reclaim_parent(&child_rel)
                {
                    continue;
                }
                if current.depth < 8 {
                    heap.push(HeapTreeNode {
                        bytes: child.bytes,
                        path: child_path,
                        rel: child_rel,
                        node: child,
                        depth: current.depth + 1,
                    });
                }
            } else if child.kind == NodeKind::File
                && is_disposable_large_file(&child_rel, child)
                && seen_paths.insert(norm.clone())
            {
                raw_files.push((norm, child));
            }
        }
    }

    if raw_files.is_empty() {
        return Vec::new();
    }

    raw_files.sort_by(|left, right| {
        right
            .1
            .bytes
            .cmp(&left.1.bytes)
            .then_with(|| left.0.cmp(&right.0))
    });
    raw_files.truncate(MAX_AI_CANDIDATES);

    let targets: Vec<crate::removal::Target> = raw_files
        .iter()
        .map(|(norm, node)| crate::removal::Target {
            path: norm.clone(),
            bytes: node.bytes,
            is_dir: false,
            hidden: node.name.starts_with('.'),
        })
        .collect();

    let adapter = TrashAdapterFactory::create();
    let mut env = TrashEnv::current();
    if let Some(home) = user_home {
        env.home = Some(home.to_path_buf());
    }
    // Validate standalone files separately from umbrella directories so
    // `plan.covered` never swallows files inside folders like `~/Downloads`.
    let safe = crate::removal::plan_with_trash_adapter(
        &targets,
        target_root,
        RemovalMode::Permanent,
        adapter.as_ref(),
        &env,
    );

    let mut out = Vec::new();
    for target in safe.targets {
        if let Some((_, node)) =
            raw_files.iter().find(|(p, _)| p == &target.path)
        {
            let (mtime, atime) = metadata_unix_times(&target.path);
            let git_summary =
                crate::git::state(&target.path).map(|s| s.summary());
            out.push(ReclaimCandidateSummary {
                path: target.path,
                bytes: target.bytes,
                is_dir: false,
                files: Some(1),
                modified_secs: (node.modified > 0)
                    .then_some(node.modified)
                    .or(mtime),
                accessed_secs: filter_accessed_secs(atime, false, now_secs),
                category: node.category.label(),
                finding: "Large file".to_owned(),
                git_summary,
                from_worth_a_look: false,
            });
        }
    }
    out.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    out.truncate(MAX_STANDALONE_LARGE_FILES);
    out
}

/// Collect top reclaimable candidates under `home_dir`, reusing an existing
/// scanned treemap when provided or running a single `ruum_core::scan` pass.
#[must_use]
pub fn collect_reclaimable_candidates(
    home_dir: &Path,
    existing_tree: Option<&Node>,
    now_secs: u64,
) -> Vec<ReclaimCandidateSummary> {
    collect_reclaimable_candidates_with_home(
        home_dir,
        None,
        existing_tree,
        now_secs,
    )
}

struct LocalCandidateMeta {
    path: PathBuf,
    is_dir: bool,
    files: u64,
    modified_secs: Option<i64>,
    category: &'static str,
    finding: String,
    rel_segments: Vec<String>,
    from_worth_a_look: bool,
}

/// Collect top reclaimable candidates under `target_root` from a single
/// [`Node`] tree.
///
/// Enforces removal guards against `user_home` (or `std::env::home_dir()`
/// when `None`), supplements small trees largest-first, always runs standalone
/// large-file discovery, and enriches entries with file counts and
/// `mtime`/`atime`.
#[must_use]
pub fn collect_reclaimable_candidates_with_home(
    target_root: &Path,
    user_home: Option<&Path>,
    existing_tree: Option<&Node>,
    now_secs: u64,
) -> Vec<ReclaimCandidateSummary> {
    let owned_tree = if existing_tree.is_none() && target_root.is_dir() {
        crate::scan::scan(target_root, ScanOptions::default()).ok()
    } else {
        None
    };
    let Some(tree) = existing_tree.or(owned_tree.as_ref()) else {
        return Vec::new();
    };
    collect_candidates_from_tree(target_root, user_home, tree, now_secs)
}

pub(crate) fn collect_candidates_from_tree(
    target_root: &Path,
    user_home: Option<&Path>,
    tree: &Node,
    now_secs: u64,
) -> Vec<ReclaimCandidateSummary> {
    let mut dir_candidates = Vec::new();
    let mut leaf_reclaim_dirs: HashSet<PathBuf> = HashSet::new();

    let now_i64 = i64::try_from(now_secs).unwrap_or(0);
    let mut targets = Vec::new();
    let mut raw_meta: Vec<LocalCandidateMeta> = Vec::new();
    for candidate in insights::worth_a_look(tree, now_i64, 25) {
        let Some(node) = tree.resolve(&candidate.crumbs) else {
            continue;
        };
        let path = crate::removal::normalize(&path_of(
            target_root,
            tree,
            &candidate.crumbs,
        ));
        if raw_meta.iter().any(|m| m.path == path) {
            continue;
        }
        let rel_segments: Vec<String> = tree
            .resolve_chain(&candidate.crumbs)
            .into_iter()
            .skip(1)
            .map(|n| n.name.to_string())
            .collect();
        let hidden = node.name.starts_with('.');
        targets.push(crate::removal::Target {
            path: path.clone(),
            bytes: candidate.bytes,
            is_dir: node.is_dir(),
            hidden,
        });
        raw_meta.push(LocalCandidateMeta {
            path,
            is_dir: node.is_dir(),
            files: node.files,
            modified_secs: (node.modified > 0).then_some(node.modified),
            category: node.category.label(),
            finding: format_finding_label(&candidate.finding),
            rel_segments,
            from_worth_a_look: true,
        });
    }

    // Surface `~/Downloads` as an expandable umbrella if it holds unpacked
    // folders alongside or outside standalone large installer files.
    let current_os = TrashAdapterFactory::current_os();
    let min_downloads = if tree.bytes >= LARGE_TREE_THRESHOLD_BYTES {
        64 * 1024 * 1024
    } else {
        1024 * 1024
    };
    if let Some(dl_node) = find_child_for_os(tree, "Downloads", current_os)
        && dl_node.is_dir()
        && dl_node.bytes >= min_downloads
        && downloads_has_notable_subdir(tree, dl_node)
    {
        let dl_path =
            crate::removal::normalize(&target_root.join(dl_node.name.as_ref()));
        if !raw_meta.iter().any(|m| m.path == dl_path) {
            targets.push(crate::removal::Target {
                path: dl_path.clone(),
                bytes: dl_node.bytes,
                is_dir: true,
                hidden: false,
            });
            raw_meta.push(LocalCandidateMeta {
                path: dl_path,
                is_dir: true,
                files: dl_node.files,
                modified_secs: (dl_node.modified > 0)
                    .then_some(dl_node.modified),
                category: dl_node.category.label(),
                finding: "Downloads umbrella".to_owned(),
                rel_segments: vec![dl_node.name.to_string()],
                from_worth_a_look: false,
            });
        }
    }

    let adapter = TrashAdapterFactory::create();
    let mut env = TrashEnv::current();
    if let Some(home) = user_home {
        env.home = Some(home.to_path_buf());
    }
    let safe = crate::removal::plan_with_trash_adapter(
        &targets,
        target_root,
        RemovalMode::Permanent,
        adapter.as_ref(),
        &env,
    );
    for target in safe.targets {
        if let Some(meta) = raw_meta.iter().find(|m| m.path == target.path) {
            let rel_refs: Vec<&str> =
                meta.rel_segments.iter().map(String::as_str).collect();
            if meta.is_dir
                && !is_shared_umbrella_reclaim_parent(&rel_refs)
                && !is_downloads_rel(&rel_refs)
            {
                leaf_reclaim_dirs.insert(target.path.clone());
            }
            let git_summary =
                crate::git::state(&target.path).map(|s| s.summary());
            dir_candidates.push(ReclaimCandidateSummary {
                path: target.path,
                bytes: target.bytes,
                is_dir: meta.is_dir,
                files: Some(meta.files),
                modified_secs: meta.modified_secs,
                accessed_secs: None,
                category: meta.category,
                finding: meta.finding.clone(),
                git_summary,
                from_worth_a_look: meta.from_worth_a_look,
            });
        }
    }

    if dir_candidates.len() < 8 {
        supplement_local_tree_candidates(
            target_root,
            user_home,
            tree,
            &mut dir_candidates,
            MAX_AI_CANDIDATES,
            now_secs,
        );
    }

    // Always run standalone large-file discovery independently of dir slots so
    // installer archives never evict reclaimable directory findings.
    let file_candidates = collect_standalone_large_file_candidates(
        target_root,
        user_home,
        tree,
        &leaf_reclaim_dirs,
        now_secs,
    );

    dir_candidates.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    dir_candidates.truncate(MAX_AI_CANDIDATES);

    let mut out = dir_candidates;
    for file_cand in file_candidates {
        if !out.iter().any(|existing| existing.path == file_cand.path) {
            out.push(file_cand);
        }
    }

    for item in &mut out {
        let (mtime, atime) = metadata_unix_times(&item.path);
        if item.modified_secs.is_none() {
            item.modified_secs = mtime;
        }
        if item.accessed_secs.is_none() {
            item.accessed_secs =
                filter_accessed_secs(atime, item.is_dir, now_secs);
        }
    }

    out
}

fn supplement_local_tree_candidates(
    target_root: &Path,
    user_home: Option<&Path>,
    tree: &Node,
    out: &mut Vec<ReclaimCandidateSummary>,
    max_total: usize,
    now_secs: u64,
) {
    if out.len() >= 8 || out.len() >= max_total {
        return;
    }
    let mut existing_paths: HashSet<PathBuf> = out
        .iter()
        .map(|c| crate::removal::normalize(&c.path))
        .collect();
    let min_dir_bytes = if tree.bytes >= LARGE_TREE_THRESHOLD_BYTES {
        16 * 1024 * 1024
    } else {
        1024
    };

    let mut heap: BinaryHeap<HeapTreeNode<'_>> = BinaryHeap::new();
    heap.push(HeapTreeNode {
        bytes: tree.bytes,
        path: target_root.to_path_buf(),
        rel: Vec::new(),
        node: tree,
        depth: 0,
    });

    let mut raw_entries: Vec<(PathBuf, &Node, bool)> = Vec::new();
    let mut visited_dirs = 0_usize;

    while let Some(current) = heap.pop() {
        if visited_dirs >= 4_000
            || raw_entries.len() >= max_total.saturating_mul(2)
        {
            break;
        }
        visited_dirs += 1;

        for child in &current.node.children {
            if child.kind == NodeKind::Symlink || child.kind == NodeKind::Other
            {
                continue;
            }
            if !child.is_dir() || child.bytes < min_dir_bytes {
                continue;
            }
            let child_path = current.path.join(child.name.as_ref());
            let norm = crate::removal::normalize(&child_path);
            let mut child_rel = current.rel.clone();
            child_rel.push(child.name.as_ref());

            if should_prune_personal_dir(&child_rel, child) {
                continue;
            }
            let is_umbrella = is_shared_umbrella_dir(&child_rel);
            let is_leaf_artifact =
                is_known_leaf_artifact_dir(&child.name, child);
            let can_select =
                !is_umbrella && (is_leaf_artifact || current.depth <= 2);

            if can_select && existing_paths.insert(norm.clone()) {
                raw_entries.push((norm, child, is_leaf_artifact));
            }
            if !is_leaf_artifact && current.depth < 5 {
                heap.push(HeapTreeNode {
                    bytes: child.bytes,
                    path: child_path,
                    rel: child_rel,
                    node: child,
                    depth: current.depth + 1,
                });
            }
        }
    }

    if raw_entries.is_empty() {
        return;
    }

    let targets: Vec<crate::removal::Target> = raw_entries
        .iter()
        .map(|(norm, node, _)| crate::removal::Target {
            path: norm.clone(),
            bytes: node.bytes,
            is_dir: node.is_dir(),
            hidden: node.name.starts_with('.'),
        })
        .collect();

    let adapter = TrashAdapterFactory::create();
    let mut env = TrashEnv::current();
    if let Some(home) = user_home {
        env.home = Some(home.to_path_buf());
    }
    // Do not keep a generic parent folder when one of its own descendants was
    // already picked as a leaf build/cache artifact (otherwise `removal::plan`
    // would fold the leaf child into the parent project directory).
    let leaf_paths: Vec<PathBuf> = raw_entries
        .iter()
        .filter(|(_, _, is_leaf)| *is_leaf)
        .map(|(p, _, _)| p.clone())
        .collect();
    raw_entries.retain(|(p, _, is_leaf)| {
        *is_leaf
            || !leaf_paths
                .iter()
                .any(|leaf| leaf != p && leaf.starts_with(p))
    });

    let safe = crate::removal::plan_with_trash_adapter(
        &targets,
        target_root,
        RemovalMode::Permanent,
        adapter.as_ref(),
        &env,
    );

    for (norm, node, is_leaf) in &raw_entries {
        if out.len() >= max_total {
            break;
        }
        if safe.blocked.iter().any(|b| &b.path == norm) {
            continue;
        }
        let target_bytes = node.bytes;
        let target_path = norm.clone();
        let (mtime, atime) = metadata_unix_times(&target_path);
        let git_summary = crate::git::state(&target_path).map(|s| s.summary());
        let finding = if let Some(reclaim) = node.reclaim {
            reclaim.label().to_owned()
        } else if *is_leaf {
            "Rebuildable project cache".to_owned()
        } else {
            "Large directory".to_owned()
        };
        out.push(ReclaimCandidateSummary {
            path: target_path,
            bytes: target_bytes,
            is_dir: node.is_dir(),
            files: Some(node.files),
            modified_secs: (node.modified > 0)
                .then_some(node.modified)
                .or(mtime),
            accessed_secs: filter_accessed_secs(atime, node.is_dir(), now_secs),
            category: node.category.label(),
            finding,
            git_summary,
            from_worth_a_look: false,
        });
    }

    out.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    out.truncate(max_total);
}

fn collect_bounded_tree_nodes(
    root_norm: &str,
    tree: &Node,
    os: TrashOs,
    out: &mut Vec<TreeCandidate>,
    seen: &mut HashSet<String>,
) {
    let mut heap: BinaryHeap<LexicalHeapNode<'_>> = BinaryHeap::new();
    heap.push(LexicalHeapNode {
        bytes: tree.bytes,
        path: root_norm.to_owned(),
        rel: Vec::new(),
        node: tree,
        depth: 0,
    });
    let mut visited = 0_usize;

    while let Some(current) = heap.pop() {
        if visited >= 6_000 || current.depth > 5 {
            continue;
        }
        for child in &current.node.children {
            visited += 1;
            if child.kind == NodeKind::Symlink
                || child.kind == NodeKind::Other
                || child.category == Category::Container
                || child.category == Category::Synced
                || child.bytes == 0
            {
                continue;
            }
            let mut child_rel = current.rel.clone();
            child_rel.push(child.name.as_ref());
            if child.is_dir() && should_prune_personal_dir(&child_rel, child) {
                continue;
            }
            let child_path =
                join_lexical_for_os(&current.path, &child.name, os);
            if let Some(reclaim) = child.reclaim {
                if seen.insert(child_path.clone()) {
                    out.push(TreeCandidate {
                        path: PathBuf::from(&child_path),
                        bytes: child.bytes,
                        is_dir: child.is_dir(),
                        files: Some(child.files),
                        modified_secs: (child.modified > 0)
                            .then_some(child.modified),
                        category: child.category.label(),
                        finding: reclaim.label().to_owned(),
                        from_worth_a_look: false,
                    });
                }
                continue;
            }
            let is_notable_file = !child.is_dir()
                && child.bytes >= LARGE_FILE_MIN_BYTES_SMALL_TREE
                && is_disposable_large_file(&child_rel, child);
            let is_notable_dir = child.is_dir()
                && !is_shared_umbrella_dir(&child_rel)
                && current.depth <= 2;
            if (is_notable_file || is_notable_dir)
                && seen.insert(child_path.clone())
            {
                let kind_label = if child.is_dir() {
                    "Large directory"
                } else {
                    "Large file"
                };
                out.push(TreeCandidate {
                    path: PathBuf::from(&child_path),
                    bytes: child.bytes,
                    is_dir: child.is_dir(),
                    files: Some(child.files),
                    modified_secs: (child.modified > 0)
                        .then_some(child.modified),
                    category: child.category.label(),
                    finding: kind_label.to_owned(),
                    from_worth_a_look: false,
                });
            }
            if child.is_dir() && current.depth < 5 {
                heap.push(LexicalHeapNode {
                    bytes: child.bytes,
                    path: child_path,
                    rel: child_rel,
                    node: child,
                    depth: current.depth + 1,
                });
            }
        }
    }
}

/// Collect high-usage / reclaimable candidates and Docker usage summary purely
/// from an in-memory [`Node`] tree and [`DockerProbeStatus`] without touching
/// the host filesystem.
#[must_use]
pub fn collect_tree_candidates(
    root_path: &Path,
    tree: &Node,
    docker: &DockerProbeStatus,
) -> TreeCandidates {
    collect_tree_candidates_for_os(
        root_path,
        None,
        tree,
        docker,
        infer_os_from_root(root_path),
    )
}

/// Collect in-memory candidates and Docker usage for `target_os`.
///
/// Reads purely from the [`Node`] tree without touching the host filesystem,
/// pre-filtering candidates through [`crate::removal::plan_remote_for_os`].
#[must_use]
pub fn collect_tree_candidates_for_os(
    root_path: &Path,
    home_path: Option<&Path>,
    tree: &Node,
    docker: &DockerProbeStatus,
    target_os: TrashOs,
) -> TreeCandidates {
    let root_raw = root_path.to_string_lossy();
    let root_norm = normalize_lexical_for_os(&root_raw, target_os)
        .unwrap_or_else(|_| root_raw.into_owned());
    let home_norm = home_path
        .and_then(Path::to_str)
        .and_then(|s| normalize_lexical_for_os(s, target_os).ok());

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let now_i64 = i64::try_from(now_secs).unwrap_or(0);

    let mut raw_items = Vec::new();
    let mut seen = HashSet::new();

    for candidate in insights::worth_a_look(tree, now_i64, 25) {
        let Some((path_str, node)) = path_from_crumbs_for_os(
            &root_norm,
            tree,
            &candidate.crumbs,
            target_os,
        ) else {
            continue;
        };
        if seen.insert(path_str.clone()) {
            raw_items.push(TreeCandidate {
                path: PathBuf::from(path_str),
                bytes: candidate.bytes,
                is_dir: node.is_dir(),
                files: Some(node.files),
                modified_secs: (node.modified > 0).then_some(node.modified),
                category: node.category.label(),
                finding: format_finding_label(&candidate.finding),
                from_worth_a_look: true,
            });
        }
    }

    let min_downloads = if tree.bytes >= LARGE_TREE_THRESHOLD_BYTES {
        64 * 1024 * 1024
    } else {
        1024 * 1024
    };
    if let Some(dl_node) = find_child_for_os(tree, "Downloads", target_os)
        && dl_node.is_dir()
        && dl_node.bytes >= min_downloads
        && downloads_has_notable_subdir(tree, dl_node)
    {
        let dl_path = join_lexical_for_os(&root_norm, &dl_node.name, target_os);
        if seen.insert(dl_path.clone()) {
            raw_items.push(TreeCandidate {
                path: PathBuf::from(dl_path),
                bytes: dl_node.bytes,
                is_dir: true,
                files: Some(dl_node.files),
                modified_secs: (dl_node.modified > 0)
                    .then_some(dl_node.modified),
                category: dl_node.category.label(),
                finding: "Downloads umbrella".to_owned(),
                from_worth_a_look: false,
            });
        }
    }

    collect_bounded_tree_nodes(
        &root_norm,
        tree,
        target_os,
        &mut raw_items,
        &mut seen,
    );

    let targets: Vec<crate::removal::Target> = raw_items
        .iter()
        .map(|item| {
            let hidden = item
                .path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with('.'));
            crate::removal::Target {
                path: item.path.clone(),
                bytes: item.bytes,
                is_dir: item.is_dir,
                hidden,
            }
        })
        .collect();
    let synthetic_header = Header::new(
        PathBuf::from(&root_norm),
        home_norm.map(PathBuf::from),
        platform_for_os(target_os),
        Some(HostIdentity {
            hostname: "ruum-tree".to_owned(),
            machine_id: None,
        }),
    );
    let safe_plan = crate::removal::plan_remote_for_os(
        &targets,
        &synthetic_header,
        target_os,
    );
    let (dir_items, mut file_items): (Vec<_>, Vec<_>) = raw_items
        .into_iter()
        .filter(|item| {
            let item_s = item.path.to_string_lossy();
            !safe_plan.blocked.iter().any(|blocked| {
                let blk_s = blocked.path.to_string_lossy();
                if target_os == TrashOs::Linux {
                    item_s == blk_s
                } else {
                    item_s.eq_ignore_ascii_case(&blk_s)
                }
            })
        })
        .partition(|item| item.is_dir);
    let (mut worth_dirs, mut other_dirs): (Vec<_>, Vec<_>) = dir_items
        .into_iter()
        .partition(|item| item.from_worth_a_look);
    worth_dirs.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    other_dirs.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    let split_at = WORTH_A_LOOK_SOFT_FLOOR.min(worth_dirs.len());
    let mut remaining = worth_dirs.split_off(split_at);
    remaining.extend(other_dirs);
    remaining.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    let slots_left = MAX_AI_CANDIDATES.saturating_sub(worth_dirs.len());
    worth_dirs.extend(remaining.into_iter().take(slots_left));
    worth_dirs.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    let dir_items = worth_dirs;
    file_items.sort_by_key(|item| std::cmp::Reverse(item.bytes));
    file_items.truncate(MAX_STANDALONE_LARGE_FILES);

    let mut items = dir_items;
    items.extend(file_items);

    let docker_summary = match docker {
        DockerProbeStatus::Available(summary) => Some(summary.clone()),
        DockerProbeStatus::NotInstalled
        | DockerProbeStatus::DaemonStopped
        | DockerProbeStatus::PermissionDenied { .. } => None,
    };

    TreeCandidates {
        items,
        docker: docker_summary,
    }
}

const fn os_display_label(os: TrashOs) -> &'static str {
    match os {
        TrashOs::MacOs => "macOS",
        TrashOs::Linux => "Linux",
        TrashOs::Windows => "Windows",
    }
}

fn format_pct_tenths(part: u64, total: u64) -> String {
    let tenths = part.saturating_mul(1000) / total.max(1);
    format!("{}.{}%", tenths / 10, tenths % 10)
}

const fn category_slot_index(cat: Category) -> usize {
    match cat {
        Category::Code => 0,
        Category::AgentScratch => 1,
        Category::Toolchain => 2,
        Category::Synced => 3,
        Category::Git => 4,
        Category::Media => 5,
        Category::Documents => 6,
        Category::Cache => 7,
        Category::Container => 8,
        Category::Other => 9,
    }
}

const CATEGORY_ORDER: [Category; 10] = [
    Category::Code,
    Category::AgentScratch,
    Category::Toolchain,
    Category::Synced,
    Category::Git,
    Category::Media,
    Category::Documents,
    Category::Cache,
    Category::Container,
    Category::Other,
];

fn accumulate_tree_overview(
    node: &Node,
    cat_totals: &mut [(u64, u64); 10],
    hatched_total: &mut u64,
    read_error_dirs: &mut u64,
) {
    if !node.is_dir() {
        if matches!(node.kind, NodeKind::Symlink | NodeKind::Other) {
            return;
        }
        let slot = category_slot_index(node.category);
        cat_totals[slot].0 = cat_totals[slot].0.saturating_add(node.bytes);
        if node.reclaim.is_some() {
            cat_totals[slot].1 = cat_totals[slot].1.saturating_add(node.bytes);
            *hatched_total = hatched_total.saturating_add(node.bytes);
        }
        return;
    }
    if node.read_error {
        *read_error_dirs = read_error_dirs.saturating_add(1);
    }
    for child in &node.children {
        accumulate_tree_overview(
            child,
            cat_totals,
            hatched_total,
            read_error_dirs,
        );
    }
}

fn is_expandable_umbrella_rel(rel_segments: &[&str], node: &Node) -> bool {
    if !node.is_dir() || node.children.is_empty() {
        return false;
    }
    if is_shared_umbrella_reclaim_parent(rel_segments)
        || is_downloads_rel(rel_segments)
    {
        return true;
    }
    if rel_segments.len() <= 2
        && rel_segments
            .last()
            .is_some_and(|seg| seg.eq_ignore_ascii_case(".cache"))
    {
        return true;
    }
    let is_agent_bucket = node.name.eq_ignore_ascii_case("worktrees")
        || node.name.eq_ignore_ascii_case("tries")
        || node.name.eq_ignore_ascii_case("experiments");
    is_agent_bucket
        && (node.category == Category::AgentScratch
            || node.children.iter().any(Node::is_dir))
}

fn is_project_artifact_node(node: &Node) -> bool {
    matches!(
        node.reclaim,
        Some(
            Reclaim::BuildOutput
                | Reclaim::Reinstallable
                | Reclaim::SandboxLayers
                | Reclaim::Snapshots
        )
    ) || is_known_leaf_artifact_dir(&node.name, node)
}

fn project_source_active_modified(parent: &Node) -> Option<i64> {
    let mut stack: Vec<(&Node, usize)> = vec![(parent, 0)];
    let mut newest: Option<i64> = None;
    let mut visited = 0_usize;

    while let Some((node, depth)) = stack.pop() {
        if visited >= 256 || depth > 3 {
            continue;
        }
        for child in &node.children {
            visited += 1;
            if matches!(child.kind, NodeKind::Symlink | NodeKind::Other)
                || child.reclaim.is_some()
                || child.category == Category::Container
                || child.name.eq_ignore_ascii_case(".git")
                || is_known_leaf_artifact_dir(&child.name, child)
            {
                continue;
            }
            if child.modified > 0 {
                newest = Some(
                    newest
                        .map_or(child.modified, |cur| cur.max(child.modified)),
                );
            }
            if child.is_dir() && depth < 3 {
                stack.push((child, depth + 1));
            }
        }
    }
    newest
}

fn format_treemap_overview_block(ptx: &PromptTreeContext<'_>) -> String {
    use std::fmt::Write as _;

    let mut cat_totals = [(0_u64, 0_u64); 10];
    let mut hatched_total = 0_u64;
    let mut read_error_dirs = 0_u64;
    accumulate_tree_overview(
        ptx.tree,
        &mut cat_totals,
        &mut hatched_total,
        &mut read_error_dirs,
    );

    let now_i64 = i64::try_from(ptx.now_secs).unwrap_or(0);
    let worth_total: u64 = insights::worth_a_look(ptx.tree, now_i64, 25)
        .iter()
        .map(|cand| cand.bytes)
        .sum();

    let mut block = String::from(
        "TREEMAP & VOLUME OVERVIEW (live Explore classification & sidebar \
         totals):\n",
    );
    let err_note = if read_error_dirs > 0 {
        format!(", {} unreadable dirs", format_thousands(read_error_dirs))
    } else {
        String::new()
    };
    let _ = writeln!(
        block,
        "- Scanned Root Total: {} across {} files{err_note}",
        human_bytes(ptx.tree.bytes),
        format_thousands(ptx.tree.files),
    );
    let _ = writeln!(
        block,
        "- Hatched Reclaimable Total (Ruum-classified): {} ({} of scan)",
        human_bytes(hatched_total),
        format_pct_tenths(hatched_total, ptx.tree.bytes),
    );
    let _ = writeln!(
        block,
        "- Explore \"Worth a Look\" Sidebar Total: {} ({} of scan)",
        human_bytes(worth_total),
        format_pct_tenths(worth_total, ptx.tree.bytes),
    );

    let mut cats: Vec<(Category, u64, u64)> = CATEGORY_ORDER
        .iter()
        .copied()
        .filter_map(|cat| {
            let (total, hatched) = cat_totals[category_slot_index(cat)];
            (total > 0).then_some((cat, total, hatched))
        })
        .collect();
    cats.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    if !cats.is_empty() {
        block.push_str("- Category Breakdown (Explore legend):\n");
        for (cat, total, hatched) in cats {
            let extra = if cat == Category::Container {
                "; Docker Targets only"
            } else {
                ""
            };
            let _ = writeln!(
                block,
                "  * {}: {} ({}, {} hatched reclaimable{extra})",
                cat.label(),
                human_bytes(total),
                format_pct_tenths(total, ptx.tree.bytes),
                human_bytes(hatched),
            );
        }
    }

    let root_norm = if ptx.is_local {
        crate::removal::normalize(ptx.target_root)
            .to_string_lossy()
            .into_owned()
    } else {
        let raw = ptx.target_root.to_string_lossy();
        normalize_lexical_for_os(&raw, ptx.target_os)
            .unwrap_or_else(|_| raw.into_owned())
    };
    let top_children: Vec<&Node> = ptx
        .tree
        .children
        .iter()
        .filter(|child| {
            child.bytes > 0
                && !matches!(child.kind, NodeKind::Symlink | NodeKind::Other)
                && child.category != Category::Container
                && !path_has_control_chars(Path::new(&*child.name))
        })
        .take(6)
        .collect();
    if !top_children.is_empty() {
        block.push_str("- Top Root Entries (largest blocks on treemap):\n");
        for (idx, child) in top_children.iter().enumerate() {
            let kind = match child.kind {
                NodeKind::Directory => "dir",
                NodeKind::File => "file",
                NodeKind::Symlink => "symlink",
                NodeKind::Other => "other",
            };
            let child_path =
                join_lexical_for_os(&root_norm, &child.name, ptx.target_os);
            let reclaim_note = child.reclaim.map_or_else(String::new, |r| {
                format!(", reclaim: {}", r.label())
            });
            let mod_note = if child.modified > 0 {
                format_relative_age(child.modified, ptx.now_secs)
            } else {
                "n/a".to_owned()
            };
            let err_flag = if child.read_error {
                ", partly unreadable"
            } else {
                ""
            };
            let _ = writeln!(
                block,
                "  {}. {} ({}, {}, category: {}{reclaim_note}, \
                 modified: {mod_note}{err_flag})",
                idx + 1,
                sanitize_prompt_text(&child_path),
                human_bytes(child.bytes),
                kind,
                child.category.label(),
            );
        }
    }
    block.push('\n');
    block
}

fn collect_umbrella_sub_entries(
    ptx: &PromptTreeContext<'_>,
    umbrella_norm: &str,
    umbrella_rel: &[&str],
    umbrella_node: &Node,
) -> Vec<UmbrellaSubEntry> {
    let min_sub_bytes = if ptx.tree.bytes >= LARGE_TREE_THRESHOLD_BYTES {
        16 * 1024 * 1024
    } else {
        1024
    };
    let is_agent_bucket = umbrella_node.name.eq_ignore_ascii_case("worktrees")
        || umbrella_node.name.eq_ignore_ascii_case("tries")
        || umbrella_node.name.eq_ignore_ascii_case("experiments");
    let is_downloads = is_downloads_rel(umbrella_rel);

    let mut raw_subs: Vec<(String, &Node)> = Vec::new();
    for child in &umbrella_node.children {
        if child.bytes < min_sub_bytes
            || matches!(child.kind, NodeKind::Symlink | NodeKind::Other)
        {
            continue;
        }
        if is_agent_bucket && !child.is_dir() {
            continue;
        }
        let mut child_rel = umbrella_rel.to_vec();
        child_rel.push(&child.name);
        if child.is_dir() {
            let pruned = if is_downloads {
                should_prune_personal_dir(&child_rel, child)
            } else {
                should_prune_candidate_dir(&child_rel, child)
            };
            if pruned {
                continue;
            }
        } else if is_downloads && !is_disposable_large_file(&child_rel, child) {
            continue;
        }
        let child_raw =
            join_lexical_for_os(umbrella_norm, &child.name, ptx.target_os);
        let child_norm = if ptx.is_local {
            crate::removal::normalize(Path::new(&child_raw))
                .to_string_lossy()
                .into_owned()
        } else {
            normalize_lexical_for_os(&child_raw, ptx.target_os)
                .unwrap_or(child_raw)
        };
        raw_subs.push((child_norm, child));
        if raw_subs.len() >= 16 {
            break;
        }
    }
    if raw_subs.is_empty() {
        return Vec::new();
    }

    let targets: Vec<crate::removal::Target> = raw_subs
        .iter()
        .map(|(path_str, child)| crate::removal::Target {
            path: PathBuf::from(path_str),
            bytes: child.bytes,
            is_dir: child.is_dir(),
            hidden: child.name.starts_with('.'),
        })
        .collect();

    let safe_targets = if ptx.is_local {
        let adapter = TrashAdapterFactory::create();
        let mut env = TrashEnv::current();
        if let Some(home) = ptx.user_home {
            env.home = Some(home.to_path_buf());
        }
        crate::removal::plan_with_trash_adapter(
            &targets,
            ptx.target_root,
            RemovalMode::Permanent,
            adapter.as_ref(),
            &env,
        )
        .targets
    } else {
        let header = Header::new(
            ptx.target_root.to_path_buf(),
            ptx.user_home.map(Path::to_path_buf),
            platform_for_os(ptx.target_os),
            Some(HostIdentity {
                hostname: "ruum-tree".to_owned(),
                machine_id: None,
            }),
        );
        crate::removal::plan_remote_for_os(&targets, &header, ptx.target_os)
            .targets
    };

    let mut out = Vec::new();
    for safe_t in safe_targets {
        let Some((path_str, child)) =
            raw_subs.iter().find(|(p, _)| Path::new(p) == safe_t.path)
        else {
            continue;
        };
        let modified_secs = if child.modified > 0 {
            Some(child.modified)
        } else if ptx.is_local {
            metadata_unix_times(&safe_t.path).0
        } else {
            None
        };
        let git_summary = (ptx.is_local
            && child.is_dir()
            && (is_agent_bucket || child.category == Category::AgentScratch))
            .then(|| crate::git::state(&safe_t.path).map(|s| s.summary()))
            .flatten();
        let finding = if let Some(r) = child.reclaim {
            r.label().to_owned()
        } else if is_agent_bucket || child.category == Category::AgentScratch {
            "Agent scratch sub-entry".to_owned()
        } else if is_downloads && child.is_dir() {
            "Unpacked download dir".to_owned()
        } else if child.is_dir() {
            "Sub-entry in umbrella".to_owned()
        } else {
            "File in umbrella".to_owned()
        };
        out.push(UmbrellaSubEntry {
            path: path_str.clone(),
            bytes: child.bytes,
            is_dir: child.is_dir(),
            files: child.files,
            modified_secs,
            category: child.category.label(),
            finding,
            git_summary,
        });
        if out.len() >= MAX_UMBRELLA_SUB_ENTRIES {
            break;
        }
    }
    out
}

fn enrich_candidate_from_tree(
    ptx: &PromptTreeContext<'_>,
    cand_path: &Path,
) -> (Option<i64>, bool, Vec<UmbrellaSubEntry>) {
    let root_norm = if ptx.is_local {
        crate::removal::normalize(ptx.target_root)
            .to_string_lossy()
            .into_owned()
    } else {
        let raw = ptx.target_root.to_string_lossy();
        normalize_lexical_for_os(&raw, ptx.target_os)
            .unwrap_or_else(|_| raw.into_owned())
    };
    let cand_raw = cand_path.to_string_lossy();
    let cand_norm = if ptx.is_local {
        crate::removal::normalize(cand_path)
            .to_string_lossy()
            .into_owned()
    } else {
        normalize_lexical_for_os(&cand_raw, ptx.target_os)
            .unwrap_or_else(|_| cand_raw.into_owned())
    };
    let Some(segments) =
        relative_segments_for_os(&cand_norm, &root_norm, ptx.target_os)
    else {
        return (None, false, Vec::new());
    };
    let Some((resolved_norm, node)) =
        resolve_node_in_tree(ptx.tree, &root_norm, &segments, ptx.target_os)
    else {
        return (None, false, Vec::new());
    };
    if is_expandable_umbrella_rel(&segments, node) {
        let subs =
            collect_umbrella_sub_entries(ptx, &resolved_norm, &segments, node);
        return (None, true, subs);
    }
    let project_active = if segments.len() >= 2
        && is_project_artifact_node(node)
        && let Some((_, parent_node)) = resolve_node_in_tree(
            ptx.tree,
            &root_norm,
            &segments[..segments.len() - 1],
            ptx.target_os,
        ) {
        project_source_active_modified(parent_node)
    } else {
        None
    };
    (project_active, false, Vec::new())
}

fn format_volume_space_line(space: Option<SpaceInfo>) -> String {
    let Some(sp) = space.filter(|s| s.total > 0) else {
        return "unknown".to_owned();
    };
    let used_pct = (sp.used_fraction() * 100.0).clamp(0.0, 100.0);
    let free_pct = 100.0 - used_pct;
    if free_pct < 5.0 {
        format!(
            "{} free of {} ({used_pct:.1}% used, CRITICALLY LOW <5% free)",
            human_bytes(sp.available),
            human_bytes(sp.total),
        )
    } else if free_pct <= 20.0 {
        format!(
            "{} free of {} ({used_pct:.1}% used, TIGHT 5%-20% free)",
            human_bytes(sp.available),
            human_bytes(sp.total),
        )
    } else {
        format!(
            "{} free of {} ({used_pct:.1}% used, COMFORTABLE >20% free)",
            human_bytes(sp.available),
            human_bytes(sp.total),
        )
    }
}

const fn tool_os_for_trash_os(os: TrashOs) -> ToolCleanerOs {
    match os {
        TrashOs::MacOs => ToolCleanerOs::MacOs,
        TrashOs::Linux => ToolCleanerOs::Linux,
        TrashOs::Windows => ToolCleanerOs::Windows,
    }
}

fn native_clean_note_for_path(
    path: &Path,
    tree_ctx: Option<&PromptTreeContext<'_>>,
) -> String {
    let (tool_os, tool_env) = match tree_ctx {
        Some(ptx) => {
            let env = if ptx.is_local {
                let mut e = ToolCleanerEnv::current();
                if ptx.user_home.is_some() {
                    e.home = ptx.user_home.map(Path::to_path_buf);
                }
                e
            } else {
                ToolCleanerEnv::with_home(ptx.user_home)
            };
            (tool_os_for_trash_os(ptx.target_os), env)
        }
        None => (ToolCleanerFactory::current_os(), ToolCleanerEnv::current()),
    };
    let adapter = ToolCleanerFactory::create_for(tool_os);
    adapter
        .match_path(path, &tool_env)
        .map_or_else(String::new, |spec| {
            format!(", native_clean: {}", spec.display_command())
        })
}

pub(super) fn format_candidates_block_with_tree(
    candidates: &[ReclaimCandidateSummary],
    now_secs: u64,
    tree_ctx: Option<&PromptTreeContext<'_>>,
) -> String {
    use std::fmt::Write as _;

    let mut cand_block = tree_ctx
        .map_or_else(String::new, |ptx| format_treemap_overview_block(ptx));
    let block_budget = (MAX_SNAPSHOT_BLOCK_BYTES * 3) / 4;

    let (dir_items, file_items): (
        Vec<&ReclaimCandidateSummary>,
        Vec<&ReclaimCandidateSummary>,
    ) = candidates
        .iter()
        .filter(|item| !path_has_control_chars(&item.path))
        .partition(|item| item.is_dir);

    if dir_items.is_empty() && file_items.is_empty() {
        cand_block.push_str(
            "Pre-scanned reclaimable candidates: none matched.\n\
             Inspect top root entries / Downloads only if tools are attached; \
             otherwise return `\"items\": []`.\n",
        );
        return cand_block;
    }

    let mut rendered = 0_usize;
    let total_valid = dir_items.len() + file_items.len();

    if !dir_items.is_empty() {
        cand_block.push_str(
            "WORTH A LOOK & RECLAIMABLE CANDIDATES (Explore sidebar & hatched \
             tiles — PRE-SCANNED RECLAIMABLE CANDIDATES; verify activity, \
             umbrella scope, and git safety):\n",
        );
        for (idx, item) in dir_items.iter().enumerate() {
            let files_note = item.files.map_or_else(String::new, |f| {
                format!(", {} files", format_thousands(f))
            });
            let modified_note = item.modified_secs.map_or_else(
                || "n/a".to_owned(),
                |ts| format_relative_age(ts, now_secs),
            );
            let accessed_note = item.accessed_secs.map_or_else(
                || "n/a".to_owned(),
                |ts| format_relative_age(ts, now_secs),
            );
            let (project_active, is_umbrella, sub_entries) = tree_ctx
                .map_or((None, false, Vec::new()), |ptx| {
                    enrich_candidate_from_tree(ptx, &item.path)
                });
            let active_note = project_active.map_or_else(String::new, |ts| {
                format!(
                    ", project_active_modified: {}",
                    format_relative_age(ts, now_secs)
                )
            });
            let umbrella_tag = if is_umbrella {
                " [UMBRELLA — DO NOT SELECT WHOLE; choose sub-entries below]"
            } else {
                ""
            };
            let source_tag = if item.from_worth_a_look {
                ", source: worth_a_look"
            } else {
                ""
            };
            let git_note = item
                .git_summary
                .as_deref()
                .map(sanitize_prompt_text)
                .filter(|g| !g.is_empty())
                .map_or_else(String::new, |g| format!(", git: {g}"));
            let finding = sanitize_prompt_text(&item.finding);
            let native_note = native_clean_note_for_path(&item.path, tree_ctx);
            let line = format!(
                "{}. {} ({}, dir{files_note}, category: {}, signal: \
                 {finding}{umbrella_tag}{source_tag}{native_note}, modified: \
                 {modified_note}, accessed: \
                 {accessed_note}{active_note}{git_note})\n",
                idx + 1,
                item.path.display(),
                human_bytes(item.bytes),
                item.category,
            );
            if cand_block.len() + line.len() > block_budget {
                let omitted = total_valid.saturating_sub(rendered);
                let _ = writeln!(
                    cand_block,
                    "... ({omitted} additional candidates omitted for budget)"
                );
                cand_block.push('\n');
                return cand_block;
            }
            cand_block.push_str(&line);
            rendered += 1;

            for (sub_idx, sub) in sub_entries.iter().enumerate() {
                if path_has_control_chars(Path::new(&sub.path)) {
                    continue;
                }
                let sub_kind = if sub.is_dir { "dir" } else { "file" };
                let sub_mod = sub.modified_secs.map_or_else(
                    || "n/a".to_owned(),
                    |ts| format_relative_age(ts, now_secs),
                );
                let sub_git = sub
                    .git_summary
                    .as_deref()
                    .map(sanitize_prompt_text)
                    .filter(|g| !g.is_empty())
                    .map_or_else(String::new, |g| format!(", git: {g}"));
                let sub_native =
                    native_clean_note_for_path(Path::new(&sub.path), tree_ctx);
                let sub_line = format!(
                    "   -> {}.{} {} ({}, {sub_kind}, {} files, category: {}, \
                     signal: {}{sub_native}, modified: {sub_mod}{sub_git})\n",
                    idx + 1,
                    sub_idx + 1,
                    sub.path,
                    human_bytes(sub.bytes),
                    format_thousands(sub.files),
                    sub.category,
                    sanitize_prompt_text(&sub.finding),
                );
                if cand_block.len() + sub_line.len() <= block_budget {
                    cand_block.push_str(&sub_line);
                }
            }
        }
        cand_block.push('\n');
    }

    if !file_items.is_empty() {
        cand_block.push_str(
            "STANDALONE LARGE FILES (select with \"mode\": \"trash\" ONLY if \
             clearly a disposable installer, archive, dump, or log):\n",
        );
        for (idx, item) in file_items.iter().enumerate() {
            let modified_note = item.modified_secs.map_or_else(
                || "n/a".to_owned(),
                |ts| format_relative_age(ts, now_secs),
            );
            let accessed_note = item.accessed_secs.map_or_else(
                || "n/a".to_owned(),
                |ts| format_relative_age(ts, now_secs),
            );
            let line = format!(
                "{}. {} ({}, file, category: {}, signal: {}, modified: \
                 {modified_note}, accessed: {accessed_note})\n",
                idx + 1,
                item.path.display(),
                human_bytes(item.bytes),
                item.category,
                sanitize_prompt_text(&item.finding),
            );
            if cand_block.len() + line.len() > block_budget {
                let omitted = total_valid.saturating_sub(rendered);
                let _ = writeln!(
                    cand_block,
                    "... ({omitted} additional candidates omitted for budget)"
                );
                break;
            }
            cand_block.push_str(&line);
            rendered += 1;
        }
        cand_block.push('\n');
    }

    cand_block
}

pub(super) fn format_docker_snapshot_block(
    docker: Option<&DockerUsageSummary>,
    budget_bytes: usize,
) -> String {
    use std::fmt::Write as _;

    let Some(summary) = docker else {
        return String::new();
    };
    let standalone_bc = summary
        .build_cache_reclaimable_bytes
        .max(summary.build_cache.reclaimable_bytes);
    if standalone_bc == 0
        && summary.removable_images.is_empty()
        && summary.stopped_containers.is_empty()
    {
        return String::new();
    }

    let mut block = String::from("DOCKER RECLAIMABLE SNAPSHOT:\n");
    let _ = writeln!(
        block,
        "- Build cache reclaimable: {}",
        human_bytes(standalone_bc)
    );

    let mut sorted_imgs: Vec<&_> = summary.removable_images.iter().collect();
    sorted_imgs.sort_by_key(|img| {
        std::cmp::Reverse(img.unique_bytes.max(img.size_bytes))
    });
    let total_imgs = sorted_imgs.len();
    let mut shown_imgs = 0_usize;
    for img in sorted_imgs.into_iter().take(MAX_DOCKER_IMAGES_IN_PROMPT) {
        let label = if img.dangling {
            "<none>:<none>".to_owned()
        } else {
            format!(
                "{}:{}",
                sanitize_prompt_text(&img.repository),
                sanitize_prompt_text(&img.tag)
            )
        };
        let created = sanitize_prompt_text(&img.created_since);
        let created_part = if created.is_empty() {
            String::new()
        } else {
            format!(", created={created}")
        };
        let line = format!(
            "- Unused image: id={}, ref={}, unique={}, dangling={}{}\n",
            sanitize_prompt_text(&img.id),
            label,
            human_bytes(img.unique_bytes),
            img.dangling,
            created_part,
        );
        if block.len() + line.len() > budget_bytes {
            break;
        }
        block.push_str(&line);
        shown_imgs += 1;
    }
    if total_imgs > shown_imgs {
        let _ = writeln!(
            block,
            "- ... ({} additional unused images omitted)",
            total_imgs - shown_imgs
        );
    }

    let mut sorted_ctrs: Vec<&_> = summary.stopped_containers.iter().collect();
    sorted_ctrs.sort_by_key(|c| std::cmp::Reverse(c.size_bytes));
    let total_ctrs = sorted_ctrs.len();
    let mut shown_ctrs = 0_usize;
    for ctr in sorted_ctrs
        .into_iter()
        .take(MAX_DOCKER_CONTAINERS_IN_PROMPT)
    {
        let status_raw = if ctr.status.trim().is_empty() {
            &ctr.state
        } else {
            &ctr.status
        };
        let line = format!(
            "- Stopped container: id={}, name={}, image={}, status={}, \
             size={}\n",
            sanitize_prompt_text(&ctr.id),
            sanitize_prompt_text(&ctr.name),
            sanitize_prompt_text(&ctr.image),
            sanitize_prompt_text(status_raw),
            human_bytes(ctr.size_bytes),
        );
        if block.len() + line.len() > budget_bytes {
            break;
        }
        block.push_str(&line);
        shown_ctrs += 1;
    }
    if total_ctrs > shown_ctrs {
        let _ = writeln!(
            block,
            "- ... ({} additional stopped containers omitted)",
            total_ctrs - shown_ctrs
        );
    }

    block.push('\n');
    block
}

const fn locale_output_style_note(locale: Locale) -> &'static str {
    match locale {
        Locale::Zh => {
            "- Natural Simplified Chinese: 用自然、地道的中文说明用途与影响，\
             禁止出现“机器可再生”“高空间收益”等机翻腔。示例：“闲置一个多月的 \
             Rust 编译缓存，清理不影响源码，下次构建时会自动重新生成”。"
        }
        Locale::Ja => {
            "- Natural Japanese: 直訳調（「機械的に再生成可能」など）を避け、\
             自然な日本語で用途と削除後の影響（次回ビルド時に再生成、ゴミ箱か\
             ら復元可能など）を説明してください。"
        }
        Locale::Ko => {
            "- Natural Korean: 번역투를 피하고, 자연스러운 한국어로 항목의 \
             용도와 정리 후 영향(다음 빌드 시 자동 재생성, 휴지통 복원 가능 \
             등)을 설명하세요."
        }
        Locale::En => {
            "- Natural English: concise developer/desktop English explaining \
             what the item is and post-cleanup impact without robotic phrasing."
        }
    }
}

pub(crate) fn build_v2_prompt_parts_scoped(
    ctx: &PromptContext<'_>,
    tool_mode: PromptToolMode<'_>,
    system_scope: PromptSystemScope,
    cand_block: &str,
    docker_block: &str,
) -> (String, String) {
    let os_label = os_display_label(ctx.target_os);
    let root_str = sanitize_prompt_text(&ctx.target_root.display().to_string());
    let home_str = ctx.user_home.map_or_else(
        || "unknown".to_owned(),
        |h| sanitize_prompt_text(&h.display().to_string()),
    );
    let volume_str = format_volume_space_line(ctx.volume_space);
    let (lang_label, lang_tag) = ai_output_language_spec(ctx.locale);
    let style_note = locale_output_style_note(ctx.locale);

    let tool_capability_block = match tool_mode {
        PromptToolMode::CliMcp { current_exe } => format!(
            "TOOL ACCESS:\n\
             - Read-only MCP server: `{exe} mcp --read-only` (list_volumes, \
             scan_directory, inspect_subtree, find_reclaimable, \
             check_git_safety, plan_removal). NEVER run `{exe} mcp` directly \
             in bash/shell — only invoke mounted MCP tools.\n\
             - Run 0 tool calls if the Explore overview and candidates below \
             already cover the main wins; inspect `{root_str}` / unverified \
             git or safety checks only when substantial `Other` usage remains.",
            exe = current_exe.display(),
        ),
        PromptToolMode::DirectTools => "TOOL ACCESS:\n\
             - Read-only local tools attached: list_volumes, scan_directory, \
             inspect_subtree, find_reclaimable, check_git_safety, \
             plan_removal.\n\
             - Review the Explore overview & candidates below first (0-3 tool \
             calls only if big unexplained `Other` / `Downloads` usage or \
             git/safety checks remain)."
            .to_owned(),
        PromptToolMode::SnapshotOnly => "TOOL ACCESS:\n\
             - Snapshot-only mode (0 tools). Base everything strictly on \
             the in-memory snapshot below and never invent paths.\n\
             - NEVER select an `[UMBRELLA]` container whole — pick only safe \
             `->` sub-entries below it. Skip generic `Large directory` unless \
             clearly disposable temp/cache/build output."
            .to_owned(),
    };

    let preamble = match system_scope {
        PromptSystemScope::Full => {
            "You are Ruum's senior disk-cleanup advisor. Ground every decision \
             and summary in Ruum's live Explore signals.\n\n"
        }
        PromptSystemScope::CloudDelta => "",
    };

    let instruction = format!(
        "{preamble}SESSION ENVIRONMENT:\n\
         - Target OS: {os_label}\n\
         - Scanned Root: {root_str}\n\
         - User Home: {home_str}\n\
         - Volume Space: {volume_str}\n\n\
         HOW RUUM CLASSIFIES THIS TREE (EXPLORE SIGNALS):\n\
         - 9 Explore legend categories: `Code`, `Agent scratch`, `Toolchains`, \
         `Synced`, `Git`, `Media`, `Documents`, `Cache`, `Containers` (+ \
         `Other`).\n\
         - `signal`/`reclaim`: hatched reclaimables (`trash`, `package store`, \
         `sync history`, `regenerable`, `temporary`, `build output`, \
         `reinstallable`, `sandbox layers`, `snapshots`), sidebar \
         `worktrees`/`stale experiments`, and `Large file`/`Large directory`.\n\
         - `[UMBRELLA]` rows expand safe children as `->` lines; \
         `project_active_modified` shows when nearby source code was edited.\n\
         - `source: worth_a_look` marks deterministically safe \
         reclaimable/scratch findings from Ruum's scanner; treat them as \
         slightly higher-priority reference signals than generic `Large \
         directory` entries, while still applying activity recency, umbrella \
         sub-entry rules, and git safety independently (never mandatory).\n\n\
         {tool_capability_block}\n\n\
         HARD SAFETY BOUNDARIES (STRICT READ-ONLY):\n\
         1. Strict read-only diagnosis: never delete/modify/move files.\n\
         2. Every `path` must stay strictly inside `{root_str}` (never \
         `{root_str}` or `{home_str}` itself, OS/system dirs, mount points, \
         symlinks, `partly unreadable` roots, `.ssh`/`.gnupg`/credentials, \
         `Keychains`, `Application Support`, `AppData\\Roaming`, `~/.config`, \
         `com.apple.*`, Ruum's own data, tool-home roots such as \
         `PNPM_HOME`/`~/.cargo`/`~/.bun`, or dirty/stash/unpushed Git \
         trees).\n\
         3. Never recommend container/VM backing files (`Category: Containers`, \
         `Docker.raw`, `ext4.vhdx`, OrbStack/Colima/Lima/`/var/lib/docker`) or \
         Docker volumes; propose Docker items only via `docker_targets`.\n\
         4. Never select whole umbrella or personal containers (`Library/Caches`, \
         `.cache`, `Library/Logs`, `AppData/Local/Temp`, `Downloads`, \
         `Documents`, `Desktop`, `Pictures`, `Movies`, `Music`, `Synced` cloud \
         drives, `worktrees`, `tries`, `experiments`); pick only safe `->` \
         sub-entries.\n\n\
         HOW TO THINK LIKE A CAREFUL USER (FOUR-TIER DECISION RUBRIC):\n\
         - P1 (`\"mode\": \"permanent\"`): `trash` (emptying Trash), `package \
         store`, `sync history`, `temporary` (>=24h logs/dumps/temp), and \
         Docker `build_cache` / unused `image` / exited `container`.\n\
         - P2 (`\"mode\": \"permanent\"`): non-system `Cache`/`regenerable` \
         app/tool caches (including `->` sub-entries); leave `<24h` active \
         IDE/browser state unless `CRITICALLY LOW <5% free`.\n\
         - P3 (`\"mode\": \"permanent\"`): `build output` / `reinstallable` \
         (`target`, `DerivedData`, `node_modules`, `.venv`, `.next`) judged by \
         `project_active_modified` + pressure: `COMFORTABLE >20% free` -> idle \
         `>=14d`; `TIGHT 5%-20% free` -> idle `>=7d`; `CRITICALLY LOW <5% \
         free` -> stale/large rebuildable caches allowed. Keep active projects \
         safe and note it in `summary`.\n\
         - P4 (`\"mode\": \"trash\"`): expanded `Agent scratch` `->` sub-entries \
         only if `>=14d` AND `git: clean, no stash`; `STANDALONE LARGE FILES` \
         only for clearly disposable installers/archives/logs/dumps.\n\
         - Pick <=12 meaningful space wins (`\"items\": []` if clean); never \
         sum or invent a GiB/MiB total in `summary` (UI calculates verified \
         bytes); explain major non-reclaimable holders (`Media`/`Synced`/`Code`\
         /`Containers`) in `summary`; keep `items[].reason` to 1 natural \
         sentence."
    );

    let docker_schema_note = if docker_block.is_empty() {
        ""
    } else {
        ",\n  \"docker_targets\": [\n    \
         {\"kind\": \"build_cache\"},\n    \
         {\"kind\": \"image\", \"id\": \"sha256:...\"},\n    \
         {\"kind\": \"container\", \"id\": \"...\"}\n  \
         ]"
    };

    let (path_example, windows_path_escape_note) = match ctx.target_os {
        TrashOs::Windows => (
            r"C:\\Users\\name\\AppData\\Local\\Temp\\example",
            "- Windows JSON path escaping: escape every backslash as `\\\\` \
             (e.g. `\"C:\\\\Users\\\\name\\\\AppData\\\\Local\\\\Temp\\\\...\"`) \
             or use forward slashes (`\"C:/Users/name/AppData/Local/Temp/...\"`), \
             and omit trailing backslashes.\n",
        ),
        TrashOs::MacOs | TrashOs::Linux => {
            ("/exact/path/under/scanned/root", "")
        }
    };

    let user_prompt = format!(
        "Analyze reclaimable disk space under `{root_str}` on {os_label}.\n\n\
         {cand_block}\
         {docker_block}\
         OUTPUT LANGUAGE REQUIREMENT:\n\
         - Write `summary` and every `items[].reason` strictly in \
         {lang_label} (`{lang_tag}`).\n\
         {style_note}\n\
         - Keep JSON keys, exact paths, `mode` (`\"trash\"`|`\"permanent\"`), \
         and `docker_targets` IDs exact.\n\
         {windows_path_escape_note}\n\
         Output ONLY a valid JSON object:\n\
         {{\n  \
           \"summary\": \"1-2 natural sentences in {lang_label} reflecting \
         Ruum's overview, active projects kept safe, and main non-reclaimable \
         space if relevant (no summed GiB/MiB total)\",\n  \
           \"items\": [\n    \
             {{\n      \
               \"path\": \"{path_example}\",\n      \
               \"mode\": \"trash\" or \"permanent\",\n      \
               \"reason\": \"1 concise natural sentence in {lang_label}\"\n    \
             }}\n  \
           ]{docker_schema_note}\n\
         }}"
    );

    (instruction, user_prompt)
}

#[cfg(test)]
pub(super) fn build_v2_prompt_parts(
    ctx: &PromptContext<'_>,
    tool_mode: PromptToolMode<'_>,
    cand_block: &str,
    docker_block: &str,
) -> (String, String) {
    build_v2_prompt_parts_scoped(
        ctx,
        tool_mode,
        PromptSystemScope::Full,
        cand_block,
        docker_block,
    )
}

fn format_tree_candidates_block(
    candidates: &TreeCandidates,
    now_secs: u64,
    tree_ctx: Option<&PromptTreeContext<'_>>,
) -> (String, String) {
    let mapped: Vec<ReclaimCandidateSummary> = candidates
        .items
        .iter()
        .map(|item| ReclaimCandidateSummary {
            path: item.path.clone(),
            bytes: item.bytes,
            is_dir: item.is_dir,
            files: item.files,
            modified_secs: item.modified_secs,
            accessed_secs: None,
            category: item.category,
            finding: item.finding.clone(),
            git_summary: None,
            from_worth_a_look: item.from_worth_a_look,
        })
        .collect();
    let cand_block =
        format_candidates_block_with_tree(&mapped, now_secs, tree_ctx);
    let docker_budget = MAX_SNAPSHOT_BLOCK_BYTES
        .saturating_sub(cand_block.len())
        .max(2048);
    let docker_block =
        format_docker_snapshot_block(candidates.docker.as_ref(), docker_budget);
    (cand_block, docker_block)
}

pub(crate) fn build_cli_analysis_prompt_with_context(
    ctx: &PromptContext<'_>,
    current_exe: &Path,
    candidates: &[ReclaimCandidateSummary],
    docker: Option<&DockerUsageSummary>,
    tree: Option<&Node>,
) -> String {
    let tree_ctx = tree.map(|t| PromptTreeContext {
        target_root: ctx.target_root,
        user_home: ctx.user_home,
        tree: t,
        target_os: ctx.target_os,
        is_local: true,
        now_secs: ctx.now_secs,
    });
    let cand_block = format_candidates_block_with_tree(
        candidates,
        ctx.now_secs,
        tree_ctx.as_ref(),
    );
    let docker_budget = MAX_SNAPSHOT_BLOCK_BYTES
        .saturating_sub(cand_block.len())
        .max(2048);
    let docker_block = format_docker_snapshot_block(docker, docker_budget);
    let (instruction, user_prompt) = build_v2_prompt_parts_scoped(
        ctx,
        PromptToolMode::CliMcp { current_exe },
        PromptSystemScope::Full,
        &cand_block,
        &docker_block,
    );
    format!("{instruction}\n\n{user_prompt}")
}

pub(crate) fn build_direct_api_analysis_prompt_parts_with_mode(
    ctx: &PromptContext<'_>,
    tool_mode: PromptToolMode<'_>,
    system_scope: PromptSystemScope,
    candidates: &[ReclaimCandidateSummary],
    docker: Option<&DockerUsageSummary>,
    tree: Option<&Node>,
) -> (String, String) {
    let tree_ctx = tree.map(|t| PromptTreeContext {
        target_root: ctx.target_root,
        user_home: ctx.user_home,
        tree: t,
        target_os: ctx.target_os,
        is_local: true,
        now_secs: ctx.now_secs,
    });
    let cand_block = format_candidates_block_with_tree(
        candidates,
        ctx.now_secs,
        tree_ctx.as_ref(),
    );
    let docker_budget = MAX_SNAPSHOT_BLOCK_BYTES
        .saturating_sub(cand_block.len())
        .max(2048);
    let docker_block = format_docker_snapshot_block(docker, docker_budget);
    build_v2_prompt_parts_scoped(
        ctx,
        tool_mode,
        system_scope,
        &cand_block,
        &docker_block,
    )
}

pub(crate) fn build_direct_api_analysis_prompt_parts_scoped(
    ctx: &PromptContext<'_>,
    system_scope: PromptSystemScope,
    candidates: &[ReclaimCandidateSummary],
    docker: Option<&DockerUsageSummary>,
    tree: Option<&Node>,
) -> (String, String) {
    build_direct_api_analysis_prompt_parts_with_mode(
        ctx,
        PromptToolMode::DirectTools,
        system_scope,
        candidates,
        docker,
        tree,
    )
}

#[cfg(test)]
pub(super) fn build_direct_api_analysis_prompt_with_context(
    ctx: &PromptContext<'_>,
    candidates: &[ReclaimCandidateSummary],
    docker: Option<&DockerUsageSummary>,
    tree: Option<&Node>,
) -> (String, String) {
    build_direct_api_analysis_prompt_parts_scoped(
        ctx,
        PromptSystemScope::Full,
        candidates,
        docker,
        tree,
    )
}

pub(crate) fn build_tree_analysis_prompt_parts_scoped(
    ctx: &PromptContext<'_>,
    tool_mode: PromptToolMode<'_>,
    system_scope: PromptSystemScope,
    candidates: &TreeCandidates,
    tree: Option<&Node>,
) -> (String, String) {
    let tree_ctx = tree.map(|t| PromptTreeContext {
        target_root: ctx.target_root,
        user_home: ctx.user_home,
        tree: t,
        target_os: ctx.target_os,
        is_local: false,
        now_secs: ctx.now_secs,
    });
    let (cand_block, docker_block) = format_tree_candidates_block(
        candidates,
        ctx.now_secs,
        tree_ctx.as_ref(),
    );
    build_v2_prompt_parts_scoped(
        ctx,
        tool_mode,
        system_scope,
        &cand_block,
        &docker_block,
    )
}

pub(crate) fn build_tree_analysis_prompt_parts(
    ctx: &PromptContext<'_>,
    tool_mode: PromptToolMode<'_>,
    candidates: &TreeCandidates,
    tree: Option<&Node>,
) -> (String, String) {
    build_tree_analysis_prompt_parts_scoped(
        ctx,
        tool_mode,
        PromptSystemScope::Full,
        candidates,
        tree,
    )
}

/// Generate the strict read-only diagnostic prompt including pre-scanned items.
#[must_use]
pub fn build_analysis_prompt_with_candidates(
    home_dir: &Path,
    current_exe: &Path,
    candidates: &[ReclaimCandidateSummary],
) -> String {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let ctx = PromptContext {
        target_os: TrashAdapterFactory::current_os(),
        target_root: home_dir,
        user_home: Some(home_dir),
        volume_space: None,
        locale: Locale::En,
        now_secs,
    };
    build_cli_analysis_prompt_with_context(
        &ctx,
        current_exe,
        candidates,
        None,
        None,
    )
}

/// Generate the strict read-only diagnostic prompt for the AI assistant.
#[must_use]
pub fn build_analysis_prompt(home_dir: &Path, current_exe: &Path) -> String {
    build_analysis_prompt_with_candidates(home_dir, current_exe, &[])
}

/// Build an offline/in-memory diagnostic prompt from [`TreeCandidates`] for the
/// target OS (no remote AI CLI or host filesystem probing required).
#[must_use]
pub fn build_tree_analysis_prompt(
    root_path: &Path,
    target_os: TrashOs,
    candidates: &TreeCandidates,
) -> String {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let ctx = PromptContext {
        target_os,
        target_root: root_path,
        user_home: None,
        volume_space: None,
        locale: Locale::En,
        now_secs,
    };
    let (instruction, user_prompt) = build_tree_analysis_prompt_parts(
        &ctx,
        PromptToolMode::SnapshotOnly,
        candidates,
        None,
    );
    format!("{instruction}\n\n{user_prompt}")
}
