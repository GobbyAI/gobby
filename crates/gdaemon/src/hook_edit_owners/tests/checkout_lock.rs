//! An edit hook locks the checkouts it edits and the sessions with a current call there, and
//! nothing else. The checkout lock is the one a shell call registers under.

use std::cell::Cell;
use std::future::Future;

use gobby_core::session_variables::advisory_lock_keys;
use tokio_postgres::{Client, Transaction};

use super::lock_order::blocks_another;
use super::*;

const LIMIT: Duration = Duration::from_secs(10);
/// How long a hook that must not wait gets to end.
const FREE: Duration = Duration::from_secs(3);
/// Long enough for a hook to try a held checkout several times.
const HELD: Duration = Duration::from_millis(500);
const KINDS: [HookEventType; 2] = [HookEventType::BeforeTool, HookEventType::AfterTool];

async fn run(fixture: &Fixture, session: Uuid, event: &HookEvent) -> Result<()> {
    let owner = HookEditOwner::new(Arc::clone(&fixture.pool), || UnavailableNode, None);
    let scope = HookEditScope {
        session,
        ..fixture.scope()
    };
    match event.event_type {
        HookEventType::BeforeTool => Ok(owner.reserve_edit_path(scope, event).await?),
        _ => owner.release_worktree_edit_calls(scope, event).await,
    }
}

/// Runs `hook` until it waits for a lock `blocker` holds, then runs `then` beside it.
async fn while_waiting<T>(
    blocker: Transaction<'_>,
    hook: impl Future<Output = Result<()>>,
    then: impl AsyncFnOnce(Transaction<'_>) -> Result<T>,
) -> Result<T> {
    tokio::pin!(hook);
    tokio::time::timeout(LIMIT, async {
        tokio::select! {
            ended = &mut hook => {
                ended?;
                anyhow::bail!("the hook ended without waiting");
            }
            waits = blocks_another(&blocker) => waits?,
        }
        let (hook, then) = tokio::join!(hook, then(blocker));
        let then = then?;
        hook?;
        Ok(then)
    })
    .await
    .context("the hook did not end")?
}

/// Runs `hook` while `blocker` holds a checkout lock it needs: the hook neither ends nor changes
/// its session. Then runs `then` beside it, which frees the lock, and the hook succeeds.
async fn while_checkout_is_held(
    fixture: &Fixture,
    blocker: Transaction<'_>,
    hook: impl Future<Output = Result<()>>,
    then: impl AsyncFnOnce(Transaction<'_>) -> Result<()>,
) -> Result<()> {
    let before = fixture.variables(SESSION).await?;
    let ended = Cell::new(false);
    let hook = async {
        let outcome = hook.await;
        ended.set(true);
        outcome
    };
    let release = async {
        tokio::time::sleep(HELD).await;
        let after = fixture.variables(SESSION).await?;
        ensure!(!ended.get(), "the hook ended while the checkout was held");
        ensure!(after == before, "the hook wrote without the lock: {after}");
        then(blocker).await
    };
    let (hook, release) = tokio::time::timeout(LIMIT, async { tokio::join!(hook, release) })
        .await
        .context("the hook did not end")?;
    release?;
    hook
}

async fn hold_checkout(tx: &Transaction<'_>, root: &str) -> Result<()> {
    let key = format!("hook-shell:{HUB}:{PROJECT}:{root}");
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&key],
    )
    .await?;
    Ok(())
}

async fn hold_variables(tx: &Transaction<'_>, session: Uuid) -> Result<()> {
    tx.execute(
        "SELECT 1 FROM session_variables WHERE session_id = $1 FOR UPDATE",
        &[&session],
    )
    .await?;
    Ok(())
}

/// A second registered checkout of the fixture's project.
async fn second_checkout(fixture: &Fixture) -> Result<PathBuf> {
    let path = fixture.primary.with_file_name("another");
    let text = path.to_str().context("fixture path")?;
    git(
        &fixture.primary,
        &["worktree", "add", "-b", "another", text],
    )?;
    checkout_marker(&path)?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path, status)
             VALUES (gen_random_uuid(), $1, $2, 'another', $3, 'active')",
            &[&PROJECT, &HUB, &text],
        )
        .await?;
    Ok(path)
}

async fn add_session(fixture: &Fixture, id: Uuid, seq: i32, status: &str) -> Result<()> {
    fixture
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ($1, $2, $3, 'codex', $4, $5, $6)",
            &[&id, &id.to_string(), &HUB, &PROJECT, &seq, &status],
        )
        .await?;
    Ok(())
}

/// Gives `SESSION` the call that an after-tool hook releases.
async fn seed_own_call(fixture: &Fixture, kind: HookEventType) -> Result<()> {
    let own = format!("edit:call:{}", fixture.root());
    let calls = match kind {
        HookEventType::BeforeTool => json!({}),
        _ => json!({(own): call_entry(fixture.root())}),
    };
    fixture.seed(SESSION, &json!({(CALLS): calls})).await
}

#[tokio::test]
async fn an_edit_does_not_wait_for_an_edit_in_another_checkout() -> Result<()> {
    let fixture = Fixture::new().await?;
    let other = second_checkout(&fixture).await?;
    fixture.seed(SESSION, &json!({})).await?;
    let mut client = fixture.pool.get().await?;
    let blocker = Client::transaction(&mut client).await?;
    // Stops the first edit at its last write, with all its locks held.
    hold_variables(&blocker, SESSION).await?;
    let first = legacy_edit(
        HookEventType::BeforeTool,
        &fixture.worktree,
        "call",
        "one.rs",
    );
    while_waiting(blocker, run(&fixture, SESSION, &first), async |blocker| {
        for kind in KINDS {
            let second = legacy_edit(kind, &other, "second", "one.rs");
            tokio::time::timeout(FREE, run(&fixture, SIBLING, &second))
                .await
                .with_context(|| format!("{kind:?} waited for the other checkout"))??;
        }
        Ok(blocker.commit().await?)
    })
    .await
}

#[tokio::test]
async fn an_edit_locks_only_sessions_with_a_current_call_in_its_checkout() -> Result<()> {
    const STALE_EXPIRED: Uuid = Uuid::from_u128(20600);
    const BACKGROUND_EXPIRED: Uuid = Uuid::from_u128(20601);
    const IDLE: std::ops::Range<u128> = 20610..20630;
    for kind in KINDS {
        let fixture = Fixture::new().await?;
        let root = fixture.root();
        seed_own_call(&fixture, kind).await?;
        fixture
            .seed(SIBLING, &json!({(CALLS): {"shell": call_entry(root)}}))
            .await?;
        add_session(&fixture, STALE_EXPIRED, 3, "expired").await?;
        let mut stale = call_entry(root);
        stale["started_at"] = json!(1);
        fixture
            .seed(STALE_EXPIRED, &json!({(CALLS): {"shell": stale.clone()}}))
            .await?;
        // A background call outlives its session, so it still counts.
        add_session(&fixture, BACKGROUND_EXPIRED, 4, "expired").await?;
        let mut background = stale;
        background["output_path"] = json!("/fixture/output");
        fixture
            .seed(BACKGROUND_EXPIRED, &json!({(CALLS): {"shell": background}}))
            .await?;
        for (id, seq) in IDLE.zip(5..) {
            let id = Uuid::from_u128(id);
            add_session(&fixture, id, seq, "active").await?;
            let calls = match seq % 3 {
                0 => json!({}),
                1 => Value::Null,
                _ => json!({"shell": call_entry("/fixture/elsewhere")}),
            };
            fixture.seed(id, &json!({(CALLS): calls})).await?;
        }

        let mut client = fixture.pool.get().await?;
        let others = Client::transaction(&mut client).await?;
        for session_id in IDLE.map(Uuid::from_u128).chain([STALE_EXPIRED]) {
            for key in advisory_lock_keys(&SessionVariableMutation { session_id }) {
                others
                    .execute("SELECT pg_advisory_xact_lock(hashtext($1))", &[&key])
                    .await?;
            }
        }
        let event = legacy_edit(kind, &fixture.worktree, "call", "one.rs");
        tokio::time::timeout(FREE, run(&fixture, SESSION, &event))
            .await
            .with_context(|| format!("{kind:?} waited for a session with no current call"))??;
        others.commit().await?;

        for (session, marked) in [
            (SIBLING, true),
            (BACKGROUND_EXPIRED, true),
            (STALE_EXPIRED, false),
        ] {
            assert_eq!(
                fixture.variables(session).await?[CALLS]["shell"]["overlapped"],
                marked,
                "{kind:?} {session}"
            );
        }
        if kind == HookEventType::BeforeTool {
            let own = format!("edit:call:{root}");
            assert_eq!(
                fixture.variables(SESSION).await?[CALLS][&own]["overlapped"],
                true
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn an_edit_sees_a_shell_call_that_was_registering_when_it_started() -> Result<()> {
    for kind in KINDS {
        let fixture = Fixture::new().await?;
        let root = fixture.root();
        seed_own_call(&fixture, kind).await?;
        let mut client = fixture.pool.get().await?;
        let shell = Client::transaction(&mut client).await?;
        hold_checkout(&shell, root).await?;
        shell
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[&SIBLING, &json!({(CALLS): {"shell": call_entry(root)}})],
            )
            .await?;
        let event = legacy_edit(kind, &fixture.worktree, "call", "one.rs");
        let hook = run(&fixture, SESSION, &event);
        while_checkout_is_held(&fixture, shell, hook, async |shell| {
            Ok(shell.commit().await?)
        })
        .await
        .with_context(|| format!("{kind:?}"))?;
        assert_eq!(
            fixture.variables(SIBLING).await?[CALLS]["shell"]["overlapped"],
            true,
            "{kind:?}"
        );
        if kind == HookEventType::BeforeTool {
            let own = format!("edit:call:{root}");
            assert_eq!(
                fixture.variables(SESSION).await?[CALLS][&own]["overlapped"],
                true
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn two_edits_of_one_path_still_wait_and_mark_each_other() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.seed(SESSION, &json!({})).await?;
    let mut client = fixture.pool.get().await?;
    let blocker = Client::transaction(&mut client).await?;
    hold_variables(&blocker, SESSION).await?;
    let [first, second] = ["first", "second"]
        .map(|call| legacy_edit(HookEventType::BeforeTool, &fixture.worktree, call, "one.rs"));
    while_waiting(blocker, run(&fixture, SESSION, &first), async |blocker| {
        let second = run(&fixture, SIBLING, &second);
        tokio::pin!(second);
        let early = tokio::time::timeout(Duration::from_millis(500), &mut second).await;
        ensure!(early.is_err(), "the second edit did not wait for the first");
        blocker.commit().await?;
        second.await
    })
    .await?;
    for (session, call) in [(SESSION, "first"), (SIBLING, "second")] {
        let key = format!("edit:{call}:{}", fixture.root());
        assert_eq!(
            fixture.variables(session).await?[CALLS][&key]["overlapped"],
            true,
            "{call}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn an_edit_of_two_checkouts_locks_them_in_path_order() -> Result<()> {
    let fixture = Fixture::new().await?;
    let other = second_checkout(&fixture).await?;
    let mut roots = [fixture.root(), other.to_str().context("fixture path")?];
    roots.sort_unstable();
    let [low, high] = roots;
    let mut client = fixture.pool.get().await?;
    let blocker = Client::transaction(&mut client).await?;
    hold_checkout(&blocker, low).await?;
    let event = event(
        HookEventType::BeforeTool,
        &fixture.worktree,
        Some("call"),
        json!({
            "tool_name": "apply_patch",
            "canonical_tool_kind": "write",
            "canonical_repo_mutation": true,
            "canonical_edit_file_paths": [format!("{high}/one.rs"), format!("{low}/one.rs")],
        }),
    );
    let hook = run(&fixture, SESSION, &event);
    while_checkout_is_held(&fixture, blocker, hook, async |blocker| {
        let key = format!("hook-shell:{HUB}:{PROJECT}:{high}");
        // Each try ends at the held checkout, so many looks are needed to meet one.
        for _ in 0..50 {
            let free: bool = blocker
                .query_one(
                    "SELECT pg_try_advisory_lock(hashtextextended($1, 0))",
                    &[&key],
                )
                .await?
                .get(0);
            ensure!(free, "the later checkout was locked first");
            blocker
                .query_one(
                    "SELECT pg_advisory_unlock(hashtextextended($1, 0))",
                    &[&key],
                )
                .await?;
            tokio::time::sleep(Duration::from_millis(7)).await;
        }
        Ok(blocker.commit().await?)
    })
    .await?;
    let calls = &fixture.variables(SESSION).await?[CALLS];
    for root in [low, high] {
        assert!(calls[format!("edit:call:{root}")].is_object(), "{calls}");
    }
    Ok(())
}
