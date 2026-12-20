//! Input policy and MIME construction for outbound email.

use std::path::Path;
use std::time::Duration;

use lettre::Message;
use lettre::message::header::ContentType;
use lettre::message::{Attachment, Mailboxes, MessageBuilder, MultiPart, SinglePart};
use serde_json::{Map, Value};
use tokio::fs::{File, symlink_metadata};
use tokio::io::AsyncReadExt;
use tokio::time::timeout;
use uuid::Uuid;

use super::Connection;
use crate::adapter::{AdapterError, OutboundAttachment, OutboundMessage};

// The Python adapter advertises 100,000 characters. The byte bound follows from UTF-8.
const MAX_BODY_CHARACTERS: usize = 100_000;
const MAX_BODY_BYTES: usize = MAX_BODY_CHARACTERS * 4;
// Apply RFC 5322 §2.1.1's physical line limit to each UTF-8 header input before folding.
const MAX_HEADER_VALUE_BYTES: usize = 998;
/// Use the RFC 5321 §4.5.3.1.8 interoperability minimum as the To limit.
const MAX_RECIPIENTS: usize = 100;
const ATTACHMENT_PREPARATION_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) fn validate_body(body: &str) -> Result<(), AdapterError> {
    if body.len() > MAX_BODY_BYTES || body.chars().count() > MAX_BODY_CHARACTERS {
        return Err(AdapterError::Config(
            "email body exceeds 100,000 characters".to_owned(),
        ));
    }
    Ok(())
}

pub(super) fn validate_header(value: &str) -> Result<(), AdapterError> {
    if value.len() > MAX_HEADER_VALUE_BYTES || value.chars().any(char::is_control) {
        return Err(AdapterError::Config(
            "invalid email header value".to_owned(),
        ));
    }
    Ok(())
}

pub(super) fn recipient_setting<'a>(
    settings: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, AdapterError> {
    match settings.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str()).filter(|value| !value.is_empty())),
        Some(_) => Err(invalid_recipient()),
    }
}

fn invalid_recipient() -> AdapterError {
    AdapterError::Config("invalid email recipient list".into())
}

pub(super) fn envelope(
    connection: &Connection,
    message: &OutboundMessage,
) -> Result<(String, MessageBuilder), AdapterError> {
    validate_body(&message.content)?;
    let to = if message.platform_destination.is_empty() {
        recipient_setting(&message.metadata, "to_address")?
            .or(connection.default_recipient.as_deref())
            .ok_or_else(invalid_recipient)?
    } else {
        message.platform_destination.as_str()
    };
    validate_header(to)?;
    let recipients = Vec::from(to.parse::<Mailboxes>().map_err(|_| invalid_recipient())?);
    if recipients.is_empty() || recipients.len() > MAX_RECIPIENTS {
        return Err(invalid_recipient());
    }

    let subject = match message.metadata.get("subject") {
        None => "Message from Gobby",
        Some(Value::Null) => "",
        Some(Value::String(value)) => value,
        Some(_) => return Err(AdapterError::Config("invalid email subject".into())),
    };
    validate_header(subject)?;
    let thread = message
        .platform_thread_id
        .as_deref()
        .filter(|id| !id.is_empty());
    if let Some(thread) = thread {
        validate_header(thread)?;
    }

    let id = format!("<{}@{}>", Uuid::new_v4(), connection.sender.email.domain());
    let mut builder = Message::builder()
        .from(connection.sender.clone())
        .subject(subject)
        .message_id(Some(id.clone()));
    for recipient in recipients {
        builder = builder.to(recipient);
    }
    if let Some(thread) = thread {
        builder = builder
            .in_reply_to(thread.to_owned())
            .references(thread.to_owned());
    }
    Ok((id, builder))
}

fn invalid_mime() -> AdapterError {
    AdapterError::Config("email MIME could not be constructed".into())
}

pub(super) fn body(
    builder: MessageBuilder,
    message: &OutboundMessage,
) -> Result<Message, AdapterError> {
    let result = if message.content_type == "html" {
        builder.multipart(
            MultiPart::alternative()
                .singlepart(SinglePart::plain(plain_alternative(&message.content)))
                .singlepart(SinglePart::html(message.content.clone())),
        )
    } else {
        builder.singlepart(SinglePart::plain(message.content.clone()))
    };
    result.map_err(|_| invalid_mime())
}

pub(super) fn attachment_type(
    attachment: &OutboundAttachment,
) -> Result<ContentType, AdapterError> {
    validate_header(&attachment.filename)?;
    validate_header(&attachment.content_type)?;
    let result = if attachment.content_type.is_empty() {
        ContentType::parse("application/octet-stream")
    } else if attachment.content_type.contains('/') {
        ContentType::parse(&attachment.content_type)
    } else {
        ContentType::parse(&format!("{}/octet-stream", attachment.content_type))
    };
    result.map_err(|_| invalid_mime())
}

pub(super) fn with_attachment(
    builder: MessageBuilder,
    message: &OutboundMessage,
    attachment: &OutboundAttachment,
    content_type: ContentType,
    bytes: Vec<u8>,
) -> Result<Message, AdapterError> {
    builder
        .multipart(
            MultiPart::mixed()
                .singlepart(SinglePart::plain(message.content.clone()))
                .singlepart(Attachment::new(attachment.filename.clone()).body(bytes, content_type)),
        )
        .map_err(|_| invalid_mime())
}

pub(super) async fn read_attachment(path: &Path, cap: u64) -> Result<Vec<u8>, AdapterError> {
    let read_failure = || AdapterError::Platform("email attachment could not be read".to_owned());
    timeout(ATTACHMENT_PREPARATION_TIMEOUT, async {
        // The production caller must bind this path to the admitted object before activation.
        let entry = symlink_metadata(path).await.map_err(|_| read_failure())?;
        if !entry.is_file() {
            return Err(read_failure());
        }
        let mut file = File::open(path).await.map_err(|_| read_failure())?;
        if !file.metadata().await.map_err(|_| read_failure())?.is_file() {
            return Err(read_failure());
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(cap)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| read_failure())?;
        let mut overflow = [0];
        if file.read(&mut overflow).await.map_err(|_| read_failure())? != 0 {
            return Err(AdapterError::Config(
                "email attachment exceeds the installed size limit".to_owned(),
            ));
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| AdapterError::Transient("email attachment preparation timed out".to_owned()))?
}

fn plain_alternative(html: &str) -> String {
    let mut plain = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(index) = rest.find(['<', '&']) {
        plain.push_str(&rest[..index]);
        rest = &rest[index..];
        if rest.starts_with('&') {
            if let Some((value, end)) = character_reference(rest) {
                plain.push(value);
                rest = &rest[end..];
                continue;
            }
            plain.push('&');
            rest = &rest[1..];
            continue;
        }
        let after_open = &rest[1..];
        let tag = after_open.strip_prefix('/').unwrap_or(after_open);
        if !tag.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '!' || ch == '?') {
            plain.push('<');
            rest = after_open;
            continue;
        }
        let Some(end) = markup_end(rest) else {
            break;
        };
        let closing = after_open.starts_with('/');
        let name = tag
            .split(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, ':' | '-')))
            .next()
            .unwrap_or_default();
        rest = &rest[end..];
        if name.eq_ignore_ascii_case("p") {
            plain.push_str("\n\n");
        } else if !closing && name.eq_ignore_ascii_case("br") {
            plain.push('\n');
        } else if !closing
            && (name.eq_ignore_ascii_case("script") || name.eq_ignore_ascii_case("style"))
        {
            let data_end = raw_text_end(rest, name).unwrap_or(rest.len());
            plain.push_str(&rest[..data_end]);
            rest = &rest[data_end..];
        }
    }
    plain.push_str(rest);
    plain.trim().to_owned()
}

fn markup_end(markup: &str) -> Option<usize> {
    if let Some(comment) = markup.strip_prefix("<!--") {
        return comment.find("-->").map(|end| end + 7);
    }
    let mut quote = None;
    for (offset, byte) in markup.bytes().enumerate().skip(1) {
        match (quote, byte) {
            (Some(opening), closing) if opening == closing => quote = None,
            (None, b'\'' | b'"') => quote = Some(byte),
            (None, b'>') => return Some(offset + 1),
            _ => {}
        }
    }
    None
}

fn raw_text_end(html: &str, name: &str) -> Option<usize> {
    html.match_indices("</").find_map(|(offset, _)| {
        let tail = &html.as_bytes()[offset + 2..];
        let (prefix, remaining) = tail.split_at_checked(name.len())?;
        (prefix.eq_ignore_ascii_case(name.as_bytes())
            && remaining
                .first()
                .is_some_and(|byte| *byte == b'>' || byte.is_ascii_whitespace()))
        .then_some(offset)
    })
}

fn character_reference(html: &str) -> Option<(char, usize)> {
    let end = html.bytes().take(14).position(|byte| byte == b';')?;
    let name = &html[1..end];
    let value = if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        char::from_u32(code)?
    } else {
        match name {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            "nbsp" => '\u{a0}',
            _ => return None,
        }
    };
    Some((value, end + 1))
}
