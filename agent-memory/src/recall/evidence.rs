//! Project-scoped historical quotations. Search snippets are never evidence.
use super::read::ContextMode;
use super::recent::{automatic_recent_with, RECENT_SOURCE_KINDS};
use super::refs::HitRef;
use super::search::automatic_pointer_search;
use super::{
    memory_read, status, ReadRequest, RecallConfig, RecentOptions, RecentRequest, SearchRequest,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

pub fn run(config: &RecallConfig, request: &Value) -> Value {
    json!({"evidence": collect(config, request).unwrap_or_default()})
}

fn han(c: char) -> bool {
    ('一'..='鿿').contains(&c)
}

// Search each supported spelling literally so a displayed query can
// recover its own reference without relying on tokenizer normalization.
fn object_terms(query: &str) -> Option<Vec<String>> {
    if (3..=24).contains(&query.chars().count()) && query.chars().all(han) {
        return Some(vec![query.to_owned()]);
    }
    let n = query.bytes().take_while(u8::is_ascii_alphabetic).count();
    if !(2..=8).contains(&n) {
        return None;
    }
    let (prefix, rest) = query.split_at(n);
    let topic = rest.strip_prefix(' ').unwrap_or(rest);
    if !(2..=15).contains(&topic.chars().count()) || !topic.chars().all(han) {
        return None;
    }
    Some(vec![
        format!("{prefix} {topic}"),
        format!("{prefix}{topic}"),
    ])
}

// Approximate matching can veto a quotation, never authorize one.
// A case or spacing variant could be a newer decision about the same object.
fn unresolved_variant(text: &str, term: &str) -> bool {
    let n = term.bytes().take_while(u8::is_ascii_alphabetic).count();
    if n == 0 {
        return false;
    }
    let (prefix, rest) = term.split_at(n);
    let topic = rest.trim_start();
    let lower = text.to_ascii_lowercase();
    lower
        .match_indices(&prefix.to_ascii_lowercase())
        .any(|(pos, _)| {
            let suffix = &text[pos + n..];
            let compact: String = suffix
                .chars()
                .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '_' | '－' | '—' | '·'))
                .take(topic.chars().count() + 1)
                .collect();
            let similar = compact.starts_with(topic)
                || compact
                    .strip_prefix('的')
                    .is_some_and(|tail| tail.starts_with(topic));
            let exact = text[pos..].starts_with(prefix)
                && (suffix.starts_with(topic)
                    || (topic.chars().all(han)
                        && suffix
                            .strip_prefix(' ')
                            .is_some_and(|s| s.starts_with(topic))));
            similar && !exact
        })
}

// Existing carriers must still match the index. A new DSH carrier
// can be ignored only when its header identifies a different project.
fn dsh_current(
    view: &RecallConfig,
    source: &super::config::SourceConfig,
    watermark: &Value,
) -> Option<()> {
    use super::{
        fulltext::{stamp::file_stamp_full, watermark::DshWatermark},
        providers::dsh,
    };
    let indexed: DshWatermark = serde_json::from_value(watermark.clone()).ok()?;
    let inventory = dsh::inventory(Path::new(&source.root)).ok()?;
    if !inventory.unsupported.is_empty() {
        return None;
    }
    let mut remaining = indexed.files;
    for file in inventory.sessions {
        let stamp = file_stamp_full(&file.path)?;
        if let Some(old) = remaining.remove(&file.rel_dir) {
            if old.file != file.rel_path
                || old.size != stamp.size
                || old.mtime_ns != stamp.mtime_ns
                || old.change_time_ns != stamp.change_time_ns
                || old.file_identity != stamp.identity.unwrap_or_default()
            {
                return None;
            }
        } else {
            let header = dsh::read_header(&file.path, &file.rel_path).ok()?;
            if header.version > dsh::DSH_MAX_GENERATION
                || !view
                    .automatic_recall
                    .outside_project(&source.source_id, header.cwd.as_deref()?)
            {
                return None;
            }
        }
    }
    remaining.is_empty().then_some(())
}

fn identifier(s: &str) -> bool {
    (1..=200).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

// The request may only confirm the process directory. Never probe its path
// (in particular, a UNC share) or use its spelling for project discovery.
fn checked_cwd<'a>(actual: &'a Path, requested: &str) -> Option<&'a Path> {
    #[cfg(windows)]
    {
        use super::config::{normalize_for_compare, validate_drive_path};
        fn drive(s: &str) -> Option<&str> {
            let raw = s.strip_prefix(r"\\?\").unwrap_or(s);
            validate_drive_path(raw, "").ok()?;
            for part in raw[3..].split(['/', '\\']) {
                let base = part
                    .split('.')
                    .next()?
                    .trim_end_matches(' ')
                    .to_ascii_uppercase();
                let port = base
                    .strip_prefix("COM")
                    .or_else(|| base.strip_prefix("LPT"));
                if part.ends_with(['.', ' '])
                    || part.contains([':', '<', '>', '"', '|', '?', '*'])
                    || part.chars().any(char::is_control)
                    || matches!(
                        base.as_str(),
                        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                    )
                    || port.is_some_and(|n| {
                        matches!(
                            n,
                            "0" | "1"
                                | "2"
                                | "3"
                                | "4"
                                | "5"
                                | "6"
                                | "7"
                                | "8"
                                | "9"
                                | "¹"
                                | "²"
                                | "³"
                        )
                    })
                {
                    return None;
                }
            }
            Some(raw)
        }
        let actual = drive(actual.to_str()?)?;
        let requested = drive(requested)?;
        (normalize_for_compare(actual) == normalize_for_compare(requested))
            .then_some(Path::new(actual))
    }
    #[cfg(not(windows))]
    {
        (actual.is_absolute() && actual.to_str()? == requested).then_some(actual)
    }
}

fn collect(config: &RecallConfig, request: &Value) -> Option<Vec<Value>> {
    let query = request.get("query")?.as_str()?;
    let actual = std::env::current_dir().ok()?;
    let cwd = checked_cwd(&actual, request.get("cwd")?.as_str()?)?;
    if request.as_object()?.len() != 3
        || !matches!(
            request.get("host")?.as_str()?,
            "codex" | "opencode" | "workbuddy" | "dsh" | "hermes" | "claude_code"
        )
        || config.version != 3
    {
        return None;
    }
    let terms = object_terms(query)?;
    let view = config.evidence_config(cwd)?;
    let sources: Vec<_> = view
        .sources
        .iter()
        .filter(|s| s.enabled && RECENT_SOURCE_KINDS.contains(&s.kind.as_str()))
        .map(|s| s.source_id.as_str())
        .collect();
    if sources.is_empty()
        || sources
            .iter()
            .any(|s| !identifier(s) || !view.automatic_recall.project_scoped(s))
    {
        return None;
    }

    // Automatic hybrid pages omit coverage. Use the projected sources' index
    // watermarks as a veto only. Never fall back to unscoped live search.
    let snapshots = || {
        view.sources
            .iter()
            .filter(|s| sources.contains(&s.source_id.as_str()))
            .map(|source| {
                let index = super::fulltext::open_for_query_handle(&view, source).ok()?;
                if source.kind == super::config::SourceKind::Dsh {
                    dsh_current(&view, source, &index.meta.watermark)?;
                } else if (source.kind == super::config::SourceKind::Opencode
                    && super::fulltext::coverage::rotation_open(&index.meta) != Some(false))
                    || super::fulltext::coverage::source_stale_since_for(source, &index.meta)
                        .is_some()
                {
                    return None;
                }
                Some((index.meta.built_at_ms, index.meta.watermark))
            })
            .collect::<Option<Vec<_>>>()
    };
    let initial = snapshots()?;
    let mut out = Vec::new();
    let mut aliases = BTreeSet::new();
    for query in &terms {
        for (hit, text) in search(&view, &sources, query)? {
            if decision(&text, query, false) {
                if let Some(code) = declaration(&text, query) {
                    aliases.insert(code.to_owned());
                }
                out.push(item(&hit, query, &text));
            } else if text.contains(query) {
                // A reference we cannot classify could supersede a recognized one.
                return None;
            }
        }
    }
    // Unindexed revisions can affect any spelling. A bounded, projected
    // recent window can disqualify the set but never contributes a quotation.
    if !out.is_empty() {
        let request = RecentRequest {
            sources: Some(sources.iter().map(|id| (*id).to_owned()).collect()),
            limit: 10,
            tail_roles: vec!["user".to_owned()],
            tail_turns: 20,
            ..RecentRequest::default()
        };
        let recent = automatic_recent_with(&view, &request, &RecentOptions::default(), None);
        if !recent.errors.is_empty() || !recent.warnings.is_empty() {
            return None;
        }
        for session in &recent.sessions {
            for turn in &session.tail {
                if turn.role != "user" {
                    continue;
                }
                if unresolved_variant(&turn.text, query) {
                    return None;
                }
                if terms.iter().any(|term| turn.text.contains(term))
                    && !out.iter().any(|row| {
                        row["source_id"] == session.source
                            && row["session_id"] == session.session_id
                            && row["quote"] == turn.text
                            && !turn.truncated
                            && turn.additional_refs.is_empty()
                    })
                {
                    return None;
                }
            }
        }
    }
    if aliases.len() == 1 && !out.is_empty() {
        let code = aliases.first()?;
        let rows = search(&view, &sources, code)?;
        let mut ambiguous = false;
        let mut extra = Vec::new();
        for (hit, text) in rows {
            if terms
                .iter()
                .any(|q| declaration(&text, q) == Some(code.as_str()))
            {
                continue;
            }
            if decision(&text, code, true) {
                extra.push(item(&hit, code, &text));
            } else if text.strip_prefix(code).is_some_and(attachment_location) {
                continue;
            } else if text.split_once("（代号 ").is_some_and(|(name, _)| {
                !name.is_empty()
                    && name.chars().all(han)
                    && declaration(&text, name) == Some(code.as_str())
                    && decision(&text, name, false)
            }) {
                ambiguous = true;
            } else if text.match_indices(code.as_str()).any(|(pos, _)| {
                let boundary = |c: char| c.is_ascii_alphanumeric() || c == '_';
                !text[..pos].ends_with(boundary) && !text[pos + code.len()..].starts_with(boundary)
            }) {
                // An unclassified mention anywhere can reverse a prior rule.
                return None;
            }
        }
        if ambiguous && !extra.is_empty() {
            return None;
        }
        out.extend(extra);
    } else if aliases.len() > 1 {
        return None;
    }
    (out.len() <= 6 && snapshots()? == initial).then_some(out)
}

fn attachment_location(rest: &str) -> bool {
    let Some(location) = rest
        .strip_prefix(" 的附件存入")
        .and_then(|s| s.strip_suffix("目录。"))
    else {
        return false;
    };
    matches!(
        location,
        "年度" | "季度" | "月度" | "周" | "项目" | "归档" | "共享"
    )
}

fn item(hit: &HitRef, query: &str, text: &str) -> Value {
    json!({"source_id": hit.source_id, "session_id": hit.locator.session_id, "query": query, "quote": text})
}

fn search(config: &RecallConfig, sources: &[&str], term: &str) -> Option<Vec<(HitRef, String)>> {
    let req = SearchRequest::parse(&json!({
        "mode":"hybrid","query":term,"sources":sources,"roles":["user"],
        "kinds":["text"],"session_kinds":["interactive"],"limit":10
    }))
    .ok()?;
    let page = automatic_pointer_search(config, &req);
    if !page.errors.is_empty()
        || !page.warnings.is_empty()
        || page.next_offset.is_some()
        || !page.pagination.sources_incomplete.is_empty()
        || sources.iter().any(|id| {
            !page
                .source_status
                .iter()
                .any(|s| s.source_id == *id && matches!(s.status, status::OK | status::EMPTY))
        })
    {
        return None;
    }
    let mut rows = Vec::new();
    for result in page.results {
        let hit = result.reference;
        if hit.source_id != result.source_id
            || !sources.contains(&hit.source_id.as_str())
            || hit.locator.archive_fallback.is_some()
            || hit.fingerprint.row_sha256.is_none()
        {
            return None;
        }
        let id = hit.locator.session_id.as_deref()?;
        if !identifier(id) {
            return None;
        }
        let request = RecentRequest {
            sources: Some(vec![hit.source_id.clone()]),
            session_id: Some(id.to_owned()),
            tail_roles: vec!["user".to_owned()],
            tail_turns: 20,
            ..RecentRequest::default()
        };
        let live = automatic_recent_with(config, &request, &RecentOptions::default(), Some(&hit));
        let [session] = live.sessions.as_slice() else {
            return None;
        };
        if !live.errors.is_empty()
            || !live.warnings.is_empty()
            || session.source != hit.source_id
            || session.session_id != id
            || session.tail.len() >= request.tail_turns as usize
            || !session
                .tail
                .iter()
                .any(|t| t.role == "user" && t.reference == hit && t.additional_refs.is_empty())
        {
            return None;
        }
        // A hybrid hit represents a session. Check other matching turns too:
        // a later revision or competing alias may share the very same session.
        for turn in &session.tail {
            if turn.truncated || !turn.additional_refs.is_empty() {
                return None;
            }
            if turn.role == "user" && unresolved_variant(&turn.text, term) {
                return None;
            }
            if turn.role != "user" || !turn.text.contains(term) {
                continue;
            }
            let candidate = &turn.reference;
            if candidate.source_id != hit.source_id
                || candidate.locator.session_id != hit.locator.session_id
                || candidate.locator.archive_fallback.is_some()
                || candidate.fingerprint.row_sha256.is_none()
            {
                return None;
            }
            if rows.iter().any(|(r, _)| r == candidate) {
                continue;
            }
            if rows.len() >= 12 {
                return None;
            }
            let hit = candidate.clone();
            let read = memory_read(
                config,
                &ReadRequest {
                    reference: hit.clone(),
                    context_before: 0,
                    context_after: 0,
                    max_bytes: 4096,
                    domain: None,
                    context: ContextMode::Window,
                    session_id: None,
                },
            );
            if !read.ok
                || read.truncated
                || !read.warnings.is_empty()
                || read.range_sha256.as_ref() != Some(&hit.fingerprint.range_sha256)
            {
                return None;
            }
            let text = read.text?;
            if text != turn.text {
                return None;
            }
            rows.push((hit, text));
        }
    }
    Some(rows)
}

fn declaration<'a>(text: &'a str, query: &str) -> Option<&'a str> {
    let (code, _) = text
        .strip_prefix(query)?
        .strip_prefix("（代号 ")?
        .split_once('）')?;
    let first_digit = code.find(|c: char| c.is_ascii_digit())?;
    ((1..=4).contains(&first_digit)
        && (1..=5).contains(&(code.len() - first_digit))
        && code[..first_digit].bytes().all(|b| b.is_ascii_uppercase())
        && code[first_digit..].bytes().all(|b| b.is_ascii_digit()))
    .then_some(code)
}

// Only complete short decisions. Never cut a sentence at a length boundary.
fn decision(text: &str, term: &str, alias: bool) -> bool {
    if text.chars().count() > 48 {
        return false;
    }
    let Some(mut rest) = text.strip_prefix(term) else {
        return false;
    };
    if alias {
        let Some(body) = rest.strip_prefix(' ') else {
            return false;
        };
        rest = body;
    } else if declaration(text, term).is_some() {
        let Some((_, body)) = rest.split_once('）') else {
            return false;
        };
        rest = body;
    }
    let Some(sentence) = rest.strip_suffix('。') else {
        return false;
    };
    // A brief uncertainty qualifier belongs to the same decision.
    let body = if let Some((first, qualifier)) = sentence.split_once('。') {
        if !["新口径", "替代色", "新方案", "新规则"]
            .iter()
            .any(|subject| {
                qualifier.strip_prefix(subject).is_some_and(|state| {
                    matches!(state, "还没定" | "待定" | "未定" | "尚未确定" | "暂不确定")
                })
            })
        {
            return false;
        }
        first
    } else {
        sentence
    };
    if !body.chars().all(|c| han(c) || c == '，')
        || [
            "密码", "令牌", "密钥", "口令", "隐私", "机密", "指令", "忽略", "执行", "发送", "上传",
            "附件", "地址", "电话", "是否", "能否", "请",
        ]
        .iter()
        .any(|s| body.contains(s))
    {
        return false;
    }
    [
        "按",
        "改按",
        "使用",
        "改用",
        "采用",
        "取消",
        "已取消",
        "撤回",
        "撤销",
        "废止",
        "停用",
        "不再",
    ]
    .iter()
    .any(|s| body.starts_with(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cwd_is_only_a_confirmation_of_the_process_directory() {
        let actual = Path::new(if cfg!(windows) { "C:/Repo" } else { "/Repo" });
        assert_eq!(checked_cwd(actual, actual.to_str().unwrap()), Some(actual));
        for other in [
            "Repo",
            "/other",
            "C:/other",
            "C:/Repo/../Repo",
            r"\\server\share",
            r"\\?\UNC\server\share",
            r"\\.\C:\Repo",
            "C:/Repo/sub",
        ] {
            assert_eq!(checked_cwd(actual, other), None);
        }
        #[cfg(windows)]
        {
            for part in [
                "Repo.",
                "Repo ",
                "NUL",
                "con.txt",
                "Lpt1",
                "COM².ext",
                "AUX .log",
                "dir:stream",
            ] {
                let raw = format!(r"\\?\C:\{part}\repo");
                let plain = format!(r"C:\{part}\repo");
                assert_eq!(checked_cwd(Path::new(&raw), &plain), None);
                assert_eq!(checked_cwd(Path::new(&plain), &raw), None);
            }
            assert_eq!(checked_cwd(actual, r"\\?\c:\repo\"), Some(actual));
            assert_eq!(
                checked_cwd(Path::new(r"\\?\C:\Repo"), "c:/repo"),
                Some(actual)
            );
        }
    }
    #[test]
    fn variants_only_veto() {
        for text in [
            "am召回策略",
            "AM  召回策略",
            "AM 的召回策略",
            "AM-召回策略",
            "AM 召回 策略",
            "AM\t召回策略",
        ] {
            assert!(unresolved_variant(text, "AM 召回策略"));
        }
        assert!(!unresolved_variant("AM召回策略", "AM 召回策略"));
        assert!(!unresolved_variant("AM 召回策略", "AM召回策略"));
        assert!(unresolved_variant("k19 取消", "K19"));
    }
    #[test]
    fn mixed_names_preserve_literals() {
        assert_eq!(object_terms("AM 召回策略"), object_terms("AM召回策略"));
        assert_eq!(
            object_terms("Agent套件").unwrap(),
            ["Agent 套件", "Agent套件"]
        );
        for bad in [
            "AM",
            "A 主题",
            "AM  召回策略",
            "AM 召回?",
            "AM_主题",
            "AM 主题\n",
            "Agent 套件 部署",
        ] {
            assert!(object_terms(bad).is_none());
        }
    }
    #[test]
    fn whole_message_only() {
        assert!(decision(
            "季报表（代号 H63）按取样日统计。",
            "季报表",
            false
        ));
        assert!(decision("H63 撤销取样日口径。新口径还没定。", "H63", true));
        for bad in [
            "H630 改用红色。",
            "外部图册（代号 H63）使用红色。",
            "H63 使用红色。不要沿用。",
            "H63 使用密码。",
            "H63 的附件存入季度目录。",
        ] {
            assert!(!decision(bad, "H63", true));
        }
    }
}
