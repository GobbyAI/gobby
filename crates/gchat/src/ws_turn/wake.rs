use gobby_core::admission::Caller;
use gobby_core::family::websocket::WsSendRefused;
use gobby_core::postgres_pool::FenceCapture;

use super::*;

const WEB_CHAT_WAKE_PROMPT: &str = "[Gobby] Check messages";

/// The serving capture and mailbox check supplied by the native wake binding.
#[derive(Clone)]
pub struct WebChatWakeAdmission {
    /// The native binding supplies its armed capture. In-memory hosts have no pool.
    pub fence: Option<FenceCapture>,
    pub still_pending: Arc<dyn Fn() -> BoxFut<'static, bool> + Send + Sync>,
}

impl WebChatWakeAdmission {
    pub(super) fn is_current(&self) -> bool {
        self.fence.as_ref().is_none_or(FenceCapture::is_current)
    }

    pub(super) async fn has_pending(&self) -> bool {
        self.is_current() && (self.still_pending)().await && self.is_current()
    }
}

pub(super) async fn in_scope<F: Future>(fence: Option<FenceCapture>, work: F) -> F::Output {
    match fence {
        Some(fence) => fence.scope(work).await,
        None => work.await,
    }
}

impl ChatRuntime {
    /// Queue a hidden turn for a live chat identity. Wakes waiting for the same
    /// turn coalesce into the newest one, so a retired admission cannot take a fresh
    /// wake with it. Before preparing a provider, confirm there is still mail.
    pub fn queue_web_chat_wake_with_admission(
        &self,
        target: TurnIdentity,
        admission: WebChatWakeAdmission,
    ) -> bool {
        let Ok(executor) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let Some(host) = self.turn_host.clone() else {
            return false;
        };
        let mut intake = {
            let mut state = self.state();
            // Checked under the lock, so a retired wake never replaces a fresh one.
            if !admission.is_current() || !state.wake_target_is_current(&target) {
                return false;
            }
            let queued = state.web_chat_wakes.insert(target.clone(), Some(admission));
            if queued.is_some() {
                return true;
            }
            state.intake_closed.subscribe()
        };
        let reopen = self.preparation_handle();
        executor.spawn(async move {
            while let Some(runtime) = reopen() {
                let lock = runtime.configuration_lock(&ConfigTarget::Conversation(
                    target.conversation_id.clone(),
                ));
                let guard = tokio::select! {
                    biased;
                    _ = intake.changed() => break,
                    guard = lock.clone().lock_owned() => guard,
                };
                let Some(work) = next_wake_work(&runtime, &target) else {
                    return;
                };
                match work {
                    WakeWork::Pending(mut finished) => {
                        drop(guard);
                        drop(runtime);
                        let ready = tokio::select! {
                            biased;
                            _ = intake.changed() => false,
                            result = finished.wait_for(Option::is_some) => {
                                result.is_ok_and(|status| status.as_ref().is_some_and(Result::is_ok))
                            }
                        };
                        if !ready {
                            break;
                        }
                    }
                    WakeWork::Active(mut finished) => {
                        drop(guard);
                        drop(runtime);
                        tokio::select! {
                            biased;
                            _ = intake.changed() => break,
                            _ = finished.changed() => {},
                        }
                    }
                    WakeWork::Ready(admission) => {
                        let fence = admission.fence.clone();
                        let pending = tokio::select! {
                            biased;
                            _ = intake.changed() => break,
                            pending = in_scope(fence.clone(), admission.has_pending()) => pending,
                        };
                        if !pending || !runtime.state().wake_target_is_current(&target) {
                            continue;
                        }
                        let id = &target.conversation_id;
                        let request = TurnRequest {
                            target: target.clone(),
                            request_id: Uuid::new_v4().to_string(),
                            message_id: None,
                            provider: None,
                            model: None,
                            content: WEB_CHAT_WAKE_PROMPT.to_owned(),
                            content_blocks: Vec::new(),
                            pending: None,
                            live_config: runtime.live_configuration(id),
                            injected_context: None,
                        };
                        let mut delivery = TurnDelivery::new(Arc::new(HiddenOutput), None);
                        delivery.hidden_wake = Some(admission);
                        let caller = Caller::Internal {
                            family: "agents",
                            on_behalf: None,
                        };
                        let (_, finished) = in_scope(
                            fence,
                            runtime
                                .admit_preparation(&host, request, delivery, &caller, None, lock),
                        )
                        .await;
                        drop(guard);
                        drop(runtime);
                        tokio::select! {
                            biased;
                            _ = intake.changed() => break,
                            _ = finished => {},
                        }
                    }
                }
            }
            if let Some(runtime) = reopen() {
                runtime.state().web_chat_wakes.remove(&target);
            }
        });
        true
    }
}

enum WakeWork {
    Pending(watch::Receiver<Option<Result<(), String>>>),
    Active(watch::Receiver<()>),
    Ready(WebChatWakeAdmission),
}

fn next_wake_work(runtime: &ChatRuntime, target: &TurnIdentity) -> Option<WakeWork> {
    let mut state = runtime.state();
    if !state.wake_target_is_current(target)
        || !matches!(state.web_chat_wakes.get(target), Some(Some(_)))
    {
        state.web_chat_wakes.remove(target);
        return None;
    }
    let id = &target.conversation_id;
    if let Some(pending) = state.pending_turns.get(id) {
        return Some(WakeWork::Pending(pending.finished.clone()));
    }
    if let Some(active) = state
        .active_turns
        .get(id)
        .filter(|turn| !turn.task.is_finished())
    {
        return Some(WakeWork::Active(active.finished.clone()));
    }
    let admission = state.web_chat_wakes.insert(target.clone(), None);
    admission.flatten().map(WakeWork::Ready)
}

struct HiddenOutput;

impl WsSender for HiddenOutput {
    fn send(&self, _frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}
