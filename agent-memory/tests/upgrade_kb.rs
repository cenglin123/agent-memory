//! Exercise the Windows installation layout through the public CLI. The only
//! carrier and reader fixtures are synthetic files under a temporary root.
#![cfg(windows)]

use agent_memory::recall::hash::file_sha256_streaming;
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

const READER: &str = r#"import json, os, sys, time
from pathlib import Path
from hashlib import sha256
assert sys.flags.isolated and sys.flags.no_site and sys.dont_write_bytecode
assert sys.argv[1] == 'kb'
root = Path(sys.argv[2]).parents[2]
note = root / 'alpha.md'
def authorize(req):
    rel = req['rel_path']
    bench = rel.startswith('bench') and rel.endswith('.md') and rel[5:-3].isdigit()
    ok = (rel == 'alpha.md' or bench) and not (root / 'revoked').exists()
    return {'ok': ok, 'sha256': sha256((root / rel).read_bytes()).hexdigest() if ok else None}
if sys.argv[3] == '--authorize-reference':
    print(json.dumps(authorize(json.loads(sys.stdin.readline()))))
    sys.exit()
def reply(query):
    detail = {'mode':'bm25','backend':'device_fts','scope':'notes','coverage':'complete'}
    rows = []
    if query.startswith('bench') and query[5:].isdigit():
        rows = [dict(path=query+'.md',chunk_text=query,chunk_index=0,score=1.0)]
    if query in ['partial', 'missing']:
        detail.update(reason='device_index_stale', degraded=True, next='Refresh the index.')
        if query == 'partial': detail['coverage'] = 'partial'
        else: del detail['coverage']
    if query == 'no_scope': del detail['scope']
    if query == 'wrong_scope': detail['scope'] = 'all'
    if query in ['found', 'exact_terms', 'unresolved','privacy']:
        paths = ['alpha.md'] if query != 'privacy' else ['.meta/private.md','.index/private.md','002-private/private.md','alias.md']
        rows = [dict(path=p, chunk_index=0, chunk_text='lost' if query=='unresolved' else 'fixture-token', score=1.0) for p in paths]
    return dict(ok=True, contract_version=1, vault_root=str(root), detail=detail, results=rows)
if sys.argv[3] == '--serve-stdio':
    print(json.dumps({'protocol':'kb-ask-worker@1','ready':True}),flush=True)
    for line in sys.stdin:
        req = json.loads(line)
        assert req['scope'] == 'notes'
        if req.get('op') == 'authorize_reference':
            with Path(__file__).with_suffix('.trace').open('a') as f:
                print(os.getpid(), file=f)
            if (root / 'slow_authorize').exists():
                time.sleep(5)
            result = authorize(req)
            print(json.dumps(dict(protocol='kb-ask-worker@1',id=req['id'],ok=True,exit_code=0 if result['ok'] else 12,response=result)),flush=True)
            continue
        if req['query'] == 'fallback':
            print('{}',flush=True)
        else:
            result = reply(req['query'])
            result['detail']['backend'] = 'warm_reader'
            print(json.dumps(dict(protocol='kb-ask-worker@1',id=req['id'],ok=True,exit_code=0,response=result)),flush=True)
else: print(json.dumps(reply(sys.argv[-1])))
"#;

struct Case {
    _temp: tempfile::TempDir,
    exe: PathBuf,
    root: PathBuf,
    reader: PathBuf,
    config: PathBuf,
}

impl Case {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let install = temp.path().join(".agent-memory");
        let exe = install.join("bin/agent-memory.exe");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_agent-memory"), &exe).unwrap();
        fs::write(install.join("install.json"), "{}").unwrap();
        let reader = install.join("kb-reader/reader.py");
        fs::create_dir_all(reader.parent().unwrap()).unwrap();
        fs::write(&reader, READER).unwrap();
        let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|d| d.join("python.exe"))
            .find(|p| p.is_absolute() && p.metadata().is_ok_and(|m| m.len() > 0))
            .expect("installed absolute Python interpreter");
        let manifest = json!({"schema":1, "python":python, "python_sha256": file_sha256_streaming(&python).unwrap(),
            "reader_sha256":file_sha256_streaming(&reader).unwrap(),"core_sha256":file_sha256_streaming(&exe).unwrap()});
        fs::write(reader.with_file_name("manifest.json"), manifest.to_string()).unwrap();
        let root = temp.path().join("vault");
        let trap = root.join(".meta/scripts/ask.py");
        fs::create_dir_all(trap.parent().unwrap()).unwrap();
        fs::write(
            &trap,
            "from pathlib import Path\nPath(__file__).with_name('executed').touch()\n",
        )
        .unwrap();
        for path in [
            "alpha.md",
            ".meta/private.md",
            ".index/private.md",
            "002-private/private.md",
        ] {
            let note = root.join(path);
            fs::create_dir_all(note.parent().unwrap()).unwrap();
            fs::write(note, "fixture-token").unwrap();
        }
        fs::hard_link(root.join(".meta/private.md"), root.join("alias.md")).unwrap();
        let config = temp.path().join("config.json");
        let conf = json!({"version":1,"source_order":["kb"],"sources":[{"source_id":"kb","kind":"kb","root":root,"enabled":true}],
            "interpreter":{"kb":{"command":python,"args":["-B","-X","utf8"],"env":{"PYTHONUTF8":"1"}}}});
        fs::write(&config, conf.to_string()).unwrap();
        Self {
            _temp: temp,
            exe,
            root,
            reader,
            config,
        }
    }

    fn run(&self, verb: &str, request: Value) -> Value {
        self.run_with(verb, request, &[])
    }

    fn run_with(&self, verb: &str, request: Value, flags: &[&str]) -> Value {
        let result = Command::new(&self.exe)
            .arg(verb)
            .arg("--config")
            .arg(&self.config)
            .args(flags)
            .arg("--request")
            .arg(request.to_string())
            .current_dir(self.exe.parent().unwrap())
            .output()
            .unwrap();
        assert!(!self.root.join(".meta/scripts/executed").exists());
        serde_json::from_slice(&result.stdout).unwrap_or_else(|_| {
            panic!(
                "invalid CLI response: {} {}",
                String::from_utf8_lossy(&result.stderr),
                String::from_utf8_lossy(&result.stdout)
            )
        })
    }

    fn search(&self, q: &str) -> Value {
        self.run("memory_search", json!({"query":q,"sources":["kb"]}))
    }
}

#[test]
fn managed_query_reports_coverage_and_refuses_unapproved_carriers() {
    let c = Case::new();
    let empty = c.search("absent");
    assert_eq!(empty["source_status"][0]["status"], "empty", "{empty}");
    for query in ["partial", "missing"] {
        let answer = c.search(query);
        let status = &answer["source_status"][0];
        assert_eq!(status["status"], "partial", "{answer}");
        assert_eq!(status["detail"]["coverage"]["reason"], "device_index_stale");
        assert_eq!(status["detail"]["coverage"]["backend"], "device_fts");
        assert_eq!(status["detail"]["coverage"]["degraded"], true);
        assert!(answer["warnings"].as_array().unwrap().is_empty());
    }
    for query in ["no_scope", "wrong_scope"] {
        let answer = c.search(query);
        assert_eq!(
            answer["source_status"][0]["detail"]["reason"],
            "kb_notes_scope_unconfirmed"
        );
        assert!(answer["results"].as_array().unwrap().is_empty());
    }
    let filtered = c.run(
        "memory_search",
        json!({"query":"exact_terms","sources":["kb"],"mode":"exact"}),
    );
    assert_eq!(
        filtered["source_status"][0]["detail"]["reason"],
        "exact_terms_filtered"
    );
    for q in ["privacy", "unresolved"] {
        let answer = c.search(q);
        assert_eq!(answer["source_status"][0]["code"], "CONTENT_UNRESOLVED");
        assert!(answer["results"].as_array().unwrap().is_empty());
    }
}

#[test]
fn managed_read_checks_current_authorization_version_and_installed_reader() {
    let c = Case::new();
    let answer = c.search("found");
    let reference = answer["results"][0]["ref"].clone();
    assert!(reference.is_object(), "{answer}");
    let strict = c.run_with(
        "memory_search",
        json!({"query":"found"}),
        &["--strict-snapshot"],
    );
    assert_eq!(
        strict["source_status"][0]["detail"]["reason"],
        "strict_snapshot_unsupported_for_managed_kb"
    );
    let strict = c.run_with(
        "memory_read",
        json!({"ref": reference}),
        &["--strict-snapshot"],
    );
    assert_eq!(strict["ok"], false);
    let read = |r: &Value| c.run("memory_read", json!({"ref": r}));
    assert_eq!(read(&reference)["text"], "fixture-token");
    for path in [
        ".meta/private.md",
        ".index/private.md",
        "002-private/private.md",
        "alias.md",
    ] {
        let mut forged = reference.clone();
        forged["rel_path"] = Value::from(path);
        assert_eq!(read(&forged)["ok"], false);
    }
    fs::write(c.root.join("revoked"), "").unwrap();
    assert_eq!(read(&reference)["ok"], false);
    fs::remove_file(c.root.join("revoked")).unwrap();
    fs::write(
        c.root.join("alpha.md"),
        "fixture-token changed outside the selected span",
    )
    .unwrap();
    assert_eq!(read(&reference)["ok"], false);
    fs::write(&c.reader, "# changed").unwrap();
    assert_eq!(
        c.search("found")["source_status"][0]["detail"]["reason"],
        "kb_reader_hash_mismatch"
    );
    assert_eq!(read(&reference)["ok"], false);
    fs::remove_file(&c.reader).unwrap();
    assert_eq!(
        c.search("found")["source_status"][0]["status"],
        "unavailable"
    );
}

#[test]
fn managed_mcp_uses_verified_reader_for_warm_and_cold_fallback() {
    let c = Case::new();
    let mut child = Command::new(&c.exe)
        .arg("mcp")
        .arg("--config")
        .arg(&c.config)
        .env("AGENT_MEMORY_KB_SERVE_STDIO", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    writeln!(pipe,"{}",json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}})).unwrap();
    writeln!(
        pipe,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}})
    )
    .unwrap();
    for (id, query) in [(2, "absent"), (3, "fallback")] {
        writeln!(pipe,"{}",json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"memory_search","arguments":{"query":query,"sources":["kb"]}}})).unwrap();
    }
    drop(pipe);
    let result = child.wait_with_output().unwrap();
    let frames: Vec<Value> = std::str::from_utf8(&result.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (id, backend) in [(2, "warm_reader"), (3, "device_fts")] {
        let frame = frames.iter().find(|frame| frame["id"] == id).unwrap();
        assert_eq!(
            frame["result"]["structuredContent"]["source_status"][0]["detail"]["coverage"]
                ["backend"],
            backend,
            "{frame}"
        );
    }
    assert!(!c.root.join(".meta/scripts/executed").exists());
}

#[test]
fn offline_note_is_unavailable_until_it_is_local_again() {
    use std::os::windows::ffi::OsStrExt;
    extern "system" {
        fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32;
    }
    let c = Case::new();
    let result = c.search("found");
    let reference = &result["results"][0]["ref"];
    assert!(reference.is_object());
    let path: Vec<u16> = c
        .root
        .join("alpha.md")
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    // An ordinary temporary NTFS file, without a OneDrive account or provider.
    // OFFLINE alone is sufficient to decline even if REPARSE_POINT is absent.
    assert_ne!(unsafe { SetFileAttributesW(path.as_ptr(), 0x1020) }, 0);
    let search = c.search("found");
    let read = c.run("memory_read", json!({"ref": reference}));
    assert_ne!(unsafe { SetFileAttributesW(path.as_ptr(), 0x20) }, 0);
    assert!(search["results"].as_array().unwrap().is_empty());
    assert_eq!(search["source_status"][0]["status"], "partial");
    assert_eq!(read["ok"], false);
    assert_eq!(
        c.run("memory_read", json!({"ref": reference}))["text"],
        "fixture-token"
    );
}

struct McpClient {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    fn start(c: &Case, opt_out: bool) -> Self {
        Self::open(&c.exe, &c.config, opt_out)
    }

    fn open(exe: &Path, config: &Path, opt_out: bool) -> Self {
        let mut cmd = Command::new(exe);
        cmd.arg("mcp").arg("--config").arg(config);
        cmd.env_remove("AGENT_MEMORY_KB_SERVE_STDIO");
        if opt_out {
            cmd.env("AGENT_MEMORY_KB_SERVE_STDIO", "0");
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}})).unwrap();
        let mut client = Self {
            child,
            input: Some(input),
            output,
            next_id: 2,
        };
        assert_eq!(client.read()["id"], 1);
        writeln!(
            client.input.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}})
        )
        .unwrap();
        client
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        assert!(self.output.read_line(&mut line).unwrap() > 0);
        serde_json::from_str(&line).unwrap()
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":name,"arguments":args}});
        writeln!(self.input.as_mut().unwrap(), "{frame}").unwrap();
        let reply = self.read();
        assert_eq!(reply["id"], id);
        reply["result"]["structuredContent"].clone()
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        drop(self.input.take());
        let _ = self.child.wait();
    }
}

#[test]
fn managed_default_worker_rechecks_policy_and_reader_for_each_request() {
    let c = Case::new();
    let query = json!({"query":"found","sources":["kb"]});
    let mut client = McpClient::start(&c, false);
    let found = client.call("memory_search", query.clone());
    assert_eq!(
        found["source_status"][0]["detail"]["coverage"]["backend"], "warm_reader",
        "{found}"
    );
    let read = json!({"ref": found["results"][0]["ref"]});
    assert_eq!(
        client.call("memory_read", read.clone())["text"],
        "fixture-token"
    );
    fs::write(c.root.join("revoked"), "").unwrap();
    assert_ne!(client.call("memory_read", read.clone())["ok"], true);
    fs::remove_file(c.root.join("revoked")).unwrap();
    assert_eq!(
        client.call("memory_read", read.clone())["text"],
        "fixture-token"
    );
    let trace = fs::read_to_string(c.reader.with_extension("trace")).unwrap();
    let pids: Vec<_> = trace.lines().collect();
    assert_eq!(pids.len(), 3);
    assert!(pids.iter().all(|pid| *pid == pids[0]));
    let original_config = fs::read(&c.config).unwrap();
    let mut config: Value = serde_json::from_slice(&original_config).unwrap();
    config["sources"][0]["enabled"] = false.into();
    config["sources"].as_array_mut().unwrap().push(json!({
        "source_id":"other","kind":"kb","enabled":true,"root":c._temp.path().join("other")
    }));
    config["source_order"] = json!(["other"]);
    fs::write(&c.config, config.to_string()).unwrap();
    assert_eq!(
        client.call("memory_read", read.clone())["code"],
        "REF_SOURCE_MISMATCH"
    );
    assert_eq!(
        fs::read_to_string(c.reader.with_extension("trace")).unwrap(),
        trace
    );
    fs::write(&c.config, original_config).unwrap();
    let manifest = c.reader.with_file_name("manifest.json");
    let original_manifest = fs::read(&manifest).unwrap();
    let mut changed: Value = serde_json::from_slice(&original_manifest).unwrap();
    changed["core_sha256"] = "0".repeat(64).into();
    fs::write(&manifest, changed.to_string()).unwrap();
    assert_eq!(
        client.call("memory_read", read.clone())["detail"]["reason"],
        "kb_reader_hash_mismatch"
    );
    fs::write(&manifest, original_manifest).unwrap();
    fs::write(c.root.join("alpha.md"), "different").unwrap();
    assert_ne!(client.call("memory_read", read.clone())["ok"], true);
    fs::write(&c.reader, "# changed").unwrap();
    let failed = client.call("memory_search", query.clone());
    assert_eq!(
        failed["source_status"][0]["detail"]["reason"],
        "kb_reader_hash_mismatch"
    );
    assert_ne!(client.call("memory_read", read.clone())["ok"], true);
    // If a repair removes both markers, an existing server must still refuse
    // to execute the project helper.
    let install = c.reader.parent().unwrap().parent().unwrap();
    fs::rename(install.join("kb-reader"), install.join("retired-reader")).unwrap();
    fs::remove_file(install.join("install.json")).unwrap();
    assert_eq!(
        client.call("memory_search", query.clone())["source_status"][0]["status"],
        "unavailable"
    );
    // A brand-new process never saw either installation marker.
    assert_eq!(
        c.search("found")["source_status"][0]["status"],
        "unavailable"
    );
    assert_ne!(c.run("memory_read", read.clone())["ok"], true);
    let mut fresh = McpClient::start(&c, false);
    assert_eq!(
        fresh.call("memory_search", query)["source_status"][0]["status"],
        "unavailable"
    );
    assert_ne!(fresh.call("memory_read", read)["ok"], true);
    assert!(!c.root.join(".meta/scripts/executed").exists());
}

#[test]
fn managed_worker_honors_opt_out_and_reports_reader_timeout() {
    let c = Case::new();
    let query = json!({"query":"found","sources":["kb"]});
    let mut cold = McpClient::start(&c, true);
    let found = cold.call("memory_search", query.clone());
    assert_eq!(
        found["source_status"][0]["detail"]["coverage"]["backend"],
        "device_fts"
    );
    let read = json!({"ref":found["results"][0]["ref"]});
    assert_eq!(
        cold.call("memory_read", read.clone())["text"],
        "fixture-token"
    );
    assert!(!c.reader.with_extension("trace").exists());
    drop(cold);

    let mut config: Value = serde_json::from_slice(&fs::read(&c.config).unwrap()).unwrap();
    config["interpreter"]["kb"]["timeout_ms"] = 1000.into();
    fs::write(&c.config, config.to_string()).unwrap();
    let mut client = McpClient::start(&c, false);
    fs::write(c.root.join("slow_authorize"), "").unwrap();
    let timeout = client.call("memory_read", read.clone());
    assert_eq!(timeout["code"], "REF_READ_FAILED", "{timeout}");
    assert_eq!(
        timeout["detail"]["reason"],
        "kb_reference_authorization_timeout"
    );
    fs::remove_file(c.root.join("slow_authorize")).unwrap();
    assert_eq!(client.call("memory_read", read)["text"], "fixture-token");
}

/// Optional AM_KB_BENCH_FIXTURE points at a JSON file for a staged executable
/// and isolated config. Each item names an independent known answer, e.g.
/// {"exe":"...","config":"...","items":[{"request":{"query":"alpha","sources":["kb"],"mode":"exact"},
/// "path":"a.md","text":"alpha","backend":"device_fts","mode":"bm25"}]}.
/// A missing fixture uses the synthetic transport only. No real model or
/// index performance claim can be made from that default.
#[test]
#[ignore = "end-to-end timing; run explicitly on the intended isolated installation"]
fn managed_mcp_latency() {
    use serde::Deserialize;
    use std::collections::BTreeMap;
    use std::time::Instant;

    #[derive(Deserialize)]
    struct Item {
        request: Value,
        path: String,
        text: String,
        backend: String,
        mode: String,
    }
    #[derive(Deserialize)]
    struct Fixture {
        exe: PathBuf,
        config: PathBuf,
        items: Vec<Item>,
    }

    let temp_case;
    let fixture: Fixture;
    let label;
    if let Some(path) = std::env::var_os("AM_KB_BENCH_FIXTURE") {
        fixture = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        label = "supplied_fixture";
    } else {
        temp_case = Case::new();
        let items = (0..50)
            .map(|i| {
                let text = format!("bench{i:03}");
                let path = format!("{text}.md");
                fs::write(temp_case.root.join(&path), &text).unwrap();
                Item {
                    request: json!({"query":text,"sources":["kb"],"mode":"exact"}),
                    path,
                    text,
                    backend: "warm_reader".into(),
                    mode: "bm25".into(),
                }
            })
            .collect();
        fixture = Fixture {
            exe: temp_case.exe.clone(),
            config: temp_case.config.clone(),
            items,
        };
        label = "synthetic_transport";
    }
    assert!(!fixture.items.is_empty());
    let started = Instant::now();
    let mut client = McpClient::open(&fixture.exe, &fixture.config, false);
    let startup_us = started.elapsed().as_micros();
    let mut by_operation: BTreeMap<String, Vec<(u128, bool)>> = BTreeMap::new();
    let mut cases = Vec::new();
    let mut cold_search_us = None;
    for (i, item) in fixture.items.iter().enumerate() {
        let started = Instant::now();
        let reply = client.call("memory_search", item.request.clone());
        let search_us = started.elapsed().as_micros();
        let coverage = &reply["source_status"][0]["detail"]["coverage"];
        let complete = reply["source_status"][0]["status"] == "ok"
            && coverage["coverage"] == "complete"
            && coverage["backend"] == item.backend
            && coverage["mode"] == item.mode
            && coverage["degraded"] != true;
        let reference = reply["results"].as_array().and_then(|rows| {
            rows.iter()
                .map(|row| &row["ref"])
                .find(|r| r["rel_path"] == item.path)
        });
        let search_ok = complete && reference.is_some();
        if i == 0 {
            cold_search_us = Some(search_us);
        } else {
            by_operation
                .entry(format!("search/{}/{}", item.backend, item.mode))
                .or_default()
                .push((search_us, search_ok));
        }
        let mut read_sample = None;
        if let Some(reference) = reference {
            let started = Instant::now();
            let read = client.call("memory_read", json!({"ref":reference}));
            let elapsed = started.elapsed().as_micros();
            let ok = read["ok"] == true
                && read["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(&item.text));
            by_operation
                .entry("read".into())
                .or_default()
                .push((elapsed, ok));
            read_sample = Some(json!({"us":elapsed,"ok":ok}));
        }
        cases.push(
            json!({"index":i,"search_us":search_us,"search_ok":search_ok,"read":read_sample,
            "coverage":coverage,"search_status":reply["source_status"][0]["status"]}),
        );
    }
    let stats: BTreeMap<_, _> = by_operation
        .into_iter()
        .map(|(op, mut samples)| {
            samples.sort_unstable_by_key(|s| s.0);
            let n = samples.len();
            let failures = samples.iter().filter(|(_, ok)| !*ok).count();
            (
                op,
                json!({"samples":n,"errors":failures,"p50_us":samples[(n*50).div_ceil(100)-1].0,
                   "p95_us":samples[(n*95).div_ceil(100)-1].0}),
            )
        })
        .collect();
    let passed = cases
        .iter()
        .all(|s| s["search_ok"] == true && s["read"]["ok"] == true);
    let report = json!({"fixture":label,"requests":fixture.items.len(),"startup_us":startup_us,
        "first_search_us":cold_search_us,"stats":stats,"all_correct":passed,"items":cases});
    if let Some(path) = std::env::var_os("AM_KB_BENCH_OUTPUT") {
        fs::write(path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    }
    println!(
        "fixture={label} startup_us={startup_us} first_search_us={cold_search_us:?} stats={}",
        report["stats"]
    );
    assert!(passed, "one or more expected results or readbacks failed");
}
