//! Poll batches, MIME admission, and acknowledgement of stored messages.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use mail_parser::{
    DecodeProblems, HeaderName, HeaderValue, MessageParser, MessagePart, PartFlags, PartKind,
};
use serde_json::{Map, Value, json};
use tokio::time::{Instant, timeout_at};

use super::imap::{Fetch, IMAP_OPERATION_TIMEOUT, Imap, MailboxSession};
use super::{EmailAdapter, mime};
use crate::adapter::{
    AdapterError, FetchedAttachment, InboundAttachment, InboundMessage, PlatformIdentity,
};
use crate::attachment_send::attachment_cap;

/// Limit work in a cycle while allowing rotation to progress past rejected mail.
const MAX_UIDS_PER_POLL: usize = 16;
/// Bound MIME tree storage and processing even when the wire bytes fit the fetch budget.
const MAX_MIME_PARTS: usize = 1024;
/// Bound diagnostic state for a mailbox regardless of how long it stays connected.
const MAX_REJECTION_DIAGNOSTIC_UIDS: usize = 256;

static NEXT_BATCH_ID: AtomicU64 = AtomicU64::new(1);

const BATCH_ID: &str = "imap_batch_id";
const UID_VALIDITY: &str = "imap_uidvalidity";
const UID: &str = "imap_uid";

/// Takes the poll receipt off a message's metadata. It names one poll of one mailbox, so it
/// is never stored.
pub(crate) fn take_receipt(metadata: &mut Map<String, Value>) -> Map<String, Value> {
    [BATCH_ID, UID_VALIDITY, UID]
        .into_iter()
        .filter_map(|key| metadata.remove_entry(key))
        .collect()
}

#[derive(Default)]
pub(super) struct PollState {
    uidvalidity: Option<u32>,
    cursor: u32,
    diagnostics: RejectionDiagnostics,
    active: Option<Batch>,
}

impl PollState {
    fn order(&mut self, uidvalidity: u32, uids: &mut [u32]) {
        if self.uidvalidity != Some(uidvalidity) {
            self.uidvalidity = Some(uidvalidity);
            self.cursor = 0;
            self.active = None;
        }
        let pivot = uids.partition_point(|&uid| uid <= self.cursor);
        uids.rotate_left(pivot);
    }

    fn reject(&mut self, uidvalidity: u32, uid: u32, kind: &'static str) {
        if self.diagnostics.record(uidvalidity, uid) {
            tracing::warn!(target: "gobby.comms", uid, kind, "inbound email rejected");
        }
    }
}

#[derive(Default)]
pub(super) struct RejectionDiagnostics {
    uidvalidity: Option<u32>,
    seen: BTreeSet<u32>,
}

impl RejectionDiagnostics {
    #[cfg(test)]
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn record(&mut self, uidvalidity: u32, uid: u32) -> bool {
        if self.uidvalidity != Some(uidvalidity) {
            self.uidvalidity = Some(uidvalidity);
            self.seen.clear();
        }
        self.seen.len() < MAX_REJECTION_DIAGNOSTIC_UIDS && self.seen.insert(uid)
    }

    #[cfg(test)]
    pub(super) fn retained(&self) -> usize {
        self.seen.len()
    }
}

struct Batch {
    id: u64,
    uidvalidity: u32,
    messages: BTreeMap<u32, BTreeMap<usize, RetainedFile>>,
}

impl Batch {
    fn new(uidvalidity: u32) -> Result<Self, AdapterError> {
        let id = NEXT_BATCH_ID
            .fetch_update(Relaxed, Relaxed, |id| id.checked_add(1))
            .map_err(|_| AdapterError::Platform("email IMAP batch identifiers exhausted".into()))?;
        Ok(Self {
            id,
            uidvalidity,
            messages: BTreeMap::new(),
        })
    }

    fn matches(&self, id: u64, uidvalidity: u32) -> bool {
        self.id == id && self.uidvalidity == uidvalidity
    }

    fn stored_uids(&self, stored: &[InboundMessage]) -> Vec<u32> {
        stored
            .iter()
            .filter_map(|message| {
                let id = message.metadata.get(BATCH_ID)?.as_u64()?;
                let uidvalidity = read_u32(message.metadata.get(UID_VALIDITY)?)?;
                let uid = read_u32(message.metadata.get(UID)?)?;
                (self.matches(id, uidvalidity) && self.messages.contains_key(&uid)).then_some(uid)
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

#[derive(Clone)]
struct RetainedFile {
    filename: String,
    content_type: String,
    bytes: Arc<[u8]>,
}

#[derive(Clone, Copy)]
struct Locator {
    batch: u64,
    uidvalidity: u32,
    uid: u32,
    part: usize,
}

impl Locator {
    fn decode(value: &str) -> Option<Self> {
        let mut fields = value.split(':');
        let locator = Self {
            batch: fields.next()?.parse().ok()?,
            uidvalidity: fields.next()?.parse().ok()?,
            uid: fields.next()?.parse().ok()?,
            part: fields.next()?.parse().ok()?,
        };
        fields.next().is_none().then_some(locator)
    }

    fn encode(self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.batch, self.uidvalidity, self.uid, self.part
        )
    }

    fn lookup(self, active: Option<&Batch>) -> Option<&RetainedFile> {
        let active = active.filter(|batch| batch.matches(self.batch, self.uidvalidity))?;
        active.messages.get(&self.uid)?.get(&self.part)
    }
}

impl EmailAdapter {
    pub(super) async fn poll_imap(&self) -> Result<Vec<InboundMessage>, AdapterError> {
        let (generation, connection) = self.inbound_connection()?;
        let imap = connection.imap.as_ref().ok_or(AdapterError::Unsupported)?;
        let _operation = imap.operation.lock().await;
        self.check_generation(generation)?;
        imap.state.lock().expect("email poll state").active = None;
        let cap = attachment_cap(&self.config.borrow())
            .and_then(|cap| usize::try_from(cap).ok())
            .filter(|&cap| cap > 0)
            .ok_or_else(|| {
                AdapterError::Config("email attachment byte limit is unavailable".into())
            })?;
        let deadline = Instant::now() + IMAP_OPERATION_TIMEOUT;
        let (mut session, uidvalidity, mut uids) = timeout_at(deadline, async {
            let mut session = self.open_imap(imap, &connection, generation, cap).await?;
            let uidvalidity = session.select().await?;
            let uids = session.unseen().await?;
            Ok::<_, AdapterError>((session, uidvalidity, uids))
        })
        .await
        .map_err(|_| expired())??;
        imap.state
            .lock()
            .expect("email poll state")
            .order(uidvalidity, &mut uids);
        let mut batch = Batch::new(uidvalidity)?;
        let mut messages = Vec::new();
        let mut file_budget = cap;
        let mut lost_connection = false;
        for uid in uids.into_iter().take(MAX_UIDS_PER_POLL) {
            if session.remaining() == 0 {
                break;
            }
            self.check_generation(generation)?;
            imap.state.lock().expect("email poll state").cursor = uid;
            let fetched = timeout_at(deadline, session.fetch(uid))
                .await
                .map_err(|_| expired())
                .and_then(|outcome| outcome);
            match fetched {
                Ok(Fetch::Complete(raw)) => match admit(&raw, &batch, uid, &mut file_budget) {
                    Ok((message, files)) => {
                        batch.messages.insert(uid, files);
                        messages.push(message);
                    }
                    Err(kind) => {
                        imap.state
                            .lock()
                            .expect("email poll state")
                            .reject(uidvalidity, uid, kind)
                    }
                },
                Ok(Fetch::Rejected(kind)) => {
                    imap.state
                        .lock()
                        .expect("email poll state")
                        .reject(uidvalidity, uid, kind)
                }
                Err(error) => {
                    if session.framing_rejected() {
                        imap.state.lock().expect("email poll state").reject(
                            uidvalidity,
                            uid,
                            "framing",
                        );
                    }
                    if messages.is_empty() {
                        return Err(error);
                    }
                    lost_connection = true;
                    break;
                }
            }
        }
        if !lost_connection {
            session.logout(deadline).await;
        }
        self.check_generation(generation)?;
        if !messages.is_empty() {
            imap.state.lock().expect("email poll state").active = Some(batch);
        }
        Ok(messages)
    }

    pub(super) async fn acknowledge_imap(
        &self,
        stored: &[InboundMessage],
    ) -> Result<(), AdapterError> {
        let (generation, connection) = self.inbound_connection()?;
        let imap = connection.imap.as_ref().ok_or(AdapterError::Unsupported)?;
        let _operation = imap.operation.lock().await;
        self.check_generation(generation)?;
        let Some((id, uidvalidity, uids)) = ({
            let state = imap.state.lock().expect("email poll state");
            state
                .active
                .as_ref()
                .map(|batch| (batch.id, batch.uidvalidity, batch.stored_uids(stored)))
        }) else {
            return Ok(());
        };
        if uids.is_empty() {
            return Ok(());
        }
        let uid_query = uids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let deadline = Instant::now() + IMAP_OPERATION_TIMEOUT;
        let session = timeout_at(deadline, async {
            let mut session = self.open_imap(imap, &connection, generation, 0).await?;
            if session.select().await? != uidvalidity {
                let mut state = imap.state.lock().expect("email poll state");
                state.active = None;
                return Ok(session);
            }
            self.check_generation(generation)?;
            if !imap
                .state
                .lock()
                .expect("email poll state")
                .active
                .as_ref()
                .is_some_and(|batch| batch.matches(id, uidvalidity))
            {
                return Ok(session);
            }
            session.store_seen(&uid_query).await?;
            let mut state = imap.state.lock().expect("email poll state");
            if let Some(batch) = state.active.as_mut().filter(|batch| batch.id == id) {
                for uid in uids {
                    batch.messages.remove(&uid);
                }
            }
            Ok::<_, AdapterError>(session)
        })
        .await
        .map_err(|_| expired())??;
        session.logout(deadline).await;
        Ok(())
    }

    pub(super) async fn fetch_imap_file(
        &self,
        attachment: &InboundAttachment,
        into: &Path,
        max_bytes: u64,
    ) -> Result<FetchedAttachment, AdapterError> {
        let (generation, connection) = self.inbound_connection()?;
        let imap = connection.imap.as_ref().ok_or(AdapterError::Unsupported)?;
        let locator = Locator::decode(&attachment.platform_file_id).ok_or_else(unknown_file)?;
        let operation = imap.operation.clone().lock_owned().await;
        let destination = into.to_path_buf();
        let state = self.state.clone();
        let (file, size_bytes) = tokio::task::spawn_blocking(move || {
            let imap = connection.imap.as_ref().ok_or(AdapterError::Unsupported)?;
            let file = locator
                .lookup(imap.state.lock().expect("email poll state").active.as_ref())
                .cloned()
                .ok_or_else(unknown_file)?;
            let size_bytes = u64::try_from(file.bytes.len()).map_err(|_| file_too_large())?;
            if size_bytes > max_bytes {
                return Err(file_too_large());
            }
            let output = {
                let state = state.lock().expect("email state lock");
                super::verify_generation(&state, generation)?;
                open_new_file(&destination)?
            };
            // Admission stays serialized even if the waiting future is dropped.
            drop(operation);
            write_file(output, &destination, &file.bytes)?;
            Ok((file, size_bytes))
        })
        .await
        .map_err(|_| file_write_error())??;
        Ok(FetchedAttachment {
            filename: file.filename,
            content_type: file.content_type,
            size_bytes,
            platform_path: attachment.platform_file_id.clone(),
        })
    }

    fn inbound_connection(&self) -> Result<(u64, Arc<super::Connection>), AdapterError> {
        self.connection().map_err(|_| AdapterError::Unsupported)
    }

    async fn open_imap(
        &self,
        imap: &Imap,
        connection: &super::Connection,
        generation: u64,
        cap: usize,
    ) -> Result<MailboxSession, AdapterError> {
        let secret = connection.secret().await?;
        self.check_generation(generation)?;
        imap.open(
            connection.sender.email.as_ref(),
            &secret,
            connection.uses_oauth(),
            cap,
            || self.check_generation(generation),
        )
        .await
    }
}

fn admit(
    raw: &[u8],
    batch: &Batch,
    uid: u32,
    file_budget: &mut usize,
) -> Result<(InboundMessage, BTreeMap<usize, RetainedFile>), &'static str> {
    let parsed = MessageParser::default()
        .max_parts(MAX_MIME_PARTS)
        .parse(raw)
        .ok_or("malformed_mime")?;
    // Structural recovery can still produce usable parts. A parser limit leaves
    // content unparsed, so acknowledging that message could lose its body or files.
    let parser_limits =
        PartFlags::LIMIT_REACHED | PartFlags::NESTING_LIMIT | PartFlags::HEADER_LIMIT;
    if parsed
        .parts()
        .any(|part| part.flags().intersects(parser_limits))
    {
        return Err("malformed_mime");
    }
    let from = parsed.from().ok_or("invalid_sender")?;
    let mut addresses = from.iter();
    let Some(mail_parser::Address::Mailbox(sender)) = addresses.next() else {
        return Err("invalid_sender");
    };
    if addresses.next().is_some()
        || parsed
            .root_part()
            .headers()
            .iter()
            .filter(|header| header.name() == HeaderName::From)
            .count()
            != 1
    {
        return Err("invalid_sender");
    }
    let address = sender.address().ok_or("invalid_sender")?;
    if address.parse::<lettre::Address>().is_err() || mime::validate_header(address).is_err() {
        return Err("invalid_sender");
    }
    let name = sender
        .name()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(address);
    mime::validate_header(name).map_err(|_| "invalid_sender")?;
    let subject = parsed.subject().unwrap_or_default();
    mime::validate_header(subject).map_err(|_| "invalid_subject")?;
    let (content, content_type) = body(&parsed)?;
    let message_id = single_message_id(&parsed)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("imap:{}:{uid}", batch.uidvalidity));
    let thread = parsed
        .in_reply_to()
        .and_then(|ids| ids.iter().find_map(valid_id))
        .or_else(|| {
            parsed
                .references()
                .and_then(|ids| ids.iter().rev().find_map(valid_id))
        })
        .map(|id| format!("<{id}>"));
    let mut files = BTreeMap::new();
    let mut descriptors = Vec::new();
    let mut remaining = *file_budget;
    for (part, item) in parsed
        .root()
        .parts()
        .enumerate()
        .filter(|(_, part)| part.is_attachment())
    {
        let (bytes, problems) = item.decoded_checked();
        if !problems.is_empty() {
            return Err("invalid_attachment");
        }
        remaining = remaining
            .checked_sub(bytes.len())
            .ok_or("attachment_budget")?;
        let filename = filename(item.attachment_name());
        let content_type = item
            .content_type()
            .and_then(|kind| {
                kind.subtype()
                    .map(|subtype| format!("{}/{subtype}", kind.ctype()))
            })
            .filter(|kind| mime::validate_header(kind).is_ok())
            .unwrap_or_else(|| "application/octet-stream".into());
        descriptors.push(InboundAttachment {
            platform_file_id: Locator {
                batch: batch.id,
                uidvalidity: batch.uidvalidity,
                uid,
                part,
            }
            .encode(),
            filename: Some(filename.clone()),
            content_type: Some(content_type.clone()),
            media_type: None,
        });
        files.insert(
            part,
            RetainedFile {
                filename,
                content_type,
                bytes: Arc::from(bytes.as_ref()),
            },
        );
    }
    *file_budget = remaining;
    Ok((
        InboundMessage {
            content,
            content_type: content_type.into(),
            platform_message_id: Some(message_id),
            platform_thread_id: thread,
            platform_destination: address.into(),
            sender: Some(PlatformIdentity {
                platform_user_id: address.into(),
                display_name: Some(name.into()),
            }),
            attachments: descriptors,
            metadata: Map::from_iter([
                (BATCH_ID.into(), json!(batch.id)),
                (UID_VALIDITY.into(), json!(batch.uidvalidity)),
                (UID.into(), json!(uid)),
                ("subject".into(), json!(subject)),
                ("platform_destination".into(), json!(address)),
                ("platform_channel_id".into(), json!(address)),
                ("external_username".into(), json!(name)),
            ]),
        },
        files,
    ))
}

fn body(parsed: &mail_parser::Message<'_>) -> Result<(String, &'static str), &'static str> {
    if let Some(part) = parsed
        .text_body()
        .find(|part| matches!(part.kind(), PartKind::Text) && !part.is_attachment())
    {
        return Ok((decode_body(part)?, "text/plain"));
    }
    let mut content_type = "text/plain";
    for part in parsed
        .html_body()
        .filter(|part| matches!(part.kind(), PartKind::Html) && !part.is_attachment())
    {
        content_type = "text/html";
        let text = decode_body(part)?;
        if !text.is_empty() {
            return Ok((text, content_type));
        }
    }
    Ok((String::new(), content_type))
}

fn decode_body(part: MessagePart<'_>) -> Result<String, &'static str> {
    let (text, problems) = part.text_checked().ok_or("malformed_body")?;
    if problems.intersects(
        DecodeProblems::MALFORMED_TRANSFER_ENCODING | DecodeProblems::UNKNOWN_TRANSFER_ENCODING,
    ) {
        return Err("malformed_body");
    }
    mime::validate_body(&text).map_err(|_| "oversize_body")?;
    Ok(text.into_owned())
}

fn valid_id(value: &str) -> Option<&str> {
    let value = value.trim();
    let bare = value
        .strip_prefix('<')
        .and_then(|v| v.strip_suffix('>'))
        .unwrap_or(value);
    (bare
        .bytes()
        .all(|byte| byte.is_ascii_graphic() && !b"<>,;".contains(&byte))
        && mime::validate_header(bare).is_ok()
        && bare.split_once('@').is_some_and(|(left, right)| {
            !left.is_empty() && !right.is_empty() && !right.contains('@')
        }))
    .then_some(bare)
}

fn single_message_id<'a>(message: &'a mail_parser::Message<'_>) -> Option<&'a str> {
    let mut headers = message
        .root_part()
        .headers()
        .iter()
        .filter(|header| header.name() == HeaderName::MessageId);
    let header = headers.next()?;
    if headers.next().is_some() {
        return None;
    }
    match header.value() {
        HeaderValue::Text(id) => valid_id(id),
        HeaderValue::TextList(ids) if ids.len() == 1 => valid_id(ids.first()?),
        HeaderValue::Empty => valid_id(std::str::from_utf8(header.raw_value()).ok()?),
        _ => None,
    }
}

fn filename(value: Option<&str>) -> String {
    value
        .and_then(|value| value.rsplit(['/', '\\']).next())
        .filter(|name| !matches!(*name, "" | "." | "..") && mime::validate_header(name).is_ok())
        .unwrap_or("attachment")
        .to_owned()
}

fn read_u32(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok()
}

fn open_new_file(path: &Path) -> Result<std::fs::File, AdapterError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map_err(|_| file_write_error())
}

fn write_file(mut file: std::fs::File, path: &Path, bytes: &[u8]) -> Result<(), AdapterError> {
    if file.write_all(bytes).is_err() {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(file_write_error());
    }
    Ok(())
}

fn expired() -> AdapterError {
    AdapterError::Transient("email IMAP operation timed out".into())
}

fn file_write_error() -> AdapterError {
    AdapterError::Platform("email attachment could not be written".into())
}

fn unknown_file() -> AdapterError {
    AdapterError::Platform("email attachment locator is stale or unknown".into())
}

fn file_too_large() -> AdapterError {
    AdapterError::Platform("email attachment exceeds byte limit".into())
}
