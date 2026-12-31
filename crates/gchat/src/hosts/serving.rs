//! Serving retirement reaches the provider even while preparation owns the target gate.

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::{Instant, timeout_at};

use super::{Registry, Session, TurnIdentity, UNAVAILABLE};

// Pause between attempts. The configured shutdown deadline limits the total wait.
const STOP_PROBE_INTERVAL: Duration = Duration::from_millis(50);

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
        let mut probe_at = now + deadline.saturating_duration_since(now) / 3;
        let mut gate = std::pin::pin!(self.lock(target));
        let _gate = loop {
            if let Ok(guard) = timeout_at(probe_at, &mut gate).await {
                break guard;
            }
            if Instant::now() >= deadline {
                return Err(UNAVAILABLE.into());
            }
            // Keep our place on the gate. Preparation may reserve a slot after this probe.
            let live = self.sessions().get(target).cloned();
            if let Some(live) = live {
                revoke(&live);
                let _ = stop_provider(&live, deadline).await;
            }
            probe_at = (Instant::now() + STOP_PROBE_INTERVAL).min(deadline);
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
            // Only a stop under the gate can confirm that no replacement slot remains.
            stop_provider(&session, deadline).await?;
            self.sessions().remove(target);
        }
        Ok(())
    }
}

async fn stop_provider(session: &Session, deadline: Instant) -> Result<(), String> {
    timeout_at(
        deadline,
        session.provider.stop_serving(&session.target, deadline),
    )
    .await
    .map_err(|_| UNAVAILABLE)??;
    Ok(())
}
