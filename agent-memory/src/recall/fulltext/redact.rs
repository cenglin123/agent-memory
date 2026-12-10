//! Index-time redaction: credentials never enter the full-text cache.
//!
//! The index is derived from live sources that may contain pasted secrets (a
//! shell history snippet, a tool output, a session title). Indexing them would
//! copy the plaintext into a second place that outlives the source and is
//! searchable by anyone who can read the cache. This module masks a credential
//! **before** the unit is written, so no index table, column or derived digest
//! ever holds the original characters.
//!
//! Only the indexed text is masked. `memory_read` still returns the source
//! verbatim: the source already holds the secret, and the index does not make
//! it *more* exposed. The consequence is deliberate and documented: a search
//! for the credential's literal characters no longer matches — that is the
//! price of not storing them.
//!
//! # Fixed masks
//!
//! | pattern | replacement |
//! | --- | --- |
//! | `-----BEGIN … PRIVATE KEY …-----` … `-----END … PRIVATE KEY …-----` (and PGP `BLOCK`, unterminated) | `private-key-****` |
//! | `eyJ…`.`…`.`…` (JWT) | `jwt-****` |
//! | `sk-[A-Za-z0-9_-]{16,}` | `sk-****` |
//! | `ghp_[A-Za-z0-9]{20,}` | `ghp_****` |
//! | `github_pat_[A-Za-z0-9_]{20,}` | `github_pat-****` |
//! | `AKIA[0-9A-Z]{12,20}` | `AKIA****` |
//!
//! The masks are fixed strings, so two builds of the same source write the same
//! bytes and the change-detection digest stays stable. `redact_patterns` appends
//! caller patterns (masks: `redacted-****`); it can add coverage but can never
//! disable the default set. Turning redaction off requires `"redact": false`
//! explicitly.

use regex::Regex;
use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::OnceLock;

use crate::recall::contract::RecallError;

/// Rule generation of the pattern set. Bumping it makes every index rebuild, so
/// a change of masks or of the matcher never leaves older plaintext in place.
pub const REDACTION_RULE_VERSION: &str = "redact-2";

/// Fixed replacement for a caller-supplied pattern.
pub const CUSTOM_MASK: &str = "redacted-****";

/// The default credential patterns, combined into one regex so a clean body is
/// scanned once. Named groups select the fixed mask; the alternative order puts
/// the whole-block private key and the JWT first so a shorter token inside them
/// is never mistaken for a standalone match.
fn default_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(concat!(
            "(?s)",
            "(?P<private_key>-----BEGIN [A-Z ]*PRIVATE KEY[A-Z ]*-----.*?",
            "-----END [A-Z ]*PRIVATE KEY[A-Z ]*-----)",
            // An unterminated BEGIN block masks the rest of that body rather
            // than letting a truncated key through.
            "|(?P<private_orphan>-----BEGIN [A-Z ]*PRIVATE KEY[A-Z ]*-----.*\\z)",
            "|(?P<jwt>eyJ[A-Za-z0-9_-]{8,}\\.[A-Za-z0-9_-]{8,}\\.[A-Za-z0-9_-]{8,})",
            // `sk-` must start a token: `disk-image-with-long-name` is prose,
            // not a credential.
            "|(?P<lead_sk>^|[^A-Za-z0-9_-])(?P<sk>sk-[A-Za-z0-9_-]{16,})",
            "|(?P<ghp>ghp_[A-Za-z0-9]{20,})",
            "|(?P<github_pat>github_pat_[A-Za-z0-9_]{20,})",
            "|(?P<aws_akia>AKIA[0-9A-Z]{12,20})",
        ))
        .expect("the built-in redaction pattern compiles")
    })
}

/// Pure-literal prefilter for the default credential patterns.
///
/// Every match of [`default_pattern`] contains one of these six exact ASCII
/// substrings, so a body that none of them matches cannot hold a credential and
/// the full scan is skipped. `regex` compiles a pure alternation of literals
/// into a SIMD Aho-Corasick (Teddy) prefilter, which runs at a small multiple of
/// `memchr` speed — orders of magnitude faster than the backtracking-prone
/// default pattern on clean text. The gate is a pure optimization: hit or miss,
/// the redaction result is the same.
fn literal_prefilter() -> &'static Regex {
    static PREFILTER: OnceLock<Regex> = OnceLock::new();
    PREFILTER.get_or_init(|| {
        Regex::new(r"-----BEGIN |eyJ|sk-|ghp_|github_pat_|AKIA")
            .expect("the literal prefilter compiles")
    })
}

fn mask_for(captures: &regex::Captures<'_>) -> String {
    if captures.name("private_key").is_some() || captures.name("private_orphan").is_some() {
        "private-key-****".to_string()
    } else if captures.name("jwt").is_some() {
        "jwt-****".to_string()
    } else if captures.name("sk").is_some() {
        // Keep the boundary character that the `lead_sk` group consumed.
        let lead = captures
            .name("lead_sk")
            .map(|capture| capture.as_str())
            .unwrap_or_default();
        format!("{lead}sk-****")
    } else if captures.name("ghp").is_some() {
        "ghp_****".to_string()
    } else if captures.name("github_pat").is_some() {
        "github_pat-****".to_string()
    } else {
        "AKIA****".to_string()
    }
}

/// One credential span in the source text. `mask` is the fixed replacement the
/// index uses; a truncated display window that intersects the span is replaced
/// with it whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensitiveSpan {
    pub start: usize,
    pub end: usize,
    pub mask: &'static str,
}

/// Mask kind of a built-in match, without the boundary character consumed by
/// the `sk-` alternative (a span starts at the `sk` token itself).
fn span_mask(captures: &regex::Captures<'_>) -> &'static str {
    if captures.name("private_key").is_some() || captures.name("private_orphan").is_some() {
        "private-key-****"
    } else if captures.name("jwt").is_some() {
        "jwt-****"
    } else if captures.name("sk").is_some() {
        "sk-****"
    } else if captures.name("ghp").is_some() {
        "ghp_****"
    } else if captures.name("github_pat").is_some() {
        "github_pat-****"
    } else {
        "AKIA****"
    }
}

thread_local! {
    /// The redactor of the search currently running on this thread. Provider
    /// scans call `text::snippet` deep inside their loops; carrying the
    /// configuration explicitly through every signature would be noise, and a
    /// per-search stack also nests correctly (pointer calls search).
    static ACTIVE: RefCell<Vec<Rc<Redactor>>> = const { RefCell::new(Vec::new()) };
}

/// RAII guard for [`activate_for_thread`].
pub struct ActiveRedaction;

/// Activate the configured redactor for the current thread until the guard is
/// dropped. `run_source` installs one per source, including inside the search
/// worker threads.
pub fn activate_for_thread(config: &crate::recall::config::RecallConfig) -> ActiveRedaction {
    activate_redactor(Redactor::from_config(config).unwrap_or_else(|_| Redactor::builtin()))
}

/// Activate an already-built redactor (tests and callers without a full
/// configuration).
pub fn activate_redactor(redactor: Redactor) -> ActiveRedaction {
    ACTIVE.with(|stack| stack.borrow_mut().push(Rc::new(redactor)));
    ActiveRedaction
}

impl Drop for ActiveRedaction {
    fn drop(&mut self) {
        ACTIVE.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

fn active_redactor() -> Option<Rc<Redactor>> {
    ACTIVE.with(|stack| stack.borrow().last().cloned())
}

/// Mask for a display window `[start, end)` of `full`, or `None` when the window
/// is safe. Used by `text::snippet` after it has chosen the window, so a
/// credential whose anchor line is outside the window is still caught.
pub fn mask_for_window(full: &str, start: usize, end: usize) -> Option<&'static str> {
    let redactor = active_redactor()?;
    redactor.window_mask(full, start, end)
}

/// Fingerprint of the configured pattern list plus the rule generation. It is
/// stored in index `meta`, so changing either one forces a rebuild.
pub fn patterns_sha256(patterns: &[String]) -> String {
    let mut canonical = String::from(REDACTION_RULE_VERSION);
    for pattern in patterns {
        canonical.push('\u{1f}');
        canonical.push_str(pattern);
    }
    crate::recall::hash::sha256_hex(canonical.as_bytes())
}

/// A masker built once per index run from the configuration.
#[derive(Debug, Clone)]
pub struct Redactor {
    enabled: bool,
    custom: Vec<Regex>,
    /// Fingerprint of the configured patterns (empty list when only built-ins).
    patterns_sha256: String,
}

impl Redactor {
    /// An enabled redactor with only the built-in patterns. Useful for tests and
    /// for code paths that do not carry a configuration.
    pub fn builtin() -> Redactor {
        Redactor {
            enabled: true,
            custom: Vec::new(),
            patterns_sha256: patterns_sha256(&[]),
        }
    }

    /// A redactor that does nothing (`"redact": false`).
    pub fn disabled() -> Redactor {
        Redactor {
            enabled: false,
            custom: Vec::new(),
            patterns_sha256: patterns_sha256(&[]),
        }
    }

    /// Build from the configuration: `redact` toggles the whole step, and
    /// `redact_patterns` appends regular expressions to the built-in set.
    pub fn from_config(
        config: &crate::recall::config::RecallConfig,
    ) -> Result<Redactor, RecallError> {
        Redactor::new(config.redact, &config.redact_patterns)
    }

    /// Build with the built-in patterns (when `enabled`) plus caller patterns.
    pub fn new(enabled: bool, patterns: &[String]) -> Result<Redactor, RecallError> {
        let mut custom = Vec::with_capacity(patterns.len());
        for (index, raw) in patterns.iter().enumerate() {
            custom.push(compile_custom(raw, index)?);
        }
        Ok(Redactor {
            enabled,
            custom,
            patterns_sha256: patterns_sha256(patterns),
        })
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Identity of the redaction configuration, stored in index `meta` and
    /// compared on every build.
    pub fn patterns_sha256(&self) -> &str {
        &self.patterns_sha256
    }

    /// Credential spans in `text`, with the mask each one would be replaced by.
    /// A caller that truncates `text` to a window uses this to decide whether
    /// the window is safe to display: a window that only overlaps the *body* of
    /// a private key (BEGIN outside the window) must still be hidden.
    pub fn sensitive_spans(&self, text: &str) -> Vec<SensitiveSpan> {
        if !self.enabled || text.is_empty() {
            return Vec::new();
        }
        let mut spans = Vec::new();
        if literal_prefilter().is_match(text) {
            let pattern = default_pattern();
            for captures in pattern.captures_iter(text) {
                let start = captures
                    .name("sk")
                    .map(|group| group.start())
                    .or_else(|| captures.get(0).map(|group| group.start()))
                    .unwrap_or(0);
                let end = captures.get(0).map(|group| group.end()).unwrap_or(start);
                spans.push(SensitiveSpan {
                    start,
                    end,
                    mask: span_mask(&captures),
                });
            }
        }
        for custom in &self.custom {
            for found in custom.find_iter(text) {
                spans.push(SensitiveSpan {
                    start: found.start(),
                    end: found.end(),
                    mask: CUSTOM_MASK,
                });
            }
        }
        spans.sort_by_key(|span| span.start);
        spans
    }

    /// The mask to show when `[start, end)` intersects any credential span.
    /// The whole window is replaced; partial characters are never retained.
    ///
    /// Streamed instead of collected: the overlapping span with the smallest
    /// start wins (exactly the first overlap of the sorted [`Self::sensitive_spans`]
    /// list, so the reported mask is unchanged) and no `Vec` is built. The scan
    /// itself still runs to the end of the matches: a custom pattern can start
    /// before the built-in one, so "first match seen" is not "first overlap"
    /// until every source of spans has been consulted. The built-in scan is
    /// gated by the literal prefilter.
    pub fn window_mask(&self, text: &str, start: usize, end: usize) -> Option<&'static str> {
        if start >= end {
            return None;
        }
        let mut best: Option<(usize, &'static str)> = None;
        if self.enabled && !text.is_empty() {
            if literal_prefilter().is_match(text) {
                for captures in default_pattern().captures_iter(text) {
                    let span_start = captures
                        .name("sk")
                        .map(|group| group.start())
                        .or_else(|| captures.get(0).map(|group| group.start()))
                        .unwrap_or(0);
                    let span_end = captures
                        .get(0)
                        .map(|group| group.end())
                        .unwrap_or(span_start);
                    if span_start < end
                        && span_end > start
                        && best.as_ref().map_or(true, |(seen, _)| span_start < *seen)
                    {
                        best = Some((span_start, span_mask(&captures)));
                    }
                }
            }
            for custom in &self.custom {
                for found in custom.find_iter(text) {
                    if found.start() < end
                        && found.end() > start
                        && best
                            .as_ref()
                            .map_or(true, |(seen, _)| found.start() < *seen)
                    {
                        best = Some((found.start(), CUSTOM_MASK));
                    }
                }
            }
        }
        best.map(|(_, mask)| mask)
    }

    /// Mask every credential in `text`, returning the rewritten string and the
    /// number of replacements. A clean string is returned borrowed: no
    /// allocation on the common path.
    pub fn redact<'a>(&self, text: &'a str) -> (Cow<'a, str>, u64) {
        if !self.enabled || text.is_empty() {
            return (Cow::Borrowed(text), 0);
        }
        let mut current: Cow<'a, str> = Cow::Borrowed(text);
        let mut total = 0u64;
        // Built-ins run first: an overlapping caller pattern can then never
        // erase a prefix the default set would have masked whole.
        // The literal prefilter skips the full scan for bodies none of the six
        // credential literals can occur in; a hit runs the same scan as before.
        if literal_prefilter().is_match(&current) {
            let pattern = default_pattern();
            let mut hits = 0u64;
            let replaced = pattern.replace_all(&current, |captures: &regex::Captures<'_>| {
                hits = hits.saturating_add(1);
                mask_for(captures)
            });
            if hits > 0 {
                total = total.saturating_add(hits);
                current = Cow::Owned(replaced.into_owned());
            }
        }
        for pattern in &self.custom {
            let mut hits = 0u64;
            let replaced = pattern.replace_all(&current, |_captures: &regex::Captures<'_>| {
                hits = hits.saturating_add(1);
                CUSTOM_MASK.to_string()
            });
            if hits > 0 {
                total = total.saturating_add(hits);
                current = Cow::Owned(replaced.into_owned());
            }
        }
        (current, total)
    }
}

/// Compile one caller pattern. A pattern that matches the empty string is
/// rejected: it would mask every position and destroy the body.
pub(crate) fn compile_custom(raw: &str, index: usize) -> Result<Regex, RecallError> {
    let path = format!("redact_patterns[{index}]");
    if raw.trim().is_empty() {
        return Err(RecallError::invalid(
            &path,
            "empty_value",
            "redact_patterns entries must be non-empty regular expressions",
        ));
    }
    let compiled = Regex::new(raw).map_err(|error| {
        RecallError::invalid(
            &path,
            "invalid_pattern",
            format!("redact_patterns[{index}] is not a valid regular expression: {error}"),
        )
    })?;
    if compiled.is_match("") {
        return Err(RecallError::invalid(
            &path,
            "empty_match_pattern",
            "redact_patterns entries must not match the empty string",
        ));
    }
    Ok(compiled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redacted(text: &str) -> (String, u64) {
        let (masked, hits) = Redactor::builtin().redact(text);
        (masked.into_owned(), hits)
    }

    #[test]
    fn each_default_pattern_is_masked_with_its_fixed_mask() {
        let samples = [
            ("sk-abcdefghijklmnopqrstuvwx", "sk-****"),
            ("ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345", "ghp_****"),
            ("github_pat_11ABCDEFG0123456789_abcdefghijklmnop", "github_pat-****"),
            ("AKIAIOSFODNN7EXAMPLE", "AKIA****"),
            (
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVPmB92K27uhbUJU1p1r_wW1gFWFOEjXk",
                "jwt-****",
            ),
            (
                "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----",
                "private-key-****",
            ),
        ];
        for (sample, mask) in samples {
            let (out, hits) = redacted(sample);
            assert_eq!(out, mask, "sample: {sample}");
            assert_eq!(hits, 1, "sample: {sample}");
        }
    }

    #[test]
    fn adjacent_words_survive_the_mask() {
        let (out, hits) = redacted("token sk-abcdefghijklmnopqrstuvwx tail needlenextdoor");
        assert_eq!(out, "token sk-**** tail needlenextdoor");
        assert_eq!(hits, 1);
    }

    #[test]
    fn clean_text_is_borrowed_and_unchanged() {
        let text = "ordinary prose with no credential";
        let (out, hits) = Redactor::builtin().redact(text);
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(out, text);
        assert_eq!(hits, 0);
    }

    #[test]
    fn multiple_matches_count_once_each() {
        let (out, hits) = redacted(
            "sk-abcdefghijklmnopqrstuvwx and AKIAIOSFODNN7EXAMPLE and sk-zyxwvutsrqponmlkjihgfedc",
        );
        assert_eq!(out, "sk-**** and AKIA**** and sk-****");
        assert_eq!(hits, 3);
    }

    #[test]
    fn disabled_redactor_leaves_everything_alone() {
        let text = "sk-abcdefghijklmnopqrstuvwx";
        let (out, hits) = Redactor::disabled().redact(text);
        assert_eq!(out, text);
        assert_eq!(hits, 0);
    }

    #[test]
    fn short_prefix_is_not_a_credential() {
        let (out, hits) = redacted("sk-short and ghp_tiny and AKIA123");
        assert_eq!(out, "sk-short and ghp_tiny and AKIA123");
        assert_eq!(hits, 0);
    }

    #[test]
    fn sk_prefixed_prose_is_not_masked() {
        let (out, hits) = redacted("disk-image-with-a-long-name and risk-averse-changes");
        assert_eq!(out, "disk-image-with-a-long-name and risk-averse-changes");
        assert_eq!(hits, 0);
    }

    #[test]
    fn every_audited_akia_length_is_masked_and_the_bare_prefix_is_not() {
        for token in [
            "AKIAABCDEFGHIJKL",         // 12 after the prefix
            "AKIAABCDEFGHIJKLMN",       // 14 (audit sample)
            "AKIAIOSFODNN7EXAMPLE",     // 16 (canonical AWS length)
            "AKIAABCDEFGHIJKLMNOPQRST", // 20 after the prefix
        ] {
            let (out, hits) = redacted(token);
            assert_eq!(out, "AKIA****", "token: {token}");
            assert_eq!(hits, 1, "token: {token}");
        }
        let (out, hits) = redacted("AKIA alone is just a word");
        assert_eq!(out, "AKIA alone is just a word");
        assert_eq!(hits, 0);
    }

    #[test]
    fn pgp_and_unterminated_private_keys_are_masked() {
        let (out, hits) = redacted(
            "-----BEGIN PGP PRIVATE KEY BLOCK-----\nABC\n-----END PGP PRIVATE KEY BLOCK-----",
        );
        assert_eq!(out, "private-key-****");
        assert_eq!(hits, 1);

        let (out, hits) = redacted("prefix -----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAA");
        assert!(out.ends_with("private-key-****"), "{out}");
        assert!(!out.contains("MIIEowIBAA"), "{out}");
        assert_eq!(hits, 1);
    }

    #[test]
    fn a_custom_pattern_cannot_reintroduce_a_default_secret() {
        let redactor = Redactor::new(true, &["sk".to_string()]).unwrap();
        let (out, hits) = redactor.redact("sk-abcdefghijklmnopqrstuvwx");
        assert!(
            !out.contains("abcdefghijklmnopqrstuvwx"),
            "no raw credential characters may survive: {out}"
        );
        assert!(hits >= 1);
    }

    #[test]
    fn an_empty_matching_custom_pattern_is_rejected() {
        let error = compile_custom("a*", 0).unwrap_err();
        assert_eq!(
            error.detail.as_ref().unwrap()["reason"],
            serde_json::json!("empty_match_pattern")
        );
    }

    #[test]
    fn prefilter_and_window_mask_match_all_default_custom_and_overlap_cases() {
        let redactor = Redactor::new(true, &["CUSTOM_SECRET_[0-9]{4}".to_string()]).unwrap();
        // Clean text skips default regex cleanly and stays borrowed.
        let (clean, hits) = redactor.redact("ordinary prose with no secrets at all");
        assert!(matches!(clean, Cow::Borrowed(_)));
        assert_eq!(hits, 0);

        // Every built-in family + custom pattern must trigger.
        let cases = [
            "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQ\n-----END PRIVATE KEY-----",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
            "sk-1234567890abcdefghijklmnop",
            "ghp_1234567890abcdefghijklmnop1234567890",
            "github_pat_1234567890abcdefghijklmnop1234567890",
            "AKIAIOSFODNN7EXAMPLE",
            "prefix CUSTOM_SECRET_9876 suffix",
        ];
        for sample in cases {
            let (masked, count) = redactor.redact(sample);
            assert!(count >= 1, "expected redaction for: {sample}");
            assert_ne!(masked.as_ref(), sample, "secret survived: {sample}");
        }

        // Out-of-window private-key body overlap (INV-C7): BEGIN anchor is outside [start, end).
        let pem = "header -----BEGIN RSA PRIVATE KEY-----\nBODYLINE1\nBODYLINE2\n-----END RSA PRIVATE KEY----- trailer";
        let body_start = pem.find("BODYLINE1").unwrap();
        let body_end = body_start + "BODYLINE1".len();
        assert_eq!(
            redactor.window_mask(pem, body_start, body_end),
            Some("private-key-****")
        );
    }
}
