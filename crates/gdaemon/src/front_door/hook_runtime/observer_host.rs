//! Host-side reads for dormant native observers.

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::model::SessionRow;
use gobby_sessions::transcripts::raw_read::{
    TranscriptReference, TranscriptReferenceError, TranscriptRoots,
};
use gobby_workflows::engine::observers::{
    ContextConfig, ObserverRead, normalize_task_checkout_root,
};
use serde_json::{Map, Value};
use tokio::sync::Semaphore;
use uuid::Uuid;

/// Hub-owned transcript roots and the shared limit for blocking transcript reads.
pub struct ObserverTranscripts<'a> {
    pub local_machine: Uuid,
    pub roots: TranscriptRoots<'a>,
    pub user_home: &'a Path,
    pub permits: &'a Arc<Semaphore>,
}

impl ObserverTranscripts<'_> {
    /// Read the primary transcript of the already admitted session. The supplied path may
    /// identify the stored transcript, but never selects a different file to open.
    pub async fn read(
        &self,
        row: &SessionRow,
        session_id: Uuid,
        path: &str,
        tail: Option<u64>,
    ) -> ObserverRead<String> {
        if row.id != session_id
            || self.local_machine.is_nil()
            || row.machine_id != self.local_machine
        {
            return ObserverRead::Unavailable;
        }
        let Some(stored) = row
            .transcript_path
            .as_deref()
            .filter(|path| !path.is_empty())
        else {
            return ObserverRead::Missing;
        };
        let (requested, stored) = if tail.is_some() {
            (
                expand_home(path, self.user_home),
                expand_home(stored, self.user_home),
            )
        } else {
            (
                Cow::Borrowed(Path::new(path)),
                Cow::Borrowed(Path::new(stored)),
            )
        };
        if path.trim().is_empty()
            || !stored.is_absolute()
            || requested.as_os_str() != stored.as_os_str()
        {
            return ObserverRead::Unavailable;
        }
        let Some(stored) = stored.to_str() else {
            return ObserverRead::Unavailable;
        };
        let Ok(permit) = Arc::clone(self.permits).acquire_owned().await else {
            return ObserverRead::Unavailable;
        };
        let mut row = row.clone();
        row.transcript_path = Some(stored.to_owned());
        let local_machine = self.local_machine;
        let transcript_roots = self.roots.transcript_roots.to_vec();
        let archive_dir = self.roots.archive_dir.to_path_buf();
        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let roots = TranscriptRoots {
                transcript_roots: &transcript_roots,
                archive_dir: &archive_dir,
            };
            let file = TranscriptReference::from_session_row(&row, local_machine, &roots)?
                .open_primary()?;
            transcript_lines(file, tail).map_err(TranscriptReferenceError::Unreadable)
        })
        .await;
        match result {
            Ok(Ok(text)) => ObserverRead::Available(text),
            Ok(Err(TranscriptReferenceError::Missing | TranscriptReferenceError::NoTranscript)) => {
                ObserverRead::Missing
            }
            _ => ObserverRead::Unavailable,
        }
    }
}

fn expand_home<'a>(path: &'a str, home: &Path) -> Cow<'a, Path> {
    if path == "~" {
        return Cow::Owned(home.to_path_buf());
    }
    match path.strip_prefix("~/") {
        Some(path) => Cow::Owned(home.join(path.trim_start_matches('/'))),
        None => Cow::Borrowed(Path::new(path)),
    }
}

fn transcript_lines(mut file: File, tail: Option<u64>) -> io::Result<String> {
    let (start, reader) = match tail {
        Some(bytes) => {
            let end = file.seek(SeekFrom::End(0))?;
            let start = end.saturating_sub(bytes);
            file.seek(SeekFrom::Start(start))?;
            (start, file.take(end - start))
        }
        None => (0, file.take(u64::MAX)),
    };
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    if start > 0 {
        reader.read_until(b'\n', &mut line)?;
        line.clear();
    }
    let mut text = String::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        if let Ok(decoded) = std::str::from_utf8(&line) {
            text.push_str(decoded);
        }
        line.clear();
    }
    Ok(text)
}

/// Use the shared read-only terminal resolver for the admitted session row.
pub async fn terminal_live(pool: &Pool, row: &SessionRow) -> ObserverRead<bool> {
    let result = crate::terminal_tools::terminal_for_session(
        pool,
        &row.id.to_string(),
        Some(row.project_id),
        &row.session_type,
        row.terminal_context.as_ref(),
        true,
    )
    .await;
    match result {
        Ok(terminal) => ObserverRead::Available(terminal.is_some()),
        Err(error) => match error.downcast_ref::<TransactionError>() {
            Some(TransactionError::Server(error))
                if error.code().is_some_and(|code| code.code() == "57014") =>
            {
                ObserverRead::Deadline
            }
            _ => ObserverRead::Unavailable,
        },
    }
}

pub async fn checkout_root(raw: &str) -> ObserverRead<String> {
    let raw = raw.to_owned();
    tokio::task::spawn_blocking(move || match normalize_task_checkout_root(&raw) {
        Some(root) => ObserverRead::Available(root),
        None if (raw == "~" || raw.starts_with("~/")) && std::env::home_dir().is_none() => {
            ObserverRead::Unavailable
        }
        None => ObserverRead::Missing,
    })
    .await
    .unwrap_or(ObserverRead::Unavailable)
}

pub fn context_config(active_values: &Map<String, Value>) -> Option<ContextConfig> {
    let int = |key| active_values.get(key).and_then(Value::as_i64);
    let ratio = |key| active_values.get(key).and_then(Value::as_f64);
    let config = ContextConfig {
        warn_tokens: int("context_handoff.warn_tokens"),
        block_tokens: int("context_handoff.block_tokens"),
        small_window_tokens: int("context_handoff.small_window_tokens"),
        small_window_warn_ratio: ratio("context_handoff.small_window_warn_ratio"),
        small_window_block_ratio: ratio("context_handoff.small_window_block_ratio"),
        extended_window_tokens: int("context_handoff.extended_window_tokens"),
        extended_warn_tokens: int("context_handoff.extended_warn_tokens"),
        extended_block_tokens: int("context_handoff.extended_block_tokens"),
        warn_every_tool_calls: int("context_handoff.warn_every_tool_calls"),
    };
    (config != ContextConfig::default()).then_some(config)
}
