use super::{exact_callee_query, prefix_callee_query};
use postgres::types::ToSql;

const FIXTURE: &str = "
    SET LOCAL plan_cache_mode = force_generic_plan;
    CREATE TEMP TABLE code_symbols (
        id bigint, project_id int, file_path text, file_content_hash text,
        name text, kind text, parent_symbol_id bigint
    ) ON COMMIT DROP;
    CREATE TEMP TABLE code_indexed_file_states (
        machine_id int, project_id int, file_path text, content_hash text,
        PRIMARY KEY (machine_id, project_id, file_path)
    ) ON COMMIT DROP;
    CREATE TEMP TABLE code_overlay_pins (
        machine_id int, overlay_project_id int, file_path text, source_project_id int,
        content_hash text, PRIMARY KEY (machine_id, overlay_project_id, file_path)
    ) ON COMMIT DROP;
    INSERT INTO code_symbols
    SELECT f*50+s, 1+f/2000, 'src/m'||f/100||'/f'||f||'.rs', 'hash'||f,
           'callee'||s, 'function', NULL
    FROM generate_series(0,3999) f CROSS JOIN generate_series(0,49) s;
    INSERT INTO code_overlay_pins
    SELECT 1, o, 'src/m'||f/100||'/f'||f||'.rs', 1+f/2000, 'hash'||f
    FROM generate_series(3,32) o CROSS JOIN generate_series(0,3999) f;
    INSERT INTO code_indexed_file_states
    SELECT 1, o, 'src/m'||f/100||'/f'||f||'.rs', 'edited'||f
    FROM generate_series(3,32) o CROSS JOIN generate_series(0,49) f;
    CREATE INDEX plan_symbols_file ON code_symbols (project_id, file_path);
    CREATE INDEX ON code_symbols (project_id);
    CREATE INDEX ON code_symbols (name);
    CREATE INDEX ON code_symbols (kind);
    CREATE INDEX ON code_symbols (parent_symbol_id);
    CREATE INDEX ON code_indexed_file_states (project_id, file_path, content_hash);
    ANALYZE code_symbols;
    ANALYZE code_indexed_file_states;
    ANALYZE code_overlay_pins;";

fn query_plan(sql: &str, params: &[&(dyn ToSql + Sync)]) -> String {
    let url = crate::test_env::postgres_test_database_url("overlay callee query plans");
    let mut conn = crate::db::connect_readwrite(&url).expect("connect isolated plan database");
    let mut tx = conn.transaction().expect("start isolated plan transaction");
    tx.batch_execute(FIXTURE)
        .expect("seed temporary callee tables");
    tx.query(&format!("EXPLAIN (COSTS OFF) {sql}"), params)
        .expect("explain production callee query")
        .into_iter()
        .map(|row| row.get::<_, String>(0))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
#[serial_test::serial(serial_db)]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
fn exact_callee_plan_limits_pins_before_symbol_lookup() {
    let slots: Vec<i64> = (0..500).collect();
    let paths: Vec<_> = slots
        .iter()
        .map(|f| format!("src/m{}/f{f}.rs", f / 100))
        .collect();
    let names: Vec<_> = slots.iter().map(|f| format!("callee{}", f % 50)).collect();
    let plan = query_plan(&exact_callee_query(), &[&1, &3, &slots, &paths, &names]);
    assert!(
        plan.lines()
            .zip(plan.lines().skip(1))
            .any(|(scan, condition)| {
                scan.contains("Index Scan using code_overlay_pins_pkey on code_overlay_pins ")
                    && condition.trim_start().starts_with("Index Cond:")
                    && condition.contains("file_path = req.file_path")
            }),
        "exact requests must bound visibility by path before reading inherited symbols:\n{plan}"
    );
    assert!(!plan.contains("Seq Scan on code_symbols"), "{plan}");
}

#[test]
#[serial_test::serial(serial_db)]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
fn prefix_callee_plan_probes_symbols_by_visible_file() {
    let slots: Vec<i64> = (0..500).collect();
    let paths: Vec<_> = slots.iter().map(|f| format!("src/m{}/%", f / 25)).collect();
    let names: Vec<_> = slots.iter().map(|f| format!("callee{}", f % 50)).collect();
    let kinds = ["function", "class", "type"];
    let plan = query_plan(
        &prefix_callee_query(),
        &[&1, &3, &slots, &paths, &names, &kinds.as_slice()],
    );
    let symbol_scans: Vec<_> = plan
        .lines()
        .zip(plan.lines().skip(1))
        .filter(|(scan, _)| scan.contains(" on code_symbols "))
        .collect();
    assert!(
        matches!(symbol_scans.as_slice(), [(scan, condition)] if
            scan.contains("Index Scan using plan_symbols_file on code_symbols ")
                && condition.trim_start().starts_with("Index Cond:")
                && condition.contains("project_id = f")
                && condition.contains("file_path = f")),
        "prefix requests must probe symbols by visible file:\n{plan}"
    );
}
