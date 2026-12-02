//! Cleanup proposal JSON extraction, safety guard validation, and
//! cross-OS lexical path resolution against an in-memory [`Node`] tree.

use std::fs;
use std::path::{Path, PathBuf};

use crate::classify::Category;
use crate::docker_adapter::{
    DockerCleanTarget, DockerProbeStatus, validate_targets_against_summary,
};
use crate::i18n::{Locale, ai_fallback_proposal_summary, git_dirty_warning};
use crate::identity::HostIdentity;
use crate::remote::Header;
use crate::removal::RemovalMode;
use crate::scan::ScanOptions;
use crate::scan_cache::normalize_local_cache_key;
use crate::trash_adapter::{TrashAdapterFactory, TrashEnv, TrashOs};
use crate::tree::{Node, NodeKind};
use crate::watchdog_config::{CleanupProposal, ProposalItem};

#[derive(serde::Deserialize)]
pub(super) struct RawProposal {
    pub(super) summary: Option<String>,
    #[serde(default)]
    pub(super) items: Vec<RawItem>,
    #[serde(default)]
    pub(super) docker_targets: Vec<serde_json::Value>,
}

#[derive(serde::Deserialize)]
pub(super) struct RawItem {
    pub(super) path: String,
    pub(super) mode: Option<String>,
    pub(super) reason: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum RawDockerTarget {
    BuildCache,
    Image {
        id: String,
        #[serde(default)]
        reference: Option<String>,
        #[serde(default)]
        dangling: bool,
    },
    Container {
        id: String,
        #[serde(default)]
        name: String,
    },
}

impl From<RawDockerTarget> for DockerCleanTarget {
    fn from(raw: RawDockerTarget) -> Self {
        match raw {
            RawDockerTarget::BuildCache => Self::BuildCache,
            RawDockerTarget::Image {
                id,
                reference,
                dangling,
            } => Self::Image {
                id,
                reference,
                dangling,
            },
            RawDockerTarget::Container { id, name } => {
                Self::Container { id, name }
            }
        }
    }
}

/// Check whether a candidate JSON slice is an AI cleanup proposal object.
fn parse_raw_proposal_candidate(slice: &str) -> Option<RawProposal> {
    let val: serde_json::Value = serde_json::from_str(slice).ok()?;
    let obj = val.as_object()?;
    if !obj.contains_key("items")
        && !obj.contains_key("summary")
        && !obj.contains_key("docker_targets")
    {
        return None;
    }
    serde_json::from_value(val).ok()
}

/// Find balanced top-level `{ ... }` spans in `text`, ignoring quoted braces.
fn balanced_json_objects(text: &str) -> Vec<&str> {
    let mut spans = Vec::new();
    let mut depth = 0_usize;
    let mut start_idx = None;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in text.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' if depth > 0 => {
                in_string = true;
            }
            '{' => {
                if depth == 0 {
                    start_idx = Some(idx);
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0
                    && let Some(start) = start_idx.take()
                {
                    spans.push(&text[start..=idx]);
                }
            }
            _ => {}
        }
    }
    spans
}

/// Extract JSON content from AI assistant text, handling Markdown code fences.
#[must_use]
pub fn extract_json(raw: &str) -> Option<&str> {
    let mut fence_pos = 0;
    while let Some(rel) = raw[fence_pos..].find("```json") {
        let content_start = fence_pos + rel + 7;
        if let Some(end_rel) = raw[content_start..].find("```") {
            let candidate = raw[content_start..content_start + end_rel].trim();
            if parse_raw_proposal_candidate(candidate).is_some() {
                return Some(candidate);
            }
            fence_pos = content_start + end_rel + 3;
        } else {
            break;
        }
    }
    if let Some(start) = raw.find("```json") {
        let rest = &raw[start + 7..];
        if let Some(end) = rest.find("```") {
            return Some(rest[..end].trim());
        }
    }
    if let Some(start) = raw.find("```") {
        let rest = &raw[start + 3..];
        if let Some(end) = rest.find("```") {
            let candidate = rest[..end].trim();
            if candidate.starts_with('{') {
                return Some(candidate);
            }
        }
    }
    for span in balanced_json_objects(raw).into_iter().rev() {
        if parse_raw_proposal_candidate(span).is_some() {
            return Some(span.trim());
        }
    }
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if end >= start {
        Some(raw[start..=end].trim())
    } else {
        None
    }
}

/// Parse an AI output string into a [`RawProposal`], unwrapping `"response"`
/// envelopes when the runner wraps its output in metadata JSON.
fn extract_proposal_from_output(raw: &str) -> Result<RawProposal, String> {
    // Try direct JSON or `"response"` envelopes from valid JSON objects first,
    // so escaped ```json blocks inside a JSON string aren't extracted raw.
    for span in balanced_json_objects(raw).into_iter().rev() {
        if let Some(proposal) = parse_raw_proposal_candidate(span) {
            return Ok(proposal);
        }
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(span)
            && let Some(inner) =
                val.get("response").and_then(serde_json::Value::as_str)
            && let Ok(proposal) = extract_proposal_from_output(inner)
        {
            return Ok(proposal);
        }
    }

    if let Some(slice) = extract_json(raw)
        && let Some(proposal) = parse_raw_proposal_candidate(slice)
    {
        return Ok(proposal);
    }

    let snippet = super::first_line_snippet(raw, 140);
    if snippet.is_empty() {
        Err("no valid JSON object found in AI output (empty response)"
            .to_string())
    } else {
        Err(format!(
            "no valid JSON object found in AI output: {snippet}"
        ))
    }
}

/// Measure a single local path using Ruum's canonical scanner (`ruum_core::scan`
/// for non-symlink directories, `ruum_core::scan::measure` for files/links).
fn measure_local_target_bytes(path: &Path) -> u64 {
    let sys_path = crate::removal::host_syscall_path(path);
    let Ok(meta) = fs::symlink_metadata(&sys_path) else {
        return 0;
    };
    let ftype = meta.file_type();
    if !ftype.is_symlink()
        && !crate::removal::is_dir_link(&meta)
        && ftype.is_dir()
    {
        crate::scan::scan(path, ScanOptions::default())
            .map_or(0, |node| node.bytes)
    } else {
        crate::scan::measure(&meta, false)
    }
}

pub(super) const fn sep_for_os(os: TrashOs) -> char {
    match os {
        TrashOs::Windows => '\\',
        TrashOs::MacOs | TrashOs::Linux => '/',
    }
}

pub(super) const fn platform_for_os(os: TrashOs) -> &'static str {
    match os {
        TrashOs::MacOs => "macos",
        TrashOs::Windows => "windows",
        TrashOs::Linux => "linux",
    }
}

pub(super) fn infer_os_from_root(root_path: &Path) -> TrashOs {
    let raw = root_path.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let bytes = stripped.as_bytes();
    if (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || raw.starts_with(r"\\")
    {
        TrashOs::Windows
    } else {
        TrashOs::Linux
    }
}

pub(super) fn join_lexical_for_os(
    base: &str,
    seg: &str,
    os: TrashOs,
) -> String {
    let sep = sep_for_os(os);
    if base.ends_with(sep) {
        format!("{base}{seg}")
    } else {
        format!("{base}{sep}{seg}")
    }
}

pub(super) fn is_lexical_absolute(raw: &str, os: TrashOs) -> bool {
    match os {
        TrashOs::Linux | TrashOs::MacOs => raw.starts_with('/'),
        TrashOs::Windows => {
            let stripped = raw.strip_prefix(r"\\?\").unwrap_or(raw);
            let bytes = stripped.as_bytes();
            bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/')
        }
    }
}

pub(super) fn normalize_lexical_for_os(
    raw: &str,
    os: TrashOs,
) -> Result<String, &'static str> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err("empty or invalid control characters in path");
    }
    match os {
        TrashOs::Linux | TrashOs::MacOs => {
            if !raw.starts_with('/') {
                return Err("path is not absolute for Unix");
            }
            let mut parts: Vec<&str> = Vec::new();
            for seg in raw.split('/') {
                match seg {
                    "" | "." => {}
                    ".." => {
                        parts.pop();
                    }
                    other => parts.push(other),
                }
            }
            if parts.is_empty() {
                Ok("/".to_owned())
            } else {
                Ok(format!("/{}", parts.join("/")))
            }
        }
        TrashOs::Windows => {
            let stripped = raw.strip_prefix(r"\\?\").unwrap_or(raw);
            let bytes = stripped.as_bytes();
            if bytes.len() < 3
                || !bytes[0].is_ascii_alphabetic()
                || bytes[1] != b':'
                || !matches!(bytes[2], b'\\' | b'/')
            {
                return Err("path is not absolute for Windows");
            }
            let drive = bytes[0].to_ascii_uppercase() as char;
            let mut parts: Vec<&str> = Vec::new();
            for seg in stripped[3..].split(['\\', '/']) {
                match seg {
                    "" | "." => {}
                    ".." => {
                        parts.pop();
                    }
                    other => parts.push(other),
                }
            }
            if parts.is_empty() {
                Ok(format!("{drive}:\\"))
            } else {
                Ok(format!("{drive}:\\{}", parts.join("\\")))
            }
        }
    }
}

pub(super) fn relative_segments_for_os<'a>(
    resolved_norm: &'a str,
    root_norm: &str,
    os: TrashOs,
) -> Option<Vec<&'a str>> {
    match os {
        TrashOs::Linux | TrashOs::MacOs => {
            if resolved_norm == root_norm {
                return Some(Vec::new());
            }
            if root_norm == "/" {
                let tail = resolved_norm.strip_prefix('/')?;
                return Some(
                    tail.split('/').filter(|s| !s.is_empty()).collect(),
                );
            }
            let prefix = format!("{root_norm}/");
            let rest = if os == TrashOs::MacOs {
                let rest = resolved_norm.get(root_norm.len()..)?;
                if !resolved_norm
                    .get(..root_norm.len())?
                    .eq_ignore_ascii_case(root_norm)
                    || !rest.starts_with('/')
                {
                    return None;
                }
                &rest[1..]
            } else {
                resolved_norm.strip_prefix(&prefix)?
            };
            Some(rest.split('/').filter(|s| !s.is_empty()).collect())
        }
        TrashOs::Windows => {
            if resolved_norm.eq_ignore_ascii_case(root_norm) {
                return Some(Vec::new());
            }
            if root_norm.len() == 3 && root_norm.ends_with(":\\") {
                if !resolved_norm
                    .get(..3)
                    .is_some_and(|p| p.eq_ignore_ascii_case(root_norm))
                {
                    return None;
                }
                let tail = &resolved_norm[3..];
                return Some(
                    tail.split('\\').filter(|s| !s.is_empty()).collect(),
                );
            }
            if !resolved_norm
                .get(..root_norm.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(root_norm))
            {
                return None;
            }
            let tail =
                resolved_norm.get(root_norm.len()..)?.strip_prefix('\\')?;
            Some(tail.split('\\').filter(|s| !s.is_empty()).collect())
        }
    }
}

pub(super) fn find_child_for_os<'a>(
    parent: &'a Node,
    segment: &str,
    os: TrashOs,
) -> Option<&'a Node> {
    if let Some(exact) = parent.children.iter().find(|c| &*c.name == segment) {
        return Some(exact);
    }
    match os {
        TrashOs::Linux => None,
        TrashOs::MacOs | TrashOs::Windows => parent
            .children
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(segment)),
    }
}

pub(super) fn resolve_node_in_tree<'a>(
    tree: &'a Node,
    root_norm: &str,
    segments: &[&str],
    os: TrashOs,
) -> Option<(String, &'a Node)> {
    if segments.is_empty() || tree.kind == NodeKind::Symlink {
        return None;
    }
    let mut current = tree;
    let mut canonical = root_norm.to_owned();
    for (idx, seg) in segments.iter().enumerate() {
        if !current.is_dir() {
            return None;
        }
        let child = find_child_for_os(current, seg, os)?;
        if child.kind == NodeKind::Symlink || child.kind == NodeKind::Other {
            return None;
        }
        canonical = join_lexical_for_os(&canonical, &child.name, os);
        if idx + 1 < segments.len() && !child.is_dir() {
            return None;
        }
        current = child;
    }
    Some((canonical, current))
}

pub(super) fn path_from_crumbs_for_os<'a>(
    root_norm: &str,
    tree: &'a Node,
    crumbs: &[usize],
    os: TrashOs,
) -> Option<(String, &'a Node)> {
    let mut current = tree;
    let mut full = root_norm.to_owned();
    for &idx in crumbs {
        let child = current.children.get(idx)?;
        if child.kind == NodeKind::Symlink
            || child.kind == NodeKind::Other
            || child.category == Category::Container
        {
            return None;
        }
        full = join_lexical_for_os(&full, &child.name, os);
        current = child;
    }
    Some((full, current))
}

/// Validate an AI proposal purely in memory against a scanned [`Node`] tree,
/// [`DockerProbeStatus`], and explicit target [`TrashOs`] without touching the
/// host filesystem.
pub fn validate_proposal_against_tree(
    raw_output: &str,
    root_path: &Path,
    home_path: Option<&Path>,
    tree: &Node,
    docker: &DockerProbeStatus,
    target_os: TrashOs,
    now_secs: u64,
) -> Result<CleanupProposal, String> {
    validate_proposal_against_tree_with_locale(
        raw_output,
        root_path,
        home_path,
        tree,
        docker,
        target_os,
        Locale::En,
        now_secs,
    )
}

/// Validate an AI proposal purely in memory with an explicit UI [`Locale`] for
/// localized fallback summaries.
#[allow(
    clippy::too_many_arguments,
    reason = "in-memory validation needs explicit root, home, tree, docker, target OS, locale, and timestamp"
)]
pub fn validate_proposal_against_tree_with_locale(
    raw_output: &str,
    root_path: &Path,
    home_path: Option<&Path>,
    tree: &Node,
    docker: &DockerProbeStatus,
    target_os: TrashOs,
    locale: Locale,
    now_secs: u64,
) -> Result<CleanupProposal, String> {
    let parsed = extract_proposal_from_output(raw_output)?;

    let root_raw = root_path
        .to_str()
        .ok_or_else(|| "root path is not valid UTF-8".to_owned())?;
    let root_norm = normalize_lexical_for_os(root_raw, target_os)
        .map_err(|err| format!("invalid root path: {err}"))?;
    let home_norm = home_path
        .and_then(Path::to_str)
        .and_then(|s| normalize_lexical_for_os(s, target_os).ok());

    let mut candidate_targets = Vec::new();
    let mut item_meta: Vec<(String, RemovalMode, Option<String>)> = Vec::new();

    for item in parsed.items {
        let raw_item = item.path.trim();
        if raw_item.is_empty() || raw_item.chars().any(char::is_control) {
            continue;
        }
        let resolved_input = if is_lexical_absolute(raw_item, target_os) {
            raw_item.to_owned()
        } else {
            join_lexical_for_os(&root_norm, raw_item, target_os)
        };
        let Ok(resolved_norm) =
            normalize_lexical_for_os(&resolved_input, target_os)
        else {
            continue;
        };
        let Some(segments) =
            relative_segments_for_os(&resolved_norm, &root_norm, target_os)
        else {
            continue;
        };
        let Some((canonical_path, node)) =
            resolve_node_in_tree(tree, &root_norm, &segments, target_os)
        else {
            continue;
        };

        let mode = match item.mode.as_deref() {
            Some("permanent") => RemovalMode::Permanent,
            _ => RemovalMode::Trash,
        };
        let hidden = node.name.starts_with('.');
        candidate_targets.push(crate::removal::Target {
            path: PathBuf::from(&canonical_path),
            bytes: node.bytes,
            is_dir: node.is_dir(),
            hidden,
        });
        item_meta.push((canonical_path, mode, item.reason));
    }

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
        &candidate_targets,
        &synthetic_header,
        target_os,
    );

    let mut proposal_items = Vec::new();
    for target in safe_plan.targets {
        let target_str = target.path.to_string_lossy();
        let meta_opt = item_meta.iter().find(|(p, ..)| {
            if target_os == TrashOs::Linux {
                p == target_str.as_ref()
            } else {
                p.eq_ignore_ascii_case(target_str.as_ref())
            }
        });
        let mode = meta_opt.map_or(RemovalMode::Trash, |(_, m, _)| *m);
        let reason = meta_opt.and_then(|(.., r)| r.clone());
        proposal_items.push(ProposalItem::new(
            target.path,
            target.bytes,
            mode,
            reason,
            None,
        ));
    }

    let raw_docker_targets: Vec<DockerCleanTarget> = parsed
        .docker_targets
        .into_iter()
        .filter_map(|v| serde_json::from_value::<RawDockerTarget>(v).ok())
        .map(DockerCleanTarget::from)
        .collect();
    let docker_targets = match docker {
        DockerProbeStatus::Available(summary) => {
            validate_targets_against_summary(&raw_docker_targets, summary)
        }
        DockerProbeStatus::NotInstalled
        | DockerProbeStatus::DaemonStopped
        | DockerProbeStatus::PermissionDenied { .. } => Vec::new(),
    };

    Ok(CleanupProposal {
        timestamp_secs: now_secs,
        summary: parsed.summary.unwrap_or_else(|| {
            ai_fallback_proposal_summary(
                proposal_items.len() + docker_targets.len(),
                locale,
            )
        }),
        items: proposal_items,
        docker_targets,
        root_path: Some(PathBuf::from(&root_norm)),
    })
}

/// Parse an AI response, enforcing [`crate::removal::plan`] and Git checks.
pub fn parse_and_validate_proposal(
    raw_output: &str,
    home_dir: &Path,
    now_secs: u64,
) -> Result<CleanupProposal, String> {
    parse_and_validate_proposal_full(
        raw_output,
        home_dir,
        None,
        &DockerProbeStatus::NotInstalled,
        Locale::En,
        now_secs,
        crate::removal::is_trash_target,
    )
}

#[cfg(test)]
pub(super) fn parse_and_validate_proposal_with(
    raw_output: &str,
    home_dir: &Path,
    now_secs: u64,
    is_trash: impl Fn(&Path) -> bool,
) -> Result<CleanupProposal, String> {
    parse_and_validate_proposal_full(
        raw_output,
        home_dir,
        None,
        &DockerProbeStatus::NotInstalled,
        Locale::En,
        now_secs,
        is_trash,
    )
}

/// Parse and validate a local AI response against `target_root`, optional
/// `user_home` removal guards, local [`DockerProbeStatus`], and UI [`Locale`].
pub fn parse_and_validate_proposal_full(
    raw_output: &str,
    target_root: &Path,
    user_home: Option<&Path>,
    docker: &DockerProbeStatus,
    locale: Locale,
    now_secs: u64,
    is_trash: impl Fn(&Path) -> bool,
) -> Result<CleanupProposal, String> {
    parse_and_validate_proposal_with_tree(
        raw_output,
        target_root,
        user_home,
        None,
        docker,
        locale,
        now_secs,
        is_trash,
    )
}

/// Parse and validate a local AI response against `target_root`.
///
/// Reuses bytes from `existing_tree` whenever present and enforces removal
/// guards **before** measuring any uncached surviving path via
/// [`crate::scan::scan`].
#[allow(
    clippy::too_many_arguments,
    reason = "preserves parity with `parse_and_validate_proposal_full` plus optional tree"
)]
pub fn parse_and_validate_proposal_with_tree(
    raw_output: &str,
    target_root: &Path,
    user_home: Option<&Path>,
    existing_tree: Option<&Node>,
    docker: &DockerProbeStatus,
    locale: Locale,
    now_secs: u64,
    is_trash: impl Fn(&Path) -> bool,
) -> Result<CleanupProposal, String> {
    let parsed = extract_proposal_from_output(raw_output)?;
    let normalized_root = crate::removal::normalize(target_root);
    let root_str = normalized_root.to_string_lossy();
    let canon_root = normalize_local_cache_key(&normalized_root);
    let canon_root_str = canon_root.to_string_lossy();
    let current_os = TrashAdapterFactory::current_os();

    let mut candidate_targets = Vec::new();
    let mut item_meta = Vec::new();

    for item in parsed.items {
        let raw_p = PathBuf::from(&item.path);
        let resolved = if raw_p.is_absolute() {
            raw_p
        } else {
            normalized_root.join(raw_p)
        };
        let normalized = crate::removal::normalize(&resolved);

        let sys_path = crate::removal::host_syscall_path(&normalized);
        let Ok(meta) = fs::symlink_metadata(&sys_path) else {
            // Drop paths that do not exist on disk.
            continue;
        };

        let ftype = meta.file_type();
        let is_symlink =
            ftype.is_symlink() || crate::removal::is_dir_link(&meta);
        let is_dir = !is_symlink && ftype.is_dir();
        let hidden = normalized
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('.'));

        let cached_bytes =
            if is_symlink {
                None
            } else {
                existing_tree.and_then(|tree| {
                    let norm_str = normalized.to_string_lossy();
                    let segments = relative_segments_for_os(
                        &norm_str, &root_str, current_os,
                    )
                    .map(|segs| {
                        segs.into_iter().map(str::to_owned).collect::<Vec<_>>()
                    })
                    .or_else(|| {
                        let canon_item = normalize_local_cache_key(&normalized);
                        let canon_item_str = canon_item.to_string_lossy();
                        relative_segments_for_os(
                            &canon_item_str,
                            &canon_root_str,
                            current_os,
                        )
                        .map(|segs| {
                            segs.into_iter()
                                .map(str::to_owned)
                                .collect::<Vec<_>>()
                        })
                    })?;
                    if segments.is_empty() {
                        return None;
                    }
                    let mut current = tree;
                    for seg in &segments {
                        if !current.is_dir() {
                            return None;
                        }
                        current = find_child_for_os(current, seg, current_os)?;
                    }
                    (current.is_dir() == is_dir).then_some(current.bytes)
                })
            };

        let (bytes, needs_measure) =
            cached_bytes.map_or((0, true), |b| (b, false));

        let mode = match item.mode.as_deref() {
            Some("permanent") => RemovalMode::Permanent,
            _ => RemovalMode::Trash,
        };

        candidate_targets.push(crate::removal::Target {
            path: normalized.clone(),
            bytes,
            is_dir,
            hidden,
        });

        item_meta.push((normalized, mode, item.reason, needs_measure));
    }

    // Safety gate FIRST: judge targets against the analyzed root and user home
    // before performing any disk measurement on uncached directories.
    let adapter = TrashAdapterFactory::create();
    let mut env = TrashEnv::current();
    if let Some(home) = user_home {
        env.home = Some(home.to_path_buf());
    }
    let safe_plan = crate::removal::plan_with_trash_adapter(
        &candidate_targets,
        &normalized_root,
        RemovalMode::Permanent,
        adapter.as_ref(),
        &env,
    );

    let mut proposal_items = Vec::new();
    for target in safe_plan.targets {
        let meta_opt = item_meta.iter().find(|(p, ..)| p == &target.path);
        let requested_mode =
            meta_opt.map_or(RemovalMode::Trash, |(_, m, _, _)| *m);
        let mode = if is_trash(&target.path) {
            RemovalMode::Permanent
        } else {
            requested_mode
        };
        let reason = meta_opt.and_then(|(_, _, r, _)| r.clone());
        let needs_measure = meta_opt.is_some_and(|(.., m)| *m);
        let bytes = if needs_measure {
            measure_local_target_bytes(&target.path)
        } else {
            target.bytes
        };

        let git_warning = crate::git::state(&target.path).and_then(|st| {
            if st.is_clean() {
                None
            } else {
                Some(git_dirty_warning(&st.summary_in(locale), locale))
            }
        });

        proposal_items.push(ProposalItem::new(
            target.path,
            bytes,
            mode,
            reason,
            git_warning,
        ));
    }

    let raw_docker_targets: Vec<DockerCleanTarget> = parsed
        .docker_targets
        .into_iter()
        .filter_map(|v| serde_json::from_value::<RawDockerTarget>(v).ok())
        .map(DockerCleanTarget::from)
        .collect();
    let docker_targets = match docker {
        DockerProbeStatus::Available(summary) => {
            validate_targets_against_summary(&raw_docker_targets, summary)
        }
        DockerProbeStatus::NotInstalled
        | DockerProbeStatus::DaemonStopped
        | DockerProbeStatus::PermissionDenied { .. } => Vec::new(),
    };

    Ok(CleanupProposal {
        timestamp_secs: now_secs,
        summary: parsed.summary.unwrap_or_else(|| {
            ai_fallback_proposal_summary(
                proposal_items.len() + docker_targets.len(),
                locale,
            )
        }),
        items: proposal_items,
        docker_targets,
        root_path: Some(normalized_root),
    })
}
