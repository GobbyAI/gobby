use std::process::Command;

use anyhow::{Result, ensure};
use serde_json::Value;

use crate::support::SESSION;

pub fn run(database_url: &str, source: &str, argument: &Value) -> Result<Value> {
    let output = Command::new("uv")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .env("DATABASE_URL", database_url)
        .env("GOBBY_TEST_PROTECT", "1")
        .env("SES2_FIXTURE_SESSION", SESSION.to_string())
        .args(["run", "--no-sync", "python", "-c", source])
        .arg(serde_json::to_string(argument)?)
        .output()?;
    ensure!(
        output.status.success(),
        "Python handoff fixture exited with {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}
