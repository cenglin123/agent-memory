//! Short exact queries over synthetic Codex and Claude Code body projections.

use agent_memory::recall::config::load_config;
use agent_memory::recall::fulltext::build::index_all;
use agent_memory::recall::read::{memory_read, ReadRequest};
use agent_memory::recall::search::{memory_search, SearchRequest};
use serde_json::{json, Value};

mod support;

const SESSION: &str = "11111111-1111-4111-8111-111111111111";
const OTHER: &str = "22222222-2222-4222-8222-222222222222";
const TIME: &str = "2026-01-02T00:00:00Z";
const BODY: &str = "zzmatch";
const OUTPUT: &str = "zzmatch output";

fn records(kind: &str, session: &str) -> Vec<Value> {
    let mut rows = if kind == "codex" {
        vec![
            json!({"type":"session_meta","timestamp":TIME,"payload":{"id":session,"source":"cli"}}),
            json!({"type":"response_item","timestamp":TIME,"payload":{
                "id":"title","type":"message","role":"user",
                "content":[{"type":"input_text","text":"plain heading"}]
            }}),
            json!({"type":"response_item","timestamp":TIME,"payload":{
                "id":"answer","type":"message","role":"assistant",
                "content":[{"type":"output_text","text":BODY}]
            }}),
            json!({"type":"response_item","timestamp":TIME,"payload":{
                "id":"out","type":"function_call_output","call_id":"call","output":OUTPUT
            }}),
        ]
    } else {
        vec![
            json!({"type":"user","timestamp":TIME,"sessionId":session,"uuid":"title",
                "message":{"content":"plain heading"}}),
            json!({"type":"assistant","timestamp":TIME,"sessionId":session,"uuid":"answer",
                "message":{"content":[{"type":"text","text":BODY}]}}),
            json!({"type":"user","timestamp":TIME,"sessionId":session,"uuid":"out",
                "message":{"content":[{"type":"tool_result","tool_use_id":"call","content":OUTPUT}]}}),
        ]
    };
    let answer = rows.len() - 2;
    rows[answer]["timestamp"] = json!("2026-01-02T00:01:02.999Z");
    rows[answer + 1]["timestamp"] = json!("2026-01-02T00:03:04.001Z");
    for marker in ["xx", "yy"] {
        let mut extra = rows[answer].clone();
        if kind == "codex" {
            extra["payload"]["id"] = json!(marker);
            extra["payload"]["content"][0]["text"] = json!(marker);
        } else {
            extra["uuid"] = json!(marker);
            extra["message"]["content"][0]["text"] = json!(marker);
        }
        if marker == "xx" {
            extra.as_object_mut().unwrap().remove("timestamp");
        } else {
            extra["timestamp"] = json!("invalid");
        }
        rows.push(extra);
    }
    rows
}

fn exercise(kind: &str) {
    let env = support::TestEnv::new();
    let root = env.root("source");
    let dir = root.join(if kind == "codex" {
        "sessions"
    } else {
        "project"
    });
    std::fs::create_dir_all(&dir).unwrap();
    for session in [SESSION, OTHER] {
        let file = if kind == "codex" {
            format!("rollout-2026-01-02T00-00-00-{session}.jsonl")
        } else {
            format!("{session}.jsonl")
        };
        let jsonl = records(kind, session)
            .iter()
            .map(|record| format!("{record}\n"))
            .collect::<String>();
        std::fs::write(dir.join(file), jsonl).unwrap();
    }
    let path = env.write_json(
        "scan.json",
        &json!({
            "version":2, "cache_root":env.root("cache"), "source_order":["fixture"],
            "sources":[{"source_id":"fixture","kind":kind,"root":root,"enabled":true,"index":true}],
            "domain":"default", "telemetry":{"enabled":false},
            "interpreter":{"kb":{"command":"C:/python/python.exe"}}
        }),
    );
    let config = load_config(&path).unwrap();
    let run = |args: Value| {
        let request = SearchRequest::parse(&args).unwrap();
        serde_json::to_value(memory_search(&config, &request)).unwrap()
    };
    let search = |query: &str, role: &str, kind: &str, since: &str| {
        run(json!({
            "query":query, "mode":"exact", "sources":["fixture"], "limit":1,
            "session_id":SESSION, "roles":[role], "kinds":[kind],
            "session_kinds":["interactive"], "since":since,
        }))
    };
    for indexed in [false, true] {
        if indexed {
            index_all(&config, None, false).unwrap();
        }
        let legacy = run(json!({"query":"zz","mode":"legacy"}));
        let hits = legacy["results"].as_array().unwrap();
        assert!(!hits.is_empty(), "{legacy}");
        assert!(
            hits.iter().all(|hit| hit.get("timestamp").is_none()),
            "{legacy}"
        );
        for marker in ["xx", "yy"] {
            let response = run(
                json!({"query":marker,"mode":"exact","session_id":SESSION,"roles":["assistant"]}),
            );
            let hits = response["results"].as_array().unwrap();
            assert_eq!(hits.len(), 1, "{response}");
            assert!(hits[0].get("timestamp").is_none(), "{response}");
        }
        for (role, unit_kind, expected, timestamp) in [
            ("assistant", "text", BODY, "2026-01-02T00:01:02Z"),
            ("tool", "tool_output", OUTPUT, "2026-01-02T00:03:04Z"),
        ] {
            let short = search("zz", role, unit_kind, "2026-01-01T00:00:00Z");
            let long = search(BODY, role, unit_kind, "2026-01-01T00:00:00Z");
            assert_eq!(short["results"].as_array().unwrap().len(), 1, "{short}");
            let reference = &short["results"][0]["ref"];
            assert_eq!(reference["locator"]["session_id"], SESSION, "{short}");
            assert_eq!(short["results"][0]["timestamp"], timestamp, "{short}");
            assert_eq!(reference, &long["results"][0]["ref"], "{long}");
            assert_eq!(long["results"][0]["timestamp"], timestamp, "{long}");
            let request = ReadRequest::parse(&json!({"ref":reference})).unwrap();
            let read = memory_read(&config, &request);
            assert!(read.ok, "{read:?}");
            assert_eq!(
                read.segments
                    .iter()
                    .map(|segment| segment.text.as_str())
                    .collect::<String>(),
                expected
            );
        }
        for (role, unit_kind, since) in [
            ("user", "text", "2026-01-01T00:00:00Z"),
            ("assistant", "tool_output", "2026-01-01T00:00:00Z"),
            ("assistant", "text", "2026-01-03T00:00:00Z"),
        ] {
            let response = search("zz", role, unit_kind, since);
            assert!(
                response["results"].as_array().unwrap().is_empty(),
                "{response}"
            );
        }
    }
}

#[test]
fn codex_short_body_scan_preserves_index_channels_and_refs() {
    exercise("codex");
}

#[test]
fn claude_short_body_scan_preserves_index_channels_and_refs() {
    exercise("claude_code");
}
