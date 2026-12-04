use gobby_core::admission::Caller;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use serde_json::Value;
use tokio_postgres::Client;
use uuid::Uuid;

/// Execute a Cron tool after admission by the MCP front door.
pub async fn call(
    _db: &mut Client,
    _project: Uuid,
    _caller: &Caller,
    _tool: &str,
    _arguments: &Value,
) -> Result<Value, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Cron service unavailable",
    ))
}

pub async fn read_output<'a>(
    _db: &Client,
    _project: Uuid,
    _run: Uuid,
    _offset: Option<u64>,
    _length: Option<u64>,
    _files: &crate::output_files::OutputFiles,
    _capture: impl FnOnce() -> crate::http_output::CaptureState<'a>,
) -> Result<Value, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Cron service unavailable",
    ))
}
