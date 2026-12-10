use std::path::Path;

use gobby_core::durable_file::{durable_replace, exclusive_export_file_lock};
use serde_json::Value;

use super::{Result, format};

pub(super) fn export(path: &Path, records: &[Value]) -> Result<()> {
    let bytes = format::encode(records)?;
    let _lock = exclusive_export_file_lock(path)?;
    if bytes.is_empty() && path.try_exists()? {
        return Ok(());
    }
    durable_replace(path, bytes.as_bytes(), 0o600)?;
    Ok(())
}
