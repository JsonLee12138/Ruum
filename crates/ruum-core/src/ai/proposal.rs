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

/// Structured diagnostic metadata captured when AI proposal JSON parsing fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalParseDiagnostics {
    /// Parsing stage where extraction failed (e.g. `json_syntax`, `json_eof`,
    /// `missing_proposal_keys`, `invalid_proposal_items`, `no_json_object`,
    /// `empty_output`).
    pub parse_stage: &'static str,
    /// `serde_json` error category when a JSON parser error occurred.
    pub serde_error_kind: Option<&'static str>,
    /// 1-based line number from `serde_json::Error`, if available.
    pub line: Option<usize>,
    /// 1-based column number from `serde_json::Error`, if available.
    pub column: Option<usize>,
    /// Total byte length of the raw AI output string.
    pub output_len: usize,
    /// Whether an unescaped Windows drive backslash pattern was detected.
    pub has_unescaped_win_backslash: bool,
    /// Compact whitespace-flattened single-line snippet around the error site.
    pub snippet: String,
    /// Concise human-readable error message (prefixed with root cause).
    pub message: String,
}

impl ProposalParseDiagnostics {
    /// Priority used to keep the most informative failure across candidates.
    fn priority(&self) -> u8 {
        match self.parse_stage {
            "invalid_proposal_items" => 5,
            "json_eof" => 4,
            "json_syntax" => 3,
            "missing_proposal_keys" => 2,
            "no_json_object" => 1,
            _ => 0,
        }
    }
}

/// Error returned by detailed proposal validation entrypoints, preserving
/// structured parse diagnostics when failure occurred during JSON extraction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProposalValidationError {
    pub(crate) message: String,
    pub(crate) parse_diagnostics: Option<Box<ProposalParseDiagnostics>>,
}

impl ProposalValidationError {
    fn from_parse(diag: Box<ProposalParseDiagnostics>) -> Self {
        Self {
            message: diag.message.clone(),
            parse_diagnostics: Some(diag),
        }
    }

    const fn other(message: String) -> Self {
        Self {
            message,
            parse_diagnostics: None,
        }
    }

    /// Capture structured diagnostics to sanitized Sentry (no-op when disabled)
    /// and format the user-facing error message, upgrading proposal parse
    /// failures into an explicit `truncated (max_tokens)` diagnostic when the
    /// model hit its token limit on the final turn.
    pub(crate) fn report_and_into_message(
        self,
        provider: &str,
        api_protocol: Option<&str>,
        model: &str,
        finish_reason: Option<ruum_adk::FinishReason>,
        tool_calls_made: usize,
    ) -> String {
        let finish_reason_label = finish_reason.map(|fr| match fr {
            ruum_adk::FinishReason::MaxTokens => "max_tokens",
            ruum_adk::FinishReason::Stop => "stop",
            ruum_adk::FinishReason::Safety => "safety",
            ruum_adk::FinishReason::Recitation => "recitation",
            ruum_adk::FinishReason::Other => "other",
        });
        if let Some(ref diag) = self.parse_diagnostics {
            crate::telemetry::capture_ai_proposal_parse_failure(
                &crate::telemetry::AiParseFailureContext {
                    provider,
                    api_protocol,
                    model,
                    finish_reason: finish_reason_label,
                    tool_calls_made,
                    diagnostics: diag,
                },
            );
        }
        if finish_reason == Some(ruum_adk::FinishReason::MaxTokens)
            && let Some(ref diag) = self.parse_diagnostics
        {
            return match (diag.parse_stage, diag.line, diag.column) {
                ("json_eof", Some(line), Some(col)) => format!(
                    "truncated (max_tokens) at line {line} col {col}: {}",
                    diag.snippet
                ),
                _ => format!("truncated (max_tokens): {}", diag.message),
            };
        }
        self.message
    }
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    let opt = <Option<T> as serde::Deserialize>::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

#[derive(serde::Deserialize)]
struct RawProposalWire {
    summary: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    items: Vec<serde_json::Value>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    docker_targets: Vec<serde_json::Value>,
}

pub(super) struct RawProposal {
    pub(super) summary: Option<String>,
    pub(super) items: Vec<RawItem>,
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

fn serde_error_kind_label(err: &serde_json::Error) -> &'static str {
    match err.classify() {
        serde_json::error::Category::Io => "io",
        serde_json::error::Category::Syntax => "syntax",
        serde_json::error::Category::Data => "data",
        serde_json::error::Category::Eof => "eof",
    }
}

fn strip_serde_line_col(err: &serde_json::Error) -> String {
    let msg = err.to_string();
    if let Some(pos) = msg.rfind(" at line ") {
        msg[..pos].to_owned()
    } else {
        msg
    }
}

/// Detect whether `raw` appears to contain unescaped Windows drive backslashes
/// (e.g. `C:\Users` instead of `C:\\Users`).
fn contains_unescaped_windows_backslash(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && bytes[i + 2] == b'\\'
        {
            let next_is_backslash = bytes.get(i + 3) == Some(&b'\\');
            if !next_is_backslash {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Flatten `text` into a single whitespace-collapsed line bounded to
/// `max_chars`, centered around 1-based `(line, col)` when provided.
fn flatten_snippet_around(
    text: &str,
    line: Option<usize>,
    col: Option<usize>,
    max_chars: usize,
) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let (window, clipped_start) = match (line, col) {
        (Some(target_line), Some(target_col)) if target_line > 0 => {
            let mut offset = 0_usize;
            let mut current_line = 1_usize;
            for seg in text.split_inclusive('\n') {
                if current_line == target_line {
                    let col_offset = seg
                        .char_indices()
                        .nth(target_col.saturating_sub(1))
                        .map_or(seg.len(), |(idx, _)| idx);
                    offset = (offset + col_offset).min(text.len());
                    break;
                }
                offset += seg.len();
                current_line += 1;
            }
            if current_line < target_line {
                offset = text.len();
            }

            let char_offsets: Vec<usize> =
                text.char_indices().map(|(i, _)| i).collect();
            let pos_idx = char_offsets.partition_point(|&b| b < offset);
            let total_chars = char_offsets.len();
            // Keep roughly one-third of the budget before the error site so
            // the failing token and following context stay visible after
            // whitespace flattening.
            let (start_ci, end_ci) = if pos_idx >= total_chars {
                (total_chars.saturating_sub(max_chars * 2), total_chars)
            } else {
                let before = (max_chars / 3).max(16);
                let after = max_chars.saturating_mul(2);
                (
                    pos_idx.saturating_sub(before),
                    (pos_idx + after).min(total_chars),
                )
            };
            let start_b =
                char_offsets.get(start_ci).copied().unwrap_or(text.len());
            let end_b = char_offsets.get(end_ci).copied().unwrap_or(text.len());
            (&text[start_b..end_b], start_ci > 0)
        }
        _ => (text, false),
    };

    let cleaned = crate::ai_cli::clean_terminal_line(window);
    let mut flat = String::with_capacity(max_chars.min(cleaned.len()) + 4);
    let mut prev_ws = true;
    for ch in cleaned.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                flat.push(' ');
                prev_ws = true;
            }
        } else if !ch.is_control() {
            flat.push(ch);
            prev_ws = false;
        }
    }
    let trimmed = flat.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = if clipped_start {
        format!("…{trimmed}")
    } else {
        trimmed.to_owned()
    };
    if out.chars().count() > max_chars {
        let mut cut: String =
            out.chars().take(max_chars.saturating_sub(1)).collect();
        cut.push('…');
        out = cut;
    }
    out
}

/// Check whether `slice` starts with a Windows drive (`C:\`) or extended
/// (`\\?\`) path prefix.
fn is_windows_path_prefix(slice: &str) -> bool {
    let bytes = slice.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes[2] == b'\\')
        || slice.starts_with(r"\\?\")
}

/// Look ahead from `after_quote` skipping horizontal whitespace; returns
/// `true` when the next token is a JSON structural terminator or line break.
fn followed_by_json_delimiter_or_eol(after_quote: &str) -> bool {
    for ch in after_quote.chars() {
        if matches!(ch, ' ' | '\t') {
            continue;
        }
        return matches!(ch, ',' | '}' | ']' | '\r' | '\n');
    }
    true
}

/// Check whether a candidate JSON slice is an AI cleanup proposal object,
/// returning structured failure diagnostics instead of swallowing errors.
fn parse_raw_proposal_candidate_detailed(
    slice: &str,
    raw_len: usize,
    has_win_bs: bool,
) -> Result<RawProposal, Box<ProposalParseDiagnostics>> {
    let val: serde_json::Value = match serde_json::from_str(slice) {
        Ok(v) => v,
        Err(err) => {
            let line = err.line();
            let col = err.column();
            let kind = serde_error_kind_label(&err);
            let snippet =
                flatten_snippet_around(slice, Some(line), Some(col), 72);
            let (parse_stage, message) = if err.is_eof() {
                (
                    "json_eof",
                    format!(
                        "truncated JSON (unexpected EOF at line {line} col {col}): {snippet}"
                    ),
                )
            } else {
                let reason = strip_serde_line_col(&err);
                (
                    "json_syntax",
                    format!(
                        "JSON syntax error at line {line} col {col}: {reason} | {snippet}"
                    ),
                )
            };
            return Err(Box::new(ProposalParseDiagnostics {
                parse_stage,
                serde_error_kind: Some(kind),
                line: Some(line),
                column: Some(col),
                output_len: raw_len,
                has_unescaped_win_backslash: has_win_bs,
                snippet,
                message,
            }));
        }
    };

    let Some(obj) = val.as_object() else {
        let snippet = flatten_snippet_around(slice, None, None, 96);
        return Err(Box::new(ProposalParseDiagnostics {
            parse_stage: "missing_proposal_keys",
            serde_error_kind: None,
            line: None,
            column: None,
            output_len: raw_len,
            has_unescaped_win_backslash: has_win_bs,
            message: format!("missing proposal keys: {snippet}"),
            snippet,
        }));
    };
    if !obj.contains_key("items")
        && !obj.contains_key("summary")
        && !obj.contains_key("docker_targets")
    {
        let snippet = flatten_snippet_around(slice, None, None, 96);
        return Err(Box::new(ProposalParseDiagnostics {
            parse_stage: "missing_proposal_keys",
            serde_error_kind: None,
            line: None,
            column: None,
            output_len: raw_len,
            has_unescaped_win_backslash: has_win_bs,
            message: format!("missing proposal keys: {snippet}"),
            snippet,
        }));
    }

    let wire: RawProposalWire = match serde_json::from_value(val) {
        Ok(w) => w,
        Err(err) => {
            let reason = strip_serde_line_col(&err);
            let snippet = flatten_snippet_around(slice, None, None, 72);
            return Err(Box::new(ProposalParseDiagnostics {
                parse_stage: "invalid_proposal_items",
                serde_error_kind: Some(serde_error_kind_label(&err)),
                line: None,
                column: None,
                output_len: raw_len,
                has_unescaped_win_backslash: has_win_bs,
                message: format!(
                    "invalid proposal items: {reason} | {snippet}"
                ),
                snippet,
            }));
        }
    };

    let raw_item_count = wire.items.len();
    let mut parsed_items = Vec::with_capacity(raw_item_count);
    let mut first_item_err: Option<String> = None;
    for raw_item in wire.items {
        match serde_json::from_value::<RawItem>(raw_item) {
            Ok(item) => parsed_items.push(item),
            Err(err) => {
                if first_item_err.is_none() {
                    first_item_err = Some(strip_serde_line_col(&err));
                }
            }
        }
    }
    // Never treat a non-empty `items` array whose entries all failed to
    // deserialize as an empty cleanup proposal.
    if raw_item_count > 0 && parsed_items.is_empty() {
        let reason =
            first_item_err.unwrap_or_else(|| "all items malformed".to_owned());
        let snippet = flatten_snippet_around(slice, None, None, 72);
        return Err(Box::new(ProposalParseDiagnostics {
            parse_stage: "invalid_proposal_items",
            serde_error_kind: Some("data"),
            line: None,
            column: None,
            output_len: raw_len,
            has_unescaped_win_backslash: has_win_bs,
            message: format!("invalid proposal items: {reason} | {snippet}"),
            snippet,
        }));
    }

    Ok(RawProposal {
        summary: wire.summary,
        items: parsed_items,
        docker_targets: wire.docker_targets,
    })
}

/// Check whether a candidate JSON slice is a valid AI cleanup proposal object.
fn parse_raw_proposal_candidate(slice: &str) -> Option<RawProposal> {
    parse_raw_proposal_candidate_detailed(slice, slice.len(), false).ok()
}

/// Find balanced top-level `{ ... }` spans in `text`, ignoring quoted braces.
fn balanced_json_objects(text: &str) -> Vec<&str> {
    balanced_json_objects_inner(text, false)
}

/// Tolerant top-level `{ ... }` scanner used only during fallback recovery:
/// recognizes an unescaped trailing `\` before `"` in Windows drive paths
/// (e.g. `"C:\Users\name\",`) so quote parity is preserved.
fn balanced_json_objects_tolerant(text: &str) -> Vec<&str> {
    balanced_json_objects_inner(text, true)
}

fn balanced_json_objects_inner(
    text: &str,
    tolerate_win_trailing_bs: bool,
) -> Vec<&str> {
    let mut spans = Vec::new();
    let mut depth = 0_usize;
    let mut start_idx = None;
    let mut in_string = false;
    let mut escaped = false;
    let mut string_is_win_path = false;

    for (idx, ch) in text.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                let rest = &text[idx + 1..];
                if tolerate_win_trailing_bs
                    && string_is_win_path
                    && let Some(after_quote) = rest.strip_prefix('"')
                    && followed_by_json_delimiter_or_eol(after_quote)
                {
                    // Trailing single backslash in a Windows path: leave
                    // `escaped = false` so the immediately following `"` closes
                    // the string literal instead of flipping quote tracking.
                    continue;
                }
                escaped = true;
            } else if ch == '"' {
                in_string = false;
                string_is_win_path = false;
            }
            continue;
        }
        match ch {
            '"' if depth > 0 => {
                in_string = true;
                string_is_win_path = tolerate_win_trailing_bs
                    && is_windows_path_prefix(&text[idx + 1..]);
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

#[derive(Debug)]
enum RepairContainer {
    Object {
        expect_key: bool,
        current_key: Option<String>,
    },
    Array,
}

fn has_four_hex_digits(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 4 && bytes[..4].iter().all(u8::is_ascii_hexdigit)
}

fn next_non_ws_is_closing_delim(rest: &str) -> bool {
    rest.chars()
        .find(|c| !c.is_whitespace())
        .is_some_and(|c| matches!(c, '}' | ']'))
}

/// String-aware fallback JSON repair invoked ONLY after strict parsing fails.
///
/// - Inside `"path"` string values: escapes every unescaped single backslash
///   (including `\U`, `\t`, `\n`, `\r`, `\b`, `\f`, and trailing `\`) while
///   preserving already-escaped `\\` pairs and valid `\uXXXX` escapes.
/// - Inside non-path strings (`summary`, `reason`, etc.): preserves all valid
///   JSON escapes (`\n`, `\"`, `\\`, `\t`, `\r`, `\b`, `\f`, `\/`, `\uXXXX`)
///   and escapes only invalid `\X` sequences (e.g. `C:\Users\...`).
/// - Outside strings: strips trailing commas before `}` or `]`.
fn repair_json_for_proposal(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 32);
    let mut stack: Vec<RepairContainer> = Vec::new();
    let mut idx = 0_usize;

    while idx < input.len() {
        let ch = input[idx..].chars().next().unwrap_or('\0');
        let ch_len = ch.len_utf8();

        if ch == '"' {
            let (is_key, is_path_value) = match stack.last() {
                Some(RepairContainer::Object {
                    expect_key,
                    current_key,
                }) => (
                    *expect_key,
                    !*expect_key && current_key.as_deref() == Some("path"),
                ),
                _ => (false, false),
            };
            // Only `"path"` string values receive full Windows backslash
            // escaping; non-path prose (`summary`, `reason`, etc.) keeps all
            // valid JSON escapes (`\n`, `\"`, `\t`, ...) intact even when it
            // begins with a Windows drive prefix.
            let treat_as_win_path = is_path_value;

            out.push('"');
            idx += 1;

            let mut key_buf = if is_key { Some(String::new()) } else { None };

            // Preserve leading Windows extended path prefix `\\?\` when
            // emitted unescaped (only two backslashes instead of four).
            if treat_as_win_path
                && input[idx..].starts_with(r"\\?\")
                && !input[idx..].starts_with(r"\\\\?\\")
            {
                out.push_str(r"\\\\?\\");
                idx += 4;
            }

            while idx < input.len() {
                let sch = input[idx..].chars().next().unwrap_or('\0');
                let sch_len = sch.len_utf8();
                if sch == '"' {
                    out.push('"');
                    idx += 1;
                    break;
                }
                if sch == '\\' {
                    let next_idx = idx + 1;
                    let Some(next_ch) = input[next_idx..].chars().next() else {
                        out.push_str(r"\\");
                        idx = next_idx;
                        break;
                    };
                    let next_len = next_ch.len_utf8();
                    let after_next = &input[next_idx + next_len..];

                    if treat_as_win_path {
                        if next_ch == '\\' {
                            // Already-escaped backslash pair `\\`.
                            out.push_str(r"\\");
                            idx = next_idx + next_len;
                        } else if next_ch == '"'
                            && followed_by_json_delimiter_or_eol(after_next)
                        {
                            // Unescaped trailing Windows backslash before the
                            // closing quote of `"path"`.
                            out.push_str(r"\\");
                            out.push('"');
                            idx = next_idx + next_len;
                            break;
                        } else if next_ch == 'u'
                            && has_four_hex_digits(after_next)
                        {
                            out.push_str(&input[idx..next_idx + next_len + 4]);
                            idx = next_idx + next_len + 4;
                        } else {
                            // Escape single backslash (including `\t`, `\n`,
                            // `\r`, `\b`, `\f`, `\U`, etc.) so path segments
                            // never become control characters.
                            out.push_str(r"\\");
                            out.push(next_ch);
                            idx = next_idx + next_len;
                        }
                    } else {
                        let valid_escape = matches!(
                            next_ch,
                            '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't'
                        ) || (next_ch == 'u'
                            && has_four_hex_digits(after_next));
                        if valid_escape {
                            out.push('\\');
                            out.push(next_ch);
                            if let Some(ref mut kb) = key_buf {
                                kb.push(next_ch);
                            }
                        } else {
                            // Invalid JSON escape inside prose (e.g. `C:\Users`):
                            // double the backslash while leaving valid escapes
                            // (`\n`, `\"`, etc.) untouched.
                            out.push_str(r"\\");
                            out.push(next_ch);
                            if let Some(ref mut kb) = key_buf {
                                kb.push('\\');
                                kb.push(next_ch);
                            }
                        }
                        idx = next_idx + next_len;
                    }
                    continue;
                }
                out.push(sch);
                if let Some(ref mut kb) = key_buf {
                    kb.push(sch);
                }
                idx += sch_len;
            }

            if let Some(RepairContainer::Object {
                expect_key,
                current_key,
            }) = stack.last_mut()
                && *expect_key
            {
                *current_key = key_buf;
            }
            continue;
        }

        match ch {
            '{' => {
                stack.push(RepairContainer::Object {
                    expect_key: true,
                    current_key: None,
                });
                out.push('{');
            }
            '}' => {
                stack.pop();
                out.push('}');
            }
            '[' => {
                stack.push(RepairContainer::Array);
                out.push('[');
            }
            ']' => {
                stack.pop();
                out.push(']');
            }
            ':' => {
                if let Some(RepairContainer::Object { expect_key, .. }) =
                    stack.last_mut()
                {
                    *expect_key = false;
                }
                out.push(':');
            }
            ',' => {
                if next_non_ws_is_closing_delim(&input[idx + 1..]) {
                    // Strip trailing comma before `}` or `]`.
                } else {
                    if let Some(RepairContainer::Object {
                        expect_key,
                        current_key,
                    }) = stack.last_mut()
                    {
                        *expect_key = true;
                        *current_key = None;
                    }
                    out.push(',');
                }
            }
            _ => {
                out.push(ch);
            }
        }
        idx += ch_len;
    }

    out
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

fn collect_fenced_blocks(raw: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut pos = 0_usize;
    while let Some(rel) = raw[pos..].find("```") {
        let fence_start = pos + rel + 3;
        let line_end = raw[fence_start..]
            .find('\n')
            .map_or(raw.len(), |n| fence_start + n + 1);
        if let Some(end_rel) = raw[line_end..].find("```") {
            let body = raw[line_end..line_end + end_rel].trim();
            if !body.is_empty() {
                blocks.push(body);
            }
            pos = line_end + end_rel + 3;
        } else {
            break;
        }
    }
    blocks
}

fn update_best_err(
    best: &mut Option<Box<ProposalParseDiagnostics>>,
    candidate: Box<ProposalParseDiagnostics>,
) {
    let replace = match best {
        None => true,
        Some(prev) => candidate.priority() > prev.priority(),
    };
    if replace {
        *best = Some(candidate);
    }
}

fn proposal_has_control_char_path(proposal: &RawProposal) -> bool {
    proposal
        .items
        .iter()
        .any(|item| item.path.chars().any(char::is_control))
}

/// Parse an AI output string into a [`RawProposal`], returning structured
/// diagnostics on failure.
pub(super) fn extract_proposal_from_output_detailed(
    raw: &str,
) -> Result<RawProposal, Box<ProposalParseDiagnostics>> {
    if raw.trim().is_empty() {
        return Err(Box::new(ProposalParseDiagnostics {
            parse_stage: "empty_output",
            serde_error_kind: None,
            line: None,
            column: None,
            output_len: raw.len(),
            has_unescaped_win_backslash: false,
            snippet: String::new(),
            message: "no valid JSON object found in AI output (empty response)"
                .to_owned(),
        }));
    }

    let has_win_bs = contains_unescaped_windows_backslash(raw);
    let mut best_err: Option<Box<ProposalParseDiagnostics>> = None;
    let mut fallback_ctrl_proposal: Option<RawProposal> = None;

    // Pass 1 (strict): try direct JSON or `"response"` envelopes from balanced
    // JSON objects first so escaped ```json blocks inside a JSON string aren't
    // extracted raw. If strict parsing succeeds but a path contains control
    // characters (e.g. unescaped `D:\temp\node_modules\build\files`), route
    // into Pass 2 repair before accepting it.
    for span in balanced_json_objects(raw).into_iter().rev() {
        match parse_raw_proposal_candidate_detailed(span, raw.len(), has_win_bs)
        {
            Ok(proposal) => {
                if !proposal_has_control_char_path(&proposal) {
                    return Ok(proposal);
                }
                if fallback_ctrl_proposal.is_none() {
                    fallback_ctrl_proposal = Some(proposal);
                }
            }
            Err(err) => update_best_err(&mut best_err, err),
        }
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(span)
            && let Some(inner) =
                val.get("response").and_then(serde_json::Value::as_str)
        {
            match extract_proposal_from_output_detailed(inner) {
                Ok(proposal) => return Ok(proposal),
                Err(err) => update_best_err(&mut best_err, err),
            }
        }
    }

    if let Some(slice) = extract_json(raw) {
        match parse_raw_proposal_candidate_detailed(
            slice,
            raw.len(),
            has_win_bs,
        ) {
            Ok(proposal) => {
                if !proposal_has_control_char_path(&proposal) {
                    return Ok(proposal);
                }
                if fallback_ctrl_proposal.is_none() {
                    fallback_ctrl_proposal = Some(proposal);
                }
            }
            Err(err) => update_best_err(&mut best_err, err),
        }
    }

    // Pass 2 (fallback repair): triggered ONLY after strict parsing failed or
    // produced control characters inside a path.
    let mut repair_candidates: Vec<&str> = Vec::new();
    for block in collect_fenced_blocks(raw) {
        if !repair_candidates.contains(&block) {
            repair_candidates.push(block);
        }
    }
    for span in balanced_json_objects_tolerant(raw).into_iter().rev() {
        let trimmed = span.trim();
        if !repair_candidates.contains(&trimmed) {
            repair_candidates.push(trimmed);
        }
    }
    if let Some(slice) = extract_json(raw)
        && !repair_candidates.contains(&slice)
    {
        repair_candidates.push(slice);
    }
    if let (Some(start), Some(end)) = (raw.find('{'), raw.rfind('}'))
        && end >= start
    {
        let outer = raw[start..=end].trim();
        if !repair_candidates.contains(&outer) {
            repair_candidates.push(outer);
        }
    }

    for candidate in repair_candidates {
        let repaired = repair_json_for_proposal(candidate);
        if repaired == candidate {
            continue;
        }
        match parse_raw_proposal_candidate_detailed(
            &repaired,
            raw.len(),
            has_win_bs,
        ) {
            Ok(proposal) => return Ok(proposal),
            Err(err) => {
                // Surface schema-level `invalid_proposal_items` uncovered after
                // syntax repair (e.g. trailing comma + all malformed items).
                if err.parse_stage == "invalid_proposal_items" {
                    update_best_err(&mut best_err, err);
                }
            }
        }
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&repaired)
            && let Some(inner) =
                val.get("response").and_then(serde_json::Value::as_str)
            && let Ok(proposal) = extract_proposal_from_output_detailed(inner)
        {
            return Ok(proposal);
        }
    }

    if let Some(proposal) = fallback_ctrl_proposal {
        return Ok(proposal);
    }

    // Pass 3 (unclosed JSON diagnostic): when there is no balanced `}`, parse
    // from the first `{` so the real EOF line/column and tail snippet surface.
    // Guard against overwriting an existing `missing_proposal_keys` diagnostic
    // (e.g. a fenced non-proposal JSON object followed by ```).
    if let Some(first_brace) = raw.find('{') {
        let unclosed = raw[first_brace..].trim();
        if let Err(err) = parse_raw_proposal_candidate_detailed(
            unclosed,
            raw.len(),
            has_win_bs,
        ) && (best_err.is_none() || err.parse_stage == "json_eof")
        {
            update_best_err(&mut best_err, err);
        }
    }

    if let Some(err) = best_err {
        return Err(err);
    }

    let snippet = flatten_snippet_around(raw, None, None, 120);
    Err(Box::new(ProposalParseDiagnostics {
        parse_stage: "no_json_object",
        serde_error_kind: None,
        line: None,
        column: None,
        output_len: raw.len(),
        has_unescaped_win_backslash: has_win_bs,
        message: format!("no valid JSON object found in AI output: {snippet}"),
        snippet,
    }))
}

/// Parse an AI output string into a [`RawProposal`], unwrapping `"response"`
/// envelopes when the runner wraps its output in metadata JSON.
#[cfg(test)]
#[allow(dead_code, reason = "helper preserved for direct parser assertions")]
fn extract_proposal_from_output(raw: &str) -> Result<RawProposal, String> {
    extract_proposal_from_output_detailed(raw).map_err(|diag| diag.message)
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
    validate_proposal_against_tree_with_locale_detailed(
        raw_output, root_path, home_path, tree, docker, target_os, locale,
        now_secs,
    )
    .map_err(|err| err.message)
}

#[allow(
    clippy::too_many_arguments,
    reason = "in-memory validation needs explicit root, home, tree, docker, target OS, locale, and timestamp"
)]
pub(crate) fn validate_proposal_against_tree_with_locale_detailed(
    raw_output: &str,
    root_path: &Path,
    home_path: Option<&Path>,
    tree: &Node,
    docker: &DockerProbeStatus,
    target_os: TrashOs,
    locale: Locale,
    now_secs: u64,
) -> Result<CleanupProposal, ProposalValidationError> {
    let parsed = extract_proposal_from_output_detailed(raw_output)
        .map_err(ProposalValidationError::from_parse)?;

    let root_raw = root_path.to_str().ok_or_else(|| {
        ProposalValidationError::other(
            "root path is not valid UTF-8".to_owned(),
        )
    })?;
    let root_norm =
        normalize_lexical_for_os(root_raw, target_os).map_err(|err| {
            ProposalValidationError::other(format!("invalid root path: {err}"))
        })?;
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
    parse_and_validate_proposal_with_tree_detailed(
        raw_output,
        target_root,
        user_home,
        existing_tree,
        docker,
        locale,
        now_secs,
        is_trash,
    )
    .map_err(|err| err.message)
}

#[allow(
    clippy::too_many_arguments,
    reason = "preserves parity with `parse_and_validate_proposal_full` plus optional tree"
)]
pub(crate) fn parse_and_validate_proposal_with_tree_detailed(
    raw_output: &str,
    target_root: &Path,
    user_home: Option<&Path>,
    existing_tree: Option<&Node>,
    docker: &DockerProbeStatus,
    locale: Locale,
    now_secs: u64,
    is_trash: impl Fn(&Path) -> bool,
) -> Result<CleanupProposal, ProposalValidationError> {
    let parsed = extract_proposal_from_output_detailed(raw_output)
        .map_err(ProposalValidationError::from_parse)?;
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
