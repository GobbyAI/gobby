//! The read-side terminal snapshot keeps the host truncation bit.

use gobby_agents::capture::CapturedOutput;
use gobby_terminals::repository::Terminal;
use uuid::Uuid;

use super::TerminalRuntime;

impl TerminalRuntime {
    pub(in crate::agent_tools) async fn read_tail(
        &self,
        run: Uuid,
        terminal: &Terminal,
        lines: usize,
    ) -> Result<Option<CapturedOutput>, ()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(runtime) = &self.runtime {
            use gobby_agents::capture::Held;

            return match runtime
                .terminal(run, terminal.id)
                .capture_tail(terminal, lines)
                .await
            {
                Ok(Held::Attempt(output)) => Ok(output),
                Ok(Held::OtherAttempt) => Ok(None),
                Err(_) => Err(()),
            };
        }
        let _ = (run, terminal, lines);
        Err(())
    }
}
