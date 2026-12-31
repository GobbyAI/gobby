//! Dormant native AGY turn host.
//!
//! AGY stream-json has no per-prompt correlation ID. A duplicate terminal frame
//! emitted after the next write starts can look like that turn's result. Only
//! turns that read a terminal may reuse the child, and unread stdout is checked
//! at prepare and again before writing.
use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gobby_core::child::ProviderEnvironment;
use gobby_core::route_family::BoxFut;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use super::launch::ProviderLaunch;
use super::state::Callbacks;
use super::{ProviderHost, StopOutcome};
use crate::turn_output::{STREAM_UNAVAILABLE, TurnStreamError};
use crate::ws_turn::{TurnCompletion, TurnIdentity, TurnOutput, TurnRequest, TurnSession};

mod launch;
mod process;
mod stream;

pub use launch::LaunchConfig;
use process::{Process, Slot};

pub(super) struct Unavailable;
impl ProviderHost for Unavailable {}

/// The native host is supplied explicitly by the chat launch owner.
pub struct Host {
    config: Arc<LaunchConfig>,
    slots: Mutex<HashMap<TurnIdentity, Arc<Slot>>>,
}

impl Host {
    pub fn new(config: LaunchConfig) -> Self {
        Self {
            config: Arc::new(config),
            slots: Mutex::default(),
        }
    }

    fn slots(&self) -> MutexGuard<'_, HashMap<TurnIdentity, Arc<Slot>>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn slot(&self, target: &TurnIdentity) -> Option<Arc<Slot>> {
        self.slots().get(target).cloned()
    }

    async fn retire(
        &self,
        target: &TurnIdentity,
        deadline: Option<Instant>,
    ) -> Result<StopOutcome, String> {
        let Some(slot) = self.slot(target) else {
            return Ok(StopOutcome::AlreadyGone);
        };
        slot.stop(deadline).await.map_err(|_| STREAM_UNAVAILABLE)?;
        let mut slots = self.slots();
        if slots
            .get(target)
            .is_some_and(|current| Arc::ptr_eq(current, &slot))
        {
            slots.remove(target);
        }
        Ok(StopOutcome::Stopped)
    }
}

impl ProviderHost for Host {
    fn needs_new_launch(&self, target: &TurnIdentity) -> bool {
        self.slot(target).is_none_or(|slot| slot.needs_launch())
    }

    fn start<'a>(
        &'a self,
        request: &'a TurnRequest,
        mut launch: ProviderLaunch,
    ) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            let target = &request.target;
            if launch.agy_hook_proof.is_none() {
                return Err(STREAM_UNAVAILABLE.into());
            }
            self.retire(target, None).await?;
            let mut config = request.live_config.clone().unwrap_or_default();
            config.provider = Some("agy".into());
            config.mode = launch.permission_mode;
            config.workspace_generation = launch.workspace_generation;
            let session_ref = launch
                .session_ref
                .take()
                .unwrap_or_else(|| target.session_id.clone());
            let slot = {
                use std::collections::hash_map::Entry;

                let mut slots = self.slots();
                let Entry::Vacant(entry) = slots.entry(target.clone()) else {
                    return Err(STREAM_UNAVAILABLE.into());
                };
                let owner = self.config.clone();
                let target = target.clone();
                entry
                    .insert(Arc::new(Slot::launch(move |cancel| async move {
                        let resume = launch.provider_resume_id.take();
                        let prepared = owner
                            .prepare(&target, &mut launch, resume.as_deref())
                            .await?;
                        if cancel.is_cancelled() {
                            return None;
                        }
                        Process::spawn(
                            prepared,
                            &owner.watchdog_executable,
                            resume,
                            launch.system_prompt_override,
                        )
                        .await
                    })))
                    .clone()
            };
            if !slot.finish_launch().await.map_err(|_| STREAM_UNAVAILABLE)? {
                if !slot.launch_cancelled() {
                    self.retire(target, None).await?;
                }
                return Err(STREAM_UNAVAILABLE.into());
            }
            Ok(TurnSession {
                config,
                message_id: request
                    .message_id
                    .clone()
                    .unwrap_or_else(|| Uuid::new_v4().to_string()),
                session_ref,
                current_branch: None,
                worktree_path: None,
                plan_auto_switch: false,
                available_commands: None,
            })
        })
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
        callbacks: Callbacks,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            let slot = self
                .slot(&request.target)
                .ok_or(TurnStreamError::Connection)?;
            let (mut active, mut cancel) = slot.begin().await.ok_or(TurnStreamError::Connection)?;
            let timeout = prompt_idle_timeout(None, &self.config.environment);
            let result = tokio::select! {
                biased;
                _ = cancel.wait_for(|cancelled| *cancelled) => Err(TurnStreamError::Connection),
                result = stream::turn(active.process(), request, output, &callbacks, timeout) => result,
            };
            if result.is_ok() {
                active.keep();
            }
            result
        })
    }

    fn interrupt<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move { self.retire(target, None).await.map(|_| ()) })
    }

    fn switch_model<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            if !launch::valid_value(model) {
                return Err(STREAM_UNAVAILABLE.into());
            }
            self.retire(target, None).await.map(|_| ())
        })
    }

    fn stop<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(self.retire(target, None))
    }

    fn stop_serving<'a>(
        &'a self,
        target: &'a TurnIdentity,
        deadline: Instant,
    ) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(async move {
            timeout_at(deadline, self.retire(target, Some(deadline)))
                .await
                .map_err(|_| STREAM_UNAVAILABLE.to_string())?
        })
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
impl Host {
    fn for_test(
        executable: std::path::PathBuf,
        environment: ProviderEnvironment,
        sandbox: Option<gobby_core::acp::SandboxPrepare>,
    ) -> Self {
        let watchdog_executable = std::env::var_os("GOBBY_TEST_FAKE_CHILD")
            .map(std::path::PathBuf::from)
            .expect("nextest fake-child watchdog executable");
        Self::new(LaunchConfig {
            executable,
            environment,
            sandbox,
            watchdog_executable,
        })
    }
}

fn prompt_idle_timeout(explicit: Option<f64>, environment: &ProviderEnvironment) -> Duration {
    use gobby_core::acp::prompt_idle_timeout as timeout;

    let environment = environment
        .get(OsStr::new("GOBBY_AGY_ACP_PROMPT_TIMEOUT_SECONDS"))
        .map(|value| value.as_os_str());
    let now = std::time::Instant::now();
    let usable = |duration| now.checked_add(duration).is_some() && !duration.is_zero();
    let preferred = timeout(explicit, environment);
    if usable(preferred) {
        return preferred;
    }
    let configured = timeout(None, environment);
    if usable(configured) {
        return configured;
    }
    timeout(None, None)
}

#[cfg(test)]
mod tests;
