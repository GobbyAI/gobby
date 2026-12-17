//! Dormant native owner of the operator identity reset after SessionEnd clear.

use std::{error::Error, fmt};

use gobby_core::{postgres_pool::Pool, session_variables::SessionVariableError};
use uuid::Uuid;

/// The verified session, project, and machine from hook admission.
#[derive(Debug, Clone, Copy)]
pub struct OperatorIdentityResetScope {
    pub session_id: Uuid,
    pub project_id: Uuid,
    pub machine_id: Uuid,
}

#[derive(Debug)]
pub enum OperatorIdentityResetError {
    IneligibleSession,
    Variables(SessionVariableError),
}

impl fmt::Display for OperatorIdentityResetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IneligibleSession => {
                formatter.write_str("session is ineligible for operator identity reset")
            }
            Self::Variables(error) => error.fmt(formatter),
        }
    }
}

impl Error for OperatorIdentityResetError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::IneligibleSession => None,
            Self::Variables(error) => Some(error),
        }
    }
}

/// Reset definition-owned state for an admitted operator session.
pub async fn reset_operator_identity(
    _pool: &Pool,
    _scope: OperatorIdentityResetScope,
) -> Result<(), OperatorIdentityResetError> {
    Ok(())
}
