use super::{exact_callee_query, member_callee_query, prefix_callee_query};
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

fn with_fixture<T>(check: impl FnOnce(&mut postgres::Transaction<'_>) -> T) -> T {
    let url = crate::test_env::postgres_test_database_url("overlay callee query plans");
    let mut conn = crate::db::connect_readwrite(&url).expect("connect isolated plan database");
    let mut tx = conn.transaction().expect("start isolated plan transaction");
    tx.batch_execute(FIXTURE)
        .expect("seed temporary callee tables");
    check(&mut tx)
}

fn query_plan(sql: &str, params: &[&(dyn ToSql + Sync)]) -> String {
    with_fixture(|tx| {
        tx.query(&format!("EXPLAIN (COSTS OFF) {sql}"), params)
            .expect("explain production callee query")
            .into_iter()
            .map(|row| row.get::<_, String>(0))
            .collect::<Vec<_>>()
            .join("\n")
    })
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
        prefix_callee_query(),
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

#[test]
#[serial_test::serial(serial_db)]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
fn callee_queries_preserve_pinned_and_shadowed_versions() {
    with_fixture(|tx| {
        tx.batch_execute(
            "
            INSERT INTO code_symbols VALUES
              (-1, 1, 'pkg_%#/provider.rs', 'pinned', 'target', 'function', NULL),
              (-2, 1, 'pkg_%#/provider.rs', 'current', 'target', 'function', NULL),
              (-3, 1, 'pkg_%#/shadow.rs', 'pinned', 'target', 'function', NULL),
              (-4, 3, 'pkg_%#/shadow.rs', 'inactive', 'target', 'function', NULL),
              (-5, 1, 'pkg_%#/remote.rs', 'remote', 'target', 'function', NULL),
              (-6, 1, 'pkg_AX#/neighbor.rs', 'neighbor', 'target', 'function', NULL),
              (-7, 3, 'pkg_%#/active.rs', 'active', 'target', 'function', NULL);
            INSERT INTO code_indexed_file_states VALUES
              (1, 3, 'pkg_%#/shadow.rs', 'tombstone'),
              (1, 3, 'pkg_%#/active.rs', 'active');
            INSERT INTO code_overlay_pins VALUES
              (1, 3, 'pkg_%#/provider.rs', 1, 'pinned'),
              (1, 3, 'pkg_%#/shadow.rs', 1, 'pinned'),
              (2, 3, 'pkg_%#/remote.rs', 1, 'remote'),
              (1, 4, 'pkg_%#/remote.rs', 1, 'remote'),
              (1, 3, 'pkg_AX#/neighbor.rs', 1, 'neighbor');
        ",
        )
        .expect("seed pinned, shadowed, and active file versions");

        let candidates = |rows: Vec<postgres::Row>| {
            let mut result: Vec<(i64, i64)> =
                rows.iter().map(|row| (row.get(0), row.get(1))).collect();
            result.sort_unstable();
            result
        };
        let exact = tx
            .query(
                &exact_callee_query(),
                &[
                    &1,
                    &3,
                    &[0_i64, 0, 1, 2, 3].as_slice(),
                    &[
                        "pkg_%#/provider.rs",
                        "pkg_%#/provider.rs",
                        "pkg_%#/shadow.rs",
                        "pkg_%#/remote.rs",
                        "pkg_%#/active.rs",
                    ]
                    .as_slice(),
                    &["target"; 5].as_slice(),
                ],
            )
            .expect("query exact candidates");
        assert_eq!(candidates(exact), [(0, -1), (3, -7)]);

        let prefix = super::like_prefix("pkg_%#");
        let prefix_rows = tx
            .query(
                prefix_callee_query(),
                &[
                    &1,
                    &3,
                    &[0_i64, 0, 1].as_slice(),
                    &[prefix.as_str(); 3].as_slice(),
                    &["target"; 3].as_slice(),
                    &["function", "class", "type"].as_slice(),
                ],
            )
            .expect("query prefix candidates");
        assert_eq!(
            candidates(prefix_rows),
            [(0, -7), (0, -1), (1, -7), (1, -1)]
        );
    });
}

#[test]
#[serial_test::serial(serial_db)]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
fn member_callee_queries_scope_qualified_probes_to_visible_files() {
    with_fixture(|tx| {
        tx.batch_execute(
            "
            ALTER TABLE code_symbols ADD COLUMN qualified_name text;
            INSERT INTO code_symbols
            SELECT 200000+f*8+s, 1+f/2000, 'src/m'||f/100||'/f'||f||'.rs', 'hash'||f,
                   'other'||s, 'method', NULL, 'Type'||f||'::other'||s
            FROM generate_series(0,3999) f CROSS JOIN generate_series(0,7) s;
            INSERT INTO code_symbols VALUES
              (-1, 1, 'pkg/provider.rs', 'current', 'target', 'method', -101, 'Type::target'),
              (-2, 1, 'pkg/provider.rs', 'pinned', 'target', 'method', -102, 'Type::target'),
              (-3, 1, 'pkg/shadow.rs', 'pinned', 'target', 'method', NULL, 'Type::target'),
              (-4, 3, 'pkg/shadow.rs', 'edited', 'target', 'method', NULL, 'Type::target'),
              (-5, 1, 'pkg/gone.rs', 'pinned', 'target', 'method', NULL, 'Type::target'),
              (-6, 1, 'pkg/remote.rs', 'remote', 'target', 'method', NULL, 'Type::target'),
              (-7, 3, 'pkg/overlay.rs', 'active', 'target', 'method', NULL, 'Type::target'),
              (-8, 1, 'pkg/provider.rs', 'current', 'target', 'method', NULL, 'Other::target'),
              (-9, 1, 'pkg/provider.rs', 'current', 'target', 'function', NULL, 'Type::target'),
              (-10, 1, 'pkg/provider.rs', 'current', 'different', 'method', NULL, 'Type::target');
            INSERT INTO code_indexed_file_states VALUES
              (1, 1, 'pkg/provider.rs', 'current'),
              (1, 1, 'pkg/shadow.rs', 'pinned'),
              (1, 1, 'pkg/gone.rs', 'pinned'),
              (1, 3, 'pkg/shadow.rs', 'edited'),
              (1, 3, 'pkg/gone.rs', 'tombstone'),
              (1, 3, 'pkg/overlay.rs', 'active');
            INSERT INTO code_overlay_pins VALUES
              (1, 3, 'pkg/provider.rs', 1, 'pinned'),
              (1, 3, 'pkg/shadow.rs', 1, 'pinned'),
              (1, 3, 'pkg/gone.rs', 1, 'pinned'),
              (2, 3, 'pkg/remote.rs', 1, 'remote'),
              (1, 4, 'pkg/remote.rs', 1, 'remote');
            CREATE INDEX plan_symbols_qualified ON code_symbols (qualified_name);
            ANALYZE code_symbols;
            ANALYZE code_indexed_file_states;
            ANALYZE code_overlay_pins;
            ",
        )
        .expect("seed primary and overlay member candidates");

        let sql = member_callee_query();
        let explain = format!("EXPLAIN (COSTS OFF) {sql}");
        let slots = [0_i64, 0, 1, 2, 3, 4];
        let paths = [
            "pkg/provider.rs",
            "pkg/provider.rs",
            "pkg/shadow.rs",
            "pkg/gone.rs",
            "pkg/overlay.rs",
            "pkg/remote.rs",
        ];
        let names = ["target"; 6];
        let qualified = ["Type::target"; 6];
        let mut plans = Vec::new();
        for plan_mode in ["force_custom_plan", "force_generic_plan"] {
            tx.query_one(
                "SELECT set_config('plan_cache_mode', $1, true)",
                &[&plan_mode],
            )
            .expect("set member plan mode");
            for (project_id, expected) in [
                (1, [(0, -1, Some(-101)), (1, -3, None), (2, -5, None)]),
                (3, [(0, -2, Some(-102)), (1, -4, None), (3, -7, None)]),
            ] {
                let params: &[&(dyn ToSql + Sync)] = &[
                    &1,
                    &project_id,
                    &slots.as_slice(),
                    &paths.as_slice(),
                    &names.as_slice(),
                    &qualified.as_slice(),
                ];
                let mut rows: Vec<(i64, i64, Option<i64>)> = tx
                    .query(sql, params)
                    .expect("query visible member candidates")
                    .into_iter()
                    .map(|row| (row.get("slot"), row.get("id"), row.get("parent_symbol_id")))
                    .collect();
                rows.sort_unstable();
                assert_eq!(rows, expected, "{plan_mode}, project {project_id}");
                let plan = tx
                    .query(&explain, params)
                    .expect("explain production member query")
                    .into_iter()
                    .map(|row| row.get::<_, String>(0))
                    .collect::<Vec<_>>()
                    .join("\n");
                plans.push((plan_mode, project_id, plan));
            }
        }

        for (plan_mode, project_id, plan) in plans {
            assert!(
                plan.lines()
                    .zip(plan.lines().skip(1))
                    .any(|(scan, condition)| {
                        scan.contains("Index Scan using plan_symbols_qualified on code_symbols ")
                            && condition.trim_start().starts_with("Index Cond:")
                            && condition.contains("qualified_name = visible.qualified_name")
                    }),
                "{plan_mode}, project {project_id} must probe symbols by visible qualified name:\n{plan}"
            );
        }
    });
}
