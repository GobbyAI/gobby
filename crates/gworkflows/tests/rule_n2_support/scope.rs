use serde_json::{Value, json};

use super::rule_n2_support::Handler;

const HANDLERS: &[(&str, Handler)] = &[];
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
    let rows: Vec<_> = fixture["vectors"]
        .as_array()
        .expect("normalization vectors array")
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
    for (scenario, running, parked, starts) in [
        ("deadline_running", 0, 0, 1),
        ("deadline_queued", 2, 0, 0),
        ("all_workers_parked", 2, 2, 0),
    ] {
        let timed_read = [(prefix(SCRIPT, 65_537), json!({"error":"timeout"}))];
        assert_eq!(
            replay(
                run,
                json!({"scenario":scenario, "running":running, "parked":parked,
                       "cwd":ROOT, "argv":["sh","sample.sh"]}),
                if starts == 0 { &[] } else { &timed_read },
            ),
            json!({"opaque":true, "timeout_ms":2_000, "starts":starts}),
            "{scenario}",
        );
    }
    super::navigation::check_navigation_limits();
}
