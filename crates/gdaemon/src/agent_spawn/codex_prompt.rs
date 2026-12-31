//! Types the first prompt of a Codex launch on this machine through the write coordinator.

use std::sync::{Arc, PoisonError};

use gobby_agents::termination::{
    RemotePromptFailure, RemotePromptFailureOutcome, settle_local_prompt_delivery_failure_in,
};
use gobby_core::postgres_pool::FenceCapture;
use gobby_terminals::write::{Kind, Origin, Outcome, Refusal, SequenceRequest, SequenceStep, Step};
use gobby_terminals::write_api::Fence;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::hub_launch::composition::LaunchIdentity;
use crate::nodes::agents::codex_prompt::{ENTER_DELAY, Liveness, Seat, Stop, probe_limit, run};
use crate::nodes::prompt_delivery_failure::failure_reason;

use super::{NoPromptRoute, PromptRoute, SpawnHost, TerminalHealth};

/// A launch on this machine whose prompt is still to be typed.
struct HubSeat<'a> {
    host: &'a SpawnHost,
    /// `None` fails the run when the prompt is due.
    route: Option<PromptRoute>,
    run: Uuid,
    terminal: Uuid,
    prompt: &'a str,
    clean_isolation: bool,
}

impl SpawnHost {
    /// Type `prompt` once the composer shows. `None` types nothing.
    pub(super) async fn type_codex_prompt(
        &self,
        id: &LaunchIdentity,
        prompt: Option<&str>,
        clean_isolation: bool,
    ) {
        let (Some(prompt), Some(terminal)) = (prompt, id.terminal_id) else {
            return;
        };
        // Published before any spawn host exists, so a missing route does not appear later.
        let route = match self.io.prompt_route() {
            Ok(route) => Some(route),
            Err(NoPromptRoute::Unpublished) => None,
            Err(NoPromptRoute::Retired) => {
                tracing::warn!(run_id = %id.run_id, "The Codex prompt's write route is retired");
                return;
            }
        };
        run(&HubSeat {
            host: self,
            route,
            run: id.run_id,
            terminal,
            prompt,
            clean_isolation,
        })
        .await;
    }

    /// The same in the background. A relaunch does not wait for its prompt.
    pub(super) fn schedule_codex_prompt(
        self: &Arc<Self>,
        id: LaunchIdentity,
        prompt: Option<String>,
    ) {
        if prompt.is_none() {
            return;
        }
        let mut work = self.work.lock().unwrap_or_else(PoisonError::into_inner);
        if *self.stop.borrow() {
            return;
        }
        while work.try_join_next().is_some() {}
        let host = Arc::clone(self);
        let mut stop = self.stop.subscribe();
        work.spawn(FenceCapture::carry(async move {
            tokio::select! {
                _ = stop.wait_for(|stopping| *stopping) => {}
                () = host.type_codex_prompt(&id, prompt.as_deref(), false) => {}
            }
        }));
    }
}

impl Seat for HubSeat<'_> {
    fn run_id(&self) -> String {
        self.run.to_string()
    }

    fn terminal_id(&self) -> String {
        self.terminal.to_string()
    }

    /// A retired route or a lost lease ends the delivery silently: a successor owns the run.
    async fn ended(&self) -> Option<bool> {
        let fence = self.route.as_ref().and_then(|route| route.fence.as_ref());
        if *self.host.stop.borrow()
            || !self.host.fence.is_armed_for(&self.host.pool)
            || !fence.is_none_or(Fence::holds)
        {
            return Some(true);
        }
        let run = self.run;
        let active = self
            .host
            .pool
            .read_snapshot(async |tx| {
                tx.query_opt(
                    "SELECT id FROM agent_runs WHERE id = $1 AND status IN ('pending', 'running')",
                    &[&run],
                )
                .await
            })
            .await;
        active.ok().map(|row| row.is_none())
    }

    async fn pane(&self, deadline: Instant) -> Option<String> {
        let text = self.host.io.pane_text(self.run, self.terminal);
        timeout_at(probe_limit(deadline), text).await.ok().flatten()
    }

    async fn liveness(&self, deadline: Instant) -> Liveness {
        let health = self.host.io.health(self.run, self.terminal);
        match timeout_at(probe_limit(deadline), health).await {
            Ok(TerminalHealth::Dead { snapshot }) if Instant::now() < deadline => {
                Liveness::Exited(snapshot)
            }
            Ok(TerminalHealth::Live | TerminalHealth::Dead { .. }) => Liveness::Live,
            Ok(TerminalHealth::Uncertain) | Err(_) => Liveness::Unknown,
        }
    }

    /// The text, the delay and Enter are one sequence, so nothing else types in between.
    async fn type_prompt(&self) -> Result<(), Stop> {
        match self.ended().await {
            Some(true) => return Err(Stop::Cancelled),
            None => return Err(Stop::Indeterminate("the run could not be read".into())),
            Some(false) => {}
        }
        let Some(route) = &self.route else {
            return Err(Stop::Failed {
                code: "codex_prompt_delivery_unavailable",
                detail: "no terminal write route is published".to_owned(),
            });
        };
        let write = |kind, payload: &str| {
            SequenceStep::Write(Step {
                kind,
                payload: payload.to_owned(),
                submit: false,
            })
        };
        let report = route
            .coordinator
            .run_sequence(SequenceRequest {
                terminal_id: self.terminal,
                action_key: format!("codex-prompt:{}", self.run),
                origin: Origin::Automatic,
                lease: None,
                latch: true,
                steps: vec![
                    write(Kind::Text, self.prompt),
                    SequenceStep::Delay(ENTER_DELAY),
                    write(Kind::Key, "enter"),
                ],
                fence: route.fence.clone(),
            })
            .await;
        // Only codes: a detail from the terminal could repeat what was typed.
        let refused = match report.result {
            Ok(Outcome::Delivered) => return Ok(()),
            Ok(Outcome::Uncertain { .. }) => {
                let error = "the terminal did not confirm the write";
                return Err(Stop::Indeterminate(error.into()));
            }
            Ok(Outcome::Suppressed) => "suppressed".to_owned(),
            Ok(Outcome::Quarantined) => "quarantined".to_owned(),
            Err(Refusal::RetiredToken) => return Err(Stop::Cancelled),
            Err(Refusal::Write(failure)) if failure.code == "authority_lost" => {
                return Err(Stop::Cancelled);
            }
            Err(Refusal::Write(failure)) => failure.code,
            // The database can also fail after Enter, when the latch is cleared.
            Err(Refusal::Repository(_)) if report.step.is_none() => {
                return Err(Stop::Indeterminate("the write was not recorded".into()));
            }
            Err(Refusal::Repository(_)) => "database_unavailable".to_owned(),
            Err(refusal) => refusal.to_string(),
        };
        Err(Stop::Failed {
            code: "codex_prompt_delivery_failed",
            detail: format!("the write coordinator refused the spawn prompt write: {refused}"),
        })
    }

    /// Fail the run first, and stop its terminal only if that took effect.
    async fn report(&self, code: &'static str, detail: &str, pane: &str) {
        let run = self.run;
        let host = self.host;
        // A resumed Codex can show an earlier copy of the prompt.
        let pane = pane.replace(self.prompt, "[redacted prompt]");
        let reason = failure_reason(code, detail, &pane);
        let _guard = host.retirement_lock.lock().await;
        let failure = RemotePromptFailure {
            machine_id: host.machine,
            run_id: run,
            reason: &reason,
            // The terminal stays live until its stop is confirmed.
            held_terminals: &[self.terminal],
        };
        let settled = host
            .pool
            .fenced_transaction(None, async |tx| {
                let outcome =
                    settle_local_prompt_delivery_failure_in(tx, Arc::new(|_| {}), &failure).await?;
                if matches!(outcome, RemotePromptFailureOutcome::Settled { .. }) {
                    // Durable, so the retirement sweep finishes an interrupted stop.
                    tx.execute(
                        "UPDATE agent_runs SET resume_metadata_json =
                             COALESCE(resume_metadata_json, '{}'::jsonb)
                             || '{\"native_spawn_phase\":\"stop\",
                                  \"native_spawn_stop_completion\":true}'::jsonb
                         WHERE id = $1",
                        &[&run],
                    )
                    .await?;
                }
                Ok::<_, gobby_agents::runs::RunReadError>(outcome)
            })
            .await;
        match settled {
            Ok(RemotePromptFailureOutcome::Settled { terminal }) => {
                tracing::warn!(run_id = %run, code, "Codex prompt delivery failed");
                if let Some(bound) = terminal {
                    host.stop_and_retire(run, self.terminal, self.clean_isolation, Some(bound))
                        .await;
                }
            }
            Ok(_) => {
                tracing::info!(run_id = %run, code, "A late Codex prompt failure changed nothing");
            }
            Err(_) => {
                tracing::warn!(run_id = %run, code, "Codex prompt failure was not committed");
            }
        }
    }
}
