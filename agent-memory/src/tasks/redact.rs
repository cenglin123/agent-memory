//! Metadata sanitisation: body-like keys are dropped and absolute-path-looking
//! strings are masked before anything reaches the view.
//!
//! This is the Rust port of the pilot's `redact` (pilot-results.md §sanitise):
//! it is applied at registration time (title hints) and is available to every
//! source that must echo a free-text field.

use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

fn body_keys() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(prompt|body|content|text|message|summary|notes|result_text|output_text|tool_io|stdin|stdout|stderr|error_text|transcript)")
            .expect("body-keys regex")
    })
}

fn private_path() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"[A-Za-z]:\\(?:Users|Documents and Settings)\\[^\\:\"]+|[A-Za-z]:\\[^\\:\"]+|/home/[^/\s\"]+|/Users/[^/\s\"]+"#)
            .expect("private-path regex")
    })
}

/// Control characters (except tab/newline/CR) stripped; BOM removed.
pub fn strip_control(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\t' || *c == '\n' || *c == '\r')
        .collect::<String>()
        .trim_start_matches('\u{feff}')
        .to_string()
}

/// Mask absolute-path-looking substrings (`C:\Users\…`, `/home/…`, `/Users/…`).
pub fn redact_path_string(text: &str) -> String {
    private_path()
        .replace_all(text, "<redacted:path>")
        .into_owned()
}

/// Recursively drop body-like keys and mask path strings inside values.
pub fn redact_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| {
                    if body_keys().is_match(key) {
                        (key.clone(), Value::String("<redacted:body>".to_string()))
                    } else {
                        (key.clone(), redact_json(item))
                    }
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact_json).collect()),
        Value::String(text) => Value::String(redact_path_string(text)),
        other => other.clone(),
    }
}
