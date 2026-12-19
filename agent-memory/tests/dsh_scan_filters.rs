mod support;

use agent_memory::recall::config::load_config;
use agent_memory::recall::fulltext::build::index_all;
use agent_memory::recall::read::{memory_read, ReadRequest};
use agent_memory::recall::search::{memory_search, SearchRequest};
use serde_json::{json, Value};

#[test]
fn short_body_matches_use_dsh_projection_and_read_back_the_original_event() {
    let env = support::TestEnv::new();
    let root = env.root("dsh");
    let id = "11111111-1111-4111-8111-111111111111";
    let dir = root.join("--project--").join(format!("session-{id}"));
    std::fs::create_dir_all(&dir).unwrap();
    let events = [
        json!({"type":"session","version":4,"id":id,"cwd":"C:/project"}),
        json!({"type":"session/title","data":{"title":"ordinary title"}}),
        json!({"type":"user/message","seq":1,"time":2999,"data":{"content":"修订 user"}}),
        json!({"type":"assistant/message","seq":2,"time":1000,
            "data":{"message":{"role":"assistant","content":"修订 assistant"}}}),
        json!({"type":"tool/call","seq":3,"time":3000,
            "data":{"name":"edit","arguments":"修订 input"}}),
        json!({"type":"tool/result","seq":4,"time":4000,
            "data":{"message":{"content":[{"type":"text","text":"修订 output"}]}}}),
        json!({"type":"user/message","seq":5,"data":{"content":"未知 time"}}),
        json!({"type":"user/message","seq":6,"time":-1,"data":{"content":"无效 time"}}),
    ];
    let mut log = Vec::new();
    for event in events {
        serde_json::to_writer(&mut log, &event).unwrap();
        log.push(b'\n');
    }
    std::fs::write(
        dir.join("session.v4.jsonl.zstd"),
        zstd::stream::encode_all(log.as_slice(), 1).unwrap(),
    )
    .unwrap();
    let config = load_config(&env.write_json(
        "config.json",
        &json!({
            "version":2, "sources":[{"source_id":"dsh","kind":"dsh","root":root,"enabled":true}],
            "source_order":["dsh"], "cache_root":env.root("cache"), "domain":"default",
            "interpreter":{"kb":{"command":"C:/python/python.exe"}}, "telemetry":{"enabled":false}
        }),
    ))
    .unwrap();
    let search = |request: Value| {
        let request = SearchRequest::parse(&request).unwrap();
        serde_json::to_value(memory_search(&config, &request)).unwrap()
    };
    for indexed in [false, true] {
        if indexed {
            index_all(&config, None, false).unwrap();
        }
        let legacy = search(json!({"query":"修订","mode":"legacy"}));
        let hits = legacy["results"].as_array().unwrap();
        assert!(!hits.is_empty(), "{legacy}");
        assert!(
            hits.iter().all(|hit| hit.get("timestamp").is_none()),
            "{legacy}"
        );
        for (query, seq) in [("未知", 5), ("无效", 6)] {
            let response = search(json!({"query":query,"mode":"exact","roles":["user"]}));
            let hits = response["results"].as_array().unwrap();
            assert_eq!(hits.len(), 1, "{response}");
            assert_eq!(hits[0]["ref"]["locator"]["event_seq"], seq);
            assert!(hits[0].get("timestamp").is_none(), "{response}");
        }
        for (role, kind, seq, seconds, text) in [
            ("user", "text", 1, 2, "修订 user"),
            ("assistant", "text", 2, 1, "修订 assistant"),
            ("tool", "tool_input", 3, 3, "edit\n修订 input"),
            ("tool", "tool_output", 4, 4, "修订 output"),
        ] {
            let response = search(json!({
                "query":"修订", "mode":"exact", "roles":[role], "kinds":[kind],
                "session_id":id, "session_kinds":["interactive"]
            }));
            let hits = response["results"].as_array().unwrap();
            assert_eq!(hits.len(), 1, "{response}");
            assert_eq!(hits[0]["title"], "ordinary title");
            assert_eq!(hits[0]["role"], role);
            assert_eq!(hits[0]["kind"], kind);
            assert_eq!(hits[0]["session_kind"], "interactive");
            let reference = &hits[0]["ref"];
            assert_eq!(reference["locator"]["event_seq"], seq);
            let timestamp = format!("1970-01-01T00:00:{seconds:02}Z");
            assert_eq!(hits[0]["timestamp"], timestamp, "{response}");
            let long = search(json!({
                "query":text.split_whitespace().last().unwrap(),"mode":"exact",
                "roles":[role],"kinds":[kind],"session_id":id
            }));
            assert_eq!(long["results"][0]["ref"], *reference, "{long}");
            assert_eq!(long["results"][0]["timestamp"], timestamp, "{long}");
            let request = ReadRequest::parse(&json!({"ref":reference})).unwrap();
            let read = serde_json::to_value(memory_read(&config, &request)).unwrap();
            assert_eq!(read["text"], text, "{read}");
        }
        for filter in [
            json!({"roles":["user"], "kinds":["tool_input"]}),
            json!({"session_id":"unrelated"}),
            json!({"session_id":format!("session-{id}"), "roles":["user"]}),
            json!({"session_kinds":["worker"]}),
            json!({"since":"1970-01-01T00:00:05Z"}),
            json!({"query":"未知", "until":"1970-01-01T00:00:05Z"}),
        ] {
            let mut request = json!({"query":"修订","mode":"exact"});
            request
                .as_object_mut()
                .unwrap()
                .extend(filter.as_object().unwrap().clone());
            let response = search(request);
            assert_eq!(response["results"], json!([]), "{response}");
        }
    }
}
