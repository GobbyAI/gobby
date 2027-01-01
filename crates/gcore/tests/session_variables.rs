//! The native `unlocked_tools` append against Python's lock key and row delta.
//!
//! The lock-key vectors and every expected row are hard-coded from a one-off run
//! of the Python daemon's own `advisory_lock_keys` and
//! `SessionVariableManager.append_to_set_variable(preserve_order=True)` over the
//! same seed, so no Python runs at test time. Each
//! database case runs on its own run database of the isolated test hub, with the
//! schema applied. Fixture names are synthetic.

use std::future::Future;
use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{LockTarget, Pool, PoolSettings, Transaction, TransactionError};
use gobby_core::schema::SchemaRunner;
use gobby_core::session_variables::{
    SessionVariableError, SessionVariableMutation, SessionVariableTransfer, UNLOCKED_TOOLS,
    advisory_lock_keys, append_to_set_variable_in, append_unlocked_tool, merge_variables_in,
    mutate_in,
};
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

const USER: &str = "7c000000-0000-4000-8000-000000000001";
const MACHINE: &str = "7c000000-0000-4000-8000-000000000002";
const PROJECT: &str = "7a000000-0000-4000-8000-000000000001";
const OTHER_PROJECT: &str = "7a000000-0000-4000-8000-000000000002";
const ENTRY: &str = "fixture-alpha:first_tool";
/// A stored `updated_at` older than any write a case makes.
const SEEDED_AT: &str = "2001-01-01T00:00:00Z";

/// One `session_variable_defaults` row of the Python run's seed.
struct SeedDefault {
    name: &'static str,
    project: Option<&'static str>,
    enabled: bool,
    deleted: bool,
    /// jsonb text, or none for SQL NULL.
    value: Option<&'static str>,
}

/// A live, enabled, global default.
const fn global(name: &'static str, value: Option<&'static str>) -> SeedDefault {
    SeedDefault {
        name,
        project: None,
        enabled: true,
        deleted: false,
        value,
    }
}

/// The defaults seed of the Python run.
const DEFAULTS: &[SeedDefault] = &[
    global("fixture_scalar", Some("1")),
    global("fixture_object", Some(r#"{"k": [1, 2]}"#)),
    global("fixture_sql_null", None),
    global("fixture_json_null", Some("null")),
    global("fixture_shadow", Some(r#""global""#)),
    SeedDefault {
        project: Some(PROJECT),
        ..global("fixture_shadow", Some(r#""project""#))
    },
    SeedDefault {
        project: Some(PROJECT),
        ..global("fixture_project_only", Some("true"))
    },
    SeedDefault {
        project: Some(OTHER_PROJECT),
        ..global("fixture_other_project", Some("true"))
    },
    SeedDefault {
        enabled: false,
        ..global("fixture_disabled", Some("true"))
    },
    SeedDefault {
        deleted: true,
        ..global("fixture_deleted", Some("1"))
    },
    global("unlocked_tools", Some(r#"["fixture-seed:seed_tool"]"#)),
];

/// Every enabled, live default for the session's project, as Python writes them into the row.
fn materialized_defaults() -> serde_json::Map<String, Value> {
    let Value::Object(map) = json!({
        "fixture_json_null": null,
        "fixture_object": {"k": [1, 2]},
        "fixture_project_only": true,
        "fixture_scalar": 1,
        "fixture_shadow": "project",
        "fixture_sql_null": null,
    }) else {
        unreachable!("an object literal");
    };
    map
}

/// The materialized defaults plus `extra`, which wins on a shared key.
fn row_with(extra: Value) -> Value {
    let mut map = materialized_defaults();
    if let Value::Object(extra) = extra {
        map.extend(extra);
    }
    Value::Object(map)
}

/// A run database with the schema, one project's session parents and the defaults seed.
struct Hub {
    client: postgres::Client,
    run: RunDatabase,
    runtime: tokio::runtime::Runtime,
    next_session: u32,
}

fn hub() -> Option<Hub> {
    let url = database_url_for_tests().unwrap_or_else(|error| panic!("{error}"));
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let run = start_run_database(&guard).expect("start a run database");
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect to the run");
    SchemaRunner::new(&mut client, "public")
        .map(|runner| {
            runner.with_catalog_lock_wait(
                SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            )
        })
        .and_then(|mut runner| runner.apply())
        .expect("apply the schema");
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ('{USER}', 'fixture@example.test', 'fixture', 'fixture'); \
             INSERT INTO machines (id, hostname, owner_user_id) \
             VALUES ('{MACHINE}', 'fixture-host', '{USER}'); \
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture-project'), \
             ('{OTHER_PROJECT}', 'fixture-other-project');"
        ))
        .expect("seed the session parents");
    for (index, seed) in DEFAULTS.iter().enumerate() {
        let id = Uuid::parse_str(&format!("7d000000-0000-4000-8000-{index:012}")).unwrap();
        let project = seed
            .project
            .map(|project| Uuid::parse_str(project).unwrap());
        let source = if project.is_some() {
            "project"
        } else {
            "installed"
        };
        client
            .execute(
                "INSERT INTO session_variable_defaults \
                 (id, project_id, name, enabled, default_value, deleted_at, source) \
                 VALUES ($1, $2, $3, $4, $5::text::jsonb, \
                 CASE WHEN $6 THEN now() END, $7)",
                &[
                    &id,
                    &project,
                    &seed.name,
                    &seed.enabled,
                    &seed.value,
                    &seed.deleted,
                    &source,
                ],
            )
            .expect("seed a default");
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    Some(Hub {
        client,
        run,
        runtime,
        next_session: 0,
    })
}

impl Hub {
    /// A new session of the fixture project, with no variables row.
    fn session(&mut self) -> Uuid {
        self.next_session += 1;
        let id = Uuid::parse_str(&format!(
            "5e000000-0000-4000-8000-{:012}",
            self.next_session
        ))
        .unwrap();
        self.client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id) \
                 VALUES ($1, $2, $3, 'codex', $4)",
                &[
                    &id,
                    &format!("fixture-session-{}", self.next_session),
                    &Uuid::parse_str(MACHINE).unwrap(),
                    &Uuid::parse_str(PROJECT).unwrap(),
                ],
            )
            .expect("insert a session");
        id
    }

    /// A stored variables row: `payload` is jsonb text, or SQL NULL.
    fn seed(&mut self, session_id: Uuid, payload: Option<&str>) {
        self.client
            .execute(
                "INSERT INTO session_variables (session_id, variables, updated_at) \
                 VALUES ($1, $2::text::jsonb, $3::text::timestamptz)",
                &[&session_id, &payload, &SEEDED_AT],
            )
            .expect("seed a variables row");
    }

    fn pool(&self) -> Pool {
        Pool::build(
            self.run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-test-session-variables".to_string(),
                acquire_timeout: Duration::from_secs(10),
            },
        )
        .expect("build the pool")
    }

    fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    fn append(&self, session_id: Uuid, entry: &str) {
        let pool = self.pool();
        self.block_on(append_unlocked_tool(&pool, session_id, entry))
            .expect("the append commits");
    }

    /// `append_to_set_variable_in` in its own transaction.
    fn set_append(&self, session_id: Uuid, name: &str, values: &[&str], preserve_order: bool) {
        let pool = self.pool();
        let values: Vec<String> = values.iter().map(|value| value.to_string()).collect();
        self.block_on(pool.transaction(None, async |txn| {
            append_to_set_variable_in(txn, session_id, name, &values, preserve_order).await
        }))
        .expect("the set append commits");
    }

    /// `merge_variables_in` in its own transaction.
    fn merge(&self, session_id: Uuid, updates: Value) {
        let Value::Object(updates) = updates else {
            panic!("updates are an object");
        };
        let pool = self.pool();
        self.block_on(pool.transaction(None, async |txn| {
            merge_variables_in(txn, session_id, &updates).await
        }))
        .expect("the merge commits");
    }

    /// The variables a mutation of `keys` sees, without writing.
    fn scoped(&self, session_id: Uuid, keys: &[&str]) -> Value {
        let pool = self.pool();
        self.block_on(pool.transaction(None, async |txn| {
            mutate_in(txn, session_id, keys, false, |variables| {
                (Value::Object(variables.clone()), false)
            })
            .await
        }))
        .expect("the scoped read")
    }

    /// How many out-of-line blocks of `session_variables` one transaction reads.
    fn toast_blocks(&mut self, read: impl AsyncFnOnce(&Transaction<'_>)) -> i64 {
        let before = self.toast_blocks_so_far();
        let pool = self.pool();
        self.block_on(pool.transaction(None, async |txn| {
            read(txn).await;
            // The server reports this transaction's counters before it answers the commit.
            txn.query_one("SELECT pg_stat_force_next_flush()", &[])
                .await?;
            Ok::<_, TransactionError>(())
        }))
        .expect("the counted read commits");
        self.toast_blocks_so_far() - before
    }

    fn toast_blocks_so_far(&mut self) -> i64 {
        // This connection's own reads, the seed's included, are reported before the count.
        self.client
            .execute("SELECT pg_stat_force_next_flush()", &[])
            .expect("report this connection's counters");
        self.client
            .query_one(
                "SELECT toast_blks_read + toast_blks_hit FROM pg_statio_user_tables \
                 WHERE relid = 'session_variables'::regclass",
                &[],
            )
            .expect("read the block counters")
            .get(0)
    }

    /// The stored row as (variables, whether updated_at moved past the seed), or none.
    fn row(&mut self, session_id: Uuid) -> Option<(Value, bool)> {
        self.client
            .query_opt(
                "SELECT variables::text, updated_at > $2::text::timestamptz \
                 FROM session_variables WHERE session_id = $1",
                &[&session_id, &SEEDED_AT],
            )
            .expect("read the variables row")
            .map(|row| {
                let text: String = row.get(0);
                (
                    serde_json::from_str(&text).expect("stored JSON"),
                    row.get(1),
                )
            })
    }

    fn variables(&mut self, session_id: Uuid) -> Value {
        let row = self.row(session_id);
        assert!(
            row.is_some(),
            "the append must write a variables row, as Python's does"
        );
        let (variables, updated) = row.unwrap();
        assert!(
            updated,
            "the append must move updated_at, as Python's write does"
        );
        variables
    }
}

/// Once any session waits on exactly `key`'s advisory lock in this run database, how many do.
async fn waiters_on(holder: &tokio_postgres::Client, key: &str) -> i64 {
    let mut poll = tokio::time::interval(Duration::from_millis(20));
    loop {
        poll.tick().await;
        let waiting: i64 = holder
            .query_one(
                "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' \
                 AND NOT granted AND objsubid = 1 \
                 AND ((classid::bigint << 32) | objid::bigint) = hashtext($1)::bigint \
                 AND database = \
                 (SELECT oid FROM pg_database WHERE datname = current_database())",
                &[&key],
            )
            .await
            .expect("read pg_locks")
            .get(0);
        if waiting > 0 {
            return waiting;
        }
    }
}

#[test]
fn lock_key_is_pythons_session_variable_mutation_key() {
    // Python: advisory_lock_keys(SessionVariableMutation(session_id=...)) and its PRIORITY.
    let vectors = [
        (
            "5f0c1e2a-3b4d-4e6f-8a9b-0c1d2e3f4a5b",
            "session_variable:5f0c1e2a-3b4d-4e6f-8a9b-0c1d2e3f4a5b",
        ),
        (
            "00000000-0000-4000-8000-0000000000a1",
            "session_variable:00000000-0000-4000-8000-0000000000a1",
        ),
    ];
    for (session_id, key) in vectors {
        let lock = SessionVariableMutation {
            session_id: Uuid::parse_str(session_id).unwrap(),
        };
        assert_eq!(
            advisory_lock_keys(&lock),
            vec![key.to_string()],
            "{session_id}"
        );
        assert_eq!(lock.keys(), vec![key.to_string()], "{session_id}");
        assert_eq!(
            lock.priority(),
            950,
            "Python's SessionVariableMutation.PRIORITY"
        );
    }
    assert_eq!(UNLOCKED_TOOLS, "unlocked_tools");
}

#[test]
fn append_waits_for_pythons_lock_on_the_session() {
    let Some(mut hub) = hub() else { return };
    let session_id = hub.session();
    let pool = hub.pool();
    let url = hub.run.url().to_string();
    hub.block_on(async {
        let (holder, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
            .await
            .expect("connect the lock holder");
        tokio::spawn(connection);
        let key = format!("session_variable:{session_id}");
        holder
            .execute("SELECT pg_advisory_lock(hashtext($1))", &[&key])
            .await
            .expect("hold Python's lock");
        let mut append = tokio::spawn(async move {
            append_unlocked_tool(&pool, session_id, ENTRY)
                .await
                .map(|_| ())
        });
        let observed = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                _ = &mut append => None,
                waiting = waiters_on(&holder, &key) => Some(waiting),
            }
        })
        .await
        .expect("within 10 s the append either ends or waits on the lock");
        assert_eq!(
            observed,
            Some(1),
            "the append finished while Python's SessionVariableMutation lock was held"
        );
        holder
            .execute("SELECT pg_advisory_unlock(hashtext($1))", &[&key])
            .await
            .expect("release Python's lock");
        tokio::time::timeout(Duration::from_secs(10), append)
            .await
            .expect("the append ends once the lock is free")
            .expect("the append task")
            .expect("the append commits");
    });
    assert_eq!(
        hub.variables(session_id),
        row_with(json!({UNLOCKED_TOOLS: ["fixture-seed:seed_tool", ENTRY]}))
    );
}

#[test]
fn new_row_takes_every_enabled_default_then_the_entry() {
    let Some(mut hub) = hub() else { return };
    let session_id = hub.session();
    hub.append(session_id, ENTRY);
    // Python NEW_ROW: the unlocked_tools default seeds the list before the append.
    assert_eq!(
        hub.variables(session_id),
        row_with(json!({UNLOCKED_TOOLS: ["fixture-seed:seed_tool", ENTRY]}))
    );
}

#[test]
fn existing_row_keeps_its_keys_and_gains_the_missing_defaults() {
    let Some(mut hub) = hub() else { return };
    let session_id = hub.session();
    hub.seed(
        session_id,
        Some(r#"{"fixture_other": {"kept": [1, "x"]}, "fixture_shadow": "stored"}"#),
    );
    hub.append(session_id, ENTRY);
    // Python EXISTING: every default the row lacks is written; stored keys win.
    assert_eq!(
        hub.variables(session_id),
        row_with(json!({
            "fixture_other": {"kept": [1, "x"]},
            "fixture_shadow": "stored",
            UNLOCKED_TOOLS: ["fixture-seed:seed_tool", ENTRY],
        }))
    );
}

#[test]
fn duplicate_append_keeps_one_entry_and_drops_non_strings() {
    let Some(mut hub) = hub() else { return };
    let session_id = hub.session();
    hub.seed(
        session_id,
        Some(r#"{"unlocked_tools": ["b:x", "a:y", "b:x", 7, null]}"#),
    );
    hub.append(session_id, "a:y");
    // Python STORED_DUPLICATES_THEN_DUP_APPEND.
    assert_eq!(
        hub.variables(session_id),
        row_with(json!({UNLOCKED_TOOLS: ["b:x", "a:y"]}))
    );
    hub.append(session_id, "c:z");
    hub.append(session_id, "b:x");
    // Python THEN_C_THEN_B.
    assert_eq!(
        hub.variables(session_id),
        row_with(json!({UNLOCKED_TOOLS: ["b:x", "a:y", "c:z"]}))
    );
}

#[test]
fn appends_keep_first_seen_order() {
    let Some(mut hub) = hub() else { return };
    let session_id = hub.session();
    for entry in ["zeta:last", "alpha:first", "mid:middle", "alpha:first"] {
        hub.append(session_id, entry);
    }
    // Python ORDER: first-seen order, never sorted.
    assert_eq!(
        hub.variables(session_id),
        row_with(json!({
            UNLOCKED_TOOLS: ["fixture-seed:seed_tool", "zeta:last", "alpha:first", "mid:middle"],
        }))
    );
}

#[test]
fn stored_scalar_and_non_object_roots_are_replaced() {
    let Some(mut hub) = hub() else { return };
    // Python ROOT_LIST, ROOT_JSON_NULL, ROOT_SQL_NULL, ROOT_STRING: the root reads as {}.
    for payload in [Some("[1]"), Some("null"), None, Some(r#""x""#)] {
        let session_id = hub.session();
        hub.seed(session_id, payload);
        hub.append(session_id, ENTRY);
        assert_eq!(
            hub.variables(session_id),
            row_with(json!({UNLOCKED_TOOLS: ["fixture-seed:seed_tool", ENTRY]})),
            "root {payload:?}"
        );
    }
    // Python STORED_SCALAR: a stored non-list is discarded, and the default does not apply.
    let session_id = hub.session();
    hub.seed(
        session_id,
        Some(r#"{"unlocked_tools": "fixture-alpha:first_tool"}"#),
    );
    hub.append(session_id, ENTRY);
    assert_eq!(
        hub.variables(session_id),
        row_with(json!({UNLOCKED_TOOLS: [ENTRY]}))
    );
}

#[test]
fn active_task_without_history_gains_pythons_selection_entry() {
    let Some(mut hub) = hub() else { return };
    let session_id = hub.session();
    hub.seed(session_id, Some(r#"{"active_task_id": "fixture-task"}"#));
    hub.append(session_id, ENTRY);
    let variables = hub.variables(session_id);
    let epoch = variables["task_selection_history"][0]["epoch"]
        .as_str()
        .map(str::to_string);
    // Python ACTIVE_TASK_NO_HISTORY: record_task_selection adds one entry stamped
    // with the write's own now, isoformat with +00:00.
    assert_eq!(
        variables,
        row_with(json!({
            "active_task_id": "fixture-task",
            "task_selection_history": [{"task_id": "fixture-task", "epoch": epoch}],
            UNLOCKED_TOOLS: ["fixture-seed:seed_tool", ENTRY],
        }))
    );
    let epoch = epoch.expect("a string epoch");
    assert!(
        epoch.ends_with("+00:00"),
        "Python's isoformat offset: {epoch}"
    );
    let same_instant: bool = hub
        .client
        .query_one(
            "SELECT $2::text::timestamptz = updated_at FROM session_variables \
             WHERE session_id = $1",
            &[&session_id, &epoch],
        )
        .expect("compare the epoch")
        .get(0);
    assert!(
        same_instant,
        "the epoch is the write's updated_at, as Python's now is"
    );

    // Python ACTIVE_TASK_WITH_HISTORY: a present history is kept unchanged.
    let session_id = hub.session();
    hub.seed(
        session_id,
        Some(
            r#"{"active_task_id": "fixture-task",
                "task_selection_history": [{"task_id": "fixture-task", "epoch": "e0"}]}"#,
        ),
    );
    hub.append(session_id, ENTRY);
    assert_eq!(
        hub.variables(session_id),
        row_with(json!({
            "active_task_id": "fixture-task",
            "task_selection_history": [{"task_id": "fixture-task", "epoch": "e0"}],
            UNLOCKED_TOOLS: ["fixture-seed:seed_tool", ENTRY],
        }))
    );
}

#[test]
fn append_for_an_unknown_session_fails_and_writes_nothing() {
    let Some(mut hub) = hub() else { return };
    let unknown = Uuid::parse_str("5e000000-0000-4000-8000-0000000009ff").unwrap();
    let pool = hub.pool();
    let outcome = hub.block_on(append_unlocked_tool(&pool, unknown, ENTRY));
    // Python's INSERT fails the sessions foreign key and raises.
    assert!(
        outcome.is_err(),
        "an append for a session with no sessions row must fail, as Python's does"
    );
    assert_eq!(hub.row(unknown), None);
}

#[test]
fn mutation_of_an_undeclared_key_is_refused_and_writes_nothing() {
    let Some(mut hub) = hub() else { return };
    let pool = hub.pool();
    for stored in [None, Some(r#"{"declared": "before"}"#)] {
        let session_id = hub.session();
        if stored.is_some() {
            hub.seed(session_id, stored);
        }
        let before = hub.row(session_id);
        let outcome = hub.block_on(pool.transaction(None, async |txn| {
            mutate_in(txn, session_id, &["declared"], false, |variables| {
                variables.insert("declared".to_string(), json!("after"));
                variables.insert("undeclared".to_string(), json!(true));
                ((), true)
            })
            .await
        }));
        assert!(
            matches!(&outcome, Err(SessionVariableError::Undeclared(keys)) if keys == &["undeclared"]),
            "{outcome:?}"
        );
        assert_eq!(hub.row(session_id), before);
    }
}

// The cases below pin `append_to_set_variable` (state_manager.py:829-872, with
// `_normalize_string_list` at :110-114) and the plain path of `merge_variables`
// (:540-574), both through `_mutate_variables` (:340-389). Expected rows follow those lines.

#[test]
fn set_append_sorts_and_dedupes_string_entries() {
    let Some(mut hub) = hub() else { return };
    let session_id = hub.session();
    hub.seed(session_id, Some(r#"{"fixture_tags": ["b", 3, "a", "b"]}"#));
    hub.set_append(session_id, "fixture_tags", &["c", "a"], false);
    // sorted(set(normalized) | set(values)); apply_defaults writes every missing default,
    // in or out of scope, unlocked_tools among them (state_manager.py:381-389).
    assert_eq!(
        hub.variables(session_id),
        row_with(json!({
            "fixture_tags": ["a", "b", "c"],
            UNLOCKED_TOOLS: ["fixture-seed:seed_tool"],
        }))
    );
}

#[test]
fn set_append_ordered_keeps_first_seen_order() {
    let Some(mut hub) = hub() else { return };
    let session_id = hub.session();
    hub.seed(
        session_id,
        Some(r#"{"fixture_tags": ["b", "a", "b", null]}"#),
    );
    hub.set_append(session_id, "fixture_tags", &["c", "a", "d", "c"], true);
    // dict.fromkeys(normalized), then each unseen value in order; every missing default is
    // written too, unlocked_tools among them (state_manager.py:381-389).
    assert_eq!(
        hub.variables(session_id),
        row_with(json!({
            "fixture_tags": ["b", "a", "c", "d"],
            UNLOCKED_TOOLS: ["fixture-seed:seed_tool"],
        }))
    );
}

#[test]
fn set_append_first_write_takes_defaults_and_replaces_a_scalar() {
    let Some(mut hub) = hub() else { return };
    // No row: the name's default list seeds the set, which is then sorted.
    let session_id = hub.session();
    hub.set_append(
        session_id,
        UNLOCKED_TOOLS,
        &["zeta:last", "alpha:first"],
        false,
    );
    assert_eq!(
        hub.variables(session_id),
        row_with(json!({
            UNLOCKED_TOOLS: ["alpha:first", "fixture-seed:seed_tool", "zeta:last"],
        }))
    );
    // A stored scalar normalizes to no entries, and the stored key keeps the default out.
    let session_id = hub.session();
    hub.seed(
        session_id,
        Some(r#"{"unlocked_tools": "fixture-alpha:first_tool"}"#),
    );
    hub.set_append(session_id, UNLOCKED_TOOLS, &["b:x", "a:y"], false);
    assert_eq!(
        hub.variables(session_id),
        row_with(json!({UNLOCKED_TOOLS: ["a:y", "b:x"]}))
    );
}

#[test]
fn merge_updates_only_the_given_keys_without_defaults() {
    let Some(mut hub) = hub() else { return };
    let session_id = hub.session();
    hub.seed(
        session_id,
        Some(r#"{"fixture_kept": [1, "x"], "fixture_shadow": "stored"}"#),
    );
    hub.merge(
        session_id,
        json!({"fixture_shadow": "merged", "fixture_new": null}),
    );
    // apply_defaults is false: no default is written, other stored keys stay, null is kept.
    assert_eq!(
        hub.variables(session_id),
        json!({"fixture_kept": [1, "x"], "fixture_shadow": "merged", "fixture_new": null})
    );
    // No row: the insert holds the updates alone.
    let session_id = hub.session();
    hub.merge(session_id, json!({"fixture_new": "value"}));
    assert_eq!(hub.variables(session_id), json!({"fixture_new": "value"}));
}

#[test]
fn merge_of_active_task_id_records_pythons_selection_entry() {
    let Some(mut hub) = hub() else { return };
    let session_id = hub.session();
    hub.merge(session_id, json!({"active_task_id": "fixture-task"}));
    let variables = hub.variables(session_id);
    let epoch = variables["task_selection_history"][0]["epoch"]
        .as_str()
        .map(str::to_string);
    // record_task_selection adds one entry stamped with the write's own now.
    assert_eq!(
        variables,
        json!({
            "active_task_id": "fixture-task",
            "task_selection_history": [{"task_id": "fixture-task", "epoch": epoch}],
        })
    );
    let epoch = epoch.expect("a string epoch");
    assert!(
        epoch.ends_with("+00:00"),
        "Python's isoformat offset: {epoch}"
    );
}

#[test]
fn set_append_and_merge_with_nothing_write_nothing() {
    let Some(mut hub) = hub() else { return };
    let session_id = hub.session();
    hub.seed(session_id, Some(r#"{"fixture_tags": ["b"]}"#));
    let before = hub.row(session_id);
    // Python returns before its transaction when values or updates are empty.
    hub.set_append(session_id, "fixture_tags", &[], false);
    hub.merge(session_id, json!({}));
    assert_eq!(hub.row(session_id), before);
    let unseeded = hub.session();
    hub.set_append(unseeded, "fixture_tags", &[], true);
    hub.merge(unseeded, json!({}));
    assert_eq!(hub.row(unseeded), None);
}

#[test]
fn a_scoped_read_gives_the_stored_keys_of_an_object_root_only() {
    let Some(mut hub) = hub() else { return };
    let shared_maps = include_str!("../../gworkflows/tests/fixtures/shared_checkout_maps.json");
    let object = r#"{"fixture_text": "x", "fixture_null": null, "fixture_outside": 1}"#;
    // Python's projection reads the same. An array root that holds a requested name and a
    // string root equal to one have no keys.
    for (row, expected) in [
        (
            Some(Some(object)),
            json!({"fixture_text": "x", "fixture_null": null}),
        ),
        (
            Some(Some(shared_maps)),
            serde_json::from_str(shared_maps).expect("the shared fixture is JSON"),
        ),
        (Some(Some("{}")), json!({})),
        (Some(Some(r#"["fixture_text"]"#)), json!({})),
        (Some(Some(r#""fixture_text""#)), json!({})),
        (Some(Some("null")), json!({})),
        (Some(None), json!({})),
        (None, json!({})),
    ] {
        let session_id = hub.session();
        if let Some(payload) = row {
            hub.seed(session_id, payload);
        }
        let stored: Value = serde_json::from_str(shared_maps).unwrap();
        let mut keys = vec!["fixture_text", "fixture_null", "fixture_missing"];
        keys.extend(stored.as_object().unwrap().keys().map(String::as_str));
        assert_eq!(hub.scoped(session_id, &keys), expected, "row {row:?}");
    }
}

#[test]
fn a_scoped_read_unpacks_the_stored_state_once() {
    let Some(mut hub) = hub() else { return };
    let session_id = hub.session();
    let names: Vec<String> = (0..12).map(|index| format!("fixture_{index}")).collect();
    let mut state: serde_json::Map<String, Value> =
        names.iter().map(|name| (name.clone(), json!(1))).collect();
    // Text that does not compress, so the state is stored out of line in many blocks.
    let noise: String = (0..20_000).map(|_| Uuid::new_v4().to_string()).collect();
    state.insert("fixture_noise".to_string(), json!(noise));
    hub.seed(session_id, Some(&Value::Object(state).to_string()));

    let whole = hub.toast_blocks(async |txn| {
        txn.query_one(
            "SELECT length(variables::text) FROM session_variables WHERE session_id = $1",
            &[&session_id],
        )
        .await
        .expect("read the whole state");
    });
    assert!(
        whole > 50,
        "the state is stored out of line: {whole} blocks"
    );
    for count in [1, names.len()] {
        let keys: Vec<&str> = names[..count].iter().map(String::as_str).collect();
        let scoped = hub.toast_blocks(async |txn| {
            let read = mutate_in(txn, session_id, &keys, false, |variables| {
                (variables.len(), false)
            })
            .await
            .expect("the scoped read");
            assert_eq!(read, count);
        });
        assert_eq!(scoped, whole, "blocks for {count} keys");
    }
}

// The cases below pin `SessionVariableTransfer` (protocol.py:292-301), its keys
// (`advisory_lock_keys`, postgres_pool.py:858-863), the cover a held transfer gives a
// `SessionVariableMutation` (:520-524, any held lock), and the order refusal every other
// equal-priority request gets (`_acquire_lock`, :931-939).

/// Session ids of the Python-computed key vectors.
const TRANSFER_A: &str = "5f0c1e2a-3b4d-4e6f-8a9b-0c1d2e3f4a5b";
const TRANSFER_B: &str = "00000000-0000-4000-8000-0000000000a1";
const TRANSFER_C: &str = "ffffffff-0000-4000-8000-00000000000c";
const TRANSFER_D: &str = "a0000000-0000-4000-8000-000000000001";
const TRANSFER_E: &str = "9fffffff-ffff-4fff-bfff-ffffffffffff";

fn transfer(session_ids: &[&str]) -> SessionVariableTransfer {
    SessionVariableTransfer::new(session_ids.iter().map(|id| Uuid::parse_str(id).unwrap()))
}

fn mutation(session_id: &str) -> SessionVariableMutation {
    SessionVariableMutation {
        session_id: Uuid::parse_str(session_id).unwrap(),
    }
}

/// A synthetic lock above the session variable locks.
struct HigherLock;

impl LockTarget for HigherLock {
    fn priority(&self) -> i32 {
        960
    }

    fn keys(&self) -> Vec<String> {
        vec!["fixture_higher_lock".to_string()]
    }
}

impl Hub {
    /// `inner` requested inside a transaction opened with `outer`.
    fn nested(
        &self,
        outer: &dyn LockTarget,
        inner: &dyn LockTarget,
    ) -> Result<(), TransactionError> {
        let pool = self.pool();
        self.block_on(pool.transaction(Some(outer), async |txn| txn.acquire_lock(inner).await))
    }
}

/// Python's `LockAcquisitionOrderError` for a second lock at the transfer's priority.
fn assert_refused_in_order(outcome: Result<(), TransactionError>) {
    assert!(
        matches!(
            outcome,
            Err(TransactionError::LockOrder {
                held: 950,
                requested: 950
            })
        ),
        "{outcome:?}"
    );
}

#[test]
fn transfer_lock_keys_are_pythons() {
    // Python: SessionVariableTransfer(session_ids=...).session_ids, advisory_lock_keys and PRIORITY.
    let vectors: [(&[&str], &[&str]); 5] = [
        (&[TRANSFER_A], &[TRANSFER_A]),
        (&[TRANSFER_A, TRANSFER_B], &[TRANSFER_B, TRANSFER_A]),
        (
            &[TRANSFER_B, TRANSFER_A, TRANSFER_A],
            &[TRANSFER_B, TRANSFER_A],
        ),
        (
            &[TRANSFER_C, TRANSFER_A, TRANSFER_B],
            &[TRANSFER_B, TRANSFER_A, TRANSFER_C],
        ),
        (&[TRANSFER_D, TRANSFER_E], &[TRANSFER_E, TRANSFER_D]),
    ];
    for (input, sorted) in vectors {
        let lock = transfer(input);
        let ids: Vec<Uuid> = sorted
            .iter()
            .map(|id| Uuid::parse_str(id).unwrap())
            .collect();
        let keys: Vec<String> = sorted
            .iter()
            .map(|id| format!("session_variable:{id}"))
            .collect();
        assert_eq!(lock.session_ids(), ids.as_slice(), "{input:?}");
        assert_eq!(lock.keys(), keys, "{input:?}");
        assert_eq!(
            lock.priority(),
            950,
            "Python's SessionVariableTransfer.PRIORITY"
        );
        assert!(lock.covers_member_keys(), "{input:?}");
    }
    // Equal transfers compare equal, so a nested request for the same rows is the held one.
    assert_eq!(
        transfer(&[TRANSFER_A, TRANSFER_B]),
        transfer(&[TRANSFER_B, TRANSFER_A, TRANSFER_A])
    );
    assert!(!mutation(TRANSFER_A).covers_member_keys());
}

#[test]
fn mutation_inside_a_held_transfer_is_covered() {
    let Some(mut hub) = hub() else { return };
    let (first, second) = (hub.session(), hub.session());
    let pool = hub.pool();
    let lock = SessionVariableTransfer::new([second, first]);
    let committed: Result<(), SessionVariableError> =
        hub.block_on(pool.transaction(Some(&lock), async |txn| {
            // An equal transfer, as the additional-lock call sites take it, is the held one.
            txn.acquire_lock(&SessionVariableTransfer::new([first, second, first]))
                .await?;
            append_to_set_variable_in(txn, first, "fixture_tags", &["a".to_string()], false)
                .await?;
            let Value::Object(updates) = json!({"fixture_second": 2}) else {
                unreachable!("an object literal");
            };
            merge_variables_in(txn, second, &updates).await?;
            // Python scans every held lock, so the cover outlasts a later, higher lock.
            txn.acquire_lock(&HigherLock).await?;
            mutate_in(txn, second, &["fixture_more"], false, |variables| {
                variables.insert("fixture_more".to_string(), json!(1));
                ((), true)
            })
            .await
        }));
    committed.expect("each covered mutation is a no-op lock, so the transaction commits");
    assert_eq!(
        hub.variables(first),
        row_with(json!({
            "fixture_tags": ["a"],
            UNLOCKED_TOOLS: ["fixture-seed:seed_tool"],
        }))
    );
    assert_eq!(
        hub.variables(second),
        json!({"fixture_second": 2, "fixture_more": 1})
    );
}

#[test]
fn transfer_waits_for_pythons_session_variable_lock() {
    let Some(mut hub) = hub() else { return };
    let (first, second) = (hub.session(), hub.session());
    let pool = hub.pool();
    let url = hub.run.url().to_string();
    hub.block_on(async {
        let (holder, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
            .await
            .expect("connect the lock holder");
        tokio::spawn(connection);
        // The transfer takes the first key, then waits on the second.
        let key = format!("session_variable:{second}");
        holder
            .execute("SELECT pg_advisory_lock(hashtext($1))", &[&key])
            .await
            .expect("hold Python's lock");
        let mut held = tokio::spawn(async move {
            let lock = SessionVariableTransfer::new([first, second]);
            let Value::Object(updates) = json!({"fixture_moved": true}) else {
                unreachable!("an object literal");
            };
            pool.transaction(Some(&lock), async |txn| {
                merge_variables_in(txn, first, &updates).await
            })
            .await
        });
        let observed = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                _ = &mut held => None,
                waiting = waiters_on(&holder, &key) => Some(waiting),
            }
        })
        .await
        .expect("within 10 s the transfer either ends or waits on the lock");
        assert_eq!(
            observed,
            Some(1),
            "the transfer finished while Python's SessionVariableMutation lock was held"
        );
        holder
            .execute("SELECT pg_advisory_unlock(hashtext($1))", &[&key])
            .await
            .expect("release Python's lock");
        tokio::time::timeout(Duration::from_secs(10), held)
            .await
            .expect("the transfer ends once the lock is free")
            .expect("the transfer task")
            .expect("the transfer commits");
    });
    assert_eq!(hub.variables(first), json!({"fixture_moved": true}));
}

#[test]
fn mutation_of_an_unlisted_session_inside_a_transfer_is_refused() {
    let Some(hub) = hub() else { return };
    assert_refused_in_order(
        hub.nested(&transfer(&[TRANSFER_A, TRANSFER_B]), &mutation(TRANSFER_C)),
    );
}

#[test]
fn transfer_of_a_subset_under_a_transfer_is_refused() {
    let Some(hub) = hub() else { return };
    assert_refused_in_order(hub.nested(
        &transfer(&[TRANSFER_A, TRANSFER_B, TRANSFER_C]),
        &transfer(&[TRANSFER_A, TRANSFER_B]),
    ));
}

#[test]
fn one_session_transfer_under_a_transfer_is_refused() {
    let Some(hub) = hub() else { return };
    // Only a SessionVariableMutation is covered; a transfer of one listed session is not.
    assert_refused_in_order(hub.nested(
        &transfer(&[TRANSFER_A, TRANSFER_B]),
        &transfer(&[TRANSFER_A]),
    ));
}

#[test]
fn transfer_under_its_sessions_mutation_is_refused() {
    let Some(hub) = hub() else { return };
    // The two dataclasses never compare equal, though their keys match.
    assert_refused_in_order(hub.nested(&mutation(TRANSFER_A), &transfer(&[TRANSFER_A])));
}
