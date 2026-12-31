use std::path::Path;

use super::{Gdaemon, OperatorOutput};

pub(super) async fn install(home: &Path, count: usize) -> OperatorOutput {
    let daemon = match Gdaemon::find(&home.join("bin"), None) {
        Ok(daemon) => daemon,
        Err(error) => return OperatorOutput::from_error(error),
    };
    for _ in 0..count {
        match daemon.read(["srt-install"], &[]).await {
            Ok(reply) if reply.exit == 0 => {}
            Ok(reply) => {
                return OperatorOutput {
                    exit: reply.exit,
                    ..OperatorOutput::default()
                };
            }
            Err(error) => return OperatorOutput::from_error(error),
        }
    }
    OperatorOutput {
        stdout: "SRT runner component complete.\n".repeat(count),
        ..OperatorOutput::default()
    }
}
