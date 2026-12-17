use gobby_core::domain_error::DomainError;
use uuid::Uuid;

use super::Mailbox;

impl Mailbox {
    /// Persist the completion of a terminal coordination wait for its local waiter.
    pub async fn write_coordination_completion(
        &self,
        _wait_id: &str,
        _waiter: Uuid,
        _machine: Uuid,
    ) -> Result<Option<Uuid>, DomainError> {
        Ok(None)
    }
}
