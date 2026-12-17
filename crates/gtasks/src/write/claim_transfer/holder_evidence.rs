//! The holder's stored checkout evidence: read before any lock, judged by the probe, and
//! compared again under the transfer lock.
//!
//! Shape only for now: the rows are read, and reread under the lock, with the Git-backed probe.

use gobby_core::postgres_pool::Pool;

use crate::write::WriteError;

/// What the holder's stored rows said about its checkout of one task when they were read.
#[derive(Debug, Clone, PartialEq)]
pub struct HolderEvidence {
    holder: String,
    task_id: String,
}

impl HolderEvidence {
    /// The evidence for `holder`'s checkout of `task_id` on `machine`, read before any lock. A
    /// session that is missing or on another machine is evidence too; the probe judges it.
    pub async fn read(
        _pool: &Pool,
        _machine: &str,
        holder: &str,
        task_id: &str,
    ) -> Result<Self, WriteError> {
        Ok(Self {
            holder: holder.to_owned(),
            task_id: task_id.to_owned(),
        })
    }

    /// The holder as the transfer named it.
    pub fn holder(&self) -> &str {
        &self.holder
    }

    pub fn task_id(&self) -> &str {
        &self.task_id
    }
}
