use super::*;
use anyhow::{Context, Result};
use gobby_core::{
    hook_ledger::{EpochScope, Ledger},
    postgres_pool::TransactionError,
    route_family::BoxFut,
};
use gobby_ingress::{
    Door, Replay, ReplayOutcome, SessionAdmission,
    adapter_execution::AdapterOutcome,
    pipeline::{
        DispatchError,
        receipt::{AgyTurnBudget, ReceiptPreparation, ReceiptRequest},
    },
    receipt_store::HubReceiptPreparation,
};
use gobby_sessions::hook_rows::{
    HookMutationScope, HookRegistration, HookRows, RegistrationParent,
};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use serde_json::{Map, Value, json};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::Notify;

use crate::{
    front_door::hook_execution::replay::InboxReplay,
    hook_flip_lifecycle::AdmittedDispatch,
    hook_handlers::test_support::with_hook_database,
    hook_inbox_drain::{CheckedSession, DispatchOutcome, ReplayBinding, ReplayDispatch},
    hook_receipt_ack::HubReceiptAck,
};
#[cfg(unix)]
use crate::{hook_handlers::test_support::with_hook_database_on, hook_inbox_drain::BARRIER_BUDGET};

const HUB: Uuid = Uuid::from_u128(1);
// The baseline seeds projects 0, 1, 2 and 0x060887 into every migrated database.
const PROJECT: Uuid = Uuid::from_u128(0x2707_6000_0000_0002);
const OTHER_PROJECT: Uuid = Uuid::from_u128(0x2707_6000_0000_0003);
const SESSION: Uuid = Uuid::from_u128(4);
const ENVELOPE: &str = "n-1767225600000-native";
const HORIZON: i64 = 1_767_225_660_000;
const EXTERNAL: &str = "native-replay-fixture";

#[cfg(unix)]
#[test]
fn detached_foreground_command_exits_before_the_claim_is_released() -> Result<()> {
    assert_eq!(
        foreground_command(
            "printf '%s' \"$$\" > command.pid; until [ -f update.done ]; do sleep 0.01; done",
            DispatchOutcome::Settled,
            Some(Duration::from_secs(180)),
        )?,
        DispatchOutcome::Settled
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn detached_foreground_timeout_reaps_the_command_before_releasing_the_claim() -> Result<()> {
    assert_eq!(
        foreground_command(
            "printf '%s' \"$$\" > command.pid; exec /bin/sleep 60",
            DispatchOutcome::AdapterTimeout,
            None,
        )?,
        DispatchOutcome::AdapterTimeout
    );
    Ok(())
}

#[cfg(unix)]
#[expect(
    clippy::print_stderr,
    reason = "the run reports the watchdog warm-up apart from the row's own timing"
)]
fn foreground_command(
    command: &'static str,
    expected: DispatchOutcome,
    completion_budget: Option<Duration>,
) -> Result<DispatchOutcome> {
    use gobby_core::{child::ProviderEnvironment, process_identity::process_info};
    use gobby_workflows::engine::external_commands::CommandRequest;

    with_hook_database_on(
        tokio::runtime::Builder::new_multi_thread().worker_threads(2),
        async |pool| {
            let fixture = Fixture::new(pool).await?;
            let test_binary = std::env::current_exe()?;
            let watchdog = test_binary
                .parent()
                .and_then(|deps| deps.parent())
                .context("locate the candidate's Cargo binary directory")?
                .join("gdaemon");
            assert!(watchdog.is_file(), "build the candidate's gdaemon binary");
            // Exec the freshly linked watchdog once before the window opens: its first exec can
            // stall on the OS's assessment of a new binary. With no endpoint the watchdog refuses
            // before it reads anything, so this launches nothing. `status` spawns synchronously, so
            // the timeout bounds only the exit wait after the spawn; the runner bounds the spawn.
            let warm_started = std::time::Instant::now();
            let mut warm_up = tokio::process::Command::new(&watchdog);
            warm_up
                .arg(gobby_core::child::WATCHDOG_ARG)
                .env_clear()
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            let warm = tokio::time::timeout(Duration::from_secs(60), warm_up.status())
                .await
                .context("the gdaemon warm-up did not exit within 60 s of its spawn")?
                .context("warm the candidate's gdaemon binary")?;
            eprintln!("watchdog warm-up: {warm} in {:?}", warm_started.elapsed());
            assert_eq!(warm.code(), Some(gobby_core::child::WATCHDOG_REFUSED));
            let cwd = fixture.home.path().to_owned();
            let pid_file = cwd.join("command.pid");
            let replay_budget = completion_budget.unwrap_or(BARRIER_BUDGET);
            let update = (expected == DispatchOutcome::Settled).then(|| {
                let pid_file = pid_file.clone();
                let release = cwd.join("update.done");
                let ledger = Ledger::new(fixture.inbox.clone());
                let pool = Arc::clone(&fixture.pool);
                // Leave a second for the command to exit after the update. The completion
                // fixture also budgets for first startup of the candidate's watchdog.
                let window = tokio::time::Instant::now() + replay_budget - Duration::from_secs(1);
                tokio::spawn(async move {
                    tokio::time::timeout_at(window, async {
                        while !pid_file.exists() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .context("update window closed before the child wrote its pid file")?;
                    let active = tokio::time::timeout_at(window, ledger.is_active(ENVELOPE, None))
                        .await
                        .context("update window closed reading the live claim")?
                        .context("read the live claim")?;
                    anyhow::ensure!(active, "the claim was not active while the child ran");
                    tokio::time::timeout_at(window, move_session(&pool, OTHER_PROJECT))
                        .await
                        .context("update window closed moving the live session")?
                        .context("move the live session")?;
                    fs::write(release, "").context("release the child")?;
                    Ok::<(), anyhow::Error>(())
                })
            });
            let (completed, ran) = tokio::sync::oneshot::channel();
            let request = CommandRequest {
                argv: vec![String::from("/bin/sh"), String::from("-c"), command.into()],
                cwd: cwd.clone(),
                env: Default::default(),
                stdin: Vec::new(),
                timeout: completion_budget.unwrap_or(Duration::from_secs(60)),
                stdout_limit: 1024,
                stderr_limit: 1024,
                script: None,
            };
            let runner = crate::front_door::hook_runtime::test_command_host(
                Arc::clone(&fixture.pool),
                cwd,
                ProviderEnvironment::new(),
                watchdog,
            )
            .runner();
            let adapter = fixture.adapter();
            let adapter = match completion_budget {
                Some(budget) => adapter.with_test_budget(budget),
                None => adapter,
            };
            let outcome = adapter
                .replay_with(ENVELOPE, &envelope(), binding(), move |_, _| {
                    Box::pin(async move {
                        let _ = completed.send(runner.run(request).await);
                        Ok(answer())
                    })
                })
                .await;
            if let Some(update) = update {
                update.await??;
                let result = ran.await.context("the replay ran the command")?;
                assert_eq!(
                    result.expect("foreground command completed").exit_status,
                    Some(0)
                );
            }
            let ledger = Ledger::new(fixture.inbox.clone());
            assert!(!ledger.is_active(ENVELOPE, None).await?);
            let pid = fs::read_to_string(pid_file)?.parse()?;
            assert!(
                process_info(pid).is_none(),
                "the foreground child was reaped before release"
            );
            assert_eq!(
                ledger.is_processed(ENVELOPE).await?,
                expected == DispatchOutcome::Settled
            );
            Ok(outcome)
        },
    )
}

#[cfg(unix)]
#[test]
fn native_worktree_replay_rechecks_scope_after_git_and_retries_the_same_checkout() -> Result<()> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::process::Command;
    use tokio::io::{Interest, unix::AsyncFd};

    with_hook_database_on(
        tokio::runtime::Builder::new_multi_thread().worker_threads(2),
        async |pool| {
            let (fixture, repository, door) = native_worktree_fixture(pool).await?;
            let hooks = repository.join(".git/hooks");
            let ready_path = repository.join(".git/replay-git-started");
            assert!(Command::new("mkfifo").arg(&ready_path).status()?.success());
            let ready = AsyncFd::new(
                fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(ready_path)?,
            )?;
            let post_checkout = hooks.join("post-checkout");
            fs::write(
                &post_checkout,
                r#"#!/bin/sh
common=$(git rev-parse --path-format=absolute --git-common-dir) || exit 1
printf 1 > "$common/replay-git-started" || exit 1
for i in $(seq 1 400); do
    [ ! -f "$common/replay-update-done" ] || exit 0
    sleep 0.01
done
exit 1
"#,
            )?;
            fs::set_permissions(post_checkout, fs::Permissions::from_mode(0o700))?;
            let drain = door.inbox_drain().context("Native inbox drain")?;
            let spool = fixture.spool(&worktree_create(&repository))?;
            let ledger = Ledger::new(fixture.inbox.clone());
            // Git runs on a blocking worker, so this task polls the byte while the drain
            // waits. The 3 s window starts only once the hook has written its byte, and
            // `ready` stays open until the drain returns.
            let first = drain.drain_once(HORIZON);
            tokio::pin!(first);
            let byte = ready.async_io(Interest::READABLE, |mut pipe| pipe.read_exact(&mut [0]));
            tokio::pin!(byte);
            let first = tokio::select! {
                biased;
                read = &mut byte => {
                    read.context("read the post-checkout start signal")?;
                    let update = tokio::time::timeout(Duration::from_secs(3), async {
                        assert!(ledger.is_active(ENVELOPE, None).await?);
                        move_session(&fixture.pool, OTHER_PROJECT).await?;
                        fs::write(repository.join(".git/replay-update-done"), "")?;
                        Ok::<(), anyhow::Error>(())
                    });
                    let (first, update) = tokio::join!(&mut first, update);
                    update.context("the live session update completed while Git was running")??;
                    first
                }
                early = &mut first => anyhow::bail!(
                    "drain finished before the test observed the hook byte: {:?}",
                    early.map(|fields| fields.replayed)
                ),
            };
            let first = first.map_err(|err| anyhow::anyhow!("first Native drain pass: {err:?}"))?;
            assert_eq!(first.replayed, 0);
            let ledger = Ledger::new(fixture.inbox.clone());
            assert!(spool.exists());
            assert!(!ledger.is_active(ENVELOPE, None).await?);
            assert!(!ledger.is_processed(ENVELOPE).await?);
            let checkout = fixture.home.path().join("worktrees/repo/replay-branch");
            let instance = fs::metadata(&checkout)?.ino();
            assert!(registered_projects(&fixture.pool).await?.is_empty());

            move_session(&fixture.pool, PROJECT).await?;
            let retry = drain.drain_once(HORIZON).await.expect("Native drain retry");
            assert_eq!(retry.replayed, 1);
            assert_eq!(registered_projects(&fixture.pool).await?, vec![PROJECT]);
            assert_eq!(fs::metadata(&checkout)?.ino(), instance);
            assert!(!spool.exists());
            assert!(ledger.is_processed(ENVELOPE).await?);
            door.shutdown(Duration::from_secs(1)).await;
            Ok(())
        },
    )
}

#[cfg(unix)]
#[test]
fn native_worktree_replay_times_out_while_git_is_stalled() -> Result<()> {
    use crate::nodes::agents::removal_lock::RemovalLock;
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::process::Command;
    use tokio::io::{Interest, unix::AsyncFd};

    struct ReleaseGit(PathBuf);

    impl Drop for ReleaseGit {
        fn drop(&mut self) {
            let _ = fs::write(&self.0, "");
        }
    }

    with_hook_database_on(
        tokio::runtime::Builder::new_multi_thread().worker_threads(2),
        async |pool| {
            let (fixture, repository, door) = native_worktree_fixture(pool).await?;
            let git_dir = repository.join(".git");
            let release = ReleaseGit(git_dir.join("replay-release-git"));
            let exited = git_dir.join("replay-git-exited");
            let ready_path = git_dir.join("replay-git-started");
            assert!(Command::new("mkfifo").arg(&ready_path).status()?.success());
            let ready = AsyncFd::new(
                fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(ready_path)?,
            )?;
            let post_checkout = git_dir.join("hooks/post-checkout");
            fs::write(
                &post_checkout,
                r#"#!/bin/sh
[ "${1:-}" != "--warmup" ] || exit 0
common=$(git rev-parse --path-format=absolute --git-common-dir) || exit 1
stop_at=$(($(date +%s) + 20))
printf 1 > "$common/replay-git-started" || exit 1
while [ ! -f "$common/replay-release-git" ]; do
    [ "$(date +%s)" -lt "$stop_at" ] || break
    sleep 0.1
done
: > "$common/replay-git-exited"
"#,
            )?;
            fs::set_permissions(&post_checkout, fs::Permissions::from_mode(0o700))?;
            assert!(
                Command::new(&post_checkout)
                    .arg("--warmup")
                    .status()?
                    .success(),
                "warm the fixture before the replay clock starts"
            );

            let checkout = fixture.home.path().join("worktrees/repo/replay-branch");
            fs::create_dir_all(checkout.parent().context("checkout parent")?)?;
            let drain = door.inbox_drain().context("Native inbox drain")?;
            let spool = fixture.spool(&worktree_create(&repository))?;
            let ledger = Ledger::new(fixture.inbox.clone());
            let started = tokio::spawn(async move {
                ready
                    .async_io(Interest::READABLE, |mut pipe| pipe.read_exact(&mut [0]))
                    .await?;
                Ok::<_, std::io::Error>(Instant::now())
            });
            let first = drain.drain_once(HORIZON).await;
            let drained_at = Instant::now();
            let observed = tokio::time::timeout(BARRIER_BUDGET, started)
                .await
                .context("Git signalled post-checkout start")?
                .context("Git start observer joined")?;
            let git_started_at = observed.context("read post-checkout start signal")?;
            assert!(
                !exited.exists(),
                "native replay returned only after the stalled Git hook exited"
            );
            let elapsed = drained_at
                .checked_duration_since(git_started_at)
                .context("replay returned after Git started")?;
            assert!(
                elapsed <= BARRIER_BUDGET + Duration::from_secs(2),
                "native replay took {elapsed:?} from Git start"
            );
            let first = first
                .map_err(|err| anyhow::anyhow!("Native drain while Git is stalled: {err:?}"))?;
            assert_eq!(first.replayed, 0);
            assert!(spool.exists());
            assert!(!ledger.is_active(ENVELOPE, None).await?);
            assert!(!ledger.is_processed(ENVELOPE).await?);

            let while_held = drain.drain_once(HORIZON).await.map_err(|err| {
                anyhow::anyhow!(
                    "Native drain while the first Git worker owns the checkout: {err:?}"
                )
            })?;
            assert_eq!(while_held.replayed, 0);
            assert!(
                !exited.exists(),
                "the same-checkout retry must not release Git"
            );
            assert!(spool.exists());
            assert!(!ledger.is_active(ENVELOPE, None).await?);
            assert!(!ledger.is_processed(ENVELOPE).await?);

            fs::write(&release.0, "")?;
            tokio::time::timeout(BARRIER_BUDGET, async {
                let mut probe = tokio::time::interval(Duration::from_millis(10));
                loop {
                    probe.tick().await;
                    if exited.exists() && RemovalLock::acquire(&checkout)?.is_some() {
                        break Ok::<(), anyhow::Error>(());
                    }
                }
            })
            .await
            .context("the Git worker released the checkout")??;
            assert!(registered_projects(&fixture.pool).await?.is_empty());
            assert!(!ledger.is_processed(ENVELOPE).await?);
            let instance = fs::metadata(&checkout)?.ino();

            let retry = drain
                .drain_once(HORIZON)
                .await
                .map_err(|err| anyhow::anyhow!("Native drain retry: {err:?}"))?;
            assert_eq!(retry.replayed, 1);
            assert_eq!(registered_projects(&fixture.pool).await?, vec![PROJECT]);
            assert_eq!(fs::metadata(&checkout)?.ino(), instance);
            assert!(!spool.exists());
            assert!(ledger.is_processed(ENVELOPE).await?);
            door.shutdown(Duration::from_secs(1)).await;
            Ok(())
        },
    )
}

#[cfg(unix)]
async fn native_worktree_fixture(pool: Arc<Pool>) -> Result<(Fixture, PathBuf, HookDoor)> {
    use crate::front_door::hook_execution::lanes::fixture_handles;
    use std::process::Command;

    let fixture = Fixture::new(pool).await?;
    let home = fixture.home.path().canonicalize()?;
    let repository = home.join("repo");
    fs::create_dir_all(repository.join(".gobby"))?;
    fs::write(
        repository.join(".gobby/project.json"),
        json!({"id": PROJECT, "name": "original"}).to_string(),
    )?;
    let git = |args: &[&str]| -> Result<()> {
        let output = Command::new("git")
            .current_dir(&repository)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    git(&["init", "--quiet", "-b", "main"])?;
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.test",
        "commit",
        "--allow-empty",
        "-m",
        "base",
    ])?;
    let hooks = repository.join(".git/hooks");
    git(&[
        "config",
        "core.hooksPath",
        hooks.to_str().context("fixture hooks path")?,
    ])?;
    let root = repository.to_str().context("fixture repository path")?;
    fixture.pool.transaction::<_, TransactionError, _>(None, async |tx| {
        tx.execute("INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)", &[&HUB, &PROJECT, &root]).await?;
        tx.execute("INSERT INTO config_store (key, value) VALUES ('code_index.enabled', 'false')", &[]).await?;
        Ok(())
    }).await?;

    let ctx = FamilyContext::unconfigured();
    let publisher = ctx.publisher();
    let mut extensions = Extensions::default();
    let door = hook_extensions_for_backend(
        HookExtensionInputs {
            pool: Arc::clone(&fixture.pool),
            ..test_inputs(&home)
        },
        &mut extensions,
        None,
        RouteBackend::Native,
    )
    .await;
    extensions.insert(LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
        home: home.clone(),
        user_home: home.clone(),
        hub: HUB,
        ..fixture_handles(Arc::clone(&fixture.pool), Arc::clone(&publisher))
    });
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let ctx = FamilyContext::new(ContextParts {
        publisher,
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&fixture.pool)),
        config,
        home,
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    door.bind(&ctx);
    Ok((fixture, repository, door))
}

#[cfg(unix)]
fn worktree_create(repository: &Path) -> Value {
    let mut body = envelope();
    body["hook_type"] = json!("WorktreeCreate");
    body["input_data"]["hook_event_name"] = json!("WorktreeCreate");
    body["input_data"]["cwd"] = json!(repository);
    body["input_data"]["name"] = json!("replay-branch");
    body
}

#[cfg(unix)]
#[test]
fn busy_checkout_session_start_remains_in_the_inbox_until_admission() -> Result<()> {
    use std::process::Command;

    with_hook_database_on(
        tokio::runtime::Builder::new_multi_thread().worker_threads(2),
        async |pool| {
            let (fixture, repository, door) = native_worktree_fixture(pool).await?;
            let checkout = fixture
                .home
                .path()
                .canonicalize()?
                .join("worktrees/repo/busy-start");
            fs::create_dir_all(checkout.parent().context("fixture checkout parent")?)?;
            let path = checkout.to_str().context("fixture checkout path")?;
            assert!(
                Command::new("git")
                    .current_dir(&repository)
                    .args(["worktree", "add", "--quiet", "-b", "busy-start", path])
                    .status()?
                    .success()
            );
            let mut blocker = fixture.pool.get().await?;
            blocker.execute(
                "INSERT INTO worktrees (id, machine_id, project_id, worktree_path, branch_name, status)
                 VALUES (gen_random_uuid(), $1, $2, $3, 'busy-start', 'active')",
                &[&HUB, &PROJECT, &path],
            ).await?;
            let mut body = envelope();
            body["input_data"]["cwd"] = json!(path);
            body["input_data"]["hook_event_name"] = json!("SessionStart");
            let spool = fixture.spool(&body)?;
            let original = fs::read(&spool)?;
            let drain = door.inbox_drain().context("Native inbox drain")?;
            let ledger = Ledger::new(fixture.inbox.clone());

            let pass = tokio::time::timeout(Duration::from_secs(5), drain.drain_once(HORIZON))
                .await?
                .map_err(|error| anyhow::anyhow!("unbound native inbox pass: {error:?}"))?;
            assert_eq!(pass.replayed, 0);
            assert_eq!(fs::read(&spool)?, original);
            assert!(ledger.terminal_response(ENVELOPE, None).await?.is_none());
            let bound: Option<String> = blocker
                .query_one(
                    "SELECT workspace_path FROM sessions WHERE id=$1",
                    &[&SESSION],
                )
                .await?
                .get(0);
            assert_eq!(bound, None);

            blocker
                .execute(
                    "UPDATE sessions SET workspace_path = $2 WHERE id = $1",
                    &[&SESSION, &path],
                )
                .await?;
            let barrier = blocker.transaction().await?;
            let key = format!("checkout-admission:{HUB}:{path}");
            barrier
                .query_one(
                    "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
                    &[&key],
                )
                .await?;

            let first =
                tokio::time::timeout(Duration::from_secs(5), drain.drain_once(HORIZON)).await;
            barrier.rollback().await?;
            let first = first
                .context("Busy inbox replay must return within its bound")?
                .map_err(|error| anyhow::anyhow!("first native inbox pass: {error:?}"))?;
            assert_eq!(first.replayed, 0);
            assert!(spool.exists());
            assert!(!ledger.is_processed(ENVELOPE).await?);

            let retry = tokio::time::timeout(Duration::from_secs(5), drain.drain_once(HORIZON))
                .await?
                .map_err(|error| anyhow::anyhow!("retry native inbox pass: {error:?}"))?;
            assert_eq!(retry.replayed, 1);
            assert!(!spool.exists());
            assert!(ledger.is_processed(ENVELOPE).await?);
            let after = blocker.transaction().await?;
            assert!(
                after
                    .query_one(
                        "SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))",
                        &[&key]
                    )
                    .await?
                    .get::<_, bool>(0)
            );
            let occupied = fixture
                .pool
                .transaction(None, async |tx| {
                    gobby_core::checkout_admission::occupied(tx, HUB, None, None, path).await
                })
                .await?;
            assert!(occupied, "the settled no-op leaves its persisted occupancy");
            after.rollback().await?;
            door.shutdown(Duration::from_secs(1)).await;
            Ok(())
        },
    )
}

#[cfg(unix)]
#[test]
fn moved_checkout_session_start_records_a_refusal() -> Result<()> {
    let refusal = replay_stale_checkout_binding(false)?;
    assert!(
        refusal
            .to_string()
            .contains("Managed checkout session is no longer bound for replay")
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn checkout_session_ended_during_replay_records_a_refusal() -> Result<()> {
    let refusal = replay_stale_checkout_binding(true)?;
    assert!(
        refusal
            .to_string()
            .contains("Managed checkout session is no longer bound for replay")
    );
    Ok(())
}

#[cfg(unix)]
struct EndBeforeReplay {
    pool: Arc<Pool>,
    inner: Arc<dyn ReplayDispatch>,
}

#[cfg(unix)]
impl ReplayDispatch for EndBeforeReplay {
    fn dispatch<'a>(
        &'a self,
        envelope_id: &'a str,
        envelope: &'a Value,
        binding: ReplayBinding,
    ) -> BoxFut<'a, DispatchOutcome> {
        Box::pin(async move {
            let changed = self
                .pool
                .get()
                .await
                .expect("session writer")
                .execute(
                    "UPDATE sessions SET status = 'expired' WHERE id = $1",
                    &[&SESSION],
                )
                .await
                .expect("end the session between the freshness fence and native dispatch");
            assert_eq!(changed, 1);
            self.inner.dispatch(envelope_id, envelope, binding).await
        })
    }
}

#[cfg(unix)]
fn replay_stale_checkout_binding(ended: bool) -> Result<Value> {
    use std::process::Command;

    with_hook_database_on(
        tokio::runtime::Builder::new_multi_thread().worker_threads(2),
        async |pool| {
            let (fixture, repository, door) = native_worktree_fixture(pool).await?;
            let checkout = fixture
                .home
                .path()
                .canonicalize()?
                .join("worktrees/repo/stale");
            fs::create_dir_all(checkout.parent().context("fixture checkout parent")?)?;
            let path = checkout.to_str().context("fixture checkout path")?;
            let source = repository.to_str().context("fixture source path")?;
            assert!(
                Command::new("git")
                    .current_dir(&repository)
                    .args(["worktree", "add", "--quiet", "-b", "stale", path])
                    .status()?
                    .success()
            );
            let writer = fixture.pool.get().await?;
            writer.execute(
                "INSERT INTO worktrees (id, machine_id, project_id, worktree_path, branch_name, status)
                 VALUES (gen_random_uuid(), $1, $2, $3, 'stale', 'active')",
                &[&HUB, &PROJECT, &path],
            ).await?;
            let workspace = if ended { path } else { source };
            writer
                .execute(
                    "UPDATE sessions SET workspace_path = $2 WHERE id = $1",
                    &[&SESSION, &workspace],
                )
                .await?;
            drop(writer);
            let mut body = envelope();
            body["input_data"]["cwd"] = json!(path);
            body["input_data"]["hook_event_name"] = json!("SessionStart");
            let spool = fixture.spool(&body)?;
            let drain = door.inbox_drain().context("Native inbox drain")?;
            let pass = if ended {
                let ending = fixture.drain(Arc::new(EndBeforeReplay {
                    pool: Arc::clone(&fixture.pool),
                    inner: drain.dispatch_port(),
                }));
                tokio::time::timeout(Duration::from_secs(5), ending.drain_once(HORIZON)).await?
            } else {
                tokio::time::timeout(Duration::from_secs(5), drain.drain_once(HORIZON)).await?
            }
            .map_err(|error| anyhow::anyhow!("stale checkout inbox pass: {error:?}"))?;
            assert_eq!(pass.replayed, 1);
            assert!(!spool.exists());
            let ledger = Ledger::new(fixture.inbox.clone());
            let refusal = ledger
                .terminal_response(ENVELOPE, None)
                .await?
                .context("recorded refusal")?;
            assert_eq!(
                drain
                    .drain_once(HORIZON)
                    .await
                    .map_err(|error| anyhow::anyhow!("second inbox pass: {error:?}"))?
                    .replayed,
                0
            );
            let occupied = fixture
                .pool
                .transaction(None, async |tx| {
                    gobby_core::checkout_admission::occupied(tx, HUB, None, None, path).await
                })
                .await?;
            assert!(!occupied, "the refused start adds no occupancy");
            fixture
                .pool
                .get()
                .await?
                .execute(
                    "UPDATE sessions SET status = 'active', workspace_path = $2 WHERE id = $1",
                    &[&SESSION, &path],
                )
                .await?;
            let resumed = spool.with_file_name("n-1767225600001-resumed.json");
            fs::write(&resumed, body.to_string())?;
            let pass = drain
                .drain_once(HORIZON)
                .await
                .map_err(|error| anyhow::anyhow!("resumed inbox pass: {error:?}"))?;
            assert_eq!(pass.replayed, 1);
            assert!(!resumed.exists());
            assert!(ledger.is_processed("n-1767225600001-resumed").await?);
            door.shutdown(Duration::from_secs(1)).await;
            Ok(refusal)
        },
    )
}

#[cfg(unix)]
#[test]
fn retired_checkout_session_start_records_a_refusal_without_recreating_the_tree() -> Result<()> {
    use std::process::Command;

    with_hook_database_on(
        tokio::runtime::Builder::new_multi_thread().worker_threads(2),
        async |pool| {
            let (fixture, repository, door) = native_worktree_fixture(pool).await?;
            let checkout = fixture
                .home
                .path()
                .canonicalize()?
                .join("worktrees/repo/retired");
            fs::create_dir_all(checkout.parent().context("fixture checkout parent")?)?;
            let path = checkout.to_str().context("fixture checkout path")?;
            let run_git = |arguments: &[&str]| -> Result<()> {
                assert!(
                    Command::new("git")
                        .current_dir(&repository)
                        .args(arguments)
                        .status()?
                        .success()
                );
                Ok(())
            };
            run_git(&["worktree", "add", "--quiet", "-b", "retired", path])?;
            let conn = fixture.pool.get().await?;
            conn.execute(
                "INSERT INTO worktrees (id, machine_id, project_id, worktree_path, branch_name, status)
                 VALUES (gen_random_uuid(), $1, $2, $3, 'retired', 'active')",
                &[&HUB, &PROJECT, &path],
            ).await?;
            let mut body = envelope();
            body["input_data"]["cwd"] = json!(path);
            body["input_data"]["hook_event_name"] = json!("SessionStart");
            let spool = fixture.spool(&body)?;
            run_git(&["worktree", "remove", path])?;
            run_git(&["branch", "-d", "retired"])?;
            conn.execute("DELETE FROM worktrees WHERE worktree_path = $1", &[&path])
                .await?;
            drop(conn);

            let drain = door.inbox_drain().context("Native inbox drain")?;
            let pass = drain
                .drain_once(HORIZON)
                .await
                .map_err(|error| anyhow::anyhow!("retired checkout inbox pass: {error:?}"))?;
            assert_eq!(pass.replayed, 1);
            assert!(!spool.exists());
            assert!(!checkout.exists());
            let ledger = Ledger::new(fixture.inbox.clone());
            let refusal = ledger
                .terminal_response(ENVELOPE, None)
                .await?
                .context("recorded refusal")?;
            assert!(
                refusal
                    .to_string()
                    .contains("Managed checkout has no registration for replay")
            );
            assert!(registered_projects(&fixture.pool).await?.is_empty());
            door.shutdown(Duration::from_secs(1)).await;
            Ok(())
        },
    )
}

#[cfg(unix)]
async fn registered_projects(pool: &Pool) -> Result<Vec<Uuid>, TransactionError> {
    pool.transaction::<_, TransactionError, _>(None, async |tx| {
        Ok(tx
            .query("SELECT project_id FROM worktrees", &[])
            .await?
            .iter()
            .map(|row| row.get::<_, Uuid>(0))
            .collect())
    })
    .await
}

struct Fixture {
    pool: Arc<Pool>,
    home: tempfile::TempDir,
    inbox: PathBuf,
}

impl Fixture {
    async fn new(pool: Arc<Pool>) -> Result<Self> {
        let home = tempfile::tempdir()?;
        fs::write(home.path().join("machine_id"), HUB.to_string())?;
        let inbox = home.path().join("hooks/inbox");
        fs::create_dir_all(&inbox)?;
        let user = Uuid::new_v4();
        pool.transaction::<_, TransactionError, _>(None, async |tx| {
            tx.execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, 'native-replay@example.test', 'Fixture', 'unused')",
                &[&user],
            ).await?;
            tx.execute("INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, 'test', $2)", &[&HUB, &user]).await?;
            tx.execute("INSERT INTO projects (id, name) VALUES ($1, 'original'), ($2, 'other')", &[&PROJECT, &OTHER_PROJECT]).await?;
            tx.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, session_type)
                 VALUES ($1, $2, $3, 'claude', $4, 'active', 1, 'terminal')",
                &[&SESSION, &EXTERNAL, &HUB, &PROJECT],
            ).await?;
            Ok(())
        }).await?;
        Ok(Self { pool, home, inbox })
    }

    fn spool(&self, envelope: &Value) -> Result<PathBuf> {
        let path = self.inbox.join(format!("{ENVELOPE}.json"));
        fs::write(&path, serde_json::to_vec(envelope)?)?;
        Ok(path)
    }

    fn drain(&self, dispatch: Arc<dyn ReplayDispatch>) -> Arc<HubInboxDrain> {
        Arc::new(HubInboxDrain::new(
            Arc::clone(&self.pool),
            self.home.path().to_owned(),
            self.inbox.clone(),
            dispatch,
            Arc::new(HubReceiptAck::new(Arc::clone(&self.pool))),
        ))
    }

    fn dispatch(&self, inner: Arc<dyn ReplayDispatch>) -> Arc<AdmittedDispatch> {
        Arc::new(AdmittedDispatch::new(
            Arc::clone(&self.pool),
            self.home.path().to_owned(),
            inner,
        ))
    }

    fn adapter(&self) -> InboxReplay {
        InboxReplay::new(
            Arc::clone(&self.pool),
            Arc::new(SessionAdmission::default()),
            self.inbox.clone(),
            Arc::default(),
        )
    }
}

fn envelope() -> Value {
    json!({
        "schema_version": 1,
        "enqueued_at": "2026-01-01T00:00:00Z",
        "source": "claude",
        "hook_type": "SessionStart",
        "response_capability": "hook-response.v1",
        "headers": {"X-Gobby-Session-Id": SESSION, "x-gobby-project-id": PROJECT},
        "input_data": {"machine_id": HUB, "session_id": EXTERNAL},
    })
}

fn binding() -> ReplayBinding {
    ReplayBinding {
        hub_machine: HUB,
        session: Some(CheckedSession {
            id: SESSION,
            project_id: PROJECT,
        }),
    }
}

fn answer() -> AdapterOutcome {
    AdapterOutcome {
        response: Map::new(),
        evaluated: true,
        credential: None,
        hold: None,
        notice: None,
    }
}

async fn move_session(pool: &Pool, project: Uuid) -> Result<(), TransactionError> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "UPDATE sessions SET project_id = $1 WHERE id = $2",
            &[&project, &SESSION],
        )
        .await?;
        Ok(())
    })
    .await
}

#[derive(Default)]
struct Probe {
    calls: AtomicUsize,
    fail_first: bool,
}

impl ReplayDispatch for Probe {
    fn dispatch<'a>(
        &'a self,
        _: &'a str,
        _: &'a Value,
        _: ReplayBinding,
    ) -> BoxFut<'a, DispatchOutcome> {
        Box::pin(async {
            if self.calls.fetch_add(1, Ordering::Relaxed) == 0 && self.fail_first {
                DispatchOutcome::Failed
            } else {
                DispatchOutcome::Settled
            }
        })
    }
}

#[test]
fn native_replay_quarantines_spool_project_mismatch() -> Result<()> {
    with_hook_database(async |pool| {
        let fixture = Fixture::new(pool).await?;
        let probe = Arc::new(Probe::default());
        let drain = fixture.drain(fixture.dispatch(probe.clone()));
        let mut cases = vec![envelope(); 5];
        cases[0]["headers"]["x-gobby-project-id"] = json!(OTHER_PROJECT);
        cases[1]["headers"]["x-gobby-project-id"] = json!("invalid");
        cases[2]["input_data"]
            .as_object_mut()
            .unwrap()
            .remove("machine_id");
        cases[3]["input_data"]["machine_id"] = json!({"unreadable": true});
        cases[4]["input_data"]["machine_id"] = json!(Uuid::new_v4());
        let ledger = Ledger::new(fixture.inbox.clone());
        for envelope in cases {
            let spool = fixture.spool(&envelope)?;
            let fields = drain.drain_once(HORIZON).await.expect("drain the inbox");
            assert!(!spool.exists(), "{envelope}");
            assert_eq!(fields.replayed, 1);
            assert!(!ledger.is_processed(ENVELOPE).await?);
        }
        let quarantine = fixture.inbox.join("quarantine");
        let reasons = fs::read_dir(quarantine)?
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                path.to_str()?.ends_with(".meta.json").then_some(path)
            })
            .map(|path| {
                serde_json::from_slice::<Value>(&fs::read(path)?).map_err(anyhow::Error::from)
            })
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(reasons.len(), 5);
        assert_eq!(
            reasons
                .iter()
                .filter(|entry| entry["reason"] == "replay_auth_rejected")
                .count(),
            2
        );
        assert_eq!(
            reasons
                .iter()
                .filter(|entry| entry["reason"] == "hook_machine_mismatch")
                .count(),
            3
        );
        assert_eq!(probe.calls.load(Ordering::Relaxed), 0);
        Ok(())
    })
}

struct ScopedWrite {
    adapter: InboxReplay,
    pool: Arc<Pool>,
}

impl ReplayDispatch for ScopedWrite {
    fn dispatch<'a>(
        &'a self,
        id: &'a str,
        envelope: &'a Value,
        admitted: ReplayBinding,
    ) -> BoxFut<'a, DispatchOutcome> {
        let pool = Arc::clone(&self.pool);
        Box::pin(
            self.adapter
                .replay_with(id, envelope, admitted, move |_, scope| {
                    Box::pin(async move {
                        let (session, scope) = scope.mutation_scope().expect("bound replay");
                        assert_eq!(
                            (session, scope.machine_id, scope.project_id),
                            (SESSION, HUB, PROJECT)
                        );
                        pool.transaction::<_, TransactionError, _>(None, async |tx| {
                            tx.execute(
                                "UPDATE projects SET name = 'replayed' WHERE id = $1",
                                &[&scope.project_id],
                            )
                            .await?;
                            Ok(())
                        })
                        .await
                        .expect("write through the admitted fixture scope");
                        Ok(answer())
                    })
                }),
        )
    }
}

#[test]
fn headerless_native_replay_uses_the_bound_row_project() -> Result<()> {
    with_hook_database(async |pool| {
        let fixture = Fixture::new(pool).await?;
        let drain = fixture.drain(fixture.dispatch(Arc::new(ScopedWrite {
            adapter: fixture.adapter(),
            pool: Arc::clone(&fixture.pool),
        })));
        let mut body = envelope();
        body["headers"]
            .as_object_mut()
            .unwrap()
            .remove("x-gobby-project-id");
        body["input_data"]["project_id"] = json!(OTHER_PROJECT);
        let spool = fixture.spool(&body)?;
        drain.drain_once(HORIZON).await.expect("drain the inbox");
        assert!(!spool.exists());
        assert!(
            Ledger::new(fixture.inbox.clone())
                .is_processed(ENVELOPE)
                .await?
        );
        fixture
            .pool
            .transaction::<_, TransactionError, _>(None, async |tx| {
                let projects = tx
                    .query(
                        "SELECT name FROM projects WHERE id IN ($1, $2) ORDER BY id",
                        &[&PROJECT, &OTHER_PROJECT],
                    )
                    .await?;
                assert_eq!(projects[0].get::<_, String>(0), "replayed");
                assert_eq!(projects[1].get::<_, String>(0), "other");
                Ok(())
            })
            .await?;
        Ok(())
    })
}

struct MoveBeforeRecheck {
    pool: Arc<Pool>,
    admitted: Arc<AdmittedDispatch>,
}

impl ReplayDispatch for MoveBeforeRecheck {
    fn dispatch<'a>(
        &'a self,
        id: &'a str,
        envelope: &'a Value,
        binding: ReplayBinding,
    ) -> BoxFut<'a, DispatchOutcome> {
        Box::pin(async move {
            move_session(&self.pool, OTHER_PROJECT)
                .await
                .expect("move the admitted row");
            self.admitted.dispatch(id, envelope, binding).await
        })
    }
}

#[test]
fn native_replay_retains_recheck_races_and_transient_faults() -> Result<()> {
    with_hook_database(async |pool| {
        let fixture = Fixture::new(pool).await?;
        let spool = fixture.spool(&envelope())?;
        let probe = Arc::new(Probe::default());
        let race = fixture.drain(Arc::new(MoveBeforeRecheck {
            pool: Arc::clone(&fixture.pool),
            admitted: fixture.dispatch(probe.clone()),
        }));
        assert_eq!(
            race.drain_once(HORIZON)
                .await
                .expect("refuse the race")
                .residue_hook_count,
            1
        );
        assert!(spool.exists());
        assert_eq!(
            race.drain_once(HORIZON)
                .await
                .expect("retry admission")
                .residue_hook_count,
            0
        );
        assert!(!spool.exists());
        assert_eq!(probe.calls.load(Ordering::Relaxed), 0);

        move_session(&fixture.pool, PROJECT).await?;
        let retry = Arc::new(Probe {
            fail_first: true,
            ..Probe::default()
        });
        let drain = fixture.drain(fixture.dispatch(retry.clone()));
        fixture.spool(&envelope())?;
        assert_eq!(
            drain
                .drain_once(HORIZON)
                .await
                .expect("retain after a transient failure")
                .residue_hook_count,
            1
        );
        assert_eq!(
            drain
                .drain_once(HORIZON)
                .await
                .expect("settle redelivery")
                .replayed,
            1
        );
        assert_eq!(retry.calls.load(Ordering::Relaxed), 2);
        Ok(())
    })
}

#[test]
fn native_replay_settles_once_with_admitted_scope_and_no_live_proof() -> Result<()> {
    with_hook_database(async |pool| {
        let fixture = Fixture::new(pool).await?;
        let adapter = fixture.adapter();
        let body = envelope();
        let outcome = adapter
            .replay_with(ENVELOPE, &body, binding(), |delivery, scope| {
                Box::pin(async move {
                    let scope_key = |(session, scope): (Uuid, HookMutationScope)| {
                        (session, scope.machine_id, scope.project_id)
                    };
                    assert_eq!(
                        scope.mutation_scope().map(scope_key),
                        binding().mutation_scope().map(scope_key)
                    );
                    assert_eq!(
                        delivery.platform_session_id.as_deref(),
                        Some(SESSION.to_string().as_str())
                    );
                    assert!(delivery.replayed);
                    assert!(delivery.peer.is_none());
                    assert!(delivery.verified_agent.is_none());
                    assert!(delivery.live_decision_id.is_none());
                    Ok(answer())
                })
            })
            .await;
        assert_eq!(outcome, DispatchOutcome::Settled);
        assert_eq!(
            adapter
                .replay_with(ENVELOPE, &body, binding(), |_, _| {
                    panic!("an answered envelope must not run again")
                })
                .await,
            DispatchOutcome::Settled
        );
        Ok(())
    })
}

struct CallbackDrop(Arc<AtomicBool>);

impl Drop for CallbackDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct WaitingReplay {
    adapter: InboxReplay,
    entered: Arc<Notify>,
    dropped: Arc<AtomicBool>,
    release: Option<Arc<Notify>>,
}

impl ReplayDispatch for WaitingReplay {
    fn dispatch<'a>(
        &'a self,
        id: &'a str,
        envelope: &'a Value,
        binding: ReplayBinding,
    ) -> BoxFut<'a, DispatchOutcome> {
        let entered = Arc::clone(&self.entered);
        let dropped = Arc::clone(&self.dropped);
        let release = self.release.clone();
        Box::pin(
            self.adapter
                .replay_with(id, envelope, binding, move |_, _| {
                    Box::pin(async move {
                        let _drop = CallbackDrop(dropped);
                        entered.notify_one();
                        if let Some(release) = release {
                            release.notified().await;
                            Ok(AdapterOutcome {
                                response: Map::new(),
                                evaluated: false,
                                credential: None,
                                hold: None,
                                notice: None,
                            })
                        } else {
                            std::future::pending().await
                        }
                    })
                }),
        )
    }
}

#[test]
fn native_drain_stops_before_serve_resources_close() -> Result<()> {
    with_hook_database(async |pool| {
        let fixture = Fixture::new(pool).await?;
        let spool = fixture.spool(&envelope())?;
        let entered = Arc::new(Notify::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let drain = fixture.drain(fixture.dispatch(Arc::new(WaitingReplay {
            adapter: fixture.adapter(),
            entered: Arc::clone(&entered),
            dropped: Arc::clone(&dropped),
            release: None,
        })));
        let pass = Arc::clone(&drain);
        let pass = tokio::spawn(async move { pass.drain_once(HORIZON).await });
        tokio::time::timeout(BARRIER_HARD_LIMIT, entered.notified()).await?;
        let mut served = served(fixture.home.path()).await;
        served.drain = Some(Arc::clone(&drain));
        tokio::time::timeout(BARRIER_HARD_LIMIT, shutdown(Some(served))).await?;
        assert!(
            dropped.load(Ordering::Acquire),
            "the replay callback is gone at serve shutdown"
        );
        assert!(pass.await?.is_err());
        assert!(spool.exists());
        assert!(drain.drain_once(HORIZON).await.is_err());
        fixture
            .pool
            .transaction::<_, TransactionError, _>(None, async |tx| {
                tx.query_one("SELECT 1", &[]).await?;
                Ok(())
            })
            .await?;
        Ok(())
    })
}

#[test]
fn startup_progress_answers_while_the_native_drain_is_parked() -> Result<()> {
    use std::collections::BTreeMap;
    use std::net::SocketAddr;

    use crate::front_door::{
        FrontDoor, FrontDoorState, auth::AuthState, health::BackendState, routes::RouteTable,
    };
    use crate::lifecycle::{
        recovery::{SlotOwner, SlotSpec, driver::RecoveryDriver},
        test_channel::ScriptedChannel,
        worker_handshake::{RunnerMode, WorkerSession},
    };
    use crate::startup::{family::StartupProgressFamily, progress::shared};
    use axum::{Router, extract::ConnectInfo, routing::any};
    use gobby_core::bootstrap::RunMode;
    use gobby_core::recovery_step::{BarrierOutcome, RecoveryProgress};

    const fn slot(slot: RecoverySlot, python_op: Option<&'static str>) -> SlotSpec {
        SlotSpec {
            slot,
            python_op,
            owner: SlotOwner::R3,
            census: &[],
            hub_only: false,
            node_only: false,
        }
    }
    const CLASSIFY: &str = "recovery.hook_barrier_classification";
    const READY: &str = "recovery.restart_recovery_ready";
    const ORDER: &[SlotSpec] = &[
        slot(RecoverySlot::HookInboxDrain, None),
        slot(RecoverySlot::HookBarrierClassification, Some(CLASSIFY)),
        slot(RecoverySlot::RecoveryReady, Some(READY)),
    ];
    with_hook_database(async |pool| {
        let fixture = Fixture::new(pool).await?;
        let spool = fixture.spool(&envelope())?;
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let drain = fixture.drain(fixture.dispatch(Arc::new(WaitingReplay {
            adapter: fixture.adapter(),
            entered: Arc::clone(&entered),
            dropped: Arc::clone(&dropped),
            release: Some(Arc::clone(&release)),
        })));
        let driver = RecoveryDriver::new(
            ORDER,
            vec![Registration {
                slot: RecoverySlot::HookInboxDrain,
                family: "hooks",
                timing: StepTiming::EveryStart,
                step: drain,
            }],
            Vec::new(),
            FamilyContext::unconfigured(),
            RecoveryProgress::new(),
            RunMode::Standalone,
            HORIZON,
        );
        // This focused order has no periodic monitors. Its registered drain still runs natively.
        driver.monitor_readiness.set_runner_mode(RunnerMode::Python);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let state = FrontDoorState::new(
            address,
            BackendState::Starting,
            Arc::new(AuthState::new(
                "test-secret".into(),
                None,
                Default::default(),
            )?),
        );
        let table = RouteTable::new(
            &[&StartupProgressFamily],
            &BTreeMap::from([("startup_progress".into(), RouteBackend::Native)]),
            &state,
        );
        let door = Arc::new(FrontDoor::new(state, table));
        let app = Router::new().fallback(any(
            move |ConnectInfo(peer): ConnectInfo<SocketAddr>, request| {
                let door = Arc::clone(&door);
                async move { door.handle(request, peer, false).await }
            },
        ));
        let server = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        );

        let row = shared();
        let round = driver.begin_round(row.as_ref());
        let mut session = WorkerSession::new(round.n).expect("nonzero fixture generation");
        let classified = serde_json::to_value(BarrierOutcome {
            settled: true,
            session_recovery_safe: true,
            excluded_session_ids: Vec::new(),
            queued_run_ids: Vec::new(),
            queued_session_ids: Vec::new(),
        })?;
        let mut channel =
            ScriptedChannel::replying([classified, json!(true)].into_iter().enumerate().map(
                |(index, result)| {
                    Ok(json!({
                        "protocol_version": 1,
                        "generation": round.n,
                        "operation_id": format!("{}:{}", round.n, index + 1),
                        "result": result,
                    })
                    .to_string()
                    .into_bytes())
                },
            ));
        let client = reqwest::Client::builder().no_proxy().build()?;
        let progress = || async {
            let response = client
                .get(format!("http://{address}/api/admin/startup-progress"))
                .send()
                .await?;
            ensure!(response.status() == reqwest::StatusCode::OK);
            let body: Value = serde_json::from_slice(&response.bytes().await?)?;
            Ok::<_, anyhow::Error>(body["restart_recovery_pending"].clone())
        };
        let exercise = async {
            let order = driver.run_order(&mut channel, &mut session, round, HORIZON, row.as_ref());
            tokio::pin!(order);
            tokio::select! {
                () = entered.notified() => {}
                result = &mut order => anyhow::bail!("the order ended before replay entered: {result:?}"),
            }
            let pending = tokio::select! {
                result = progress() => result?,
                result = &mut order => anyhow::bail!("the order ended during parked HTTP: {result:?}"),
            };
            assert_eq!(pending, json!(true));
            assert!(
                !dropped.load(Ordering::Acquire),
                "the callback is still suspended"
            );
            assert!(spool.exists(), "the dispatched envelope is still held");
            release.notify_one();
            let report = order
                .await
                .map_err(|error| anyhow::anyhow!("recovery failed: {error:?}"))?;
            assert!(report.failed.is_empty(), "{report:?}");
            assert_eq!(progress().await?, json!(false));
            assert!(!spool.exists(), "the envelope settled after release");
            Ok(())
        };
        tokio::select! {
            result = tokio::time::timeout(BARRIER_HARD_LIMIT, exercise) => result?,
            result = server => anyhow::bail!("the startup-progress listener stopped: {result:?}"),
        }
    })
}

#[test]
fn moved_bound_session_cannot_be_reused_or_restored_during_start() -> Result<()> {
    with_hook_database(async |pool| {
        let fixture = Fixture::new(pool).await?;
        let status = Arc::new(|_| {}) as gobby_sessions::mutate::StatusSink;
        let rows = HookRows::new(&fixture.pool, &status, None, HUB);
        let scope = binding().mutation_scope().context("bound delivery")?;
        move_session(&fixture.pool, OTHER_PROJECT).await?;
        let registration = || HookRegistration {
            external_id: EXTERNAL,
            source: "claude",
            project_id: Some(PROJECT),
            machine_id: Some(HUB),
            parent: RegistrationParent::Infer,
            transcript_path: Some("/fixture/new.jsonl"),
            git_branch: None,
            project_path: None,
            terminal_context: None,
            workflow_name: None,
            agent_depth: 0,
            sandbox_enabled: None,
        };
        assert_eq!(
            rows.register_bound_session(registration(), scope).await?,
            None
        );
        let row = rows.get(SESSION).await?.context("original session")?;
        assert_eq!(row.project_id, OTHER_PROJECT);
        assert!(row.transcript_path.is_none());
        move_session(&fixture.pool, PROJECT).await?;
        assert_eq!(
            rows.register_bound_session(registration(), scope).await?,
            Some(SESSION)
        );
        let row = rows.get(SESSION).await?.context("refreshed session")?;
        assert_eq!(row.transcript_path.as_deref(), Some("/fixture/new.jsonl"));
        Ok(())
    })
}

#[test]
fn bound_session_start_preserves_an_ended_session() -> Result<()> {
    with_hook_database(async |pool| {
        let fixture = Fixture::new(pool).await?;
        let parent = Uuid::new_v4();
        let run = Uuid::new_v4();
        fixture.pool.transaction::<_, TransactionError, _>(None, async |tx| {
            tx.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, session_type)
                 VALUES ($1, 'parent-fixture', $2, 'claude', $3, 'active', 2, 'terminal')",
                &[&parent, &HUB, &PROJECT],
            ).await?;
            tx.execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt)
                 VALUES ($1, $2, $3, 'claude', 'fixture')",
                &[&run, &HUB, &parent],
            ).await?;
            tx.execute(
                "UPDATE sessions SET status = 'expired', parent_session_id = $2, agent_run_id = $3,
                 workflow_name = 'original-flow', transcript_path = '/fixture/original.jsonl' WHERE id = $1",
                &[&SESSION, &parent, &run],
            ).await?;
            Ok(())
        }).await?;
        let status = Arc::new(|_| {}) as gobby_sessions::mutate::StatusSink;
        let rows = HookRows::new(&fixture.pool, &status, None, HUB);
        let scope = binding().mutation_scope().context("bound delivery")?;
        let result = rows
            .register_bound_session(
                HookRegistration {
                    external_id: EXTERNAL,
                    source: "claude",
                    project_id: Some(PROJECT),
                    machine_id: Some(HUB),
                    parent: RegistrationParent::Infer,
                    transcript_path: Some("/fixture/stale-replay.jsonl"),
                    git_branch: None,
                    project_path: None,
                    terminal_context: None,
                    workflow_name: Some("stale-flow"),
                    agent_depth: 0,
                    sandbox_enabled: None,
                },
                scope,
            )
            .await?;
        assert_eq!(result, Some(SESSION));
        let row = rows.get(SESSION).await?.context("ended session")?;
        assert_eq!(row.status.as_deref(), Some("expired"));
        assert_eq!(row.parent_session_id, Some(parent));
        assert_eq!(row.agent_run_id, Some(run));
        assert_eq!(row.workflow_name.as_deref(), Some("original-flow"));
        assert_eq!(
            row.transcript_path.as_deref(),
            Some("/fixture/original.jsonl")
        );
        Ok(())
    })
}

#[test]
fn moved_bound_session_cannot_carry_prepare_or_spend_receipts() -> Result<()> {
    with_hook_database(async |pool| {
        let fixture = Fixture::new(pool).await?;
        let store =
            HubReceiptPreparation::new(Arc::clone(&fixture.pool), Arc::new(chrono::Utc::now));
        let scope = binding().mutation_scope().context("bound delivery")?;
        let session = SESSION.to_string();
        let staged = StagedEffects::default();
        let request = ReceiptRequest {
            scope: EpochScope::Local,
            session_id: &session,
            envelope_id: ENVELOPE,
            agy_turn_budget: Some(AgyTurnBudget::Continue),
            staged_effects: &staged,
            skip_empty_receipt: false,
            finished_start: None,
        };
        let original = store
            .prepare_replay(
                ReceiptRequest {
                    envelope_id: "n-1767225600000-previous",
                    agy_turn_budget: None,
                    ..request
                },
                scope,
            )
            .await?
            .context("initial receipt")?;
        fixture
            .pool
            .transaction::<_, TransactionError, _>(None, async |tx| {
                tx.execute(
                    "UPDATE hook_receipt_effects SET state = 'released' WHERE session_id = $1",
                    &[&SESSION],
                )
                .await?;
                Ok(())
            })
            .await?;
        move_session(&fixture.pool, OTHER_PROJECT).await?;
        assert_eq!(
            store.prepare_replay(request, scope).await,
            Err(DispatchError::CallerScopeRefused)
        );
        // This storage-only shape bypasses carry-forward, so the write transaction must
        // reject the moved session independently before inserting the receipt or spending.
        assert_eq!(
            store
                .prepare_replay(
                    ReceiptRequest {
                        envelope_id: "live-direct-write-probe",
                        ..request
                    },
                    scope
                )
                .await,
            Err(DispatchError::CallerScopeRefused)
        );
        let (generations, spends) = fixture.pool.transaction::<_, TransactionError, _>(None, async |tx| {
            let rows = tx.query("SELECT delivery_generation FROM hook_receipt_effects WHERE session_id = $1", &[&SESSION]).await?;
            let generations = rows.into_iter().map(|row| row.try_get::<_, i32>(0)).collect::<Result<Vec<_>, _>>()?;
            let spends: i64 = tx.query_one("SELECT count(*) FROM hook_force_continue_budgets WHERE session_id = $1", &[&SESSION]).await?.try_get(0)?;
            Ok((generations, spends))
        }).await?;
        assert_eq!(
            generations,
            vec![i32::try_from(original.delivery_generation)?]
        );
        assert_eq!(spends, 0);
        move_session(&fixture.pool, PROJECT).await?;
        let valid = store
            .prepare_replay(request, scope)
            .await?
            .context("successful receipt")?;
        assert_eq!(valid.original_envelope_id, original.original_envelope_id);
        assert_eq!(valid.delivery_generation, original.delivery_generation + 1);
        let fresh = store
            .prepare_replay(
                ReceiptRequest {
                    envelope_id: "n-1767225600000-fresh",
                    ..request
                },
                scope,
            )
            .await?
            .context("fresh receipt from authorized replay")?;
        assert_eq!(fresh.force_continue_count, None);
        let spends: i64 = fixture
            .pool
            .transaction::<_, TransactionError, _>(None, async |tx| {
                let row = tx
                    .query_one(
                        "SELECT count(*) FROM hook_force_continue_budgets WHERE session_id = $1",
                        &[&SESSION],
                    )
                    .await?;
                Ok(row.try_get(0)?)
            })
            .await?;
        assert_eq!(spends, 0, "inbox replay never charges the session budget");
        Ok(())
    })
}

#[test]
fn after_receipt_pruning_inbox_replay_cannot_reset_or_charge_the_turn() -> Result<()> {
    with_hook_database(async |pool| {
        let fixture = Fixture::new(pool).await?;
        let store =
            HubReceiptPreparation::new(Arc::clone(&fixture.pool), Arc::new(chrono::Utc::now));
        let scope = binding().mutation_scope().context("bound delivery")?;
        let session = SESSION.to_string();
        let staged = StagedEffects::default();
        let start = ReceiptRequest {
            scope: EpochScope::Local,
            session_id: &session,
            envelope_id: "n-1767225600000-replay-start",
            agy_turn_budget: Some(AgyTurnBudget::Start),
            staged_effects: &staged,
            skip_empty_receipt: false,
            finished_start: None,
        };
        let charge = ReceiptRequest {
            envelope_id: "n-1767225600001-replay-charge",
            agy_turn_budget: Some(AgyTurnBudget::Continue),
            ..start
        };
        assert!(store.prepare(start).await?.is_some());
        assert_eq!(
            store
                .prepare(charge)
                .await?
                .and_then(|receipt| receipt.force_continue_count),
            Some(1)
        );
        let aged = fixture
            .pool
            .transaction::<_, TransactionError, _>(None, async |tx| {
                tx.execute(
                    "UPDATE hook_receipt_effects
                     SET state = 'acknowledged', transition_at = now() - interval '25 hours'
                     WHERE session_id = $1",
                    &[&SESSION],
                )
                .await
            })
            .await?;
        assert_eq!(aged, 2);
        let pruned =
            gobby_ingress::maintenance::prune_hook_receipts(&fixture.pool, chrono::Utc::now(), 10)
                .await?;
        assert_eq!((pruned.deleted, pruned.budgets_deleted), (2, 0));

        for request in [start, charge] {
            let replay = store
                .prepare_replay(request, scope)
                .await?
                .context("inbox receipt")?;
            assert_eq!(replay.force_continue_count, None);
            let used = fixture.pool.transaction::<_, TransactionError, _>(None, async |tx| {
                let row = tx.query_one(
                    "SELECT COALESCE(SUM(count), 0) FROM hook_force_continue_budgets WHERE session_id = $1",
                    &[&SESSION],
                ).await?;
                Ok(row.try_get::<_, i64>(0)?)
            }).await?;
            assert_eq!(
                used, 1,
                "no turn reset or spend after pruning the replayed origin"
            );
        }
        Ok(())
    })
}

#[test]
fn detached_timeout_drops_callback_before_releasing_claim() -> Result<()> {
    with_hook_database(async |pool| {
        let fixture = Fixture::new(pool).await?;
        let ledger = Ledger::new(fixture.inbox.clone());
        let body = envelope();
        let door = Door::default();
        let dropped = Arc::new(AtomicBool::new(false));
        let unblock = Arc::new(Notify::new());
        let replay = || Replay {
            ledger: &ledger,
            envelope_id: ENVELOPE,
            envelope: &body,
            hub: HUB,
            session: Some(SESSION),
            timeout: Duration::from_millis(100),
        };
        let callback_drop = Arc::clone(&dropped);
        let callback_unblock = Arc::clone(&unblock);
        let callback_pool = Arc::clone(&fixture.pool);
        assert_eq!(
            door.replay(replay(), move |_| Box::pin(async move {
                let _drop = CallbackDrop(callback_drop);
                callback_unblock.notified().await;
                move_session(&callback_pool, OTHER_PROJECT)
                    .await
                    .expect("write if polled after timeout");
                Ok(answer())
            }))
            .await,
            ReplayOutcome::AdapterTimeout
        );
        assert!(
            dropped.load(Ordering::Acquire),
            "timeout drops the callback before claim release"
        );
        assert!(!ledger.is_processed(ENVELOPE).await?);
        unblock.notify_one();
        let calls = Arc::new(AtomicUsize::new(0));
        let called = Arc::clone(&calls);
        assert_eq!(
            door.replay(replay(), move |_| Box::pin(async move {
                called.fetch_add(1, Ordering::Relaxed);
                Ok(answer())
            }))
            .await,
            ReplayOutcome::Settled
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let status = Arc::new(|_| {}) as gobby_sessions::mutate::StatusSink;
        let rows = HookRows::new(&fixture.pool, &status, None, HUB);
        assert_eq!(
            rows.get(SESSION)
                .await?
                .context("session still exists")?
                .project_id,
            PROJECT
        );
        Ok(())
    })
}
