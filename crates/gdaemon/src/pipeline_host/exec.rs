use gobby_pipelines::executor::{BoxFuture, CommandRunner, ExecOutcome, ExecRequest};

pub struct PipelineCommandRunner;

impl PipelineCommandRunner {
    pub fn new(_environment: Vec<(String, String)>) -> Self {
        Self
    }
}

impl CommandRunner for PipelineCommandRunner {
    fn run(&self, _request: ExecRequest) -> BoxFuture<'_, ExecOutcome> {
        Box::pin(async { ExecOutcome::TimedOut })
    }
}
