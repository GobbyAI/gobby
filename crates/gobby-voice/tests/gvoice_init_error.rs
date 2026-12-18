#![cfg(feature = "local-tts")]

use std::fs;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use tempfile::TempDir;
use tokio::process::Command;
use tokio::time::timeout;

const SENTINEL: &str = "gvoice-privacy-sentinel-5f1c";
const CONFIG_DIAGNOSTIC: &str =
    "local speech engine initialization failed: stage=config file=config.json\n";
const EXIT_LIMIT: Duration = Duration::from_secs(60);

fn model_dir(config: Option<&str>) -> TempDir {
    let dir = tempfile::Builder::new().prefix(SENTINEL).tempdir().unwrap();
    if let Some(body) = config {
        fs::write(dir.path().join("config.json"), body).unwrap();
    }
    fs::write(dir.path().join("reference.txt"), SENTINEL).unwrap();
    dir
}

fn sentinel_config() -> String {
    format!("{{\"note\":\"{SENTINEL}\"}}")
}

async fn run_wav(dir: &Path) -> Output {
    timeout(
        EXIT_LIMIT,
        Command::new(env!("CARGO_BIN_EXE_gvoice"))
            .kill_on_drop(true)
            .args(["tts", "--device", "cpu", "--say", SENTINEL, "--wav"])
            .arg(dir.join("speech.wav"))
            .arg("--model-dir")
            .arg(dir)
            .arg("--reference-wav")
            .arg(dir.join("reference.wav"))
            .arg("--reference-transcript-file")
            .arg(dir.join("reference.txt"))
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .expect("gvoice WAV start did not exit")
    .unwrap()
}

#[tokio::test]
async fn wav_start_with_wrong_config_digest_reports_safe_stage() {
    let dir = model_dir(Some(&sentinel_config()));
    let output = run_wav(dir.path()).await;
    assert!(!output.status.success());
    assert!(!dir.path().join("speech.wav").exists());
    assert!(output.stdout.is_empty());
    assert_eq!(String::from_utf8_lossy(&output.stderr), CONFIG_DIAGNOSTIC);
}

#[tokio::test]
async fn wav_start_with_missing_config_reports_safe_stage() {
    let dir = model_dir(None);
    let output = run_wav(dir.path()).await;
    assert!(!output.status.success());
    assert!(!dir.path().join("speech.wav").exists());
    assert!(output.stdout.is_empty());
    assert_eq!(String::from_utf8_lossy(&output.stderr), CONFIG_DIAGNOSTIC);
}

#[tokio::test]
async fn wire_start_with_wrong_config_digest_reports_safe_stage_without_ready() {
    let dir = model_dir(Some(&sentinel_config()));
    let mut child = Command::new(env!("CARGO_BIN_EXE_gvoice"))
        .kill_on_drop(true)
        .args(["tts", "--wire", "--device", "cpu", "--model-dir"])
        .arg(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Hold stdin open so the process must fail on initialization, not on EOF.
    let input = child.stdin.take().unwrap();
    let output = timeout(EXIT_LIMIT, child.wait_with_output())
        .await
        .expect("gvoice wire start did not exit")
        .unwrap();
    drop(input);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(String::from_utf8_lossy(&output.stderr), CONFIG_DIAGNOSTIC);
}
