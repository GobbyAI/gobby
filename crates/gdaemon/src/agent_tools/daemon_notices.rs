use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use gobby_agents::messaging::admission::{MessagingService, SendMessage, Target};
use gobby_agents::messaging::mailbox::{Mailbox, NoticeWakeProgress, WakeOutcome};
use gobby_core::hub_identity::system_session_id;
use gobby_core::mcp::{LauncherScope, ToolCaller};
use gobby_core::postgres_pool::Pool;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use super::attachment_facts::MailboxFacts;
use super::attachment_wakes::WorkerWake;
use crate::admin_lifecycle::ports::{Notice, NoticePort};
use crate::lifecycle::stop::budget::NOTICE;
use crate::lifecycle::worker_exchange::StopFlag;
use crate::lifecycle::worker_ops::WorkerOps;

#[cfg(test)]
mod selection_tests;

/// Notice delivery available at the selected activation stage.
#[cfg(any(unix, test))]
#[derive(Clone, Copy, Debug)]
pub enum DaemonNoticeMode {
    Legacy,
    MailboxWithWorkerWake,
    MailboxWithNativeWake,
}

/// Lifecycle point that owns one daemon announcement.
#[cfg(any(unix, test))]
#[derive(Clone, Copy, Debug)]
pub enum DaemonNoticeEvent {
    Hold { worker_stopping: bool },
    BackAfterHealthyAdmission,
}

/// The sole route that persists and attempts to wake recipients of a notice.
#[cfg(any(unix, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonNoticeRoute {
    PythonShutdown,
    WorkerOperation,
    MailboxWithWorkerWake,
    MailboxWithNativeWake,
}

/// Select HOLD and BACK together so activation assigns each notice one producer.
/// Before native wake, a stopping worker sends HOLD from its existing shutdown
/// sequence. The stop fence has already closed its operation channel.
#[cfg(any(unix, test))]
pub fn select_daemon_notice(mode: DaemonNoticeMode, event: DaemonNoticeEvent) -> DaemonNoticeRoute {
    match (mode, event) {
        (
            DaemonNoticeMode::Legacy | DaemonNoticeMode::MailboxWithWorkerWake,
            DaemonNoticeEvent::Hold {
                worker_stopping: true,
            },
        ) => DaemonNoticeRoute::PythonShutdown,
        (DaemonNoticeMode::Legacy, _) => DaemonNoticeRoute::WorkerOperation,
        (DaemonNoticeMode::MailboxWithWorkerWake, _) => DaemonNoticeRoute::MailboxWithWorkerWake,
        (DaemonNoticeMode::MailboxWithNativeWake, _) => DaemonNoticeRoute::MailboxWithNativeWake,
    }
}

const HOLD: &str = concat!(
    "DAEMON HOLD: a daemon restart or cutover is in progress. ",
    "gobby-sessions:get_handoff stays allowed and is required: consume a pending handoff now, ",
    "without waiting for DAEMON BACK. gobby-agents:wait_for_coordination and ",
    "gobby-agents:send_message stay allowed. Pause other task work until DAEMON BACK."
);
const BACK: &str = "DAEMON BACK: the daemon is healthy. Resume task work.";

pub(crate) struct MailboxNotices {
    messaging: MessagingService,
    sender: Uuid,
}

impl MailboxNotices {
    pub(crate) fn new(pool: Arc<Pool>, machine_id: Uuid, worker_ops: WorkerOps) -> Self {
        #[cfg(windows)]
        let _ = worker_ops;
        let wake = WorkerWake {
            pool: Arc::clone(&pool),
            #[cfg(unix)]
            worker_ops,
            #[cfg(not(unix))]
            worker_ops: std::marker::PhantomData::<crate::lifecycle::worker_channel::WorkerLink>,
            #[cfg(unix)]
            notice: true,
        };
        let mailbox = Arc::new(Mailbox::new(Arc::clone(&pool), Arc::new(wake)));
        Self {
            messaging: MessagingService::new(mailbox, Arc::new(MailboxFacts(pool)), machine_id),
            sender: system_session_id(machine_id),
        }
    }
}

impl MailboxNotices {
    #[cfg(unix)]
    pub(crate) async fn send_back(
        &self,
        deadline: Instant,
        generation_started_at: DateTime<Utc>,
        stop: &StopFlag,
    ) {
        self.send_notice(Notice::Back, deadline, Some((generation_started_at, stop)))
            .await;
    }

    async fn send_notice(
        &self,
        notice: Notice,
        deadline: Instant,
        back_fence: Option<(DateTime<Utc>, &StopFlag)>,
    ) {
        let content = match notice {
            Notice::Hold => HOLD,
            Notice::Back => BACK,
        };
        let deadline = deadline.min(Instant::now() + NOTICE);
        let request = SendMessage {
            caller: ToolCaller::DaemonOwned {
                launcher: LauncherScope::unbound(),
            },
            from_session: self.sender,
            target: Target::Global,
            content: content.into(),
            // An idle seat has nothing to pause; BACK wakes it once the daemon is healthy.
            wake: Some(matches!(notice, Notice::Back)),
            priority: "normal".into(),
            message_type: "daemon_notice".into(),
            metadata: None,
            project_id: None,
        };
        let mut progress = NoticeWakeProgress::default();
        let send = async {
            match back_fence {
                Some((generation_started_at, stop)) => {
                    self.messaging
                        .send_daemon_back(
                            request,
                            generation_started_at,
                            HOLD,
                            &|| stop.is_set(),
                            &mut progress,
                        )
                        .await
                }
                None => {
                    self.messaging
                        .send_daemon_notice(request, &mut progress)
                        .await
                }
            }
        };
        let result = timeout_at(deadline, send).await;
        let (wakes, unresolved) = match &result {
            Ok(Ok(result)) => (result.wakes.as_slice(), "unknown"),
            Ok(Err(_)) => (&[][..], "failed"),
            Err(_) => (&[][..], "deadline"),
        };
        let wakes: HashMap<_, _> = wakes.iter().map(|wake| (wake.message_id, wake)).collect();
        for recipient in progress.recipients() {
            let reason = if matches!(notice, Notice::Hold) {
                "queued"
            } else if recipient.mailbox_consumed {
                "mailbox_consumed"
            } else {
                wakes
                    .get(&recipient.message_id)
                    .filter(|wake| wake.session_id == recipient.session_id)
                    .map_or(unresolved, |wake| notice_wake_reason(wake))
            };
            tracing::info!(target: "gobby.lifecycle", ?notice, session_id = %recipient.session_id,
                message_id = %recipient.message_id, reason, "Daemon notice wake outcome");
        }
        match result {
            Ok(Ok(result)) if result.error.is_none() => {}
            Ok(Ok(result)) => {
                tracing::warn!(target: "gobby.lifecycle", ?notice, error_code = ?result.error_code, "Daemon notice refused");
            }
            Ok(Err(error)) => {
                tracing::warn!(target: "gobby.lifecycle", ?notice, %error, "Daemon notice failed");
            }
            Err(_) => {
                tracing::warn!(target: "gobby.lifecycle", ?notice, "Daemon notice reached its deadline");
            }
        }
    }
}

fn notice_wake_reason(wake: &WakeOutcome) -> &str {
    if wake.delivered {
        return "delivered";
    }
    let code = wake.details["error_code"].as_str();
    match code {
        Some("wake_dispatch_failed" | "wake_dispatch_unavailable" | "wake_dispatch_capacity") => {
            "failed"
        }
        Some("wake_completion_unknown" | "wake_completion_pending") => "unknown",
        _ => wake.details["decline_reason"].as_str().unwrap_or_else(|| {
            if wake.details["error_message"].is_string() {
                "failed"
            } else {
                code.unwrap_or("unknown")
            }
        }),
    }
}

impl NoticePort for MailboxNotices {
    fn send(&self, notice: Notice, deadline: Instant) -> BoxFuture<'_, ()> {
        Box::pin(self.send_notice(notice, deadline, None))
    }
}

#[cfg(test)]
mod notice_outcome_tests;
