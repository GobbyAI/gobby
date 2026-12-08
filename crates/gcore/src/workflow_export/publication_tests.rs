use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::{fs, io};

use super::{
    Action, ExportError, ExportKind, ExportName, ExportRoot, ExportScope, Hook, Point, at_nth,
    fixture,
};
use crate::files_home::{Durability, FilesHomeError, Published, Unlinked};

const BEFORE: &[u8] = b"predecessor\0\xff";
const AFTER: &[u8] = b"replacement\0\xfe";
const COMPETITOR: &[u8] = b"competing entry";
type TestResult = Result<(), Box<dyn std::error::Error>>;

fn workflow_path(checkout: &Path) -> PathBuf {
    checkout.join(".gobby/workflows/rules")
}

fn hold(checkout: &Path) -> Result<ExportRoot, ExportError> {
    ExportRoot::hold(ExportScope::Project(checkout), ExportKind::Rule)
}

fn hold_hooked(checkout: &Path, hook: Hook) -> Result<ExportRoot, ExportError> {
    ExportRoot::hold_hooked(ExportScope::Project(checkout), ExportKind::Rule, hook)
}

fn observed<T: std::fmt::Debug>(result: Result<Option<T>, ExportError>) -> T {
    assert!(
        matches!(&result, Ok(Some(_))),
        "expected an observation: {result:?}"
    );
    let Ok(Some(value)) = result else {
        unreachable!("asserted above")
    };
    value
}

fn stage_fault() -> Action {
    Action::Fail(io::Error::other("injected staged-file sync failure"))
}

#[test]
fn failed_staging_preserves_predecessor_and_cleans_temp() -> TestResult {
    let (_temp, checkout) = fixture::scratch();
    let name = ExportName::new("example")?;
    let dir = workflow_path(&checkout);
    let target = dir.join(name.as_str());
    let seen = Arc::new(Mutex::new(None));
    let record = Arc::clone(&seen);
    let stage_dir = dir.clone();
    let prior = target.clone();
    let root = hold_hooked(
        &checkout,
        Box::new(move |point| {
            if point != Point::FileSync {
                return Action::Proceed;
            }
            let staged = fs::read_dir(&stage_dir).and_then(|entries| {
                let mut files = entries.collect::<io::Result<Vec<_>>>()?;
                files.retain(|entry| entry.path() != prior);
                assert_eq!(files.len(), 1, "one same-directory staging entry");
                fs::read(files[0].path())
            });
            *record.lock().expect("stage witness") = Some(staged);
            stage_fault()
        }),
    )?;
    fs::write(&target, BEFORE)?;

    let result = root.replace(&name, AFTER);
    assert!(
        matches!(&*seen.lock().expect("stage witness"), Some(Ok(bytes)) if bytes == AFTER),
        "the staged bytes reached FileSync"
    );
    assert!(
        matches!(result, Err(ExportError::Files(FilesHomeError::Io(ref error))) if error.kind() == io::ErrorKind::Other),
        "stage sync must fail before publication: {result:?}"
    );
    assert_eq!(fs::read(&target)?, BEFORE);
    assert_eq!(
        fs::read_dir(&dir)?.collect::<io::Result<Vec<_>>>()?.len(),
        1
    );
    Ok(())
}

#[test]
fn replace_sync_order_and_unlink_identity_are_enforced() -> TestResult {
    let (_temp, checkout) = fixture::scratch();
    let name = ExportName::new("example")?;
    let events = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&events);
    let root = hold_hooked(
        &checkout,
        Box::new(move |point| {
            if matches!(
                point,
                Point::FileSync
                    | Point::CreatedDirectorySync
                    | Point::BeforeRevalidate
                    | Point::AfterRevalidate
                    | Point::AfterRename
                    | Point::DirectorySync
            ) {
                record.lock().expect("sync witness").push(point);
            }
            Action::Proceed
        }),
    )?;
    let target = workflow_path(&checkout).join(name.as_str());
    let published = root.replace(&name, BEFORE);
    assert_eq!(
        *events.lock().expect("sync witness"),
        [
            Point::FileSync,
            Point::CreatedDirectorySync,
            Point::CreatedDirectorySync,
            Point::CreatedDirectorySync,
            Point::BeforeRevalidate,
            Point::AfterRevalidate,
            Point::AfterRename,
            Point::DirectorySync
        ],
        "stage bytes and all three new directory links are synced before publish"
    );
    assert!(
        matches!(
            published,
            Ok(Published {
                durability: Durability::Complete,
                ..
            })
        ),
        "{published:?}"
    );

    let token = observed(root.observe(&name));
    let saved = checkout.join("saved");
    fs::rename(&target, &saved)?;
    fs::write(&target, AFTER)?;
    assert!(matches!(root.unlink_checked(token), Ok(Unlinked::Changed)));
    assert_eq!(fs::read(&target)?, AFTER);
    assert_eq!(fs::read(&saved)?, BEFORE);

    let token = observed(root.observe(&name));
    let another_hold = hold(&checkout)?;
    assert!(
        another_hold.unlink_checked(token).is_err(),
        "observations belong to one hold"
    );
    assert_eq!(fs::read(&target)?, AFTER);

    let token = observed(root.observe(&name));
    fs::remove_file(&target)?;
    assert!(matches!(root.unlink_checked(token), Ok(Unlinked::Missing)));
    assert!(matches!(root.observe(&name), Ok(None)));

    fs::write(&target, AFTER)?;
    let token = observed(root.observe(&name));
    assert!(matches!(root.unlink_checked(token), Ok(Unlinked::Removed)));
    assert!(matches!(root.observe(&name), Ok(None)));
    Ok(())
}

#[test]
fn replace_refuses_a_rebound_root_before_publication() -> TestResult {
    let (_temp, checkout) = fixture::scratch();
    let name = ExportName::new("example")?;
    let dir = workflow_path(&checkout);
    let target = dir.join(name.as_str());
    let moved = checkout.join("old-root");
    let (live, old, leaf) = (dir.clone(), moved.clone(), name.as_str().to_owned());
    let mut changed = false;
    let root = hold_hooked(
        &checkout,
        Box::new(move |point| {
            if point == Point::BeforeRevalidate && !changed {
                fs::rename(&live, &old).expect("move held root");
                fs::create_dir(&live).expect("install competing root");
                fs::write(live.join(&leaf), COMPETITOR).expect("seed competing root");
                changed = true;
            }
            Action::Proceed
        }),
    )?;
    fs::write(&target, BEFORE)?;
    let outcome = root.replace(&name, AFTER);
    assert!(
        matches!(
            outcome,
            Err(ExportError::Files(FilesHomeError::IdentityChanged))
        ),
        "{outcome:?}"
    );
    assert_eq!(fs::read(&target)?, COMPETITOR);
    assert_eq!(fs::read(moved.join(name.as_str()))?, BEFORE);
    assert_eq!(
        fs::read_dir(&moved)?.collect::<io::Result<Vec<_>>>()?.len(),
        1
    );
    Ok(())
}

#[test]
fn directory_sync_failure_reports_published_bytes_as_uncertain() -> TestResult {
    let (_temp, checkout) = fixture::scratch();
    let name = ExportName::new("example")?;
    let root = hold_hooked(
        &checkout,
        at_nth(Point::DirectorySync, 0, || {
            Action::Fail(io::Error::other(
                "injected destination directory sync failure",
            ))
        }),
    )?;
    let target = workflow_path(&checkout).join(name.as_str());
    fs::write(&target, BEFORE)?;
    let outcome = root.replace(&name, AFTER);
    assert!(
        matches!(
            outcome,
            Ok(Published {
                durability: Durability::Uncertain,
                ..
            })
        ),
        "{outcome:?}"
    );
    assert_eq!(fs::read(&target)?, AFTER);
    Ok(())
}

#[test]
fn unlink_keeps_parked_custody_when_restore_would_replace_a_competitor() -> TestResult {
    let (_temp, checkout) = fixture::scratch();
    let name = ExportName::new("example")?;
    let dir = workflow_path(&checkout);
    let target = dir.join(name.as_str());
    let saved = checkout.join("saved");
    let (live, old) = (target.clone(), saved.clone());
    let root = hold_hooked(
        &checkout,
        Box::new(move |point| {
            match point {
                Point::BeforeCapture => {
                    fs::rename(&live, &old).expect("retain the observed entry");
                    fs::write(&live, AFTER).expect("install the entry to be captured");
                }
                Point::AfterCapture => {
                    fs::write(&live, COMPETITOR).expect("take the now-empty name")
                }
                _ => {}
            }
            Action::Proceed
        }),
    )?;
    fs::write(&target, BEFORE)?;
    let token = observed(root.observe(&name));
    let outcome = root.unlink_checked(token);
    assert!(
        matches!(&outcome, Ok(Unlinked::Conflict { .. })),
        "{outcome:?}"
    );
    let Ok(Unlinked::Conflict { parked }) = outcome else {
        unreachable!("asserted above")
    };
    assert_eq!(
        fs::read(
            dir.with_file_name(".rules.gobby-capture")
                .join(parked.as_str())
        )?,
        AFTER
    );
    assert_eq!(fs::read(&target)?, COMPETITOR);
    assert_eq!(fs::read(&saved)?, BEFORE);
    Ok(())
}

#[test]
fn replace_refuses_symlink_leaf() -> TestResult {
    check_refused_leaves(|root, name| root.replace(name, AFTER).map(|_| ()))
}

#[test]
fn replace_rechecks_the_leaf_after_staging() -> TestResult {
    let (_temp, checkout) = fixture::scratch();
    let name = ExportName::new("example")?;
    let target = workflow_path(&checkout).join(name.as_str());
    let outside = checkout.join("outside");
    let saved = checkout.join("saved");
    fs::write(&outside, COMPETITOR)?;
    let (live, referent, old) = (target.clone(), outside.clone(), saved.clone());
    let mut changed = false;
    let root = hold_hooked(
        &checkout,
        Box::new(move |point| {
            if point == Point::BeforeRevalidate && !changed {
                fs::rename(&live, &old).expect("retain the predecessor");
                std::os::unix::fs::symlink(&referent, &live).expect("install a competing link");
                changed = true;
            }
            Action::Proceed
        }),
    )?;
    fs::write(&target, BEFORE)?;

    let outcome = root.replace(&name, AFTER);
    assert!(
        matches!(outcome, Err(ExportError::Files(FilesHomeError::Symlink))),
        "{outcome:?}"
    );
    assert_eq!(fs::read_link(&target)?, outside);
    assert_eq!(fs::read(&outside)?, COMPETITOR);
    assert_eq!(fs::read(&saved)?, BEFORE);
    assert_eq!(
        fs::read_dir(workflow_path(&checkout))?
            .collect::<io::Result<Vec<_>>>()?
            .len(),
        1
    );
    Ok(())
}

#[test]
fn replace_reports_a_competing_name_after_publication() -> TestResult {
    let (_temp, checkout) = fixture::scratch();
    let name = ExportName::new("example")?;
    let target = workflow_path(&checkout).join(name.as_str());
    let displaced = checkout.join("published");
    let (live, saved) = (target.clone(), displaced.clone());
    let mut changed = false;
    let root = hold_hooked(
        &checkout,
        Box::new(move |point| {
            if point == Point::AfterRename && !changed {
                fs::rename(&live, &saved).expect("retain the published entry");
                fs::write(&live, COMPETITOR).expect("take the published name");
                changed = true;
            }
            Action::Proceed
        }),
    )?;
    fs::write(&target, BEFORE)?;

    let outcome = root.replace(&name, AFTER);
    assert!(
        matches!(outcome, Err(ExportError::Files(FilesHomeError::Replaced))),
        "{outcome:?}"
    );
    assert_eq!(fs::read(&target)?, COMPETITOR);
    assert_eq!(fs::read(&displaced)?, AFTER);
    Ok(())
}

#[test]
fn unlink_refuses_symlink_leaf() -> TestResult {
    check_refused_leaves(|root, name| root.observe(name).map(|_| ()))
}

fn check_refused_leaves(
    operation: impl Fn(&ExportRoot, &ExportName) -> Result<(), ExportError>,
) -> TestResult {
    let (_temp, checkout) = fixture::scratch();
    let root = hold(&checkout)?;
    let outside = checkout.join("outside");
    fs::write(&outside, BEFORE)?;
    let absent = checkout.join("absent");
    for (stem, referent) in [("present-link", &outside), ("dangling-link", &absent)] {
        let name = ExportName::new(stem)?;
        let entry = workflow_path(&checkout).join(name.as_str());
        std::os::unix::fs::symlink(referent, &entry)?;
        let outcome = operation(&root, &name);
        assert!(
            matches!(outcome, Err(ExportError::Files(FilesHomeError::Symlink))),
            "{outcome:?}"
        );
        assert_eq!(fs::read_link(&entry)?, *referent);
    }
    let name = ExportName::new("directory")?;
    let directory = workflow_path(&checkout).join(name.as_str());
    fs::create_dir(&directory)?;
    let outcome = operation(&root, &name);
    assert!(
        matches!(outcome, Err(ExportError::Files(FilesHomeError::NotRegular))),
        "{outcome:?}"
    );
    assert!(fs::symlink_metadata(&directory)?.is_dir());
    assert_eq!(fs::read(&outside)?, BEFORE);
    assert!(!absent.exists(), "dangling referent stays missing");
    Ok(())
}

#[test]
fn publication_preserves_supplied_bytes() -> TestResult {
    let (_temp, checkout) = fixture::scratch();
    let name = ExportName::new("build.coverage")?;
    let target = checkout.join(".gobby/plans/coverage/project-1/task-1/build.coverage.yaml");
    let outside = checkout.join("build.coverage.yaml");
    fs::write(&outside, COMPETITOR)?;
    let root = ExportRoot::hold_coverage_manifest(&checkout, "project-1", "task-1")?;
    for bytes in [&b""[..], b"caf\xc3\xa9\xff\0", b"no final newline"] {
        let outcome = root.replace(&name, bytes);
        assert!(
            matches!(
                outcome,
                Ok(Published {
                    durability: Durability::Complete,
                    ..
                })
            ),
            "{outcome:?}"
        );
        assert_eq!(fs::read(&target)?, bytes);
    }

    let hook: Hook = Box::new(|point| {
        if point == Point::FileSync {
            stage_fault()
        } else {
            Action::Proceed
        }
    });
    let root = ExportRoot::hold_coverage_manifest_hooked(&checkout, "project-1", "task-1", hook)?;
    let outcome = root.replace(&name, AFTER);
    assert!(
        matches!(outcome, Err(ExportError::Files(FilesHomeError::Io(ref error))) if error.kind() == io::ErrorKind::Other),
        "{outcome:?}"
    );
    assert_eq!(fs::read(&target)?, b"no final newline");
    assert_eq!(fs::read(&outside)?, COMPETITOR);
    assert_eq!(
        fs::read_dir(target.parent().expect("coverage directory"))?
            .collect::<io::Result<Vec<_>>>()?
            .len(),
        1
    );
    Ok(())
}

/// Hold, replace and observe create no capture directory; the checked unlink creates it when
/// it first needs it.
#[test]
fn only_a_checked_unlink_creates_the_capture_directory() -> TestResult {
    let (_temp, checkout) = fixture::scratch();
    let name = ExportName::new("example")?;
    let capture = checkout.join(".gobby/workflows/.rules.gobby-capture");
    let root = hold(&checkout)?;
    assert!(fs::symlink_metadata(&capture).is_err(), "hold created it");
    root.replace(&name, BEFORE)?;
    let token = observed(root.observe(&name));
    assert!(
        fs::symlink_metadata(&capture).is_err(),
        "replace or observe created it"
    );
    assert!(matches!(root.unlink_checked(token), Ok(Unlinked::Removed)));
    assert!(fs::symlink_metadata(&capture)?.is_dir());
    Ok(())
}

/// When the staging name no longer holds this publication's file, cleanup removes nothing
/// and the failure says so, carrying the error that stopped publication.
#[test]
fn cleanup_refuses_a_stage_another_object_took() -> TestResult {
    let (_temp, checkout) = fixture::scratch();
    let name = ExportName::new("example")?;
    let dir = workflow_path(&checkout);
    let target = dir.join(name.as_str());
    let stolen = checkout.join("stolen");
    let stage_name = Arc::new(Mutex::new(None));
    let (record, stage_dir, prior, aside) = (
        Arc::clone(&stage_name),
        dir.clone(),
        target.clone(),
        stolen.clone(),
    );
    let root = hold_hooked(
        &checkout,
        Box::new(move |point| {
            if point != Point::FileSync {
                return Action::Proceed;
            }
            let stage = fs::read_dir(&stage_dir)
                .expect("list the root")
                .map(|entry| entry.expect("root entry").path())
                .find(|path| *path != prior)
                .expect("one staging entry");
            fs::rename(&stage, &aside).expect("move the stage aside");
            fs::write(&stage, COMPETITOR).expect("take the staging name");
            *record.lock().expect("stage name") = Some(stage);
            stage_fault()
        }),
    )?;
    fs::write(&target, BEFORE)?;

    let outcome = root.replace(&name, AFTER);
    assert!(
        matches!(
            &outcome,
            Err(ExportError::Files(FilesHomeError::StageCleanup { cause, .. }))
                if matches!(**cause, FilesHomeError::Io(_))
        ),
        "{outcome:?}"
    );
    let stage = stage_name.lock().expect("stage name").clone();
    let stage = stage.ok_or("the hook saw no stage")?;
    assert_eq!(fs::read(&stage)?, COMPETITOR);
    assert_eq!(fs::read(&stolen)?, AFTER);
    assert_eq!(fs::read(&target)?, BEFORE);
    Ok(())
}

/// Cleanup takes the stage into the private capture before it checks and removes it, so an
/// entry that reaches the staging name after the stage left it is never removed.
#[test]
fn cleanup_removes_the_stage_only_through_the_capture() -> TestResult {
    let (_temp, checkout) = fixture::scratch();
    let name = ExportName::new("example")?;
    let dir = workflow_path(&checkout);
    let target = dir.join(name.as_str());
    let capture = checkout.join(".gobby/workflows/.rules.gobby-capture");
    let stage_name = Arc::new(Mutex::new(None));
    let (record, stage_dir, prior) = (Arc::clone(&stage_name), dir.clone(), target.clone());
    let root = hold_hooked(
        &checkout,
        Box::new(move |point| match point {
            Point::FileSync => {
                let stage = fs::read_dir(&stage_dir)
                    .expect("list the root")
                    .map(|entry| entry.expect("root entry").path())
                    .find(|path| *path != prior)
                    .expect("one staging entry");
                *record.lock().expect("stage name") = Some(stage);
                stage_fault()
            }
            Point::AfterCapture => {
                let stage = record.lock().expect("stage name").clone();
                let stage = stage.expect("FileSync ran first");
                fs::write(&stage, COMPETITOR).expect("take the vacated staging name");
                Action::Proceed
            }
            _ => Action::Proceed,
        }),
    )?;
    fs::write(&target, BEFORE)?;

    let outcome = root.replace(&name, AFTER);
    assert!(
        matches!(&outcome, Err(ExportError::Files(FilesHomeError::Io(_)))),
        "the cleanup succeeds and the stage failure is reported: {outcome:?}"
    );
    let stage = stage_name.lock().expect("stage name").clone();
    let stage = stage.ok_or("the hook saw no stage")?;
    assert_eq!(fs::read(&stage)?, COMPETITOR, "the late entry survives");
    assert_eq!(fs::read_dir(&capture)?.count(), 0, "the stage was removed");
    assert_eq!(fs::read(&target)?, BEFORE);
    Ok(())
}
