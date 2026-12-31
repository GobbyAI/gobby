//! What the agent monitor's termination retry and initialization timeout do with a run, and
//! what they leave to the unhealthy-run sweep (#27256).

use std::collections::BTreeSet;
use std::process::{Child, Command, Stdio};

use gobby_core::periodic::NativeStop;
use gobby_core::process_identity::table;
use tokio::sync::watch;

use super::run_cleanup::{OTHER_RUN, build, everything, held, installed, nothing, seed_runs};
use super::*;
use crate::periodic::run_endings::{initialization_timeout, reconcile};
use crate::periodic::unhealthy_agents;
use crate::periodic::{NativeOutcome, NativeStep};

const OTHER_PANE: &str = "5e5d0000-0000-4000-8000-0000000000b3";
const TIMED_OUT: &str = "Provider connection timed out: agent never initialized after ";

/// A host whose terminals are present until they are stopped. It answers nothing for `broken`.
#[derive(Default)]
struct Host {
    broken: Option<Uuid>,
    stopped: Mutex<BTreeSet<Uuid>>,
}

struct HostTerminal<'a> {
    host: &'a Host,
    terminal: Uuid,
}

impl HostTerminal<'_> {
    fn answer<T>(&self, value: T) -> Result<Held<T>, EffectFailure> {
        if self.host.broken == Some(self.terminal) {
            return Err(EffectFailure {
                code: "fixture_host".into(),
                stage: None,
            });
        }
        Ok(Held::Attempt(value))
    }
}

impl RunTerminal for HostTerminal<'_> {
    fn present<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        Box::pin(async {
            let stopped = self.host.stopped.lock().expect("stopped terminals");
            self.answer(!stopped.contains(&self.terminal))
        })
    }

    fn capture<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>> {
        Box::pin(async { self.answer(None) })
    }

    fn stop<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
        _: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>> {
        Box::pin(async {
            let mut stopped = self.host.stopped.lock().expect("stopped terminals");
            stopped.insert(self.terminal);
            self.answer(StopOutcome::Confirmed)
        })
    }
}

impl UnhealthyPorts for Host {
    fn terminal(&self, _: Uuid, terminal: Uuid) -> Box<dyn RunTerminal + '_> {
        Box::new(HostTerminal {
            host: self,
            terminal,
        })
    }

    fn dead_terminal(&self, _: Uuid, _: bool) -> BoxFut<'_, Result<DeadTerminal, RunReadError>> {
        unreachable!("no row lets the sweep judge a terminal")
    }
}

/// The three steps over one set of extensions. Each keeps what it remembers between passes.
struct Steps {
    reconcile: Arc<dyn NativeStep>,
    timeout: Arc<dyn NativeStep>,
    sweep: Arc<dyn NativeStep>,
    deliveries: Arc<Deliveries>,
}

impl Steps {
    fn new(fixture: &Fixture, host: Host) -> anyhow::Result<Self> {
        let deliveries = Arc::new(Deliveries::default());
        let mut extensions = installed(
            handles(Arc::clone(&fixture.pool), &fixture.homes),
            deliveries.clone(),
        );
        extensions.insert(SweepHost {
            ports: Arc::new(host),
            sessions: Arc::new(|_| {}),
        });
        Ok(Self {
            reconcile: build(fixture, extensions.clone(), reconcile)?,
            timeout: build(fixture, extensions.clone(), initialization_timeout)?,
            sweep: build(fixture, extensions, unhealthy_agents::step)?,
            deliveries,
        })
    }

    /// How often `run` was handed off.
    fn handed_off(&self, run: &str) -> usize {
        let runs = self.deliveries.runs();
        runs.iter().filter(|id| **id == uuid(run)).count()
    }

    /// Sweeps until `run` has ended, at most four times: the sweep sees the intent, carries
    /// it out, and ends the run once its process is gone.
    async fn sweep_until_ended(&self, fixture: &Fixture, run: &str) -> anyhow::Result<()> {
        for _ in 0..4 {
            passed(&self.sweep).await?;
            if held(fixture, run).await?["status"] != "running" {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::bail!("the sweep did not end the run")
    }
}

async fn pass(step: &Arc<dyn NativeStep>) -> NativeOutcome {
    let (_stop, stopped) = watch::channel(false);
    step.run(NativeStop(stopped)).await
}

/// One pass that must succeed, and how many runs it counted.
async fn passed(step: &Arc<dyn NativeStep>) -> anyhow::Result<Option<u64>> {
    let outcome = pass(step).await;
    anyhow::ensure!(outcome.ok, "the step failed: {:?}", outcome.error);
    Ok(outcome.count)
}

/// A process that the identity check accepts as the fixture provider of `session`.
struct Agent(Child);

impl Agent {
    fn spawn(session: &str) -> anyhow::Result<Self> {
        Ok(Self(
            Command::new("/bin/sh")
                .args(["-c", "read _; exit 0", "fixture", "--session-id", session])
                .stdin(Stdio::piped())
                .spawn()?,
        ))
    }

    fn running(&self) -> bool {
        table::is_alive(self.0.id())
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Binds a terminal in `state` to `run`.
async fn bind_pane(fixture: &Fixture, run: &str, pane: &str, state: &str) -> anyhow::Result<()> {
    fixture
        .sql(&format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                 project_id, agent_run_id, locator, locator_key, host_epoch)
             VALUES ('{pane}', 'native', 'gobby', '{state}', 'spawn-{pane}', '{HUB}',
                 '{PROJECT}', '{run}', '{{\"host_terminal_id\": \"fixture\"}}'::jsonb,
                 'pane-{pane}', 'fixture-epoch');
             UPDATE agent_runs SET terminal_id = '{pane}' WHERE id = '{run}'"
        ))
        .await
}

/// Records a fail intent for `run`, requested `seconds` ago.
async fn request_fail(fixture: &Fixture, run: &str, seconds: u32) -> anyhow::Result<()> {
    fixture
        .sql(&format!(
            "UPDATE agent_runs SET pending_terminal_action = 'fail',
                 pending_terminal_reason = 'fixture stop',
                 termination_requested_at = now() - interval '{seconds} seconds'
             WHERE id = '{run}'"
        ))
        .await
}

/// Makes `run` one whose provider never initialized, started five minutes ago.
async fn uninitialized(fixture: &Fixture, run: &str, pid: Option<u32>) -> anyhow::Result<()> {
    let pid = pid.map_or("NULL".to_owned(), |pid| pid.to_string());
    fixture
        .sql(&format!(
            "UPDATE agent_runs SET started_at = now() - interval '5 minutes', pid = {pid}
             WHERE id = '{run}';
             UPDATE sessions SET external_id = id::text, last_activity = created_at
             WHERE agent_run_id = '{run}'"
        ))
        .await
}

/// The run's error and its pending intent's action and reason.
async fn verdict(fixture: &Fixture, run: &str) -> anyhow::Result<Value> {
    fixture
        .json(
            "SELECT jsonb_build_object('error', error, 'action', pending_terminal_action,
                 'reason', pending_terminal_reason)
             FROM agent_runs WHERE id = $1",
            run,
        )
        .await
}

#[test]
fn a_recorded_termination_is_carried_out_and_handed_off_once() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        bind_pane(&fixture, RUN, PANE, "live").await?;
        request_fail(&fixture, RUN, 60).await?;
        let steps = Steps::new(&fixture, Host::default())?;

        assert_eq!(passed(&steps.reconcile).await?, Some(1));

        assert_eq!(held(&fixture, RUN).await?, nothing("error"));
        assert_eq!(
            verdict(&fixture, RUN).await?["error"],
            "fixture stop\n\n--- Last 20 lines of terminal output ---\n\
             [capture failed: capture-pane returned no output]\n\
             [full capture in agent_runs.result]"
        );
        assert_eq!(steps.handed_off(RUN), 1);
        // No spawn owner answers here, so every terminal is held and keeps its state.
        let state = fixture
            .json("SELECT to_jsonb(state) FROM terminals WHERE id = $1", PANE)
            .await?;
        assert_eq!(state, "live");
        assert_eq!(
            held(&fixture, OTHER_RUN).await?,
            everything("running", OTHER_RUN)
        );

        assert_eq!(passed(&steps.reconcile).await?, Some(0));
        assert_eq!(steps.handed_off(RUN), 1, "a later pass repeats nothing");
        Ok(())
    })
}

/// Neither run has counters of its own. The session row shows the activity of one, and only the
/// transcript shows that of the other. A retry that read less would fail a finished run. The first
/// run's closed task belongs to another project and still lends its close details.
#[test]
fn a_run_whose_session_ended_with_activity_is_completed() -> anyhow::Result<()> {
    const ELSEWHERE: &str = "5e5d0000-0000-4000-8000-0000000000e1";
    run(async |fixture| {
        seed_runs(&fixture).await?;
        bind_pane(&fixture, RUN, PANE, "live").await?;
        bind_pane(&fixture, OTHER_RUN, OTHER_PANE, "live").await?;
        let transcript = fixture.homes.transcript.with_file_name("other.jsonl");
        let call = json!({
            "type": "assistant",
            "timestamp": "2026-01-02T03:04:05Z",
            "message": {"id": "call", "role": "assistant", "content": [
                {"type": "tool_use", "id": "call-1", "name": "Read", "input": {}}
            ]},
        });
        std::fs::write(&transcript, format!("{call}\n"))?;
        fixture
            .sql(&format!(
                "UPDATE sessions SET status = 'expired', tool_call_count = 3
                 WHERE id = '{SESSION}';
                 UPDATE sessions SET status = 'expired', transcript_path = '{}'
                 WHERE id = '{OTHER}';
                 INSERT INTO projects (id, name) VALUES ('{ELSEWHERE}', 'end-lane-elsewhere');
                 UPDATE tasks SET project_id = '{ELSEWHERE}', closed_at = now(),
                     closed_reason = 'completed'
                 WHERE id = '{TASK}';
                 UPDATE agent_runs SET task_id = '{TASK}' WHERE id = '{RUN}'",
                transcript.display()
            ))
            .await?;
        let steps = Steps::new(&fixture, Host::default())?;

        assert_eq!(passed(&steps.reconcile).await?, Some(2));

        for run in [RUN, OTHER_RUN] {
            assert_eq!(held(&fixture, run).await?["status"], "success");
            assert_eq!(steps.handed_off(run), 1);
        }
        let result = fixture
            .json("SELECT to_jsonb(result) FROM agent_runs WHERE id = $1", RUN)
            .await?;
        assert!(
            result
                .as_str()
                .is_some_and(|text| text.contains("Task completion: task=#7;")),
            "{result}"
        );
        Ok(())
    })
}

#[test]
fn a_termination_that_fails_does_not_keep_the_next_one_back() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        bind_pane(&fixture, RUN, PANE, "live").await?;
        bind_pane(&fixture, OTHER_RUN, OTHER_PANE, "live").await?;
        request_fail(&fixture, RUN, 60).await?;
        request_fail(&fixture, OTHER_RUN, 30).await?;
        let host = Host {
            broken: Some(uuid(PANE)),
            ..Host::default()
        };
        let steps = Steps::new(&fixture, host)?;

        assert_eq!(passed(&steps.reconcile).await?, Some(1));

        assert_eq!(held(&fixture, RUN).await?, everything("running", RUN));
        assert_eq!(verdict(&fixture, RUN).await?["action"], "fail");
        assert_eq!(held(&fixture, OTHER_RUN).await?, nothing("error"));
        assert_eq!(steps.deliveries.runs(), [uuid(OTHER_RUN)]);
        Ok(())
    })
}

/// Ended here, the run would leave a live process that nothing stops afterwards.
#[test]
fn a_termination_without_a_terminal_is_left_to_the_sweep() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        bind_pane(&fixture, RUN, PANE, "live").await?;
        request_fail(&fixture, RUN, 60).await?;
        request_fail(&fixture, OTHER_RUN, 30).await?;
        let agent = Agent::spawn(OTHER)?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET pid = {} WHERE id = '{OTHER_RUN}'",
                agent.0.id()
            ))
            .await?;
        let steps = Steps::new(&fixture, Host::default())?;

        assert_eq!(passed(&steps.reconcile).await?, Some(1), "only the control");
        assert_eq!(
            held(&fixture, OTHER_RUN).await?,
            everything("running", OTHER_RUN)
        );
        assert!(agent.running(), "the retry signals nothing");

        steps.sweep_until_ended(&fixture, OTHER_RUN).await?;
        assert!(!agent.running());
        assert_eq!(held(&fixture, OTHER_RUN).await?, nothing("error"));
        assert_eq!(steps.handed_off(OTHER_RUN), 1);
        Ok(())
    })
}

#[test]
fn a_run_that_never_initialized_is_stopped_failed_and_handed_off_once() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        // One has a live terminal, the other neither a terminal nor a process.
        bind_pane(&fixture, RUN, PANE, "live").await?;
        uninitialized(&fixture, RUN, None).await?;
        uninitialized(&fixture, OTHER_RUN, None).await?;
        let steps = Steps::new(&fixture, Host::default())?;

        assert_eq!(passed(&steps.timeout).await?, Some(2));

        for run in [RUN, OTHER_RUN] {
            assert_eq!(held(&fixture, run).await?, nothing("error"));
            let verdict = verdict(&fixture, run).await?;
            let error = verdict["error"].as_str().context("the run's error")?;
            assert!(error.starts_with(TIMED_OUT), "{error}");
            assert_eq!(steps.handed_off(run), 1);
        }

        assert_eq!(passed(&steps.timeout).await?, Some(0));
        assert_eq!(steps.deliveries.runs().len(), 2);
        Ok(())
    })
}

#[test]
fn a_timed_out_run_that_cannot_be_stopped_does_not_keep_the_next_one_back() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        bind_pane(&fixture, RUN, PANE, "live").await?;
        uninitialized(&fixture, OTHER_RUN, None).await?;
        uninitialized(&fixture, RUN, None).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET started_at = now() - interval '6 minutes'
                 WHERE id = '{RUN}'"
            ))
            .await?;
        let host = Host {
            broken: Some(uuid(PANE)),
            ..Host::default()
        };
        let steps = Steps::new(&fixture, host)?;

        assert_eq!(passed(&steps.timeout).await?, Some(1));

        assert_eq!(held(&fixture, RUN).await?, everything("running", RUN));
        assert_eq!(held(&fixture, OTHER_RUN).await?, nothing("error"));
        assert_eq!(steps.deliveries.runs(), [uuid(OTHER_RUN)]);
        Ok(())
    })
}

/// The timeout step records why the run fails. The sweep stops the process and ends the run.
#[test]
fn an_uninitialized_process_is_ended_by_the_sweep_with_the_timeouts_error() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        let agent = Agent::spawn(OTHER)?;
        uninitialized(&fixture, OTHER_RUN, Some(agent.0.id())).await?;
        let steps = Steps::new(&fixture, Host::default())?;

        assert_eq!(passed(&steps.timeout).await?, Some(0), "nothing ended yet");
        assert!(agent.running(), "the timeout signals nothing");
        assert_eq!(
            held(&fixture, OTHER_RUN).await?,
            everything("running", OTHER_RUN)
        );
        let stored = verdict(&fixture, OTHER_RUN).await?;
        assert_eq!(stored["action"], "fail");
        let reason = stored["reason"].as_str().context("the stored reason")?;
        assert!(reason.starts_with(TIMED_OUT), "{reason}");

        steps.sweep_until_ended(&fixture, OTHER_RUN).await?;
        assert!(!agent.running());
        assert_eq!(held(&fixture, OTHER_RUN).await?, nothing("error"));
        assert_eq!(verdict(&fixture, OTHER_RUN).await?["error"], reason);
        assert_eq!(steps.handed_off(OTHER_RUN), 1);
        Ok(())
    })
}

/// The sweep judges a run whose terminal has exited, so the timeout step leaves it alone.
#[test]
fn a_matched_process_with_an_exited_terminal_is_left_unchanged() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        bind_pane(&fixture, RUN, PANE, "live").await?;
        uninitialized(&fixture, RUN, None).await?;
        let agent = Agent::spawn(OTHER)?;
        bind_pane(&fixture, OTHER_RUN, OTHER_PANE, "exited").await?;
        uninitialized(&fixture, OTHER_RUN, Some(agent.0.id())).await?;
        let steps = Steps::new(&fixture, Host::default())?;

        assert_eq!(passed(&steps.timeout).await?, Some(1), "only the control");

        assert_eq!(
            held(&fixture, OTHER_RUN).await?,
            everything("running", OTHER_RUN)
        );
        assert_eq!(verdict(&fixture, OTHER_RUN).await?["action"], Value::Null);
        assert!(agent.running());
        Ok(())
    })
}

/// A pid that another program holds now proves the run's own process gone. With an exited
/// terminal the run fails; without one it is left, as Python leaves it.
#[test]
fn a_reused_pid_fails_only_the_run_with_an_exited_terminal() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        // Its arguments name the session of neither run.
        let stranger = Agent::spawn(PROJECT)?;
        bind_pane(&fixture, RUN, PANE, "exited").await?;
        uninitialized(&fixture, RUN, Some(stranger.0.id())).await?;
        uninitialized(&fixture, OTHER_RUN, Some(stranger.0.id())).await?;
        fixture
            .sql("UPDATE agent_runs SET provider = 'absent-provider'")
            .await?;
        let steps = Steps::new(&fixture, Host::default())?;

        assert_eq!(passed(&steps.timeout).await?, Some(1));

        assert_eq!(held(&fixture, RUN).await?, nothing("error"));
        assert_eq!(steps.handed_off(RUN), 1);
        assert_eq!(
            held(&fixture, OTHER_RUN).await?,
            everything("running", OTHER_RUN)
        );
        assert_eq!(verdict(&fixture, OTHER_RUN).await?["action"], Value::Null);
        assert!(stranger.running(), "another program gets no signal");
        Ok(())
    })
}

#[test]
fn a_replaced_deployment_ends_nothing() -> anyhow::Result<()> {
    run(async |fixture| {
        seed_runs(&fixture).await?;
        bind_pane(&fixture, RUN, PANE, "live").await?;
        request_fail(&fixture, RUN, 60).await?;
        uninitialized(&fixture, OTHER_RUN, None).await?;
        let steps = Steps::new(&fixture, Host::default())?;
        fixture
            .sql("UPDATE deployment_runtime SET fencing_epoch = 2")
            .await?;

        for step in [&steps.reconcile, &steps.timeout] {
            assert!(!pass(step).await.ok, "a lost lease fails the step");
        }

        assert_eq!(held(&fixture, RUN).await?, everything("running", RUN));
        assert_eq!(
            held(&fixture, OTHER_RUN).await?,
            everything("running", OTHER_RUN)
        );
        assert!(steps.deliveries.runs().is_empty());
        Ok(())
    })
}

#[test]
fn neither_step_is_built_without_the_daemons_host() -> anyhow::Result<()> {
    run(async |fixture| {
        assert!(build(&fixture, Extensions::new(), reconcile).is_err());
        assert!(build(&fixture, Extensions::new(), initialization_timeout).is_err());
        Ok(())
    })
}
