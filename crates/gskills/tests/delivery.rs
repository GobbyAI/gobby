use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_skills::delivery::{DeliveryDocument, DeliveryTool, deliver as deliver_completions};
use gobby_skills::scanner::Scanner;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const PAGE_BUDGET: usize = 15_000;

fn result(page: &Value) -> &Value {
    assert_eq!(
        page["success"], true,
        "delivery must return a successful page"
    );
    assert!(serde_json::to_vec(page).unwrap().len() <= PAGE_BUDGET);
    &page["result"]
}

fn next_cursor(page: &Value) -> Option<&str> {
    let page = &result(page)["page"];
    let cursor = page["next_cursor"].as_str();
    assert_eq!(page["complete"].as_bool().unwrap(), cursor.is_none());
    cursor
}

fn unicode_body() -> String {
    // Include both paragraph boundaries and a long uninterrupted span, then
    // quote/escape-heavy text so wire cost differs from the UTF-8 body size.
    format!(
        "{}\n\n{}\n\n{}",
        "Café 雪 \"quoted\" \\\n".repeat(450),
        "界".repeat(8000),
        "Closing paragraph.\n".repeat(900),
    )
}

fn assert_full_stream(pages: &[Value], field: &str, expected: &str, digest: &str) {
    assert!(pages.len() > 1);
    let mut joined = String::new();
    for (i, envelope) in pages.iter().enumerate() {
        let projected = result(envelope);
        let body = projected[field]["content"].as_str().unwrap();
        let page = &projected["page"];
        assert_eq!(projected["view"], "full");
        assert_eq!(page["start_byte"], joined.len());
        joined.push_str(body);
        assert_eq!(page["end_byte"], joined.len());
        assert_eq!(page["total_bytes"], expected.len());
        assert_eq!(page["content_hash"], digest);
        assert!(expected.is_char_boundary(joined.len()));
        assert_eq!(next_cursor(envelope).is_none(), i == pages.len() - 1);
        assert!(!body.is_empty());
    }
    assert_eq!(joined, expected);
}

fn assert_brief_stream(pages: &[Value], field: &str, expected: &str) {
    assert!(pages.len() > 1);
    let mut joined = String::new();
    for (i, envelope) in pages.iter().enumerate() {
        let projected = result(envelope);
        let page = &projected["page"];
        assert_eq!(projected["view"], "brief");
        for key in ["start_byte", "end_byte", "total_bytes"] {
            assert!(page.get(key).is_none(), "brief page emitted {key}");
        }
        joined.push_str(projected[field]["content"].as_str().unwrap());
        assert_eq!(next_cursor(envelope).is_none(), i == pages.len() - 1);
    }
    assert_eq!(joined, expected);
}

fn assert_batch_stream(pages: &[Value], expected: &[(&str, &str)]) {
    let mut completed = Vec::new();
    let mut delivered = std::collections::BTreeMap::<String, String>::new();
    for (i, envelope) in pages.iter().enumerate() {
        let projected = result(envelope);
        for item in projected["instructions"].as_array().unwrap() {
            let identity = item["identity"].as_str().unwrap();
            delivered
                .entry(identity.to_owned())
                .or_default()
                .push_str(item["content"].as_str().unwrap());
        }
        for identity in projected["page"]["completed"].as_array().unwrap() {
            let identity = identity.as_str().unwrap();
            let marker = format!("<!-- end: {identity} -->\n");
            assert!(delivered[identity].ends_with(&marker));
            assert!(!completed.contains(&identity));
            completed.push(identity);
        }
        assert_eq!(next_cursor(envelope).is_none(), i == pages.len() - 1);
    }
    assert_eq!(
        completed,
        expected.iter().map(|(id, _)| *id).collect::<Vec<_>>()
    );
    for (identity, expected_body) in expected {
        let newline = if expected_body.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        assert_eq!(
            delivered[*identity],
            format!("{expected_body}{newline}<!-- end: {identity} -->\n"),
        );
    }
}

fn assert_tracking_failure_preserves_page(successful: &Value, failed_tracking: &Value) {
    assert_eq!(successful, failed_tracking);
    assert_eq!(result(failed_tracking)["page"]["complete"], true);
}

// Use canonical nested names and ordinary references. This verifies the
// actual resolved parent name and reference path, not a test-side splitter.
fn assert_nested_name_and_reference(entry: &Value, reference: &Value, expected: &str) {
    assert_eq!(result(entry)["skill"]["name"], "area/topic");
    let reference = &result(reference)["file"];
    assert_eq!(reference["skill_name"], "area/topic");
    assert_eq!(reference["path"], "references/guide.md");
    assert_eq!(reference["content"], expected);
}

fn document(name: &str, path: Option<&str>, content: &str) -> DeliveryDocument {
    DeliveryDocument {
        id: Uuid::new_v4(),
        name: name.to_owned(),
        path: path.map(str::to_owned),
        content: content.to_owned(),
        description: String::new(),
        version: None,
        license: None,
        compatibility: None,
        allowed_tools: Vec::new(),
        metadata: Value::Null,
        enabled: true,
        source_scope: "installed".to_owned(),
        source_type: None,
        source_path: None,
        source_ref: None,
    }
}

fn no_tracking(_: &[String]) -> Result<(), DomainError> {
    Ok(())
}

// Retain the identity-only assertions in the existing delivery tests.
fn deliver(
    documents: &[DeliveryDocument],
    tool: DeliveryTool,
    request: &Value,
    scanner: &mut Scanner,
    mut track: impl FnMut(&[String]) -> Result<(), DomainError>,
) -> Value {
    deliver_completions(
        documents,
        tool,
        request,
        scanner,
        |completed| {
            let identities: Vec<_> = completed
                .iter()
                .map(|item| item.identity.to_owned())
                .collect();
            track(&identities)
        },
        |_| {},
    )
}

/// One synthetic rule, so no bundled scan rule is named.
const SCAN_RULES: &str = r#"[
    {
        "id": "SYNTHETIC_HIGH",
        "severity": "HIGH",
        "pattern": "^synthetic marker$",
        "flags": "IGNORECASE|MULTILINE",
        "explanation": "Synthetic high finding",
        "category": "synthetic",
        "remediation": "Remove the synthetic marker"
    }
]"#;

fn scanner() -> Scanner {
    Scanner::from_rules_json(SCAN_RULES)
}

#[test]
fn external_entry_refuses_before_serving_any_page() {
    let content = format!("{}\nsynthetic marker\n", unicode_body());
    let mut entry = document("external-entry", None, &content);
    entry.source_type = Some("hub".into());
    let response = deliver(
        &[entry],
        DeliveryTool::Entry,
        &json!({"name":"external-entry"}),
        &mut scanner(),
        no_tracking,
    );
    assert_eq!(
        response,
        failure(
            "security_scan_failed",
            "Skill 'external-entry' content at SKILL.md failed security scan (max severity: HIGH); refusing to serve",
            None,
        ),
    );
}

#[test]
fn external_reference_uses_owning_skill_source() {
    let mut entry = document("external-reference", None, "Ordinary instructions.");
    entry.source_type = Some("github".into());
    let mut reference = document(
        "external-reference",
        Some("references/guide.md"),
        "synthetic marker",
    );
    reference.id = entry.id;
    let mut tracked = Vec::new();
    let response = deliver(
        &[entry, reference],
        DeliveryTool::Reference,
        &json!({"name":"external-reference","path":"references/guide.md"}),
        &mut scanner(),
        |ids| {
            tracked.extend_from_slice(ids);
            Ok(())
        },
    );
    assert_eq!(
        response,
        failure(
            "security_scan_failed",
            "Skill 'external-reference' content at references/guide.md failed security scan (max severity: HIGH); refusing to serve",
            None,
        ),
    );
    assert!(tracked.is_empty());
}

#[test]
fn external_batch_refuses_items_before_completion() {
    let mut entry = document("external-batch", None, "synthetic marker");
    entry.source_type = Some("zip".into());
    let mut reference = document(
        "external-batch",
        Some("references/guide.md"),
        "synthetic marker",
    );
    reference.id = entry.id;
    let mut clean = document("external-clean", None, "Ordinary instructions.");
    clean.source_type = Some("hub".into());
    let mut tracked = Vec::new();
    let response = deliver(
        &[entry, reference, clean],
        DeliveryTool::Entry,
        &json!({"names":["external-batch","external-batch:references/guide.md","external-clean"]}),
        &mut scanner(),
        |ids| {
            tracked.extend_from_slice(ids);
            Ok(())
        },
    );
    assert_eq!(
        result(&response)["unavailable"],
        json!([
            {"identity":"external-batch","error_code":"security_scan_failed","message":"Skill 'external-batch' content at SKILL.md failed security scan (max severity: HIGH); refusing to serve"},
            {"identity":"external-batch:references/guide.md","error_code":"security_scan_failed","message":"Skill 'external-batch' content at references/guide.md failed security scan (max severity: HIGH); refusing to serve"}
        ]),
    );
    assert_batch_stream(&[response], &[("external-clean", "Ordinary instructions.")]);
    assert_eq!(tracked, ["external-clean"]);
}

#[test]
fn external_entry_refuses_when_scanner_is_unavailable() {
    let mut entry = document("external-unavailable", None, "Ordinary instructions.");
    entry.source_type = Some("url".into());
    let response = deliver(
        &[entry],
        DeliveryTool::Entry,
        &json!({"name":"external-unavailable"}),
        &mut Scanner::from_rules_json("invalid rules"),
        no_tracking,
    );
    assert_eq!(
        response,
        failure(
            "security_scan_failed",
            "clawcare is not installed; refusing to serve skill 'external-unavailable' from external source (url) without a security scan",
            None,
        ),
    );
}

#[test]
fn local_entry_does_not_require_an_external_scanner() {
    let mut entry = document("local-entry", None, "Ordinary instructions.");
    entry.source_type = Some("local".into());
    let response = deliver(
        &[entry],
        DeliveryTool::Entry,
        &json!({"name":"local-entry"}),
        &mut Scanner::from_rules_json("invalid rules"),
        no_tracking,
    );
    assert_eq!(
        result(&response)["skill"]["content"],
        "Ordinary instructions."
    );
}

#[test]
fn brief_entry_projects_only_present_compatibility_and_tools() {
    let mut with_compatibility = document("alpha", None, "Body.");
    with_compatibility.description = "Full-view description".to_owned();
    with_compatibility.compatibility = Some("Needs a terminal".to_owned());
    with_compatibility.source_type = Some("local".to_owned());
    let mut with_tools = document("alpha", None, "Body.");
    with_tools.compatibility = Some(String::new());
    with_tools.allowed_tools = vec!["synthetic_read".to_owned()];
    let actual: Vec<_> = [
        document("alpha", None, "Body."),
        with_compatibility,
        with_tools,
    ]
    .into_iter()
    .map(|doc| {
        let page = deliver(
            &[doc],
            DeliveryTool::Entry,
            &json!({"name":"alpha"}),
            &mut scanner(),
            no_tracking,
        );
        assert_eq!(result(&page)["view"], "brief");
        result(&page)["skill"].clone()
    })
    .collect();
    // Python get_skill.py:192-198 projects each optional field independently.
    assert_eq!(
        actual,
        [
            json!({"name":"alpha", "content":"Body."}),
            json!({"name":"alpha", "content":"Body.", "compatibility":"Needs a terminal"}),
            json!({"name":"alpha", "content":"Body.", "allowed_tools":["synthetic_read"]}),
        ],
    );
}

#[test]
fn full_entry_projects_python_skill_fields_and_defaults() {
    let minimal = document("alpha", None, "Body.");
    let minimal_id = minimal.id.to_string();
    let mut populated = document("alpha", None, "Body.");
    let populated_id = populated.id.to_string();
    populated.description = "Full-view description".to_owned();
    populated.version = Some("1.2.3".to_owned());
    populated.license = Some("MIT".to_owned());
    populated.compatibility = Some("Needs a terminal".to_owned());
    populated.allowed_tools = vec!["synthetic_read".to_owned(), "synthetic_list".to_owned()];
    populated.metadata = json!({"category":"synthetic"});
    populated.enabled = false;
    populated.source_scope = "project".to_owned();
    populated.source_type = Some("local".to_owned());
    populated.source_path = Some("/synthetic/alpha/SKILL.md".to_owned());
    populated.source_ref = Some("synthetic-revision".to_owned());
    let actual: Vec<_> = [minimal, populated]
        .into_iter()
        .map(|doc| {
            let page = deliver(
                &[doc],
                DeliveryTool::Entry,
                &json!({"name":"alpha", "brief":false}),
                &mut scanner(),
                no_tracking,
            );
            assert_eq!(result(&page)["view"], "full");
            result(&page)["skill"].clone()
        })
        .collect();
    // Python get_skill.py:201-219 retains null keys and defaults collections.
    assert_eq!(
        actual,
        [
            json!({
                "id":minimal_id, "name":"alpha", "description":"", "content":"Body.",
                "version":null, "license":null, "compatibility":null, "allowed_tools":[],
                "metadata":{}, "enabled":true,
                "source":{"scope":"installed", "type":null, "path":null, "ref":null},
            }),
            json!({
                "id":populated_id, "name":"alpha", "description":"Full-view description", "content":"Body.",
                "version":"1.2.3", "license":"MIT", "compatibility":"Needs a terminal",
                "allowed_tools":["synthetic_read", "synthetic_list"],
                "metadata":{"category":"synthetic"}, "enabled":false,
                "source":{"scope":"project", "type":"local", "path":"/synthetic/alpha/SKILL.md", "ref":"synthetic-revision"},
            }),
        ],
    );
}

fn stream(documents: &[DeliveryDocument], tool: DeliveryTool, first: Value) -> Vec<Value> {
    stream_with_tracking(documents, tool, first, no_tracking)
}

fn stream_with_tracking(
    documents: &[DeliveryDocument],
    tool: DeliveryTool,
    first: Value,
    mut track: impl FnMut(&[String]) -> Result<(), DomainError>,
) -> Vec<Value> {
    let mut pages = Vec::new();
    let mut request = first;
    // A progress assertion bounds any failing pagination loop.
    for _ in 0..100 {
        let page = deliver(documents, tool, &request, &mut scanner(), &mut track);
        let next = next_cursor(&page).map(str::to_owned);
        pages.push(page);
        match next {
            Some(cursor) => {
                assert_ne!(
                    request.get("cursor").and_then(Value::as_str),
                    Some(cursor.as_str())
                );
                request = json!({"cursor": cursor});
            }
            None => return pages,
        }
    }
    panic!("stream did not terminate");
}

#[test]
fn cursor_only_pages_reassemble_unicode_and_keep_view() {
    let body = unicode_body();
    let mut entry = document("area/topic", None, &body);
    entry.metadata = json!({"gobby":{"default_level":"quick","levels":["quick","deep"]}});
    let mut reference = document("area/topic", Some("references/guide.md"), &body);
    reference.id = entry.id;
    let docs = [entry, reference];
    let leveled = format!("Active level: deep\n\n{body}");
    let digest: String = Sha256::digest(leveled.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let full = stream(
        &docs,
        DeliveryTool::Entry,
        json!({"name":"area/topic","brief":false,"level":"deep"}),
    );
    assert_full_stream(&full, "skill", &leveled, &digest);
    assert!(result(&full[0])["files"].is_object());
    assert!(
        result(&full[0])["skill"]["content"]
            .as_str()
            .unwrap()
            .ends_with('\n')
    );
    assert!(full.iter().skip(1).any(|page| {
        result(page)["skill"]["content"]
            .as_str()
            .unwrap()
            .ends_with('界')
    }));
    let brief_entry = stream(
        &docs,
        DeliveryTool::Entry,
        json!({"name":"area/topic","brief":true,"level":"deep"}),
    );
    assert_brief_stream(&brief_entry, "skill", &leveled);
    assert!(result(&brief_entry[0])["references"].is_object());
    let brief = stream(
        &docs,
        DeliveryTool::Reference,
        json!({
            "name":"area/topic", "path":"references/guide.md", "brief":true
        }),
    );
    assert_brief_stream(&brief, "file", &body);
    assert!(result(&brief[0]).get("references").is_none());
}

#[test]
fn batch_markers_only_credit_completed_identities() {
    let long = unicode_body();
    let entry = document("alpha", None, "First entry.\n");
    let mut reference = document("alpha", Some("references/guide.md"), "Short guide.");
    reference.id = entry.id;
    let mut beta = document("beta", None, &long);
    beta.metadata = json!({"gobby":{"default_level":"quick","levels":["quick","deep"]}});
    let leveled = format!("Active level: deep\n\n{long}");
    let docs = [
        entry,
        reference,
        beta,
        document("gamma", None, "Final entry."),
    ];
    let mut tracking = Vec::new();
    let pages = stream_with_tracking(
        &docs,
        DeliveryTool::Entry,
        json!({"names":["alpha","alpha:references/guide.md","beta","alpha","gamma"], "levels":{"beta":"deep"}}),
        |ids| {
            tracking.push(ids.to_vec());
            Ok(())
        },
    );
    assert_batch_stream(
        &pages,
        &[
            ("alpha", "First entry.\n"),
            ("alpha:references/guide.md", "Short guide."),
            ("beta", &leveled),
            ("gamma", "Final entry."),
        ],
    );
    assert_eq!(
        result(&pages[0])["page"]["completed"],
        json!(["alpha", "alpha:references/guide.md"])
    );
    for page in &pages[1..pages.len() - 1] {
        let instructions = result(page)["instructions"].as_array().unwrap();
        assert_eq!(instructions.len(), 1);
        assert_eq!(instructions[0]["identity"], "beta");
    }
    assert_eq!(
        result(pages.last().unwrap())["page"]["completed"],
        json!(["gamma"])
    );
    let completed_pages = pages
        .iter()
        .filter_map(|envelope| {
            let completed = result(envelope)["page"]["completed"].as_array().unwrap();
            (!completed.is_empty()).then(|| {
                completed
                    .iter()
                    .map(|id| id.as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(tracking, completed_pages);
    let unavailable = deliver(
        &docs,
        DeliveryTool::Entry,
        &json!({"names":["alpha","absent","alpha:references/missing.md"]}),
        &mut scanner(),
        no_tracking,
    );
    assert_eq!(
        result(&unavailable)["unavailable"],
        json!([
            {"identity":"absent","error_code":"not_found","message":"Skill not found"},
            {"identity":"alpha:references/missing.md","error_code":"not_found","message":"File not found"}
        ])
    );
    let invalid = deliver(
        &docs,
        DeliveryTool::Entry,
        &json!({"names":["beta"],"levels":{"beta":"unavailable-level"}}),
        &mut scanner(),
        no_tracking,
    );
    assert_eq!(
        invalid,
        json!({
            "success":false,
            "error_code":"invalid_level",
            "message":"beta: Invalid level 'unavailable-level' for skill 'beta'. Valid levels: quick, deep"
        })
    );
}

#[test]
fn completion_tracking_failure_keeps_the_successful_page() {
    let docs = [document("alpha", None, "Complete body.")];
    let request = json!({"name":"alpha"});
    let mut successful_calls = Vec::new();
    let good = deliver(
        &docs,
        DeliveryTool::Entry,
        &request,
        &mut scanner(),
        |ids| {
            successful_calls.push(ids.to_vec());
            Ok(())
        },
    );
    let mut failed_calls = Vec::new();
    let failed = deliver(
        &docs,
        DeliveryTool::Entry,
        &request,
        &mut scanner(),
        |ids| {
            failed_calls.push(ids.to_vec());
            Err(DomainError::new(
                DomainErrorClass::Unavailable,
                "tracking unavailable",
            ))
        },
    );
    assert_tracking_failure_preserves_page(&good, &failed);
    assert_eq!(successful_calls, vec![vec!["alpha".to_owned()]]);
    assert_eq!(failed_calls, successful_calls);
}

#[test]
fn completion_tracking_carries_resolved_identity_and_effective_level() {
    let mut alpha = document("alpha", None, "Alpha instructions.");
    alpha.metadata = json!({"gobby":{"default_level":"quick","levels":["quick","deep"]}});
    let mut guide = document("alpha", Some("references/guide.md"), "Guide instructions.");
    guide.id = alpha.id;
    let docs = [alpha, guide];
    let mut calls = Vec::new();
    for request in [
        json!({"skill_id": docs[0].id.to_string()}),
        json!({"names":["alpha:references/guide.md","alpha"], "levels":{"alpha":"deep"}}),
    ] {
        let page = deliver_completions(
            &docs,
            DeliveryTool::Entry,
            &request,
            &mut scanner(),
            |completed| {
                calls.push(
                    completed
                        .iter()
                        .map(|item| (item.identity.to_owned(), item.level.map(str::to_owned)))
                        .collect::<Vec<_>>(),
                );
                Ok(())
            },
            |error| panic!("successful tracking produced a diagnostic: {error}"),
        );
        assert_eq!(result(&page)["page"]["complete"], true);
    }
    assert_eq!(
        calls,
        [
            vec![("alpha".to_owned(), Some("quick".to_owned()))],
            vec![
                ("alpha:references/guide.md".to_owned(), None),
                ("alpha".to_owned(), Some("deep".to_owned())),
            ],
        ],
        "each page tracks one ordered set of resolved completions",
    );
}

#[test]
fn completion_tracking_failure_reports_privately_and_preserves_continuation() {
    let docs = [
        document("alpha", None, "First instructions."),
        document("beta", None, &unicode_body()),
    ];
    let request = json!({"names":["alpha","beta"]});
    let expected = stream(&docs, DeliveryTool::Entry, request.clone());
    let mut attempts = Vec::new();
    let mut diagnostics = Vec::new();
    let first = deliver_completions(
        &docs,
        DeliveryTool::Entry,
        &request,
        &mut scanner(),
        |completed| {
            attempts.push(
                completed
                    .iter()
                    .map(|item| item.identity.to_owned())
                    .collect::<Vec<_>>(),
            );
            Err(DomainError::new(
                DomainErrorClass::Unavailable,
                "tracking unavailable",
            ))
        },
        |error| diagnostics.push((error.class(), error.message().to_owned())),
    );
    assert_eq!(first, expected[0]);
    assert_eq!(attempts, [vec!["alpha".to_owned()]]);
    let cursor = next_cursor(&first).expect("the second instruction needs more pages");
    assert_eq!(
        stream(&docs, DeliveryTool::Entry, json!({"cursor":cursor})),
        expected[1..],
    );
    assert_eq!(
        diagnostics,
        [(
            DomainErrorClass::Unavailable,
            "tracking unavailable".to_owned()
        )],
        "one private diagnostic for the failed tracking attempt",
    );
}

#[test]
fn stateless_cursor_rejects_python_malformed_wrong_kind_and_stale_cases() {
    let actual = deliver(
        &[],
        DeliveryTool::Entry,
        &json!({"cursor":""}),
        &mut scanner(),
        no_tracking,
    );
    assert_eq!(
        actual,
        json!({
            "success":false,
            "error_code":"invalid_cursor",
            "message":"Cursor is malformed",
            "restart":"Call get_skill again without cursor to restart."
        })
    );
    // Ordinary issued-token controls: use the tool's own token exactly as
    // returned. No mutation of token fields or privileged target selection.
    let mut docs = [document("alpha", None, &unicode_body())];
    let first = deliver(
        &docs,
        DeliveryTool::Entry,
        &json!({"name":"alpha"}),
        &mut scanner(),
        no_tracking,
    );
    let cursor = next_cursor(&first).unwrap();
    let actual = deliver(
        &docs,
        DeliveryTool::Reference,
        &json!({"cursor":cursor}),
        &mut scanner(),
        no_tracking,
    );
    assert_eq!(
        actual,
        json!({
            "success":false,
            "error_code":"invalid_cursor",
            "message":"Cursor belongs to a different tool",
            "restart":"Call get_skill_file again without cursor to restart."
        })
    );
    docs[0].content.push_str("Updated body.\n");
    let actual = deliver(
        &docs,
        DeliveryTool::Entry,
        &json!({"cursor":cursor}),
        &mut scanner(),
        no_tracking,
    );
    assert_eq!(
        actual,
        json!({
            "success":false,
            "error_code":"stale_cursor",
            "message":"Skill content changed after the cursor was issued",
            "restart":"Call get_skill again without cursor to restart."
        })
    );
}

#[test]
fn python_cursor_fixture_continues_after_restart() {
    // These three positive synthetic tokens come from the committed catalog
    // continuation requests. They are independent of the native encoder.
    const ENTRY: &str = "eyJjb250ZW50X2hhc2giOiIxMTBlZWNiMTI2M2QxYWE4ZDI4ZTVmMjJmZTJmNzc2NTRjMWNkNDgzODE0ZjViMzk0ZDgxNWRmZmY4M2ZjYWY4Iiwia2luZCI6InNraWxsIiwibGV2ZWwiOm51bGwsIm9mZnNldCI6MTM1MjAsInBhdGgiOm51bGwsInNraWxsX2lkIjoiMWVmMDM0MmItYzRhMi01YzFlLTg0MDktMWNmYzRjY2QwMDFmIiwidmVyc2lvbiI6MSwidmlldyI6ImZ1bGwifQ";
    const FILE: &str = "eyJjb250ZW50X2hhc2giOiIyZDMyMTZjNTFlNmI2MjJlYzhkN2IzY2IwN2Q5YTFhM2Q2ZGMxMmExMzRkMTA5NmRlZWUzODk3MWY0YjBkYzljIiwia2luZCI6ImZpbGUiLCJsZXZlbCI6bnVsbCwib2Zmc2V0IjoxMzAyMywicGF0aCI6InJlZmVyZW5jZXMvYXJlYS9ndWlkZS5tZCIsInNraWxsX2lkIjoiMWVmMDM0MmItYzRhMi01YzFlLTg0MDktMWNmYzRjY2QwMDMxIiwidmVyc2lvbiI6MSwidmlldyI6ImZ1bGwifQ";
    const BATCH: &str = "b.eyJjb250ZW50X2hhc2giOiJlZmE5ZGE1MzNhOGU1ZGM2Y2U2YjEwYzc5Zjg4NGI1NGNmMmU0YTBkNzExYjczNTNkNzE3NTE0NmQ2NmY4YzEwIiwiaW5kZXgiOjEsImxldmVscyI6e30sIm5hbWVzIjpbInN5bnRoZXRpYy1iYXRjaC1hbHBoYSIsInN5bnRoZXRpYy1iYXRjaC1iZXRhIl0sIm9mZnNldCI6MCwidmVyc2lvbiI6MX0";
    let body = format!(
        "# Synthetic cursor\n\n{}",
        "A synthetic step.\n".repeat(2000)
    );
    let mut entry = document("syn-cursor-31", None, &body);
    entry.id = Uuid::parse_str("1ef0342b-c4a2-5c1e-8409-1cfc4ccd001f").unwrap();
    let pages = stream(&[entry], DeliveryTool::Entry, json!({"cursor":ENTRY}));
    assert_continued_stream(&pages, "skill", 13520, &body);

    let body = format!(
        "# Synthetic reference\n\n{}",
        "A synthetic detail.\n".repeat(1600)
    );
    let mut reference = document("syn-cursor-49", Some("references/area/guide.md"), &body);
    reference.id = Uuid::parse_str("1ef0342b-c4a2-5c1e-8409-1cfc4ccd0031").unwrap();
    let pages = stream(
        &[reference],
        DeliveryTool::Reference,
        json!({"cursor":FILE}),
    );
    assert_continued_stream(&pages, "file", 13023, &body);

    let alpha = format!("{}\n", "alpha row ".repeat(10)).repeat(85);
    let beta = format!("{}\n", "bravo row ".repeat(10)).repeat(85);
    let docs = [
        document("synthetic-batch-alpha", None, &alpha),
        document("synthetic-batch-beta", None, &beta),
    ];
    let pages = stream(&docs, DeliveryTool::Entry, json!({"cursor":BATCH}));
    assert_batch_stream(&pages, &[("synthetic-batch-beta", &beta)]);
}

fn assert_continued_stream(pages: &[Value], field: &str, offset: usize, expected: &str) {
    assert!(!pages.is_empty());
    let mut joined = String::new();
    for envelope in pages {
        let projected = result(envelope);
        assert_eq!(projected["view"], "full");
        assert_eq!(projected["page"]["start_byte"], offset + joined.len());
        joined.push_str(projected[field]["content"].as_str().unwrap());
        assert_eq!(projected["page"]["end_byte"], offset + joined.len());
    }
    assert_eq!(joined, expected[offset..]);
}

#[test]
fn nested_name_and_reference_identity_resolve() {
    let entry = document("area/topic", None, "Nested entry.");
    let mut reference = document("area/topic", Some("references/guide.md"), "Nested guide.");
    reference.id = entry.id;
    let docs = [entry, reference];
    let entry = deliver(
        &docs,
        DeliveryTool::Entry,
        &json!({"name":"area/topic","brief":false}),
        &mut scanner(),
        no_tracking,
    );
    let reference = deliver(
        &docs,
        DeliveryTool::Reference,
        &json!({
            "name":"area/topic", "path":"references/guide.md", "brief":false
        }),
        &mut scanner(),
        no_tracking,
    );
    assert_nested_name_and_reference(&entry, &reference, "Nested guide.");
    let batch = deliver(
        &docs,
        DeliveryTool::Entry,
        &json!({"names":["area/topic:references/guide.md"]}),
        &mut scanner(),
        no_tracking,
    );
    assert_batch_stream(
        &[batch],
        &[("area/topic:references/guide.md", "Nested guide.")],
    );
}

// Red 8b: every remaining behaviour arm, pinned to the answer Python gives.
// Table tests collect each row's answer and assert once, so a failure shows
// every row.

const RESTART_ENTRY: &str = "Call get_skill again without cursor to restart.";
const RESTART_FILE: &str = "Call get_skill_file again without cursor to restart.";
const RESTART_BATCH: &str = "Call get_skill again with names and without cursor to restart.";
const CONTINUATION: &str = "Cursor continuation cannot include initial lookup arguments";
const SCRIPTS_NOTE: &str =
    "Use materialize_skill_scripts for execution and get_skill_file for individual reads.";
const URL_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const SOLO: u128 = 0x5010_5010_abcd_ef01_2345_6789_abcd_ef01;
const UNKNOWN_ID: &str = "00000000-0000-0000-0000-00000000dead";

fn failure(error_code: &str, message: &str, restart: Option<&str>) -> Value {
    let mut page = json!({"success": false, "error_code": error_code, "message": message});
    if let Some(restart) = restart {
        page["restart"] = json!(restart);
    }
    page
}

fn restart_for(tool: DeliveryTool) -> &'static str {
    match tool {
        DeliveryTool::Entry => RESTART_ENTRY,
        DeliveryTool::Reference => RESTART_FILE,
    }
}

fn doc_with_id(id: u128, name: &str, path: Option<&str>, content: &str) -> DeliveryDocument {
    let mut doc = document(name, path, content);
    doc.id = Uuid::from_u128(id);
    doc
}

fn at(page: &Value, pointer: &str) -> Value {
    page.pointer(pointer).cloned().unwrap_or(Value::Null)
}

/// The delivered body on success, else the whole answer.
fn outcome(page: &Value) -> Value {
    if page["success"] != true {
        return page.clone();
    }
    [
        "/result/skill/content",
        "/result/file/content",
        "/result/instructions",
    ]
    .iter()
    .find_map(|pointer| page.pointer(pointer).cloned())
    .unwrap_or_else(|| page.clone())
}

/// The body plus its byte range on success, else the whole answer.
fn span(page: &Value) -> Value {
    if page["success"] != true {
        return page.clone();
    }
    let mut content = at(page, "/result/skill/content");
    if content.is_null() {
        content = at(page, "/result/file/content");
    }
    json!({
        "content": content,
        "start": at(page, "/result/page/start_byte"),
        "end": at(page, "/result/page/end_byte"),
        "complete": at(page, "/result/page/complete"),
    })
}

fn run_table(
    documents: &[DeliveryDocument],
    cases: Vec<(DeliveryTool, Value, Value)>,
    project: impl Fn(&Value) -> Value,
) {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (tool, request, answer) in cases {
        let page = deliver(documents, tool, &request, &mut scanner(), no_tracking);
        let tool = format!("{tool:?}");
        actual.push(json!({"tool": tool, "request": request.clone(), "answer": project(&page)}));
        expected.push(json!({"tool": tool, "request": request, "answer": answer}));
    }
    assert_eq!(actual, expected);
}

fn sha_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `base64.urlsafe_b64encode(raw).rstrip(b"=")`.
fn b64url(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let mut block = [0_u8; 3];
        block[..chunk.len()].copy_from_slice(chunk);
        let bits = (u32::from(block[0]) << 16) | (u32::from(block[1]) << 8) | u32::from(block[2]);
        for index in 0..=chunk.len() {
            let sextet = (bits >> (18 - 6 * index)) & 0x3f;
            out.push(char::from(URL_ALPHABET[sextet as usize]));
        }
    }
    out
}

/// Unpadded url-safe base64 back to text; `None` for anything else.
fn b64url_text(encoded: &str) -> Option<String> {
    let mut out = Vec::new();
    let mut bits = 0_u32;
    let mut held = 0_u32;
    for byte in encoded.bytes() {
        let sextet = URL_ALPHABET.iter().position(|&known| known == byte)?;
        bits = ((bits << 6) | sextet as u32) & 0xffff;
        held += 6;
        if held >= 8 {
            held -= 8;
            out.push(((bits >> held) & 0xff) as u8);
        }
    }
    String::from_utf8(out).ok()
}

/// The JSON text an issued cursor carries, or null when none was issued.
fn cursor_text(cursor: &Value, prefix: &str) -> Value {
    cursor
        .as_str()
        .and_then(|cursor| cursor.strip_prefix(prefix))
        .and_then(b64url_text)
        .map_or(Value::Null, Value::from)
}

fn cursor_of(payload: &Value) -> String {
    b64url(payload.to_string().as_bytes())
}

fn batch_cursor_of(payload: &Value) -> String {
    format!("b.{}", cursor_of(payload))
}

fn skill_cursor(id: u128, content: &str) -> Value {
    json!({
        "kind": "skill", "view": "brief", "skill_id": Uuid::from_u128(id).to_string(),
        "path": null, "level": null, "content_hash": sha_hex(content), "offset": 0, "version": 1,
    })
}

fn file_cursor(id: u128, path: &str, content: &str) -> Value {
    json!({
        "kind": "file", "view": "brief", "skill_id": Uuid::from_u128(id).to_string(),
        "path": path, "level": null, "content_hash": sha_hex(content), "offset": 0, "version": 1,
    })
}

fn with(base: &Value, key: &str, value: Value) -> Value {
    let mut payload = base.clone();
    payload[key] = value;
    payload
}

fn without(base: &Value, key: &str) -> Value {
    let mut payload = base.clone();
    if let Some(map) = payload.as_object_mut() {
        map.remove(key);
    }
    payload
}

/// Python `marked_body` (`_batch.py:49-52`).
fn marked(identity: &str, content: &str) -> String {
    let separator = if content.is_empty() || content.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    format!("{content}{separator}<!-- end: {identity} -->\n")
}

/// Python `batch_hash` (`_batch.py:55-56`): `json.dumps` of the marked pairs,
/// `ensure_ascii=False` with default separators.
fn batch_hash(bodies: &[(&str, &str)]) -> String {
    let items: Vec<String> = bodies
        .iter()
        .map(|(identity, body)| format!("[{}, {}]", Value::from(*identity), Value::from(*body)))
        .collect();
    sha_hex(&format!("[{}]", items.join(", ")))
}

fn batch_page(instructions: Value, completed: Value, unavailable: Option<Value>) -> Value {
    let mut result = json!({
        "view": "brief",
        "instructions": instructions,
        "page": {"completed": completed, "complete": true, "next_cursor": null},
    });
    if let Some(unavailable) = unavailable {
        result["unavailable"] = unavailable;
    }
    json!({"success": true, "result": result})
}

fn unavailable(identity: &str, error_code: &str, message: &str) -> Value {
    json!({"identity": identity, "error_code": error_code, "message": message})
}

fn solo_docs() -> [DeliveryDocument; 2] {
    [
        doc_with_id(SOLO, "solo", None, "Solo body."),
        doc_with_id(SOLO, "solo", Some("references/guide.md"), "Solo guide."),
    ]
}

#[test]
fn initial_argument_validation_matches_python() {
    let docs = solo_docs();
    let combine = failure(
        "invalid_request",
        "names and levels cannot be combined with name, skill_id or level",
        None,
    );
    let either = failure(
        "invalid_request",
        "Either name or skill_id is required",
        None,
    );
    let path_required = failure("invalid_request", "path is required", None);
    let solo_batch = batch_page(
        json!([{"identity": "solo", "content": "Solo body.\n<!-- end: solo -->\n"}]),
        json!(["solo"]),
        None,
    );
    let entry = DeliveryTool::Entry;
    let reference = DeliveryTool::Reference;
    let cases = vec![
        // Python: get_skill.py:430-436 (an explicit null is an absent argument)
        (
            entry,
            json!({"names": ["solo"], "name": "solo"}),
            combine.clone(),
        ),
        (
            entry,
            json!({"levels": {}, "skill_id": "x"}),
            combine.clone(),
        ),
        (entry, json!({"cursor": "b.x", "level": "quick"}), combine),
        (
            entry,
            json!({"names": ["solo"], "name": null, "level": null}),
            solo_batch,
        ),
        // Python: get_skill.py:457-458
        (entry, json!({}), either.clone()),
        (entry, json!({"name": ""}), either.clone()),
        (
            entry,
            json!({"names": null, "levels": null, "name": null, "skill_id": null}),
            either.clone(),
        ),
        // Python: get_skill.py:440-447
        (
            entry,
            json!({"cursor": "abc", "name": "solo"}),
            failure("invalid_cursor", CONTINUATION, Some(RESTART_ENTRY)),
        ),
        (
            entry,
            json!({"cursor": "abc", "skill_id": "x"}),
            failure("invalid_cursor", CONTINUATION, Some(RESTART_ENTRY)),
        ),
        (
            entry,
            json!({"cursor": "abc", "level": "quick"}),
            failure("invalid_cursor", CONTINUATION, Some(RESTART_ENTRY)),
        ),
        // Python: get_skill.py:476
        (
            entry,
            json!({"name": "zz"}),
            failure("not_found", "Skill not found: zz", None),
        ),
        (
            entry,
            json!({"skill_id": UNKNOWN_ID, "name": "zz"}),
            failure("not_found", &format!("Skill not found: {UNKNOWN_ID}"), None),
        ),
        (
            entry,
            json!({"skill_id": "", "name": "zz"}),
            failure("not_found", "Skill not found: zz", None),
        ),
        // Python: get_skill.py:612-617
        (
            reference,
            json!({"cursor": "abc", "path": "references/guide.md"}),
            failure("invalid_cursor", CONTINUATION, Some(RESTART_FILE)),
        ),
        (
            reference,
            json!({"cursor": "abc", "name": "solo"}),
            failure("invalid_cursor", CONTINUATION, Some(RESTART_FILE)),
        ),
        // Python: get_skill.py:629-632
        (reference, json!({"name": "solo"}), path_required.clone()),
        (
            reference,
            json!({"path": "", "name": "solo"}),
            path_required,
        ),
        (
            reference,
            json!({"path": "references/guide.md"}),
            either.clone(),
        ),
        (
            reference,
            json!({"path": "references/guide.md", "skill_id": "", "name": ""}),
            either,
        ),
        // Python: get_skill.py:651, :661
        (
            reference,
            json!({"name": "zz", "path": "references/guide.md"}),
            failure("not_found", "Skill not found: zz", None),
        ),
        (
            reference,
            json!({"name": "solo", "path": "references/nope.md"}),
            failure("not_found", "File not found: references/nope.md", None),
        ),
    ];
    run_table(&docs, cases, Value::clone);
}

const ALPHA: u128 = 0xa1a1_a1a1_bcde_f012_3456_789a_bcde_f012;
const BETA: u128 = 0xb2b2_b2b2_bcde_f012_3456_789a_bcde_f012;

fn alpha_beta_docs() -> [DeliveryDocument; 4] {
    [
        doc_with_id(ALPHA, "alpha", None, "Alpha body."),
        doc_with_id(ALPHA, "alpha", Some("references/guide.md"), "Alpha guide."),
        doc_with_id(BETA, "beta", None, "Beta body."),
        doc_with_id(BETA, "beta", Some("references/guide.md"), "Beta guide."),
    ]
}

#[test]
fn id_precedes_name_and_falls_back() {
    let docs = alpha_beta_docs();
    let alpha = Uuid::from_u128(ALPHA).to_string();
    let unknown = Uuid::from_u128(0xdead).to_string();
    let path = "references/guide.md";
    let cases = vec![
        // Python: _files.py:267-317 (id rank 0; the name only when no live id matches)
        (
            DeliveryTool::Entry,
            json!({"skill_id": alpha, "name": "beta"}),
            json!("Alpha body."),
        ),
        (
            DeliveryTool::Entry,
            json!({"skill_id": unknown, "name": "beta"}),
            json!("Beta body."),
        ),
        // Python: get_skill.py:635-643 (a falsy skill_id is skipped)
        (
            DeliveryTool::Reference,
            json!({"skill_id": alpha, "name": "beta", "path": path}),
            json!("Alpha guide."),
        ),
        (
            DeliveryTool::Reference,
            json!({"skill_id": unknown, "name": "beta", "path": path}),
            json!("Beta guide."),
        ),
        (
            DeliveryTool::Reference,
            json!({"skill_id": "", "name": "beta", "path": path}),
            json!("Beta guide."),
        ),
    ];
    run_table(&docs, cases, outcome);
}

#[test]
fn uuid_spellings_follow_python_per_tool() {
    let docs = alpha_beta_docs();
    let id = Uuid::from_u128(ALPHA);
    let spellings = [
        id.to_string().to_uppercase(),
        id.braced().to_string(),
        id.simple().to_string(),
    ];
    let mut cases = Vec::new();
    for spelling in spellings {
        // Python: the entry resolver compares `s.id::text = %s` (_files.py:276-277),
        // so any spelling other than the canonical text misses (get_skill.py:476).
        cases.push((
            DeliveryTool::Entry,
            json!({"skill_id": spelling}),
            failure("not_found", &format!("Skill not found: {spelling}"), None),
        ));
        // Python: get_skill_file reads by `WHERE id = %s` (_metadata.py:263-269,
        // get_skill.py:636-637), which parses any PostgreSQL uuid spelling.
        cases.push((
            DeliveryTool::Reference,
            json!({"skill_id": spelling, "path": "references/guide.md"}),
            json!("Alpha guide."),
        ));
    }
    run_table(&docs, cases, outcome);
}

#[test]
fn stale_continuations_report_python_messages() {
    let docs = alpha_beta_docs();
    let guide = "references/guide.md";
    let cases = vec![
        // Python: get_skill.py:469-475
        (
            DeliveryTool::Entry,
            json!({"cursor": cursor_of(&skill_cursor(0xdead, "Alpha body."))}),
            failure(
                "stale_cursor",
                "Cursor skill no longer exists",
                Some(RESTART_ENTRY),
            ),
        ),
        // Python: get_skill.py:644-650
        (
            DeliveryTool::Reference,
            json!({"cursor": cursor_of(&file_cursor(0xdead, guide, "Alpha guide."))}),
            failure(
                "stale_cursor",
                "Cursor skill no longer exists",
                Some(RESTART_FILE),
            ),
        ),
        // Python: get_skill.py:654-660
        (
            DeliveryTool::Reference,
            json!({"cursor": cursor_of(&file_cursor(ALPHA, "references/gone.md", "x"))}),
            failure(
                "stale_cursor",
                "Cursor file no longer exists",
                Some(RESTART_FILE),
            ),
        ),
        // Python: get_skill.py:664-669
        (
            DeliveryTool::Reference,
            json!({"cursor": cursor_of(&file_cursor(ALPHA, guide, "Changed guide."))}),
            failure(
                "stale_cursor",
                "Skill file content changed after the cursor was issued",
                Some(RESTART_FILE),
            ),
        ),
        // Python: get_skill.py:680-690 (a current cursor continues)
        (
            DeliveryTool::Reference,
            json!({"cursor": cursor_of(&file_cursor(ALPHA, guide, "Alpha guide."))}),
            json!("Alpha guide."),
        ),
    ];
    run_table(&docs, cases, outcome);
}

#[test]
fn level_resolution_matches_python() {
    let undeclared = failure("invalid_level", "Skill 'lv' does not declare levels", None);
    let leveled = json!({"gobby": {"levels": ["a", "b"]}});
    let rows: Vec<(Value, Option<&str>, Value)> = vec![
        // Python: get_skill.py:238-244
        (Value::Null, None, json!("Body.")),
        (Value::Null, Some("q"), undeclared.clone()),
        (json!({"gobby": "x"}), Some("q"), undeclared.clone()),
        (json!({"gobby": {"levels": {}}}), None, json!("Body.")),
        (json!({"gobby": {"levels": []}}), Some(""), undeclared),
        // Python: get_skill.py:245-249
        (
            leveled.clone(),
            Some("c"),
            failure(
                "invalid_level",
                "Invalid level 'c' for skill 'lv'. Valid levels: a, b",
                None,
            ),
        ),
        (
            leveled.clone(),
            Some(""),
            failure(
                "invalid_level",
                "Invalid level '' for skill 'lv'. Valid levels: a, b",
                None,
            ),
        ),
        // Python: get_skill.py:250, :488-490
        (leveled.clone(), None, json!("Active level: a\n\nBody.")),
        (leveled, Some("b"), json!("Active level: b\n\nBody.")),
        (
            json!({"gobby": {"levels": ["a", "b"], "default_level": "b"}}),
            None,
            json!("Active level: b\n\nBody."),
        ),
        (
            json!({"gobby": {"levels": ["a", "b"], "default_level": "b"}}),
            Some("a"),
            json!("Active level: a\n\nBody."),
        ),
        (
            json!({"gobby": {"levels": ["a", "b"], "default_level": "z"}}),
            None,
            json!("Active level: z\n\nBody."),
        ),
        (
            json!({"gobby": {"levels": ["a", "b"], "default_level": ""}}),
            None,
            json!("Active level: a\n\nBody."),
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (metadata, level, answer) in rows {
        let mut doc = document("lv", None, "Body.");
        doc.metadata = metadata.clone();
        let mut request = json!({"name": "lv"});
        if let Some(level) = level {
            request["level"] = json!(level);
        }
        let page = deliver(
            &[doc],
            DeliveryTool::Entry,
            &request,
            &mut scanner(),
            no_tracking,
        );
        actual.push(json!({"metadata": metadata, "level": level, "answer": outcome(&page)}));
        expected.push(json!({"metadata": metadata, "level": level, "answer": answer}));
    }
    assert_eq!(actual, expected);
}

/// Streams one reference and reports whether it took several pages and what
/// the tracker received.
fn reference_tracking(documents: &[DeliveryDocument], path: &str) -> Value {
    // Each call is tagged with whether the page that made it was the completing one.
    let mut calls: Vec<Value> = Vec::new();
    let mut pages = 0;
    let mut delivered = true;
    let mut complete = false;
    let mut request = json!({"name": "solo", "path": path});
    for _ in 0..100 {
        let mut page_calls: Vec<Vec<String>> = Vec::new();
        let page = deliver(
            documents,
            DeliveryTool::Reference,
            &request,
            &mut scanner(),
            |ids: &[String]| {
                page_calls.push(ids.to_vec());
                Ok(())
            },
        );
        pages += 1;
        delivered &= page["success"] == true;
        complete = page.pointer("/result/page/complete") == Some(&Value::Bool(true));
        calls.extend(
            page_calls
                .into_iter()
                .map(|ids| json!({"ids": ids, "completing_page": complete})),
        );
        match page
            .pointer("/result/page/next_cursor")
            .and_then(Value::as_str)
        {
            Some(cursor) => request = json!({"cursor": cursor}),
            None => break,
        }
    }
    json!({
        "path": path, "delivered": delivered, "complete": complete,
        "multi_page": pages > 1, "calls": calls,
    })
}

#[test]
fn reference_completion_tracks_only_parseable_identities() {
    let docs = [
        doc_with_id(SOLO, "solo", None, "Solo body."),
        doc_with_id(SOLO, "solo", Some("scripts/run.sh"), "echo run\n"),
        doc_with_id(SOLO, "solo", Some("references/guide.md"), "Solo guide."),
        doc_with_id(
            SOLO,
            "solo",
            Some("references/long.md"),
            &"line\n".repeat(4000),
        ),
    ];
    let actual: Vec<Value> = [
        "scripts/run.sh",
        "references/guide.md",
        "references/long.md",
    ]
    .iter()
    .map(|path| reference_tracking(&docs, path))
    .collect();
    let expected = vec![
        // Python: get_skill.py:268-272 (an identity that does not parse is not recorded)
        json!({
            "path": "scripts/run.sh", "delivered": true, "complete": true,
            "multi_page": false, "calls": [],
        }),
        // Python: get_skill.py:720-721 (only the completing page records)
        json!({
            "path": "references/guide.md", "delivered": true, "complete": true,
            "multi_page": false,
            "calls": [{"ids": ["solo:references/guide.md"], "completing_page": true}],
        }),
        json!({
            "path": "references/long.md", "delivered": true, "complete": true,
            "multi_page": true,
            "calls": [{"ids": ["solo:references/long.md"], "completing_page": true}],
        }),
    ];
    assert_eq!(actual, expected);
}

#[test]
fn batch_argument_validation_matches_python() {
    let docs = solo_docs();
    let entry = DeliveryTool::Entry;
    let absent: Vec<String> = (0..25).map(|index| format!("absent{index:02}")).collect();
    let most = &absent[..24];
    let most_page = batch_page(
        json!([]),
        json!([]),
        Some(Value::Array(
            most.iter()
                .map(|identity| unavailable(identity, "not_found", "Skill not found"))
                .collect(),
        )),
    );
    let batch_continuation = failure("invalid_cursor", CONTINUATION, Some(RESTART_BATCH));
    let cases = vec![
        // Python: get_skill.py:372-373
        (
            entry,
            json!({"levels": {}}),
            failure(
                "invalid_request",
                "names must list at least one identity",
                None,
            ),
        ),
        (
            entry,
            json!({"names": []}),
            failure(
                "invalid_request",
                "names must list at least one identity",
                None,
            ),
        ),
        // Python: get_skill.py:374-375 (counted before duplicates are dropped)
        (
            entry,
            json!({"names": absent}),
            failure("invalid_request", "names lists more than 24", None),
        ),
        (entry, json!({"names": most}), most_page),
        // Python: get_skill.py:376-379
        (
            entry,
            json!({"names": ["solo"], "levels": {"zeta": "q", "beta": "q"}}),
            failure(
                "invalid_request",
                "levels names identities not requested: ['beta', 'zeta']",
                None,
            ),
        ),
        // Python: get_skill.py:363-369
        (
            entry,
            json!({"names": ["solo"], "cursor": "b.x"}),
            batch_continuation.clone(),
        ),
        (
            entry,
            json!({"levels": {"solo": "q"}, "cursor": "b.x"}),
            batch_continuation.clone(),
        ),
        (
            entry,
            json!({"names": ["solo"], "cursor": "plain"}),
            batch_continuation,
        ),
    ];
    run_table(&docs, cases, Value::clone);
}

#[test]
fn batch_invalid_identities_report_python_repr() {
    let docs = solo_docs();
    let name = "Invalid skill name in instruction requirement: ";
    let path = "Invalid reference path in instruction requirement: ";
    let named = |identity: &str, repr: &str| {
        unavailable(identity, "invalid_identity", &format!("{name}{repr}"))
    };
    let pathed = |identity: &str, repr: &str| {
        unavailable(identity, "invalid_identity", &format!("{path}{repr}"))
    };
    let names = [
        "Bad",
        "1a",
        "a-",
        "a--b",
        "a_b",
        "",
        "it's",
        "it's \"q\"",
        "A\u{7f}",
        "A\u{85}",
        "A\u{1}",
        "Bad",
    ];
    let paths = [
        "s:references",
        "s:refs/x.md",
        "s:references/x.txt",
        "s:references//x.md",
        "s:references/../x.md",
        "s:references/./x.md",
        "s:references/x%y.md",
        "s:references/x?y.md",
        "s:references/x#y.md",
        "s:references/x:y.md",
        "s:references/x y.md",
        "s:references/x\\y.md",
        "s:references/x\ty.md",
        "s:references/x\ny.md",
        "s:references/x\ry.md",
    ];
    let actual: Vec<Value> = [&names[..], &paths[..]]
        .iter()
        .map(|identities| {
            let page = deliver(
                &docs,
                DeliveryTool::Entry,
                &json!({"names": identities}),
                &mut scanner(),
                no_tracking,
            );
            at(&page, "/result/unavailable")
        })
        .collect();
    let expected = vec![
        // Python: instruction_requirements.py:27-28 with `repr`; get_skill.py:317-322
        // (`dict.fromkeys` keeps the first of a repeated identity)
        json!([
            named("Bad", "'Bad'"),
            named("1a", "'1a'"),
            named("a-", "'a-'"),
            named("a--b", "'a--b'"),
            named("a_b", "'a_b'"),
            named("", "''"),
            named("it's", "\"it's\""),
            named("it's \"q\"", "'it\\'s \"q\"'"),
            named("A\u{7f}", "'A\\x7f'"),
            named("A\u{85}", "'A\\x85'"),
            named("A\u{1}", "'A\\x01'"),
        ]),
        // Python: instruction_requirements.py:31-40
        json!([
            pathed("s:references", "'s:references'"),
            pathed("s:refs/x.md", "'s:refs/x.md'"),
            pathed("s:references/x.txt", "'s:references/x.txt'"),
            pathed("s:references//x.md", "'s:references//x.md'"),
            pathed("s:references/../x.md", "'s:references/../x.md'"),
            pathed("s:references/./x.md", "'s:references/./x.md'"),
            pathed("s:references/x%y.md", "'s:references/x%y.md'"),
            pathed("s:references/x?y.md", "'s:references/x?y.md'"),
            pathed("s:references/x#y.md", "'s:references/x#y.md'"),
            pathed("s:references/x:y.md", "'s:references/x:y.md'"),
            pathed("s:references/x y.md", "'s:references/x y.md'"),
            pathed("s:references/x\\y.md", "'s:references/x\\\\y.md'"),
            pathed("s:references/x\ty.md", "'s:references/x\\ty.md'"),
            pathed("s:references/x\ny.md", "'s:references/x\\ny.md'"),
            pathed("s:references/x\ry.md", "'s:references/x\\ry.md'"),
        ]),
    ];
    assert_eq!(actual, expected);
}

#[test]
fn batch_terminal_and_marker_edges() {
    let docs = [
        doc_with_id(0xe1, "empty", None, ""),
        doc_with_id(0xe2, "newline", None, "x\n"),
        doc_with_id(0xe3, "plain", None, "x"),
    ];
    let entry = DeliveryTool::Entry;
    let cases = vec![
        // Python: get_skill.py:326-328; _batch.py:159-163 (no body: one terminal page)
        (
            entry,
            json!({"names": ["absent:references/x.md"]}),
            batch_page(
                json!([]),
                json!([]),
                Some(json!([unavailable(
                    "absent:references/x.md",
                    "not_found",
                    "Skill not found"
                )])),
            ),
        ),
        // Python: _batch.py:45-52
        (
            entry,
            json!({"names": ["empty"]}),
            batch_page(
                json!([{"identity": "empty", "content": "<!-- end: empty -->\n"}]),
                json!(["empty"]),
                None,
            ),
        ),
        (
            entry,
            json!({"names": ["newline"]}),
            batch_page(
                json!([{"identity": "newline", "content": "x\n<!-- end: newline -->\n"}]),
                json!(["newline"]),
                None,
            ),
        ),
        (
            entry,
            json!({"names": ["plain"]}),
            batch_page(
                json!([{"identity": "plain", "content": "x\n<!-- end: plain -->\n"}]),
                json!(["plain"]),
                None,
            ),
        ),
    ];
    run_table(&docs, cases, Value::clone);
}

#[test]
fn batch_rejects_terminal_page_when_unavailable_metadata_exceeds_budget() {
    let directory = "section/".repeat(80);
    let names: Vec<_> = (0..24)
        .map(|index| format!("missing-{index}:references/{directory}guide.md"))
        .collect();

    let page = deliver(
        &[],
        DeliveryTool::Entry,
        &json!({"names": names}),
        &mut scanner(),
        no_tracking,
    );

    let page_size = serde_json::to_vec(&page).unwrap().len();
    assert!(
        page_size <= PAGE_BUDGET,
        "serialized batch response has {page_size} bytes; limit is {PAGE_BUDGET}"
    );
    assert_eq!(
        page,
        failure(
            "internal_error",
            "Batch response exceeds the internal delivery budget",
            None,
        )
    );
}

fn batch_cursor(names: &[&str], index: usize, offset: usize, content_hash: &str) -> Value {
    json!({
        "cursor": batch_cursor_of(&json!({
            "names": names, "levels": {}, "index": index, "offset": offset,
            "content_hash": content_hash, "version": 1,
        }))
    })
}

#[test]
fn batch_cursor_position_stale_and_offset_edges() {
    let docs = [
        doc_with_id(SOLO, "solo", None, "Solo body."),
        doc_with_id(0x0e, "uni", None, "é"),
    ];
    let solo_body = marked("solo", "Solo body.");
    let solo_hash = batch_hash(&[("solo", &solo_body)]);
    let uni_hash = batch_hash(&[("uni", &marked("uni", "é"))]);
    let end = solo_body.len();
    let entry = DeliveryTool::Entry;
    let position = failure(
        "invalid_cursor",
        "Cursor position exceeds the batch",
        Some(RESTART_BATCH),
    );
    let cases = vec![
        // Python: get_skill.py:393-398
        (
            entry,
            batch_cursor(&["solo"], 0, 0, &sha_hex("other")),
            failure(
                "stale_cursor",
                "Instruction content changed after the cursor was issued",
                Some(RESTART_BATCH),
            ),
        ),
        // Python: _batch.py:126-127
        (
            entry,
            batch_cursor(&["solo"], 2, 0, &solo_hash),
            position.clone(),
        ),
        (entry, batch_cursor(&["solo"], 1, 1, &solo_hash), position),
        // Python: _batch.py:159-163
        (
            entry,
            batch_cursor(&["solo"], 1, 0, &solo_hash),
            batch_page(json!([]), json!([]), None),
        ),
        // Python: _batch.py:196-202 with get_skill.py:407-408
        (
            entry,
            batch_cursor(&["solo"], 0, 5, &solo_hash),
            batch_page(
                json!([{"identity": "solo", "content": "body.\n<!-- end: solo -->\n"}]),
                json!(["solo"]),
                None,
            ),
        ),
        (
            entry,
            batch_cursor(&["solo"], 0, end, &solo_hash),
            failure(
                "internal_error",
                "Batch response metadata leaves no room for content",
                None,
            ),
        ),
        // Python: _batch.py:174-180
        (
            entry,
            batch_cursor(&["solo"], 0, end + 1, &solo_hash),
            failure(
                "invalid_cursor",
                "Cursor offset exceeds content length",
                Some(RESTART_BATCH),
            ),
        ),
        (
            entry,
            batch_cursor(&["uni"], 0, 1, &uni_hash),
            failure(
                "invalid_cursor",
                "Cursor offset is not a UTF-8 boundary",
                Some(RESTART_BATCH),
            ),
        ),
    ];
    run_table(&docs, cases, Value::clone);
}

#[test]
fn batch_cursor_too_large_is_internal_error() {
    let docs = [
        doc_with_id(0x01, "one", None, "One."),
        doc_with_id(0x02, "two", None, "Two."),
    ];
    let mut names = vec!["one".to_owned(), "two".to_owned()];
    names.extend((0..22).map(|index| format!("Z{index:03}{}", "a".repeat(196))));
    let page = deliver(
        &docs,
        DeliveryTool::Entry,
        &json!({"names": names}),
        &mut scanner(),
        no_tracking,
    );
    // Python: _batch.py:69-70 raises ValueError; get_skill.py:407-408
    assert_eq!(
        page,
        failure(
            "internal_error",
            "Batch is too large to continue; request fewer names",
            None,
        )
    );
}

#[test]
fn issued_cursors_have_python_bytes() {
    let split = format!("{}\n\n{}", "a".repeat(5000), "b".repeat(15000));
    let lines = "line\n".repeat(4000);
    let mut leveled = doc_with_id(0x1e, "lv", None, &lines);
    leveled.metadata = json!({"gobby": {"levels": ["ñ"]}});
    let mut alpha = doc_with_id(0xa1, "alpha", None, "A.");
    alpha.metadata = json!({"gobby": {"levels": ["a"]}});
    let mut zeta = doc_with_id(0xf1, "zeta", None, "Z.");
    zeta.metadata = json!({"gobby": {"levels": ["b"]}});
    let docs = [
        leveled,
        doc_with_id(0x1e, "lv", Some("references/😀.md"), &split),
        doc_with_id(0x9a, "plain", None, &split),
        alpha,
        zeta,
        doc_with_id(0xb1, "big", None, &split),
    ];
    let requests = [
        json!({"name": "lv", "level": "ñ", "brief": false}),
        json!({"name": "lv", "path": "references/😀.md", "brief": false}),
        json!({"name": "plain"}),
        json!({"names": ["alpha", "zeta", "big"], "levels": {"zeta": "b", "alpha": "a"}}),
    ];
    let tools = [
        DeliveryTool::Entry,
        DeliveryTool::Reference,
        DeliveryTool::Entry,
        DeliveryTool::Entry,
    ];
    let cursors: Vec<Value> = tools
        .iter()
        .zip(&requests)
        .map(|(tool, request)| {
            at(
                &deliver(&docs, *tool, request, &mut scanner(), no_tracking),
                "/result/page/next_cursor",
            )
        })
        .collect();
    let mut actual: Vec<Value> = cursors[..3]
        .iter()
        .map(|cursor| cursor_text(cursor, ""))
        .collect();
    actual.push(cursor_text(&cursors[3], "b."));
    let url_safe = cursors.iter().all(|cursor| {
        cursor
            .as_str()
            .is_some_and(|cursor| !cursor.contains(['=', '+', '/']))
    });
    actual.push(Value::Bool(url_safe));
    let lv = Uuid::from_u128(0x1e);
    let plain = Uuid::from_u128(0x9a);
    let batch = batch_hash(&[
        ("alpha", &marked("alpha", "Active level: a\n\nA.")),
        ("zeta", &marked("zeta", "Active level: b\n\nZ.")),
        ("big", &marked("big", &split)),
    ]);
    let expected = vec![
        // Python: _paging.py:42-44 (sorted keys, compact, ensure_ascii); the page
        // ends after the level header's blank line (_paging.py:100-107, :142)
        json!(format!(
            r#"{{"content_hash":"{}","kind":"skill","level":"\u00f1","offset":18,"path":null,"skill_id":"{lv}","version":1,"view":"full"}}"#,
            sha_hex(&format!("Active level: ñ\n\n{lines}")),
        )),
        json!(format!(
            r#"{{"content_hash":"{}","kind":"file","level":null,"offset":5002,"path":"references/\ud83d\ude00.md","skill_id":"{lv}","version":1,"view":"full"}}"#,
            sha_hex(&split),
        )),
        json!(format!(
            r#"{{"content_hash":"{}","kind":"skill","level":null,"offset":5002,"path":null,"skill_id":"{plain}","version":1,"view":"brief"}}"#,
            sha_hex(&split),
        )),
        // Python: _batch.py:63-71 (levels re-sorted by identity)
        json!(format!(
            r#"{{"content_hash":"{batch}","index":2,"levels":{{"alpha":"a","zeta":"b"}},"names":["alpha","zeta","big"],"offset":0,"version":1}}"#
        )),
        // Python: urlsafe_b64encode(...).rstrip("=")
        json!(true),
    ];
    assert_eq!(actual, expected);
}

#[test]
fn single_cursor_field_validation_matches_python() {
    let docs = solo_docs();
    let skill = skill_cursor(SOLO, "Solo body.");
    let file = file_cursor(SOLO, "references/guide.md", "Solo guide.");
    let entry = DeliveryTool::Entry;
    let reference = DeliveryTool::Reference;
    let rejected = |tool: DeliveryTool, message: &str| {
        failure("invalid_cursor", message, Some(restart_for(tool)))
    };
    let raw = |cursor: String| json!({"cursor": cursor});
    let made = |payload: Value| json!({"cursor": cursor_of(&payload)});
    let cases = vec![
        // Python: _paging.py:48-55
        (
            entry,
            raw("x".repeat(4097)),
            rejected(entry, "Cursor is malformed"),
        ),
        (
            entry,
            raw("!!!!".to_owned()),
            rejected(entry, "Cursor is malformed"),
        ),
        (
            entry,
            raw(b64url(b"not json")),
            rejected(entry, "Cursor is malformed"),
        ),
        (
            entry,
            raw(b64url(&[0xff, 0xfe, 0xfd])),
            rejected(entry, "Cursor is malformed"),
        ),
        // Python: _paging.py:56-66
        (
            entry,
            raw(b64url(b"[]")),
            rejected(entry, "Cursor has an invalid shape"),
        ),
        (
            entry,
            made(without(&skill, "level")),
            rejected(entry, "Cursor has an invalid shape"),
        ),
        (
            entry,
            made(with(&skill, "extra", json!(1))),
            rejected(entry, "Cursor has an invalid shape"),
        ),
        // Python: _paging.py:71-72 (`version != 1` accepts 1.0 and True)
        (
            entry,
            made(with(&skill, "version", json!(2))),
            rejected(entry, "Cursor version is unsupported"),
        ),
        (
            entry,
            made(with(&skill, "version", json!("1"))),
            rejected(entry, "Cursor version is unsupported"),
        ),
        (
            entry,
            made(with(&skill, "version", json!(1.0))),
            json!("Solo body."),
        ),
        (
            entry,
            made(with(&skill, "version", json!(true))),
            json!("Solo body."),
        ),
        // Python: _paging.py:73-78
        (
            entry,
            made(with(&skill, "kind", json!("x"))),
            rejected(entry, "Cursor belongs to a different tool"),
        ),
        (
            entry,
            made(with(&skill, "view", json!("x"))),
            rejected(entry, "Cursor view is invalid"),
        ),
        (
            entry,
            made(with(&skill, "skill_id", json!(""))),
            rejected(entry, "Cursor skill identity is invalid"),
        ),
        (
            entry,
            made(with(&skill, "skill_id", json!(5))),
            rejected(entry, "Cursor skill identity is invalid"),
        ),
        // Python: _paging.py:79-84
        (
            entry,
            made(with(&skill, "path", json!("references/guide.md"))),
            rejected(entry, "Skill cursor cannot contain a file path"),
        ),
        (
            reference,
            made(with(&file, "path", Value::Null)),
            rejected(reference, "File cursor requires a path"),
        ),
        (
            reference,
            made(with(&file, "path", json!(""))),
            rejected(reference, "File cursor requires a path"),
        ),
        (
            entry,
            made(with(&skill, "level", json!(5))),
            rejected(entry, "Cursor level is invalid"),
        ),
        // Python: _paging.py:85-92
        (
            entry,
            made(with(&skill, "content_hash", json!("A".repeat(64)))),
            rejected(entry, "Cursor content hash is invalid"),
        ),
        (
            entry,
            made(with(&skill, "content_hash", json!("a".repeat(63)))),
            rejected(entry, "Cursor content hash is invalid"),
        ),
        (
            entry,
            made(with(&skill, "content_hash", json!(5))),
            rejected(entry, "Cursor content hash is invalid"),
        ),
        (
            entry,
            made(with(&skill, "offset", json!(-1))),
            rejected(entry, "Cursor offset is invalid"),
        ),
        (
            entry,
            made(with(&skill, "offset", json!(true))),
            rejected(entry, "Cursor offset is invalid"),
        ),
        (
            entry,
            made(with(&skill, "offset", json!(1.5))),
            rejected(entry, "Cursor offset is invalid"),
        ),
        (
            entry,
            made(with(&skill, "offset", json!("3"))),
            rejected(entry, "Cursor offset is invalid"),
        ),
        (reference, made(file), json!("Solo guide.")),
    ];
    run_table(&docs, cases, outcome);
}

#[test]
fn batch_cursor_field_validation_matches_python() {
    let docs = solo_docs();
    let solo_body = marked("solo", "Solo body.");
    let base = json!({
        "names": ["solo"], "levels": {}, "index": 0, "offset": 0,
        "content_hash": batch_hash(&[("solo", &solo_body)]), "version": 1,
    });
    let entry = DeliveryTool::Entry;
    let rejected = |message: &str| failure("invalid_cursor", message, Some(RESTART_BATCH));
    let raw = |cursor: String| json!({"cursor": cursor});
    let made = |payload: Value| json!({"cursor": batch_cursor_of(&payload)});
    let cases = vec![
        // Python: _batch.py:75-82
        (
            entry,
            raw(format!("b.{}", "A".repeat(4095))),
            rejected("Cursor is malformed"),
        ),
        (
            entry,
            raw("b.!!!".to_owned()),
            rejected("Cursor is malformed"),
        ),
        // Python: _batch.py:83-84
        (
            entry,
            raw(format!("b.{}", b64url(b"[]"))),
            rejected("Cursor has an invalid shape"),
        ),
        (
            entry,
            made(without(&base, "index")),
            rejected("Cursor has an invalid shape"),
        ),
        (
            entry,
            made(with(&base, "extra", json!(1))),
            rejected("Cursor has an invalid shape"),
        ),
        // Python: _batch.py:85-95
        (
            entry,
            made(with(&base, "names", json!([]))),
            rejected("Cursor names are invalid"),
        ),
        (
            entry,
            made(with(&base, "names", json!([""]))),
            rejected("Cursor names are invalid"),
        ),
        (
            entry,
            made(with(&base, "names", json!([1]))),
            rejected("Cursor names are invalid"),
        ),
        (
            entry,
            made(with(&base, "names", json!("solo"))),
            rejected("Cursor names are invalid"),
        ),
        (
            entry,
            made(with(&base, "levels", json!([]))),
            rejected("Cursor levels are invalid"),
        ),
        (
            entry,
            made(with(&base, "levels", json!({"solo": 1}))),
            rejected("Cursor levels are invalid"),
        ),
        // Python: _batch.py:96-101
        (
            entry,
            made(with(&base, "index", json!(-1))),
            rejected("Cursor index is invalid"),
        ),
        (
            entry,
            made(with(&base, "index", json!(true))),
            rejected("Cursor index is invalid"),
        ),
        (
            entry,
            made(with(&base, "offset", json!(1.5))),
            rejected("Cursor offset is invalid"),
        ),
        (
            entry,
            made(with(&base, "version", json!(true))),
            rejected("Cursor version is invalid"),
        ),
        (
            entry,
            made(with(&base, "version", json!(1.0))),
            rejected("Cursor version is invalid"),
        ),
        (
            entry,
            made(with(&base, "version", json!(-1))),
            rejected("Cursor version is invalid"),
        ),
        (
            entry,
            made(with(&base, "version", json!(2))),
            rejected("Cursor version is unsupported"),
        ),
        // Python: _batch.py:102-108
        (
            entry,
            made(with(&base, "content_hash", json!("A".repeat(64)))),
            rejected("Cursor content hash is invalid"),
        ),
        (
            entry,
            made(base.clone()),
            json!([{"identity": "solo", "content": solo_body}]),
        ),
    ];
    run_table(&docs, cases, outcome);
}

#[test]
fn cursor_base64_codec_matches_cpython() {
    const ODD_PATH: &str = "references/~~~???.md";
    let [entry_doc, guide] = solo_docs();
    let docs = [
        entry_doc,
        guide,
        doc_with_id(SOLO, "solo", Some(ODD_PATH), "Odd guide."),
    ];
    let text = file_cursor(SOLO, ODD_PATH, "Odd guide.").to_string();
    // Three consecutive bytes cover every position mod 3, so one `~` (0x7E) and
    // one `?` (0x3F) fill a whole sextet: 0b111110 is `-` and 0b111111 is `_`.
    // Leading JSON spaces (0 to 2) then make the byte length 1 mod 3, so the
    // unpadded token is 2 mod 4 and takes exactly two pad characters.
    let spaces = (3 - (text.len() - 1) % 3) % 3;
    let url = b64url(format!("{{{}{}", " ".repeat(spaces), &text[1..]).as_bytes());
    assert!(url.contains('-') && url.contains('_') && url.len() % 4 == 2);
    let standard = url.replace('-', "+").replace('_', "/");
    let entry = DeliveryTool::Entry;
    let file = DeliveryTool::Reference;
    let odd = json!("Odd guide.");
    let malformed = failure("invalid_cursor", "Cursor is malformed", Some(RESTART_FILE));
    let ascii = failure(
        "internal_error",
        "string argument should contain only ASCII characters",
        None,
    );
    let cursor = |token: String| json!({"cursor": token});
    let cases = vec![
        // Python: _paging.py:50-55 (b64decode(altchars=b"-_", validate=True))
        (file, cursor(url.clone()), odd.clone()),
        (file, cursor(standard.clone()), odd.clone()),
        (file, cursor(format!("{standard}==")), odd.clone()),
        (file, cursor(format!("{url}=")), odd.clone()),
        (file, cursor(format!("{url}==")), odd),
        (file, cursor(format!("{url}===")), malformed.clone()),
        (
            file,
            cursor(url[..url.len() - 1].to_owned()),
            malformed.clone(),
        ),
        (
            file,
            cursor(format!("{}={}", &url[..4], &url[4..])),
            malformed.clone(),
        ),
        (
            file,
            cursor(format!("{} {}", &url[..4], &url[4..])),
            malformed,
        ),
        // Python: b64decode raises a plain ValueError for non-ASCII text;
        // get_skill.py:555-556, :729-730, :407-408
        (entry, cursor(format!("é{url}")), ascii.clone()),
        (
            DeliveryTool::Reference,
            cursor(format!("é{url}")),
            ascii.clone(),
        ),
        (entry, cursor(format!("b.é{url}")), ascii),
    ];
    run_table(&docs, cases, outcome);
}

#[test]
fn content_page_budget_edges() {
    let pad = json!({"pad": "x".repeat(15000)});
    let mut crowded = doc_with_id(0xc1, "crowded", None, "abc");
    crowded.metadata = pad.clone();
    let mut hollow = doc_with_id(0xc2, "hollow", None, "");
    hollow.metadata = pad;
    let docs = [
        crowded,
        hollow,
        doc_with_id(SOLO, "solo", None, "Solo body."),
        doc_with_id(SOLO, "solo", Some("references/empty.md"), ""),
        doc_with_id(SOLO, "solo", Some("references/six.md"), "abcdef"),
        doc_with_id(0x0e, "uni", None, "é tail"),
    ];
    let six = with(
        &file_cursor(SOLO, "references/six.md", "abcdef"),
        "view",
        json!("full"),
    );
    let uni = with(&skill_cursor(0x0e, "é tail"), "view", json!("full"));
    let entry = DeliveryTool::Entry;
    let reference = DeliveryTool::Reference;
    let cases = vec![
        // Python: _paging.py:139-140 and :144-145, raised as ValueError;
        // get_skill.py:555-556
        (
            entry,
            json!({"name": "crowded", "brief": false}),
            failure(
                "internal_error",
                "Skill response metadata leaves no room for content",
                None,
            ),
        ),
        (
            entry,
            json!({"name": "hollow", "brief": false}),
            failure(
                "internal_error",
                "Skill response exceeds the internal delivery budget",
                None,
            ),
        ),
        // Python: _paging.py:110-146 (an empty remainder is one complete page)
        (
            reference,
            json!({"name": "solo", "path": "references/empty.md", "brief": false}),
            json!({"content": "", "start": 0, "end": 0, "complete": true}),
        ),
        (
            reference,
            json!({"cursor": cursor_of(&with(&six, "offset", json!(6)))}),
            json!({"content": "", "start": 6, "end": 6, "complete": true}),
        ),
        // Python: _paging.py:117-122
        (
            reference,
            json!({"cursor": cursor_of(&with(&six, "offset", json!(7)))}),
            failure(
                "invalid_cursor",
                "Cursor offset exceeds content length",
                Some(RESTART_FILE),
            ),
        ),
        (
            entry,
            json!({"cursor": cursor_of(&with(&uni, "offset", json!(1)))}),
            failure(
                "invalid_cursor",
                "Cursor offset is not a UTF-8 boundary",
                Some(RESTART_ENTRY),
            ),
        ),
    ];
    run_table(&docs, cases, span);
}

#[test]
fn pages_cut_at_python_semantic_boundaries() {
    let paragraphs = format!(
        "{}\n\n{}\n{}",
        "a".repeat(8000),
        "b".repeat(3000),
        "c".repeat(10000)
    );
    let lines = format!("{}\n{}", "a".repeat(8000), "c".repeat(10000));
    let docs = [
        doc_with_id(SOLO, "solo", None, "Solo body."),
        doc_with_id(SOLO, "solo", Some("references/paragraphs.md"), &paragraphs),
        doc_with_id(SOLO, "solo", Some("references/lines.md"), &lines),
    ];
    let resume = with(
        &file_cursor(SOLO, "references/paragraphs.md", &paragraphs),
        "view",
        json!("full"),
    );
    let reference = DeliveryTool::Reference;
    let project = |page: &Value| json!({"end": at(page, "/result/page/end_byte"), "complete": at(page, "/result/page/complete")});
    let cases = vec![
        // Python: _paging.py:100-107, :142 (the last blank line wins over a later newline)
        (
            reference,
            json!({"name": "solo", "path": "references/paragraphs.md", "brief": false}),
            json!({"end": 8002, "complete": false}),
        ),
        (
            reference,
            json!({"name": "solo", "path": "references/lines.md", "brief": false}),
            json!({"end": 8001, "complete": false}),
        ),
        // Python: _paging.py:142 (a page that finishes the body is not cut)
        (
            reference,
            json!({"cursor": cursor_of(&with(&resume, "offset", json!(8002)))}),
            json!({"end": paragraphs.len(), "complete": true}),
        ),
    ];
    run_table(&docs, cases, project);
}

#[test]
fn file_type_classification_matches_python() {
    let paths = [
        ("LICENSE", "license"),
        ("docs/LICENCE.md", "license"),
        ("LICENSE.txt", "license"),
        ("scripts/a.sh", "script"),
        ("Scripts/a.sh", "script"),
        ("references/a.md", "reference"),
        ("reference/a.md", "reference"),
        ("REFERENCES/a.md", "reference"),
        ("assets/i.png", "asset"),
        ("notes.md", "resource"),
        ("license", "resource"),
        ("scripts", "resource"),
        ("other/x", "resource"),
    ];
    let mut docs = vec![doc_with_id(SOLO, "solo", None, "Solo body.")];
    docs.extend(
        paths
            .iter()
            .map(|(path, _)| doc_with_id(SOLO, "solo", Some(*path), "x")),
    );
    // Python: _loader_files.py:76-96, reported by get_skill.py:226-235
    let cases = paths
        .iter()
        .map(|(path, kind)| {
            (
                DeliveryTool::Reference,
                json!({"name": "solo", "path": path, "brief": false}),
                json!(kind),
            )
        })
        .collect();
    run_table(&docs, cases, |page| at(page, "/result/file/file_type"));
}

fn manifest_page(documents: &[DeliveryDocument], brief: bool) -> Value {
    deliver(
        documents,
        DeliveryTool::Entry,
        &json!({"name": "mani", "brief": brief}),
        &mut scanner(),
        no_tracking,
    )
}

fn manifest_docs(id: u128, files: &[(String, String)]) -> Vec<DeliveryDocument> {
    let mut docs = vec![doc_with_id(id, "mani", None, "Body.")];
    docs.extend(
        files
            .iter()
            .map(|(path, content)| doc_with_id(id, "mani", Some(path.as_str()), content)),
    );
    docs
}

fn owned(files: &[(&str, &str)]) -> Vec<(String, String)> {
    files
        .iter()
        .map(|(path, content)| ((*path).to_owned(), (*content).to_owned()))
        .collect()
}

#[test]
fn companion_manifest_matches_python() {
    let mixed_id = 0x0a11;
    let mixed = manifest_docs(
        mixed_id,
        &owned(&[
            ("LICENSE", "l"),
            ("scripts/LICENSE", "l"),
            ("scripts/a/x.sh", "abc"),
            ("scripts/a/y.sh", "abcd"),
            ("scripts/b.sh", "abcde"),
            ("references/g.md", "x"),
            ("notes.md", "yy"),
        ]),
    );
    let directories = manifest_docs(
        0x0d1,
        &(0..21)
            .map(|index| (format!("scripts/d{index:02}/x.sh"), "x".to_owned()))
            .collect::<Vec<_>>(),
    );
    let kept = format!("references/{}.md", "a".repeat(1010));
    let omitted = format!("references/{}.md", "b".repeat(1011));
    let oversized = manifest_docs(
        0x0e1,
        &[(kept.clone(), "x".to_owned()), (omitted, "x".to_owned())],
    );
    let resources = manifest_docs(
        0x0f1,
        &(0..100)
            .map(|index| format!("a{index:02}"))
            .chain(["b00".to_owned()])
            .map(|path| (path, "x".to_owned()))
            .collect::<Vec<_>>(),
    );
    let references = manifest_docs(
        0x0f2,
        &(0..101)
            .map(|index| (format!("references/r{index:03}.md"), "x".to_owned()))
            .collect::<Vec<_>>(),
    );
    let mixed_full = manifest_page(&mixed, false);
    let resources_full = manifest_page(&resources, false);
    let references_brief = manifest_page(&references, true);
    let oversized_full = manifest_page(&oversized, false);
    let entries = |page: &Value| at(page, "/result/files/entries");
    let actual = vec![
        at(&mixed_full, "/result/files"),
        at(&manifest_page(&mixed, true), "/result/references"),
        at(&manifest_page(&directories, false), "/result/files/scripts"),
        json!({
            "entries": entries(&oversized_full),
            "total_files": at(&oversized_full, "/result/files/total_files"),
            "omitted": at(&oversized_full, "/result/files/omitted_oversized_path_count"),
            "warning": at(&oversized_full, "/result/files/warning"),
        }),
        json!({
            "count": entries(&resources_full).as_array().map_or(0, Vec::len),
            "last": at(&resources_full, "/result/files/entries/99/path"),
            "total_files": at(&resources_full, "/result/files/total_files"),
            "remaining_file_count": at(&resources_full, "/result/files/remaining_file_count"),
        }),
        json!({
            "count": at(&references_brief, "/result/references/entries")
                .as_array()
                .map_or(0, Vec::len),
            "remaining_count": at(&references_brief, "/result/references/remaining_count"),
            "next_after_path": at(&references_brief, "/result/references/next_after_path"),
        }),
    ];
    let mut per_directory = serde_json::Map::new();
    for index in 0..20 {
        per_directory.insert(format!("d{index:02}"), json!(1));
    }
    let expected = vec![
        // Python: _files.py:388-491 (licenses excluded; scripts summarised by the
        // segment after `scripts/`); get_skill.py:65-107
        json!({
            "entries": [
                {"path": "notes.md", "file_type": "resource", "size_bytes": 2},
                {"path": "references/g.md", "file_type": "reference", "size_bytes": 1},
            ],
            "total_files": 2,
            "remaining_file_count": 0,
            "scripts": {
                "total_files": 3,
                "total_bytes": 12,
                "per_top_level_dir": {"a": 2, "b.sh": 1},
                "remaining_directory_count": 0,
                "remaining_file_count": 0,
                "note": SCRIPTS_NOTE,
            },
            "omitted_oversized_path_count": 0,
            "overflow_note": format!(
                "Use get_skill_files(skill_id='{}') with path_prefix and after_path to discover omitted entries.",
                Uuid::from_u128(mixed_id)
            ),
        }),
        // Python: get_skill.py:175-189
        json!({
            "entries": [{"path": "references/g.md", "size_bytes": 1}],
            "remaining_count": 0,
            "next_after_path": null,
        }),
        // Python: _files.py:388-491 (`script_directory_page`: 20 by name)
        json!({
            "total_files": 21,
            "total_bytes": 21,
            "per_top_level_dir": per_directory,
            "remaining_directory_count": 1,
            "remaining_file_count": 1,
            "note": SCRIPTS_NOTE,
        }),
        // Python: _files.py:217-265, :388-491 (over 1024 UTF-8 bytes omitted);
        // get_skill.py:59-62
        json!({
            "entries": [{"path": kept, "file_type": "reference", "size_bytes": 1}],
            "total_files": 1,
            "omitted": 1,
            "warning": "1 legacy file path(s) exceeded 1024 UTF-8 bytes and were omitted",
        }),
        // Python: get_skill.py:35, :65-70 (100 entries; 5,754 bytes needs no trim)
        json!({"count": 100, "last": "a99", "total_files": 101, "remaining_file_count": 1}),
        // Python: get_skill.py:39, :175-189 (88 entries fit 4,000 bytes; 12 more
        // candidates plus the one entry past the 100-file snapshot)
        json!({"count": 88, "remaining_count": 13, "next_after_path": "references/r087.md"}),
    ];
    assert_eq!(actual, expected);
}
