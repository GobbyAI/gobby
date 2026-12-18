//! Review-learning reads through the isolated Memory fixture.

use super::{PROJECT, context, database, execute, pool};
use gobby_core::{bootstrap::RouteBackend, route_family::RouteFamily};
use gobby_memory::{
    MEMORY, MemoryFamily,
    mcp::{
        review_context::recall_context_descriptor,
        review_files::recall_for_files_descriptor,
        review_record::record_lesson_descriptor,
        review_tools::{list_check_keys_descriptor, recall_by_class_descriptor},
    },
};
use serde_json::{Value, json};

const SUCCESS: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_list_check_keys_ok.json");
const INVALID_DOMAIN: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_list_check_keys_invalid_domain.json");
const DESCRIPTOR: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_schema_list_check_keys.json");
const FAULT_SEED: &str =
    include_str!("../../../tests/contracts/v3/seeds/memory_mcp_list_check_keys_internal_error.sql");
const RECALL_DESCRIPTOR: &str = include_str!(
    "../../../tests/contracts/v3/memory_mcp_schema_recall_review_lessons_by_class.json"
);
const FILES_DESCRIPTOR: &str = include_str!(
    "../../../tests/contracts/v3/memory_mcp_schema_recall_review_lessons_for_files.json"
);
const RECALL_SUCCESS: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_recall_review_lessons_by_class_ok.json");
const RECALL_NO_TYPES: &str = include_str!(
    "../../../tests/contracts/v3/memory_mcp_recall_review_lessons_by_class_no_types.json"
);
const RECALL_FAULT_SEED: &str = include_str!(
    "../../../tests/contracts/v3/seeds/memory_mcp_recall_review_lessons_by_class_internal_error.sql"
);
/// Synthetic rows with the answers Python's tool gave over them.
const RECALL_ORACLE: &str = include_str!("fixtures/mem4/recall_by_class.json");
const FILES_SUCCESS: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_recall_review_lessons_for_files_ok.json");
const FILES_FAULT_SEED: &str = include_str!(
    "../../../tests/contracts/v3/seeds/memory_mcp_recall_review_lessons_for_files_internal_error.sql"
);
/// Synthetic rows and file layout with the answers Python's tool gave over them.
const FILES_ORACLE: &str = include_str!("fixtures/mem4/recall_for_files.json");
const CONTEXT_SUCCESS: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_recall_review_context_ok.json");
const CONTEXT_NOT_OBJECT: &str = include_str!(
    "../../../tests/contracts/v3/memory_mcp_recall_review_context_finding_not_an_object.json"
);
const CONTEXT_FAULT: &str = include_str!(
    "../../../tests/contracts/v3/memory_mcp_recall_review_context_internal_error.json"
);
const CONTEXT_FAULT_SEED: &str = include_str!(
    "../../../tests/contracts/v3/seeds/memory_mcp_recall_review_context_internal_error.sql"
);
/// Synthetic rows with the answers Python's tool gave over them, recorded through a
/// stub search that answers only where pg_search's answer cannot depend on scores,
/// plus every search the stub answered.
const CONTEXT_ORACLE: &str = include_str!("fixtures/mem4/recall_review_context.json");
const CONTEXT_FOREIGN: &str = "00000000-0000-0000-0000-000000000b03";
const CONTEXT_DESCRIPTOR: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_schema_recall_review_context.json");

#[test]
fn recall_context_descriptor_matches_python() {
    let recording: Value = serde_json::from_str(CONTEXT_DESCRIPTOR).expect("recorded schema");
    let expected = &recording["response"]["result"]["structuredContent"]["tool"];
    let descriptor = recall_context_descriptor();
    assert_eq!(descriptor.name, expected["name"]);
    assert_eq!(descriptor.description, expected["description"]);
    assert_eq!(descriptor.input_schema, expected["inputSchema"]);
}

#[test]
fn list_check_keys_descriptor_matches_python() {
    let recording: Value = serde_json::from_str(DESCRIPTOR).expect("recorded schema");
    let expected = &recording["response"]["result"]["structuredContent"]["tool"];
    let descriptor = list_check_keys_descriptor();
    assert_eq!(descriptor.name, expected["name"]);
    assert_eq!(descriptor.description, expected["description"]);
    assert_eq!(descriptor.input_schema, expected["inputSchema"]);
}

#[tokio::test]
async fn list_check_keys_matches_python() {
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .expect("bind isolated review-learning fixture");
    let mut observations = Vec::new();

    for source in [SUCCESS, INVALID_DOMAIN] {
        let recording: Value = serde_json::from_str(source).expect("recorded Python case");
        let actual = family
            .read_tool_fixture(
                "list_check_keys",
                Some(PROJECT),
                recording["invocation"]["arguments"].clone(),
            )
            .await;
        // The REST gateway wraps successful tool fields under `result`.
        let mut expected = recording["response"].clone();
        let fields = expected.as_object_mut().expect("recorded response object");
        if let Some(result) = fields.remove("result") {
            fields.extend(result.as_object().expect("recorded result object").clone());
        }
        observations.push((actual, Some(expected)));
    }

    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES
                ('00000000-0000-0000-0000-000000000b01', 'foreign lesson fixture');
             INSERT INTO memories (id, project_id, memory_type, content, tags, created_at)
                SELECT md5('review-fixture-' || n)::uuid, '{PROJECT}', 'pattern', 'Review fixture',
                    jsonb_build_array('review-lesson', 'confirmed', 'lesson-domain:code',
                        'lesson-type:synthetic', 'category:some-category',
                        CASE WHEN n = 1 THEN 'check-key:alpha' ELSE 'check-key:zeta' END),
                    '2026-01-01'::timestamptz + n * interval '1 second'
                FROM generate_series(1, 101) AS n;
             INSERT INTO memories (id, project_id, memory_type, content, tags, is_global, deleted_at)
                SELECT md5('excluded-review-' || key)::uuid, owner, 'pattern', 'Excluded review',
                    jsonb_build_array('review-lesson', status, 'lesson-domain:code', 'lesson-type:' || lesson,
                        'category:' || category, 'check-key:' || key),
                    is_global, CASE WHEN hidden THEN now() END
                FROM (VALUES
                    ('foreign', '00000000-0000-0000-0000-000000000b01'::uuid,
                        'confirmed', 'synthetic', 'some-category', false, false),
                    ('global', '{PROJECT}'::uuid,
                        'confirmed', 'synthetic', 'some-category', true, false),
                    ('hidden', '{PROJECT}'::uuid,
                        'confirmed', 'synthetic', 'some-category', false, true),
                    ('stale', '{PROJECT}'::uuid,
                        'stale', 'synthetic', 'some-category', false, false),
                    ('other-category', '{PROJECT}'::uuid,
                        'confirmed', 'synthetic', 'other-category', false, false),
                    ('other-class', '{PROJECT}'::uuid,
                        'confirmed', 'other-class', 'some-category', false, false)
                ) AS excluded(key, owner, status, lesson, category, is_global, hidden);"
        ),
    )
    .await;

    let args = json!({
        "lesson_domain": "code",
        "lesson_type": "Synthetic\0",
        "category": "Some\0Category"
    });
    observations.push((
        family
            .read_tool_fixture("list_check_keys", Some(PROJECT), args.clone())
            .await,
        Some(json!({"success": true, "count": 2, "check_keys": ["alpha", "zeta"]})),
    ));

    const FAULT_PROJECT: &str = "87caa952-ebbc-5c65-bc79-c04c309479aa";
    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES ('{FAULT_PROJECT}', 'Recorded fault fixture');
             {FAULT_SEED}
             INSERT INTO memories (id, project_id, memory_type, content, tags) VALUES
                (md5('bounded-check-key')::uuid, '{PROJECT}', 'pattern', 'Bounded class fixture',
                 jsonb_build_array('review-lesson', 'confirmed', 'lesson-domain:plan',
                    'lesson-type:' || repeat('a', 27) || '-4280317440f1',
                    'check-key:bounded', 'check-key:ignored-second-tag'));"
        ),
    )
    .await;
    observations.push((
        family
            .read_tool_fixture(
                "list_check_keys",
                Some(PROJECT),
                json!({"lesson_domain": "plan", "lesson_type": format!("{}\0", "A".repeat(41))}),
            )
            .await,
        Some(json!({"success": true, "count": 1, "check_keys": ["bounded"]})),
    ));
    observations.push((
        family
            .read_tool_fixture(
                "list_check_keys",
                Some(FAULT_PROJECT),
                json!({"lesson_domain": "code", "lesson_type": "synthetic"}),
            )
            .await,
        Some(json!({"success": false, "error": "Internal server error"})),
    ));

    execute(
        &db,
        "ALTER TABLE memories RENAME TO review_fixture_fault_sentinel".to_owned(),
    )
    .await;
    let fault = family
        .read_tool_fixture("list_check_keys", Some(PROJECT), args)
        .await;
    observations.push((
        fault,
        Some(json!({"success": false, "error": "Internal server error"})),
    ));

    let differences: Vec<_> = observations
        .into_iter()
        .enumerate()
        .filter(|(_, (actual, expected))| actual != expected)
        .collect();
    assert!(
        differences.is_empty(),
        "check-key oracle mismatches: {differences:?}"
    );
}

#[test]
fn recall_by_class_descriptor_matches_python() {
    let recording: Value = serde_json::from_str(RECALL_DESCRIPTOR).expect("recorded schema");
    let expected = &recording["response"]["result"]["structuredContent"]["tool"];
    let descriptor = recall_by_class_descriptor();
    assert_eq!(descriptor.name, expected["name"]);
    assert_eq!(descriptor.description, expected["description"]);
    assert_eq!(descriptor.input_schema, expected["inputSchema"]);
}

#[test]
fn recall_for_files_descriptor_matches_python() {
    let recording: Value = serde_json::from_str(FILES_DESCRIPTOR).expect("recorded schema");
    let expected = &recording["response"]["result"]["structuredContent"]["tool"];
    let descriptor = recall_for_files_descriptor();
    assert_eq!(descriptor.name, expected["name"]);
    assert_eq!(descriptor.description, expected["description"]);
    assert_eq!(descriptor.input_schema, expected["inputSchema"]);
}

#[tokio::test]
async fn recall_review_lessons_by_class_matches_python() {
    const TOOL: &str = "recall_review_lessons_by_class";
    const FOREIGN: &str = "00000000-0000-0000-0000-000000000b01";
    const FAULT_PROJECT: &str = "eb85b07d-1c44-5dc4-bb56-4ef30aed3bb2";
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .expect("bind isolated review-learning fixture");
    let mut observations = Vec::new();

    for source in [RECALL_SUCCESS, RECALL_NO_TYPES] {
        let recording: Value = serde_json::from_str(source).expect("recorded Python case");
        let arguments = recording["invocation"]["arguments"].clone();
        let actual = family
            .read_tool_fixture(TOOL, Some(PROJECT), arguments)
            .await;
        // The REST gateway wraps successful tool fields under `result`.
        let mut expected = recording["response"].clone();
        let fields = expected.as_object_mut().expect("recorded response object");
        if let Some(result) = fields.remove("result") {
            fields.extend(result.as_object().expect("recorded result object").clone());
        }
        observations.push((recording["name"].clone(), actual, expected));
    }

    let oracle: Value = serde_json::from_str(RECALL_ORACLE).expect("recorded recall oracle");
    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES
                ('{FOREIGN}', 'foreign lesson fixture'),
                ('{FAULT_PROJECT}', 'Recorded fault fixture');
             INSERT INTO memories
                (id, project_id, memory_type, content, tags, is_global, deleted_at, created_at)
                SELECT id, CASE project WHEN 'PROJECT' THEN '{PROJECT}'::uuid ELSE '{FOREIGN}' END,
                    memory_type, content, tags, is_global, CASE WHEN hidden THEN now() END, created_at
                FROM jsonb_to_recordset($rows${}$rows$::jsonb) AS seeded(
                    id uuid, project text, memory_type text, content text, tags jsonb,
                    is_global boolean, hidden boolean, created_at timestamptz);
             INSERT INTO memories (id, project_id, memory_type, content, tags, created_at)
                SELECT ('00000000-0000-4000-8000-' || lpad(to_hex(4096 + n), 12, '0'))::uuid,
                    '{PROJECT}', 'pattern', E'- pattern_id: paged\\n- principle: Paged',
                    jsonb_build_array('review-lesson', 'confirmed', 'lesson-domain:code',
                        'lesson-type:paged', 'occurrence:' || n, 'pattern:paged'),
                    '2026-01-01T00:00:00Z'
                FROM generate_series(1, 101) AS n;
             {RECALL_FAULT_SEED}",
            oracle["rows"]
        ),
    )
    .await;

    for case in oracle["cases"].as_array().expect("recorded recall cases") {
        let actual = family
            .read_tool_fixture(TOOL, Some(PROJECT), case["arguments"].clone())
            .await;
        observations.push((case["name"].clone(), actual, case["expected"].clone()));
    }

    let paged = json!({"lesson_domain": "code", "lesson_types": ["paged"]});
    observations.push((
        json!("every page counts"),
        family
            .read_tool_fixture(TOOL, Some(PROJECT), paged.clone())
            .await,
        json!({
            "success": true,
            "count": 1,
            "lessons": [{
                "memory_id": "00000000-0000-4000-8000-000000001001",
                "pattern_id": "paged",
                "lesson_domain": "code",
                "lesson_type": "paged",
                "source_kind": "",
                "category": "",
                "check_key": "",
                "occurrence_count": 101,
                "principle": "Paged",
                "prevention": "",
                "do": "Paged",
                "avoid": ""
            }],
            "message": "<review-guidance>\n- matched lesson class [paged]\n  Do: Paged\n</review-guidance>"
        }),
    ));

    // Python's `repr` prints marks and variation selectors and escapes format characters.
    let quoted = json!({
        "lesson_domain": "code",
        "lesson_types": ["synthetic"],
        "source_kinds": ["e\u{301}\u{2764}\u{fe0f}\u{1f600}\u{a0}\u{e0001}"]
    });
    observations.push((
        json!("quoted source kind"),
        family.read_tool_fixture(TOOL, Some(PROJECT), quoted).await,
        json!({
            "success": false,
            "error": "unknown source kind: 'e\u{301}\u{2764}\u{fe0f}\u{1f600}\\xa0\\U000e0001'"
        }),
    ));

    let redacted = json!({"success": false, "error": "Internal server error"});
    let synthetic = json!({"lesson_domain": "code", "lesson_types": ["synthetic"]});
    observations.push((
        json!("unreadable timestamp"),
        family
            .read_tool_fixture(TOOL, Some(FAULT_PROJECT), synthetic)
            .await,
        redacted.clone(),
    ));
    execute(
        &db,
        "ALTER TABLE memories RENAME TO review_fixture_fault_sentinel".to_owned(),
    )
    .await;
    observations.push((
        json!("missing table"),
        family.read_tool_fixture(TOOL, Some(PROJECT), paged).await,
        redacted,
    ));

    let differences: Vec<_> = observations
        .into_iter()
        .filter(|(_, actual, expected)| actual.as_ref() != Some(expected))
        .collect();
    assert!(
        differences.is_empty(),
        "class recall oracle mismatches: {differences:?}"
    );
}

/// Builds the file layout the oracle was recorded over, outside every project checkout.
fn touched_file_layout() -> std::path::PathBuf {
    use std::{fs, os::unix::fs::symlink};
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    let root = std::env::temp_dir().join(format!("review-files-{}-{stamp}", std::process::id()));
    fs::create_dir_all(root.join("proj/.gobby")).expect("project marker folder");
    fs::create_dir_all(root.join("proj/src")).expect("project source folder");
    fs::create_dir_all(root.join("outside/src")).expect("outside folder");
    fs::write(root.join("proj/.gobby/project.json"), "{}").expect("project marker");
    symlink("proj", root.join("link")).expect("relative link");
    symlink("loop", root.join("proj/loop")).expect("self link");
    symlink(root.join("proj/src"), root.join("proj/abs")).expect("absolute link");
    symlink("..", root.join("proj/up")).expect("parent link");
    root
}

#[tokio::test]
async fn recall_review_lessons_for_files_matches_python() {
    const TOOL: &str = "recall_review_lessons_for_files";
    const FOREIGN: &str = "00000000-0000-0000-0000-000000000b02";
    const FAULT_PROJECT: &str = "1403990b-0245-5b98-9764-b786fdecda11";
    let root = touched_file_layout();
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .expect("bind isolated review-learning fixture");
    let mut observations = Vec::new();

    let recording: Value = serde_json::from_str(FILES_SUCCESS).expect("recorded Python case");
    let mut expected = recording["response"].clone();
    let fields = expected.as_object_mut().expect("recorded response object");
    if let Some(result) = fields.remove("result") {
        fields.extend(result.as_object().expect("recorded result object").clone());
    }
    observations.push((
        recording["name"].clone(),
        family
            .read_tool_fixture(
                TOOL,
                Some(PROJECT),
                recording["invocation"]["arguments"].clone(),
            )
            .await,
        expected,
    ));

    // The recorded paths name the layout root by a placeholder; its text needs no escaping.
    let root_text = root.to_str().expect("utf-8 temp root");
    assert!(
        root_text
            .chars()
            .all(|c| c.is_ascii_graphic() && c != '"' && c != '\\')
    );
    let oracle: Value = serde_json::from_str(&FILES_ORACLE.replace("@ROOT@", root_text))
        .expect("recorded files oracle");
    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES
                ('{FOREIGN}', 'foreign lesson fixture'),
                ('{FAULT_PROJECT}', 'Recorded fault fixture');
             INSERT INTO memories (id, project_id, memory_type, content, tags, is_global,
                    deleted_at, created_at, updated_at)
                SELECT id, CASE project WHEN 'PROJECT' THEN '{PROJECT}'::uuid ELSE '{FOREIGN}' END,
                    memory_type, content, tags, is_global, CASE WHEN hidden THEN now() END,
                    created_at, updated_at
                FROM jsonb_to_recordset($rows${}$rows$::jsonb) AS seeded(
                    id uuid, project text, memory_type text, content text, tags jsonb,
                    is_global boolean, hidden boolean, created_at timestamptz,
                    updated_at timestamptz);
             {FILES_FAULT_SEED}",
            oracle["rows"]
        ),
    )
    .await;

    for case in oracle["cases"].as_array().expect("recorded files cases") {
        let actual = family
            .read_tool_fixture(TOOL, Some(PROJECT), case["arguments"].clone())
            .await;
        let mut expected = case["expected"].clone();
        // Python lets a TypeError escape the tool; the port answers its text as a refusal.
        if expected.get("raises").is_some() {
            expected = json!({"success": false, "error": expected["error"]});
        }
        observations.push((case["name"].clone(), actual, expected));
    }

    let redacted = json!({"success": false, "error": "Internal server error"});
    let synthetic = json!({"file_paths": ["src/synthetic.py"]});
    observations.push((
        json!("unreadable timestamp"),
        family
            .read_tool_fixture(TOOL, Some(FAULT_PROJECT), synthetic.clone())
            .await,
        redacted.clone(),
    ));
    execute(
        &db,
        "ALTER TABLE memories RENAME TO review_files_fault_sentinel".to_owned(),
    )
    .await;
    observations.push((
        json!("missing table"),
        family
            .read_tool_fixture(TOOL, Some(PROJECT), synthetic)
            .await,
        redacted,
    ));
    std::fs::remove_dir_all(&root).expect("remove the file layout");

    let differences: Vec<_> = observations
        .into_iter()
        .filter(|(_, actual, expected)| actual.as_ref() != Some(expected))
        .collect();
    assert!(
        differences.is_empty(),
        "{} file recall oracle mismatches: {differences:?}",
        differences.len()
    );
}

/// Seeds the recorded rows; the records corpus row they include is already present.
async fn seed_context_rows(db: &super::RunDatabase, oracle: &Value) {
    execute(
        db,
        format!(
            "INSERT INTO projects (id, name) VALUES ('{CONTEXT_FOREIGN}', 'foreign context fixture');
             INSERT INTO memories (id, project_id, memory_type, content, tags, is_global,
                    deleted_at, created_at, updated_at)
                SELECT id, CASE project WHEN 'PROJECT' THEN '{PROJECT}'::uuid
                        ELSE '{CONTEXT_FOREIGN}' END,
                    memory_type, content, tags, is_global, CASE WHEN hidden THEN now() END,
                    created_at, updated_at
                FROM jsonb_to_recordset($rows${}$rows$::jsonb) AS seeded(
                    id uuid, project text, memory_type text, content text, tags jsonb,
                    is_global boolean, hidden boolean, created_at timestamptz,
                    updated_at timestamptz)
                WHERE NOT EXISTS (SELECT 1 FROM memories AS m WHERE m.id = seeded.id);",
            oracle["rows"]
        ),
    )
    .await;
}

/// The recording's stub must answer as pg_search does over the same rows: the same
/// candidates in the same order, before tag filters, for every search it answered.
#[tokio::test]
async fn recall_review_context_stub_matches_pg_search() {
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .expect("bind isolated review-learning fixture");
    let oracle: Value = serde_json::from_str(CONTEXT_ORACLE).expect("recorded context oracle");
    seed_context_rows(&db, &oracle).await;
    let global: std::collections::HashSet<&str> = oracle["rows"]
        .as_array()
        .expect("recorded rows")
        .iter()
        .filter(|row| row["is_global"] == true)
        .filter_map(|row| row["id"].as_str())
        .collect();

    let mut differences = Vec::new();
    let searches = oracle["searches"].as_array().expect("recorded searches");
    for search in searches {
        // Every recorded group holds at most 14 rows, so 20 returns all of them in order.
        let reply = family
            .read_tool_fixture(
                "search_memories",
                Some(PROJECT),
                json!({"query": search["query"], "limit": 20}),
            )
            .await
            .expect("search tool answers");
        let found: Vec<&str> = reply["memories"]
            .as_array()
            .expect("search memories")
            .iter()
            .filter_map(|memory| memory["id"].as_str())
            .filter(|id| search["include_global"] == true || !global.contains(id))
            .take(10)
            .collect();
        let expected: Vec<&str> = search["ids"]
            .as_array()
            .expect("recorded ids")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        if found != expected {
            differences.push((search["query"].clone(), found.join(","), expected.join(",")));
        }
    }
    assert!(!searches.is_empty());
    assert!(
        differences.is_empty(),
        "{} stub searches differ from pg_search: {differences:?}",
        differences.len()
    );
}

#[tokio::test]
async fn recall_review_context_matches_python() {
    const TOOL: &str = "recall_review_context";
    const CLEAN_PROJECT: &str = "00000000-0000-0000-0000-000000000c03";
    const FAULT_PROJECT: &str = "8d4e7d6f-e0b5-571e-a465-0c59c4cc1d4c";
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .expect("bind isolated review-learning fixture");
    let mut observations = Vec::new();
    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES
                ('{CLEAN_PROJECT}', 'empty context fixture'),
                ('{FAULT_PROJECT}', 'Recorded fault fixture');
             {CONTEXT_FAULT_SEED}"
        ),
    )
    .await;

    // The recorded cases ran in an empty project.
    for recorded in [CONTEXT_SUCCESS, CONTEXT_NOT_OBJECT] {
        let recording: Value = serde_json::from_str(recorded).expect("recorded Python case");
        let mut expected = recording["response"].clone();
        let fields = expected.as_object_mut().expect("recorded response object");
        if let Some(result) = fields.remove("result") {
            fields.extend(result.as_object().expect("recorded result object").clone());
        }
        observations.push((
            recording["name"].clone(),
            family
                .read_tool_fixture(
                    TOOL,
                    Some(CLEAN_PROJECT),
                    recording["invocation"]["arguments"].clone(),
                )
                .await,
            expected,
        ));
    }
    let redacted = json!({"success": false, "error": "Internal server error"});
    let fault: Value = serde_json::from_str(CONTEXT_FAULT).expect("recorded fault case");
    observations.push((
        fault["name"].clone(),
        family
            .read_tool_fixture(
                TOOL,
                Some(FAULT_PROJECT),
                fault["invocation"]["arguments"].clone(),
            )
            .await,
        redacted.clone(),
    ));

    let oracle: Value = serde_json::from_str(CONTEXT_ORACLE).expect("recorded context oracle");
    seed_context_rows(&db, &oracle).await;
    for case in oracle["cases"].as_array().expect("recorded context cases") {
        observations.push((
            case["name"].clone(),
            family
                .read_tool_fixture(TOOL, Some(PROJECT), case["arguments"].clone())
                .await,
            case["expected"].clone(),
        ));
    }

    execute(
        &db,
        "ALTER TABLE memories RENAME TO review_context_fault_sentinel".to_owned(),
    )
    .await;
    observations.push((
        json!("missing table"),
        family
            .read_tool_fixture(TOOL, Some(PROJECT), json!({"findings": ["mkstr"]}))
            .await,
        redacted,
    ));

    let differences: Vec<_> = observations
        .into_iter()
        .filter(|(_, actual, expected)| actual.as_ref() != Some(expected))
        .collect();
    assert!(
        differences.is_empty(),
        "{} context recall oracle mismatches: {differences:?}",
        differences.len()
    );
}

const RECORD_SUCCESS: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_record_review_lesson_ok.json");
const RECORD_INVALID_KIND: &str = include_str!(
    "../../../tests/contracts/v3/memory_mcp_record_review_lesson_invalid_source_kind.json"
);
const RECORD_FAULT: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_record_review_lesson_internal_error.json");
const RECORD_DESCRIPTOR: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_schema_record_review_lesson.json");
const RECORD_FAULT_SEED: &str = include_str!(
    "../../../tests/contracts/v3/seeds/memory_mcp_record_review_lesson_internal_error.sql"
);
/// Python's record_review_lesson over a stub memory manager: each case's reply, the
/// arguments of the memory it created and the advisory lock key it took.
const RECORD_ORACLE: &str = include_str!("fixtures/mem4/record_review_lesson.json");
const RECORD_USER: &str = "00000000-0000-4000-8000-00000000d0a1";
const RECORD_MACHINE: &str = "00000000-0000-4000-8000-00000000d0b1";
const RECORD_CLEAN_PROJECT: &str = "00000000-0000-4000-8000-00000000d0c1";
const RECORD_FAULT_PROJECT: &str = "e095e958-d98b-5d82-8248-7f1001cafbc2";

/// A session bearer whose verified claims name the project and the recorded session.
fn record_caller(project: &str, session: &str) -> gobby_core::mcp::ToolContext {
    gobby_core::mcp::ToolContext {
        session_id: Some(session.into()),
        project_id: Some(project.into()),
        caller: Some(gobby_core::mcp::ToolCaller::Session {
            session_id: session.into(),
            user_id: Some(RECORD_USER.into()),
            project_id: project.into(),
        }),
        ..gobby_core::mcp::ToolContext::default()
    }
}

/// The stored row's fields that Python passed to create_memory, by memory id.
async fn stored_lesson(db: &gobby_test_support::database::RunDatabase, id: &str) -> Value {
    let url = db.url().to_owned();
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut connection = gobby_core::postgres::connect_readwrite_without_grant(&url)
            .expect("open private test database");
        let row = connection
            .query_opt(
                "SELECT json_build_object(
                    'content', content, 'memory_type', memory_type,
                    'project_id', project_id::text, 'source_type', source_type,
                    'source_session_id', source_session_id::text, 'tags', tags,
                    'rationale', rationale, 'source_task_id', source_task_id::text,
                    'created_by_agent', created_by_agent, 'is_global', is_global)::text
                 FROM memories WHERE id::text = $1",
                &[&id],
            )
            .expect("read stored lesson");
        row.map_or(Value::Null, |row| {
            serde_json::from_str(&row.get::<_, String>(0)).expect("stored lesson json")
        })
    })
    .await
    .expect("read task")
}

async fn memory_count(db: &gobby_test_support::database::RunDatabase) -> i64 {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        let mut connection = gobby_core::postgres::connect_readwrite_without_grant(&url)
            .expect("open private test database");
        connection
            .query_one("SELECT count(*) FROM memories", &[])
            .expect("count memories")
            .get::<_, i64>(0)
    })
    .await
    .expect("count task")
}

/// Python's stored arguments, with create_memory's defaults for the ones it left out.
fn expected_lesson(row: &Value) -> Value {
    json!({
        "content": row["content"].as_str().expect("recorded content").trim(),
        "memory_type": row["memory_type"],
        "project_id": row["project_id"],
        "source_type": row["source_type"],
        "source_session_id": row["source_session_id"],
        "tags": row["tags"],
        "rationale": row["rationale"],
        "source_task_id": row["source_task_id"],
        "created_by_agent": row["created_by_agent"],
        "is_global": row["is_global"].as_bool().unwrap_or(false),
    })
}

/// SHA-256 as lowercase hex, through gobby-core's always-built helper.
fn sha256_hex(text: &str) -> String {
    gobby_core::api_key_format::hash(text)
}

#[tokio::test]
async fn record_review_lesson_matches_python() {
    const TOOL: &str = "record_review_lesson";
    let oracle: Value = serde_json::from_str(RECORD_ORACLE).expect("recorded record oracle");
    let project = oracle["project"].as_str().expect("recorded project");
    let session = oracle["session"].as_str().expect("recorded session");
    let task = oracle["task"].as_str().expect("recorded task");
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .expect("bind isolated review-learning fixture");
    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES
                ('{project}', 'record oracle'),
                ('{RECORD_CLEAN_PROJECT}', 'record contract'),
                ('{RECORD_FAULT_PROJECT}', 'record fault');
             INSERT INTO users (id, email, name, password_hash)
                VALUES ('{RECORD_USER}', 'lesson@example.test', 'lesson', 'lesson');
             INSERT INTO machines (id, hostname, owner_user_id)
                VALUES ('{RECORD_MACHINE}', 'lesson-host', '{RECORD_USER}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id)
                VALUES ('{session}', 'lesson-session', '{RECORD_MACHINE}', 'claude', '{project}');
             INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
                VALUES ('{task}', '{project}', 'Lesson provenance', 1, '{session}');
             {RECORD_FAULT_SEED}"
        ),
    )
    .await;
    let mut observations = Vec::new();

    // The recorded contract success derived its lesson id in an unrecorded project: every
    // other field must match and the id must name the lesson stored in this project.
    let recording: Value = serde_json::from_str(RECORD_SUCCESS).expect("recorded success");
    let actual = family
        .write_tool_fixture(
            TOOL,
            &record_caller(RECORD_CLEAN_PROJECT, session),
            recording["invocation"]["arguments"].clone(),
        )
        .await;
    let mut expected = json!({"success": true});
    let fields = expected.as_object_mut().expect("reply object");
    fields.extend(
        recording["response"]["result"]
            .as_object()
            .expect("recorded result")
            .clone(),
    );
    if let Some(id) = actual
        .as_ref()
        .and_then(|reply| reply["lesson_id"].as_str())
    {
        fields.insert("lesson_id".into(), json!(id));
        observations.push((
            json!("contract success stored"),
            Some(stored_lesson(&db, id).await["project_id"].clone()),
            json!(RECORD_CLEAN_PROJECT),
        ));
    }
    observations.push((recording["name"].clone(), actual, expected));

    let invalid: Value = serde_json::from_str(RECORD_INVALID_KIND).expect("recorded refusal");
    observations.push((
        invalid["name"].clone(),
        family
            .write_tool_fixture(
                TOOL,
                &record_caller(RECORD_CLEAN_PROJECT, session),
                invalid["invocation"]["arguments"].clone(),
            )
            .await,
        invalid["response"].clone(),
    ));
    let fault: Value = serde_json::from_str(RECORD_FAULT).expect("recorded fault");
    observations.push((
        fault["name"].clone(),
        family
            .write_tool_fixture(
                TOOL,
                &record_caller(RECORD_FAULT_PROJECT, session),
                fault["invocation"]["arguments"].clone(),
            )
            .await,
        json!({"success": false, "error": "Internal server error"}),
    ));

    // The oracle cases run in order: later ones repeat earlier occurrences.
    for case in oracle["cases"].as_array().expect("recorded cases") {
        let before = memory_count(&db).await;
        let actual = family
            .write_tool_fixture(
                TOOL,
                &record_caller(project, session),
                case["arguments"].clone(),
            )
            .await;
        let written = memory_count(&db).await - before;
        let mut expected = case["expected"].clone();
        let actual_id = actual
            .as_ref()
            .and_then(|reply| reply["lesson_id"].as_str())
            .map(str::to_owned);
        let wanted_rows = i64::from(case.get("row").is_some());
        observations.push((
            json!(format!("{} rows written", case["name"])),
            Some(json!(written)),
            json!(wanted_rows),
        ));
        if let Some(row) = case.get("row") {
            if let Some(id) = &actual_id {
                expected["lesson_id"] = json!(id);
                observations.push((
                    json!(format!("{} stored", case["name"])),
                    Some(stored_lesson(&db, id).await),
                    expected_lesson(row),
                ));
            }
        } else if expected.get("lesson_id").is_some() {
            // A duplicate answers the earlier lesson's id, which must carry this occurrence.
            let stored = match &actual_id {
                Some(id) => stored_lesson(&db, id).await,
                None => Value::Null,
            };
            let occurrence = format!(
                "occurrence:{}",
                &sha256_hex(expected["occurrence_key"].as_str().unwrap_or_default())[..12]
            );
            observations.push((
                json!(format!("{} names its occurrence", case["name"])),
                Some(json!(stored["tags"].as_array().is_some_and(|tags| {
                    tags.iter()
                        .any(|tag| tag.as_str() == Some(occurrence.as_str()))
                }))),
                json!(true),
            ));
            if let Some(id) = &actual_id {
                expected["lesson_id"] = json!(id);
            }
        }
        observations.push((case["name"].clone(), actual, expected));
    }

    let differences: Vec<_> = observations
        .into_iter()
        .filter(|(_, actual, expected)| actual.as_ref() != Some(expected))
        .collect();
    assert!(
        differences.is_empty(),
        "{} record oracle mismatches: {differences:?}",
        differences.len()
    );
}

/// A global row that already holds a lesson's exact content is left alone: the lesson is
/// written as a new row of the caller's project, where Python would merge into the global row.
#[tokio::test]
async fn record_review_lesson_never_merges_into_a_global_row() {
    const CALLER: &str = "00000000-0000-4000-8000-00000000d0e1";
    const GLOBAL: &str = "00000000-0000-4000-8000-00000000d0e2";
    let oracle: Value = serde_json::from_str(RECORD_ORACLE).expect("recorded record oracle");
    let case = &oracle["cases"][0];
    let content = case["row"]["content"]
        .as_str()
        .expect("recorded content")
        .trim();
    let db = database(false).await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .expect("bind isolated review-learning fixture");
    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES
                ('{RECORD_CLEAN_PROJECT}', 'record witness'),
                ('{RECORD_FAULT_PROJECT}', 'global owner');
             INSERT INTO users (id, email, name, password_hash)
                VALUES ('{RECORD_USER}', 'lesson@example.test', 'lesson', 'lesson');
             INSERT INTO machines (id, hostname, owner_user_id)
                VALUES ('{RECORD_MACHINE}', 'lesson-host', '{RECORD_USER}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id)
                VALUES ('{CALLER}', 'caller-session', '{RECORD_MACHINE}', 'claude',
                        '{RECORD_CLEAN_PROJECT}');
             INSERT INTO memories (id, project_id, is_global, memory_type, content, tags)
                VALUES ('{GLOBAL}', '{RECORD_FAULT_PROJECT}', TRUE, 'pattern',
                        $content${content}$content$, '[\"kept\"]');"
        ),
    )
    .await;
    let reply = family
        .write_tool_fixture(
            "record_review_lesson",
            &record_caller(RECORD_CLEAN_PROJECT, CALLER),
            case["arguments"].clone(),
        )
        .await
        .expect("record answers");
    let lesson = reply["lesson_id"].as_str().unwrap_or_default();
    let global = stored_lesson(&db, GLOBAL).await;
    assert_eq!(
        (
            reply["success"].clone(),
            lesson != GLOBAL,
            stored_lesson(&db, lesson).await["project_id"].clone(),
            global["tags"].clone(),
            memory_count(&db).await,
        ),
        (
            json!(true),
            true,
            json!(RECORD_CLEAN_PROJECT),
            json!(["kept"]),
            2
        ),
        "{reply}"
    );
}

#[test]
fn record_lesson_descriptor_matches_python() {
    let recording: Value = serde_json::from_str(RECORD_DESCRIPTOR).expect("recorded schema");
    let expected = &recording["response"]["result"]["structuredContent"]["tool"];
    let descriptor = record_lesson_descriptor();
    assert_eq!(descriptor.name, expected["name"]);
    assert_eq!(descriptor.description, expected["description"]);
    assert_eq!(descriptor.input_schema, expected["inputSchema"]);
}

/// An explicit session_id that names another live session of the caller's project is
/// refused before anything is derived or written: the caller's own session is the authority.
#[tokio::test]
async fn record_review_lesson_refuses_a_foreign_explicit_session() {
    const CALLER: &str = "00000000-0000-4000-8000-00000000d0d1";
    const OTHER: &str = "00000000-0000-4000-8000-00000000d0d2";
    let db = database(false).await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .expect("bind isolated review-learning fixture");
    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES ('{RECORD_CLEAN_PROJECT}', 'record witness');
             INSERT INTO users (id, email, name, password_hash)
                VALUES ('{RECORD_USER}', 'lesson@example.test', 'lesson', 'lesson');
             INSERT INTO machines (id, hostname, owner_user_id)
                VALUES ('{RECORD_MACHINE}', 'lesson-host', '{RECORD_USER}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id) VALUES
                ('{CALLER}', 'caller-session', '{RECORD_MACHINE}', 'claude', '{RECORD_CLEAN_PROJECT}'),
                ('{OTHER}', 'other-session', '{RECORD_MACHINE}', 'claude', '{RECORD_CLEAN_PROJECT}');"
        ),
    )
    .await;
    let arguments = json!({
        "source_kind": "review_comment",
        "source": "corpus",
        "source_review": "rev-foreign",
        "decision": "confirmed",
        "finding": {"title": "Null check", "principle": "Check for None first"},
        "evidence": {"commit": "abc123"},
        "session_id": OTHER,
    });
    let reply = family
        .write_tool_fixture(
            "record_review_lesson",
            &record_caller(RECORD_CLEAN_PROJECT, CALLER),
            arguments,
        )
        .await;
    assert_eq!(
        (reply, memory_count(&db).await),
        (
            Some(json!({
                "success": false,
                "error": "session_id does not name the calling session",
            })),
            0
        )
    );
}

#[test]
fn review_learning_read_fixture_preserves_default_backend() {
    assert!(matches!(
        RouteFamily::<()>::default_backend(&MEMORY),
        RouteBackend::Proxy
    ));
}
