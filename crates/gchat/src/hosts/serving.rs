//! Serving retirement reaches the provider even while preparation owns the target gate.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::time::{Instant, timeout_at};

use super::{Registry, Session, StopOutcome, TurnIdentity, UNAVAILABLE};

#[derive(Default)]
pub(super) struct ServingStops(Mutex<HashSet<TurnIdentity>>);

impl ServingStops {
    pub(super) fn lock(&self) -> MutexGuard<'_, HashSet<TurnIdentity>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn enter<'a>(&'a self, target: &'a TurnIdentity) -> Result<ServingStop<'a>, String> {
        if !self.lock().insert(target.clone()) {
            return Err(UNAVAILABLE.into());
        }
        Ok(ServingStop {
            stops: self,
            target,
        })
    }
}

struct ServingStop<'a> {
    stops: &'a ServingStops,
    target: &'a TurnIdentity,
}

impl Drop for ServingStop<'_> {
    fn drop(&mut self) {
        self.stops.lock().remove(self.target);
    }
}

fn revoke(session: &Session) {
    session.revoke(true, None);
    session.state().must_stop = true;
}

impl Registry {
    pub(super) async fn end_serving(
        &self,
        target: &TurnIdentity,
        deadline: Instant,
    ) -> Result<(), String> {
        let _retiring = self.serving_stops.enter(target)?;
        let live = self.sessions().get(target).cloned();
        if let Some(live) = &live {
            revoke(live);
        }

        let now = Instant::now();
        let gate_deadline = now + deadline.saturating_duration_since(now) / 3;
        let mut gate = std::pin::pin!(self.lock(target));
        let mut confirmed = None;
        let _gate = match timeout_at(gate_deadline, &mut gate).await {
            Ok(guard) => guard,
            Err(_) => {
                // Keep our place on the gate while cutting the startup or write that owns it.
                let live = self.sessions().get(target).cloned();
                if let Some(live) = live {
                    revoke(&live);
                    if matches!(stop_provider(&live, deadline).await?, StopOutcome::Stopped) {
                        confirmed = Some(live);
                    }
                }
                timeout_at(deadline, &mut gate)
                    .await
                    .map_err(|_| UNAVAILABLE)?
            }
        };

        self.storage_generations().remove(target);
        let session = self.sessions().get(target).cloned();
        if let Some(session) = session {
            revoke(&session);
            let now = Instant::now();
            let settle = now + deadline.saturating_duration_since(now) / 3;
            let _ = timeout_at(settle, async {
                session.join_interrupt().await;
                session.wait_for_writes().await;
            })
            .await;
            if confirmed
                .as_ref()
                .is_none_or(|early| !Arc::ptr_eq(early, &session))
            {
                stop_provider(&session, deadline).await?;
            }
            self.sessions().remove(target);
        }
        Ok(())
    }
}

async fn stop_provider(session: &Session, deadline: Instant) -> Result<StopOutcome, String> {
    timeout_at(
        deadline,
        session.provider.stop_serving(&session.target, deadline),
    )
    .await
    .map_err(|_| UNAVAILABLE)?
}
