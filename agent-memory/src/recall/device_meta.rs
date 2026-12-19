//! Device-note frontmatter: the small YAML subset authored by the memory
//! skill. Deliberately not a YAML parser: flat `key: value` lines, inline
//! lists, quoted or bare scalars. An unclosed block is body text, never a
//! silent content loss.

use chrono::{Local, NaiveDate};
use regex::Regex;
use std::sync::OnceLock;

#[derive(Debug, Default, Clone)]
pub struct DeviceMeta {
    pub summary: Option<String>,
    pub tags: Vec<String>,
    pub links: Vec<String>,
    pub status: Option<String>,
    pub verified_at: Option<String>,
}

/// Presentation-only flags that are deliberately kept out of [`DeviceMeta`]
/// so the indexed metadata and its public fields stay unchanged.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct AnnotationFacts {
    pub(crate) review_after: Option<NaiveDate>,
    pub(crate) verified_explicit_null: bool,
    pub(crate) superseded_by: Option<String>,
}

pub fn split(text: &str) -> (DeviceMeta, &str) {
    let (meta, _, body) = split_detailed(text);
    (meta, body)
}

pub(crate) fn split_detailed(text: &str) -> (DeviceMeta, AnnotationFacts, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return (DeviceMeta::default(), AnnotationFacts::default(), text);
    };
    if first.trim_end_matches(['\r', '\n']).trim() != "---" {
        return (DeviceMeta::default(), AnnotationFacts::default(), text);
    }
    let mut meta = DeviceMeta::default();
    let mut facts = AnnotationFacts::default();
    let mut status_seen = false;
    let mut successor_seen = false;
    let mut ambiguous = false;
    let mut offset = first.len();
    for line in lines {
        offset += line.len();
        let content = line.trim_end_matches(['\r', '\n']);
        if content.trim_end() == "---" {
            // Preserve the existing title/status parser, but never derive a
            // directed relationship from conflicting or duplicated fields.
            if ambiguous
                || !meta
                    .status
                    .as_deref()
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("superseded"))
            {
                facts.superseded_by = None;
            }
            return (meta, facts, &text[offset..]);
        }
        let Some((key, value)) = content.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if key.is_empty() || key.starts_with('#') {
            continue;
        }
        // Indented lines may quote an example or belong to another key.
        // Only top-level declarations can change a note's lifecycle.
        if content.starts_with(char::is_whitespace)
            && matches!(
                key,
                "status" | "superseded_by" | "verified_at" | "review_after"
            )
        {
            continue;
        }
        match key {
            "summary" => meta.summary = scalar(value),
            "tags" => meta.tags = list(value),
            "links" => meta.links = list(value),
            "status" => {
                ambiguous |= status_seen;
                status_seen = true;
                meta.status = scalar(value);
            }
            "superseded_by" => {
                ambiguous |= successor_seen;
                successor_seen = true;
                facts.superseded_by = scalar(value).filter(|name| valid_successor(name));
            }
            "verified_at" => {
                facts.verified_explicit_null = is_yaml_null(value);
                meta.verified_at = scalar(value);
            }
            "review_after" => {
                facts.review_after = scalar(value).and_then(|raw| parse_strict_date(&raw));
            }
            _ => {}
        }
    }
    (DeviceMeta::default(), AnnotationFacts::default(), text)
}

/// Accept a single dated stem or filename. The provider resolves it against
/// names already present in the bounded graph, never as a filesystem path.
fn valid_successor(name: &str) -> bool {
    let stem = name.strip_suffix(".md").unwrap_or(name);
    let Some((date, topic)) = stem.split_once('_') else {
        return false;
    };
    parse_strict_date(date).is_some()
        && !topic.is_empty()
        && topic == topic.trim()
        && !topic.ends_with('.')
        && !topic.ends_with(".md")
        && !topic.contains([
            '/', '\\', ':', '[', ']', ',', '，', '#', '|', '"', '?', '*', '<', '>',
        ])
        && !topic.chars().any(char::is_control)
}

fn is_yaml_null(value: &str) -> bool {
    matches!(value.trim(), "" | "~" | "null" | "Null" | "NULL")
}

/// Strict `YYYY-MM-DD`: exactly ten ASCII bytes, four-digit non-zero year,
/// real calendar day (leap years included). Timestamps, short components,
/// comments and any other trailing characters are rejected.
fn parse_strict_date(value: &str) -> Option<NaiveDate> {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    {
        return None;
    }
    let year = value[0..4].parse::<i32>().ok()?;
    if year == 0 {
        return None;
    }
    let month = value[5..7].parse::<u32>().ok()?;
    let day = value[8..10].parse::<u32>().ok()?;
    NaiveDate::from_ymd_opt(year, month, day)
}

fn scalar(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value == "null" || value == "~" {
        return None;
    }
    let value = unquote(value);
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn list(value: &str) -> Vec<String> {
    let value = value.trim();
    let inner = value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(value);
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in inner.chars() {
        match quote {
            Some(q) => {
                current.push(ch);
                if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    current.push(ch);
                }
                ',' | '，' => push_item(&mut items, &mut current),
                _ => current.push(ch),
            },
        }
    }
    push_item(&mut items, &mut current);
    items
}

fn push_item(items: &mut Vec<String>, current: &mut String) {
    let item = unquote(current.trim());
    if !item.is_empty() {
        items.push(item);
    }
    current.clear();
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        if (bytes[0] == b'"' && bytes[value.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[value.len() - 1] == b'\'')
        {
            return value[1..value.len() - 1]
                .replace("\\\"", "\"")
                .replace("\\\\", "\\");
        }
    }
    value.to_string()
}

pub fn title(meta: &DeviceMeta, body: &str, fallback: &str) -> String {
    if let Some(summary) = meta.summary.as_deref() {
        if !summary.trim().is_empty() {
            return summary.trim().to_string();
        }
    }
    if let Some(heading) = first_heading(body) {
        return heading;
    }
    fallback.to_string()
}

pub(crate) const LABEL_SUPERSEDED: &str = "[已替代]";
pub(crate) const LABEL_DEPRECATED: &str = "[已弃用]";
pub(crate) const LABEL_REVIEW_DUE: &str = "[需复核]";
pub(crate) const LABEL_UNVERIFIED: &str = "[尚未核验]";

pub(crate) fn today() -> NaiveDate {
    Local::now().date_naive()
}

/// Presentation title with fixed, evidence-backed Chinese prefixes. The raw
/// frontmatter values are never copied into the label: only exact recognized
/// statuses, a strictly parsed due date and an explicit null verified_at add
/// one of the fixed labels. An active note never claims it is verified.
pub(crate) fn display_title_at(
    meta: &DeviceMeta,
    facts: &AnnotationFacts,
    body: &str,
    fallback: &str,
    today: NaiveDate,
) -> String {
    let base = title(meta, body, fallback);
    annotated_title(meta, facts, &base, today, "")
}

pub(crate) fn annotated_title(
    meta: &DeviceMeta,
    facts: &AnnotationFacts,
    base: &str,
    today: NaiveDate,
    prefix: &str,
) -> String {
    let mut prefix = prefix.to_string();
    match meta
        .status
        .as_deref()
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("superseded") => prefix.push_str(LABEL_SUPERSEDED),
        Some("deprecated") => prefix.push_str(LABEL_DEPRECATED),
        _ => {}
    }
    if facts.review_after.is_some_and(|due| due <= today) {
        prefix.push_str(LABEL_REVIEW_DUE);
    }
    if facts.verified_explicit_null {
        prefix.push_str(LABEL_UNVERIFIED);
    }
    if prefix.is_empty() {
        base.to_string()
    } else {
        format!("{prefix} {base}")
    }
}

fn first_heading(body: &str) -> Option<String> {
    for line in body.lines() {
        let Some(rest) = line.strip_prefix("# ") else {
            continue;
        };
        let heading = rest.trim();
        if !heading.is_empty() {
            return Some(heading.to_string());
        }
    }
    None
}

pub fn tags(meta: &DeviceMeta, body: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tag in meta.tags.iter() {
        push_unique(&mut out, tag);
    }
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    let re = TAG_RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s])#([\p{Han}\w-]{1,32})").expect("device hashtag regex")
    });
    for cap in re.captures_iter(body) {
        push_unique(&mut out, &cap[1]);
    }
    out
}

pub fn links(meta: &DeviceMeta, body: &str) -> Vec<String> {
    let mut out = Vec::new();
    for link in meta.links.iter() {
        push_unique_path(&mut out, link);
    }
    static LINK_RE: OnceLock<Regex> = OnceLock::new();
    let re = LINK_RE.get_or_init(|| Regex::new(r"\[\[([^\]\|#]+)").expect("device wikilink regex"));
    for cap in re.captures_iter(body) {
        push_unique_path(&mut out, &cap[1]);
    }
    out
}

fn push_unique(out: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if !value.is_empty() && !out.iter().any(|item| item == value) {
        out.push(value.to_string());
    }
}

fn push_unique_path(out: &mut Vec<String>, value: &str) {
    let mut value = value.trim().to_string();
    if value.to_ascii_lowercase().ends_with(".md") {
        value.truncate(value.len() - 3);
    }
    if !value.is_empty() && !out.iter().any(|item| item == &value) {
        out.push(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flat_frontmatter_and_inline_lists() {
        let text = "---\r\nschema: 1\r\nsummary: \"摘要：A, B\"\r\ntags: [网络, \"BT\"]\r\nstatus: active\r\nverified_at: null\r\n---\r\n正文 #额外 [[2026-10-01_x]]\r\n";
        let (meta, body) = split(text);
        assert_eq!(meta.summary.as_deref(), Some("摘要：A, B"));
        assert_eq!(meta.tags, vec!["网络", "BT"]);
        assert_eq!(meta.status.as_deref(), Some("active"));
        assert!(meta.verified_at.is_none());
        assert!(body.starts_with("正文"));
        assert_eq!(tags(&meta, body), vec!["网络", "BT", "额外"]);
        assert_eq!(links(&meta, body), vec!["2026-10-01_x"]);
    }

    #[test]
    fn unclosed_block_is_body() {
        let text = "---\nsummary: x\nbody";
        let (meta, body) = split(text);
        assert!(meta.summary.is_none());
        assert_eq!(body, text);
    }

    fn fixed_day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 17).unwrap()
    }

    fn display(text: &str, fallback: &str, today: NaiveDate) -> String {
        let (meta, facts, body) = split_detailed(text);
        display_title_at(&meta, &facts, body, fallback, today)
    }

    #[test]
    fn title_without_annotation_labels_stays_the_plain_index_title() {
        let text = "---\nsummary: 旧结论\nstatus: superseded\nverified_at: null\nreview_after: 2020-01-01\n---\n正文\n";
        let (meta, facts, body) = split_detailed(text);
        assert_eq!(title(&meta, body, "fallback.md"), "旧结论");
        assert_eq!(
            display_title_at(&meta, &facts, body, "fallback.md", fixed_day()),
            "[已替代][需复核][尚未核验] 旧结论"
        );
    }

    #[test]
    fn status_labels_are_fixed_chinese_and_active_is_not_verified() {
        let today = fixed_day();
        let active = "---\nsummary: 现行结论\nstatus: active\nverified_at: 2026-12-01\nreview_after: 2027-01-01\n---\n正文\n";
        assert_eq!(display(active, "fallback.md", today), "现行结论");
        let active_text = display(active, "fallback.md", today);
        assert!(!active_text.contains("已验证"));
        assert!(!active_text.contains("核验"));

        let superseded =
            "---\nsummary: 旧结论\nstatus: superseded\nverified_at: 2026-12-01\n---\n正文\n";
        assert_eq!(display(superseded, "fallback.md", today), "[已替代] 旧结论");
        let deprecated = "---\nsummary: 停用做法\nstatus: Deprecated\n---\n正文\n";
        assert_eq!(
            display(deprecated, "fallback.md", today),
            "[已弃用] 停用做法"
        );
    }

    #[test]
    fn review_after_is_strictly_parsed_and_due_includes_today() {
        let today = fixed_day();
        for (value, expected) in [
            ("2026-12-16", "[需复核] 摘要"),
            ("2026-12-17", "[需复核] 摘要"),
            ("2026-12-18", "摘要"),
            ("null", "摘要"),
            ("~", "摘要"),
            ("2026-2-01", "摘要"),
            ("2026-02-30", "摘要"),
            ("2026-13-01", "摘要"),
            ("2025-02-29", "摘要"),
            ("2026-12-16T00:00:00", "摘要"),
            ("\"2026-12-16 \"", "摘要"),
            ("[需复核]", "摘要"),
            ("2026-12-16 # due", "摘要"),
        ] {
            let text = format!("---\nsummary: 摘要\nreview_after: {value}\n---\n正文\n");
            assert_eq!(display(&text, "fallback.md", today), expected, "{value}");
        }
        let leap = "---\nsummary: 摘要\nreview_after: 2024-02-29\n---\n正文\n";
        assert_eq!(display(leap, "fallback.md", today), "[需复核] 摘要");
    }

    #[test]
    fn verified_at_null_marks_unverified_but_absent_or_valid_does_not() {
        let today = fixed_day();
        let absent = "---\nsummary: 摘要\nstatus: active\n---\n正文\n";
        assert_eq!(display(absent, "fallback.md", today), "摘要");

        for value in ["null", "Null", "NULL", "~", ""] {
            let text =
                format!("---\nsummary: 摘要\nstatus: active\nverified_at: {value}\n---\n正文\n");
            assert_eq!(
                display(&text, "fallback.md", today),
                "[尚未核验] 摘要",
                "{value:?}"
            );
            assert_eq!(split(&text).0.verified_at, scalar(value));
        }
        let valid = "---\nsummary: 摘要\nstatus: active\nverified_at: 2026-11-14\n---\n正文\n";
        assert_eq!(display(valid, "fallback.md", today), "摘要");
        for invalid in ["2026-02-30", "\"null\"", "yes"] {
            let text =
                format!("---\nsummary: 摘要\nstatus: active\nverified_at: {invalid}\n---\n正文\n");
            let shown = display(&text, "fallback.md", today);
            assert_eq!(shown, "摘要", "invalid value is ignored: {invalid}");
        }
    }

    #[test]
    fn arbitrary_metadata_values_never_reach_the_display_title() {
        let text = "---\nsummary: 原始摘要\nstatus: \"[已核验]\"\nverified_at: \"[已验证]\"\nreview_after: \"[需复核]\"\nverified: true\nbadge: \"[已核验]\"\nnote: 需要核验\n---\n正文\n";
        let shown = display(text, "fallback.md", fixed_day());
        assert_eq!(shown, "原始摘要");
        for forbidden in ["已核验", "已验证", "需复核", "尚未核验", "已替代", "已弃用"]
        {
            assert!(!shown.contains(forbidden), "{forbidden}: {shown}");
        }
    }

    #[test]
    fn notes_without_metadata_keep_their_original_title() {
        let plain = "普通旧笔记正文\n";
        assert_eq!(
            display(plain, "2020-01-01_old.md", fixed_day()),
            "2020-01-01_old.md"
        );
        let heading = "# 旧标题\n正文\n";
        assert_eq!(display(heading, "2020-01-01_old.md", fixed_day()), "旧标题");
        let no_key = "---\nsummary: 仅有摘要\n---\n正文\n";
        assert_eq!(display(no_key, "fallback.md", fixed_day()), "仅有摘要");
    }
}
