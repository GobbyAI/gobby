//! Direct memory-owner reads compared with the Python summary and retention contracts.

use gobby_memory::session_reads::{memories_created, summary_context};
use uuid::Uuid;

use super::{database, execute, pool};

const HOME: &str = "81000000-0000-4000-8000-000000000001";
const AWAY: &str = "81000000-0000-4000-8000-000000000002";
const USER: &str = "82000000-0000-4000-8000-000000000001";
const MACHINE: &str = "83000000-0000-4000-8000-000000000001";
const SESSION: &str = "84000000-0000-4000-8000-000000000001";
const EMPTY: &str = "84000000-0000-4000-8000-000000000002";

fn id(value: &str) -> Uuid {
    Uuid::parse_str(value).expect("synthetic fixture UUID")
}

async fn seed(db: &gobby_test_support::database::RunDatabase) {
    execute(db, format!(r#"
        INSERT INTO users (id, email, name, password_hash)
        VALUES ('{USER}', 'memory-reads@example.test', 'Synthetic', 'synthetic');
        INSERT INTO machines (id, hostname, owner_user_id)
        VALUES ('{MACHINE}', 'memory-reads', '{USER}');
        INSERT INTO projects (id, name) VALUES ('{HOME}', 'home'), ('{AWAY}', 'away');
        INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
        VALUES ('{SESSION}', '{SESSION}', '{MACHINE}', 'claude', '{HOME}', 1),
               ('{EMPTY}', '{EMPTY}', '{MACHINE}', 'claude', '{HOME}', 2);

        INSERT INTO memories (id, project_id, source_session_id, memory_type, content, tags, created_at)
        SELECT gen_random_uuid(), '{HOME}', '{SESSION}', 'fact', 'older-' || n,
               '[]'::jsonb, '2026-01-01T00:00:00Z'::timestamptz + n * interval '1 second'
        FROM generate_series(1, 20) AS n;
        UPDATE memories SET content = chr(31) || 'x' || chr(31), tags = NULL
        WHERE source_session_id = '{SESSION}' AND content = 'older-20';
        UPDATE memories SET content = repeat('é', 200), tags = '["quote\"tag"]'
        WHERE source_session_id = '{SESSION}' AND content = 'older-19';
        INSERT INTO memories (id, project_id, source_session_id, memory_type, content, tags, created_at, deleted_at)
        VALUES
            (gen_random_uuid(), '{HOME}', '{SESSION}', 'fact', repeat('é', 201), '[]', '2026-01-02T00:00:00Z', NULL),
            (gen_random_uuid(), '{AWAY}', '{SESSION}', 'fact', 'foreign', '[]', '2026-01-03T00:00:00Z', NULL),
            (gen_random_uuid(), '{HOME}', '{SESSION}', 'fact', '  deleted  ', '["alpha", "beta"]', '2026-01-04T00:00:00Z', '2026-01-05T00:00:00Z'),
            (gen_random_uuid(), '{HOME}', NULL, 'fact', 'no session', '[]', '2026-01-06T00:00:00Z', NULL);
    "#)).await;
}

#[tokio::test]
async fn summary_memory_snippets_match_python() {
    let db = database(false).await;
    seed(&db).await;
    let pool = pool(db.url());

    let mut lines = vec![
        "- [fact] deleted (tags: alpha, beta)".to_owned(),
        "- [fact] foreign".to_owned(),
        format!("- [fact] {}...", "é".repeat(197)),
        "- [fact] x".to_owned(),
        format!("- [fact] {} (tags: quote\"tag)", "é".repeat(200)),
    ];
    lines.extend((4..=18).rev().map(|n| format!("- [fact] older-{n}")));
    assert_eq!(summary_context(&pool, id(SESSION)).await, lines.join("\n"));
    assert_eq!(summary_context(&pool, id(EMPTY)).await, "");
    execute(
        &db,
        format!(
            r#"
        UPDATE memories SET tags = '[1]' WHERE source_session_id = '{SESSION}'
        AND content = 'older-4';
    "#
        ),
    )
    .await;
    assert_eq!(summary_context(&pool, id(SESSION)).await, "");
    execute(
        &db,
        format!(
            r#"
        UPDATE memories SET tags = '[1e400]' WHERE source_session_id = '{SESSION}'
        AND content = 'older-4';
    "#
        ),
    )
    .await;
    assert_eq!(summary_context(&pool, id(SESSION)).await, "");

    // Python only joins arrays; valid non-array JSON keeps its original text.
    execute(
        &db,
        format!(
            r#"
        UPDATE memories SET tags = '1e400' WHERE source_session_id = '{SESSION}'
        AND content = 'older-4';
    "#
        ),
    )
    .await;
    lines[19] = format!("- [fact] older-4 (tags: 1{})", "0".repeat(400));
    assert_eq!(summary_context(&pool, id(SESSION)).await, lines.join("\n"));
}

#[tokio::test]
async fn retained_memory_references_match_python() {
    let db = database(false).await;
    seed(&db).await;
    let pool = pool(db.url());

    for (session, project, expected) in [
        (SESSION, None, 23),
        (SESSION, Some(id(HOME)), 22),
        (SESSION, Some(id(AWAY)), 1),
        (EMPTY, None, 0),
    ] {
        assert_eq!(
            memories_created(&pool, id(session), project)
                .await
                .expect("count"),
            expected,
        );
    }
}
