//! Memory activation readiness (memory-family 8.2.3): a compare window establishes the memory
//! family's readiness only with an ordinary passed case, no failing or unwaived skipped case,
//! no unknown or stale waiver citation, and a waived case for every memory inventory entry.
//! The inventory is the embedded manifest's `memory.*` entries, the one source of truth that
//! `tests/contracts/test_memory_corpus.py` holds equal to the recorded waiver baselines.

use gobby_daemon::front_door::compare::{
    CompareLog, Outcome, Record, Report, Unready, WaiverRef, log_path, report,
};
use gobby_daemon::front_door::waivers::WaiverManifest;

const FAMILY: &str = "memory";
/// The recorded memory waiver baselines (`WAIVER_BASELINES` in
/// `tests/contracts/memory_waivers.py`); the plan's other eight inventory rows cannot record.
const RECORDED_WAIVERS: usize = 56;

fn manifest() -> WaiverManifest {
    WaiverManifest::embedded().expect("the embedded waiver manifest parses")
}

fn case(ts: i64, family: &str, outcome: Outcome) -> Record {
    Record {
        ts,
        family: family.to_owned(),
        method: "GET".to_owned(),
        path: "/api/memories".to_owned(),
        outcome,
        native_status: Some(200),
        proxied_status: Some(200),
        detail: None,
        waiver: None,
        ledger_key: None,
    }
}

/// A route template with each `{name}` segment filled, so the path is one the template covers.
fn concrete(template: &str) -> String {
    template
        .split('/')
        .map(|segment| {
            if segment.starts_with('{') && segment.ends_with('}') {
                "x1"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// A waived memory case on the waiver's own surface, citing its manifest decision.
fn waived(ts: i64, manifest: &WaiverManifest, id: &str) -> Record {
    let entry = manifest
        .get(id)
        .expect("an inventory waiver is in the manifest");
    let mut record = case(ts, FAMILY, Outcome::Waived);
    match entry.surface.strip_prefix("HTTP ") {
        Some(rest) => {
            let (method, template) = rest.split_once(' ').expect("an HTTP surface");
            record.method = method.to_owned();
            record.path = concrete(template);
        }
        None => {
            record.method = "POST".to_owned();
            record.path = "/mcp".to_owned();
            record.ledger_key = Some(entry.surface.clone());
        }
    }
    record.waiver = Some(WaiverRef {
        id: id.to_owned(),
        decision: entry.decision.clone(),
    });
    record
}

fn window(records: &[Record]) -> anyhow::Result<Report> {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    for record in records {
        log.append(record);
    }
    report(&log_path(home.path()), None, &manifest())
}

/// One passed case and a waived case for every memory inventory entry.
fn covered(manifest: &WaiverManifest) -> Vec<Record> {
    let mut records = vec![case(1, FAMILY, Outcome::Match)];
    for (index, id) in manifest.family_inventory(FAMILY).enumerate() {
        records.push(waived(10 + index as i64, manifest, id));
    }
    records
}

#[test]
fn waiver_readiness_gates_memory_activation() {
    let manifest = manifest();
    let inventory: Vec<&str> = manifest.family_inventory(FAMILY).collect();
    assert_eq!(
        inventory.len(),
        RECORDED_WAIVERS,
        "the manifest carries every recorded memory waiver"
    );
    assert!(inventory.iter().all(|id| id.starts_with("memory.")));

    // An ordinary passed case and every inventory entry waived: ready.
    let ready = window(&covered(&manifest)).expect("a covered window");
    assert_eq!(ready.family_readiness(FAMILY, &manifest), Ok(()));

    // Zero passed: every entry waived and nothing matched.
    let waived_only: Vec<Record> = covered(&manifest).into_iter().skip(1).collect();
    let zero_passed = window(&waived_only).expect("a waived-only window");
    assert_eq!(
        zero_passed.family_readiness(FAMILY, &manifest),
        Err(Unready::NoPassedCase)
    );

    // All skipped.
    let all_skipped = window(&[
        case(1, FAMILY, Outcome::Skipped),
        case(2, FAMILY, Outcome::Skipped),
    ])
    .expect("a skipped window");
    assert_eq!(
        all_skipped.family_readiness(FAMILY, &manifest),
        Err(Unready::Failing(Outcome::Skipped))
    );

    // An unwaived skipped case beside a fully covered window.
    let mut skipped = covered(&manifest);
    skipped.push(case(500, FAMILY, Outcome::Skipped));
    let unwaived_skipped = window(&skipped).expect("a window with a skipped case");
    assert_eq!(
        unwaived_skipped.family_readiness(FAMILY, &manifest),
        Err(Unready::Failing(Outcome::Skipped))
    );

    // An inventory entry with no waived case.
    let mut partial = covered(&manifest);
    let dropped = partial.pop().expect("a waived case");
    let missing = dropped.waiver.expect("its waiver").id;
    let uncovered = window(&partial).expect("a partial window");
    assert_eq!(
        uncovered.family_readiness(FAMILY, &manifest),
        Err(Unready::Uncovered(missing))
    );

    // An unknown waiver citation refuses the window.
    let first = inventory[0];
    let mut unknown = waived(2, &manifest, first);
    unknown.waiver = Some(WaiverRef {
        id: "memory.http-list.unknown-behaviour".to_owned(),
        decision: ".gobby/plans/memory-family.md#1.1".to_owned(),
    });
    let error = window(&[case(1, FAMILY, Outcome::Match), unknown]).expect_err("an unknown waiver");
    assert!(
        error.to_string().contains("is not in the manifest"),
        "{error}"
    );

    // A stale citation: the manifest records another decision.
    let mut stale_decision = waived(2, &manifest, first);
    if let Some(waiver) = stale_decision.waiver.as_mut() {
        waiver.decision = "#1".to_owned();
    }
    let error =
        window(&[case(1, FAMILY, Outcome::Match), stale_decision]).expect_err("a stale decision");
    assert!(
        error.to_string().contains("but the manifest records"),
        "{error}"
    );

    // A stale citation: the case is not the waiver's surface.
    let mut stale_surface = waived(2, &manifest, "memory.http-list.internal-error-redaction");
    stale_surface.path = "/api/memories/stats/extra".to_owned();
    let error =
        window(&[case(1, FAMILY, Outcome::Match), stale_surface]).expect_err("a stale surface");
    assert!(error.to_string().contains("is not waiver"), "{error}");

    // Readiness is scoped: another family's diff neither blocks memory nor is excused globally.
    let mut mixed = covered(&manifest);
    mixed.push(case(600, "tasks", Outcome::Diff));
    let scoped = window(&mixed).expect("a mixed window");
    assert_eq!(scoped.family_readiness(FAMILY, &manifest), Ok(()));
    assert!(
        !scoped.passes(),
        "the global verdict still counts every family"
    );
}

#[test]
fn failing_outcomes_and_unstable_cases_decide_readiness() {
    let manifest = manifest();
    for failing in [Outcome::Diff, Outcome::NativeError, Outcome::Mismatch] {
        let mut records = covered(&manifest);
        records.push(case(500, FAMILY, failing));
        let failed = window(&records).expect("a window with a failing case");
        assert_eq!(
            failed.family_readiness(FAMILY, &manifest),
            Err(Unready::Failing(failing))
        );
    }

    // An empty window has no passed case.
    let empty = window(&[]).expect("an empty window");
    assert_eq!(
        empty.family_readiness(FAMILY, &manifest),
        Err(Unready::NoPassedCase)
    );

    // Unstable is neither a pass nor a failure.
    let unstable_only = window(&[case(1, FAMILY, Outcome::Unstable)]).expect("an unstable window");
    assert_eq!(
        unstable_only.family_readiness(FAMILY, &manifest),
        Err(Unready::NoPassedCase)
    );
    let mut records = covered(&manifest);
    records.push(case(500, FAMILY, Outcome::Unstable));
    let unstable_beside = window(&records).expect("a covered window with an unstable case");
    assert_eq!(unstable_beside.family_readiness(FAMILY, &manifest), Ok(()));
}

/// The real admin family name; its waiver ids are spelled `admin-lifecycle.*`.
const ADMIN_FAMILY: &str = "admin_lifecycle";
const ADMIN_WAIVER: &str = "admin-lifecycle.restart.already-restarting";

/// A waived case on the admin restart surface, recorded under `family`.
fn admin_waived(ts: i64, manifest: &WaiverManifest, family: &str) -> Record {
    let entry = manifest
        .get(ADMIN_WAIVER)
        .expect("the admin waiver stays in the manifest");
    let mut admin = case(ts, family, Outcome::Waived);
    admin.method = "POST".to_owned();
    admin.path = "/api/admin/restart".to_owned();
    admin.waiver = Some(WaiverRef {
        id: ADMIN_WAIVER.to_owned(),
        decision: entry.decision.clone(),
    });
    admin
}

#[test]
fn waiver_citations_stay_inside_their_family() {
    let manifest = manifest();

    // A memory record citing another family's waiver is refused.
    let borrowed = admin_waived(2, &manifest, FAMILY);
    let error = window(&[case(1, FAMILY, Outcome::Match), borrowed])
        .expect_err("a memory record citing an admin waiver");
    assert!(
        error
            .to_string()
            .contains("cites a waiver of another family"),
        "{error}"
    );

    // Another family's record citing a memory waiver is refused.
    let first = manifest
        .family_inventory(FAMILY)
        .next()
        .expect("a memory inventory entry");
    let mut foreign = waived(2, &manifest, first);
    foreign.family = "tasks".to_owned();
    let error = window(&[case(1, "tasks", Outcome::Match), foreign])
        .expect_err("a tasks record citing a memory waiver");
    assert!(
        error
            .to_string()
            .contains("cites a waiver of another family"),
        "{error}"
    );
}

#[test]
fn other_families_keep_their_readiness_verdict() {
    let manifest = manifest();
    // `admin_lifecycle` owns `admin-lifecycle.*`: '_' in a family reads as '-' in a waiver id.
    let admin = admin_waived(2, &manifest, ADMIN_FAMILY);
    let passing =
        window(&[case(1, ADMIN_FAMILY, Outcome::Match), admin.clone()]).expect("an admin window");
    assert!(passing.passes(), "a matched and waived admin window passes");
    let failing = window(&[case(1, ADMIN_FAMILY, Outcome::Skipped), admin])
        .expect("an admin window with a skipped case");
    assert!(
        !failing.passes(),
        "an unwaived skipped admin case still fails"
    );
}
