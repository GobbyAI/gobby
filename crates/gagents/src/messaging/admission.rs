//! Definition-controlled mailbox admission (Python `agents/team_communications.py`).

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::capabilities::holds_capability;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::hub_identity::{system_session_external_id, system_session_id};
use gobby_core::mcp::ToolCaller;
use gobby_core::postgres_pool::{LockTarget, Pool, Transaction, TransactionError};
use gobby_core::project::PERSONAL_PROJECT_ID;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::attachments::AttachmentDraft;
use super::mailbox::{BackFence, Mailbox, Message, NoticeWakeProgress, WakeOutcome};

/// The error code of a direct send the recipient definition refuses (`RECIPIENT_REFUSED`).
pub const RECIPIENT_REFUSED: &str = "message_recipient_not_allowed";

/// The refusal text a direct send returns (`REFUSAL`).
pub const REFUSAL: &str = "The recipient definition does not admit this sender's capabilities. \
     Report to the report_to session named in your launch prompt, or through your report route. \
     Use gobby-agents:send_message(target='session', target_id=<report route>).";

/// The messaging fields of an enabled installed agent definition.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DefinitionFacts {
    pub capabilities: Vec<String>,
    pub message_sender_capabilities: Vec<String>,
}

/// One session's admission facts: Python's `_SEATS` row with its resolved definition.
/// `definition` is `None` when the seat names no role, or its definition does not
/// resolve or is disabled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeatFacts {
    pub session_id: Uuid,
    pub operator_terminal: bool,
    pub definition: Option<DefinitionFacts>,
}

/// Who a send is admitted for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sender {
    /// The system session or verified daemon-owned execution: admitted everywhere.
    Daemon,
    /// A session sender, judged by its seat facts.
    Session(Uuid),
}

/// Whether a recipient definition admits a sender holding `sender_capabilities`
/// (`admits_sender`). A definition declaring no `message_sender_capabilities` admits every
/// sender; one that declares them admits a sender holding any of them, where only the
/// sender's `*` is a wildcard. No definition admits nobody.
pub fn admits_sender(definition: Option<&DefinitionFacts>, sender_capabilities: &[String]) -> bool {
    let Some(definition) = definition else {
        return false;
    };
    definition.message_sender_capabilities.is_empty()
        || definition
            .message_sender_capabilities
            .iter()
            .any(|required| holds_capability(sender_capabilities, required))
}

/// The recipients `sender` may not address, given the seats of the sender and recipients
/// (`recipient_policy`). The daemon and the operator terminal address every seat, an unknown
/// sender none; the operator terminal admits every sender.
pub fn withheld_recipients(
    sender: Sender,
    seats: &[SeatFacts],
    recipients: &[Uuid],
) -> HashSet<Uuid> {
    let Sender::Session(sender_id) = sender else {
        return HashSet::new();
    };
    let seat = |id: Uuid| seats.iter().find(|seat| seat.session_id == id);
    let Some(sender_seat) = seat(sender_id) else {
        return recipients.iter().copied().collect();
    };
    if sender_seat.operator_terminal {
        return HashSet::new();
    }
    let capabilities = sender_seat
        .definition
        .as_ref()
        .map_or(&[][..], |definition| &definition.capabilities[..]);
    recipients
        .iter()
        .copied()
        .filter(|&recipient| match seat(recipient) {
            Some(seat) if seat.operator_terminal => false,
            found => !admits_sender(
                found.and_then(|seat| seat.definition.as_ref()),
                capabilities,
            ),
        })
        .collect()
}

/// The error code of a send whose claimed sender the verified caller may not use.
pub const SENDER_MISMATCH: &str = "send_message_sender_mismatch";

/// The error code of a fanout that resolved no recipient.
pub const NO_RECIPIENTS: &str = "no_recipients";

const SYSTEM_SENDER_REFUSAL: &str = "Only daemon-owned execution can send as the system session.";
const SPAWNED_SENDER_REFUSAL: &str = "Spawned agents can send messages only as their own session.";
const SESSION_SENDER_REFUSAL: &str = "Sessions can send messages only as their own session.";
const NO_RECIPIENTS_ERROR: &str = "No recipients matched the target selector.";

/// Serializes the system session bootstrap (Python `SystemSessionBootstrap`), with the key
/// `hub_identity::ensure_system_session` locks.
pub(super) struct SystemSessionBootstrap;

impl LockTarget for SystemSessionBootstrap {
    /// Python's `SystemSessionBootstrap.PRIORITY`.
    fn priority(&self) -> i32 {
        800
    }

    fn keys(&self) -> Vec<String> {
        vec!["system_session_bootstrap".to_owned()]
    }
}

/// A send's target selector as the caller names it; references are `#N`,
/// `<project>#N` or a UUID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Global,
    Project,
    Parent,
    Session(String),
    Agent(String),
}

/// One send as the MCP tool receives it. Only `caller` is verified, by the gateway;
/// every other field is caller input.
#[derive(Clone, Debug)]
pub struct SendMessage {
    pub caller: ToolCaller,
    pub from_session: Uuid,
    pub target: Target,
    pub content: String,
    pub wake: Option<bool>,
    pub priority: String,
    pub message_type: String,
    pub metadata: Option<Map<String, Value>>,
    pub project_id: Option<Uuid>,
}

/// A resolved target selector (Python `MailboxTargetResolution`).
#[derive(Clone, Debug, PartialEq)]
pub struct Resolution {
    pub target: String,
    pub target_id: Option<Uuid>,
    pub recipients: Vec<Uuid>,
    pub fanout: bool,
    pub selector: Map<String, Value>,
}

/// The session and definition facts a send reads.
pub trait SendFacts: Send + Sync {
    fn resolve<'a>(
        &'a self,
        from_session: Uuid,
        target: &'a Target,
        project_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<Resolution, DomainError>>;

    /// Load the seats needed for admission. `ids` includes the sender.
    fn seats<'a>(
        &'a self,
        sender: Uuid,
        ids: &'a [Uuid],
    ) -> BoxFut<'a, Result<Vec<SeatFacts>, DomainError>>;
}

/// Evaluate recipient admission using the same installed seat facts for sends and wakes.
pub async fn recipient_policy(
    facts: &dyn SendFacts,
    sender: Sender,
    recipients: &[Uuid],
) -> Result<HashSet<Uuid>, DomainError> {
    let Sender::Session(sender_id) = sender else {
        return Ok(HashSet::new());
    };
    let ids: Vec<Uuid> = std::iter::once(sender_id)
        .chain(recipients.iter().copied())
        .collect();
    let seats = facts.seats(sender_id, &ids).await?;
    Ok(withheld_recipients(sender, &seats, recipients))
}

/// A send's outcome (Python `MailboxSendResult`); `error_code` is `None` on success.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SendResult {
    pub message_ids: Vec<Uuid>,
    pub recipient_session_ids: Vec<Uuid>,
    pub broadcast_id: Option<Uuid>,
    pub target: String,
    pub target_id: Option<Uuid>,
    pub selector_metadata: Map<String, Value>,
    pub wake_session_ids: Vec<Uuid>,
    pub wakes: Vec<WakeOutcome>,
    pub error_code: Option<&'static str>,
    pub error: Option<String>,
}

/// The admitted mailbox writer.
pub struct MessagingService {
    mailbox: Arc<Mailbox>,
    facts: Arc<dyn SendFacts>,
    machine_id: Uuid,
}

impl MessagingService {
    pub fn new(mailbox: Arc<Mailbox>, facts: Arc<dyn SendFacts>, machine_id: Uuid) -> Self {
        Self {
            mailbox,
            facts,
            machine_id,
        }
    }

    /// Send a mailbox message with a validated document through ordinary admission.
    pub async fn send_with_attachment(
        &self,
        request: SendMessage,
        attachment: &AttachmentDraft<'_>,
    ) -> Result<SendResult, DomainError> {
        Ok(self
            .send_inner(request, Some(attachment), None, true)
            .await?)
    }

    /// Resolve, admit and durably write one send, then dispatch its owed wakes (Python
    /// `MailboxService.send` behind the `send_message` sender checks). A refusal is a result
    /// with its `error_code`; `Err` is a validation or storage failure.
    pub async fn send(&self, request: SendMessage) -> Result<SendResult, DomainError> {
        Ok(self.send_inner(request, None, None, false).await?)
    }

    /// [`Self::send`] for a caller whose answer carries the database's own text, as Python's
    /// does. Every other caller takes the safe text.
    pub async fn send_keeping_failure(
        &self,
        request: SendMessage,
    ) -> Result<SendResult, SendFailure> {
        self.send_inner(request, None, None, false).await
    }

    /// Sends user-authored MCP content verbatim after checking that it is not blank.
    pub async fn send_preserving_content(
        &self,
        request: SendMessage,
    ) -> Result<SendResult, DomainError> {
        Ok(self.send_inner(request, None, None, true).await?)
    }

    /// Send a daemon notice and keep its committed wake state available through a deadline.
    pub async fn send_daemon_notice(
        &self,
        request: SendMessage,
        progress: &mut NoticeWakeProgress,
    ) -> Result<SendResult, DomainError> {
        Ok(self
            .send_inner(request, None, Some((None, progress)), false)
            .await?)
    }

    /// Send a post-admission daemon BACK with a commit-time stop and HOLD fence.
    pub async fn send_daemon_back(
        &self,
        request: SendMessage,
        generation_started_at: DateTime<Utc>,
        hold_content: &str,
        is_stopping: &(dyn Fn() -> bool + Sync),
        progress: &mut NoticeWakeProgress,
    ) -> Result<SendResult, DomainError> {
        let fence = BackFence {
            sender: system_session_id(self.machine_id),
            generation_started_at,
            hold_content,
            is_stopping,
        };
        Ok(self
            .send_inner(request, None, Some((Some(fence), progress)), false)
            .await?)
    }

    async fn send_inner(
        &self,
        request: SendMessage,
        attachment: Option<&AttachmentDraft<'_>>,
        mut notice: Option<(Option<BackFence<'_>>, &mut NoticeWakeProgress)>,
        preserve_content: bool,
    ) -> Result<SendResult, SendFailure> {
        if let Some((_, progress)) = &mut notice {
            **progress = NoticeWakeProgress::default();
        }
        let SendMessage {
            caller,
            from_session,
            target,
            content,
            wake,
            priority,
            message_type,
            metadata,
            project_id,
        } = request;
        let content = if preserve_content {
            content.as_str()
        } else {
            content.trim()
        };
        if content.trim().is_empty() {
            return Err(
                DomainError::new(DomainErrorClass::Validation, "content is required").into(),
            );
        }
        let system = system_session_id(self.machine_id);
        // The system sender and daemon-owned execution are the daemon (`recipient_policy`).
        let daemon_owned = matches!(caller, ToolCaller::DaemonOwned { .. });
        let daemon = from_session == system || daemon_owned;
        if from_session == system && !daemon_owned {
            return Ok(refused(SENDER_MISMATCH, SYSTEM_SENDER_REFUSAL));
        }
        // A bearer sends only as the session it names, and an unparsed one proves none.
        // Python admits a session bearer's claim; native refuses it (#26208, D84).
        let own_session = match &caller {
            ToolCaller::Agent { session_id, .. } => Some((session_id, SPAWNED_SENDER_REFUSAL)),
            ToolCaller::Session { session_id, .. } => Some((session_id, SESSION_SENDER_REFUSAL)),
            _ => None,
        };
        if let Some((session_id, refusal)) = own_session
            && session_id.parse::<Uuid>().ok() != Some(from_session)
        {
            return Ok(refused(SENDER_MISMATCH, refusal));
        }

        let Resolution {
            target,
            target_id,
            mut recipients,
            fanout,
            mut selector,
        } = self
            .facts
            .resolve(from_session, &target, project_id)
            .await?;
        let sender = if daemon {
            Sender::Daemon
        } else {
            Sender::Session(from_session)
        };
        let withheld = recipient_policy(self.facts.as_ref(), sender, &recipients).await?;
        if !withheld.is_empty() {
            if !fanout {
                return Ok(SendResult {
                    target,
                    target_id,
                    selector_metadata: selector,
                    ..refused(RECIPIENT_REFUSED, REFUSAL)
                });
            }
            recipients.retain(|recipient| !withheld.contains(recipient));
            selector.insert("withheld_recipients".into(), json!(withheld.len()));
        }
        let wake = wake.unwrap_or(!fanout || target == "global");
        let broadcast_id = fanout.then(Uuid::new_v4);
        if fanout && recipients.is_empty() {
            return Ok(SendResult {
                broadcast_id,
                target,
                target_id,
                selector_metadata: selector,
                ..refused(NO_RECIPIENTS, NO_RECIPIENTS_ERROR)
            });
        }

        // Fanout identity and operator comms are system-assigned; caller metadata never claims them.
        let mut base = metadata.unwrap_or_default();
        for key in ["broadcast_id", "broadcast", "operator_comms"] {
            base.remove(key);
        }
        let sent_at = Utc::now();
        let messages: Vec<Message> = recipients
            .iter()
            .map(|&recipient| {
                let mut row = base.clone();
                if target == "session"
                    && let Some(original) = target_id
                    && original != recipient
                {
                    row.insert("redirected_from".into(), json!(original.to_string()));
                }
                row.insert("wake_requested".into(), json!(wake));
                if let Some(broadcast_id) = broadcast_id {
                    row.insert("broadcast_id".into(), json!(broadcast_id.to_string()));
                    row.insert(
                        "broadcast".into(),
                        json!({
                            "target": target,
                            "target_id": target_id.map(|id| id.to_string()),
                            "selector": selector,
                        }),
                    );
                }
                Message {
                    id: Uuid::new_v4(),
                    from_session,
                    to_session: recipient,
                    content: content.to_owned(),
                    priority: priority.clone(),
                    sent_at,
                    message_type: message_type.clone(),
                    metadata: Some(Value::Object(row)),
                    delivered_at: None,
                }
            })
            .collect();

        // The system sender's session row exists before its messages reference it.
        if from_session == system && !messages.is_empty() {
            self.mailbox
                .pool()
                .transaction(Some(&SystemSessionBootstrap), async |tx| {
                    ensure_system_session_in(tx, self.machine_id).await
                })
                .await?;
        }
        let wakes = match (notice, attachment) {
            (Some((fence, progress)), _) => {
                let Some(wakes) = self
                    .mailbox
                    .persist_and_dispatch_observed(&messages, None, fence, Some(progress))
                    .await?
                else {
                    return Ok(SendResult {
                        target,
                        target_id,
                        selector_metadata: selector,
                        ..SendResult::default()
                    });
                };
                Ok(wakes)
            }
            (None, Some(draft)) => {
                self.mailbox
                    .persist_and_dispatch_with_attachment(&messages, Some(draft))
                    .await
            }
            (None, None) => self.mailbox.persist_and_dispatch(&messages).await,
        }?;
        Ok(SendResult {
            message_ids: messages.iter().map(|message| message.id).collect(),
            wake_session_ids: if wake { recipients.clone() } else { Vec::new() },
            recipient_session_ids: recipients,
            broadcast_id,
            target,
            target_id,
            selector_metadata: selector,
            wakes,
            error_code: None,
            error: None,
        })
    }
}

/// A send refused before any row: `code` with its `error`.
fn refused(code: &'static str, error: &str) -> SendResult {
    SendResult {
        error_code: Some(code),
        error: Some(error.to_owned()),
        ..SendResult::default()
    }
}

/// Why a send failed. A failed write keeps its database error for
/// [`MessagingService::send_keeping_failure`]; converting to [`DomainError`] drops its text.
#[derive(Debug)]
pub enum SendFailure {
    Domain(DomainError),
    Database(TransactionError),
}

impl From<DomainError> for SendFailure {
    fn from(error: DomainError) -> Self {
        Self::Domain(error)
    }
}

impl From<BootstrapError> for SendFailure {
    fn from(error: BootstrapError) -> Self {
        match error {
            BootstrapError::Transaction(error) => Self::Database(error),
            identity => Self::Domain(identity.into_domain()),
        }
    }
}

impl From<SendFailure> for DomainError {
    fn from(failure: SendFailure) -> Self {
        match failure {
            SendFailure::Domain(error) => error,
            SendFailure::Database(error) => Self::internal(error),
        }
    }
}

impl std::fmt::Display for SendFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Domain(error) => error.fmt(f),
            Self::Database(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for SendFailure {}

/// Why the system session bootstrap did not commit.
pub(super) enum BootstrapError {
    Transaction(TransactionError),
    Identity(String),
}

impl From<TransactionError> for BootstrapError {
    fn from(error: TransactionError) -> Self {
        Self::Transaction(error)
    }
}

impl BootstrapError {
    pub(super) fn into_domain(self) -> DomainError {
        match self {
            Self::Transaction(error) => DomainError::internal(error),
            Self::Identity(message) => DomainError::new(DomainErrorClass::Internal, message),
        }
    }
}

/// Python `ensure_system_session` (`storage/sessions/_constants.py`) under
/// [`SystemSessionBootstrap`]: create the machine's system session in the personal project
/// when it is missing, then refuse a row another machine or identity owns.
pub(super) async fn ensure_system_session_in(
    tx: &Transaction<'_>,
    machine_id: Uuid,
) -> Result<(), BootstrapError> {
    let session_id = system_session_id(machine_id);
    let external_id = system_session_external_id(machine_id);
    let select = "SELECT machine_id, external_id FROM sessions WHERE id = $1";
    if tx.query_opt(select, &[&session_id]).await?.is_none() {
        if tx
            .query_opt(
                "SELECT id FROM projects WHERE id = $1::text::uuid",
                &[&PERSONAL_PROJECT_ID],
            )
            .await?
            .is_none()
        {
            return Err(BootstrapError::Identity(format!(
                "Missing required _personal project for system session bootstrap \
                 ({PERSONAL_PROJECT_ID})"
            )));
        }
        tx.execute(
            "INSERT INTO sessions \
             (id, external_id, machine_id, source, project_id, status, agent_depth) \
             VALUES ($1, $2, $3, 'system', $4::text::uuid, 'active', 0) \
             ON CONFLICT (id) DO NOTHING",
            &[&session_id, &external_id, &machine_id, &PERSONAL_PROJECT_ID],
        )
        .await?;
    }
    let row = tx.query_opt(select, &[&session_id]).await?.ok_or_else(|| {
        BootstrapError::Identity(format!(
            "Failed to recreate missing system session {session_id}"
        ))
    })?;
    let owner: Uuid = row.try_get(0).map_err(TransactionError::from)?;
    if owner != machine_id {
        return Err(BootstrapError::Identity(format!(
            "system session {session_id} is owned by machine {owner}, not {machine_id}"
        )));
    }
    let stored: String = row.try_get(1).map_err(TransactionError::from)?;
    if stored != external_id {
        return Err(BootstrapError::Identity(format!(
            "System session {session_id} has an invalid external identity"
        )));
    }
    Ok(())
}

/// Mark `represented_ids` delivered for `session_id` inside the caller's transaction
/// (Python `mark_delivered_batch`, `storage/inter_session_messages.py:343-363`). Another
/// session's, already-delivered and unknown ids are skipped; each marked id is returned once,
/// in no specified order. `Err` is a storage failure only.
pub async fn acknowledge_in(
    tx: &Transaction<'_>,
    session_id: Uuid,
    represented_ids: &[Uuid],
) -> Result<Vec<Uuid>, TransactionError> {
    if represented_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = tx
        .query(
            "UPDATE inter_session_messages SET delivered_at = now() \
             WHERE to_session = $1 AND delivered_at IS NULL AND id = ANY($2) \
             RETURNING id",
            &[&session_id, &represented_ids],
        )
        .await?;
    rows.iter()
        .map(|row| row.try_get(0).map_err(TransactionError::from))
        .collect()
}

/// Verify that every distinct represented message belongs to the recipient.
/// Already-delivered messages qualify. Missing and foreign IDs both return `false`.
/// Matched rows stay locked until the caller ends the transaction, including on
/// a partial match. The caller can acknowledge a fully matched batch in that transaction.
pub async fn lock_represented_messages_in(
    tx: &Transaction<'_>,
    recipient_session_id: Uuid,
    represented_ids: &[Uuid],
) -> Result<bool, TransactionError> {
    if represented_ids.is_empty() {
        return Ok(true);
    }
    let mut ids = represented_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let locked = tx
        .query(
            "SELECT id FROM inter_session_messages
             WHERE to_session = $1 AND id = ANY($2::uuid[])
             ORDER BY id
             FOR NO KEY UPDATE",
            &[&recipient_session_id, &ids],
        )
        .await?;
    Ok(locked.len() == ids.len())
}

/// Installed definitions by seat role (Python `resolve_agent_with_row`). `Ok(None)` when the
/// role does not resolve or its definition is disabled; `Err` is a storage failure only.
pub trait DefinitionSource: Send + Sync {
    fn enabled<'a>(
        &'a self,
        role: &'a str,
        project_id: Uuid,
    ) -> BoxFut<'a, Result<Option<DefinitionFacts>, DomainError>>;

    /// [`Self::enabled`] read inside the caller's transaction. A source that reads the
    /// database overrides it, so a caller holding row locks takes no second connection; the
    /// default reads through [`Self::enabled`].
    fn enabled_in<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        role: &'a str,
        project_id: Uuid,
    ) -> BoxFut<'a, Result<Option<DefinitionFacts>, DomainError>> {
        self.enabled(role, project_id)
    }
}

/// A session's durable seat row, before any definition lookup.
pub(crate) struct SeatRow {
    session_id: Uuid,
    project_id: Uuid,
    role: Option<String>,
    /// The session is the operator's own terminal.
    pub(crate) operator_terminal: bool,
}

impl SeatRow {
    /// The enabled definition of the row's role.
    pub(crate) async fn definition(
        &self,
        definitions: &dyn DefinitionSource,
    ) -> Result<Option<DefinitionFacts>, DomainError> {
        match self.role.as_deref() {
            Some(role) if !role.is_empty() => definitions.enabled(role, self.project_id).await,
            _ => Ok(None),
        }
    }

    /// [`Self::definition`] read inside the caller's transaction.
    pub(crate) async fn definition_in(
        &self,
        tx: &Transaction<'_>,
        definitions: &dyn DefinitionSource,
    ) -> Result<Option<DefinitionFacts>, DomainError> {
        match self.role.as_deref() {
            Some(role) if !role.is_empty() => {
                definitions.enabled_in(tx, role, self.project_id).await
            }
            _ => Ok(None),
        }
    }
}

/// The seat rows of `ids` (Python `_SEATS` and `operator_terminal`,
/// `agents/team_communications.py:31-40`). The operator terminal is a row with no agent
/// run, no depth and a role that is absent or `default`. An id with no row is omitted; the
/// order is unspecified.
pub(crate) async fn seat_rows(pool: &Pool, ids: &[Uuid]) -> Result<Vec<SeatRow>, DomainError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    pool.transaction(None, async |tx| {
        Ok::<_, TransactionError>(seat_rows_in(tx, ids).await)
    })
    .await
    .map_err(DomainError::internal)?
}

/// [`seat_rows`] read inside the caller's transaction.
pub(crate) async fn seat_rows_in(
    tx: &Transaction<'_>,
    ids: &[Uuid],
) -> Result<Vec<SeatRow>, DomainError> {
    let rows = tx
        .query(
            "SELECT s.id, s.project_id, s.agent_run_id IS NOT NULL, \
             COALESCE(s.agent_depth, 0) <> 0, v.variables ->> '_agent_type' \
             FROM sessions s LEFT JOIN session_variables v ON v.session_id = s.id \
             WHERE s.id = ANY($1)",
            &[&ids],
        )
        .await
        .map_err(DomainError::internal)?;
    let mut seats = Vec::with_capacity(rows.len());
    for row in rows {
        let run: bool = row.try_get(2).map_err(DomainError::internal)?;
        let deep: bool = row.try_get(3).map_err(DomainError::internal)?;
        let role: Option<String> = row.try_get(4).map_err(DomainError::internal)?;
        seats.push(SeatRow {
            session_id: row.try_get(0).map_err(DomainError::internal)?,
            project_id: row.try_get(1).map_err(DomainError::internal)?,
            operator_terminal: !run && !deep && matches!(role.as_deref(), None | Some("default")),
            role,
        });
    }
    Ok(seats)
}

/// Load durable facts for recipient admission. A missing sender yields no facts and an
/// operator sender yields only its seat fact. Other senders require installed definitions
/// for the known sessions in `ids`, including the sender. The order is unspecified.
pub async fn durable_seats(
    pool: &Pool,
    definitions: &dyn DefinitionSource,
    sender: Uuid,
    ids: &[Uuid],
) -> Result<Vec<SeatFacts>, DomainError> {
    let rows = seat_rows(pool, ids).await?;
    let Some(sender_row) = rows.iter().find(|row| row.session_id == sender) else {
        return Ok(Vec::new());
    };
    // An unspawned operator sender needs no installed definitions to establish admission.
    if sender_row.operator_terminal {
        return Ok(vec![SeatFacts {
            session_id: sender,
            operator_terminal: true,
            definition: None,
        }]);
    }
    let mut seats = Vec::with_capacity(rows.len());
    for row in rows {
        seats.push(SeatFacts {
            session_id: row.session_id,
            operator_terminal: row.operator_terminal,
            definition: row.definition(definitions).await?,
        });
    }
    Ok(seats)
}
