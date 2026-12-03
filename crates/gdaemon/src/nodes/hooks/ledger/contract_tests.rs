use super::*;
use std::sync::{Arc, Mutex};

const LOCAL_MACHINE: &str = "local-machine";
const REMOTE_MACHINE: &str = "c628bfe8-3ed0-4c7b-9ba9-99ca221dbdc9";
const OTHER_MACHINE: &str = "b37ae53c-79e6-48f2-a810-81d6f7d58948";

fn at(seconds: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_780_000_000 + seconds).unwrap()
}

struct Fixture {
    _home: tempfile::TempDir,
    ledger: Ledger,
    processed: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(home.path().to_owned());
        let processed = home.path().join("processed");
        fs::create_dir(&processed).unwrap();
        Self {
            _home: home,
            ledger,
            processed,
        }
    }

    fn epoch_path(&self, scope: Option<Uuid>) -> PathBuf {
        match scope {
            Some(machine) => self.processed.join(format!(".stop_replay_epoch.{machine}")),
            None => self.processed.join(".stop_replay_epoch"),
        }
    }

    fn write_epoch(&self, scope: Option<Uuid>, now: OffsetDateTime) {
        fs::write(self.epoch_path(scope), format!("{}\n", iso(now).unwrap())).unwrap();
    }

    fn write_marker(&self, id: &str, record: Value) {
        fs::write(marker_path(&self.processed, id), encode(&record).unwrap()).unwrap();
    }

    fn terminal(&self, id: &str, hook: &str, decision: &str, processed: OffsetDateTime) {
        self.write_marker(
            id,
            json!({
                "envelope_id": id,
                "hook_type": hook,
                "status": "processed",
                "processed_at": iso(processed).unwrap(),
                "response": {"decision": decision},
            }),
        );
    }
}

// The red façade delegates to the pre-port ledger. The green API replaces it.
async fn read_epoch_for_machine(ledger: &Ledger, _scope: Option<Uuid>) -> Option<OffsetDateTime> {
    ledger.read_stop_epoch().await.unwrap()
}

async fn replay(
    ledger: &Ledger,
    _scope: Option<Uuid>,
    id: &str,
    now: OffsetDateTime,
) -> Option<Value> {
    ledger.terminal_response(id, Some(now)).await.unwrap()
}

async fn hub_session_start(
    ledger: &Ledger,
    hook: &str,
    envelope: Option<&str>,
    _verified: Option<&str>,
    hub: Result<&str, &str>,
    now: OffsetDateTime,
) -> io::Result<Option<Uuid>> {
    let scope = envelope
        .filter(|machine| Some(*machine) != hub.ok())
        .and_then(|machine| Uuid::parse_str(machine).ok());
    let _ = ledger.claim("synthetic-claim").await?;
    if hook == "SessionStart" {
        ledger.bump_stop_epoch(Some(now)).await?;
    }
    Ok(scope)
}

async fn hub_boot(
    ledger: &Ledger,
    _now: OffsetDateTime,
    _lookup: impl Fn(u32) -> Option<f64>,
) -> io::Result<()> {
    ledger.release_previous_process().await
}

#[tokio::test]
async fn stop_epoch_is_per_machine() {
    let fixture = Fixture::new();
    let ledger = &fixture.ledger;
    let remote = Some(Uuid::parse_str(REMOTE_MACHINE).unwrap());
    let other = Some(Uuid::parse_str(OTHER_MACHINE).unwrap());
    fixture.write_epoch(None, at(0));
    hub_session_start(
        ledger,
        "SessionStart",
        Some(REMOTE_MACHINE),
        Some(REMOTE_MACHINE),
        Ok(LOCAL_MACHINE),
        at(20),
    )
    .await
    .unwrap();

    let epochs = (
        read_epoch_for_machine(ledger, None).await,
        read_epoch_for_machine(ledger, remote).await,
        read_epoch_for_machine(ledger, other).await,
    );

    let cases = [
        ("past", remote, "STOP", "DENY", 19, false),
        ("boundary", remote, "STOP", "DENY", 20, true),
        ("later", remote, "Stop", "block", 21, true),
        ("future", remote, "Stop", "block", 31, false),
        ("local", None, "Stop", "block", 19, true),
        ("other", other, "Stop", "block", 19, true),
        ("allow", remote, "Stop", "allow", 19, true),
        ("tool", remote, "PreToolUse", "block", 19, true),
    ];
    for (id, _, hook, decision, done, _) in cases {
        fixture.terminal(id, hook, decision, at(done));
    }
    let mut outcomes = Vec::new();
    for (id, scope, _, _, _, expected) in cases {
        let actual = replay(ledger, scope, id, at(30)).await.is_some();
        let preserved = marker_path(&fixture.processed, id).is_file();
        if (actual, preserved) != (expected, expected) {
            outcomes.push((id, expected, actual, preserved));
        }
    }
    assert!(
        epochs == (Some(at(0)), Some(at(20)), None) && outcomes.is_empty(),
        "epoch scope and replay mismatch: {epochs:?}, {outcomes:?}"
    );
}

#[tokio::test]
async fn absent_epochs_do_not_cross_scope() {
    let fixture = Fixture::new();
    let remote = Some(Uuid::parse_str(REMOTE_MACHINE).unwrap());
    fixture.write_epoch(remote, at(20));
    fixture.terminal("local", "Stop", "block", at(19));
    assert!(
        replay(&fixture.ledger, None, "local", at(30))
            .await
            .is_some()
    );

    fixture.write_epoch(None, at(20));
    fs::remove_file(fixture.epoch_path(remote)).unwrap();
    fixture.terminal("missing", "Stop", "block", at(19));
    let missing = replay(&fixture.ledger, remote, "missing", at(30)).await;
    fs::create_dir(fixture.epoch_path(remote)).unwrap();
    fixture.terminal("unreadable", "Stop", "block", at(19));
    let unreadable = replay(&fixture.ledger, remote, "unreadable", at(30)).await;
    let scoped_epoch = read_epoch_for_machine(&fixture.ledger, remote).await;
    assert!(missing.is_some() && unreadable.is_some() && scoped_epoch.is_none());
}

#[tokio::test]
async fn session_start_admission_and_epoch_write() {
    let mut failures = Vec::new();
    for (name, envelope, verified, hub, hook, expected_scope) in [
        (
            "local",
            Some(LOCAL_MACHINE),
            None,
            Ok(LOCAL_MACHINE),
            "SessionStart",
            Some(None),
        ),
        (
            "keyed self",
            Some(LOCAL_MACHINE),
            Some(LOCAL_MACHINE),
            Ok(LOCAL_MACHINE),
            "SessionStart",
            Some(None),
        ),
        (
            "remote canonical",
            Some("C628BFE8-3ED0-4C7B-9BA9-99CA221DBDC9"),
            Some("C628BFE8-3ED0-4C7B-9BA9-99CA221DBDC9"),
            Ok(LOCAL_MACHINE),
            "SessionStart",
            Some(Some(REMOTE_MACHINE)),
        ),
        (
            "outer tool event",
            Some(LOCAL_MACHINE),
            None,
            Ok(LOCAL_MACHINE),
            "PreToolUse",
            Some(None),
        ),
        (
            "missing envelope machine",
            None,
            None,
            Ok(LOCAL_MACHINE),
            "SessionStart",
            None,
        ),
        (
            "local mismatch",
            Some(REMOTE_MACHINE),
            None,
            Ok(LOCAL_MACHINE),
            "SessionStart",
            None,
        ),
        (
            "remote mismatch",
            Some(REMOTE_MACHINE),
            Some(OTHER_MACHINE),
            Ok(LOCAL_MACHINE),
            "SessionStart",
            None,
        ),
        (
            "missing hub identity",
            Some(LOCAL_MACHINE),
            None,
            Err("missing"),
            "SessionStart",
            None,
        ),
        (
            "unreadable hub identity",
            Some(REMOTE_MACHINE),
            Some(REMOTE_MACHINE),
            Err("unreadable"),
            "SessionStart",
            None,
        ),
        (
            "malformed remote identity",
            Some("remote-name"),
            Some("remote-name"),
            Ok(LOCAL_MACHINE),
            "SessionStart",
            None,
        ),
    ] {
        let fixture = Fixture::new();
        let result =
            hub_session_start(&fixture.ledger, hook, envelope, verified, hub, at(20)).await;
        let scope = expected_scope.map(|scope| scope.map(|scope| Uuid::parse_str(scope).unwrap()));
        let epochs: Vec<_> = fs::read_dir(&fixture.processed)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".stop_replay_epoch")
            })
            .collect();
        let expected_epochs: Vec<_> = scope
            .filter(|_| hook == "SessionStart")
            .map(|scope| fixture.epoch_path(scope))
            .into_iter()
            .collect();
        let claimed = marker_path(&fixture.processed, "synthetic-claim").exists();
        if result.ok() != scope || epochs != expected_epochs || claimed != scope.is_some() {
            failures.push(name);
        }
    }

    let fixture = Fixture::new();
    fs::create_dir(fixture.epoch_path(None)).unwrap();
    let output = CapturedLog::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer({
            let output = output.clone();
            move || output.clone()
        })
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let failed_write = hub_session_start(
        &fixture.ledger,
        "SessionStart",
        Some(LOCAL_MACHINE),
        None,
        Ok(LOCAL_MACHINE),
        at(20),
    )
    .await;
    let log = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    assert!(
        failures.is_empty() && failed_write.is_ok() && log.contains("epoch"),
        "admission or write continuation mismatch: {failures:?}, {failed_write:?}, {log:?}"
    );
}

#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn hub_boot_preserves_live_or_unexpired_claims() {
    let fixture = Fixture::new();
    let live = std::process::id() + 1;
    let unknown = live + 1;
    let mut expected = Vec::new();
    for (id, pid, started, expires, claimed, keep) in [
        ("live", live, 50, Some(19), 0, true),
        ("unexpired", unknown, 50, Some(21), 0, true),
        ("dead", unknown, 50, Some(20), 0, false),
        ("reused", live, 49, Some(19), 0, false),
        ("legacy lease", unknown, 50, None, 0, true),
        ("legacy future", unknown, 50, None, 21, false),
        ("legacy expired", unknown, 50, None, -100, false),
    ] {
        let mut marker = json!({
            "envelope_id": id, "status": "processing", "owner_pid": pid,
            "owner_create_time": started, "claimed_at": iso(at(claimed)).unwrap(),
        });
        if let Some(expiry) = expires {
            marker["lease_expires_at"] = json!(iso(at(expiry)).unwrap());
        }
        fixture.write_marker(id, marker);
        expected.push((id, keep));
    }
    let unreadable_fixture = Fixture::new();
    let unreadable = marker_path(&unreadable_fixture.processed, "unreadable");
    fs::write(&unreadable, [0xff]).unwrap();
    let lookup = |pid| (pid == live).then_some(50.0);
    let sweep = hub_boot(&fixture.ledger, at(20), lookup).await;
    let unreadable_sweep = hub_boot(&unreadable_fixture.ledger, at(20), lookup).await;
    let mismatches: Vec<_> = expected
        .into_iter()
        .filter(|(id, keep)| marker_path(&fixture.processed, id).exists() != *keep)
        .collect();
    assert!(
        sweep.is_ok() && unreadable_sweep.is_ok() && unreadable.exists() && mismatches.is_empty(),
        "hub sweep mismatch: {sweep:?}, {unreadable_sweep:?}, {mismatches:?}"
    );
}

// The legacy API observes the host directly. The shared ledger can inject an
// unavailable process observation to exercise this fallback on every host.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn legacy_node_sweep_keeps_current_pid() {
    let fixture = Fixture::new();
    let pid = std::process::id();
    let observed = process_start(pid);
    for (id, owner) in [("current", pid), ("different", pid + 1)] {
        fixture.write_marker(
            id,
            json!({
                "envelope_id": id, "status": "processing", "owner_pid": owner,
                "owner_create_time": observed, "lease_expires_at": iso(at(21)).unwrap(),
            }),
        );
    }
    fixture.ledger.release_previous_process().await.unwrap();
    assert!(marker_path(&fixture.processed, "current").exists());
    assert!(!marker_path(&fixture.processed, "different").exists());
}

#[tokio::test]
async fn epoch_pruning_preserves_stop_replay_boundary() {
    let fixture = Fixture::new();
    let scope = Some(Uuid::parse_str(REMOTE_MACHINE).unwrap());
    fixture.write_epoch(scope, at(0));
    let epoch = fixture.epoch_path(scope);
    File::open(&epoch)
        .unwrap()
        .set_modified(UNIX_EPOCH)
        .unwrap();
    fixture.terminal("before prune", "Stop", "block", at(0));
    fixture.terminal("after prune", "Stop", "block", at(0));
    let at_retention = at(PROCESSED_MARKER_RETENTION_SECONDS as i64 + 1);
    assert_eq!(
        replay(&fixture.ledger, scope, "before prune", at_retention).await,
        None
    );
    fixture
        .ledger
        .prune(Some(at_retention), PROCESSED_MARKER_RETENTION_SECONDS, 8)
        .await
        .unwrap();
    assert!(!epoch.exists());
    assert_eq!(
        replay(&fixture.ledger, scope, "after prune", at_retention).await,
        None
    );
}

#[tokio::test]
async fn python_marker_codec_and_grace_are_preserved() {
    let fixture = Fixture::new();
    let file = fixture
        .processed
        .join("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad.json");
    assert_eq!(file, marker_path(&fixture.processed, "abc"));
    assert_eq!(lock_path(&file), fixture.processed.join(".locks/.67.lock"));
    let done = iso(at(0)).unwrap();
    let naive = done.trim_end_matches('Z').trim_end_matches("+00:00");
    for (raw, now, expected) in [
        (done.as_str(), 119, true),
        (naive, 119, true),
        (&naive[..16], 119, false),
        (done.as_str(), 120, false),
    ] {
        fs::write(&file, format!("{{\"envelope_id\": \"abc\", \"hook_type\": \"STOP\", \"status\": \"processed\", \"processed_at\": \"{raw}\", \"response\": {{\"decision\": \"DENY\"}}}}\n")).unwrap();
        assert_eq!(
            replay(&fixture.ledger, None, "abc", at(now))
                .await
                .is_some(),
            expected,
            "{raw} at {now}"
        );
    }
}
