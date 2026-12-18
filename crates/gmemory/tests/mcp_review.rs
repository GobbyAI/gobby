//! Review-learning reads through the isolated Memory fixture.

use super::{PROJECT, context, database, execute, pool};
use gobby_core::{bootstrap::RouteBackend, route_family::RouteFamily};
use gobby_memory::{
    MEMORY, MemoryFamily,
    mcp::{
        review_context::recall_context_descriptor,
        review_files::recall_for_files_descriptor,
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

#[test]
fn review_learning_read_fixture_preserves_default_backend() {
    assert!(matches!(
        RouteFamily::<()>::default_backend(&MEMORY),
        RouteBackend::Proxy
    ));
}
