//! The proof of a reported pane, and what may change between the proof and its use. The CLIs are
//! real processes on pseudo-terminals of their own; only the timing of the kernel reads is staged.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};

use gobby_core::process_identity::table::{EnvironmentMatch, TerminalFacts};
use gobby_terminals::native_seat::{ProbeError, SeatProbe};
use serde_json::Map;

use super::super::reported_pane::{PaneProbe, PaneProof};
use super::*;
use crate::native_seat_repair::SystemProbe;

const LIMIT_KEY: &str = "hooks.terminal_probe_timeout_ms";
const PANE_REF: &str = "0:10:1:0";
const NEWER: Uuid = Uuid::from_u128(6);

/// The host's process table, which counts its reads and holds the first one back.
struct StagedProbe {
    reads: AtomicUsize,
    before_first: Box<dyn Fn() + Send + Sync>,
}

impl StagedProbe {
    fn new(before_first: impl Fn() + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            reads: AtomicUsize::new(0),
            before_first: Box::new(before_first),
        })
    }

    fn read(&self) -> SystemProbe {
        if self.reads.fetch_add(1, Ordering::SeqCst) == 0 {
            (self.before_first)();
        }
        SystemProbe
    }
}

impl SeatProbe for StagedProbe {
    fn start_time(&self, pid: u32) -> Result<f64, ProbeError> {
        self.read().start_time(pid)
    }

    fn name(&self, pid: u32) -> Result<String, ProbeError> {
        self.read().name(pid)
    }

    fn argv_has(&self, pid: u32, argument: &str) -> Result<bool, ProbeError> {
        self.read().argv_has(pid, argument)
    }

    fn environment_match(&self, pid: u32, name: &str, expected: &str) -> EnvironmentMatch {
        self.read().environment_match(pid, name, expected)
    }

    fn environment_value(&self, pid: u32, name: &str) -> Result<Option<String>, ProbeError> {
        self.read().environment_value(pid, name)
    }

    fn ancestors(&self, pid: u32) -> Result<Vec<u32>, ProbeError> {
        self.read().ancestors(pid)
    }

    fn terminal_facts(&self, pid: u32) -> Result<TerminalFacts, ProbeError> {
        self.read().terminal_facts(pid)
    }
}

/// The largest configurable limit, so that a loaded test host does not run into it.
fn patient(probe: Arc<StagedProbe>) -> PaneProbe {
    PaneProbe::configured(probe, &limit(1000))
}

fn limit(milliseconds: u64) -> Map<String, Value> {
    Map::from_iter([(LIMIT_KEY.to_owned(), json!(milliseconds))])
}

fn scope() -> HookMutationScope {
    HookMutationScope {
        machine_id: MACHINE,
        project_id: PROJECT,
    }
}

/// What a hook of `cli` reports when its environment names `TERMINAL`.
pub(super) fn reported(cli: &LocalCliProof) -> Map<String, Value> {
    let mut context = unnamed(cli);
    context.insert("gobby_terminal_id".into(), json!(TERMINAL));
    context.insert("gobby_pane_ref".into(), json!(PANE_REF));
    context.insert("term_program".into(), json!("fixture-terminal"));
    context
}

/// The row of `cli` before it reported a pane.
fn unnamed(cli: &LocalCliProof) -> Map<String, Value> {
    Map::from_iter([
        ("parent_pid".into(), json!(cli.pid)),
        ("parent_create_time".into(), json!(cli.birth.created_at)),
    ])
}

/// Records `shell` as the process of `TERMINAL`, its stamp moved by `shift` seconds.
pub(super) async fn run_in_pane(
    store: &NativeTerminalStore,
    shell: &PaneCli,
    shift: f64,
) -> anyhow::Result<()> {
    let process = json!({"pgid": shell.child.id(), "start_time": shell.host_stamp + shift});
    store
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET process = $2 WHERE id = $1",
            &[&TERMINAL, &process],
        )
        .await?;
    Ok(())
}

/// Asserts the pane keys of the session's row and that `TERMINAL` is bound to `holder`. The other
/// reported keys are merged in every case.
async fn assert_pane_keys(
    store: &NativeTerminalStore,
    expected: Option<(Uuid, &str)>,
    holder: Option<Uuid>,
    case: &str,
) -> anyhow::Result<()> {
    let (bound, context) = binding_snapshot(store).await?;
    assert_eq!(
        context.get("gobby_terminal_id"),
        expected.map(|(id, _)| json!(id)).as_ref(),
        "{case}"
    );
    assert_eq!(
        context.get("gobby_pane_ref"),
        expected.map(|(_, pane)| json!(pane)).as_ref(),
        "{case}"
    );
    assert_eq!(context["term_program"], json!("fixture-terminal"), "{case}");
    assert_eq!(bound, holder, "{case}");
    Ok(())
}

/// Row 11. A probe that outlasts its limit is unreadable: a stored pane stays, an unstored one is
/// not added, and the hook does not wait for the kernel.
#[test]
fn a_probe_over_its_limit_changes_neither_key() -> anyhow::Result<()> {
    with_binding(State::Pending, None, false, async |store, _, _| {
        let (shell, background) = (PaneCli::spawn()?, PaneCli::spawn()?);
        run_in_pane(&store, &shell, 0.0).await?;
        let cli = background.proof()?;
        for (case, before, expected) in [
            ("stored", reported(&cli), Some((TERMINAL, PANE_REF))),
            ("unstored", unnamed(&cli), None),
        ] {
            set_context(&store, &Value::Object(before)).await?;
            let (release, gate) = channel::<()>();
            let gate: Mutex<Receiver<()>> = Mutex::new(gate);
            // Bounded, so that a probe without a limit fails here and does not hang.
            let probe = StagedProbe::new(move || {
                let _ = gate
                    .lock()
                    .expect("one reader")
                    .recv_timeout(Duration::from_secs(5));
            });
            let probe = PaneProbe::configured(probe, &limit(50));

            let probed = store
                .probe_pane(&probe, SESSION, TERMINAL, Some(background.proof()?))
                .await?
                .expect("an unbound pane is probed");
            assert_eq!(probed.proof, PaneProof::Unreadable, "{case}");
            store
                .backfill_probed(SESSION, scope(), &reported(&cli), probed)
                .await?;
            drop(release);

            assert_pane_keys(&store, expected, None, case).await?;
        }
        Ok(())
    })
}

/// Row 11. The configured limit is the one in force, and without one it is 100 ms.
#[test]
fn the_configured_limit_is_the_one_in_force() -> anyhow::Result<()> {
    with_binding(State::Pending, None, false, async |store, _, _| {
        let (shell, background) = (PaneCli::spawn()?, PaneCli::spawn()?);
        run_in_pane(&store, &shell, 0.0).await?;
        for (values, expected) in [
            (limit(1000), PaneProof::Different),
            (Map::new(), PaneProof::Unreadable),
        ] {
            let slow = StagedProbe::new(|| std::thread::sleep(Duration::from_millis(200)));

            let probed = store
                .probe_pane(
                    &PaneProbe::configured(slow, &values),
                    SESSION,
                    TERMINAL,
                    Some(background.proof()?),
                )
                .await?
                .expect("an unbound pane is probed");

            assert_eq!(probed.proof, expected, "{values:?}");
        }
        Ok(())
    })
}

/// While as many probes hang as `hooks.terminal_probe_max_threads` allows, the next one starts no
/// thread. The number is fixed once per process, and nextest runs every test in its own.
#[test]
fn hanging_probes_start_no_more_threads_than_configured() -> anyhow::Result<()> {
    with_binding(State::Pending, None, false, async |store, _, _| {
        let (shell, background) = (PaneCli::spawn()?, PaneCli::spawn()?);
        run_in_pane(&store, &shell, 0.0).await?;
        let mut values = limit(50);
        values.insert("hooks.terminal_probe_max_threads".to_owned(), json!(2));
        let (release, gate) = channel::<()>();
        let gate = Arc::new(Mutex::new(gate));
        for (probe_number, started) in [(1, true), (2, true), (3, false)] {
            let gate = Arc::clone(&gate);
            let hanging = StagedProbe::new(move || {
                let _ = gate
                    .lock()
                    .expect("no reader panics")
                    .recv_timeout(Duration::from_secs(5));
            });

            let probed = store
                .probe_pane(
                    &PaneProbe::configured(Arc::clone(&hanging) as Arc<dyn SeatProbe>, &values),
                    SESSION,
                    TERMINAL,
                    Some(background.proof()?),
                )
                .await?
                .expect("an unbound pane is probed");

            assert_eq!(probed.proof, PaneProof::Unreadable, "probe {probe_number}");
            assert_eq!(
                hanging.reads.load(Ordering::SeqCst) > 0,
                started,
                "probe {probe_number}"
            );
        }
        drop(release);
        Ok(())
    })
}

/// Row 11. A session bound to the pane it reports costs no probe, and any other pane does.
#[test]
fn a_bound_pane_is_not_probed() -> anyhow::Result<()> {
    with_binding(State::Pending, Some(SESSION), false, async |store, _, _| {
        let shell = PaneCli::spawn()?;
        run_in_pane(&store, &shell, 0.0).await?;
        let probe = StagedProbe::new(|| {});
        let limited = patient(Arc::clone(&probe));

        let bound = store
            .probe_pane(&limited, SESSION, TERMINAL, Some(shell.proof()?))
            .await?;
        assert!(bound.is_none(), "bound already");
        assert_eq!(probe.reads.load(Ordering::SeqCst), 0);

        let other = store
            .probe_pane(&limited, NEWER, TERMINAL, Some(shell.proof()?))
            .await?;
        assert!(other.is_some(), "another session");
        assert!(probe.reads.load(Ordering::SeqCst) > 0);
        Ok(())
    })
}

/// Row 13. A CLI sits in one pane. The transaction that binds the proven one also releases the
/// session's other open pane, whose real owner is refused while this session holds it. A pane an
/// agent run owns stays, and so does every pane without a proof.
#[test]
fn a_proven_pane_releases_the_sessions_other_open_pane() -> anyhow::Result<()> {
    #[derive(Clone, Copy, Debug)]
    enum Via {
        Hook,
        UnprovenHook,
        Start,
    }
    const OLDER: Uuid = Uuid::from_u128(7);
    const RUN: Uuid = Uuid::from_u128(8);
    let (bound, held) = (Some(SESSION), Some(SESSION));
    with_binding(State::Pending, None, false, async |store, row, _| {
        let shell = PaneCli::spawn()?;
        run_in_pane(&store, &shell, 0.0).await?;
        store
            .pool
            .get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO agent_runs (id, parent_session_id, machine_id, provider, prompt)
                 VALUES ('{RUN}', '{SESSION}', '{MACHINE}', 'claude', 'fixture');
                 INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                        project_id, locator, locator_key, host_epoch)
                 VALUES ('{OLDER}', 'native', 'gobby', 'live', 'older', '{MACHINE}',
                         '{PROJECT}', '{{}}', 'older', 'fixture');"
            ))
            .await?;
        let mut seen: Vec<(String, Option<Uuid>, Option<Uuid>)> = Vec::new();
        let mut expected = Vec::new();
        for (via, owner, proven_pane, older_pane) in [
            (Via::Hook, None, bound, None),
            (Via::Hook, Some(RUN), bound, held),
            (Via::UnprovenHook, None, None, held),
            (Via::Start, None, bound, None),
            (Via::Start, Some(RUN), bound, held),
        ] {
            let case = format!("{via:?}, run-owned: {}", owner.is_some());
            let cli = shell.proof()?;
            let client = store.pool.get().await?;
            client
                .execute(
                    "UPDATE terminals SET session_id = CASE WHEN id = $1 THEN $2::uuid END,
                                          agent_run_id = CASE WHEN id = $1 THEN $3::uuid END",
                    &[&OLDER, &SESSION, &owner],
                )
                .await?;
            drop(client);
            match via {
                Via::Hook | Via::UnprovenHook => {
                    set_context(&store, &Value::Object(unnamed(&cli))).await?;
                    let incoming = reported(&cli);
                    let peer = matches!(via, Via::Hook).then_some(cli);
                    let probed = store
                        .probe_pane(&patient(StagedProbe::new(|| {})), SESSION, TERMINAL, peer)
                        .await?
                        .expect("an unbound pane is probed");
                    store
                        .backfill_probed(SESSION, scope(), &incoming, probed)
                        .await?;
                }
                Via::Start => {
                    set_context(&store, &Value::Object(reported(&cli))).await?;
                    store
                        .bind_verified(&row, TERMINAL, &cli)
                        .await
                        .expect("a verified start");
                }
            }
            let client = store.pool.get().await?;
            let holders = client
                .query_one(
                    "SELECT (SELECT session_id FROM terminals WHERE id = $1),
                            (SELECT session_id FROM terminals WHERE id = $2)",
                    &[&TERMINAL, &OLDER],
                )
                .await?;
            seen.push((case.clone(), holders.try_get(0)?, holders.try_get(1)?));
            expected.push((case, proven_pane, older_pane));
        }
        assert_eq!(
            seen, expected,
            "case, holder of the proven, of the older pane"
        );
        Ok(())
    })
}

/// Row 12. The proof counts only for the row and the shell it was made of. The unchanged cases
/// show that each proof would otherwise act.
#[test]
fn a_change_between_proof_and_transaction_voids_the_proof() -> anyhow::Result<()> {
    #[derive(Clone, Copy, Debug)]
    enum Change {
        Nothing,
        CallerExited,
        PaneBound,
        RowNamesAnotherPane,
        ShellStamp,
    }
    const NEWER_REF: &str = "0:3:0:0";
    let stored = Some((TERMINAL, PANE_REF));
    let newer = Some((NEWER, NEWER_REF));
    with_binding(State::Pending, None, false, async |store, _, _| {
        for (own_pane, change, expected, holder) in [
            (false, Change::CallerExited, stored, None),
            (false, Change::PaneBound, stored, Some(SESSION)),
            (false, Change::RowNamesAnotherPane, newer, None),
            (false, Change::ShellStamp, stored, None),
            (true, Change::ShellStamp, None, None),
            (true, Change::Nothing, stored, Some(SESSION)),
            (false, Change::Nothing, None, None),
        ] {
            let case = format!("own pane: {own_pane}, {change:?}");
            let (shell, mut background) = (PaneCli::spawn()?, PaneCli::spawn()?);
            store
                .pool
                .get()
                .await?
                .execute(
                    "UPDATE terminals SET session_id = NULL WHERE id = $1",
                    &[&TERMINAL],
                )
                .await?;
            run_in_pane(&store, &shell, 0.0).await?;
            let cli = if own_pane {
                shell.proof()?
            } else {
                background.proof()?
            };
            let incoming = reported(&cli);
            // A pane of its own is not stored yet; an inherited one is.
            let mut before = if own_pane {
                unnamed(&cli)
            } else {
                incoming.clone()
            };
            set_context(&store, &Value::Object(before.clone())).await?;

            let probed = store
                .probe_pane(
                    &patient(StagedProbe::new(|| {})),
                    SESSION,
                    TERMINAL,
                    Some(cli),
                )
                .await?
                .expect("an unbound pane is probed");
            let proof = if own_pane {
                PaneProof::Same
            } else {
                PaneProof::Different
            };
            assert_eq!(probed.proof, proof, "{case}");
            match change {
                Change::Nothing => {}
                Change::CallerExited => {
                    background.child.kill()?;
                    background.child.wait()?;
                }
                Change::PaneBound => {
                    store
                        .pool
                        .get()
                        .await?
                        .execute(
                            "UPDATE terminals SET session_id = $2 WHERE id = $1",
                            &[&TERMINAL, &SESSION],
                        )
                        .await?;
                }
                Change::RowNamesAnotherPane => {
                    before.insert("gobby_terminal_id".into(), json!(NEWER));
                    before.insert("gobby_pane_ref".into(), json!(NEWER_REF));
                    set_context(&store, &Value::Object(before)).await?;
                }
                Change::ShellStamp => run_in_pane(&store, &shell, -3600.0).await?,
            }
            let log = tempfile::NamedTempFile::new()?;
            let writer = log.reopen()?;
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.try_clone().expect("clone test log writer"))
                .finish();
            {
                let _capture = tracing::subscriber::set_default(subscriber);
                store
                    .backfill_probed(SESSION, scope(), &incoming, probed)
                    .await?;
            }

            assert_pane_keys(&store, expected, holder, &case).await?;
            let output = std::fs::read_to_string(log.path())?;
            let clears: Vec<_> = output
                .lines()
                .filter(|line| line.contains("session pane context cleared"))
                .map(str::trim)
                .collect();
            if !own_pane && matches!(change, Change::Nothing) {
                assert_eq!(
                    clears,
                    [format!(
                        "INFO gobby.hooks: session pane context cleared session_id={SESSION} reason=backfill_different_tty"
                    )],
                    "{case}"
                );
            } else {
                assert!(clears.is_empty(), "{case}: {clears:?}");
            }
        }
        Ok(())
    })
}
