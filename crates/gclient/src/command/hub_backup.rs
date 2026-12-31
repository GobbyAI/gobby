//! Client orchestration for the admitted hub-backup one-shot.

use super::{operator::OperatorOutput, operator_dispatch::OperatorContext};

#[cfg(unix)]
mod host;
#[cfg(all(test, unix))]
mod tests;
#[cfg(unix)]
mod workflow;

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    #[cfg(unix)]
    {
        workflow::execute(arguments, context, &host::LiveHost::new(context)).await
    }
    #[cfg(not(unix))]
    {
        let _ = (arguments, context);
        OperatorOutput {
            exit: 1,
            stderr: "Error: Native hub backup is unavailable on this platform\n".into(),
            ..OperatorOutput::default()
        }
    }
}
