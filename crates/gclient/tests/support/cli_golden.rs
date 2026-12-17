//! Read REC-CLI cases from the workspace corpus.

use std::path::Path;

use anyhow::{ensure, Context, Result};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct CliGolden {
    pub invocation: CliInvocation,
    pub response: CliResponse,
}

#[derive(Deserialize)]
pub struct CliInvocation {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub stdin: Option<String>,
}

#[derive(Deserialize)]
pub struct CliResponse {
    pub exit: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CliGolden {
    pub fn load(name: &str) -> Result<Self> {
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')),
            "invalid CLI corpus case name"
        );
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/contracts/v3")
            .join(format!("{name}.json"));
        let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        serde_json::from_slice(&bytes).with_context(|| format!("decode {}", path.display()))
    }

    #[track_caller]
    pub fn assert_output(&self, exit: i32, stdout: &str, stderr: &str) {
        assert_eq!(exit, self.response.exit, "exit status");
        assert_eq!(stdout, self.response.stdout, "stdout");
        assert_eq!(stderr, self.response.stderr, "stderr");
    }
}
