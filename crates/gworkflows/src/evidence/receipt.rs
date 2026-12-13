//! Background command receipts and the transcript notice that ends one background call.
//!
//! Ports src/gobby/sessions/background_notices.py:21-112 (receipts) and :131-243 (notice
//! resolution). The notice row in the owning session's transcript is the only evidence that a
//! background process ended; the command's output file never proves it.

use std::sync::LazyLock;

use gobby_core::json::{Json, PYTHON, dumps};
use gobby_sessions::transcripts::raw_read::{REVERSE_BLOCK_BYTES, reverse_lines};
use regex::Regex;
use serde_json::Value;

use super::notice::notice_fields;
use super::{EvidenceRefusal, ReverseRequest, TranscriptEvidenceReads, TranscriptScope};

const NOTICE_ORIGIN: &str = "task-notification";

/// background_notices.py:26-29, `_RECEIPT_SENTENCE`.
static RECEIPT_SENTENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:Command running in background with ID: |Command did not complete within its [0-9]+s timeout and was moved to the background \(ID: )",
    )
    .expect("receipt sentence pattern")
});

/// background_notices.py:30, `_RECEIPT_JOB`.
static RECEIPT_JOB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:running in background with ID: |\(ID: )([A-Za-z0-9_-]+)")
        .expect("receipt job pattern")
});

/// background_notices.py:31, `_RECEIPT_OUTPUT`. Python's `\s` also covers U+001C..U+001F, and
/// its lookahead `(?=[\s"\\]|$)` becomes a consumed delimiter or end of text: only the first
/// match's group is read, and consuming does not change where that match starts or its group.
static RECEIPT_OUTPUT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"Output is being written to: ([^\s\x1c-\x1f"\\]+?)\.(?:[\s\x1c-\x1f"\\]|\z)"#)
        .expect("receipt output pattern")
});

/// background_notices.py:32-36, `_SUMMARY`, anchored for `fullmatch` with DOTALL.
static SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?s)\A(?:Background command ".*" (?:(?:failed|completed) with exit code (-?\d+)|completed \(exit code (-?\d+)\)))\z"#,
    )
    .expect("summary pattern")
});

static DECIMAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A\p{Nd}\z").expect("decimal digit class"));

/// A backgrounded command's job id and output file, each when the response names it
/// (background_notices.py:39-48). A receipt missing either still marks a background call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackgroundReceipt {
    pub job_id: Option<String>,
    pub output_path: Option<String>,
}

/// The notice row that proves one background call ended (background_notices.py:51-60).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackgroundNotice {
    pub row_uuid: String,
    pub tool_use_id: String,
    pub job_id: String,
    pub output_path: String,
    pub status: String,
    pub exit_code: i64,
}

/// Read the background receipt from a hook payload's tool response, when it has one
/// (background_notices.py:87-112).
///
/// The response is the first key present among `tool_output`, `tool_response` and
/// `tool_result`, a present `null` included, as Python's nested `.get` defaults choose it.
pub fn background_receipt(data: &Value) -> Option<BackgroundReceipt> {
    let response = data
        .get("tool_output")
        .or_else(|| data.get("tool_response"))
        .or_else(|| data.get("tool_result"));
    if let Some(job_id) = response.and_then(structured_job_id) {
        let text = response.map_or_else(|| "null".to_owned(), all_text);
        return Some(BackgroundReceipt {
            job_id: Some(job_id.to_owned()),
            output_path: first_group(&RECEIPT_OUTPUT, &text),
        });
    }
    let text = response.and_then(stdout_of)?;
    if !RECEIPT_SENTENCE.is_match(text) {
        return None;
    }
    Some(BackgroundReceipt {
        job_id: first_group(&RECEIPT_JOB, text),
        output_path: first_group(&RECEIPT_OUTPUT, text),
    })
}

/// Return the one notice row that ends this background call, or `None`
/// (background_notices.py:131-160).
///
/// A request for a session outside `scope` is refused before any read. The scan reads the
/// scoped transcript newest-first, keeps only rows holding the tool-use id, and stops at the
/// call's own tool-use row. Zero or several matches, an unreadable transcript, or a read error
/// part way through all return `Ok(None)`, so the call stays in flight.
pub fn resolve_background_notice(
    reads: &mut dyn TranscriptEvidenceReads,
    scope: &TranscriptScope,
    requested_session: &str,
    tool_use_id: &str,
    receipt: &BackgroundReceipt,
) -> Result<Option<BackgroundNotice>, EvidenceRefusal> {
    if requested_session != scope.session {
        return Err(EvidenceRefusal::ScopeDenied);
    }
    let (Some(job_id), Some(output_path)) =
        (receipt.job_id.as_deref(), receipt.output_path.as_deref())
    else {
        return Ok(None);
    };
    if scope.transcript.is_empty() || tool_use_id.is_empty() {
        return Ok(None);
    }
    let request = ReverseRequest {
        scope,
        needle: tool_use_id,
        chunk_bytes: REVERSE_BLOCK_BYTES,
    };
    let Ok(handle) = reads.open_reverse(&request) else {
        return Ok(None);
    };
    let Ok(lines) = reverse_lines(handle) else {
        return Ok(None);
    };
    let needle = tool_use_id.as_bytes();
    let mut matches = Vec::new();
    for line in lines {
        let Ok(raw) = line else {
            return Ok(None);
        };
        if !raw.windows(needle.len()).any(|window| window == needle) {
            continue;
        }
        let Some(row) = parse_row(&raw) else {
            continue;
        };
        if is_call_start(&row, tool_use_id) {
            break;
        }
        if let Some(notice) = notice_of(&row, tool_use_id, job_id, output_path) {
            matches.push(notice);
        }
    }
    Ok(if matches.len() == 1 {
        matches.pop()
    } else {
        None
    })
}

fn first_group(pattern: &Regex, text: &str) -> Option<String> {
    pattern
        .captures(text)
        .and_then(|captures| captures.get(1))
        .map(|group| group.as_str().to_owned())
}

fn stdout_of(response: &Value) -> Option<&str> {
    match response {
        Value::String(text) => Some(text.as_str()),
        Value::Object(map) => map.get("stdout").and_then(Value::as_str),
        _ => None,
    }
}

fn structured_job_id(response: &Value) -> Option<&str> {
    response
        .as_object()?
        .get("backgroundTaskId")
        .and_then(Value::as_str)
        .filter(|job_id| !job_id.is_empty())
}

/// `_all_text` (background_notices.py:81-84): the string itself, else `json.dumps` with its
/// default separators and `ensure_ascii`.
fn all_text(response: &Value) -> String {
    if let Value::String(text) = response {
        return text.clone();
    }
    // A parsed `Value` holds no NaN or infinity, so the Python style never refuses it.
    dumps(&Json::from(response), PYTHON).unwrap_or_default()
}

/// `json.loads` of one raw line; a UTF-8 byte-order mark is accepted as Python accepts it.
fn parse_row(raw: &[u8]) -> Option<Value> {
    let raw = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(raw);
    serde_json::from_slice::<Value>(raw)
        .ok()
        .filter(Value::is_object)
}

/// background_notices.py:192-202, `_is_call_start`.
fn is_call_start(row: &Value, tool_use_id: &str) -> bool {
    if row.get("type").and_then(Value::as_str) != Some("assistant") {
        return false;
    }
    let content = row
        .get("message")
        .filter(|message| message.is_object())
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array);
    content.is_some_and(|blocks| {
        blocks.iter().any(|block| {
            block.is_object()
                && block.get("type").and_then(Value::as_str) == Some("tool_use")
                && block.get("id").and_then(Value::as_str) == Some(tool_use_id)
        })
    })
}

/// background_notices.py:205-243, `_notice_of`.
fn notice_of(
    row: &Value,
    tool_use_id: &str,
    job_id: &str,
    output_path: &str,
) -> Option<BackgroundNotice> {
    let message = row.get("message").filter(|message| message.is_object())?;
    if row.get("type").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let content = message.get("content").and_then(Value::as_str)?;
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let origin = row.get("origin").filter(|origin| origin.is_object())?;
    if origin.get("kind").and_then(Value::as_str) != Some(NOTICE_ORIGIN) {
        return None;
    }
    let fields = notice_fields(content)?;
    if fields.tool_use_id != tool_use_id
        || fields.task_id != job_id
        || fields.output_file != output_path
    {
        return None;
    }
    let summary = SUMMARY.captures(&fields.summary)?;
    let code = summary.get(1).or_else(|| summary.get(2))?;
    let exit_code = python_int(code.as_str())?;
    let status = if exit_code == 0 {
        "completed"
    } else {
        "failed"
    };
    if fields.status != status {
        return None;
    }
    let row_uuid = row
        .get("uuid")
        .and_then(Value::as_str)
        .filter(|uuid| !uuid.is_empty())?;
    Some(BackgroundNotice {
        row_uuid: row_uuid.to_owned(),
        tool_use_id: tool_use_id.to_owned(),
        job_id: job_id.to_owned(),
        output_path: output_path.to_owned(),
        status: status.to_owned(),
        exit_code,
    })
}

/// Python's `int()` of `-?\d+` with Unicode decimal digits; `None` past the i64 range.
fn python_int(text: &str) -> Option<i64> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, text),
    };
    let mut value: i64 = 0;
    for ch in digits.chars() {
        let digit = decimal_value(ch)?;
        value = value.checked_mul(10)?;
        value = if negative {
            value.checked_sub(digit)?
        } else {
            value.checked_add(digit)?
        };
    }
    Some(value)
}

/// The value of one Unicode `Nd` character. Unicode encodes each decimal digit set as one
/// contiguous run from zero to nine, so a digit's value is its distance from the start of its
/// run of `Nd` code points, modulo ten.
fn decimal_value(ch: char) -> Option<i64> {
    if let Some(digit) = ch.to_digit(10) {
        return Some(i64::from(digit));
    }
    let is_decimal = |code: u32| {
        char::from_u32(code).is_some_and(|ch| DECIMAL.is_match(ch.encode_utf8(&mut [0; 4])))
    };
    let code = u32::from(ch);
    if !is_decimal(code) {
        return None;
    }
    let mut start = code;
    while start > 0 && is_decimal(start - 1) {
        start -= 1;
    }
    Some(i64::from((code - start) % 10))
}

static BACKGROUND_JOB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\ACommand (?:did not complete within its [0-9]+s timeout and was moved to the ",
        r"background \(ID: |running in background with ID: )([A-Za-z0-9_-]+)",
        r"\)?\. Output is being written to: (/[^\r\n]+?\.output)\. "
    ))
    .expect("Claude background launch pattern")
});

pub(crate) fn background_job_receipt(output: &str) -> Option<(&str, &str)> {
    let parts = BACKGROUND_JOB.captures(output)?;
    Some((parts.get(1)?.as_str(), parts.get(2)?.as_str()))
}

pub(crate) fn background_notice_exit_code(
    summary: &str,
    status: &str,
    command: &str,
    description: Option<&str>,
) -> Option<i64> {
    let parts = SUMMARY.captures(summary)?;
    let (subject, _) = summary
        .strip_prefix("Background command \"")?
        .rsplit_once("\" ")?;
    if subject != command && description != Some(subject) {
        return None;
    }
    let code = python_int(parts.get(1).or_else(|| parts.get(2))?.as_str())?;
    let expected = if code == 0 { "completed" } else { "failed" };
    (status == expected).then_some(code)
}
