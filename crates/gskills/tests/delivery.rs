use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_skills::delivery::{DeliveryDocument, DeliveryTool, deliver};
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
        metadata: Value::Null,
    }
}

fn no_tracking(_: &[String]) -> Result<(), DomainError> {
    Ok(())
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
        let page = deliver(documents, tool, &request, &mut track);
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
    let good = deliver(&docs, DeliveryTool::Entry, &request, |ids| {
        successful_calls.push(ids.to_vec());
        Ok(())
    });
    let mut failed_calls = Vec::new();
    let failed = deliver(&docs, DeliveryTool::Entry, &request, |ids| {
        failed_calls.push(ids.to_vec());
        Err(DomainError::new(
            DomainErrorClass::Unavailable,
            "tracking unavailable",
        ))
    });
    assert_tracking_failure_preserves_page(&good, &failed);
    assert_eq!(successful_calls, vec![vec!["alpha".to_owned()]]);
    assert_eq!(failed_calls, successful_calls);
}

#[test]
fn stateless_cursor_rejects_python_malformed_wrong_kind_and_stale_cases() {
    let actual = deliver(&[], DeliveryTool::Entry, &json!({"cursor":""}), no_tracking);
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
        no_tracking,
    );
    let cursor = next_cursor(&first).unwrap();
    let actual = deliver(
        &docs,
        DeliveryTool::Reference,
        &json!({"cursor":cursor}),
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
        no_tracking,
    );
    let reference = deliver(
        &docs,
        DeliveryTool::Reference,
        &json!({
            "name":"area/topic", "path":"references/guide.md", "brief":false
        }),
        no_tracking,
    );
    assert_nested_name_and_reference(&entry, &reference, "Nested guide.");
    let batch = deliver(
        &docs,
        DeliveryTool::Entry,
        &json!({"names":["area/topic:references/guide.md"]}),
        no_tracking,
    );
    assert_batch_stream(
        &[batch],
        &[("area/topic:references/guide.md", "Nested guide.")],
    );
}
