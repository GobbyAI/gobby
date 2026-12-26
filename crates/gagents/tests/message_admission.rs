//! Mailbox admission, send and acknowledgment parity with Python
//! `agents/team_communications.py`, `sessions/mailbox.py` and
//! `storage/inter_session_messages.py`, over the synthetic definitions of the v3 corpus.

#[allow(
    dead_code,
    reason = "shared with tests/mailbox.rs; this binary uses Fixture::open and RecordingWake only"
)]
mod mailbox_support;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use gobby_agents::messaging::admission::{
    DefinitionFacts, DefinitionSource, MessagingService, NO_RECIPIENTS, RECIPIENT_REFUSED, REFUSAL,
    Resolution, SENDER_MISMATCH, SeatFacts, SendFacts, SendMessage, Sender, Target, admits_sender,
    durable_seats, withheld_recipients,
};
use gobby_agents::messaging::attachments::AttachmentDraft;
use gobby_agents::messaging::{
    Mailbox, Message, WakeDispatcher, WakeOutcome, acknowledge_in, lock_represented_messages_in,
};
use gobby_core::domain_error::DomainError;
use gobby_core::hub_identity::system_session_id;
use gobby_core::mcp::{LauncherScope, ToolCaller};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use mailbox_support::{Fixture, RecordingWake};
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;
use tokio_postgres::Client;
use uuid::Uuid;

/// The synthetic definitions the v3 `agents_mcp_refuse_*` cases install.
fn definition(name: &str) -> DefinitionFacts {
    let definitions: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/agents_mcp_definitions.json"
    ))
    .unwrap();
    let body = definitions
        .as_array()
        .unwrap()
        .iter()
        .find(|definition| definition["name"] == name)
        .unwrap_or_else(|| panic!("synthetic definition {name}"));
    let strings = |field: &str| -> Vec<String> {
        body[field]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_owned())
            .collect()
    };
    DefinitionFacts {
        capabilities: strings("capabilities"),
        message_sender_capabilities: strings("message_sender_capabilities"),
    }
}

/// A seat; `None` names an unresolved, undeclared or disabled definition.
fn seat(role: Option<&str>) -> SeatFacts {
    SeatFacts {
        session_id: Uuid::new_v4(),
        operator_terminal: false,
        definition: role.map(definition),
    }
}

fn operator() -> SeatFacts {
    SeatFacts {
        session_id: Uuid::new_v4(),
        operator_terminal: true,
        definition: None,
    }
}

fn capabilities(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[test]
fn admits_sender_matches_python() {
    let restricted = definition("synthetic-restricted-recipient");
    let open = definition("synthetic-open-recipient");
    let wildcard_recipient = DefinitionFacts {
        capabilities: Vec::new(),
        message_sender_capabilities: capabilities(&["*"]),
    };
    // (label, recipient definition, sender capabilities, admitted)
    let rows: [(&str, Option<&DefinitionFacts>, Vec<String>, bool); 7] = [
        (
            "no definition admits nobody",
            None,
            capabilities(&["*"]),
            false,
        ),
        ("open admits every sender", Some(&open), Vec::new(), true),
        (
            "restricted admits a capable sender",
            Some(&restricted),
            capabilities(&["synthetic_message_sender"]),
            true,
        ),
        (
            "restricted refuses an uncapable sender",
            Some(&restricted),
            capabilities(&["synthetic_other_capability"]),
            false,
        ),
        (
            "restricted refuses a sender with none",
            Some(&restricted),
            Vec::new(),
            false,
        ),
        (
            "a sender wildcard satisfies any requirement",
            Some(&restricted),
            capabilities(&["*"]),
            true,
        ),
        (
            "a recipient wildcard is a requirement, not an opening",
            Some(&wildcard_recipient),
            capabilities(&["synthetic_other_capability"]),
            false,
        ),
    ];
    for (label, recipient, sender, admitted) in rows {
        assert_eq!(admits_sender(recipient, &sender), admitted, "{label}");
    }
}

#[test]
fn recipient_policy_matches_python() {
    struct Row {
        label: &'static str,
        sender: Option<SeatFacts>,
        daemon: bool,
        recipient: Option<SeatFacts>,
        withheld: bool,
    }
    let row = |label, sender: Option<&str>, recipient: Option<&str>, withheld| Row {
        label,
        sender: Some(seat(sender)),
        daemon: false,
        recipient: Some(seat(recipient)),
        withheld,
    };
    let rows = [
        row(
            "agents_mcp_refuse_open_to_restricted",
            Some("synthetic-open-recipient"),
            Some("synthetic-restricted-recipient"),
            true,
        ),
        row(
            "agents_mcp_refuse_open_to_unresolved",
            Some("synthetic-open-recipient"),
            None,
            true,
        ),
        row(
            "agents_mcp_refuse_uncapable_to_restricted",
            Some("synthetic-uncapable-sender"),
            Some("synthetic-restricted-recipient"),
            true,
        ),
        row(
            "agents_mcp_refuse_uncapable_to_unresolved",
            Some("synthetic-uncapable-sender"),
            None,
            true,
        ),
        row(
            "a capable sender reaches a restricted recipient",
            Some("synthetic-capable-sender"),
            Some("synthetic-restricted-recipient"),
            false,
        ),
        row(
            "a wildcard sender reaches a restricted recipient",
            Some("synthetic-wildcard-sender"),
            Some("synthetic-restricted-recipient"),
            false,
        ),
        row(
            "a sender without a definition holds no capability",
            None,
            Some("synthetic-restricted-recipient"),
            true,
        ),
        row(
            "a sender without a definition reaches an open recipient",
            None,
            Some("synthetic-open-recipient"),
            false,
        ),
        Row {
            label: "the operator terminal admits every sender",
            sender: Some(seat(Some("synthetic-uncapable-sender"))),
            daemon: false,
            recipient: Some(operator()),
            withheld: false,
        },
        Row {
            label: "the operator terminal may address any seat",
            sender: Some(operator()),
            daemon: false,
            recipient: Some(seat(None)),
            withheld: false,
        },
        Row {
            label: "the daemon may address any seat",
            sender: None,
            daemon: true,
            recipient: Some(seat(None)),
            withheld: false,
        },
        Row {
            label: "an unknown sender is withheld from every recipient",
            sender: None,
            daemon: false,
            recipient: Some(seat(Some("synthetic-open-recipient"))),
            withheld: true,
        },
        Row {
            label: "a recipient without a seat is withheld",
            sender: Some(seat(Some("synthetic-wildcard-sender"))),
            daemon: false,
            recipient: None,
            withheld: true,
        },
    ];
    for Row {
        label,
        sender,
        daemon,
        recipient,
        withheld,
    } in rows
    {
        let sender_id = sender
            .as_ref()
            .map_or_else(Uuid::new_v4, |seat| seat.session_id);
        let recipient_id = recipient
            .as_ref()
            .map_or_else(Uuid::new_v4, |seat| seat.session_id);
        let seats: Vec<SeatFacts> = sender.into_iter().chain(recipient).collect();
        let who = if daemon {
            Sender::Daemon
        } else {
            Sender::Session(sender_id)
        };
        let expected: HashSet<Uuid> = if withheld {
            HashSet::from([recipient_id])
        } else {
            HashSet::new()
        };
        assert_eq!(
            withheld_recipients(who, &seats, &[recipient_id]),
            expected,
            "{label}"
        );
    }
}

#[test]
fn fanout_policy_withholds_per_recipient() {
    let sender = seat(Some("synthetic-uncapable-sender"));
    let open = seat(Some("synthetic-open-recipient"));
    let restricted = seat(Some("synthetic-restricted-recipient"));
    let unresolved = seat(None);
    let operator = operator();
    let recipients = [
        open.session_id,
        restricted.session_id,
        unresolved.session_id,
        operator.session_id,
    ];
    let withheld = withheld_recipients(
        Sender::Session(sender.session_id),
        &[
            sender,
            open,
            restricted.clone(),
            unresolved.clone(),
            operator,
        ],
        &recipients,
    );
    assert_eq!(
        withheld,
        HashSet::from([restricted.session_id, unresolved.session_id]),
        "agents_mcp_send_project_withholds: only refused recipients are withheld"
    );
}

/// Resolution and seat facts a test pins; the production binding replaces this.
struct FixtureFacts {
    resolution: Resolution,
    seats: Vec<SeatFacts>,
}

impl SendFacts for FixtureFacts {
    fn resolve<'a>(
        &'a self,
        _from_session: Uuid,
        _target: &'a Target,
        _project_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<Resolution, DomainError>> {
        Box::pin(async move { Ok(self.resolution.clone()) })
    }

    fn seats<'a>(
        &'a self,
        _: Uuid,
        ids: &'a [Uuid],
    ) -> BoxFut<'a, Result<Vec<SeatFacts>, DomainError>> {
        Box::pin(async move {
            Ok(self
                .seats
                .iter()
                .filter(|seat| ids.contains(&seat.session_id))
                .cloned()
                .collect())
        })
    }
}

/// Seed one machine and project with a session row per seat; returns the machine.
async fn seed(client: &Client, seats: &[SeatFacts]) -> Result<Uuid> {
    let user = Uuid::new_v4();
    let machine = Uuid::new_v4();
    let project = Uuid::new_v4();
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'admission@example.invalid', 'fixture', 'fixture')",
            &[&user],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&machine, &user],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'admission-fixture')",
            &[&project],
        )
        .await?;
    for seat in seats {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ($1, $2, $3, 'codex', $4, 'idle')",
                &[
                    &seat.session_id,
                    &seat.session_id.to_string(),
                    &machine,
                    &project,
                ],
            )
            .await?;
    }
    Ok(machine)
}

/// Committed rows as (from, to, content, metadata), ordered by recipient.
async fn rows(client: &Client) -> Result<Vec<(Uuid, Uuid, String, Option<Value>)>> {
    Ok(client
        .query(
            "SELECT from_session, to_session, content, metadata_json
             FROM inter_session_messages ORDER BY to_session",
            &[],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect())
}

fn service(
    pool: Pool,
    seats: Vec<SeatFacts>,
    resolution: Resolution,
    machine: Uuid,
) -> (MessagingService, Arc<RecordingWake>) {
    let pool = Arc::new(pool);
    let wake = RecordingWake::new(Arc::clone(&pool), Vec::new(), false);
    let mailbox = Arc::new(Mailbox::new(pool, wake.clone()));
    let facts = Arc::new(FixtureFacts { resolution, seats });
    (MessagingService::new(mailbox, facts, machine), wake)
}

fn session_caller(session: Uuid) -> ToolCaller {
    ToolCaller::Session {
        session_id: session.to_string(),
        user_id: None,
        project_id: Uuid::nil().to_string(),
    }
}

fn request(caller: ToolCaller, from: Uuid, target: Target) -> SendMessage {
    SendMessage {
        caller,
        from_session: from,
        target,
        content: "  synthetic hello  ".into(),
        wake: None,
        priority: "normal".into(),
        message_type: "message".into(),
        metadata: None,
        project_id: None,
    }
}

fn direct(recipient: Uuid) -> Resolution {
    Resolution {
        target: "session".into(),
        target_id: Some(recipient),
        recipients: vec![recipient],
        fanout: false,
        selector: Map::new(),
    }
}

fn fanout(target: &str, recipients: Vec<Uuid>) -> Resolution {
    let mut selector = Map::new();
    selector.insert("synthetic_selector".into(), json!(target));
    Resolution {
        target: target.into(),
        target_id: None,
        recipients,
        fanout: true,
        selector,
    }
}

/// `agents_mcp_refuse_uncapable_to_restricted`: a refused direct send is a result with the
/// refusal, its target kept, and no row or wake (`sessions/mailbox.py:213-224`).
#[tokio::test]
async fn direct_refusal_writes_nothing() -> Result<()> {
    let fixture = Fixture::open().await?;
    let sender = seat(Some("synthetic-uncapable-sender"));
    let recipient = seat(Some("synthetic-restricted-recipient"));
    let (from, to) = (sender.session_id, recipient.session_id);
    let seats = vec![sender, recipient];
    let machine = seed(&fixture.client, &seats).await?;
    let (service, wake) = service(fixture.pool, seats, direct(to), machine);
    let result = service
        .send(request(
            session_caller(from),
            from,
            Target::Session(to.to_string()),
        ))
        .await?;
    assert_eq!(result.error_code, Some(RECIPIENT_REFUSED));
    assert_eq!(result.error.as_deref(), Some(REFUSAL));
    assert_eq!(
        (result.target.as_str(), result.target_id),
        ("session", Some(to))
    );
    assert!(result.message_ids.is_empty() && result.recipient_session_ids.is_empty());
    assert!(
        rows(&fixture.client).await?.is_empty(),
        "a refusal writes no row"
    );
    assert!(
        wake.seen.lock().unwrap().is_empty(),
        "a refusal wakes nobody"
    );
    Ok(())
}

/// `agents_mcp_send_project_withholds`: fanout persists admitted rows only and counts the
/// withheld; project fanout stays queued (`sessions/mailbox.py:225-243, 570-587`).
#[tokio::test]
async fn fanout_withholds_refused_recipients() -> Result<()> {
    let fixture = Fixture::open().await?;
    let sender = seat(Some("synthetic-uncapable-sender"));
    let open = seat(Some("synthetic-open-recipient"));
    let restricted = seat(Some("synthetic-restricted-recipient"));
    let operator = operator();
    let from = sender.session_id;
    let mut admitted = vec![open.session_id, operator.session_id];
    admitted.sort();
    let resolution = fanout(
        "project",
        vec![open.session_id, restricted.session_id, operator.session_id],
    );
    let seats = vec![sender, open, restricted, operator];
    let machine = seed(&fixture.client, &seats).await?;
    let (service, wake) = service(fixture.pool, seats, resolution, machine);
    let result = service
        .send(request(session_caller(from), from, Target::Project))
        .await?;
    assert_eq!(result.error_code, None);
    let mut recipients = result.recipient_session_ids.clone();
    recipients.sort();
    assert_eq!(recipients, admitted);
    assert_eq!(result.selector_metadata["withheld_recipients"], json!(1));
    assert!(
        result.wake_session_ids.is_empty(),
        "project fanout stays queued"
    );
    let broadcast_id = result.broadcast_id.expect("fanout carries a broadcast id");
    let rows = rows(&fixture.client).await?;
    assert_eq!(
        rows.iter().map(|row| row.1).collect::<Vec<_>>(),
        admitted,
        "only admitted recipients get a row"
    );
    for (row_from, _, content, metadata) in &rows {
        assert_eq!((*row_from, content.as_str()), (from, "synthetic hello"));
        assert_eq!(
            metadata.clone().unwrap(),
            json!({
                "wake_requested": false,
                "broadcast_id": broadcast_id.to_string(),
                "broadcast": {
                    "target": "project",
                    "target_id": null,
                    "selector": {"synthetic_selector": "project", "withheld_recipients": 1},
                },
            })
        );
    }
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

async fn attachment_copies(client: &Client) -> Result<Vec<(Uuid, Uuid, String)>> {
    Ok(client
        .query(
            "SELECT m.to_session, a.message_id, a.content
               FROM inter_session_attachments a
               JOIN inter_session_messages m ON m.id = a.message_id
              ORDER BY m.to_session",
            &[],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect())
}

#[tokio::test]
async fn direct_attachment_binds_to_the_admitted_message() -> Result<()> {
    let fixture = Fixture::open().await?;
    let sender = seat(Some("synthetic-uncapable-sender"));
    let recipient = seat(Some("synthetic-open-recipient"));
    let (from, to) = (sender.session_id, recipient.session_id);
    let seats = vec![sender, recipient];
    let machine = seed(&fixture.client, &seats).await?;
    let (service, wake) = service(fixture.pool, seats, direct(to), machine);
    let draft = AttachmentDraft::build("note.md", "text/markdown", "Café ☕").expect("valid draft");
    let result = service
        .send_with_attachment(
            request(session_caller(from), from, Target::Session(to.to_string())),
            &draft,
        )
        .await?;
    assert_eq!(result.error_code, None);
    assert_eq!(result.recipient_session_ids, vec![to]);
    assert_eq!(result.message_ids.len(), 1);
    assert_eq!(*wake.seen.lock().unwrap(), result.message_ids);
    assert_eq!(
        attachment_copies(&fixture.client).await?,
        vec![(to, result.message_ids[0], draft.content().to_owned())]
    );
    Ok(())
}

#[tokio::test]
async fn fanout_attachment_binds_only_to_admitted_messages() -> Result<()> {
    let fixture = Fixture::open().await?;
    let sender = seat(Some("synthetic-uncapable-sender"));
    let first = seat(Some("synthetic-open-recipient"));
    let withheld = seat(Some("synthetic-restricted-recipient"));
    let second = operator();
    let from = sender.session_id;
    let admitted = vec![first.session_id, second.session_id];
    let resolution = fanout(
        "project",
        vec![admitted[0], withheld.session_id, admitted[1]],
    );
    let seats = vec![sender, first, withheld, second];
    let machine = seed(&fixture.client, &seats).await?;
    let (service, wake) = service(fixture.pool, seats, resolution, machine);
    let draft = AttachmentDraft::build("note.txt", "text/plain", "document").expect("valid draft");
    let result = service
        .send_with_attachment(request(session_caller(from), from, Target::Project), &draft)
        .await?;
    assert_eq!(result.error_code, None);
    assert_eq!(result.recipient_session_ids, admitted);
    assert_eq!(result.selector_metadata["withheld_recipients"], json!(1));
    assert_eq!(result.message_ids.len(), 2);
    assert!(wake.seen.lock().unwrap().is_empty());
    let mut expected: Vec<_> = admitted
        .into_iter()
        .zip(result.message_ids)
        .map(|(to, id)| (to, id, draft.content().to_owned()))
        .collect();
    expected.sort_by_key(|row| row.0);
    assert_eq!(attachment_copies(&fixture.client).await?, expected);
    Ok(())
}

#[tokio::test]
async fn refused_attachment_send_creates_no_message_or_copy() -> Result<()> {
    let fixture = Fixture::open().await?;
    let sender = seat(Some("synthetic-uncapable-sender"));
    let recipient = seat(Some("synthetic-restricted-recipient"));
    let (from, to) = (sender.session_id, recipient.session_id);
    let seats = vec![sender, recipient];
    let machine = seed(&fixture.client, &seats).await?;
    let (service, wake) = service(fixture.pool, seats, direct(to), machine);
    let draft = AttachmentDraft::build("note.txt", "text/plain", "document").expect("valid draft");
    let result = service
        .send_with_attachment(
            request(session_caller(from), from, Target::Session(to.to_string())),
            &draft,
        )
        .await?;
    assert_eq!(result.error_code, Some(RECIPIENT_REFUSED));
    assert!(result.message_ids.is_empty());
    assert!(rows(&fixture.client).await?.is_empty());
    assert!(attachment_copies(&fixture.client).await?.is_empty());
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

/// Fanout identity and operator-comms are system-assigned and `wake_requested` is the
/// server's; other caller metadata is kept (`sessions/mailbox.py:270-290`).
#[tokio::test]
async fn caller_metadata_is_not_trusted() -> Result<()> {
    let fixture = Fixture::open().await?;
    let sender = seat(Some("synthetic-capable-sender"));
    let recipient = seat(Some("synthetic-restricted-recipient"));
    let (from, to) = (sender.session_id, recipient.session_id);
    let seats = vec![sender, recipient];
    let machine = seed(&fixture.client, &seats).await?;
    let (service, wake) = service(fixture.pool, seats, direct(to), machine);
    let mut send = request(session_caller(from), from, Target::Session(to.to_string()));
    send.metadata = Some(
        json!({
            "broadcast_id": "forged",
            "broadcast": {"target": "global"},
            "operator_comms": true,
            "wake_requested": false,
            "note": "kept",
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    let result = service.send(send).await?;
    assert_eq!(result.error_code, None);
    assert_eq!(result.recipient_session_ids, vec![to]);
    assert_eq!(result.wake_session_ids, vec![to], "a direct send wakes");
    assert_eq!(result.broadcast_id, None);
    let rows = rows(&fixture.client).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].2, "synthetic hello", "content is stripped");
    assert_eq!(
        rows[0].3.clone().unwrap(),
        json!({"note": "kept", "wake_requested": true})
    );
    assert_eq!(*wake.seen.lock().unwrap(), result.message_ids);
    assert_eq!(result.wakes.len(), 1);
    Ok(())
}

/// `agents_mcp_send_project_no_recipient`: an empty fanout is a `no_recipients` result with
/// its broadcast id and no row (`sessions/mailbox.py:247-265`).
#[tokio::test]
async fn empty_fanout_reports_no_recipients() -> Result<()> {
    let fixture = Fixture::open().await?;
    let sender = seat(Some("synthetic-open-recipient"));
    let from = sender.session_id;
    let seats = vec![sender];
    let machine = seed(&fixture.client, &seats).await?;
    let (service, wake) = service(fixture.pool, seats, fanout("global", Vec::new()), machine);
    let result = service
        .send(request(session_caller(from), from, Target::Global))
        .await?;
    assert_eq!(result.error_code, Some(NO_RECIPIENTS));
    assert_eq!(
        result.error.as_deref(),
        Some("No recipients matched the target selector.")
    );
    assert!(result.broadcast_id.is_some());
    assert!(rows(&fixture.client).await?.is_empty());
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}

/// Only verified daemon execution sends as the system session; it then reaches any seat
/// (`agent_messaging.py:281-289`, `team_communications.py:83-85`).
#[tokio::test]
async fn system_sender_requires_daemon_execution() -> Result<()> {
    let fixture = Fixture::open().await?;
    let recipient = seat(None);
    let to = recipient.session_id;
    let seats = vec![recipient];
    let machine = seed(&fixture.client, &seats).await?;
    let system = system_session_id(machine);
    let (service, wake) = service(fixture.pool, seats, direct(to), machine);
    let forged = service
        .send(request(
            session_caller(to),
            system,
            Target::Session(to.to_string()),
        ))
        .await?;
    assert_eq!(forged.error_code, Some(SENDER_MISMATCH));
    assert!(
        rows(&fixture.client).await?.is_empty(),
        "a mismatch writes no row"
    );
    let daemon = ToolCaller::DaemonOwned {
        launcher: LauncherScope::unbound(),
    };
    let sent = service
        .send(request(daemon, system, Target::Session(to.to_string())))
        .await?;
    assert_eq!(
        sent.error_code, None,
        "the daemon reaches an unresolved seat"
    );
    let rows = rows(&fixture.client).await?;
    assert_eq!(
        rows.iter().map(|row| (row.0, row.1)).collect::<Vec<_>>(),
        vec![(system, to)],
        "the system session row exists for the daemon's message"
    );
    assert_eq!(*wake.seen.lock().unwrap(), sent.message_ids);
    Ok(())
}

/// `agents_mcp_send_spawned_as_other`: an agent caller sends as its own session only
/// (`agent_messaging.py:323-335`).
#[tokio::test]
async fn spawned_caller_sends_as_itself_only() -> Result<()> {
    let fixture = Fixture::open().await?;
    let agent = seat(Some("synthetic-capable-sender"));
    let other = seat(Some("synthetic-capable-sender"));
    let recipient = seat(Some("synthetic-open-recipient"));
    let (me, them, to) = (agent.session_id, other.session_id, recipient.session_id);
    let seats = vec![agent, other, recipient];
    let machine = seed(&fixture.client, &seats).await?;
    let (service, _wake) = service(fixture.pool, seats, direct(to), machine);
    let caller = ToolCaller::Agent {
        session_id: me.to_string(),
        user_id: None,
        project_id: Uuid::nil().to_string(),
        agent_run_id: Some("synthetic-run".into()),
    };
    let result = service
        .send(request(caller, them, Target::Session(to.to_string())))
        .await?;
    assert_eq!(result.error_code, Some(SENDER_MISMATCH));
    assert!(rows(&fixture.client).await?.is_empty());
    Ok(())
}

/// Insert one message row from `from` to `to`, already delivered when `delivered`.
async fn stored(client: &Client, from: Uuid, to: Uuid, delivered: bool) -> Result<Uuid> {
    let id = Uuid::new_v4();
    client
        .execute(
            "INSERT INTO inter_session_messages
                (id, from_session, to_session, content, priority, sent_at, message_type,
                 delivered_at)
             VALUES ($1, $2, $3, 'synthetic hello', 'normal', now(), 'message',
                     CASE WHEN $4 THEN now() END)",
            &[&id, &from, &to, &delivered],
        )
        .await?;
    Ok(id)
}

async fn delivered_at(client: &Client, id: Uuid) -> Result<Option<DateTime<Utc>>> {
    Ok(client
        .query_one(
            "SELECT delivered_at FROM inter_session_messages WHERE id = $1",
            &[&id],
        )
        .await?
        .get(0))
}

/// `acknowledge_in` in its own committed transaction; the marked ids, sorted.
async fn acknowledge(pool: &Pool, session_id: Uuid, ids: &[Uuid]) -> Result<Vec<Uuid>> {
    let mut marked = pool
        .transaction(None, async |tx| acknowledge_in(tx, session_id, ids).await)
        .await?;
    marked.sort();
    Ok(marked)
}

/// Only the session's own undelivered rows are marked; another session's, already-delivered
/// and unknown ids are skipped silently, and a repeated id counts once
/// (`storage/inter_session_messages.py:343-363`).
#[tokio::test]
async fn acknowledge_marks_only_owned_undelivered() -> Result<()> {
    let fixture = Fixture::open().await?;
    let (me, other) = (seat(None), seat(None));
    let (to, foreign) = (me.session_id, other.session_id);
    seed(&fixture.client, &[me, other]).await?;
    let first = stored(&fixture.client, foreign, to, false).await?;
    let second = stored(&fixture.client, foreign, to, false).await?;
    let done = stored(&fixture.client, foreign, to, true).await?;
    let theirs = stored(&fixture.client, to, foreign, false).await?;
    let before = delivered_at(&fixture.client, done).await?;
    let mut owned = vec![first, second];
    owned.sort();
    assert!(acknowledge(&fixture.pool, to, &[]).await?.is_empty());
    let represented = [second, first, second, done, theirs, Uuid::new_v4()];
    assert_eq!(acknowledge(&fixture.pool, to, &represented).await?, owned);
    assert!(delivered_at(&fixture.client, first).await?.is_some());
    assert!(delivered_at(&fixture.client, second).await?.is_some());
    assert_eq!(
        delivered_at(&fixture.client, done).await?,
        before,
        "an already-delivered row keeps its time"
    );
    assert_eq!(
        delivered_at(&fixture.client, theirs).await?,
        None,
        "another session's row is untouched"
    );
    assert!(
        acknowledge(&fixture.pool, to, &owned).await?.is_empty(),
        "a second acknowledgment marks nothing"
    );
    Ok(())
}

/// `acknowledge_in` joins the caller's transaction and rolls back with it.
#[tokio::test]
async fn acknowledge_in_rolls_back_with_its_transaction() -> Result<()> {
    let fixture = Fixture::open().await?;
    let (me, other) = (seat(None), seat(None));
    let (to, from) = (me.session_id, other.session_id);
    seed(&fixture.client, &[me, other]).await?;
    let id = stored(&fixture.client, from, to, false).await?;
    let outcome = fixture
        .pool
        .transaction(None, async |tx| {
            assert_eq!(acknowledge_in(tx, to, &[id]).await?, vec![id]);
            Err::<(), _>(TransactionError::Aborted)
        })
        .await;
    assert!(outcome.is_err());
    assert_eq!(
        delivered_at(&fixture.client, id).await?,
        None,
        "the rollback undoes the mark"
    );
    Ok(())
}

#[tokio::test]
async fn represented_message_lock_accepts_duplicate_and_delivered_owned_ids() -> Result<()> {
    let fixture = Fixture::open().await?;
    let (me, other) = (seat(None), seat(None));
    let (to, from) = (me.session_id, other.session_id);
    seed(&fixture.client, &[me, other]).await?;
    let pending = stored(&fixture.client, from, to, false).await?;
    let prior = stored(&fixture.client, from, to, true).await?;
    let prior_delivery = delivered_at(&fixture.client, prior).await?;
    fixture
        .pool
        .transaction(None, async |tx| {
            assert!(lock_represented_messages_in(tx, to, &[]).await?);
            assert!(
                lock_represented_messages_in(tx, to, &[prior, pending, prior]).await?,
                "every distinct ID belongs to the recipient, including prior delivery"
            );
            Ok::<_, TransactionError>(())
        })
        .await?;
    assert_eq!(delivered_at(&fixture.client, pending).await?, None);
    assert_eq!(delivered_at(&fixture.client, prior).await?, prior_delivery);
    Ok(())
}

#[tokio::test]
async fn represented_message_lock_refuses_missing_and_foreign_ids_without_writes() -> Result<()> {
    let fixture = Fixture::open().await?;
    let (me, other) = (seat(None), seat(None));
    let (to, from) = (me.session_id, other.session_id);
    seed(&fixture.client, &[me, other]).await?;
    let owned = stored(&fixture.client, from, to, false).await?;
    let foreign = stored(&fixture.client, to, from, false).await?;
    let missing = Uuid::new_v4();
    for invalid in [foreign, missing] {
        let valid = fixture
            .pool
            .transaction(None, async |tx| {
                lock_represented_messages_in(tx, to, &[owned, invalid, owned]).await
            })
            .await?;
        assert!(!valid, "every represented ID must belong to the recipient");
    }
    assert_eq!(delivered_at(&fixture.client, owned).await?, None);
    assert_eq!(delivered_at(&fixture.client, foreign).await?, None);
    Ok(())
}

#[tokio::test]
async fn represented_message_lock_blocks_reassignment_until_acknowledgment_commits() -> Result<()> {
    let fixture = Fixture::open().await?;
    let (me, other) = (seat(None), seat(None));
    let (to, from) = (me.session_id, other.session_id);
    seed(&fixture.client, &[me, other]).await?;
    let id = stored(&fixture.client, from, to, false).await?;
    let contender_pid: i32 = fixture
        .client
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .try_get(0)?;
    let (locked_tx, locked_rx) = oneshot::channel::<i32>();
    let (release_tx, release_rx) = oneshot::channel();
    let holder = fixture.pool.transaction(None, async |tx| {
        assert!(
            lock_represented_messages_in(tx, to, &[id]).await?,
            "the exact owned message must be locked"
        );
        let pid = tx
            .query_one("SELECT pg_backend_pid()", &[])
            .await?
            .try_get(0)?;
        locked_tx.send(pid).expect("lock observer is active");
        release_rx.await.expect("observer releases the lock");
        assert_eq!(acknowledge_in(tx, to, &[id]).await?, vec![id]);
        Ok::<_, TransactionError>(())
    });
    tokio::pin!(holder);
    let locker_pid = tokio::select! {
        result = &mut holder => anyhow::bail!("holder ended before acquiring row lock: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), locked_rx) => result??,
    };
    let params: [&(dyn tokio_postgres::types::ToSql + Sync); 2] = [&from, &id];
    let reassign = fixture.client.execute(
        "UPDATE inter_session_messages SET to_session = $1 WHERE id = $2",
        &params,
    );
    tokio::pin!(reassign);
    let observe = fixture.pool.transaction(None, async |tx| {
        loop {
            let blocked: bool = tx
                .query_one(
                    "SELECT $1 = ANY(pg_blocking_pids($2))",
                    &[&locker_pid, &contender_pid],
                )
                .await?
                .try_get(0)?;
            if blocked {
                return Ok::<_, TransactionError>(());
            }
            tokio::task::yield_now().await;
        }
    });
    tokio::select! {
        result = &mut reassign => anyhow::bail!("reassignment bypassed the row lock: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), observe) => result??,
    }
    release_tx.send(()).expect("holder is awaiting release");
    tokio::time::timeout(Duration::from_secs(5), holder).await??;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), reassign).await??,
        1
    );
    assert!(delivered_at(&fixture.client, id).await?.is_some());
    Ok(())
}

/// Enabled definitions by role; any other role is unresolved or disabled.
struct FixtureDefinitions;

impl DefinitionSource for FixtureDefinitions {
    fn enabled<'a>(
        &'a self,
        role: &'a str,
        _project_id: Uuid,
    ) -> BoxFut<'a, Result<Option<DefinitionFacts>, DomainError>> {
        Box::pin(async move {
            Ok(match role {
                "default" => Some(DefinitionFacts::default()),
                role if role.starts_with("synthetic-") && role != "synthetic-missing" => {
                    Some(definition(role))
                }
                _ => None,
            })
        })
    }
}

/// A pinned resolution with seats read from the durable rows.
struct DurableFacts {
    resolution: Resolution,
    pool: Arc<Pool>,
}

impl SendFacts for DurableFacts {
    fn resolve<'a>(
        &'a self,
        _from_session: Uuid,
        _target: &'a Target,
        _project_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<Resolution, DomainError>> {
        Box::pin(async move { Ok(self.resolution.clone()) })
    }

    fn seats<'a>(
        &'a self,
        sender: Uuid,
        ids: &'a [Uuid],
    ) -> BoxFut<'a, Result<Vec<SeatFacts>, DomainError>> {
        Box::pin(durable_seats(&self.pool, &FixtureDefinitions, sender, ids))
    }
}

/// One session row beside `anchor` (its machine and project), with an agent run when `run`,
/// `agent_depth` = `depth` and the `_agent_type` session variable `role`.
async fn durable(
    client: &Client,
    anchor: Uuid,
    run: bool,
    depth: Option<i32>,
    role: Option<&str>,
) -> Result<Uuid> {
    let id = Uuid::new_v4();
    client
        .execute(
            "INSERT INTO sessions
                (id, external_id, machine_id, source, project_id, status, agent_depth)
             SELECT $1, $2, machine_id, 'codex', project_id, 'idle', $3
             FROM sessions WHERE id = $4",
            &[&id, &id.to_string(), &depth, &anchor],
        )
        .await?;
    if run {
        let run_id = Uuid::new_v4();
        client
            .execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt)
                 SELECT $1, machine_id, id, 'codex', 'synthetic' FROM sessions WHERE id = $2",
                &[&run_id, &anchor],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
                &[&run_id, &id],
            )
            .await?;
    }
    if let Some(role) = role {
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables)
                 VALUES ($1, jsonb_build_object('_agent_type', $2::text))",
                &[&id, &role],
            )
            .await?;
    }
    Ok(id)
}

fn facts(session_id: Uuid, operator_terminal: bool, role: Option<&str>) -> SeatFacts {
    SeatFacts {
        session_id,
        operator_terminal,
        definition: role.map(|role| match role {
            "default" => DefinitionFacts::default(),
            role => definition(role),
        }),
    }
}

/// Seat facts come from each session's own row: the operator terminal has no agent run, no
/// depth and no seat role; a run, a depth or another role makes a seat; an unresolved or
/// empty role has no definition; an id with no row is omitted
/// (`agents/team_communications.py:31-51`).
#[tokio::test]
async fn durable_seats_match_python() -> Result<()> {
    let fixture = Fixture::open().await?;
    let anchor = seat(None).session_id;
    seed(&fixture.client, &[facts(anchor, true, None)]).await?;
    let client = &fixture.client;
    let open = "synthetic-open-recipient";
    let default = durable(client, anchor, false, None, Some("default")).await?;
    let deep = durable(client, anchor, false, Some(1), None).await?;
    let run_only = durable(client, anchor, true, Some(0), None).await?;
    let spawned = durable(client, anchor, true, Some(1), Some(open)).await?;
    let roled = durable(client, anchor, false, Some(0), Some(open)).await?;
    let missing = durable(client, anchor, false, Some(0), Some("synthetic-missing")).await?;
    let empty = durable(client, anchor, false, Some(0), Some("")).await?;
    let mut expected = vec![
        facts(anchor, true, None),
        facts(default, true, Some("default")),
        facts(deep, false, None),
        facts(run_only, false, None),
        facts(spawned, false, Some(open)),
        facts(roled, false, Some(open)),
        facts(missing, false, None),
        facts(empty, false, None),
    ];
    expected.sort_by_key(|seat| seat.session_id);
    let mut ids: Vec<Uuid> = expected.iter().map(|seat| seat.session_id).collect();
    ids.push(Uuid::new_v4());
    let mut seats = durable_seats(&fixture.pool, &FixtureDefinitions, roled, &ids).await?;
    seats.sort_by_key(|seat| seat.session_id);
    assert_eq!(seats, expected, "a session with no row is omitted");
    Ok(())
}

/// The operator terminal reaches a restricted seat; a spawned row with no resolved role is
/// refused whether the gateway verified a session or an agent caller.
#[tokio::test]
async fn durable_seats_admit_by_row_for_both_caller_variants() -> Result<()> {
    let fixture = Fixture::open().await?;
    let operator = seat(None).session_id;
    let machine = seed(&fixture.client, &[facts(operator, true, None)]).await?;
    let client = &fixture.client;
    let to = durable(
        client,
        operator,
        false,
        Some(0),
        Some("synthetic-restricted-recipient"),
    )
    .await?;
    let spawned = durable(client, operator, true, Some(1), None).await?;
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(Arc::clone(&pool), Vec::new(), false);
    let mailbox = Arc::new(Mailbox::new(Arc::clone(&pool), wake));
    let send_facts = Arc::new(DurableFacts {
        resolution: direct(to),
        pool,
    });
    let service = MessagingService::new(mailbox, send_facts, machine);
    let target = || Target::Session(to.to_string());
    let admitted = service
        .send(request(session_caller(operator), operator, target()))
        .await?;
    assert_eq!(admitted.error_code, None, "{:?}", admitted.error);
    assert_eq!(admitted.recipient_session_ids, vec![to]);
    let agent = ToolCaller::Agent {
        session_id: spawned.to_string(),
        user_id: None,
        project_id: Uuid::nil().to_string(),
        agent_run_id: Some("synthetic-run".into()),
    };
    for caller in [session_caller(spawned), agent] {
        let refused = service.send(request(caller, spawned, target())).await?;
        assert_eq!(refused.error_code, Some(RECIPIENT_REFUSED));
    }
    assert_eq!(
        rows(&fixture.client).await?.len(),
        1,
        "only the operator's message is stored"
    );
    Ok(())
}

/// A session caller sends only as the session its own bearer names; naming another sender
/// is refused before anything is written. Python admits the claim
/// (`mcp_proxy/tools/agent_messaging.py:321-335`); native refuses it (decision #26208, D84).
#[tokio::test]
async fn session_caller_sends_as_itself_only() -> Result<()> {
    let fixture = Fixture::open().await?;
    let sender = seat(Some("synthetic-capable-sender"));
    let other = seat(Some("synthetic-capable-sender"));
    let recipient = seat(Some("synthetic-open-recipient"));
    let (me, them, to) = (sender.session_id, other.session_id, recipient.session_id);
    let seats = vec![sender, other, recipient];
    let machine = seed(&fixture.client, &seats).await?;
    let (service, wake) = service(fixture.pool, seats, direct(to), machine);
    let result = service
        .send(request(
            session_caller(me),
            them,
            Target::Session(to.to_string()),
        ))
        .await?;
    assert_eq!(result.error_code, Some(SENDER_MISMATCH));
    assert_eq!(
        result.error.as_deref(),
        Some("Sessions can send messages only as their own session.")
    );
    assert!(rows(&fixture.client).await?.is_empty());
    assert!(wake.seen.lock().unwrap().is_empty());
    let own = service
        .send(request(
            session_caller(me),
            me,
            Target::Session(to.to_string()),
        ))
        .await?;
    assert_eq!(own.error_code, None, "{:?}", own.error);
    Ok(())
}

/// A session caller whose verified session does not parse proves no sender, so its send is
/// refused before anything is written (fails closed; decision #26208, coordinator 50c480d5).
#[tokio::test]
async fn unparsed_session_caller_is_refused() -> Result<()> {
    let fixture = Fixture::open().await?;
    let sender = seat(Some("synthetic-capable-sender"));
    let recipient = seat(Some("synthetic-open-recipient"));
    let (me, to) = (sender.session_id, recipient.session_id);
    let seats = vec![sender, recipient];
    let machine = seed(&fixture.client, &seats).await?;
    let (service, wake) = service(fixture.pool, seats, direct(to), machine);
    let caller = ToolCaller::Session {
        session_id: "synthetic-unparsed-session".into(),
        user_id: None,
        project_id: Uuid::nil().to_string(),
    };
    let result = service
        .send(request(caller, me, Target::Session(to.to_string())))
        .await?;
    assert_eq!(result.error_code, Some(SENDER_MISMATCH));
    assert!(rows(&fixture.client).await?.is_empty());
    assert!(wake.seen.lock().unwrap().is_empty());
    Ok(())
}
