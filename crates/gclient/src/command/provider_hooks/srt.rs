use super::{Gdaemon, OperatorContext, OperatorOutput};

pub(super) async fn install(context: &OperatorContext, count: usize) -> OperatorOutput {
    let daemon = match Gdaemon::find(&context.gobby_home.join("bin"), None) {
        Ok(daemon) => daemon.with_config_path(context.config_path.clone()),
        Err(error) => return OperatorOutput::from_error(error),
    };
    for _ in 0..count {
        match daemon.run(["srt-install"], &[]).await {
            Ok(0) => {}
            Ok(exit) => {
                return OperatorOutput {
                    exit,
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
