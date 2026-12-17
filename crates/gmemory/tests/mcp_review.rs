//! Review-learning reads through the isolated Memory fixture.

use super::{PROJECT, context, database, execute, pool};
use gobby_core::{bootstrap::RouteBackend, route_family::RouteFamily};
use gobby_memory::{MEMORY, MemoryFamily, mcp::review_tools::list_check_keys_descriptor};
use serde_json::{Value, json};

const SUCCESS: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_list_check_keys_ok.json");
const INVALID_DOMAIN: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_list_check_keys_invalid_domain.json");
const DESCRIPTOR: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_schema_list_check_keys.json");
const FAULT_SEED: &str =
    include_str!("../../../tests/contracts/v3/seeds/memory_mcp_list_check_keys_internal_error.sql");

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
fn review_learning_read_fixture_preserves_default_backend() {
    assert!(matches!(
        RouteFamily::<()>::default_backend(&MEMORY),
        RouteBackend::Proxy
    ));
}
