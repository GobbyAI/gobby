use super::*;
use crate::periodic::stuck_steps::{MonitorCheckpoint, MonitorWallClock};

#[derive(Default)]
struct Endings {
    stops: Mutex<Vec<Uuid>>,
    retired_sessions: Mutex<Vec<Uuid>>,
    before_stop: Mutex<Option<(Arc<Pool>, &'static str)>>,
    fail_first: std::sync::atomic::AtomicBool,
    fail_checkpoint: std::sync::atomic::AtomicBool,
    checkpoints: Arc<Mutex<Vec<(Uuid, std::path::PathBuf)>>>,
    checkpoint_counts_at_stop: Mutex<Vec<usize>>,
}

struct EndTerminal<'a> {
    host: &'a Endings,
    id: Uuid,
}

impl RunTerminal for EndTerminal<'_> {
    fn present<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        Box::pin(async { Ok(Held::Attempt(true)) })
    }

    fn capture<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>> {
        Box::pin(async move {
            let replacement = self.host.before_stop.lock().unwrap().take();
            if let Some((pool, statement)) = replacement {
                let client = pool.get().await.expect("fixture connection");
                client
                    .execute(statement, &[&self.id])
                    .await
                    .expect("fixture changes the run attempt during capture");
            }
            Ok(Held::Attempt(None))
        })
    }

    fn stop<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
        _: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>> {
        Box::pin(async move {
            self.host.stops.lock().unwrap().push(self.id);
            self.host
                .checkpoint_counts_at_stop
                .lock()
                .unwrap()
                .push(self.host.checkpoints.lock().unwrap().len());
            if self.id == uuid(PANE) && self.host.fail_first.load(Ordering::Relaxed) {
                return Err(EffectFailure {
                    code: "fixture_stop_failed".into(),
                    stage: None,
                });
            }
            Ok(Held::Attempt(StopOutcome::Confirmed))
        })
    }
}

impl UnhealthyPorts for Endings {
    fn terminal(&self, _: Uuid, id: Uuid) -> Box<dyn RunTerminal + '_> {
        Box::new(EndTerminal { host: self, id })
    }

    fn dead_terminal(&self, _: Uuid, _: bool) -> BoxFut<'_, Result<DeadTerminal, RunReadError>> {
        unreachable!("a monitor ending does not reap unrelated terminal rows")
    }

    fn prepare_session_retirement(
        &self,
        session_id: Uuid,
    ) -> Option<Box<dyn FnOnce() + Send + '_>> {
        Some(Box::new(move || {
            self.retired_sessions.lock().unwrap().push(session_id);
        }))
    }
}

fn install_endings(rig: &mut Rig) -> Arc<Endings> {
    let endings = Arc::new(Endings::default());
    rig.extensions.insert(SweepHost {
        ports: endings.clone(),
        sessions: Arc::new(|_| {}),
    });
    let checkpoint_endings = endings.clone();
    rig.extensions
        .insert(MonitorCheckpoint(Arc::new(move |_, path, _, _, run| {
            checkpoint_endings
                .checkpoints
                .lock()
                .unwrap()
                .push((run, path.to_owned()));
            let fail = checkpoint_endings
                .fail_checkpoint
                .load(std::sync::atomic::Ordering::Relaxed);
            Box::pin(async move {
                if fail {
                    anyhow::bail!("fixture checkpoint failed");
                }
                Ok(())
            })
        })));
    endings
}

#[test]
fn the_third_loop_prompt_dismissal_ends_a_run_without_a_task() -> anyhow::Result<()> {
    run(async |fixture| {
        let mut rig = Rig::new(&fixture, LOOP).await?;
        let endings = install_endings(&mut rig);
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET task_id = NULL,
                 resume_metadata_json = resume_metadata_json || '{{\"loop_dismissal_count\": 2}}'
                 WHERE id = '{RUN}'"
            ))
            .await?;
        let entry = crate::periodic::natives::registered()
            .find(|entry| entry.group == "agent-monitor" && entry.step == "loop-prompts")
            .expect("missing native loop-prompt entry");

        assert_eq!(rig.pass(&fixture, entry.construct).await?, Some(1));

        let failed = ending_state(&fixture, RUN).await?;
        assert_eq!(failed["status"], "error");
        let error = failed["error"].as_str().expect("failure payload");
        assert_eq!(
            error.lines().next(),
            Some("doom loop: dismissed loop prompt 3+ times")
        );
        assert!(error.ends_with("[full capture in agent_runs.result]"));
        assert_eq!(*endings.stops.lock().unwrap(), [uuid(PANE)]);
        assert!(endings.checkpoints.lock().unwrap().is_empty());
        assert_eq!(held(&fixture, OTHER_RUN).await?["status"], "running");
        Ok(())
    })
}

#[test]
fn a_failed_loop_checkpoint_is_attempted_before_the_run_stops() -> anyhow::Result<()> {
    run(async |fixture| {
        let mut rig = Rig::new(&fixture, LOOP).await?;
        let endings = install_endings(&mut rig);
        endings.fail_checkpoint.store(true, Ordering::Relaxed);
        let checkout = tempfile::tempdir()?;
        let path = checkout.path().canonicalize()?;
        let path_text = path.to_str().expect("UTF-8 fixture checkout");
        let worktree = Uuid::new_v4();
        let client = fixture.pool.get().await?;
        client
            .execute(
                "INSERT INTO worktrees (id, project_id, machine_id, task_id, agent_session_id, worktree_path)
                 VALUES ($1, $2, $3, $4, $5, $6)",
                &[&worktree, &uuid(PROJECT), &uuid(HUB), &uuid(TASK), &uuid(SESSION), &path_text],
            )
            .await?;
        client
            .execute(
                "UPDATE agent_runs SET task_id = $2, worktree_id = $3,
                 resume_metadata_json = resume_metadata_json || '{\"loop_dismissal_count\": 2}'
                 WHERE id = $1",
                &[&uuid(RUN), &uuid(TASK), &worktree],
            )
            .await?;
        drop(client);
        let entry = crate::periodic::natives::registered()
            .find(|entry| entry.group == "agent-monitor" && entry.step == "loop-prompts")
            .expect("missing native loop-prompt entry");

        assert_eq!(rig.pass(&fixture, entry.construct).await?, Some(1));

        assert_eq!(*endings.checkpoints.lock().unwrap(), [(uuid(RUN), path)]);
        assert_eq!(*endings.checkpoint_counts_at_stop.lock().unwrap(), [1]);
        assert_eq!(*endings.stops.lock().unwrap(), [uuid(PANE)]);
        assert_eq!(ending_state(&fixture, RUN).await?["status"], "error");
        Ok(())
    })
}

/// A7/A9: xhigh receives five idle timeouts; a delivered taskless run succeeds.
#[test]
fn an_expired_draft_grace_ends_each_stuck_run_with_its_own_result() -> anyhow::Result<()> {
    run(async |fixture| {
        let mut rig = Rig::new(&fixture, DRAFT).await?;
        install_stalled_input_rule(&fixture).await?;
        make_stagnant(&fixture, RUN).await?;
        bind_pane(&fixture, OTHER_RUN, OTHER_PANE).await?;
        make_stagnant(&fixture, OTHER_RUN).await?;
        rig.show(OTHER_PANE, DRAFT);
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET requested_reasoning_effort = ' XHIGH ', task_id = '{TASK}'
                 WHERE id = '{RUN}';
                 UPDATE agent_runs SET requested_reasoning_effort = 'xhigh', task_id = NULL,
                     result = 'fixture delivered result' WHERE id = '{OTHER_RUN}'"
            ))
            .await?;
        let endings = install_endings(&mut rig);
        let config = ConfigEpoch {
            revision: 1,
            active_values: Arc::new(
                [
                    ("terminals.idle_timeout_seconds".into(), json!(20)),
                    ("terminals.idle_reprompt_delay_seconds".into(), json!(30)),
                ]
                .into_iter()
                .collect(),
            ),
        };
        let step = build_with(
            &fixture,
            rig.extensions.clone(),
            config,
            autonomous_stuck_agents,
        )?;
        assert_eq!(pass(&step).await?, Some(0));
        rig.later(99);
        assert_eq!(pass(&step).await?, Some(0));
        assert!(endings.stops.lock().unwrap().is_empty());
        rig.later(1);
        assert_eq!(pass(&step).await?, Some(2));
        let failed = ending_state(&fixture, RUN).await?;
        assert_eq!(failed["status"], "error");
        assert!(failed["error"].as_str().is_some_and(|error| {
            error.starts_with("autonomous stuck: No progress events for ")
        }));
        assert_eq!(held(&fixture, OTHER_RUN).await?["status"], "success");
        let mut retired = endings.retired_sessions.lock().unwrap().clone();
        retired.sort_unstable();
        let mut expected = [uuid(SESSION), uuid(OTHER)];
        expected.sort_unstable();
        assert_eq!(retired, expected);
        assert!(endings.checkpoints.lock().unwrap().is_empty());
        assert!(rig.typed().is_empty());
        Ok(())
    })
}

async fn make_stagnant(fixture: &Fixture, run_id: &str) -> anyhow::Result<()> {
    fixture
        .sql(&format!(
            "UPDATE agent_runs SET started_at = now() - interval '15 minutes'
             WHERE id = '{run_id}'"
        ))
        .await
}

async fn ending_state(fixture: &Fixture, run_id: &str) -> anyhow::Result<serde_json::Value> {
    fixture
        .json(
            "SELECT jsonb_build_object('status', status, 'error', error,
                  'action', pending_terminal_action, 'reason', pending_terminal_reason,
                  'requested_at', termination_requested_at)
             FROM agent_runs WHERE id = $1",
            run_id,
        )
        .await
}

/// A9/A10: changing the captured terminal attempt must prevent the old observation from killing it.
#[test]
fn stagnant_run_does_not_stop_a_replaced_terminal_attempt() -> anyhow::Result<()> {
    run(async |fixture| {
        let mut rig = Rig::new(&fixture, ORDINARY).await?;
        make_stagnant(&fixture, RUN).await?;
        let endings = install_endings(&mut rig);
        *endings.before_stop.lock().unwrap() = Some((
            Arc::clone(&fixture.pool),
            "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = $1",
        ));
        let step = build(&fixture, rig.extensions.clone(), autonomous_stuck_agents)?;
        let (_stop, receiver) = watch::channel(false);
        let _ = step.run(NativeStop(receiver)).await;

        assert!(endings.before_stop.lock().unwrap().is_none());
        assert!(endings.stops.lock().unwrap().is_empty());
        assert!(endings.retired_sessions.lock().unwrap().is_empty());
        let state = ending_state(&fixture, RUN).await?;
        assert_eq!(state["status"], "running");
        assert_eq!(state["action"], serde_json::Value::Null);
        assert_eq!(state["reason"], serde_json::Value::Null);
        assert_eq!(state["requested_at"], serde_json::Value::Null);
        assert!(rig.typed().is_empty());
        Ok(())
    })
}

#[test]
fn stagnant_run_keeps_another_writers_termination_intent() -> anyhow::Result<()> {
    run(async |fixture| {
        let mut rig = Rig::new(&fixture, ORDINARY).await?;
        make_stagnant(&fixture, RUN).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET pending_terminal_action = 'fail',
                     pending_terminal_reason = 'fixture earlier intent',
                     termination_requested_at = now() WHERE id = '{RUN}'"
            ))
            .await?;
        let before = ending_state(&fixture, RUN).await?;
        let endings = install_endings(&mut rig);
        let step = build(&fixture, rig.extensions.clone(), autonomous_stuck_agents)?;

        assert_eq!(pass(&step).await?, Some(1));

        assert!(!rig.reads().is_empty());
        assert_eq!(ending_state(&fixture, RUN).await?, before);
        assert!(endings.stops.lock().unwrap().is_empty());
        assert!(rig.typed().is_empty());
        Ok(())
    })
}

/// A12: a failed cleanup ends this pass before the later candidate is reached.
#[test]
fn a_stuck_cleanup_failure_stops_the_pass() -> anyhow::Result<()> {
    run(async |fixture| {
        let mut rig = Rig::new(&fixture, ORDINARY).await?;
        bind_pane(&fixture, OTHER_RUN, OTHER_PANE).await?;
        rig.show(OTHER_PANE, ORDINARY);
        make_stagnant(&fixture, RUN).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET started_at = now() - interval '14 minutes'
                 WHERE id = '{OTHER_RUN}'"
            ))
            .await?;
        let endings = install_endings(&mut rig);
        let wall = Utc::now();
        rig.extensions
            .insert(MonitorWallClock(Arc::new(move || wall)));
        endings.fail_first.store(true, Ordering::Relaxed);
        let step = build(&fixture, rig.extensions.clone(), autonomous_stuck_agents)?;
        let (_stop, receiver) = watch::channel(false);
        let outcome = step.run(NativeStop(receiver)).await;

        assert!(!outcome.ok);
        assert_eq!(*endings.stops.lock().unwrap(), [uuid(PANE)]);
        assert_eq!(held(&fixture, OTHER_RUN).await?["status"], "running");
        assert!(rig.typed().is_empty());

        assert_eq!(pass(&step).await?, Some(1));
        assert_eq!(
            *endings.stops.lock().unwrap(),
            [uuid(PANE), uuid(OTHER_PANE)]
        );
        assert_eq!(held(&fixture, RUN).await?["status"], "running");
        assert_eq!(held(&fixture, OTHER_RUN).await?["status"], "error");
        Ok(())
    })
}

/// P3/P5: classify twice at a sufficient interval, count only successful endings, and keep going.
#[test]
fn provider_stall_confirmations_continue_after_a_failed_termination() -> anyhow::Result<()> {
    run(async |fixture| {
        let mut rig = Rig::new(&fixture, PROVIDER_ERROR).await?;
        install_provider_rule(&fixture).await?;
        bind_pane(&fixture, OTHER_RUN, OTHER_PANE).await?;
        rig.show(OTHER_PANE, PROVIDER_ERROR);
        let endings = install_endings(&mut rig);
        endings.fail_first.store(true, Ordering::Relaxed);
        let step = build(&fixture, rig.extensions.clone(), provider_stalls)?;

        assert_eq!(pass(&step).await?, Some(0));
        rig.later(1);
        assert_eq!(pass(&step).await?, Some(0));
        assert!(endings.stops.lock().unwrap().is_empty());
        rig.later(30);
        assert_eq!(pass(&step).await?, Some(1));
        assert_eq!(
            *endings.stops.lock().unwrap(),
            [uuid(PANE), uuid(OTHER_PANE)]
        );
        assert_eq!(held(&fixture, RUN).await?["status"], "running");
        assert_eq!(held(&fixture, OTHER_RUN).await?["status"], "error");
        let stored = fixture
            .json(
                "SELECT to_jsonb(error) FROM agent_runs WHERE id = $1",
                OTHER_RUN,
            )
            .await?;
        let reason = stored.as_str().expect("provider stall reason");
        assert!(reason.contains(
            "Provider stall: provider error in pane output (provider=fixture, consecutive_hits=2)\n\nfixture-provider-stall"
        ));
        assert!(rig.typed().is_empty());
        Ok(())
    })
}

/// P4: each run checkpoints the checkout named by its own durable link.
#[test]
fn provider_stall_checkpoints_the_owned_checkout_before_stopping() -> anyhow::Result<()> {
    run(async |fixture| {
        let mut rig = Rig::new(&fixture, PROVIDER_ERROR).await?;
        install_provider_rule(&fixture).await?;
        bind_pane(&fixture, OTHER_RUN, OTHER_PANE).await?;
        rig.show(OTHER_PANE, PROVIDER_ERROR);
        let first = tempfile::tempdir()?;
        let second = tempfile::tempdir()?;
        let owned = Uuid::new_v4();
        let reassigned = Uuid::new_v4();
        let client = fixture.pool.get().await?;
        for (checkout, path) in [(owned, first.path()), (reassigned, second.path())] {
            let path = path.to_str().expect("UTF-8 fixture checkout");
            client.execute(
                "INSERT INTO worktrees (id, project_id, machine_id, task_id, agent_session_id, worktree_path)
                 VALUES ($1, $2, $3, $4, $5, $6)",
                &[&checkout, &uuid(PROJECT), &uuid(HUB), &uuid(TASK), &uuid(SESSION), &path],
            ).await?;
        }
        for (run, checkout) in [(RUN, owned), (OTHER_RUN, reassigned)] {
            client
                .execute(
                    "UPDATE agent_runs SET task_id = $2, worktree_id = $3 WHERE id = $1",
                    &[&uuid(run), &uuid(TASK), &checkout],
                )
                .await?;
        }
        drop(client);
        let endings = install_endings(&mut rig);
        let step = build(&fixture, rig.extensions.clone(), provider_stalls)?;
        assert_eq!(pass(&step).await?, Some(0));
        rig.later(30);
        assert_eq!(pass(&step).await?, Some(2));
        assert_eq!(
            *endings.checkpoints.lock().unwrap(),
            [
                (uuid(RUN), first.path().canonicalize()?),
                (uuid(OTHER_RUN), second.path().canonicalize()?),
            ]
        );
        assert_eq!(
            *endings.stops.lock().unwrap(),
            [uuid(PANE), uuid(OTHER_PANE)]
        );
        assert_eq!(*endings.checkpoint_counts_at_stop.lock().unwrap(), [1, 2]);
        Ok(())
    })
}

/// P4: a task and session bound to a standalone clone reach the same checkpoint seam.
#[test]
fn provider_stall_checkpoints_the_bound_clone_before_stopping() -> anyhow::Result<()> {
    bound_clone_checkpoint(false)
}

#[test]
fn provider_stall_stops_after_a_failed_checkpoint() -> anyhow::Result<()> {
    bound_clone_checkpoint(true)
}

fn bound_clone_checkpoint(fail: bool) -> anyhow::Result<()> {
    run(async move |fixture| {
        let mut rig = Rig::new(&fixture, PROVIDER_ERROR).await?;
        install_provider_rule(&fixture).await?;
        let checkout = tempfile::tempdir()?;
        let clone = Uuid::new_v4();
        let client = fixture.pool.get().await?;
        let path = checkout.path().to_str().expect("UTF-8 fixture checkout");
        client.execute(
            "INSERT INTO clones (id, project_id, machine_id, task_id, agent_session_id, clone_path)
             VALUES ($1, $2, $3, $4, $5, $6)",
            &[&clone, &uuid(PROJECT), &uuid(HUB), &uuid(TASK), &uuid(SESSION), &path],
        ).await?;
        client
            .execute(
                "UPDATE agent_runs SET task_id = $2, clone_id = $3 WHERE id = $1",
                &[&uuid(RUN), &uuid(TASK), &clone],
            )
            .await?;
        drop(client);

        let endings = install_endings(&mut rig);
        endings
            .fail_checkpoint
            .store(fail, std::sync::atomic::Ordering::Relaxed);
        let step = build(&fixture, rig.extensions.clone(), provider_stalls)?;
        assert_eq!(pass(&step).await?, Some(0));
        rig.later(30);
        assert_eq!(pass(&step).await?, Some(1));
        assert_eq!(
            *endings.checkpoints.lock().unwrap(),
            [(uuid(RUN), checkout.path().canonicalize()?)]
        );
        assert_eq!(*endings.stops.lock().unwrap(), [uuid(PANE)]);
        assert_eq!(*endings.checkpoint_counts_at_stop.lock().unwrap(), [1]);
        assert_eq!(held(&fixture, RUN).await?["status"], "error");
        Ok(())
    })
}

#[test]
fn provider_stall_skips_a_checkout_of_another_machine() -> anyhow::Result<()> {
    checkout_attribution(CheckoutAttribution::OtherMachine)
}

#[test]
fn provider_stall_skips_a_checkout_of_another_project() -> anyhow::Result<()> {
    checkout_attribution(CheckoutAttribution::OtherProject)
}

#[test]
fn provider_stall_checkpoints_a_checkout_linked_to_another_task() -> anyhow::Result<()> {
    checkout_attribution(CheckoutAttribution::OtherTask)
}

#[test]
fn provider_stall_checkpoints_a_checkout_with_no_attribution() -> anyhow::Result<()> {
    checkout_attribution(CheckoutAttribution::Unassigned)
}

#[test]
fn provider_stall_does_not_checkpoint_a_run_without_a_task() -> anyhow::Result<()> {
    checkout_attribution(CheckoutAttribution::NoRunTask)
}

#[test]
fn provider_stall_checkpoints_a_checkout_still_attributed_to_an_earlier_session()
-> anyhow::Result<()> {
    checkout_attribution(CheckoutAttribution::EarlierSession)
}

#[derive(Clone, Copy)]
enum CheckoutAttribution {
    OtherMachine,
    OtherProject,
    OtherTask,
    Unassigned,
    EarlierSession,
    NoRunTask,
}

#[test]
fn provider_stall_checkpoints_the_childs_registered_checkout() -> anyhow::Result<()> {
    registered_checkout_for_child(RUN)
}

#[test]
fn provider_stall_skips_the_registered_checkout_after_the_child_moves_to_another_run()
-> anyhow::Result<()> {
    registered_checkout_for_child(OTHER_RUN)
}

fn registered_checkout_for_child(agent_run_id: &'static str) -> anyhow::Result<()> {
    run(async move |fixture| {
        let mut rig = Rig::new(&fixture, PROVIDER_ERROR).await?;
        install_provider_rule(&fixture).await?;
        let checkout = tempfile::tempdir()?;
        register_checkout(&fixture, checkout.path()).await?;
        let client = fixture.pool.get().await?;
        client
            .execute(
                "UPDATE agent_runs SET task_id = $2, worktree_id = NULL, clone_id = NULL WHERE id = $1",
                &[&uuid(RUN), &uuid(TASK)],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET agent_run_id = $2 WHERE id = $1",
                &[&uuid(SESSION), &uuid(agent_run_id)],
            )
            .await?;
        drop(client);

        let endings = install_endings(&mut rig);
        let step = build(&fixture, rig.extensions.clone(), provider_stalls)?;
        assert_eq!(pass(&step).await?, Some(0));
        rig.later(30);
        assert_eq!(pass(&step).await?, Some(1));
        let expected = if agent_run_id == RUN {
            vec![(uuid(RUN), checkout.path().canonicalize()?)]
        } else {
            Vec::new()
        };
        assert_eq!(*endings.checkpoints.lock().unwrap(), expected);
        assert_eq!(*endings.stops.lock().unwrap(), [uuid(PANE)]);
        assert_eq!(
            *endings.checkpoint_counts_at_stop.lock().unwrap(),
            [expected.len()]
        );
        assert_eq!(held(&fixture, RUN).await?["status"], "error");
        Ok(())
    })
}

fn checkout_attribution(attribution: CheckoutAttribution) -> anyhow::Result<()> {
    run(async move |fixture| {
        let mut rig = Rig::new(&fixture, PROVIDER_ERROR).await?;
        install_provider_rule(&fixture).await?;
        let checkout = tempfile::tempdir()?;
        let worktree = Uuid::new_v4();
        let elsewhere = Uuid::new_v4();
        let client = fixture.pool.get().await?;
        let (machine, project, task, session) = match attribution {
            CheckoutAttribution::OtherMachine => {
                client
                    .execute(
                        "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                        &[&elsewhere, &uuid(USER)],
                    )
                    .await?;
                // A local session cannot own a checkout on another machine under the foreign key.
                (elsewhere, uuid(PROJECT), Some(uuid(TASK)), None)
            }
            CheckoutAttribution::OtherProject => {
                client
                    .execute(
                        "INSERT INTO projects (id, name) VALUES ($1, 'foreign-checkout')",
                        &[&elsewhere],
                    )
                    .await?;
                (uuid(HUB), elsewhere, Some(uuid(TASK)), Some(uuid(SESSION)))
            }
            CheckoutAttribution::OtherTask => {
                let task = client
                    .query_one(
                        "SELECT task_id FROM task_dispatch_mutex WHERE run_id = $1",
                        &[&uuid(OTHER_RUN)],
                    )
                    .await?
                    .try_get(0)?;
                (uuid(HUB), uuid(PROJECT), Some(task), Some(uuid(SESSION)))
            }
            CheckoutAttribution::Unassigned | CheckoutAttribution::NoRunTask => {
                (uuid(HUB), uuid(PROJECT), None, None)
            }
            CheckoutAttribution::EarlierSession => {
                client
                    .execute(
                        "UPDATE sessions SET status = 'expired' WHERE id = $1",
                        &[&uuid(OTHER)],
                    )
                    .await?;
                (uuid(HUB), uuid(PROJECT), None, Some(uuid(OTHER)))
            }
        };
        let path = checkout.path().to_str().expect("UTF-8 fixture checkout");
        client.execute(
            "INSERT INTO worktrees (id, project_id, machine_id, task_id, agent_session_id, worktree_path)
             VALUES ($1, $2, $3, $4, $5, $6)",
            &[&worktree, &project, &machine, &task, &session, &path],
        ).await?;
        let run_task = (!matches!(attribution, CheckoutAttribution::NoRunTask)).then(|| uuid(TASK));
        client
            .execute(
                "UPDATE agent_runs SET task_id = $2, worktree_id = $3 WHERE id = $1",
                &[&uuid(RUN), &run_task, &worktree],
            )
            .await?;
        drop(client);

        let endings = install_endings(&mut rig);
        let step = build(&fixture, rig.extensions.clone(), provider_stalls)?;
        assert_eq!(pass(&step).await?, Some(0));
        rig.later(30);
        assert_eq!(pass(&step).await?, Some(1));
        let expected = match attribution {
            CheckoutAttribution::OtherMachine
            | CheckoutAttribution::OtherProject
            | CheckoutAttribution::NoRunTask => Vec::new(),
            _ => vec![(uuid(RUN), checkout.path().canonicalize()?)],
        };
        assert_eq!(*endings.checkpoints.lock().unwrap(), expected);
        assert_eq!(*endings.stops.lock().unwrap(), [uuid(PANE)]);
        assert_eq!(
            *endings.checkpoint_counts_at_stop.lock().unwrap(),
            [expected.len()]
        );
        assert_eq!(held(&fixture, RUN).await?["status"], "error");
        Ok(())
    })
}
