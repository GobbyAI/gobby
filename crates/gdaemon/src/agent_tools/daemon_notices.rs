use std::sync::Arc;

use futures_util::future::BoxFuture;
use gobby_agents::messaging::admission::{MessagingService, SendMessage, Target};
use gobby_agents::messaging::mailbox::Mailbox;
use gobby_core::hub_identity::system_session_id;
use gobby_core::mcp::{LauncherScope, ToolCaller};
use gobby_core::postgres_pool::Pool;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use super::attachment_facts::MailboxFacts;
use super::attachment_wakes::WorkerWake;
use crate::admin_lifecycle::ports::{Notice, NoticePort};
use crate::lifecycle::stop::budget::NOTICE;
use crate::lifecycle::worker_ops::WorkerOps;

#[cfg(test)]
mod selection_tests;

/// Notice delivery available at the selected activation stage.
#[derive(Clone, Copy, Debug)]
pub enum DaemonNoticeMode {
    Legacy,
    MailboxWithWorkerWake,
    MailboxWithNativeWake,
}

/// Lifecycle point that owns one daemon announcement.
#[derive(Clone, Copy, Debug)]
pub enum DaemonNoticeEvent {
    Hold { worker_stopping: bool },
    BackAfterHealthyAdmission,
}

/// The sole route that persists and attempts to wake recipients of a notice.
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
        let wake = WorkerWake {
            pool: Arc::clone(&pool),
            worker_ops,
            notice: true,
        };
        let mailbox = Arc::new(Mailbox::new(Arc::clone(&pool), Arc::new(wake)));
        Self {
            messaging: MessagingService::new(mailbox, Arc::new(MailboxFacts(pool)), machine_id),
            sender: system_session_id(machine_id),
        }
    }
}

impl NoticePort for MailboxNotices {
    fn send(&self, notice: Notice, deadline: Instant) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let content = match notice {
                Notice::Hold => HOLD,
                Notice::Back => BACK,
            };
            let deadline = deadline.min(Instant::now() + NOTICE);
            let send = self.messaging.send(SendMessage {
                caller: ToolCaller::DaemonOwned {
                    launcher: LauncherScope::unbound(),
                },
                from_session: self.sender,
                target: Target::Global,
                content: content.into(),
                wake: Some(true),
                priority: "normal".into(),
                message_type: "daemon_notice".into(),
                metadata: None,
                project_id: None,
            });
            match timeout_at(deadline, send).await {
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
        })
    }
}
