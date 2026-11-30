use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

const READ_MARKERS: &str = r#"
import json
import sys
from pathlib import Path
from gobby.shutdown_intent import read_active_shutdown_intent, read_shutdown_source_record

def marker(record):
    if record is None:
        return None
    details = (record.raw or {}).get('details', {})
    sender_pid_valid = isinstance(record.sender_pid, int) and record.sender_pid > 0
    return [record.source, record.intent.value, record.drain_terminals, details.get('restart_scope'),
            record.stale, sender_pid_valid]

home = Path(sys.argv[1])
print(json.dumps([marker(read_active_shutdown_intent(home=home)),
                  marker(read_shutdown_source_record(home=home, max_age_seconds=120.0))]))
"#;

pub(crate) async fn marker_values(home: &Path) -> Value {
    let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.venv/bin/python");
    let mut command = tokio::process::Command::new(bin);
    command
        .args(["-c", READ_MARKERS])
        .arg(home)
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .expect("Python marker helper timed out")
        .expect("run Python marker helper");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

pub(crate) fn marker_pair(
    source: &str,
    intent: &str,
    terminals: bool,
    scope: Option<&str>,
) -> Value {
    let record = json!([source, intent, terminals, scope, false, true]);
    json!([record, record])
}
