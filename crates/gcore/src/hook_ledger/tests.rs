use super::*;
use crate::test_log::capture;
use std::fs::File;

const LOCAL_MACHINE: &str = "local-machine";
const REMOTE_MACHINE: &str = "c628bfe8-3ed0-4c7b-9ba9-99ca221dbdc9";
const REMOTE_MACHINE_UPPER: &str = "C628BFE8-3ED0-4C7B-9BA9-99CA221DBDC9";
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

    async fn replay(&self, scope: Option<Uuid>, id: &str, now: OffsetDateTime) -> Option<Value> {
        self.ledger
            .terminal_response_for_machine(id, scope, Some(now))
            .await
            .unwrap()
    }
}

/// The hub's order: admission, then the claim, then the epoch.
async fn hub_session_start(
    ledger: &Ledger,
    hook: &str,
    envelope: Option<&str>,
    verified: Option<&str>,
    hub: Result<&str, &MachineIdError>,
    now: OffsetDateTime,
) -> Result<EpochScope, HookMachineMismatch> {
    let scope = EpochScope::admit(envelope, verified, hub)?;
    ledger.claim("synthetic-claim").await.unwrap();
    ledger
        .rotate_stop_epoch_for_hub(hook, scope, Some(now))
        .await;
    Ok(scope)
}

#[test]
fn prune_pass_bound() {
    assert_eq!(pass_bound(usize::MAX), 100_000);
    assert_eq!(pass_bound(2), 2);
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
        ledger.read_stop_epoch().await.unwrap(),
        ledger.read_stop_epoch_for_machine(remote).await.unwrap(),
        ledger.read_stop_epoch_for_machine(other).await.unwrap(),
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
        let actual = fixture.replay(scope, id, at(30)).await.is_some();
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
    let local = fixture.ledger.terminal_response("local", Some(at(30)));
    assert!(local.await.unwrap().is_some());

    fixture.write_epoch(None, at(20));
    fs::remove_file(fixture.epoch_path(remote)).unwrap();
    fixture.terminal("missing", "Stop", "block", at(19));
    let missing = fixture.replay(remote, "missing", at(30)).await;
    fs::create_dir(fixture.epoch_path(remote)).unwrap();
    fixture.terminal("unreadable", "Stop", "block", at(19));
    let unreadable = fixture.replay(remote, "unreadable", at(30)).await;
    let scoped_epoch = fixture.ledger.read_stop_epoch_for_machine(remote).await;
    assert!(missing.is_some() && unreadable.is_some() && scoped_epoch.unwrap().is_none());
}

// A plain test owns its runtime, so the log capture covers the thread the hub's log runs on.
#[test]
fn session_start_admission_and_epoch_write() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let unreadable = MachineIdError::Read(io::Error::other("denied"));
    let hub = Ok(LOCAL_MACHINE);
    let local = Some(LOCAL_MACHINE);
    let remote = Some(REMOTE_MACHINE);
    let upper = Some(REMOTE_MACHINE_UPPER);
    let other = Some(OTHER_MACHINE);
    let name = Some("remote-name");
    let admit_remote = Some(remote);
    let missing = Err(&MachineIdError::Missing);
    let start = "SessionStart";
    let mut failures = Vec::new();
    for (case, envelope, verified, hub, hook, expected_scope) in [
        ("local", local, None, hub, start, Some(None)),
        ("kebab hook", local, None, hub, "session-start", Some(None)),
        ("snake hook", local, None, hub, "session_start", Some(None)),
        ("keyed self", local, local, hub, start, Some(None)),
        ("remote canonical", upper, upper, hub, start, admit_remote),
        (
            "outer tool event",
            local,
            None,
            hub,
            "PreToolUse",
            Some(None),
        ),
        ("joined hook", local, None, hub, "sessionstart", Some(None)),
        ("upper hook", local, None, hub, "SESSION_START", Some(None)),
        (
            "doubled hook",
            local,
            None,
            hub,
            "session--start",
            Some(None),
        ),
        ("missing envelope machine", None, None, hub, start, None),
        ("empty envelope machine", Some(""), None, hub, start, None),
        ("empty identities", Some(""), Some(""), hub, start, None),
        ("empty verified machine", local, Some(""), hub, start, None),
        ("local mismatch", remote, None, hub, start, None),
        ("remote mismatch", remote, other, hub, start, None),
        ("remote key names hub", local, remote, hub, start, None),
        ("case mismatch", remote, upper, hub, start, None),
        ("missing hub identity", local, None, missing, start, None),
        ("keyed missing hub", remote, remote, missing, start, None),
        (
            "unreadable hub identity",
            remote,
            remote,
            Err(&unreadable),
            start,
            None,
        ),
        ("malformed remote identity", name, name, hub, start, None),
    ] {
        let fixture = Fixture::new();
        let result = runtime.block_on(hub_session_start(
            &fixture.ledger,
            hook,
            envelope,
            verified,
            hub,
            at(20),
        ));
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
            .filter(|_| ["SessionStart", "session-start", "session_start"].contains(&hook))
            .map(|scope| fixture.epoch_path(scope))
            .into_iter()
            .collect();
        let claimed = marker_path(&fixture.processed, "synthetic-claim").exists();
        if result.ok().map(EpochScope::machine) != scope
            || epochs != expected_epochs
            || claimed != scope.is_some()
        {
            failures.push(case);
        }
    }
    assert_eq!(HookMachineMismatch::CODE, "hook_machine_mismatch");

    let fixture = Fixture::new();
    fs::create_dir(fixture.epoch_path(None)).unwrap();
    let (failed_write, log) = capture(|| {
        runtime.block_on(hub_session_start(
            &fixture.ledger,
            start,
            local,
            None,
            hub,
            at(20),
        ))
    });
    assert!(
        failures.is_empty()
            && failed_write == Ok(EpochScope::Local)
            && log.iter().any(|record| record.message.contains("epoch")),
        "admission or write continuation mismatch: {failures:?}, {failed_write:?}, {log:?}"
    );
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
    let lookup = move |pid| (pid == live).then_some(50.0);
    let sweep = fixture
        .ledger
        .release_previous_process_for_hub_with(Some(at(20)), lookup)
        .await;
    let unreadable_sweep = unreadable_fixture
        .ledger
        .release_previous_process_for_hub_with(Some(at(20)), lookup)
        .await;
    let mismatches: Vec<_> = expected
        .into_iter()
        .filter(|(id, keep)| marker_path(&fixture.processed, id).exists() != *keep)
        .collect();
    assert!(
        sweep.is_ok() && unreadable_sweep.is_ok() && unreadable.exists() && mismatches.is_empty(),
        "hub sweep mismatch: {sweep:?}, {unreadable_sweep:?}, {mismatches:?}"
    );
}

#[tokio::test]
async fn hub_boot_observes_the_real_owner_process() {
    let fixture = Fixture::new();
    let pid = std::process::id();
    let started = process_start(pid).expect("this process has a start time");
    for (id, started) in [("live", started), ("reused", started - 60.0)] {
        fixture.write_marker(
            id,
            json!({
                "envelope_id": id, "status": "processing", "owner_pid": pid,
                "owner_create_time": started, "lease_expires_at": iso(at(19)).unwrap(),
            }),
        );
    }
    fixture
        .ledger
        .release_previous_process_for_hub(Some(at(20)))
        .await
        .unwrap();
    assert!(marker_path(&fixture.processed, "live").exists());
    assert!(!marker_path(&fixture.processed, "reused").exists());
}

#[tokio::test]
async fn legacy_node_sweep_keeps_current_pid() {
    let pid = std::process::id();
    let started = process_start(pid);
    // Without an observation the PID alone decides; with one the start time must match.
    for (observed, keeps_reused) in [(started, false), (None, true)] {
        let fixture = Fixture::new();
        for (id, owner, started) in [
            ("current", pid, started),
            ("reused", pid, Some(1.0)),
            ("different", pid + 1, started),
        ] {
            fixture.write_marker(
                id,
                json!({
                    "envelope_id": id, "status": "processing", "owner_pid": owner,
                    "owner_create_time": started, "lease_expires_at": iso(at(21)).unwrap(),
                }),
            );
        }
        fixture
            .ledger
            .release_previous_process_with(move |_| observed)
            .await
            .unwrap();
        let kept = ["current", "reused", "different"]
            .map(|id| marker_path(&fixture.processed, id).exists());
        assert_eq!(kept, [true, keeps_reused, false], "observed {observed:?}");
    }
}

#[tokio::test]
async fn epoch_pruning_preserves_stop_replay_boundary() {
    let fixture = Fixture::new();
    let scope = Some(Uuid::parse_str(REMOTE_MACHINE).unwrap());
    fixture.write_epoch(scope, at(0));
    let epoch = fixture.epoch_path(scope);
    File::options()
        .write(true)
        .open(&epoch)
        .unwrap()
        .set_modified(UNIX_EPOCH)
        .unwrap();
    fixture.terminal("before prune", "Stop", "block", at(0));
    fixture.terminal("after prune", "Stop", "block", at(0));
    let at_retention = at(PROCESSED_MARKER_RETENTION_SECONDS as i64 + 1);
    assert_eq!(
        fixture.replay(scope, "before prune", at_retention).await,
        None
    );
    fixture
        .ledger
        .prune(Some(at_retention), PROCESSED_MARKER_RETENTION_SECONDS, 8)
        .await
        .unwrap();
    assert!(!epoch.exists());
    assert_eq!(
        fixture.replay(scope, "after prune", at_retention).await,
        None
    );
}

#[tokio::test]
async fn scoped_epoch_publication_serializes_with_prune() {
    let fixture = Fixture::new();
    let scope = Some(Uuid::parse_str(REMOTE_MACHINE).unwrap());
    fixture.write_epoch(scope, at(0));
    let epoch = fixture.epoch_path(scope);
    File::options()
        .write(true)
        .open(&epoch)
        .unwrap()
        .set_modified(UNIX_EPOCH)
        .unwrap();

    let prune_lock = marker_lock(&epoch).unwrap();
    let rotation = at(PROCESSED_MARKER_RETENTION_SECONDS as i64 + 1);
    let ledger = fixture.ledger.clone();
    let mut publish = tokio::spawn(async move {
        ledger
            .bump_stop_epoch_for_machine(scope, Some(rotation))
            .await
    });
    let waited_for_lock = tokio::time::timeout(std::time::Duration::from_secs(2), &mut publish)
        .await
        .is_err();
    drop(prune_lock);
    assert!(waited_for_lock, "epoch publication bypassed the prune lock");

    let (published, pruned) = tokio::join!(
        publish,
        fixture
            .ledger
            .prune(Some(rotation), PROCESSED_MARKER_RETENTION_SECONDS, 8)
    );
    published.unwrap().unwrap();
    pruned.unwrap();
    assert_eq!(
        fixture
            .ledger
            .read_stop_epoch_for_machine(scope)
            .await
            .unwrap(),
        Some(rotation)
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
    for (raw, now, expected) in [
        ("2026-05-28T20:26:40.123456+00:00", 119, true),
        ("2026-05-28T20:26:40Z", 119, true),
        ("2026-05-28T20:26:40", 119, true),
        // 100 s old, inside the grace: only the native parser refuses the seconds-less form.
        ("2026-05-28T20:26", 60, false),
        ("2026-05-28T20:26:40Z", 120, false),
    ] {
        fs::write(&file, format!("{{\"envelope_id\": \"abc\", \"hook_type\": \"STOP\", \"status\": \"processed\", \"processed_at\": \"{raw}\", \"response\": {{\"decision\": \"DENY\"}}}}\n")).unwrap();
        assert_eq!(
            fixture.replay(None, "abc", at(now)).await.is_some(),
            expected,
            "{raw} at {now}"
        );
    }
}

/// Dropping a marker lock frees it even while a child still holds a copy of its description,
/// so a later claim is never kept out because this process was starting a child.
#[cfg(unix)]
#[test]
fn dropping_a_marker_lock_frees_it_while_a_child_holds_a_copy() -> anyhow::Result<()> {
    use crate::mid_spawn::{MidSpawnChild, lock_is_free};

    let directory = tempfile::tempdir()?;
    let marker = directory.path().join("x.json");
    let lock = marker_lock(&marker)?;
    let child = MidSpawnChild::start()?;
    drop(lock);
    let free = lock_is_free(&lock_path(&marker))?;
    child.finish()?;
    assert!(
        free,
        "the dropped marker lock stayed held through the child's copy"
    );
    Ok(())
}

const REFUSED_CODE: &str = "session_claimant_mismatch";

fn write_marker(fixture: &Fixture, id: &str, bytes: &[u8]) {
    fs::write(marker_path(&fixture.processed, id), bytes).unwrap();
}

/// RED 5070a G1 (FAIL: the stub writes nothing). The owner's refusal replaces its processing
/// marker with the refusal record, which `is_refused` then reads.
#[tokio::test]
async fn refuse_replaces_the_owners_processing_marker_with_its_refusal() {
    let fixture = Fixture::new();
    let token = fixture.ledger.claim("abc").await.unwrap().expect("a claim");

    assert!(
        fixture
            .ledger
            .refuse("abc", &token, REFUSED_CODE)
            .await
            .unwrap()
    );

    assert_eq!(
        fixture.ledger.marker("abc").await.unwrap(),
        Some(json!({
            "envelope_id": "abc",
            "status": "refused",
            "refused": REFUSED_CODE,
            "owner_token": token,
        }))
    );
    assert!(fixture.ledger.is_refused("abc").await.unwrap());
}

/// RED 5070a G2 (PASS, guard; 23402 P3). The refusal needs both a processing marker and its
/// owner's token, checked in the same locked mutation: any other marker is left as it was.
#[tokio::test]
async fn refuse_needs_a_processing_marker_and_its_owners_token() {
    let fixture = Fixture::new();
    assert!(
        !fixture
            .ledger
            .refuse("absent", "t", REFUSED_CODE)
            .await
            .unwrap()
    );
    assert_eq!(fixture.ledger.marker("absent").await.unwrap(), None);

    let token = fixture.ledger.claim("abc").await.unwrap().expect("a claim");
    let claimed = fixture.ledger.marker("abc").await.unwrap();
    assert!(
        !fixture
            .ledger
            .refuse("abc", "another", REFUSED_CODE)
            .await
            .unwrap()
    );
    assert_eq!(fixture.ledger.marker("abc").await.unwrap(), claimed);

    let processed = json!({"envelope_id": "done", "status": "processed", "owner_token": token});
    write_marker(&fixture, "done", processed.to_string().as_bytes());
    assert!(
        !fixture
            .ledger
            .refuse("done", &token, REFUSED_CODE)
            .await
            .unwrap()
    );
    assert_eq!(
        fixture.ledger.marker("done").await.unwrap(),
        Some(processed)
    );
}

/// RED 5070a G3 (FAIL: the stub answers false). Any refused record is refused, whatever its
/// `refused` field holds, so a malformed record stops its envelope too.
#[tokio::test]
async fn is_refused_answers_every_refused_record() {
    let fixture = Fixture::new();
    for refused in [
        json!(REFUSED_CODE),
        Value::Null,
        json!(42),
        json!([REFUSED_CODE]),
        json!(""),
    ] {
        let record = json!({"envelope_id": "abc", "status": "refused", "refused": refused});
        write_marker(&fixture, "abc", record.to_string().as_bytes());
        assert!(fixture.ledger.is_refused("abc").await.unwrap(), "{refused}");
    }
}

/// RED 5070a G4 (PASS, guard; 23402 P2 (a)). Only a refused status is a refusal: no marker, a
/// live claim, a processed record, a blank marker and non-JSON bytes are not. Non-JSON keeps
/// `read_marker`'s one meaning, processed.
#[tokio::test]
async fn is_refused_reads_only_a_refused_status() {
    let fixture = Fixture::new();
    assert!(!fixture.ledger.is_refused("absent").await.unwrap());
    fixture
        .ledger
        .claim("claimed")
        .await
        .unwrap()
        .expect("a claim");
    assert!(!fixture.ledger.is_refused("claimed").await.unwrap());
    for (id, bytes) in [
        (
            "processed",
            &br#"{"envelope_id":"processed","status":"processed"}"#[..],
        ),
        ("blank", b"\n"),
        ("garbled", b"{not json"),
    ] {
        write_marker(&fixture, id, bytes);
        assert!(!fixture.ledger.is_refused(id).await.unwrap(), "{id}");
    }
    assert!(fixture.ledger.is_processed("garbled").await.unwrap());
}
