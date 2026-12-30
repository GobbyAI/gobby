use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;

use super::*;
use crate::hook_handlers::session_start::admission::StartRowKind;
use crate::hook_handlers::test_support::{seed_run_owned_terminal, with_session_held};

#[cfg(unix)]
mod refused_start;
#[cfg(unix)]
mod reported_pane;

const SESSION: Uuid = Uuid::from_u128(1);
const MACHINE: Uuid = Uuid::from_u128(2);
const PROJECT: Uuid = Uuid::from_u128(3);
const USER: Uuid = Uuid::from_u128(4);
const TERMINAL: Uuid = Uuid::from_u128(5);

async fn binding_snapshot(store: &NativeTerminalStore) -> anyhow::Result<(Option<Uuid>, Value)> {
    let client = store.pool.get().await?;
    let row = client
        .query_one(
            "SELECT terminals.session_id, sessions.terminal_context
         FROM terminals CROSS JOIN sessions WHERE terminals.id = $1 AND sessions.id = $2",
            &[&TERMINAL, &SESSION],
        )
        .await?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

fn with_binding(
    state: State,
    holder: Option<Uuid>,
    reject_release: bool,
    test: impl AsyncFnOnce(NativeTerminalStore, StartRow, LocalCliProof) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    with_turns(state, holder, reject_release, Arc::default(), test)
}

fn with_turns(
    state: State,
    holder: Option<Uuid>,
    reject_release: bool,
    turns: Arc<RecordingTurns>,
    test: impl AsyncFnOnce(NativeTerminalStore, StartRow, LocalCliProof) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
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
    client.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ('{USER}', 'owner@example.test', 'Fixture', 'fixture');
         INSERT INTO machines (id, hostname, owner_user_id) VALUES ('{MACHINE}', 'fixture', '{USER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture');"
    ))?;
    client.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                               status, session_type, terminal_context)
         VALUES ($1, 'fixture', $2, 'codex', $3, 9, 'active', 'terminal', $4)",
        &[&SESSION, &MACHINE, &PROJECT, &stored_context()],
    )?;
    client.execute(
        "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id, session_id)
         VALUES ($1, 'native', 'gobby', $2, 'fixture', $3, $4, $5)",
        &[&TERMINAL, &state.as_str(), &MACHINE, &PROJECT, &holder],
    )?;
    if reject_release {
        client
            .batch_execute("ALTER TABLE terminals ADD CHECK (session_id IS NOT NULL) NOT VALID")?;
    }
    drop(client);
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-test-terminal-owner".into(),
                    acquire_timeout: Duration::from_secs(10),
                },
            )?;
            let store = NativeTerminalStore::new(Arc::new(pool), MACHINE, Arc::new(|_| {}), turns);
            let row = StartRow {
                id: SESSION,
                external_id: "fixture".into(),
                machine_id: MACHINE,
                project_id: PROJECT,
                source: gobby_workflows::event::SessionSource::Codex,
                kind: StartRowKind::Terminal,
                status: Some("active".into()),
            };
            test(store, row, live_proof()).await
        });
    database.teardown()?;
    result
}

fn live_proof() -> LocalCliProof {
    let pid = std::process::id();
    let birth = process_birth_identity(pid).expect("live fixture process birth");
    LocalCliProof { pid, birth }
}

fn cleared_context() -> Value {
    let proof = live_proof();
    json!({"parent_pid": proof.pid, "parent_create_time": proof.birth.created_at, "keep": true})
}

fn stored_context() -> Value {
    let mut context = cleared_context();
    context["gobby_terminal_id"] = json!(TERMINAL);
    context
}

async fn set_context(store: &NativeTerminalStore, context: &Value) -> anyhow::Result<()> {
    store
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET terminal_context = $2 WHERE id = $1",
            &[&SESSION, &context],
        )
        .await?;
    Ok(())
}

#[test]
fn evaluated_refusal_releases_binding_and_clears_context() -> anyhow::Result<()> {
    with_binding(
        State::Exited,
        Some(SESSION),
        false,
        async |store, row, proof| {
            let outcome = store
                .bind_verified(&row, TERMINAL, &proof)
                .await
                .expect("refusal");
            assert_eq!(outcome, TerminalBindOutcome::NoCandidate);
            assert_eq!(binding_snapshot(&store).await?, (None, cleared_context()));
            Ok(())
        },
    )
}

#[test]
fn evaluated_refusal_rolls_back_context_when_release_fails() -> anyhow::Result<()> {
    with_binding(
        State::Exited,
        Some(SESSION),
        true,
        async |store, row, proof| {
            assert!(store.bind_verified(&row, TERMINAL, &proof).await.is_err());
            assert_eq!(
                binding_snapshot(&store).await?,
                (Some(SESSION), stored_context())
            );
            Ok(())
        },
    )
}

#[test]
fn generic_refusal_preserves_matching_binding_and_context() -> anyhow::Result<()> {
    with_binding(
        State::Pending,
        Some(SESSION),
        false,
        async |store, row, _| {
            store
                .clear_refused(&row, &json!(TERMINAL))
                .await
                .expect("generic cleanup");
            assert_eq!(
                binding_snapshot(&store).await?,
                (Some(SESSION), stored_context())
            );
            Ok(())
        },
    )
}

async fn seed_lock_order_caller(
    store: &NativeTerminalStore,
    child: &StartRow,
) -> anyhow::Result<StartRow> {
    let caller = StartRow {
        id: Uuid::from_u128(7),
        external_id: "lock-order-caller".into(),
        ..child.clone()
    };
    store
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                               status, session_type)
         VALUES ($1, $2, $3, 'codex', $4, 10, 'active', 'terminal')",
            &[
                &caller.id,
                &caller.external_id,
                &caller.machine_id,
                &caller.project_id,
            ],
        )
        .await?;
    let pane = seed_run_owned_terminal(&store.pool, caller.id, child.id, TERMINAL).await?;
    assert_eq!(pane.project_id, child.project_id);
    assert_eq!(pane.machine_id, child.machine_id);
    Ok(caller)
}

#[test]
fn run_owned_refusal_locks_terminal_before_admitting_session() -> anyhow::Result<()> {
    with_binding(
        State::Pending,
        Some(SESSION),
        false,
        async |store, row, _| {
            seed_lock_order_caller(&store, &row).await?;
            let candidate = json!(TERMINAL);
            let clear = async {
                store
                    .clear_refused(&row, &candidate)
                    .await
                    .expect("generic refusal");
                Ok(())
            };
            let (pane_locked, ()) = with_session_held(&store.pool, row.id, TERMINAL, clear).await?;
            assert_eq!(
                binding_snapshot(&store).await?,
                (Some(row.id), cleared_context())
            );
            assert!(
                pane_locked,
                "generic refusal must lock the run-owned pane before the session"
            );
            Ok(())
        },
    )
}

#[test]
fn run_owned_reuse_locks_terminal_before_stale_session() -> anyhow::Result<()> {
    with_binding(
        State::Pending,
        Some(SESSION),
        false,
        async |store, old, proof| {
            let caller = seed_lock_order_caller(&store, &old).await?;
            let retained = json!({
                "gobby_terminal_id": TERMINAL,
                "parent_pid": proof.pid,
                "parent_create_time": proof.birth.created_at,
            });
            set_context(&store, &retained).await?;
            let stale = store
                .scan(&caller, context_reuse::SCAN_LIMIT)
                .await
                .expect("expiry scan")
                .into_iter()
                .find(|candidate| candidate.id == old.id)
                .expect("stale holder candidate");
            let expire = async {
                store
                    .expire_if_reused(&caller, stale, Some(TERMINAL), &proof)
                    .await
                    .expect("reuse expiry");
                Ok(())
            };
            let (pane_locked, ()) =
                with_session_held(&store.pool, old.id, TERMINAL, expire).await?;
            let status = store
                .pool
                .get()
                .await?
                .query_one(
                    "SELECT s.status, v.variables -> 'contested_terminal_expiry' ->> 'cause'
             FROM sessions s JOIN session_variables v ON v.session_id = s.id WHERE s.id = $1",
                    &[&old.id],
                )
                .await?;
            assert_eq!(status.try_get::<_, &str>(0)?, "expired");
            assert_eq!(status.try_get::<_, &str>(1)?, "context_reuse");
            assert_eq!(binding_snapshot(&store).await?, (Some(old.id), retained));
            assert!(
                pane_locked,
                "reuse expiry must lock the run-owned pane before the stale session"
            );
            Ok(())
        },
    )
}

#[test]
fn generic_refusal_clears_context_without_matching_binding() -> anyhow::Result<()> {
    with_binding(State::Pending, None, false, async |store, row, _| {
        store
            .clear_refused(&row, &json!(TERMINAL))
            .await
            .expect("generic cleanup");
        assert_eq!(binding_snapshot(&store).await?, (None, cleared_context()));
        Ok(())
    })
}

#[test]
fn evaluated_refusal_releases_binding_without_clearing_other_terminal_context() -> anyhow::Result<()>
{
    with_binding(
        State::Exited,
        Some(SESSION),
        false,
        async |store, row, proof| {
            let mut context = stored_context();
            context["gobby_terminal_id"] = json!(Uuid::from_u128(6));
            context["parent_create_time"] = json!(proof.birth.created_at.to_string());
            set_context(&store, &context).await?;
            let outcome = store
                .bind_verified(&row, TERMINAL, &proof)
                .await
                .expect("refusal");
            assert_eq!(outcome, TerminalBindOutcome::NoCandidate);
            assert_eq!(binding_snapshot(&store).await?, (None, context));
            Ok(())
        },
    )
}

#[test]
fn evaluated_refusal_preserves_binding_of_a_newer_cli() -> anyhow::Result<()> {
    with_binding(
        State::Exited,
        Some(SESSION),
        false,
        async |store, row, proof| {
            let mut newer = stored_context();
            newer["parent_pid"] = json!(proof.pid + 1);
            newer["parent_create_time"] = json!(proof.birth.created_at + 1.0);
            set_context(&store, &newer).await?;
            assert!(verify_live_cli(&proof).await.is_some());
            let outcome = store
                .bind_verified(&row, TERMINAL, &proof)
                .await
                .expect("stale refusal");
            assert_eq!(outcome, TerminalBindOutcome::NoCandidate);
            assert_eq!(binding_snapshot(&store).await?, (Some(SESSION), newer));
            Ok(())
        },
    )
}

#[test]
fn evaluated_refusal_preserves_binding_without_stored_cli_birth() -> anyhow::Result<()> {
    with_binding(
        State::Exited,
        Some(SESSION),
        false,
        async |store, row, proof| {
            let mut context = stored_context();
            context
                .as_object_mut()
                .unwrap()
                .remove("parent_create_time");
            set_context(&store, &context).await?;
            let outcome = store
                .bind_verified(&row, TERMINAL, &proof)
                .await
                .expect("refusal");
            assert_eq!(outcome, TerminalBindOutcome::NoCandidate);
            assert_eq!(binding_snapshot(&store).await?, (Some(SESSION), context));
            Ok(())
        },
    )
}

#[test]
fn reuse_expires_holder_without_birth_and_transfers_binding() -> anyhow::Result<()> {
    with_binding(
        State::Pending,
        Some(SESSION),
        false,
        async |store, old, proof| {
            let retained = json!({"gobby_terminal_id": TERMINAL, "parent_pid": proof.pid});
            set_context(&store, &retained).await?;
            assert_eq!(binding_snapshot(&store).await?, (Some(old.id), retained));

            let caller = StartRow {
                id: Uuid::from_u128(7),
                external_id: "reuse-caller".into(),
                ..old.clone()
            };
            store.pool.get().await?.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                   status, session_type)
             VALUES ($1, $2, $3, 'codex', $4, 10, 'active', 'terminal')",
            &[&caller.id, &caller.external_id, &caller.machine_id, &caller.project_id],
        ).await?;
            let candidate = store
                .scan(&caller, context_reuse::SCAN_LIMIT)
                .await
                .expect("expiry scan")
                .into_iter()
                .find(|candidate| candidate.id == old.id)
                .expect("old holder candidate");
            let expired = store
                .pool
                .transaction(None, async |tx| -> anyhow::Result<_> {
                    Ok(context_reuse::expire(
                        tx,
                        scope(&caller),
                        candidate,
                        async || {
                            Ok(Some(VerifiedContext {
                                terminal: Some(TERMINAL),
                                tty: None,
                                pid: proof.pid,
                                started_at: proof.birth.created_at,
                            }))
                        },
                        store.status.clone(),
                    )
                    .await?)
                })
                .await?;
            assert!(expired);

            let outcome = store
                .pool
                .transaction(None, async |tx| -> anyhow::Result<_> {
                    let expired = tx.query_one(
                "SELECT s.status, v.variables -> 'contested_terminal_expiry' ->> 'cause'
                 FROM sessions s JOIN session_variables v ON v.session_id = s.id WHERE s.id = $1",
                &[&old.id],
            ).await?;
                    assert_eq!(expired.try_get::<_, Option<&str>>(0)?, Some("expired"));
                    assert_eq!(
                        expired.try_get::<_, Option<&str>>(1)?,
                        Some("context_reuse")
                    );
                    assert!(
                        !held_by_other(tx, old.id, caller.project_id, caller.machine_id).await?
                    );
                    Ok(session_binding::bind_session(
                        tx,
                        TERMINAL,
                        caller.id,
                        caller.project_id,
                        Some(old.id),
                    )
                    .await?)
                })
                .await?;
            assert!(matches!(
                outcome,
                session_binding::BindOutcome::Bound { .. }
            ));
            assert_eq!(binding_snapshot(&store).await?.0, Some(caller.id));
            Ok(())
        },
    )
}

#[test]
fn unavailable_locked_proof_preserves_matching_binding_and_context() -> anyhow::Result<()> {
    with_binding(
        State::Pending,
        Some(SESSION),
        false,
        async |store, row, proof| {
            let outcome = store
                .bind_verified(&row, TERMINAL, &proof)
                .await
                .expect("unavailable proof");
            assert_eq!(outcome, TerminalBindOutcome::NoCandidate);
            assert_eq!(
                binding_snapshot(&store).await?,
                (Some(SESSION), stored_context())
            );
            Ok(())
        },
    )
}

/// A live CLI with its own session and controlling terminal, as a pane's shell runs.
#[cfg(unix)]
struct PaneCli {
    child: std::process::Child,
    _controller: std::os::fd::OwnedFd,
    host_stamp: f64,
}

#[cfg(unix)]
impl PaneCli {
    fn spawn() -> anyhow::Result<Self> {
        use std::os::fd::{FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;

        let (mut master, mut slave) = (-1, -1);
        // SAFETY: the descriptors are output parameters and the optional pointers may be null.
        let opened = unsafe {
            libc::openpty(
                &raw mut master,
                &raw mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if opened < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: openpty succeeded and both file descriptors are newly owned.
        let (controller, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        let mut command = std::process::Command::new("/bin/sleep");
        command.arg("120").stdin(std::process::Stdio::from(slave));
        // SAFETY: the child only sets its session and controlling terminal; neither call
        // touches the parent's memory or locks.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0
                    || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        let host_stamp = chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0;
        Ok(Self {
            child,
            _controller: controller,
            host_stamp,
        })
    }

    fn proof(&self) -> anyhow::Result<LocalCliProof> {
        let pid = self.child.id();
        let birth = process_birth_identity(pid)
            .ok_or_else(|| anyhow::anyhow!("the pane CLI has no process birth"))?;
        Ok(LocalCliProof { pid, birth })
    }
}

#[cfg(unix)]
impl Drop for PaneCli {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn set_status(store: &NativeTerminalStore, status: &str) -> anyhow::Result<()> {
    store
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET status = $2 WHERE id = $1",
            &[&SESSION, &status],
        )
        .await?;
    Ok(())
}

/// `row`, as a start selected it over its expired row.
fn expired(row: &StartRow) -> StartRow {
    StartRow {
        status: Some("expired".into()),
        ..row.clone()
    }
}

/// N3 (RED 5376, PASS guard), valid proof. The ordinary `bind_verified` stays active-only: a CLI
/// whose pane verifies binds nothing to an expired row it was not told to accept, and writes
/// nothing. Only the separate entry point for a row the start accepted may bind it (plan
/// 5376/5377, K3). The active control binds the same pane.
#[test]
#[cfg(unix)]
fn verified_pane_binds_nothing_to_an_unaccepted_expired_row() -> anyhow::Result<()> {
    with_binding(State::Pending, None, false, async |store, row, _| {
        let cli = PaneCli::spawn()?;
        let proof = cli.proof()?;
        let process = json!({"pgid": proof.pid, "start_time": cli.host_stamp});
        store
            .pool
            .get()
            .await?
            .execute(
                "UPDATE terminals SET process = $2 WHERE id = $1",
                &[&TERMINAL, &process],
            )
            .await?;
        let context = json!({
            "parent_pid": proof.pid,
            "parent_create_time": proof.birth.created_at,
            "gobby_terminal_id": TERMINAL,
        });
        set_context(&store, &context).await?;
        set_status(&store, "expired").await?;
        let outcome = store
            .bind_verified(&expired(&row), TERMINAL, &proof)
            .await
            .expect("expired row");
        assert_eq!(outcome, TerminalBindOutcome::NoCandidate);
        assert_eq!(binding_snapshot(&store).await?, (None, context.clone()));

        set_status(&store, "active").await?;
        let outcome = store
            .bind_verified(&row, TERMINAL, &proof)
            .await
            .expect("active control");
        assert_eq!(
            outcome,
            TerminalBindOutcome::Bound,
            "the active control binds"
        );
        Ok(())
    })
}

/// N3 (RED 5376, PASS guard), refused proof. The pane has exited while this live CLI names it, so
/// its proof is refused; on an unaccepted expired row the ordinary `bind_verified` neither
/// releases the pane nor clears the row's stored terminal id. The active control releases and
/// clears both, as `evaluated_refusal_releases_binding_and_clears_context` pins.
#[test]
fn refused_pane_leaves_an_unaccepted_expired_row_unchanged() -> anyhow::Result<()> {
    with_binding(
        State::Exited,
        Some(SESSION),
        false,
        async |store, row, proof| {
            set_status(&store, "expired").await?;
            let outcome = store
                .bind_verified(&expired(&row), TERMINAL, &proof)
                .await
                .expect("expired row");
            assert_eq!(outcome, TerminalBindOutcome::NoCandidate);
            assert_eq!(
                binding_snapshot(&store).await?,
                (Some(SESSION), stored_context())
            );

            set_status(&store, "active").await?;
            store
                .bind_verified(&row, TERMINAL, &proof)
                .await
                .expect("active control");
            assert_eq!(
                binding_snapshot(&store).await?,
                (None, cleared_context()),
                "the active control releases the pane"
            );
            Ok(())
        },
    )
}

#[test]
fn host_shell_stamp_allows_post_spawn_delay_but_rejects_pid_reuse() {
    let kernel_birth = 1_700_000_000.237_109;
    let host_stamp = 1_700_000_000.244_811;
    assert!(shell_birth_matches_host_stamp(kernel_birth, host_stamp));
    assert!(!shell_birth_matches_host_stamp(
        host_stamp + 0.001,
        host_stamp
    ));
    assert!(!shell_birth_matches_host_stamp(
        host_stamp - 1.0,
        host_stamp
    ));
}

#[test]
fn linux_clock_correction_checks_the_whole_boot_offset() {
    let coarse_boot = 1_699_999_000.0;
    let elapsed = 2_000.0;
    let realtime = coarse_boot + elapsed + 0.995;
    let stamp = 1_700_000_000.244_811;
    let coarse_birth = 1_699_999_999.242_109;
    let corrected = corrected_shell_birth(
        coarse_birth,
        coarse_boot,
        realtime,
        elapsed,
        realtime + 0.000_001,
    )
    .expect("agreeing boot offset");
    assert!(!shell_birth_matches_host_stamp(coarse_birth, stamp));
    assert!(shell_birth_matches_host_stamp(corrected, stamp));
    let reused = corrected_shell_birth(
        coarse_birth + 0.02,
        coarse_boot,
        realtime,
        elapsed,
        realtime + 0.000_001,
    )
    .expect("agreeing boot offset");
    assert!(!shell_birth_matches_host_stamp(reused, stamp));
    let boundary = coarse_boot + elapsed + 1.0;
    assert_eq!(
        corrected_shell_birth(
            coarse_birth,
            coarse_boot,
            boundary - 0.000_001,
            elapsed,
            boundary,
        ),
        None
    );
    assert_eq!(
        corrected_shell_birth(
            coarse_birth,
            coarse_boot,
            realtime,
            elapsed,
            realtime - 0.000_001,
        ),
        None
    );
}

/// Workspace ports that report each pane the store asks to announce, and know no pane.
struct AnnouncedPanes(tokio::sync::mpsc::UnboundedSender<Uuid>);

impl gobby_terminals::WorkspaceReadPorts for AnnouncedPanes {
    fn publish(&self, _: &str, _: gobby_terminals::WorkspaceEventScope<'_>, _: Value) {}

    fn read(
        &self,
        _: gobby_terminals::WorkspaceReadSelection,
        _: bool,
    ) -> BoxFut<'_, Result<gobby_terminals::WorkspaceReadSnapshot, gobby_terminals::WorkspaceOpError>>
    {
        panic!("a label announcement reads no snapshot")
    }

    fn pane(
        &self,
        pane: Uuid,
    ) -> BoxFut<'_, Result<Option<(String, Value)>, gobby_terminals::WorkspaceOpError>> {
        self.0
            .send(pane)
            .expect("the test reads every announcement");
        Box::pin(async { Ok(None) })
    }
}

/// The pane a committed rebind cleared is announced once, after the commit. A rolled-back
/// rebind, a bind that cleared nothing and a refused bind announce nothing
/// (`runner_broadcasting.py:142-163`).
#[test]
fn a_committed_rebind_announces_the_cleared_pane_once() -> anyhow::Result<()> {
    const CLEARED: Uuid = Uuid::from_u128(0x4560);
    const ROLLED_BACK: Uuid = Uuid::from_u128(0x4561);
    with_binding(State::Pending, None, false, async |store, _, _| {
        let (asked, mut announced) = tokio::sync::mpsc::unbounded_channel();
        let reader = WorkspaceRead::new(Arc::new(AnnouncedPanes(asked)));
        let store = store.announcing_labels(Arc::new(reader));
        let pool = Arc::clone(&store.pool);

        pool.transaction(None, async |tx| -> anyhow::Result<()> {
            store.announce_cleared(
                tx,
                &session_binding::BindOutcome::Bound {
                    cleared_pane: Some(CLEARED),
                },
            );
            tokio::task::yield_now().await;
            assert!(
                announced.try_recv().is_err(),
                "nothing is announced before the commit"
            );
            Ok(())
        })
        .await?;
        let first = tokio::time::timeout(Duration::from_secs(5), announced.recv()).await;
        assert_eq!(
            first.ok().flatten(),
            Some(CLEARED),
            "the commit announces the pane"
        );

        let rolled_back = pool
            .transaction(None, async |tx| -> anyhow::Result<()> {
                store.announce_cleared(
                    tx,
                    &session_binding::BindOutcome::Bound {
                        cleared_pane: Some(ROLLED_BACK),
                    },
                );
                anyhow::bail!("the rebind rolls back after it cleared the label")
            })
            .await;
        assert!(rolled_back.is_err());
        for outcome in [
            session_binding::BindOutcome::Bound { cleared_pane: None },
            session_binding::BindOutcome::Refused,
        ] {
            pool.transaction(None, async |tx| -> anyhow::Result<()> {
                store.announce_cleared(tx, &outcome);
                Ok(())
            })
            .await?;
        }
        drop(store);
        let next = tokio::time::timeout(Duration::from_secs(5), announced.recv())
            .await
            .expect("the announcement channel closes after dropping the store");
        assert_eq!(next, None, "only the committed clear is announced, once");
        Ok(())
    })
}

/// A turn composer that records each clear submit's binding and answers every other op
/// with success. The corpus replay uses it as an inert composer.
#[derive(Default)]
pub(crate) struct RecordingTurns {
    clear_submits: std::sync::Mutex<Vec<ClearSubmit>>,
    raised_at: std::sync::Mutex<Vec<DateTime<Utc>>>,
}

/// A recorded binding: session, machine, project, source, external id.
type ClearSubmit = (Uuid, Uuid, Uuid, String, String);

impl RecordingTurns {
    fn clear_submits(&self) -> Vec<ClearSubmit> {
        self.clear_submits.lock().unwrap().clone()
    }
}

mod recording_turns {
    use chrono::{DateTime, Utc};
    use gobby_agents::turn::{ResumedTool, TurnEvidence, TurnTransition};
    use gobby_terminals::composer_ledger::BlockReason;
    use gobby_workflows::event::{TurnDisposition, WaitKind, WaitResolution};

    use super::{BoxFut, RecordingTurns, TurnComposer};
    use crate::hook_handlers::composer::provider_recovery::WakeBinding;

    fn done<'a>() -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    impl TurnComposer for RecordingTurns {
        fn submitted<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: DateTime<Utc>,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done()
        }

        fn queued_submitted<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: DateTime<Utc>,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done()
        }

        fn clear_submit<'a>(
            &'a self,
            binding: WakeBinding<'a>,
            at: DateTime<Utc>,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            self.raised_at.lock().unwrap().push(at);
            self.clear_submits.lock().unwrap().push((
                binding.session,
                binding.scope.machine_id,
                binding.scope.project_id,
                binding.source.to_owned(),
                binding.external_id.to_owned(),
            ));
            done()
        }

        fn open_wait<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
            done()
        }

        fn close_wait<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: WaitResolution,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done()
        }

        fn hold<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: BlockReason,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done()
        }

        fn begin<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: TurnEvidence,
        ) -> BoxFut<'a, anyhow::Result<Option<TurnTransition>>> {
            Box::pin(async { Ok(None) })
        }

        fn resume<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: TurnEvidence,
            _: Option<ResumedTool>,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done()
        }

        fn end<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: TurnDisposition,
            _: TurnEvidence,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done()
        }

        fn enter<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: WaitKind,
            _: &'a str,
            _: TurnEvidence,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done()
        }

        fn resolve<'a>(
            &'a self,
            _: WakeBinding<'a>,
            _: &'a str,
            _: WaitResolution,
            _: TurnEvidence,
        ) -> BoxFut<'a, anyhow::Result<()>> {
            done()
        }

        fn generation<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<Option<i64>>> {
            Box::pin(async { Ok(None) })
        }
    }
}

/// R12a (#26898, SM9): a clear submit that passes the bound-row recheck reaches the turn
/// composer exactly once, with the admitted row's binding.
#[test]
fn clear_submit_reaches_the_turn_composer_once_after_the_recheck() -> anyhow::Result<()> {
    let turns = Arc::new(RecordingTurns::default());
    with_turns(
        State::Pending,
        Some(SESSION),
        false,
        Arc::clone(&turns),
        async |store, row, _| {
            let store = store.raised_at(DateTime::UNIX_EPOCH);
            store.record_bound_submit(&row).await.expect("clear submit");
            Ok(())
        },
    )?;
    assert_eq!(
        *turns.raised_at.lock().unwrap(),
        [DateTime::<Utc>::UNIX_EPOCH],
        "the record carries the time of the hook, not of its delivery"
    );
    assert_eq!(
        turns.clear_submits(),
        [(
            SESSION,
            MACHINE,
            PROJECT,
            "codex".to_owned(),
            "fixture".to_owned()
        )]
    );
    Ok(())
}

/// R12a (#26898, SM9): a clear submit that fails the recheck never reaches the turn composer:
/// no live terminal, a terminal that is no longer bindable, or a row that is not admitted.
#[test]
fn clear_submit_skips_the_turn_composer_when_the_recheck_fails() -> anyhow::Result<()> {
    for (state, holder, admitted) in [
        (State::Pending, None, true),
        (State::Exited, Some(SESSION), true),
        (State::Pending, Some(SESSION), false),
    ] {
        let turns = Arc::new(RecordingTurns::default());
        with_turns(
            state,
            holder,
            false,
            Arc::clone(&turns),
            async |store, mut row, _| {
                if !admitted {
                    row.external_id = "superseded".into();
                }
                store.record_bound_submit(&row).await.expect("clear submit");
                Ok(())
            },
        )?;
        assert!(
            turns.clear_submits().is_empty(),
            "{state:?} {holder:?} admitted={admitted}"
        );
    }
    Ok(())
}
