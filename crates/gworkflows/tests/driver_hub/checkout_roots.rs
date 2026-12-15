use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::engine::native_driver::{CheckoutRoots, DriverStore, HubDriverStore};
use uuid::Uuid;

use super::{fixture_pool, fixture_runtime, migrated_database, seed_step_fixture};

/// project_checkouts.py:363-423: the primary row and the registered overlay spelling are read
/// on the machine the delivery admits, the hub's own for a local delivery and the node's for a
/// remote one, never another machine's. An overlay matches a registered worktree by its raw
/// spelling. An unknown overlay, project or machine answers no row.
#[test]
fn isolated_checkout_roots_read_the_admitted_machine() {
    let Some(db) = migrated_database() else {
        return;
    };
    let session = Uuid::from_u128(250);
    seed_step_fixture(db.url(), session);
    let pool = fixture_pool(db.url());
    let (machine, node) = (Uuid::from_u128(44), Uuid::from_u128(251));
    let project = Uuid::from_u128(45);
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO machines (id, hostname, owner_user_id)
                 SELECT $1::text::uuid, 'node-fixture', owner_user_id FROM machines
                 WHERE id = $2::text::uuid",
                &[&node.to_string(), &machine.to_string()],
            )
            .await
            .expect("seed the node machine");
        client
            .batch_execute(&format!(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES
                    ('{machine}', '{project}', '/synthetic/hub/main'),
                    ('{node}', '{project}', '/synthetic/node/main');
                 INSERT INTO worktrees (id, project_id, machine_id, worktree_path, status) VALUES
                    (gen_random_uuid(), '{project}', '{machine}', '/synthetic/hub/tree', 'active'),
                    (gen_random_uuid(), '{project}', '{node}', '/synthetic/node/tree', 'active');"
            ))
            .await
            .expect("seed the checkout rows");

        let hub = HubDriverStore::new(&pool).with_machine_id(machine);
        let roots = |primary: Option<&str>, overlay: Option<&str>| {
            Ok(CheckoutRoots {
                primary: primary.map(Into::into),
                overlay: overlay.map(Into::into),
            })
        };
        assert_eq!(
            hub.checkout_roots(EpochScope::Local, project, None).await,
            roots(Some("/synthetic/hub/main"), None)
        );
        assert_eq!(
            hub.checkout_roots(EpochScope::Local, project, Some("/synthetic/hub/tree"))
                .await,
            roots(Some("/synthetic/hub/main"), Some("/synthetic/hub/tree"))
        );
        // The hub's overlay read never matches a node's worktree.
        assert_eq!(
            hub.checkout_roots(EpochScope::Local, project, Some("/synthetic/node/tree"))
                .await,
            roots(Some("/synthetic/hub/main"), None)
        );
        assert_eq!(
            hub.checkout_roots(EpochScope::Remote(node), project, None)
                .await,
            roots(Some("/synthetic/node/main"), None)
        );
        assert_eq!(
            hub.checkout_roots(EpochScope::Local, Uuid::from_u128(99), None)
                .await,
            roots(None, None)
        );
        assert_eq!(
            hub.checkout_roots(EpochScope::Remote(Uuid::from_u128(252)), project, None)
                .await,
            roots(None, None)
        );
        // Without a machine id of its own the hub admits no local row.
        assert_eq!(
            HubDriverStore::new(&pool)
                .checkout_roots(EpochScope::Local, project, None)
                .await,
            roots(None, None)
        );
    });
}
