use super::Caller;
use crate::logging;
use crate::nodes::agents::sandbox::runtime;

pub(super) fn run(caller: Caller) -> i32 {
    if caller.agent_token_present() {
        logging::raw_stderr("Error: SRT installation requires a local operator.");
        return 1;
    }
    match install() {
        Ok(()) => 0,
        Err(error) => {
            logging::raw_stderr(&format!("Error: SRT installation failed: {error}"));
            1
        }
    }
}

fn install() -> anyhow::Result<()> {
    let home = gobby_core::gobby_home()?;
    #[cfg(unix)]
    runtime::install_srt(&home)?;
    #[cfg(not(unix))]
    runtime::verify_srt_installation(&home)?;
    Ok(())
}
