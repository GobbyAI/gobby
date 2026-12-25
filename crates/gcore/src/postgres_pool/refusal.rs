//! Which database failures concern only the work that met them.

use tokio_postgres::error::Severity;

use super::TransactionError;

/// The SQLSTATE of a statement or `COMMIT` that a working server refused. A caller that works
/// through a list may go on to its next item. `None` for a lost connection or a server that
/// is ending it.
pub fn statement_refusal(error: &tokio_postgres::Error) -> Option<&str> {
    let detail = error.as_db_error()?;
    let ending = detail.code().code().starts_with("08")
        || matches!(
            detail.parsed_severity(),
            Some(Severity::Fatal | Severity::Panic)
        );
    (!ending).then(|| detail.code().code())
}

impl TransactionError {
    /// [`statement_refusal`] of a rolled back transaction. `None` also for a pool failure, a
    /// lost lease, a passed deadline and an unknown `COMMIT` outcome.
    pub fn refusal(&self) -> Option<&str> {
        match self {
            Self::Server(error) => statement_refusal(error),
            _ => None,
        }
    }
}
