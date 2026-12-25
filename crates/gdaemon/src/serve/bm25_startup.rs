//! Startup verification for the hub's code-index BM25 indexes.

use std::time::Duration;

use gobby_core::write_fence::WriteFence;
use gobby_obs::status::CodeIndexVerification;
use serde_json::Value;
use tokio::task::JoinHandle;

#[derive(Default)]
struct StartupRepair;

impl StartupRepair {
    fn launch(&self, _url: String, _timeout: Duration, _fence: WriteFence) -> JoinHandle<()> {
        tokio::spawn(async {})
    }
}

impl CodeIndexVerification for StartupRepair {
    fn verification(&self) -> Option<Value> {
        None
    }
}

#[tokio::test]
async fn failed_repair_publishes_unhealthy_verification() -> anyhow::Result<()> {
    let repair = StartupRepair;
    assert!(repair.verification().is_none());

    repair
        .launch(
            "postgresql://127.0.0.1:1/unused?connect_timeout=1".to_owned(),
            Duration::from_secs(1),
            WriteFence::new("bm25-startup-test", 1),
        )
        .await?;

    let observation = repair.verification().expect("BM25 startup verification");
    assert_eq!(observation["healthy"], false);
    let recorded_at = observation["verified_at"]
        .as_str()
        .expect("verification time");
    chrono::DateTime::parse_from_rfc3339(recorded_at)?;
    Ok(())
}
