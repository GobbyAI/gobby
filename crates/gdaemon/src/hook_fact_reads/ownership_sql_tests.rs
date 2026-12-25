use std::time::Instant;

use anyhow::Result;
use serde_json::json;
use tokio_postgres::types::ToSql;

use super::*;
use crate::hook_fact_reads::tests::checkout_database;

const LEGACY_LIVE_OWNERS: &str = "
    SELECT s.id, s.seq_num, s.project_id, p.name,
           (SELECT jsonb_object_agg(d.name, d.default_value ORDER BY d.project_id IS NOT NULL)
            FROM session_variable_defaults AS d
            WHERE d.deleted_at IS NULL AND d.enabled
              AND (d.project_id IS NULL OR d.project_id = s.project_id)
              AND d.name = ANY($4)) AS defaults,
           (SELECT jsonb_object_agg(key, value)
            FROM jsonb_each(CASE WHEN jsonb_typeof(v.variables) = 'object'
                 THEN v.variables ELSE '{}'::jsonb END)
            WHERE key = ANY($4)) AS variables
    FROM sessions AS s
    LEFT JOIN projects AS p ON p.id = s.project_id
    LEFT JOIN session_variables AS v ON v.session_id = s.id
    WHERE s.status = ANY($1) AND s.machine_id = $2
      AND s.id IS DISTINCT FROM $3::uuid
    ORDER BY s.seq_num";

const PROJECT: Uuid = Uuid::from_u128(101);
const MACHINE: Uuid = Uuid::from_u128(201);
const SESSION: Uuid = Uuid::from_u128(301);
const NO_SESSION: Option<Uuid> = None;

type OwnerRow = (
    Uuid,
    Option<i32>,
    Option<Uuid>,
    Option<String>,
    Option<Value>,
    Option<Value>,
);

fn owner_rows(rows: &[Row]) -> Vec<OwnerRow> {
    rows.iter()
        .map(|row| {
            (
                row.get(0),
                row.get(1),
                row.get(2),
                row.get(3),
                row.get(4),
                row.get(5),
            )
        })
        .collect()
}

#[tokio::test]
async fn live_owners_sql_preserves_projected_rows() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let client = pool.get().await?;
    client.batch_execute(r#"
        INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
        SELECT ('00000000-0000-0000-0000-' || lpad(to_hex(id), 12, '0'))::uuid,
               'owner-parity-' || id,
               ('00000000-0000-0000-0000-' || CASE WHEN id = 307 THEN '0000000000ca' ELSE '0000000000c9' END)::uuid,
               'codex',
               ('00000000-0000-0000-0000-' || CASE WHEN id % 2 = 0 THEN '000000000066' ELSE '000000000065' END)::uuid,
               id - 300,
               CASE WHEN id = 308 THEN 'completed' ELSE (ARRAY['idle','paused','waiting','active'])[id % 4 + 1] END
        FROM generate_series(302, 310) AS s(id);
        INSERT INTO session_variables (session_id, variables) VALUES
          ('00000000-0000-0000-0000-00000000012e', '{"session_dirty_files":null,"ignored":"extra"}'),
          ('00000000-0000-0000-0000-00000000012f', '{"ignored":"only"}'),
          ('00000000-0000-0000-0000-000000000130', '["session_dirty_files"]'),
          ('00000000-0000-0000-0000-000000000131', '"scalar"'),
          ('00000000-0000-0000-0000-000000000132', 'null'),
          ('00000000-0000-0000-0000-000000000135', NULL);
        INSERT INTO session_variable_defaults (id, project_id, name, default_value, enabled, deleted_at) VALUES
          (gen_random_uuid(), NULL, 'session_dirty_files', '["global.txt"]', true, NULL),
          (gen_random_uuid(), '00000000-0000-0000-0000-000000000066', 'session_dirty_files', '["project.txt"]', true, NULL),
          (gen_random_uuid(), NULL, 'task_selection_history', '[]', true, NULL),
          (gen_random_uuid(), '00000000-0000-0000-0000-000000000065', 'task_selection_history', NULL, true, NULL),
          (gen_random_uuid(), '00000000-0000-0000-0000-000000000066', 'session_dirty_file_checkouts', '{}', true, NULL),
          (gen_random_uuid(), NULL, 'claimed_tasks', '{}', false, NULL),
          (gen_random_uuid(), NULL, 'task_edited_file_checkouts', '{}', true, now()),
          (gen_random_uuid(), NULL, 'ignored', 'true', true, NULL);
    "#).await?;
    let all_keys = json!(
        OWNER_KEYS
            .into_iter()
            .map(|key| (key, key))
            .collect::<BTreeMap<_, _>>()
    );
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&Uuid::from_u128(310), &all_keys],
        )
        .await?;

    let statuses = TERMINAL_OWNER_STATUSES.as_slice();
    let owner_keys = OWNER_KEYS.as_slice();
    let project_only_keys = &["session_dirty_file_checkouts"] as &[&str];
    let no_default_keys = &["task_edited_checkout_times"] as &[&str];
    let empty_keys = &[] as &[&str];
    for (excluded, keys) in [
        (Some(SESSION), owner_keys),
        (NO_SESSION, owner_keys),
        (Some(SESSION), project_only_keys),
        (Some(SESSION), no_default_keys),
        (Some(SESSION), empty_keys),
    ] {
        let params: &[&(dyn ToSql + Sync)] = &[&statuses, &MACHINE, &excluded, &keys];
        let old = owner_rows(&client.query(LEGACY_LIVE_OWNERS, params).await?);
        let new = owner_rows(&client.query(LIVE_OWNERS, params).await?);
        assert_eq!(old, new, "excluded {excluded:?}, keys {keys:?}");
        let expected_seq: &[i32] = if excluded.is_some() {
            &[2, 3, 4, 5, 6, 9, 10]
        } else {
            &[1, 2, 3, 4, 5, 6, 9, 10]
        };
        assert_eq!(
            new.iter().filter_map(|row| row.1).collect::<Vec<_>>(),
            expected_seq
        );
        if keys == owner_keys && excluded.is_some() {
            assert_eq!(
                new[0].4,
                Some(
                    json!({"session_dirty_files": ["project.txt"], "task_selection_history": [], "session_dirty_file_checkouts": {}})
                )
            );
            assert_eq!(new[0].5, Some(json!({"session_dirty_files": null})));
            assert_eq!(
                new[1].4,
                Some(
                    json!({"session_dirty_files": ["global.txt"], "task_selection_history": null})
                )
            );
            assert!(new[1..6].iter().all(|row| row.5.is_none()));
            assert_eq!(new[6].5.as_ref(), Some(&all_keys));
        } else if keys == project_only_keys {
            assert_eq!(new[0].4, Some(json!({"session_dirty_file_checkouts": {}})));
            assert!(new[1].4.is_none());
        } else if keys != owner_keys {
            assert!(new.iter().all(|row| row.4.is_none()));
            assert!(new[..6].iter().all(|row| row.5.is_none()));
        }
    }
    Ok(())
}

#[tokio::test]
async fn live_owners_sql_production_size_timing() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let client = pool.get().await?;
    client
        .execute(
            "
        INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
        SELECT gen_random_uuid(), 'owner-size-' || n, $1, 'codex', $2, n + 1,
               CASE WHEN n <= 37 THEN 'idle' WHEN n <= 47 THEN 'waiting'
                    WHEN n <= 52 THEN 'active' WHEN n <= 17778 THEN 'expired' ELSE 'deleted' END
        FROM generate_series(1, 21774) AS seed(n)",
            &[&MACHINE, &PROJECT],
        )
        .await?;
    client.execute("
        INSERT INTO session_variable_defaults (id, name, default_value)
        SELECT gen_random_uuid(), name, '{}'::jsonb
        FROM (SELECT unnest($1::text[]) AS name UNION ALL
              SELECT 'fixture-other-default-' || n FROM generate_series(1, 35) AS seed(n)) AS names",
        &[&OWNER_KEYS.as_slice()]).await?;
    // A deterministic mix of variable and repeated text gives TOAST payloads while
    // preserving the observed text sizes of the large keys, including the two retained ones.
    client.batch_execute("
        WITH fixture_payload AS MATERIALIZED (
            SELECT string_agg(md5(n::text) || repeat('fixture/path/', 8), '' ORDER BY n) AS value
            FROM generate_series(1, 101000) AS seed(n)
        ), large_keys(name, bytes, array_value) AS (VALUES
             ('task_edited_checkout_hashes', 13717890, false),
             ('task_edited_checkout_times', 12195347, false),
             ('task_live_edit_starts', 12193495, false),
             ('task_edited_file_times', 12190449, false),
             ('task_edited_file_checkouts_history', 10452447, false),
             ('session_edited_files', 10451976, true)
        ), values_by_key AS (
            SELECT name, CASE WHEN array_value THEN jsonb_build_array(left(value, bytes - 4))
                              ELSE jsonb_build_object('fixture', left(value, bytes - 15)) END AS value
            FROM large_keys CROSS JOIN fixture_payload
        ), large AS (
            SELECT jsonb_object_agg(name, value) AS variables FROM values_by_key
        ), seeded AS (
            SELECT variables || jsonb_build_object('fixture_other', '') AS variables FROM large
        )
        INSERT INTO session_variables (session_id, variables)
        SELECT s.id, CASE WHEN s.seq_num = 2
                    THEN seeded.variables || jsonb_build_object('fixture_other',
                         left(repeat(value, 9), 113082508 - octet_length(seeded.variables::text)))
                    ELSE jsonb_build_object('fixture_other', left(value,
                         299245 - 21 + (s.seq_num < 38)::int)) END
        FROM sessions AS s CROSS JOIN fixture_payload CROSS JOIN seeded
        WHERE s.seq_num BETWEEN 2 AND 53;
        ANALYZE sessions;
        ANALYZE session_variables;
        ANALYZE session_variable_defaults;
    ").await?;
    let sizes = client
        .query_one(
            "
        SELECT count(*), max(octet_length(variables::text)), sum(octet_length(variables::text)),
               sum(pg_column_size(variables)), max(pg_column_size(variables)),
               max(octet_length((variables -> 'task_edited_checkout_times')::text)),
               max(octet_length((variables -> 'task_live_edit_starts')::text))
        FROM session_variables",
            &[],
        )
        .await?;
    println!(
        "seed: rows={} max_text={} total_text={} total_stored={} max_stored={} retained_times={} retained_starts={}",
        sizes.get::<_, i64>(0),
        sizes.get::<_, i32>(1),
        sizes.get::<_, i64>(2),
        sizes.get::<_, i64>(3),
        sizes.get::<_, i32>(4),
        sizes.get::<_, i32>(5),
        sizes.get::<_, i32>(6)
    );
    assert_eq!(sizes.get::<_, i64>(0), 52);
    assert_eq!(sizes.get::<_, i32>(1), 113_082_508);
    assert_eq!(sizes.get::<_, i32>(5), 12_195_347);
    assert_eq!(sizes.get::<_, i32>(6), 12_193_495);

    // Keep the same TOAST payloads for the control. This isolates the cost of
    // extracting, aggregating and returning the two large values.
    let small_keys: Vec<_> = OWNER_KEYS
        .into_iter()
        .filter(|key| !matches!(*key, "task_edited_checkout_times" | "task_live_edit_starts"))
        .collect();
    for (label, sql, keys) in [
        ("legacy", LEGACY_LIVE_OWNERS, OWNER_KEYS.as_slice()),
        ("current", LIVE_OWNERS, OWNER_KEYS.as_slice()),
        (
            "same seed, small keys only",
            LIVE_OWNERS,
            small_keys.as_slice(),
        ),
    ] {
        let params: &[&(dyn ToSql + Sync)] = &[
            &TERMINAL_OWNER_STATUSES.as_slice(),
            &MACHINE,
            &SESSION,
            &keys,
        ];
        println!("{label} plain EXPLAIN:");
        for row in client.query(&format!("EXPLAIN {sql}"), params).await? {
            println!("{}", row.get::<_, String>(0));
        }
        let statement = client.prepare(sql).await?;
        for sample in 1..=3 {
            let started = Instant::now();
            let rows = client.query(&statement, params).await?;
            let elapsed = started.elapsed();
            assert_eq!(rows.len(), 52);
            println!(
                "{label} sample {sample}: {:.3} ms",
                elapsed.as_secs_f64() * 1000.0
            );
        }
    }
    Ok(())
}
