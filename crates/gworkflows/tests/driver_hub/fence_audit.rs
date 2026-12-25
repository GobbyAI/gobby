//! RED 5163 F16 and the audit part of F5: the suppression audit and the block audit write
//! through the pool's write fence, so neither lands once another lifetime owns the hub. The
//! fenced rows FAIL at RED, where both write on a plain checkout; the unchanged-epoch row guards.

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use gobby_workflows::engine::native_driver::{BlockAuditRow, DriverStore, HubDriverStore};
use uuid::Uuid;

use super::step_state_fixtures::seed_step_fixture;
use super::support::{fixture_pool, fixture_runtime, migrated_database};

const TOKEN: &str = "fenceaudit000001";

/// Seeds the session and the deployment at epoch 1; the pool is armed at epoch 1.
fn armed(url: &str, session: Uuid) -> Pool {
    seed_step_fixture(url, session);
    let mut client = connect_readwrite_without_grant(url).expect("connect the fixture database");
    client
        .execute(
            "INSERT INTO deployment_runtime \
             (deployment_token, fencing_epoch, grant_signing_secret) \
             VALUES ($1, 1, 'fixture-signing-placeholder')",
            &[&TOKEN],
        )
        .expect("the deployment row");
    fixture_pool(url).with_fence(WriteFence::new(TOKEN, 1))
}

async fn raise(pool: &Pool, epoch: i64) {
    pool.get()
        .await
        .expect("the fixture client")
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch = $1 WHERE deployment_token = $2",
            &[&epoch, &TOKEN],
        )
        .await
        .expect("raise the epoch");
}

/// Writes one suppression audit and one block audit for `session`.
async fn audit_both(store: &HubDriverStore<'_>, session: Uuid) {
    store
        .audit_suppression(
            session,
            "fixture-step",
            "fixture-tool",
            "fixture-rule",
            "synthetic suppression",
        )
        .await;
    let rows = [BlockAuditRow {
        rule_name: "fixture-rule",
        condition: None,
        reason: "synthetic block",
    }];
    store
        .audit(session, "fixture-step", "fixture-tool", &rows)
        .await;
}

async fn audit_rows(pool: &Pool, session: Uuid) -> i64 {
    pool.get()
        .await
        .expect("the fixture client")
        .query_one(
            "SELECT count(*) FROM workflow_audit_log WHERE session_id = $1::text::uuid",
            &[&session.to_string()],
        )
        .await
        .expect("count the audit rows")
        .get(0)
}

#[test]
fn audit_writes_are_refused_after_the_epoch_rises() {
    let db = migrated_database().expect("set DATABASE_URL to the isolated test hub");
    let session = Uuid::from_u128(951);
    let pool = armed(db.url(), session);
    fixture_runtime().block_on(async {
        raise(&pool, 2).await;
        audit_both(&HubDriverStore::new(&pool), session).await;
        assert_eq!(
            audit_rows(&pool, session).await,
            0,
            "neither audit lands under another lifetime's epoch"
        );
    });
}

#[test]
fn audit_writes_under_a_reacquired_lease_keep_the_admitted_epoch() {
    let db = migrated_database().expect("set DATABASE_URL to the isolated test hub");
    let session = Uuid::from_u128(952);
    let pool = armed(db.url(), session);
    fixture_runtime().block_on(async {
        let admitted = pool.capture_fence();
        raise(&pool, 2).await;
        pool.rebind_fence(WriteFence::new(TOKEN, 2));
        admitted
            .scope(audit_both(&HubDriverStore::new(&pool), session))
            .await;
        assert_eq!(
            audit_rows(&pool, session).await,
            0,
            "nothing the admitted hook audits lands under epoch 2"
        );
    });
}

#[test]
fn audit_writes_commit_under_the_admitted_epoch() {
    let db = migrated_database().expect("set DATABASE_URL to the isolated test hub");
    let session = Uuid::from_u128(953);
    let pool = armed(db.url(), session);
    fixture_runtime().block_on(async {
        audit_both(&HubDriverStore::new(&pool), session).await;
        assert_eq!(audit_rows(&pool, session).await, 2, "both audits land");
    });
}
