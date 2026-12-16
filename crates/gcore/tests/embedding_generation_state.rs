#![cfg(feature = "postgres-pool")]

use std::{sync::Arc, time::Duration};

use gobby_core::{
    config::EmbeddingConfig,
    embedding_generation::{
        EmbeddingGenerationError as Error, EmbeddingGenerationSnapshot, EmbeddingGenerationState,
        EmbeddingServingBinding, EmbeddingServingSlot, ProjectionChange, ProjectionChangeKind,
        ProjectionSourceKind::{Memory, Tool},
        managed_projection_targets,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings, TransactionError},
    schema::SchemaRunner,
    write_fence::{StaleAuthority, WriteFence},
};
use gobby_test_support::{
    database::start_run_database,
    hub_guard::{DbUrlError, check_test_hub, database_url_for_tests},
};
use tokio::sync::oneshot;
use uuid::Uuid;

const LEASE_DURATION: Duration = Duration::from_secs(60);
const LEDGER_LOCK_CLASS: i32 = 0x474F4242;
const LEDGER_LOCK_ID: i32 = 1;

fn with_state(test: impl AsyncFnOnce(&Arc<Pool>, &EmbeddingGenerationState)) {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let run = start_run_database(&guard).expect("start an isolated run database");
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect to the run");
    SchemaRunner::new(&mut client, "public")
        .and_then(|runner| {
            runner
                .with_catalog_lock_wait(
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                )
                .apply()
        })
        .expect("apply the schema");
    client
        .batch_execute("CREATE TABLE fixture_projection_sources (id text PRIMARY KEY)")
        .expect("create test source table");

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let pool = Arc::new(
        Pool::build(
            run.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-test-embedding-generation-state".into(),
                acquire_timeout: Duration::from_secs(10),
            },
        )
        .unwrap(),
    );
    let state = EmbeddingGenerationState::new(Arc::clone(&pool));
    runtime.block_on(test(&pool, &state));
}

fn binding(generation: &str, revision: i64, watermark: i64) -> EmbeddingServingBinding {
    EmbeddingServingBinding {
        config: EmbeddingConfig {
            api_base: "http://127.0.0.1:5678/v1".into(),
            model: format!("model-{generation}"),
            api_key: None,
            query_prefix: None,
            timeout_seconds: 10,
        },
        dim: 3,
        physical_names: Some([(Memory, format!("memories@{generation}"))].into()),
        generation: generation.into(),
        revision,
        caught_up_watermark: watermark,
    }
}

#[test]
fn append_change_rolls_back_with_source_and_serializes_watermark() {
    with_state(async |pool, state| {
        let rolled_back: Result<(), Error> = pool
            .transaction(None, async |transaction| {
                transaction
                    .execute(
                        "INSERT INTO fixture_projection_sources VALUES ('rolled-back')",
                        &[],
                    )
                    .await?;
                state
                    .append_change(transaction, Memory, "rolled-back", false)
                    .await
                    .expect("append in the same transaction as the source");
                Err(Error::InvalidSnapshot)
            })
            .await;
        assert!(matches!(rolled_back, Err(Error::InvalidSnapshot)));
        assert_eq!(state.watermark().await.unwrap(), 0);

        let sequence: i64 = pool
            .transaction::<_, Error, _>(None, async |transaction| {
                assert!(
                    transaction
                        .query_opt(
                            "SELECT id FROM fixture_projection_sources WHERE id = 'rolled-back'",
                            &[],
                        )
                        .await?
                        .is_none()
                );
                state
                    .append_change(transaction, Memory, "deleted", true)
                    .await
            })
            .await
            .unwrap();
        assert_eq!(state.watermark().await.unwrap(), sequence);
        assert_eq!(
            state.changes_after(0, Some(sequence)).await.unwrap(),
            [ProjectionChange {
                sequence,
                source_kind: ProjectionChangeKind::Managed(Memory),
                source_id: "deleted".into(),
                is_tombstone: true,
            }]
        );
        assert!(
            state
                .changes_after(sequence, None)
                .await
                .unwrap()
                .is_empty()
        );
    });
}

#[test]
fn replay_preserves_retired_ledger_kind() {
    with_state(async |pool, state| {
        pool.transaction::<_, Error, _>(None, async |transaction| {
            transaction
                .execute(
                    "INSERT INTO embedding_projection_changes (source_kind, source_id) VALUES
                       ('memory', 'first'), ('github_issue', 'retired'), ('tool', 'last')",
                    &[],
                )
                .await?;
            Ok(())
        })
        .await
        .unwrap();

        let watermark = state.watermark().await.unwrap();
        let changes = state.changes_after(0, Some(watermark)).await.unwrap();
        assert_eq!(
            changes
                .iter()
                .map(|change| change.source_id.as_str())
                .collect::<Vec<_>>(),
            ["first", "retired", "last"]
        );
        assert!(changes[0].sequence < changes[1].sequence);
        assert!(changes[1].sequence < changes[2].sequence);
        assert_eq!(changes[2].sequence, watermark);
        assert_eq!(
            changes[0].source_kind,
            ProjectionChangeKind::Managed(Memory)
        );
        assert_eq!(
            changes[1].source_kind,
            ProjectionChangeKind::RetiredGithubIssue
        );
        assert_eq!(changes[2].source_kind, ProjectionChangeKind::Managed(Tool));
        let retired_only = state
            .changes_after(changes[0].sequence, Some(changes[1].sequence))
            .await
            .unwrap();
        assert_eq!(retired_only, &changes[1..2]);
    });
}

#[test]
fn append_rejects_empty_source_id() {
    with_state(async |pool, state| {
        pool.transaction::<_, Error, _>(None, async |transaction| {
            assert!(matches!(
                state.append_change(transaction, Memory, "", false).await,
                Err(Error::MissingSourceId)
            ));
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(state.watermark().await.unwrap(), 0);
    });
}

#[test]
fn shared_appends_overlap_while_watermark_waits() {
    with_state(async |pool, state| {
        let (appended, ready) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let parent_pool = Arc::clone(pool);
        let writer = state.clone();
        let first = tokio::spawn(async move {
            parent_pool
                .transaction::<_, Error, _>(None, async |transaction| {
                    let sequence = writer
                        .append_change(transaction, Memory, "first", false)
                        .await?;
                    appended.send(()).unwrap();
                    released.await.unwrap();
                    Ok(sequence)
                })
                .await
        });
        assert!(ready.await.is_ok(), "first append did not reach the lock");

        let second: i64 = pool
            .transaction::<_, Error, _>(None, async |transaction| {
                let shares: bool = transaction
                    .query_one(
                        "SELECT pg_try_advisory_xact_lock_shared($1, $2)",
                        &[&LEDGER_LOCK_CLASS, &LEDGER_LOCK_ID],
                    )
                    .await?
                    .get(0);
                assert!(shares, "the first append should hold a shared ledger lock");
                state
                    .append_change(transaction, Memory, "second", false)
                    .await
            })
            .await
            .unwrap();

        let lookup = async {
            loop {
                let queued: bool = pool
                    .transaction::<_, Error, _>(None, async |transaction| {
                        Ok(transaction
                            .query_one(
                                "SELECT EXISTS (
                                   SELECT 1 FROM pg_locks
                                   WHERE locktype = 'advisory' AND NOT granted
                                     AND database = (SELECT oid FROM pg_database
                                                      WHERE datname = current_database())
                                     AND classid = $1::integer::oid
                                     AND objid = $2::integer::oid AND objsubid = 2
                                     AND mode = 'ExclusiveLock'
                                 )",
                                &[&LEDGER_LOCK_CLASS, &LEDGER_LOCK_ID],
                            )
                            .await?
                            .get(0))
                    })
                    .await
                    .unwrap();
                if queued {
                    break;
                }
                tokio::task::yield_now().await;
            }
        };

        let watermark = state.watermark();
        tokio::pin!(watermark);
        tokio::select! {
            value = &mut watermark => panic!("watermark overtook an append: {value:?}"),
            () = lookup => (),
        }
        release.send(()).unwrap();
        let first = first.await.unwrap().unwrap();
        assert!(first < second);
        assert_eq!(watermark.await.unwrap(), second);
    });
}

#[test]
fn watermark_rejects_an_ambient_transaction() {
    with_state(async |pool, state| {
        pool.transaction::<_, Error, _>(None, async |_| {
            assert!(matches!(
                state.watermark().await,
                Err(Error::AmbientTransaction)
            ));
            // The observation must not change what an ordinary nested caller can do.
            pool.transaction::<_, Error, _>(None, async |_| Ok(()))
                .await?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(state.watermark().await.unwrap(), 0);
    });
}

#[test]
fn durable_projection_targets_match_managed_targets() {
    with_state(async |pool, state| {
        pool.transaction::<_, Error, _>(None, async |transaction| {
            transaction
                .execute(
                    r#"UPDATE config_state SET revision = 1 WHERE id IS TRUE"#,
                    &[],
                )
                .await?;
            transaction
                .execute(
                    r#"INSERT INTO config_store (key, value, revision) VALUES
                       ('ai.embeddings.model', '"fixture-model"', 1),
                       ('ai.embeddings.dim', '3', 1),
                       ('ai.embeddings.catalog_key', '"fixture-catalog"', 1),
                       ('ai.embeddings.switch_run',
                        '{"physical_names":{"memories":"memories@staged"}}', 1),
                       ('ai.embeddings.completed_switch',
                        '{"run_id":"active", "committed_revision":1,
                          "physical_names":{"memories":"memories@active"},
                          "old_physical_names":{}, "caught_up_watermark":0,
                          "catalog_key":"fixture-catalog", "target_dim":3,
                          "target_model":"fixture-model",
                          "target_query_prefix":null, "target_api_base":null}', 1)"#,
                    &[],
                )
                .await?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            state.projection_targets(Memory, "logical").await.unwrap(),
            ["logical", "memories@staged", "memories@active"]
        );
        assert_eq!(
            state
                .projection_targets(Memory, "memories@staged")
                .await
                .unwrap(),
            ["memories@staged", "memories@active"]
        );
        let snapshot = EmbeddingGenerationSnapshot::read(pool).await.unwrap();
        assert_eq!(
            managed_projection_targets(&snapshot, Memory, "logical").unwrap(),
            state.projection_targets(Memory, "logical").await.unwrap(),
        );
        let mut malformed = snapshot;
        let completion = malformed
            .rows
            .iter_mut()
            .find(|row| row.key == "ai.embeddings.completed_switch")
            .unwrap();
        completion.value["unexpected"] = serde_json::json!(true);
        assert!(matches!(
            managed_projection_targets(&malformed, Memory, "logical"),
            Err(Error::InvalidCompletion)
        ));
    });
}

async fn expire_ack(pool: &Pool, id: Uuid) {
    pool.transaction::<_, Error, _>(None, async |transaction| {
        transaction
            .execute(
                "UPDATE embedding_generation_acks
                 SET lease_expires_at = CURRENT_TIMESTAMP
                 WHERE daemon_instance_id = $1",
                &[&id],
            )
            .await?;
        Ok(())
    })
    .await
    .unwrap();
}

#[test]
fn serving_lease_requires_catch_up_and_fences_on_loss() {
    with_state(async |pool, state| {
        let id = Uuid::new_v4();
        let pending = state.prepare_serving_lease(id, &binding("old", 8, 7), LEASE_DURATION, 7);
        assert!(pending.assert_serving().is_err());
        pending
            .activate()
            .await
            .expect("acknowledge a caught-up generation");
        pending.assert_serving().unwrap();
        pending.renew().await.unwrap();
        let behind = state.prepare_serving_lease(id, &binding("new", 9, 6), LEASE_DURATION, 7);
        assert!(matches!(behind.activate().await, Err(Error::NotCaughtUp)));

        let successor = state.prepare_serving_lease(id, &binding("new", 9, 7), LEASE_DURATION, 7);
        successor.activate().await.unwrap();
        assert!(matches!(pending.renew().await, Err(Error::LeaseLost)));
        assert!(pending.assert_serving().is_err());
        assert!(matches!(pending.activate().await, Err(Error::LeaseLost)));

        expire_ack(pool, id).await;
        assert!(matches!(successor.renew().await, Err(Error::LeaseLost)));
        assert!(successor.assert_serving().is_err());
    });
}

#[test]
fn superseded_serving_owner_cannot_write_acknowledgements() {
    with_state(async |pool, state| {
        let id = Uuid::new_v4();
        let serving = binding("same-generation", 8, 7);
        let token = "embedding-serving-fixture";
        let database = pool.get().await.unwrap();
        database
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&token],
            )
            .await
            .unwrap();
        let old_fence = WriteFence::new(token, 1);
        pool.rebind_fence(old_fence.clone());
        let old_authority = pool.capture_fence_for(&old_fence).unwrap();
        let old = state
            .prepare_serving_lease(id, &serving, LEASE_DURATION, 7)
            .with_write_fence(old_authority.clone())
            .unwrap();
        old.activate().await.unwrap();
        let old_pending = state
            .prepare_serving_lease(id, &serving, LEASE_DURATION, 7)
            .with_write_fence(old_authority)
            .unwrap();

        database
            .execute(
                "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                &[&token],
            )
            .await
            .unwrap();
        let successor_fence = WriteFence::new(token, 2);
        pool.rebind_fence(successor_fence.clone());
        let successor = state
            .prepare_serving_lease(id, &serving, LEASE_DURATION, 7)
            .with_write_fence(pool.capture_fence_for(&successor_fence).unwrap())
            .unwrap();
        successor.activate().await.unwrap();
        successor.renew().await.unwrap();

        let acknowledgement = async || {
            database
                .query_one(
                    "SELECT to_jsonb(ack)::text FROM embedding_generation_acks AS ack
                     WHERE daemon_instance_id = $1",
                    &[&id],
                )
                .await
                .unwrap()
                .get::<_, String>(0)
        };
        let before = acknowledgement().await;
        let assert_stale = |result: Result<(), Error>| {
            assert!(matches!(
                result,
                Err(Error::Storage(TransactionError::Stale(StaleAuthority {
                    expected: Some(1),
                    found: Some(2),
                })))
            ));
        };
        assert_stale(old_pending.activate().await);
        assert_eq!(acknowledgement().await, before);
        assert_stale(old.renew().await);
        assert_eq!(acknowledgement().await, before);
        assert!(matches!(old.assert_serving(), Err(Error::LeaseLost)));
        successor.assert_serving().unwrap();
    });
}

#[test]
fn retarget_publishes_only_a_valid_successor() {
    with_state(async |pool, state| {
        let id = Uuid::new_v4();
        let slot = EmbeddingServingSlot::default();
        let initial = binding("first", 8, 7);
        let initial_lease = Arc::new(state.prepare_serving_lease(id, &initial, LEASE_DURATION, 7));
        let capture = slot
            .begin_retarget(&initial)
            .expect("capture a valid initial binding");
        assert!(capture.rebuild_required);
        assert!(slot.current().is_none());
        initial_lease.activate().await.unwrap();
        slot.publish_retarget(capture, initial, Arc::clone(&initial_lease))
            .unwrap();

        expire_ack(pool, id).await;
        assert!(initial_lease.renew().await.is_err());
        let same = binding("first", 8, 7);
        let capture = slot.begin_retarget(&same).unwrap();
        assert!(
            !capture.rebuild_required,
            "same generation can re-acknowledge"
        );
        assert!(slot.current().is_none());
        let same_lease = Arc::new(state.prepare_serving_lease(id, &same, LEASE_DURATION, 7));
        same_lease.activate().await.unwrap();
        slot.publish_retarget(capture, same, Arc::clone(&same_lease))
            .unwrap();

        let stale = binding("stale", 9, 7);
        let stale_capture = slot.begin_retarget(&stale).unwrap();
        assert!(same_lease.assert_serving().is_err());
        let next = binding("next", 10, 7);
        let next_capture = slot.begin_retarget(&next).unwrap();
        assert!(next_capture.rebuild_required);
        let next_lease = Arc::new(state.prepare_serving_lease(id, &next, LEASE_DURATION, 7));
        assert!(matches!(
            slot.publish_retarget(stale_capture, stale, Arc::clone(&next_lease)),
            Err(Error::StaleRetarget)
        ));
        assert!(slot.current().is_none());
        next_lease.activate().await.unwrap();
        slot.publish_retarget(next_capture, next, Arc::clone(&next_lease))
            .unwrap();
        let current = slot.current().unwrap();
        assert_eq!(current.binding.config.model, "model-next");
        assert_eq!(
            current.binding.collection(Memory, "logical").unwrap(),
            "memories@next"
        );
        current.lease.assert_serving().unwrap();

        let disposed = binding("disposed", 11, 7);
        let capture = slot.begin_retarget(&disposed).unwrap();
        let disposed_lease =
            Arc::new(state.prepare_serving_lease(id, &disposed, LEASE_DURATION, 7));
        disposed_lease.activate().await.unwrap();
        slot.dispose();
        assert!(matches!(
            slot.publish_retarget(capture, disposed, Arc::clone(&disposed_lease)),
            Err(Error::StaleRetarget)
        ));
        assert!(disposed_lease.assert_serving().is_err());
        assert!(slot.current().is_none());
        assert!(slot.begin_retarget(&binding("later", 12, 7)).is_err());
    });
}

#[test]
fn shared_slot_serves_after_owner_recreation() {
    with_state(async |_, state| {
        let slot = Arc::new(EmbeddingServingSlot::shared());
        let first_owner = slot.claim_owner().unwrap();
        let node = Uuid::new_v4();
        let initial = binding("first-owner", 8, 7);
        let capture = first_owner.begin_retarget(&initial).unwrap();
        let initial_lease =
            Arc::new(state.prepare_serving_lease(node, &initial, LEASE_DURATION, 7));
        initial_lease.activate().await.unwrap();
        first_owner
            .publish_retarget(capture, initial, Arc::clone(&initial_lease))
            .unwrap();
        assert!(slot.current().is_some());

        first_owner.retire();
        assert!(slot.current().is_none());
        assert!(initial_lease.assert_serving().is_err());

        let next_owner = slot.claim_owner().unwrap();
        let replacement = binding("next-owner", 9, 7);
        let capture = next_owner
            .begin_retarget(&replacement)
            .expect("a successor can serve through the shared slot after normal retirement");
        let lease = Arc::new(state.prepare_serving_lease(node, &replacement, LEASE_DURATION, 7));
        lease.activate().await.unwrap();
        next_owner
            .publish_retarget(capture, replacement.clone(), Arc::clone(&lease))
            .unwrap();

        first_owner.retire();
        assert!(first_owner.current().is_none());
        assert!(matches!(
            first_owner.begin_retarget(&replacement),
            Err(Error::StaleRetarget)
        ));
        slot.dispose();
        let current = slot.current().expect("the successor is serving");
        assert_eq!(current.binding.generation, "next-owner");
        assert!(Arc::ptr_eq(&current.lease, &lease));

        let replacement_owner = slot.claim_owner().unwrap();
        assert!(slot.current().is_none());
        assert!(next_owner.current().is_none());
        assert!(lease.assert_serving().is_err());
        assert!(replacement_owner.begin_retarget(&replacement).is_ok());
    });
}

#[test]
fn shared_slot_fences_a_displaced_owners_unpublished_lease() {
    with_state(async |_, state| {
        let slot = Arc::new(EmbeddingServingSlot::shared());
        let node = Uuid::new_v4();
        let first_owner = slot.claim_owner().unwrap();
        let first = binding("first-owner", 8, 7);
        let first_capture = first_owner.begin_retarget(&first).unwrap();
        let first_lease = Arc::new(state.prepare_serving_lease(node, &first, LEASE_DURATION, 7));
        first_lease.activate().await.unwrap();

        let next_owner = slot.claim_owner().unwrap();
        let next = binding("next-owner", 9, 7);
        let next_capture = next_owner.begin_retarget(&next).unwrap();
        let next_lease = Arc::new(state.prepare_serving_lease(node, &next, LEASE_DURATION, 7));
        next_lease.activate().await.unwrap();
        next_owner
            .publish_retarget(next_capture, next, Arc::clone(&next_lease))
            .unwrap();

        assert!(matches!(
            first_owner.publish_retarget(first_capture, first, Arc::clone(&first_lease)),
            Err(Error::StaleRetarget)
        ));
        assert!(first_lease.assert_serving().is_err());
        assert!(Arc::ptr_eq(&slot.current().unwrap().lease, &next_lease));
    });
}

#[test]
fn gc_waits_for_unexpired_incompatible_ack() {
    with_state(async |pool, state| {
        assert!(state.can_collect("new", 9).await.unwrap());
        for (generation, revision, acknowledged) in [
            ("new", 9_i64, false),
            ("old", 9, true),
            ("new", 8, true),
            ("new", 9, true),
        ] {
            let id = Uuid::new_v4();
            pool.transaction::<_, Error, _>(None, async |transaction| {
                transaction
                    .execute(
                        "INSERT INTO embedding_generation_acks (
                             daemon_instance_id, generation, committed_revision, acknowledged,
                             lease_expires_at
                         ) VALUES ($1, $2, $3, $4, CURRENT_TIMESTAMP + INTERVAL '1 minute')",
                        &[&id, &generation, &revision, &acknowledged],
                    )
                    .await?;
                Ok(())
            })
            .await
            .unwrap();
            assert_eq!(
                state.can_collect("new", 9).await.unwrap(),
                generation == "new" && revision == 9 && acknowledged
            );
            expire_ack(pool, id).await;
            assert!(state.can_collect("new", 9).await.unwrap());
        }
    });
}
