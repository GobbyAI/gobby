use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::process::Command;

use super::output;

#[tokio::test]
async fn workspace_probe_refuses_excess_stdout() -> Result<()> {
    let mut small = Command::new("/usr/bin/head");
    small.args(["-c", "16", "/dev/zero"]);
    let output_sample = output(small, 5).await?;
    assert!(output_sample.status.success());
    assert_eq!(output_sample.stdout, [0; 16]);
    let mut child = Command::new("/usr/bin/head");
    child.args(["-c", "8388608", "/dev/zero"]);
    let result = output(child, 5).await;
    assert!(
        result.is_err(),
        "probe collected {} bytes",
        result.unwrap().stdout.len()
    );
    Ok(())
}

#[tokio::test]
async fn workspace_probe_refuses_excess_stderr() -> Result<()> {
    let mut small = Command::new("/bin/sh");
    small.args(["-c", "exec /usr/bin/head -c 16 /dev/zero >&2"]);
    let output_sample = output(small, 5).await?;
    assert!(output_sample.status.success());
    assert_eq!(output_sample.stderr, [0; 16]);
    let mut child = Command::new("/bin/sh");
    child.args(["-c", "exec /usr/bin/head -c 8388608 /dev/zero >&2"]);
    let result = output(child, 5).await;
    assert!(
        result.is_err(),
        "probe collected {} bytes",
        result.unwrap().stderr.len()
    );
    Ok(())
}

#[tokio::test]
async fn workspace_probe_times_out_before_a_silent_child_finishes() -> Result<()> {
    let mut child = Command::new("/bin/sleep");
    child.arg("30");
    let start = Instant::now();
    let error = output(child, 1)
        .await
        .expect_err("silent probe must time out");
    assert!(
        error
            .downcast_ref::<tokio::time::error::Elapsed>()
            .is_some(),
        "{error}"
    );
    assert!(start.elapsed() < Duration::from_secs(10));
    Ok(())
}
