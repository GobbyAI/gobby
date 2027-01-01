use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_workflows::registry::{global_proxy_hook_state, set_global_proxy_hook_state};
use serde_json::json;
use uuid::Uuid;

mod support;
use support::{fixture_pool, fixture_runtime, migrated_database};

const HANDLER: &str = "fixture-managed-handler";
const PROJECT: Uuid = Uuid::from_u128(0x2770_9000_0000_4000_8000_0000_0000_0001);

async fn seed(pool: &Pool) -> Result<(), TransactionError> {
    let matching = json!({
        "event": "before_tool",
        "effects": [{"type": "proxy_hook", "handler": HANDLER}],
    })
    .to_string();
    let unrelated = json!({
        "event": "before_tool",
        "effects": [{"type": "proxy_hook", "handler": "fixture-other-handler"}],
    })
    .to_string();
    let rows = [
        ("fixture-global-on", "installed", None, true, &matching),
        ("fixture-global-off", "custom", None, false, &matching),
        (
            "fixture-project-on",
            "project",
            Some(PROJECT),
            true,
            &matching,
        ),
        ("fixture-unrelated", "installed", None, true, &unrelated),
    ];
    pool.transaction(None, async |txn| {
        txn.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'fixture-proxy-project')",
            &[&PROJECT],
        )
        .await?;
        for (index, (name, source, project, enabled, definition)) in rows.into_iter().enumerate() {
            let id = Uuid::from_u128(PROJECT.as_u128() + index as u128 + 1);
            txn.execute(
                "INSERT INTO rule_definitions (id, project_id, name, source, enabled, definition_json) \
                 VALUES ($1, $2, $3, $4, $5, $6::text::jsonb)",
                &[&id, &project, &name, &source, &enabled, definition],
            )
            .await?;
        }
        Ok(())
    })
    .await
}

async fn rule_states(pool: &Pool) -> Result<Vec<(String, bool, bool)>, TransactionError> {
    pool.transaction(None, async |txn| {
        let rows = txn
            .query(
                "SELECT name, enabled, enabled_pinned FROM rule_definitions \
                 WHERE name LIKE 'fixture-%' ORDER BY name",
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect())
    })
    .await
}

#[test]
fn global_proxy_toggle_updates_only_changed_matching_declarations() {
    let database = migrated_database().expect("disposable migrated database");
    let pool = fixture_pool(database.url());
    fixture_runtime().block_on(async {
        seed(&pool)
            .await
            .expect("seed global and project declarations");
        assert_eq!(
            global_proxy_hook_state(&pool, HANDLER).await.unwrap(),
            Some(true)
        );
        assert!(
            set_global_proxy_hook_state(&pool, HANDLER, false)
                .await
                .unwrap()
        );
        assert_eq!(
            global_proxy_hook_state(&pool, HANDLER).await.unwrap(),
            Some(false)
        );
        assert_eq!(
            rule_states(&pool).await.unwrap(),
            [
                ("fixture-global-off".to_owned(), false, false),
                ("fixture-global-on".to_owned(), false, true),
                ("fixture-project-on".to_owned(), true, false),
                ("fixture-unrelated".to_owned(), true, false),
            ]
        );
        assert!(
            set_global_proxy_hook_state(&pool, HANDLER, true)
                .await
                .unwrap()
        );
        assert_eq!(
            rule_states(&pool).await.unwrap(),
            [
                ("fixture-global-off".to_owned(), true, true),
                ("fixture-global-on".to_owned(), true, true),
                ("fixture-project-on".to_owned(), true, false),
                ("fixture-unrelated".to_owned(), true, false),
            ]
        );
    });
}

#[test]
fn missing_global_proxy_handler_is_distinct_from_disabled() {
    let database = migrated_database().expect("disposable migrated database");
    let pool = fixture_pool(database.url());
    fixture_runtime().block_on(async {
        assert_eq!(global_proxy_hook_state(&pool, HANDLER).await.unwrap(), None);
        assert!(
            !set_global_proxy_hook_state(&pool, HANDLER, false)
                .await
                .unwrap()
        );
    });
}

#[test]
fn a_failed_matching_rule_edit_rolls_back_the_group() {
    let database = migrated_database().expect("disposable migrated database");
    assert!(
        database.name().is_some(),
        "fault injection requires an owned test database"
    );
    let pool = fixture_pool(database.url());
    fixture_runtime().block_on(async {
        seed(&pool)
            .await
            .expect("seed global and project declarations");
        assert!(
            set_global_proxy_hook_state(&pool, HANDLER, true)
                .await
                .unwrap()
        );
        pool.transaction(None, async |txn| {
            // Use the fixture's login role only for DDL in this transaction.
            txn.execute("SET LOCAL ROLE NONE", &[]).await?;
            txn.execute("CREATE SEQUENCE fixture_first_proxy_update", &[])
                .await?;
            txn.execute(
                "GRANT USAGE, SELECT ON SEQUENCE fixture_first_proxy_update TO gobby_daemon_runtime",
                &[],
            )
            .await?;
            txn.execute(
                "CREATE FUNCTION observe_first_fixture_update() RETURNS trigger LANGUAGE plpgsql \
                 AS $$ BEGIN PERFORM nextval('fixture_first_proxy_update'); RETURN NEW; END; $$",
                &[],
            )
            .await?;
            txn.execute(
                "CREATE TRIGGER fixture_observe_first_update AFTER UPDATE ON rule_definitions \
                 FOR EACH ROW WHEN (OLD.name = 'fixture-global-on' AND OLD.enabled AND NOT NEW.enabled) \
                 EXECUTE FUNCTION observe_first_fixture_update()",
                &[],
            )
            .await?;
            txn.execute(
                "ALTER TABLE rule_definitions ADD CONSTRAINT fixture_refuse_disable \
                 CHECK (name <> 'fixture-global-off' OR enabled)",
                &[],
            )
            .await?;
            Ok::<_, TransactionError>(())
        })
        .await
        .expect("inject isolated validation failure on the second row");
        assert!(
            set_global_proxy_hook_state(&pool, HANDLER, false)
                .await
                .is_err()
        );
        // Sequence increments survive rollback, proving the first update reached its AFTER trigger.
        let earlier_update = pool
            .transaction(None, async |txn| {
                let row = txn
                    .query_one("SELECT is_called FROM fixture_first_proxy_update", &[])
                    .await?;
                Ok::<bool, TransactionError>(row.get(0))
            })
            .await
            .unwrap();
        assert!(earlier_update, "the first row must update before the second row refuses");
        assert_eq!(
            rule_states(&pool).await.unwrap(),
            [
                ("fixture-global-off".to_owned(), true, true),
                ("fixture-global-on".to_owned(), true, false),
                ("fixture-project-on".to_owned(), true, false),
                ("fixture-unrelated".to_owned(), true, false),
            ]
        );
    });
}
