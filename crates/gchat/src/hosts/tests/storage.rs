use anyhow::{Context, Result};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};

use super::*;
use crate::hosts::state::StorageRole;
use crate::store;

mod completion;
mod runtime_barriers;
mod terminal;

pub(super) use terminal::{PANIC_AFTER_OUTPUT, PANIC_PAYLOAD};

pub(super) async fn fixture() -> Result<Option<(RunDatabase, Pool)>> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || -> Result<_> {
        let identity = schema_identity();
        let database = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )?;
        let mut client = connect_readwrite_without_grant(database.url())?;
        client.batch_execute(
            "INSERT INTO users (id, email, name, password_hash)
                 VALUES ('75f991be-ef1f-4bf8-a21e-087ecce97683', 'storage@example.test', 'Storage test', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id)
                 VALUES ('fa891f34-4c7d-40e9-9257-ba4a0f340dea', 'fixture', '75f991be-ef1f-4bf8-a21e-087ecce97683');",
        )?;
        let project = Uuid::parse_str(PROJECT)?;
        client.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'fixture-project')",
            &[&project],
        )?;
        client.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, session_type)
             VALUES ($1, 'storage-fixture', 'fa891f34-4c7d-40e9-9257-ba4a0f340dea', 'claude', $2, 1, 'active', 'web_chat')",
            &[&Uuid::parse_str(SESSION)?, &project],
        )?;
        Ok(database)
    })
    .await??;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-chat-owner-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    Ok(Some((database, pool)))
}

#[tokio::test]
async fn storage_refuses_the_replaced_host_instance_for_an_equal_identity() -> Result<()> {
    let Some((_db, pool)) = fixture().await? else {
        return Ok(());
    };
    let rig = Rig::new();
    rig.hosts.prepare(&request("claude")).await.unwrap();
    let first = rig.hosts.session(&target()).unwrap();
    let old = rig.hosts.storage_owner(&target()).unwrap();
    // Leave storage authority in place when evicting the provider. Preparing
    // the replacement must retire it before that replacement starts a turn.
    rig.hosts.registry.sessions().remove(&target());
    rig.hosts.prepare(&request("claude")).await.unwrap();
    let second = rig.hosts.session(&target()).unwrap();
    assert_eq!(first.target, second.target);
    assert!(!Arc::ptr_eq(&first, &second));
    let stale = old
        .append(&pool, StorageRole::Assistant, "retired instance", None)
        .await?;
    assert!(stale.is_none(), "the retired host instance cannot append");
    let current = rig.hosts.storage_owner(&target()).unwrap();
    let written = current
        .append(&pool, StorageRole::Assistant, "current instance", None)
        .await?;
    assert!(
        written.is_some(),
        "the replacement instance owns the append"
    );
    assert_history(&pool, "current instance").await
}

#[tokio::test]
async fn storage_refuses_an_earlier_generation_of_the_same_host_instance() -> Result<()> {
    let Some((_db, pool)) = fixture().await? else {
        return Ok(());
    };
    let rig = Rig::new();
    rig.hosts.prepare(&request("claude")).await.unwrap();
    let session = rig.hosts.session(&target()).unwrap();
    let old = rig.hosts.storage_owner(&target()).unwrap();
    let mut locker = pool.get().await?;
    let lock = locker.transaction().await?;
    lock.query_one(
        "SELECT id FROM sessions WHERE id = $1 FOR NO KEY UPDATE",
        &[&Uuid::parse_str(SESSION)?],
    )
    .await?;
    let replace_while_waiting = async {
        wait_for_postgres_waiter(&lock).await?;
        let current = rig.hosts.storage_owner(&target()).unwrap();
        assert!(Arc::ptr_eq(
            &session,
            &rig.hosts.session(&target()).unwrap()
        ));
        lock.commit().await?;
        Ok::<_, anyhow::Error>(current)
    };

    let (stale, current) = tokio::try_join!(
        old.append(&pool, StorageRole::Assistant, "retired turn", None),
        replace_while_waiting,
    )?;
    assert!(stale.is_none(), "the retired turn generation cannot append");
    drop(old);
    let written = current
        .append(&pool, StorageRole::User, "current turn", None)
        .await?;
    assert!(written.is_some(), "only the new generation owns the append");
    assert_history(&pool, "current turn").await
}

#[tokio::test]
async fn storage_settles_an_admitted_write_before_the_next_generation() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let rig = Rig::new();
    rig.hosts.prepare(&request("claude")).await.unwrap();
    let old = rig.hosts.storage_owner(&target()).unwrap();
    let mut locker = pool.get().await?;
    let fence = hold_cleanup_fence(&mut locker).await?;
    let replace_after_admission = async {
        wait_for_postgres_waiter(&fence).await?;
        let current = rig.hosts.storage_owner(&target()).unwrap();
        fence.commit().await?;
        current
            .append(&pool, StorageRole::User, "new turn", None)
            .await
    };

    let (old_id, new_id) = tokio::try_join!(
        old.append(&pool, StorageRole::Assistant, "admitted partial", None),
        replace_after_admission,
    )?;
    assert!(
        old_id.is_some(),
        "a write admitted before the fence settles"
    );
    assert!(new_id.is_some(), "the new owner can append after it");
    let history = store::history(&pool, SESSION, 0, 10).await?;
    assert_eq!(history.max_seq, 2);
    let messages: Vec<_> = history
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(messages, ["admitted partial", "new turn"]);
    Ok(())
}

#[tokio::test]
async fn storage_lets_destructive_teardown_drain_an_admitted_write() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let rig = Rig::new();
    let identity = target();
    rig.hosts.prepare(&request("claude")).await.unwrap();
    let owner = rig.hosts.storage_owner(&identity).unwrap();
    let mut locker = pool.get().await?;
    let fence = hold_cleanup_fence(&mut locker).await?;
    let clear_while_waiting = async {
        wait_for_postgres_waiter(&fence).await?;
        let clear = rig.hosts.registry.end(&identity, TurnEnd::Clear, None);
        tokio::pin!(clear);
        tokio::select! {
            biased;
            _ = &mut clear => panic!("clear returned while an admitted write was blocked"),
            () = tokio::task::yield_now() => {}
        }
        assert!(!rig.fake.calls().iter().any(|call| call == "stop"));
        fence.commit().await?;
        clear.await.unwrap();
        Ok::<(), anyhow::Error>(())
    };

    let (saved, ()) = tokio::try_join!(
        owner.append(&pool, StorageRole::Assistant, "cleared partial", None),
        clear_while_waiting,
    )?;
    assert!(saved.is_some());
    assert!(rig.hosts.session(&identity).is_none());
    assert!(
        owner
            .append(&pool, StorageRole::Assistant, "retired partial", None)
            .await?
            .is_none()
    );
    assert_history(&pool, "cleared partial").await
}

async fn hold_cleanup_fence(
    locker: &mut tokio_postgres::Client,
) -> Result<tokio_postgres::Transaction<'_>> {
    locker
        .execute(
            "INSERT INTO chat_attachment_cleanup_fences (scope_kind, scope_id, state)
             VALUES ('conversation', $1, 'idle')
             ON CONFLICT (scope_kind, scope_id) DO NOTHING",
            &[&SESSION],
        )
        .await?;
    let fence = locker.transaction().await?;
    fence
        .query_one(
            "SELECT state FROM chat_attachment_cleanup_fences
             WHERE scope_kind = 'conversation' AND scope_id = $1 FOR UPDATE",
            &[&SESSION],
        )
        .await?;
    Ok(fence)
}

async fn wait_for_postgres_waiter(lock: &tokio_postgres::Transaction<'_>) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(4), async {
        let mut observations = tokio::time::interval(Duration::from_millis(20));
        loop {
            observations.tick().await;
            let waiting: bool = lock
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks
                    WHERE NOT granted AND pid IS NOT NULL
                      AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                    &[],
                )
                .await?
                .try_get(0)?;
            if waiting {
                return Ok::<_, tokio_postgres::Error>(());
            }
        }
    })
    .await??;
    Ok(())
}

async fn assert_history(pool: &Pool, text: &str) -> Result<()> {
    let history = store::history(pool, SESSION, 0, 10).await?;
    assert_eq!(history.max_seq, 1);
    assert_eq!(history.messages.len(), 1);
    assert_eq!(history.messages[0].content, text);
    Ok(())
}

#[tokio::test]
async fn storage_saves_one_partial_after_a_failed_interrupt_evicts_the_provider() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let rig = Rig::new();
    rig.start().await;
    let owner = rig.hosts.storage_owner(&target()).unwrap();
    fail_interrupt_and_stop(&rig).await;

    let saved = owner
        .append(&pool, StorageRole::Assistant, "partial after stop", None)
        .await?;
    assert!(
        saved.is_some(),
        "provider eviction must preserve partial storage"
    );
    assert_history(&pool, "partial after stop").await
}

#[tokio::test]
async fn storage_refuses_after_a_failed_stop_and_a_replacement_even_if_evicted() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    for evict_replacement in [false, true] {
        let rig = Rig::new();
        rig.start().await;
        let first = rig.hosts.session(&target()).unwrap();
        let owner = rig.hosts.storage_owner(&target()).unwrap();
        fail_interrupt_and_stop(&rig).await;
        rig.start().await;
        let replacement = rig.hosts.session(&target()).unwrap();
        assert!(!Arc::ptr_eq(&first, &replacement));
        if evict_replacement {
            fail_interrupt_and_stop(&rig).await;
        }

        let saved = owner
            .append(&pool, StorageRole::Assistant, "retired partial", None)
            .await?;
        assert!(saved.is_none(), "replacement must retire the old owner");
        drop(first);
    }
    assert_empty_history(&pool).await
}

#[tokio::test]
async fn storage_refuses_after_destructive_end_with_a_failed_interrupt() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    for reason in [TurnEnd::Clear, TurnEnd::Delete, TurnEnd::Reset] {
        for evict_before_end in [false, true] {
            let rig = Rig::new();
            rig.start().await;
            let first = rig.hosts.session(&target()).unwrap();
            let owner = rig.hosts.storage_owner(&target()).unwrap();
            rig.fake.interrupt_failed.store(true, Ordering::SeqCst);
            if evict_before_end {
                fail_interrupt_and_stop(&rig).await;
            }
            rig.hosts.end(&target(), reason).await.unwrap();
            assert!(rig.hosts.session(&target()).is_none());

            let saved = owner
                .append(&pool, StorageRole::Assistant, "ended partial", None)
                .await?;
            assert!(saved.is_none(), "{reason:?} must retire the old owner");
            drop(first);
        }
    }
    assert_empty_history(&pool).await
}

async fn fail_interrupt_and_stop(rig: &Rig) {
    rig.fake.interrupt_failed.store(true, Ordering::SeqCst);
    rig.send("stop_chat", TURN).await;
    assert!(rig.hosts.session(&target()).is_none());
    assert!(
        rig.fake
            .calls()
            .ends_with(&["interrupt".into(), "stop".into()])
    );
}

async fn assert_empty_history(pool: &Pool) -> Result<()> {
    let history = store::history(pool, SESSION, 0, 10).await?;
    assert_eq!(history.max_seq, 0);
    assert!(history.messages.is_empty());
    Ok(())
}

#[tokio::test]
async fn runtime_saves_partial_once_before_the_successor_after_failed_interrupt() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    rig.send("chat_message", lifecycle::ORPHAN_CANCEL).await;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    rig.receive_frames(&mut Vec::new(), |frame| frame["content"] == "ready to stop")
        .await?;

    fail_interrupt_and_stop(&rig).await;
    rig.start().await;

    let history = store::history(&pool, SESSION, 0, 10).await?;
    let messages: Vec<_> = history
        .messages
        .iter()
        .map(|message| (message.role.as_str(), message.content.as_str()))
        .collect();
    assert_eq!(
        messages,
        [
            ("user", "hello"),
            ("assistant", "ready to stop"),
            ("user", "hello")
        ],
        "the stopped turn must finish its partial save before the successor writes"
    );
    assert_eq!(history.max_seq, 3);
    Ok(())
}

#[tokio::test]
async fn runtime_holds_the_successor_until_the_old_partial_write_settles() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    rig.send("chat_message", lifecycle::ORPHAN_CANCEL).await;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    rig.receive_frames(&mut Vec::new(), |frame| frame["content"] == "ready to stop")
        .await?;

    let mut locker = pool.get().await?;
    let fence = hold_cleanup_fence(&mut locker).await?;
    let successor = rig.send("chat_message", TURN);
    tokio::pin!(successor);
    tokio::select! {
        biased;
        () = &mut successor => panic!("successor was admitted before the old partial settled"),
        result = wait_for_postgres_waiter(&fence) => result?,
    }
    tokio::select! {
        biased;
        () = &mut successor => panic!("successor was admitted while the old write was blocked"),
        () = tokio::task::yield_now() => {}
    }
    fence.commit().await?;
    successor.await;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;

    let history = store::history(&pool, SESSION, 0, 10).await?;
    let messages: Vec<_> = history
        .messages
        .iter()
        .map(|message| (message.role.as_str(), message.content.as_str()))
        .collect();
    assert_eq!(
        messages,
        [
            ("user", "hello"),
            ("assistant", "ready to stop"),
            ("user", "hello")
        ]
    );
    Ok(())
}

#[derive(Default)]
struct BlockedRefusal {
    waiting: Notify,
    interrupted: AtomicBool,
}

impl WsSender for BlockedRefusal {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let refused = match frame {
            WsFrame::Text(text) => {
                let frame: Value = serde_json::from_str(&text).expect("chat frame JSON");
                if frame["interrupted"] == true {
                    self.interrupted.store(true, Ordering::SeqCst);
                }
                frame["type"] == "chat_error"
                    && frame["code"] == "INTERNAL_ERROR"
                    && frame["error"] == "Chat target is unavailable"
            }
            _ => false,
        };
        Box::pin(async move {
            if refused {
                self.waiting.notify_one();
                std::future::pending().await
            } else {
                Ok(())
            }
        })
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn runtime_stop_settles_while_the_storage_refusal_send_is_blocked() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let changed = pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET source = 'codex' WHERE id = $1",
            &[&Uuid::parse_str(SESSION)?],
        )
        .await?;
    assert_eq!(changed, 1);

    let mut rig = Rig::new();
    let sender = Arc::new(BlockedRefusal::default());
    rig.connection.sender = sender.clone();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    rig.send("chat_message", TURN).await;
    tokio::time::timeout(WAIT, sender.waiting.notified())
        .await
        .context("storage refusal send did not start")?;

    tokio::time::timeout(WAIT, rig.send("stop_chat", TURN))
        .await
        .context("stop did not settle while the storage refusal send was blocked")?;
    assert!(!rig.runtime.state().active_turns.contains_key(ID));
    assert!(!sender.interrupted.load(Ordering::SeqCst));
    assert_empty_history(&pool).await
}
