//! The door's failure answers: a failed rule pass, an unresolved project, a refused checkout
//! registration, and the unavailable and failed outcomes every step reports.

use std::error::Error;
use std::time::Instant;

use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_ingress::adapter_execution::{AdapterExecutionError, AdapterOutcome};
use gobby_ingress::adapters::shell_error;
use gobby_ingress::cwd_marker_checkout::CheckoutRegistrationError;
use gobby_ingress::encodes_denial;
use gobby_ingress::project::ProjectError;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::lifecycle::tool_identity;
use gobby_workflows::engine::native_driver::{BlockAuditRow, DriverStore, HubDriverStore};
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse};
use gobby_workflows::normalize::ShellError;
use uuid::Uuid;

use super::steps::Translator;

/// The door's answer for a project the hook could not resolve: a refused request for a
/// project nothing names (hooks.py:730), a failed hook for a failed read (hooks.py:863).
pub fn project_error(error: &ProjectError) -> AdapterExecutionError {
    match error {
        ProjectError::NoCheckoutRow { .. } | ProjectError::NoProjectJson(_) => {
            AdapterExecutionError::InvalidRequest {
                message: error.to_string(),
            }
        }
        ProjectError::ReadUnavailable(_) => undecided(error.to_string()),
    }
}

/// What a hook that decides on a tool answers when the database did not.
pub(super) const NO_ANSWER: &str = "The database did not answer in time. Try again.";

/// The answer to a database step that failed before the hook could decide. A hook that decides on
/// a tool is the one that has a cutoff, and it refuses: after any other failure the client of a
/// session Gobby did not spawn runs the tool.
pub(super) fn undecided(message: impl Into<String>) -> AdapterExecutionError {
    if FenceCapture::cutoff().is_some() {
        unavailable(NO_ANSWER)
    } else {
        failed(message)
    }
}

/// Python's answer to a failed rule pass (rule_evaluator.py:185-203): a timeout is retried
/// except on Stop and StopFailure, any other failure blocks a tool decision, and every other
/// hook continues. A turn end continues even if its session state cannot be loaded.
/// That failure and blocked decisions are audited under the bound session.
///
/// Documented difference: a tool decision whose database step ended at the hook's cutoff blocks
/// while the delivery's `deadline` leaves time to say so, where Python has the client retry and
/// then run the tool.
pub(super) async fn failed_pass(
    pool: &Pool,
    event: &HookEvent,
    session_id: Option<Uuid>,
    deadline: Instant,
    error: DriverError,
) -> Result<HookResponse, AdapterExecutionError> {
    let kind = event.event_type;
    let stopping = matches!(kind, HookEventType::Stop | HookEventType::StopFailure);
    let timed_out = error == DriverError::DeadlineExceeded;
    let deciding = FenceCapture::cutoff().is_some() && Instant::now() < deadline;
    if timed_out && !stopping && !deciding {
        return Err(AdapterExecutionError::EvaluationTimedOut {
            message: format!("{error:?}"),
        });
    }
    tracing::warn!("Workflow evaluation failed: {error:?}");
    let (rule_name, reason) = if error == DriverError::StopLoadFailure {
        if stopping {
            if let Some(session_id) = session_id {
                HubDriverStore::new(pool)
                    .audit_suppression(
                        session_id,
                        "-",
                        "-",
                        "variable-load-failure",
                        "Could not load session state. Continuing the turn end.",
                    )
                    .await;
            }
            return Ok(HookResponse::default());
        }
        (
            "variable-load-failure",
            "Could not load session state. Try again.".to_owned(),
        )
    } else if matches!(
        kind,
        HookEventType::BeforeTool | HookEventType::PermissionRequest
    ) {
        (
            "hook-before-tool-safety",
            if timed_out {
                NO_ANSWER.to_owned()
            } else {
                format!("Workflow evaluation failed; blocking tool call for safety: {error:?}")
            },
        )
    } else {
        return Ok(HookResponse::default());
    };
    let tool = tool_identity(&event.data);
    // At the cutoff the audit row below cannot be written, so this line is the only trace.
    tracing::warn!(
        target: "gobby.hooks",
        session = ?session_id,
        hook = ?kind,
        %tool,
        rule = rule_name,
        "refusing the tool: {reason}"
    );
    if let Some(session_id) = session_id {
        let row = BlockAuditRow {
            rule_name,
            condition: None,
            reason: &reason,
        };
        HubDriverStore::new(pool)
            .audit(
                session_id,
                "-",
                if tool.is_empty() { "-" } else { &tool },
                &[row],
            )
            .await;
    }
    Ok(HookResponse {
        decision: HookDecision::Block,
        reason: Some(reason),
        ..HookResponse::default()
    })
}

/// Ends `answer`, all a hook still does once its passes have decided, at the cutoff in force. A
/// hook with a cutoff decides on a tool: when `answer` is cut or fails, a denial goes out as
/// `bare`, without its context, and any other decision refuses the tool. Mail and context that
/// did not go out stay owed. Without a cutoff, `answer` stands as it ends.
///
/// Documented difference: here an allowed tool can still be refused, where Python runs it.
pub(super) async fn answered(
    adapter: &Translator,
    bare: HookResponse,
    evaluated: bool,
    answer: impl Future<Output = Result<AdapterOutcome, AdapterExecutionError>>,
) -> Result<AdapterOutcome, AdapterExecutionError> {
    let error = match FenceCapture::cut(answer).await {
        Ok(Ok(outcome)) => return Ok(outcome),
        Ok(Err(error)) if FenceCapture::cutoff().is_none() => return Err(error),
        Ok(Err(
            // Each of these can end in a tool that runs unless the door answers unavailable.
            AdapterExecutionError::Failed { message }
            | AdapterExecutionError::InvalidRequest { message }
            | AdapterExecutionError::EvaluationTimedOut { message },
        )) => unavailable(message),
        Ok(Err(error)) => error,
        Err(_) => unavailable(NO_ANSWER),
    };
    tracing::warn!(
        target: "gobby.hooks",
        "a decided hook answers without its context, messages and receipt: {error}"
    );
    match adapter.render_answer(bare) {
        Ok(response) if encodes_denial(&response) => Ok(AdapterOutcome {
            response,
            evaluated,
            credential: None,
            hold: None,
            notice: None,
        }),
        _ => Err(error),
    }
}

/// Why an adapter could not read a hook's tool input. Neither the answer nor the log says more
/// than this class, because the failure itself can repeat the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UnreadableInput {
    /// The shell command never parses.
    Parse,
    /// The command's checkout could not be read now.
    Read,
    Other,
}

impl UnreadableInput {
    pub(super) fn of(error: &(dyn Error + 'static)) -> Self {
        match shell_error(error) {
            Some(ShellError::Parse(_)) => Self::Parse,
            Some(ShellError::Read(_)) => Self::Read,
            None => Self::Other,
        }
    }

    /// Denies the call, because no rule can judge it. A failed hook would let the tool run.
    pub(super) fn denial(self) -> HookResponse {
        let (class, reason) = match self {
            Self::Parse => (
                "parse",
                "Gobby cannot read this shell command, so the call was blocked. \
                 Use a simpler form or split it into separate commands.",
            ),
            Self::Read => (
                "read",
                "Gobby could not read the checkout of this shell command, so the call \
                 was blocked. Trying again may help.",
            ),
            Self::Other => (
                "other",
                "Gobby could not read this tool call, so it was blocked. Trying again may help.",
            ),
        };
        tracing::warn!(target: "gobby.hooks", class, "unreadable tool input denied");
        HookResponse {
            decision: HookDecision::Deny,
            reason: Some(reason.to_owned()),
            ..HookResponse::default()
        }
    }
}

/// The door's answer for a writer's typed refusal (hooks.py:730 and :863). A hook that decides on
/// a tool refuses it with the writer's own text: the database did answer. A store failure never
/// gets here, because the hook route only logs it.
pub(super) fn registration_error(refusal: &CheckoutRegistrationError) -> AdapterExecutionError {
    if refusal.is_runtime() {
        if FenceCapture::cutoff().is_some() {
            unavailable(refusal.to_string())
        } else {
            failed(refusal.to_string())
        }
    } else {
        AdapterExecutionError::InvalidRequest {
            message: refusal.to_string(),
        }
    }
}

pub(super) fn unavailable(message: impl Into<String>) -> AdapterExecutionError {
    AdapterExecutionError::Unavailable {
        message: message.into(),
    }
}

pub(super) fn failed(message: impl Into<String>) -> AdapterExecutionError {
    AdapterExecutionError::Failed {
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use gobby_workflows::normalize::ShellParseError;

    use super::*;

    #[test]
    fn an_unreadable_input_is_denied_with_a_fixed_text_for_its_class() {
        let parse = ShellError::Parse(ShellParseError::UnclosedQuoteOrEscape);
        assert_eq!(UnreadableInput::of(&parse), UnreadableInput::Parse);
        let other = io::Error::other("the input");
        assert_eq!(UnreadableInput::of(&other), UnreadableInput::Other);
        let denial = UnreadableInput::Other.denial();
        assert_eq!(denial.decision, HookDecision::Deny);
        assert_eq!(
            denial.reason.as_deref(),
            Some("Gobby could not read this tool call, so it was blocked. Trying again may help.")
        );
    }
}
