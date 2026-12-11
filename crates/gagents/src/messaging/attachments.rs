//! UTF-8 document drafts attached to one mailbox message.

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const MAX_ATTACHMENT_BYTES: usize = 256 * 1024;
pub const MAX_FILENAME_LENGTH: usize = 255;

fn is_python_space(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}

/// Typed refusal returned before a mailbox message is persisted.
#[derive(Debug, PartialEq, Eq)]
pub struct AttachmentError {
    pub code: &'static str,
    pub message: String,
}

/// A document prepared for storage, with a summary that omits its contents.
pub struct AttachmentDraft<'a> {
    filename: &'a str,
    media_type: &'a str,
    content: &'a str,
    size_bytes: usize,
    sha256: String,
}

impl<'a> AttachmentDraft<'a> {
    pub fn build(
        filename: &'a str,
        media_type: &'a str,
        content: &'a str,
    ) -> Result<Self, AttachmentError> {
        if filename.trim_matches(is_python_space).is_empty()
            || matches!(filename, "." | "..")
            || filename.chars().count() > MAX_FILENAME_LENGTH
            || filename
                .chars()
                .any(|ch| matches!(ch, '/' | '\\' | '\u{0}'..='\u{1f}' | '\u{7f}'))
        {
            return Err(AttachmentError {
                code: "attachment_invalid_filename",
                message: format!(
                    "filename must be a plain name of at most {MAX_FILENAME_LENGTH} characters with no path separators or control characters."
                ),
            });
        }
        if !matches!(media_type, "text/plain" | "text/markdown") {
            return Err(AttachmentError {
                code: "attachment_invalid_media_type",
                message: "media_type must be one of: text/plain, text/markdown.".into(),
            });
        }
        if content.trim_matches(is_python_space).is_empty() {
            return Err(AttachmentError {
                code: "attachment_empty",
                message: "document is required.".into(),
            });
        }
        let size_bytes = content.len();
        if size_bytes > MAX_ATTACHMENT_BYTES {
            return Err(AttachmentError {
                code: "attachment_too_large",
                message: format!(
                    "document is {size_bytes} bytes; the limit is {MAX_ATTACHMENT_BYTES} bytes."
                ),
            });
        }
        let sha256 = Sha256::digest(content.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self {
            filename,
            media_type,
            content,
            size_bytes,
            sha256,
        })
    }

    pub fn content(&self) -> &str {
        self.content
    }

    pub fn summary(&self) -> Value {
        json!({
            "filename": self.filename,
            "media_type": self.media_type,
            "size_bytes": self.size_bytes,
            "sha256": self.sha256,
        })
    }
}

/// Store a validated draft in the caller's message transaction.
/// The caller must already have admitted and inserted this message in that transaction.
pub async fn insert_in(
    tx: &Transaction<'_>,
    message_id: Uuid,
    draft: &AttachmentDraft<'_>,
) -> Result<(), TransactionError> {
    let size_bytes = i32::try_from(draft.size_bytes).map_err(|_| TransactionError::Aborted)?;
    tx.execute(
        "INSERT INTO inter_session_attachments
         (message_id, filename, media_type, content, size_bytes, sha256)
         VALUES ($1, $2, $3, $4, $5, $6)",
        &[
            &message_id,
            &draft.filename,
            &draft.media_type,
            &draft.content,
            &size_bytes,
            &draft.sha256,
        ],
    )
    .await?;
    Ok(())
}

/// An attachment read back for one of its message's participants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAttachment {
    pub message_id: Uuid,
    pub filename: String,
    pub media_type: String,
    pub size_bytes: i32,
    pub sha256: String,
    pub content: String,
}

impl StoredAttachment {
    /// The filename, media type, size and digest, without the contents.
    pub fn summary(&self) -> Value {
        json!({
            "filename": self.filename,
            "media_type": self.media_type,
            "size_bytes": self.size_bytes,
            "sha256": self.sha256,
        })
    }

    /// The full reply: the message id, the summary fields and the contents.
    pub fn to_dict(&self) -> Value {
        json!({
            "message_id": self.message_id.to_string(),
            "filename": self.filename,
            "media_type": self.media_type,
            "size_bytes": self.size_bytes,
            "sha256": self.sha256,
            "content": self.content,
        })
    }
}

/// The attachment of `message_id`, only when `caller_session` sent or received that message
/// (Python `get_for_caller`, `storage/inter_session_attachments.py:140-165`).
/// `caller_session` must be the daemon-authenticated session of the caller. A missing
/// attachment and a message the caller is not part of both read as `None`.
pub async fn get_for_caller(
    pool: &Pool,
    message_id: Uuid,
    caller_session: Uuid,
) -> Result<Option<StoredAttachment>, DomainError> {
    pool.transaction(None, async |tx| {
        let row = tx
            .query_opt(
                "SELECT a.filename, a.media_type, a.size_bytes, a.sha256, a.content
                 FROM inter_session_attachments a
                 JOIN inter_session_messages m ON m.id = a.message_id
                 WHERE a.message_id = $1 AND $2 IN (m.from_session, m.to_session)",
                &[&message_id, &caller_session],
            )
            .await?;
        row.map(|row| {
            Ok::<_, TransactionError>(StoredAttachment {
                message_id,
                filename: row.try_get(0)?,
                media_type: row.try_get(1)?,
                size_bytes: row.try_get(2)?,
                sha256: row.try_get(3)?,
                content: row.try_get(4)?,
            })
        })
        .transpose()
    })
    .await
    .map_err(DomainError::internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_utf8_byte_count_and_digest_without_content_in_summary() {
        let content = "# Review\n\nLooks good. Café ☕\n";
        let draft =
            AttachmentDraft::build("review.md", "text/markdown", content).expect("valid document");
        assert_eq!(
            draft.summary(),
            json!({
                "filename": "review.md",
                "media_type": "text/markdown",
                "size_bytes": 32,
                "sha256": "721b40d8edb32be6668bbd4f43735b55327df81361cf7af17b51ec4e5bb99623",
            })
        );
        assert_eq!(draft.content(), content);
    }

    #[test]
    fn accepts_document_at_the_byte_cap() {
        let content = "x".repeat(MAX_ATTACHMENT_BYTES);
        let draft =
            AttachmentDraft::build("review.txt", "text/plain", &content).expect("document at cap");
        assert_eq!(draft.summary()["size_bytes"], MAX_ATTACHMENT_BYTES);
    }

    fn refusal(result: Result<AttachmentDraft<'_>, AttachmentError>) -> AttachmentError {
        match result {
            Err(error) => error,
            Ok(_) => unreachable!("document should have been refused"),
        }
    }

    #[test]
    fn rejects_document_one_byte_over_cap() {
        let content = "x".repeat(MAX_ATTACHMENT_BYTES + 1);
        let result = AttachmentDraft::build("review.txt", "text/plain", &content);
        assert!(result.is_err());
        let error = refusal(result);
        assert_eq!(error.code, "attachment_too_large");
        assert_eq!(
            error.message,
            "document is 262145 bytes; the limit is 262144 bytes."
        );
    }

    #[test]
    fn rejects_multibyte_document_over_cap() {
        let content = "é".repeat(MAX_ATTACHMENT_BYTES / 2 + 1);
        let result = AttachmentDraft::build("review.txt", "text/plain", &content);
        assert!(result.is_err());
        let error = refusal(result);
        assert_eq!(error.code, "attachment_too_large");
        assert_eq!(
            error.message,
            "document is 262146 bytes; the limit is 262144 bytes."
        );
    }

    #[test]
    fn rejects_empty_document() {
        for content in ["", " \t\n", "\u{2003}", "\u{1c}"] {
            let result = AttachmentDraft::build("review.md", "text/markdown", content);
            assert!(result.is_err());
            let error = refusal(result);
            assert_eq!(error.code, "attachment_empty");
            assert_eq!(error.message, "document is required.");
        }
    }

    #[test]
    fn rejects_invalid_filename() {
        let overlong = "é".repeat(MAX_FILENAME_LENGTH + 1);
        for filename in [
            "",
            "   ",
            ".",
            "..",
            "../document.md",
            "reports/review.md",
            "reports\\review.md",
            "bad\nname.md",
            "tab\tname.md",
            "bad\u{7f}.md",
            &overlong,
        ] {
            let result = AttachmentDraft::build(filename, "text/markdown", "body");
            assert!(result.is_err());
            let error = refusal(result);
            assert_eq!(error.code, "attachment_invalid_filename");
            assert_eq!(
                error.message,
                "filename must be a plain name of at most 255 characters with no path separators or control characters."
            );
        }
        let at_cap = "é".repeat(MAX_FILENAME_LENGTH);
        assert!(AttachmentDraft::build(&at_cap, "text/plain", "body").is_ok());
    }

    #[test]
    fn rejects_other_media_types() {
        for media_type in ["", "application/pdf", "text/html", "TEXT/PLAIN"] {
            let result = AttachmentDraft::build("document.txt", media_type, "body");
            assert!(result.is_err());
            let error = refusal(result);
            assert_eq!(error.code, "attachment_invalid_media_type");
            assert_eq!(
                error.message,
                "media_type must be one of: text/plain, text/markdown."
            );
        }
    }

    #[test]
    fn refusal_order_matches_python() {
        let over_cap_blank = " ".repeat(MAX_ATTACHMENT_BYTES + 1);
        for (filename, media_type, content, expected_code) in [
            ("", "text/html", "body", "attachment_invalid_filename"),
            (
                "document.txt",
                "text/html",
                "",
                "attachment_invalid_media_type",
            ),
            (
                "document.txt",
                "text/plain",
                over_cap_blank.as_str(),
                "attachment_empty",
            ),
        ] {
            let result = AttachmentDraft::build(filename, media_type, content);
            assert!(result.is_err());
            assert_eq!(refusal(result).code, expected_code);
        }
    }
}

#[cfg(test)]
mod storage_tests;
