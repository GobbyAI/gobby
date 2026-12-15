//! The clean-ledger release is bounded on the server (ruling 79402d2c): a release that waits on
//! its owner's variable lock past the lock bound answers `TimedOut` and leaves the row as stored,
//! and the pass goes on to the rest of the event.

use super::*;

/// The owner's variable lock is held by another transaction for the whole pass. The default lock
/// bound (1000 ms) ends the release's wait well inside the 5 s delivery deadline.
#[test]
fn isolated_release_waiting_on_a_held_variable_lock_times_out() {
    let Some(db) = migrated_database() else {
        return;
    };
    let caller = Uuid::from_u128(240);
    seed_step_fixture(db.url(), caller);
    let owner = Uuid::from_u128(241);
    let root = "/p4c3-fixture/main";
    let pool = fixture_pool(db.url());
    let probe = Arc::new(Probe::default());
    let lifecycle = Arc::new(ReleaseFirst {
        batches: vec![vec![CleanLedgerRelease {
            owner_session_id: owner.to_string(),
            checkout_root: root.to_owned(),
            paths: ["a.py".to_owned()].into(),
        }]],
        answers: Mutex::new(Vec::new()),
        note: ObserveNote::standard(probe.clone()),
    });
    let driver = subject_with_store(
        vec![note_row()],
        probe,
        lifecycle.clone(),
        HubDriverStore::new(&pool),
    );
    let key = advisory_lock_keys(&SessionVariableMutation { session_id: owner }).remove(0);
    let row_text =
        "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid";
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
                 VALUES ($1::text::uuid, 'release-bound-owner', $2::text::uuid, 'codex',
                         $3::text::uuid, 2)",
                &[
                    &owner.to_string(),
                    &Uuid::from_u128(44).to_string(),
                    &Uuid::from_u128(45).to_string(),
                ],
            )
            .await
            .expect("seed the owner session");
        let stored = json!({
            "session_dirty_files": ["a.py"],
            "session_dirty_file_checkouts": {root: ["a.py"]},
            "task_live_edit_starts": {},
        });
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables, updated_at)
                 VALUES ($1::text::uuid, $2::text::jsonb, CURRENT_TIMESTAMP)",
                &[&owner.to_string(), &stored.to_string()],
            )
            .await
            .expect("seed the owner variables");
        let before: String = client
            .query_one(row_text, &[&owner.to_string()])
            .await
            .expect("read the owner row")
            .get(0);
        // The fixture pool holds two connections: the lock holder takes one and the driver's
        // reads and the release share the other.
        drop(client);
        let holder = pool.get().await.expect("fixture lock holder");
        holder
            .batch_execute(&format!(
                "BEGIN; SELECT pg_advisory_xact_lock(hashtext('{key}'))"
            ))
            .await
            .expect("hold the owner's variable lock");

        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(SessionSource::Codex);
        let mut admission = Admission(0);
        let outcome = driver
            .evaluate(input(&mut hook, Some(caller), &classes, &mut admission))
            .await;
        holder
            .batch_execute("ROLLBACK")
            .await
            .expect("release the owner's variable lock");
        drop(holder);

        assert_eq!(
            outcome.err(),
            None,
            "the bounded release lets the pass finish"
        );
        assert_eq!(
            *lifecycle.answers.lock().expect("fixture answers"),
            vec![Err(ReleaseError::TimedOut)]
        );
        let client = pool.get().await.expect("fixture client");
        let after: String = client
            .query_one(row_text, &[&owner.to_string()])
            .await
            .expect("read the owner row")
            .get(0);
        assert_eq!(after, before);
    });
}
