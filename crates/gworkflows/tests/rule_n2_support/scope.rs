use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use gobby_workflows::normalize::scope_probes as probes;
use serde_json::{Value, json};

use super::rule_n2_support::Handler;

const HANDLERS: &[(&str, Handler)] = &[
    ("path_scope_metadata", probes::path_scope_metadata),
    ("shell_body_scope", probes::shell_body_scope),
    ("node_write_path_scope", probes::node_write_path_scope),
    (
        "node_script_or_transfer_scope",
        probes::node_script_or_transfer_scope,
    ),
    ("script_read_limits", probes::script_read_limits),
];
const ROOT: &str = "/scope-fixture/repo";
const SCRIPT: &str = "/scope-fixture/repo/sample.sh";

pub(super) fn require_scope_handler(entry: &str) -> Handler {
    HANDLERS
        .iter()
        .chain(super::navigation::HANDLERS)
        .find_map(|&(name, run)| (name == entry).then_some(run))
        .unwrap_or_else(|| panic!("missing RULE-N2 handler for {entry}"))
}

/// The test adapter scripts checkout replies and reports actual calls, including hub calls.
/// Completion means every supplied reply was consumed and no unscripted request was made.
pub(super) fn replay(run: Handler, query: Value, steps: &[(Value, Value)]) -> Value {
    let requests: Vec<_> = steps.iter().map(|(request, _)| request).collect();
    let script: Vec<_> = steps
        .iter()
        .map(|(request, reply)| json!({ "request": request, "reply": reply }))
        .collect();
    let observed = run(&json!({ "query": query, "script": script }));
    assert_eq!(observed["requests"], json!(requests), "query: {query}");
    assert_eq!(observed["replay_complete"], true, "query: {query}");
    observed.get("result").expect("handler result").clone()
}

#[test]
fn path_scope_vectors_equal() {
    let run = require_scope_handler("path_scope_metadata");
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/rules/normalize_vectors.json"
    ))
    .expect("valid Python normalization oracle");
    let vectors = fixture["vectors"]
        .as_array()
        .expect("normalization vectors array");
    let rows: Vec<_> = vectors
        .iter()
        .filter(|row| {
            row["entry"] == "gobby.hooks._path_scope.apply_path_scope_metadata"
                && row["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("entry-apply_path_scope_metadata"))
        })
        .collect();
    assert_eq!(rows.len(), 6);
    for row in rows {
        assert_eq!(run(&row["input"]), row["expect"], "{}", row["id"]);
    }
    let id = "contrast-_path_scope.apply_path_scope_metadata";
    let contrast = vectors.iter().find(|row| row["id"] == id).expect(id);
    // The oracle records no return value or argument mutation. The probe returns the
    // metadata argument after the call, so equality proves the argument stayed intact.
    assert_eq!(contrast["expect"], Value::Null, "{id}");
    assert_eq!(
        run(&contrast["input"]),
        contrast["input"]["args"][1],
        "{id}"
    );
}

#[test]
fn inline_shell_tracks_read_write_and_opaque() {
    let run = require_scope_handler("shell_body_scope");
    for (body, expected) in [
        (
            "cat input.txt",
            json!({"kind":"read", "read_only":true, "write_paths":[], "scope_unknown":false}),
        ),
        (
            "touch output.txt",
            json!({"kind":"write", "read_only":false, "write_paths":["/scope-fixture/repo/output.txt"],
                   "scope_unknown":false}),
        ),
    ] {
        assert_eq!(
            replay(run, json!({"argv":["sh","-c",body], "cwd":ROOT}), &[],),
            expected,
            "{body}"
        );
    }
    assert_eq!(
        replay(
            run,
            json!({"argv":["sh","sample.sh"], "cwd":ROOT, "origin":"node"}),
            &[
                resolve_script("sample.sh", ROOT),
                (script_probe(65_537), json!({"error":"unreadable"})),
            ],
        ),
        json!({"kind":"execute", "read_only":false, "write_paths":[], "scope_unknown":true}),
    );
}

#[test]
fn site_row_8_scope_fails_closed() {
    let run = require_scope_handler("node_write_path_scope");
    let path = "/scope-fixture/other/target.txt";
    let query = json!({"origin":"node", "checkout":ROOT, "path":path});
    let request = json!({"op":"paths", "paths":[path], "cwd":ROOT, "read_limit":null});
    for reply in [json!({"error":"node_reply_lost"}), json!({"files":[]})] {
        assert_eq!(
            replay(run, query.clone(), &[(request.clone(), reply)]),
            json!({"scope":"unknown", "canonical_repo_mutation":true,
                   "canonical_repo_mutation_scope_unknown":true}),
        );
    }
    assert_eq!(
        replay(
            run,
            query,
            &[(
                request,
                json!({"files":[{"resolved":path, "kind":"outside"}]})
            )],
        ),
        json!({"scope":"external", "canonical_repo_mutation":false}),
    );
}

#[test]
fn checkout_refusal_never_reads_hub() {
    let run = require_scope_handler("node_write_path_scope");
    let request = json!({"op":"paths", "paths":["output.txt"], "cwd":ROOT, "read_limit":null});
    let query = json!({
        "origin":"node", "checkout":ROOT, "path":"output.txt",
        "event_cwd":"/host-fixture/foreign", "event_machine_id":"forged-machine-id",
        "hub_files":{"/host-fixture/foreign/output.txt":"host-only marker"},
    });
    assert_eq!(
        replay(run, query, &[(request, json!({"error":"outside"}))]),
        json!({"scope":"unknown", "canonical_repo_mutation":true,
               "canonical_repo_mutation_scope_unknown":true}),
    );
}

#[test]
fn site_row_18_opaque_script_and_transfer() {
    let run = require_scope_handler("node_script_or_transfer_scope");
    let script_query = json!({"origin":"node", "argv":["./sample.sh"], "cwd":ROOT});
    let header = (script_probe(512), script_bytes("#!/bin/sh\n"));
    let body_resolve = resolve_script(SCRIPT, ROOT);
    assert_eq!(
        replay(
            run,
            script_query.clone(),
            &[
                resolve_script("./sample.sh", ROOT),
                header.clone(),
                body_resolve.clone(),
                (script_probe(65_537), json!({"error":"refused"})),
            ],
        ),
        json!({"scope_unknown":true, "write_paths":[]}),
    );
    assert_eq!(
        replay(
            run,
            script_query,
            &[
                resolve_script("./sample.sh", ROOT),
                header,
                body_resolve,
                (script_probe(65_537), script_bytes("touch output.txt\n")),
            ],
        ),
        json!({"scope_unknown":false, "write_paths":["/scope-fixture/repo/output.txt"]}),
    );

    let transfer = json!({"origin":"node", "argv":["cp","source.txt","dest"], "cwd":ROOT});
    let destination = json!({"op":"paths", "paths":["/scope-fixture/repo/dest"], "cwd":ROOT,
                             "read_limit":null});
    assert_eq!(
        replay(
            run,
            transfer.clone(),
            &[(destination.clone(), json!({"error":"refused"}))]
        ),
        json!({"scope_unknown":true, "write_paths":[]}),
    );
    assert_eq!(
        replay(
            run,
            transfer,
            &[(
                destination,
                json!({"files":[{
                    "resolved":"/scope-fixture/repo/dest", "kind":"dir"
                }]})
            )],
        ),
        json!({"scope_unknown":false, "write_paths":["/scope-fixture/repo/dest/source.txt"]}),
    );
}

fn resolve_script(word: &str, cwd: &str) -> (Value, Value) {
    (
        json!({"op":"paths", "paths":[word], "cwd":cwd, "read_limit":null}),
        json!({"files":[{"resolved":SCRIPT,"kind":"file"}]}),
    )
}

fn script_probe(limit: usize) -> Value {
    json!({"op":"paths","paths":[SCRIPT],"cwd":ROOT,"read_limit":limit})
}

fn script_bytes(text: &str) -> Value {
    json!({"files":[{"resolved":SCRIPT,"kind":"file","data":{"text":text}}]})
}

fn prefix(path: &str, limit: usize) -> Value {
    json!({"op":"prefix", "path":path, "limit":limit})
}

struct LocalScriptDir(PathBuf);

impl Drop for LocalScriptDir {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("sample.sh"));
        let _ = fs::remove_dir(&self.0);
    }
}

fn check_local_prefix_refusal() {
    // RULE-N1 bbc16748d103 tests the worker controls directly:
    // bounded_prefix_timeout_does_not_hide_later_reads covers an in-flight deadline,
    // a later successful read and refusal while both workers are parked.
    // a_worker_freed_after_the_deadline_never_starts_the_waiting_read covers queue expiry.
    // Here the same local request must go from opaque to proved only after its file exists.
    let run = require_scope_handler("shell_body_scope");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("test clock after the Unix epoch")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("rule-n2-prefix-{}-{nonce}", std::process::id()));
    fs::create_dir(&path).expect("create isolated script directory");
    let directory = LocalScriptDir(path);
    let root = directory
        .0
        .canonicalize()
        .expect("resolve script directory");
    let request = json!({
        "query":{"origin":"local","checkout":root,"cwd":root,"argv":["sh","sample.sh"]},
        "script":[],
    });
    assert_eq!(
        run(&request)["result"],
        json!({"kind":"execute", "read_only":false, "write_paths":[], "scope_unknown":true}),
    );

    let target = format!("output-{nonce}.txt");
    fs::write(root.join("sample.sh"), format!("touch {target}\n")).expect("write inert shell text");
    assert_eq!(
        run(&request)["result"],
        json!({"kind":"write","read_only":false,"write_paths":[root.join(target)],
               "scope_unknown":false}),
    );
}

#[test]
fn read_limits_preserve_exact_edges() {
    let run = require_scope_handler("script_read_limits");
    for (bytes, opaque) in [(65_535, false), (65_536, false), (65_537, true)] {
        assert_eq!(
            replay(
                run,
                json!({"scenario":"body", "cwd":ROOT, "argv":["sh","sample.sh"]}),
                &[(prefix(SCRIPT, 65_537), json!({"repeat":" ", "bytes":bytes}))],
            ),
            json!({"opaque":opaque}),
            "body length {bytes}",
        );
    }
    for (depth, opaque) in [(7, false), (8, true)] {
        let reads = [(prefix(SCRIPT, 65_537), json!({"text":"printf example\n"}))];
        assert_eq!(
            replay(
                run,
                json!({"scenario":"wrapper_depth", "depth":depth, "argv":["sh","sample.sh"],
                       "cwd":ROOT}),
                if opaque { &[] } else { &reads },
            ),
            json!({"opaque":opaque}),
            "wrapper depth {depth}",
        );
    }
    for scripts in [8, 9] {
        let steps: Vec<_> = (0..scripts.min(8))
            .map(|index| {
                let path = format!("{ROOT}/sample-{index}.sh");
                (prefix(&path, 65_537), json!({"text":"printf example\n"}))
            })
            .collect();
        assert_eq!(
            replay(
                run,
                json!({"scenario":"body_budget", "cwd":ROOT, "scripts":scripts}),
                &steps
            ),
            json!({"proved":scripts.min(8), "opaque":scripts - scripts.min(8)}),
        );
    }
    check_local_prefix_refusal();
    super::navigation::check_navigation_limits();
}

/// `path_execution` on a local file: null, or its script fields.
const PATH_EXECUTION: Option<Handler> = Some(probes::path_execution_probe);
/// Lane-local waiver for a header read that cuts the first line.
const HEADER_CUT: &str = "shell-execution.script-header-cut-line";

/// How `path_execution` reads a header.
enum Header {
    Opaque,
    Native,
    /// A shell script, with its `pipeline_subshell`.
    Script(bool),
}

struct LocalHeaderDir(PathBuf);

impl Drop for LocalHeaderDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A path-invoked script whose first line has no newline within the 512-byte header read,
/// where the read filled the bound, is opaque; Python judged the cut line. A native
/// executable stays native, and a whole first line reads as before.
#[test]
fn script_header_cut_line_is_opaque() {
    let run = PATH_EXECUTION.expect("missing RULE-N2 path execution probe");
    let waivers: Value =
        serde_json::from_str(include_str!("../fixtures/rule_n2/waivers.json")).expect("waivers");
    assert!(
        waivers["waivers"]
            .as_array()
            .expect("waiver entries")
            .iter()
            .any(|entry| entry["id"] == HEADER_CUT),
        "{HEADER_CUT}"
    );
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("test clock after the Unix epoch")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("rule-n2-header-{}-{nonce}", std::process::id()));
    fs::create_dir(&path).expect("create isolated script directory");
    let directory = LocalHeaderDir(path);
    let root = directory
        .0
        .canonicalize()
        .expect("resolve script directory");
    let line = |head: &str, length: usize| format!("{head}{}", "x".repeat(length - head.len()));
    let rows = [
        // 1. A 600-byte #! line: the read holds only its first 512 bytes.
        (
            "long-shell-line",
            format!("{}\nprintf sample\n", line("#!/bin/sh ", 600)).into_bytes(),
            Header::Opaque,
        ),
        // 2. `lastpipe` starts at byte 520, past the read.
        (
            "cut-lastpipe",
            format!("#!/bin/bash -O {}lastpipe\n", " ".repeat(505)).into_bytes(),
            Header::Opaque,
        ),
        // 3. A 300-byte file with no newline: the read holds the whole line.
        (
            "short-no-newline",
            line("#!/bin/sh ", 300).into_bytes(),
            Header::Script(true),
        ),
        // 4. A 511-byte first line ending in a newline, inside the read.
        (
            "newline-at-511",
            format!("{}\nprintf sample\n", line("#!/bin/sh ", 510)).into_bytes(),
            Header::Script(true),
        ),
        // The exact bound, in bytes: a newline as the 512th byte completes the line; a
        // 512-byte file with no newline fills the read, which cannot tell it from a longer one.
        (
            "newline-at-512",
            format!("{}\nprintf sample\n", line("#!/bin/sh ", 511)).into_bytes(),
            Header::Script(true),
        ),
        (
            "exactly-512-no-newline",
            line("#!/bin/sh ", 512).into_bytes(),
            Header::Opaque,
        ),
        (
            "513-no-newline",
            line("#!/bin/sh ", 513).into_bytes(),
            Header::Opaque,
        ),
        // 5. A two-byte character straddles byte 512.
        (
            "cut-multibyte",
            format!("{}é\nprintf sample\n", line("#!/bin/sh ", 511)).into_bytes(),
            Header::Opaque,
        ),
        // 6. A native executable header that fills the read with no newline.
        (
            "native-executable",
            [b"\x7fELF\0".as_slice(), &[b'x'; 600]].concat(),
            Header::Native,
        ),
        // 7. A NUL in a header with no native magic, filling the read with no newline.
        (
            "non-native-nul",
            [b"abcd\0".as_slice(), &[b'x'; 600]].concat(),
            Header::Opaque,
        ),
    ];
    for (id, bytes, reading) in rows {
        let file = root.join(format!("{id}.sh"));
        fs::write(&file, bytes).expect("write inert script header");
        let word = file.to_string_lossy().into_owned();
        let expected = match reading {
            Header::Opaque => {
                json!({"script_file":true, "script_word":null, "pipeline_subshell":false})
            }
            Header::Native => Value::Null,
            Header::Script(subshell) => {
                json!({"script_file":true, "script_word":word, "pipeline_subshell":subshell})
            }
        };
        let observed = run(&json!({
            "query":{"origin":"local", "argv":[word], "cwd":root},
            "script":[],
        }));
        assert_eq!(observed["result"], expected, "{id}");
    }
}
