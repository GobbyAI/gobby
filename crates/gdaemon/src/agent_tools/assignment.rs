use std::sync::Arc;

use gobby_agents::messaging::admission::{MessagingService, SendMessage, Target};
use gobby_agents::messaging::mailbox::Mailbox;
use gobby_core::daemon_git::DaemonGit;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::Extensions;
use gobby_core::hub_identity::system_session_id;
use gobby_core::mcp::{LauncherScope, ToolCaller};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_tasks::{AssignmentNotifier, AssignmentNotifierPort, CheckoutProbePort};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::attachment_facts::MailboxFacts;
use super::attachment_wakes::WorkerWake;
use crate::task_checkout_probe::GitCheckoutProbe;

/// Put the assignment notifier, and the probe that reads a claimant's earlier edits, in the
/// extensions serve starts the families with. Without a UUID machine ID it binds nothing, and
/// the Tasks family leaves the claim route proxied.
pub fn install_assignment_notifier(
    extensions: &mut Extensions,
    pool: &Arc<Pool>,
    machine_id: Option<&str>,
    #[cfg(unix)] worker_ops: crate::lifecycle::worker_ops::WorkerOps,
) {
    let Some(machine_id) = machine_id.and_then(|id| Uuid::parse_str(id).ok()) else {
        tracing::warn!(
            target: "gobby.daemon",
            "gdaemon serve: task assignment notices need a UUID machine ID; the claim route stays proxied"
        );
        return;
    };
    extensions.insert(CheckoutProbePort(Arc::new(GitCheckoutProbe::new(
        Arc::clone(pool),
        DaemonGit::new(),
        machine_id,
    ))));
    extensions.insert(assignment_notifier(
        Arc::clone(pool),
        machine_id,
        #[cfg(unix)]
        worker_ops,
    ));
}

/// Bind the claim route to the daemon's native mailbox and live wake dispatcher.
fn assignment_notifier(
    pool: Arc<Pool>,
    machine_id: Uuid,
    #[cfg(unix)] worker_ops: crate::lifecycle::worker_ops::WorkerOps,
) -> AssignmentNotifierPort {
    let wake = WorkerWake {
        pool: Arc::clone(&pool),
        #[cfg(unix)]
        worker_ops,
        #[cfg(not(unix))]
        worker_ops: std::marker::PhantomData::<crate::lifecycle::worker_channel::WorkerLink>,
        #[cfg(unix)]
        notice: false,
    };
    let mailbox = Arc::new(Mailbox::new(Arc::clone(&pool), Arc::new(wake)));
    AssignmentNotifierPort(Arc::new(MailboxAssignment {
        service: MessagingService::new(mailbox, Arc::new(MailboxFacts(pool)), machine_id),
        sender: system_session_id(machine_id),
    }))
}

struct MailboxAssignment {
    service: MessagingService,
    sender: Uuid,
}

impl AssignmentNotifier for MailboxAssignment {
    fn notify<'a>(
        &'a self,
        task: &'a Value,
        recipient: Uuid,
    ) -> BoxFut<'a, Result<(), DomainError>> {
        Box::pin(async move {
            let id = task["id"].as_str().ok_or_else(|| {
                DomainError::new(DomainErrorClass::Internal, "Claimed task has no ID")
            })?;
            let project_id = task["project_id"]
                .as_str()
                .and_then(|project| project.parse().ok())
                .ok_or_else(|| {
                    DomainError::new(DomainErrorClass::Internal, "Claimed task has no project")
                })?;
            let reference = nonblank(&task["ref"], "(unknown-ref)");
            let title = nonblank(&task["title"], "(Untitled)");
            let state = &task["state"];
            let status = if state["is_closed"] == true {
                "closed"
            } else if state["is_escalated"] == true {
                "escalated"
            } else {
                "open"
            };
            let metadata = Map::from_iter([
                ("task_id".into(), json!(id)),
                ("task_ref".into(), json!(reference)),
                ("task_title".into(), json!(title)),
                ("task_status".into(), json!(status)),
                ("assigned_session_id".into(), json!(recipient)),
            ]);
            let response = self
                .service
                .send(SendMessage {
                    caller: ToolCaller::DaemonOwned {
                        launcher: LauncherScope::unbound(),
                    },
                    from_session: self.sender,
                    target: Target::Session(recipient.to_string()),
                    content: format!("{reference} assigned: {title}"),
                    wake: Some(true),
                    priority: "high".into(),
                    message_type: "task_assignment".into(),
                    metadata: Some(metadata),
                    project_id: Some(project_id),
                })
                .await?;
            if let Some(error) = response.error {
                return Err(DomainError::new(DomainErrorClass::Validation, error));
            }
            Ok(())
        })
    }
}

fn nonblank<'a>(value: &'a Value, fallback: &'static str) -> &'a str {
    value
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(fallback)
}
