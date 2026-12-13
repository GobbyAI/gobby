//! Hook dispatch orchestration for admitted deliveries.

pub mod compaction;
pub mod health;
pub mod ordering;
pub mod project;
pub mod receipt;
pub mod response;
pub mod rules;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DispatchError {
    SeamUnavailable,
    CallerScopeRefused,
    Handler(crate::seams::HandlerError),
    Rule(gobby_workflows::engine::driver::DriverError),
    ProjectUnavailable {
        reason: String,
    },
    NodeCheckoutUnavailable {
        machine_id: String,
    },
    ManagedRunRetryable {
        reason: String,
    },
    DaemonNotReady {
        status: String,
        reason: Option<String>,
    },
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SeamUnavailable => f.write_str("hook dispatch seam unavailable"),
            Self::CallerScopeRefused => f.write_str("hook caller scope refused"),
            Self::Handler(error) => std::fmt::Display::fmt(error, f),
            Self::Rule(error) => write!(f, "rule driver: {error:?}"),
            Self::ProjectUnavailable { reason } | Self::ManagedRunRetryable { reason } => {
                f.write_str(reason)
            }
            Self::NodeCheckoutUnavailable { machine_id } => write!(
                f,
                "checkout_read_unavailable: no_checkout_row (machine {machine_id})"
            ),
            Self::DaemonNotReady { status, reason } => {
                write!(
                    f,
                    "Daemon {status}: {}",
                    reason
                        .as_deref()
                        .filter(|reason| !reason.is_empty())
                        .unwrap_or("Unknown")
                )
            }
        }
    }
}

impl std::error::Error for DispatchError {}

fn json_truthy(value: &serde_json::Value) -> bool {
    use serde_json::Value;
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|n| n != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}
