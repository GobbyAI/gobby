//! bootstrap.yaml's `codesign_identity`: the owner-only read and the YAML decision.
//!
//! Python's twin is `gobby.config.codesign`, and the vectors in `tests.rs` pin both. The file
//! is read as an event stream: a scalar's style and tag decide its type, as PyYAML 1.1's
//! implicit resolvers would, and nothing is constructed.

use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::events::{self, Event, Scalar};
use super::{CodesignIdentity, IdentityRefusal, MAX_IDENTITY_CHARS};
use crate::installed_set::OUTPUT_LIMIT;

const KEY: &[u8] = b"codesign_identity";
const STR_TAG: &[u8] = b"tag:yaml.org,2002:str";
const NULL_TAG: &[u8] = b"tag:yaml.org,2002:null";
const MAP_TAG: &[u8] = b"tag:yaml.org,2002:map";
const MERGE_TAG: &[u8] = b"tag:yaml.org,2002:merge";

/// The identity at `path` when `owner` owns the file, or `None` for ad-hoc signing.
pub(super) fn read_for_owner(
    path: &Path,
    owner: u32,
) -> Result<Option<CodesignIdentity>, IdentityRefusal> {
    let Some(content) = read_owner_only(path, owner)? else {
        return Ok(None);
    };
    if std::str::from_utf8(&content).is_err() {
        return Err(IdentityRefusal::Unreadable);
    }
    let events = events::parse(&content).ok_or(IdentityRefusal::Unreadable)?;
    match document_value(&events)? {
        Value::Null => Ok(None),
        Value::Refused(refusal) => Err(refusal),
        Value::Text(text) => validated(text).map(Some),
    }
}

/// The file's bytes, or `None` when it does not exist. Anything else unusual is unreadable:
/// a link, a directory, a FIFO, another owner, group or other bits, or more than the bound.
fn read_owner_only(path: &Path, owner: u32) -> Result<Option<Vec<u8>>, IdentityRefusal> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(IdentityRefusal::Unreadable),
    };
    let metadata = file.metadata().map_err(|_| IdentityRefusal::Unreadable)?;
    let limit = OUTPUT_LIMIT as u64;
    if !metadata.file_type().is_file()
        || metadata.uid() != owner
        || metadata.mode() & 0o077 != 0
        || metadata.len() > limit
    {
        return Err(IdentityRefusal::Unreadable);
    }
    let mut content = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut content)
        .map_err(|_| IdentityRefusal::Unreadable)?;
    if content.len() > OUTPUT_LIMIT {
        return Err(IdentityRefusal::Unreadable);
    }
    Ok(Some(content))
}

/// The key's value as the stream gives it, before validation.
enum Value {
    Null,
    Text(String),
    /// Refused, but only once the whole stream's shape is accepted.
    Refused(IdentityRefusal),
}

/// The key's value from a stream of at most one document whose root is a mapping or null.
fn document_value(events: &[Event]) -> Result<Value, IdentityRefusal> {
    // StreamStart is always first, and an empty stream ends right after it.
    if matches!(events.get(1), Some(Event::StreamEnd)) {
        return Ok(Value::Null);
    }
    let (value, end) = match events.get(2) {
        Some(Event::Scalar(root)) if scalar_tag(root) == NULL_TAG => (Value::Null, 3),
        Some(Event::MappingStart { tag }) if tag.as_deref().is_none_or(|tag| tag == MAP_TAG) => {
            mapping_value(events, 3)?
        }
        _ => return Err(IdentityRefusal::Unreadable),
    };
    // DocumentEnd is at `end`; anything but StreamEnd after it starts a second document.
    match (events.get(end), events.get(end + 1)) {
        (Some(Event::DocumentEnd), Some(Event::StreamEnd)) => Ok(value),
        _ => Err(IdentityRefusal::Unreadable),
    }
}

/// Walk the root mapping's pairs from `index`; return the key's value and the next index.
///
/// Every key must be a scalar that is not a merge, and a key spelled like ours must be a string
/// and appear once. Values under other keys are skipped unread.
fn mapping_value(events: &[Event], mut index: usize) -> Result<(Value, usize), IdentityRefusal> {
    let mut value = Value::Null;
    let mut seen = false;
    loop {
        let key = match events.get(index) {
            Some(Event::MappingEnd) => return Ok((value, index + 1)),
            Some(Event::Scalar(key)) => key,
            _ => return Err(IdentityRefusal::Unreadable),
        };
        let tag = scalar_tag(key);
        if tag == MERGE_TAG {
            return Err(IdentityRefusal::Unreadable);
        }
        if key.value == KEY {
            if tag != STR_TAG || seen {
                return Err(IdentityRefusal::Unreadable);
            }
            seen = true;
            value = key_value(events.get(index + 1))?;
        }
        index = skip_node(events, index + 1)?;
    }
}

fn key_value(event: Option<&Event>) -> Result<Value, IdentityRefusal> {
    let scalar = match event {
        Some(Event::Scalar(scalar)) => scalar,
        Some(Event::SequenceStart | Event::MappingStart { .. }) => {
            return Ok(Value::Refused(IdentityRefusal::NotString));
        }
        _ => return Err(IdentityRefusal::Unreadable),
    };
    match scalar_tag(scalar) {
        NULL_TAG => Ok(Value::Null),
        STR_TAG => String::from_utf8(scalar.value.clone())
            .map(Value::Text)
            .map_err(|_| IdentityRefusal::Unreadable),
        _ => Ok(Value::Refused(IdentityRefusal::NotString)),
    }
}

/// The index just past the node that starts at `index`.
fn skip_node(events: &[Event], mut index: usize) -> Result<usize, IdentityRefusal> {
    let mut depth = 0usize;
    loop {
        let event = events.get(index).ok_or(IdentityRefusal::Unreadable)?;
        index += 1;
        match event {
            Event::SequenceStart | Event::MappingStart { .. } => depth += 1,
            Event::SequenceEnd | Event::MappingEnd => {
                depth = depth.checked_sub(1).ok_or(IdentityRefusal::Unreadable)?;
            }
            _ => {}
        }
        if depth == 0 {
            return Ok(index);
        }
    }
}

/// The scalar's tag: explicit, or as PyYAML 1.1 resolves an untagged scalar.
fn scalar_tag(scalar: &Scalar) -> &[u8] {
    match &scalar.tag {
        Some(tag) => tag,
        // Plain and untagged, so the implicit resolvers decide.
        None if scalar.plain_implicit => resolve_plain(&scalar.value),
        None => STR_TAG,
    }
}

/// PyYAML 1.1's implicit resolvers (`yaml.resolver.Resolver`), verbatim. Each is keyed there
/// by the first characters it can match; every pattern here already implies those.
static RESOLVERS: LazyLock<[(&[u8], Regex); 7]> = LazyLock::new(|| {
    let resolver = |pattern: &str| Regex::new(pattern).expect("PyYAML resolver pattern");
    [
        (
            b"tag:yaml.org,2002:bool".as_slice(),
            resolver(
                r"^(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)$",
            ),
        ),
        (
            b"tag:yaml.org,2002:float",
            resolver(concat!(
                r"^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?",
                r"|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?",
                r"|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*",
                r"|[-+]?\.(?:inf|Inf|INF)",
                r"|\.(?:nan|NaN|NAN))$",
            )),
        ),
        (
            b"tag:yaml.org,2002:int",
            resolver(concat!(
                r"^(?:[-+]?0b[0-1_]+",
                r"|[-+]?0[0-7_]+",
                r"|[-+]?(?:0|[1-9][0-9_]*)",
                r"|[-+]?0x[0-9a-fA-F_]+",
                r"|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)$",
            )),
        ),
        (MERGE_TAG, resolver(r"^(?:<<)$")),
        (NULL_TAG, resolver(r"^(?:~|null|Null|NULL|)$")),
        (
            b"tag:yaml.org,2002:timestamp",
            resolver(concat!(
                r"^(?:[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]",
                r"|[0-9][0-9][0-9][0-9]-[0-9][0-9]?-[0-9][0-9]?",
                r"(?:[Tt]|[ \t]+)[0-9][0-9]?",
                r":[0-9][0-9]:[0-9][0-9](?:\.[0-9]*)?",
                r"(?:[ \t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?)$",
            )),
        ),
        (b"tag:yaml.org,2002:value", resolver(r"^(?:=)$")),
    ]
});

fn resolve_plain(value: &[u8]) -> &'static [u8] {
    // A scalar's bytes are UTF-8, because the whole input was checked first.
    let Ok(text) = std::str::from_utf8(value) else {
        return STR_TAG;
    };
    RESOLVERS
        .iter()
        .find(|(_, pattern)| pattern.is_match(text))
        .map_or(STR_TAG, |(tag, _)| *tag)
}

/// Accept the value verbatim, or refuse it with the first failing check, in Python's order.
fn validated(text: String) -> Result<CodesignIdentity, IdentityRefusal> {
    if text.chars().any(|c| c < ' ' || c == '\u{7f}') {
        return Err(IdentityRefusal::ControlCharacter);
    }
    if text.chars().all(char::is_whitespace) {
        return Err(IdentityRefusal::Empty);
    }
    if text.starts_with('-') {
        return Err(IdentityRefusal::LeadingDash);
    }
    if text.chars().count() > MAX_IDENTITY_CHARS {
        return Err(IdentityRefusal::TooLong);
    }
    Ok(CodesignIdentity(text))
}
