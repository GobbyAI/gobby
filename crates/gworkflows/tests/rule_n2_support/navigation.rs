use gobby_workflows::normalize::scope_probes as probes;
use serde_json::{Value, json};

use super::rule_n2_support::Handler;
use super::scope::{replay, require_scope_handler};

pub(super) const HANDLERS: &[(&str, Handler)] = &[
    ("navigation_ignore", probes::navigation_ignore),
    (
        "navigation_full_file_scope",
        probes::navigation_full_file_scope,
    ),
    (
        "navigation_recovery_scope",
        probes::navigation_recovery_scope,
    ),
    ("navigation_read_limits", probes::navigation_read_limits),
    (
        "gobby.hooks._normalization_base_commands._count_only_reader",
        probes::count_only_reader,
    ),
];
const ROOT: &str = "/navigation-fixture/repo";
const SOURCE: &str = "/navigation-fixture/repo/source.rs";
const SIBLING: &str = "/navigation-fixture/repo/sibling.rs";
const CONFIG: &str = "/navigation-fixture/repo/.gobby/gcode.json";

pub(super) fn count_only_reader_mismatches() -> Vec<String> {
    const ENTRY: &str = "gobby.hooks._normalization_base_commands._count_only_reader";
    const IDS: [&str; 2] = [
        "realistic-hooks._normalization_base_commands._count_only_reader",
        "contrast-_normalization_base_commands._count_only_reader",
    ];
    let run = require_scope_handler(ENTRY);
    let oracle = super::normalization_oracle();
    let rows: Vec<_> = oracle["vectors"]
        .as_array()
        .expect("normalization vectors")
        .iter()
        .filter(|row| row["entry"] == ENTRY)
        .collect();
    assert_eq!(rows.len(), IDS.len(), "oracle row count for {ENTRY}");
    IDS.into_iter()
        .filter_map(|id| {
            let row = rows.iter().find(|row| row["id"] == id).expect(id);
            let actual = run(&json!({
                "input": row["input"],
                "construct": row["construct"],
                "setup": row["setup"],
            }));
            let expected = row.get("expect").expect("recorded return value");
            (&actual != expected).then(|| format!("{id}: expected {expected}, got {actual}"))
        })
        .collect()
}

fn path_request(path: &str, limit: Option<usize>) -> Value {
    json!({"op":"paths", "paths":[path], "cwd":ROOT, "read_limit":limit})
}

fn ignore_request() -> Value {
    json!({
        "op":"git", "argv":["check-ignore","--stdin","-z"], "cwd":ROOT,
        "timeout_ms":2_000, "stdin":format!("{SOURCE}\0"),
    })
}

#[test]
fn site_row_4_unanswered_ignore_is_not_ignored() {
    let run = require_scope_handler("navigation_ignore");
    let query = json!({"origin":"node", "checkout":ROOT, "paths":[SOURCE]});
    let lookup = (path_request(SOURCE, None), json!({"error":"outside"}));
    for error in ["unavailable", "timeout"] {
        assert_eq!(
            replay(
                run,
                query.clone(),
                &[lookup.clone(), (ignore_request(), json!({"error":error}))],
            ),
            json!({"ignored":[], "requires_index":true}),
            "{error}",
        );
    }
    assert_eq!(
        replay(
            run,
            query,
            &[
                lookup,
                (
                    ignore_request(),
                    json!({"status":0, "stdout":format!("{SOURCE}\0")})
                )
            ],
        ),
        json!({"ignored":[SOURCE], "requires_index":false}),
    );
}

#[test]
fn site_row_14_unanswered_count_is_broad() {
    let run = require_scope_handler("navigation_full_file_scope");
    let query = json!({"origin":"node", "checkout":ROOT, "path":SOURCE});
    let request = path_request(SOURCE, Some(262_145));
    assert_eq!(
        replay(
            run,
            query.clone(),
            &[(request.clone(), json!({"error":"refused"}))]
        ),
        json!({"broad":true, "narrow":false}),
    );
    assert_eq!(
        replay(
            run,
            query,
            &[(
                request,
                file_reply(SOURCE, json!({"text":"fn sample() {}\n"}))
            )],
        ),
        json!({"broad":false, "narrow":true, "line_count":1}),
    );

    let ignore = require_scope_handler("navigation_ignore");
    assert_eq!(
        replay(
            ignore,
            json!({"origin":"node", "checkout":ROOT, "paths":[SOURCE]}),
            &[
                (
                    path_request(SOURCE, None),
                    json!({"files":[{
                        "resolved":SOURCE, "checkout_root":ROOT, "kind":"file"
                    }]})
                ),
                (
                    path_request(CONFIG, Some(65_536)),
                    json!({"files":[{
                        "resolved":CONFIG, "kind":"missing"
                    }]})
                ),
                (ignore_request(), json!({"status":1, "stdout":""})),
            ],
        ),
        json!({"ignored":[], "requires_index":true}),
        "missing index config has no allowlist or ignore effect",
    );
}

#[test]
fn navigation_results_recover_only_referenced_scope() {
    let run = require_scope_handler("navigation_recovery_scope");
    let scope = json!({"action":"read", "paths":[SOURCE]});
    for (status, recovery, verified, enforce_source) in [
        ("failed", json!([scope]), json!([]), false),
        ("succeeded", json!([]), json!([scope]), true),
    ] {
        assert_eq!(
            replay(
                run,
                json!({
                    "event":{
                        "tool_outcome":{"status":status},
                        "tool_output":{"stdout":"example source outline"},
                        "canonical_code_navigation_segments":[{
                            "canonical_code_index_navigation":true,
                            "canonical_code_index_command":"gcode outline",
                            "canonical_code_navigation_action":"read",
                            "canonical_file_paths":[SOURCE],
                        }],
                    },
                    "candidate_paths":[SOURCE,SIBLING],
                }),
                &[],
            ),
            json!({
                "attempts":[scope], "verified":verified, "recovery":recovery,
                "requires_index":[enforce_source,true],
            }),
            "structured result {status}",
        );
    }
}

#[test]
fn typed_navigation_outages_require_attributable_output() {
    let run = require_scope_handler("navigation_recovery_scope");
    let attempt = json!({"action":"read", "paths":[SOURCE]});
    let external = "/navigation-fixture/external";
    let mut mismatches = Vec::new();
    for (command, project, outage_root, requires_index) in [
        ("gcode outline source.rs", None, Some(ROOT), [false, false]),
        (
            "git status --short; echo '---'; gcode outline source.rs 2>&1 | tail -n +2",
            None,
            Some(ROOT),
            [false, false],
        ),
        (
            "rtk -v git status --short; echo '---'; gcode outline source.rs 2>&1 | tail -n +2",
            None,
            Some(ROOT),
            [false, false],
        ),
        (
            "rtk --unknown git status --short; gcode outline source.rs",
            None,
            None,
            [false, true],
        ),
        (
            "rtk git log --oneline; gcode outline source.rs",
            None,
            None,
            [false, true],
        ),
        (
            "rtk git status --short > notes.txt; gcode outline source.rs",
            None,
            None,
            [false, true],
        ),
        (
            "gcode --project ../external outline archive.rs",
            Some("../external"),
            Some(external),
            [true, true],
        ),
        (
            "cat notes.txt; gcode outline source.rs",
            None,
            None,
            [false, true],
        ),
        (
            "gcode outline source.rs | head -n 5 notes.txt",
            None,
            None,
            [false, true],
        ),
        (
            "gcode outline source.rs | head -n 5 < notes.txt",
            None,
            None,
            [false, true],
        ),
        (
            "echo \"$(cat notes.txt)\"; gcode outline source.rs",
            None,
            None,
            [false, true],
        ),
    ] {
        let (path, path_attempt) = if project.is_some() {
            let path = format!("{external}/archive.rs");
            let path_attempt = json!({"action":"read", "paths":[path]});
            (path, path_attempt)
        } else {
            (SOURCE.to_owned(), attempt.clone())
        };
        let actual = replay(
            run,
            json!({
                "event": {
                    "cwd": ROOT, "project_path": ROOT,
                    "tool_input":{"command":command},
                    "is_error":true,
                    "tool_output":{"stderr":"{\"error\":\"io\",\"message\":\"index unavailable\"}"},
                    "canonical_code_navigation_segments":[{
                        "canonical_code_index_navigation":true,
                        "canonical_code_index_command":"gcode outline",
                        "canonical_code_index_project":project,
                        "canonical_code_navigation_action":"read",
                        "canonical_file_paths":[path],
                    }],
                },
                "candidate_paths":[SOURCE,SIBLING],
            }),
            &[],
        );
        let recovery = outage_root.map_or_else(
            || path_attempt.clone(),
            |root| json!({"action":"outage", "paths":[root]}),
        );
        let expected = json!({"attempts":[path_attempt], "verified":[],
                              "recovery":[recovery], "requires_index":requires_index});
        if actual != expected {
            mismatches.push(format!("{command}: expected {expected}, got {actual}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn successful_navigation_without_covering_symbol_recovers_only_its_file() {
    let run = require_scope_handler("navigation_recovery_scope");
    let attempt = json!({"action":"read", "paths":[SOURCE]});
    let mut mismatches = Vec::new();
    for (command, navigation, output, opens) in [
        (
            "gcode outline source.rs",
            "gcode outline",
            "file has no indexed symbols in current project: source.rs",
            true,
        ),
        (
            "gcode outline --json source.rs",
            "gcode outline",
            "{\"total\":0}",
            true,
        ),
        (
            "gcode symbol-at source.rs:10",
            "gcode symbol-at",
            "gcode symbol-at: no symbol contains source.rs:10; using nearest visible symbol",
            true,
        ),
        (
            "cat notes.txt; gcode outline source.rs",
            "gcode outline",
            "file has no indexed symbols in current project: source.rs",
            false,
        ),
        (
            "gcode outline source.rs",
            "gcode outline",
            "source.rs\n  VALUE  1",
            false,
        ),
    ] {
        let actual = replay(
            run,
            json!({
                "event": {
                    "cwd":ROOT, "project_path":ROOT,
                    "tool_input":{"command":command},
                    "is_error":false,
                    "tool_output":{"stdout":output},
                    "canonical_code_navigation_segments":[{
                        "canonical_code_index_navigation":true,
                        "canonical_code_index_command":navigation,
                        "canonical_code_navigation_action":"read",
                        "canonical_file_paths":[SOURCE],
                    }],
                },
                "candidate_paths":[SOURCE,SIBLING],
            }),
            &[],
        );
        let recovery = if opens { json!([attempt]) } else { json!([]) };
        let expected = json!({"attempts":[attempt], "verified":[attempt],
                              "recovery":recovery, "requires_index":[!opens,true]});
        if actual != expected {
            mismatches.push(format!(
                "{command} with {output:?}: expected {expected}, got {actual}"
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

fn file_reply(path: &str, data: Value) -> Value {
    json!({"files":[{"resolved":path, "kind":"file", "truncated":false, "data":data}]})
}

pub(super) fn check_navigation_limits() {
    let run = require_scope_handler("navigation_read_limits");
    for (unit, count, narrow) in [
        ("lines", 40, true),
        ("lines", 41, false),
        ("bytes", 4_096, true),
        ("bytes", 4_097, false),
    ] {
        assert_eq!(
            replay(
                run,
                json!({"scenario":"explicit_read", "unit":unit, "count":count}),
                &[]
            ),
            json!({"narrow":narrow, "broad":!narrow}),
            "{count} {unit}",
        );
    }
    let full_file = require_scope_handler("navigation_full_file_scope");
    for (bytes, narrow) in [(262_144, true), (262_145, false)] {
        assert_eq!(
            replay(
                full_file,
                json!({"origin":"node","checkout":ROOT,"path":SOURCE}),
                &[(
                    path_request(SOURCE, Some(262_145)),
                    file_reply(SOURCE, json!({"repeat":"x", "bytes":bytes})),
                )],
            ),
            if narrow {
                json!({"broad":false, "narrow":true, "line_count":1})
            } else {
                json!({"broad":true, "narrow":false})
            },
            "source scan of {bytes} bytes",
        );
    }
    for (bytes, narrow) in [(262_144, true), (262_145, false)] {
        let reads: Vec<_> = [65_536, 65_536, 65_536, 65_536, bytes - 262_144]
            .into_iter()
            .map(|length| {
                (
                    json!({"op":"local_chunk","path":SOURCE,"limit":65_536}),
                    json!({"repeat":"x","bytes":length}),
                )
            })
            .collect();
        assert_eq!(
            replay(
                run,
                json!({"scenario":"local_full_file","path":SOURCE}),
                &reads
            ),
            json!({"narrow":narrow, "broad":!narrow}),
            "local scan of {bytes} bytes",
        );
    }

    let ignore = require_scope_handler("navigation_ignore");
    for truncated in [false, true] {
        let config = json!({"files":[{"resolved":CONFIG,"kind":"file","truncated":truncated,
            "data":{"json":{"index":{"hidden_allowlist":["source.rs"]}}, "bytes":65_536}
        }]});
        let mut steps = vec![
            (
                path_request(SOURCE, None),
                json!({"files":[{
                    "resolved":SOURCE, "checkout_root":ROOT, "kind":"file"
                }]}),
            ),
            (path_request(CONFIG, Some(65_536)), config),
        ];
        if truncated {
            steps.push((
                ignore_request(),
                json!({"status":0,"stdout":format!("{SOURCE}\0")}),
            ));
        }
        assert_eq!(
            replay(
                ignore,
                json!({"origin":"node","checkout":ROOT,"paths":[SOURCE]}),
                &steps
            ),
            if truncated {
                json!({"ignored":[SOURCE],"requires_index":false})
            } else {
                json!({"ignored":[],"requires_index":true})
            },
            "config prefix truncated={truncated}",
        );
    }
}
