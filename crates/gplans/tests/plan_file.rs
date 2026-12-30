//! Reading a plan file inside its checkout. Containment is `checkout::normalize_plan_path`; these
//! rows pin how each of its refusals reaches the answer. F6: a path outside the checkout, a
//! missing one included, gets one fixed text. F7: a symlinked path gets one fixed text. Neither
//! quotes a path, and no refusal carries an operating system message.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use anyhow::Result;
use gobby_plans::guarded_files::{FileError, PlanCheckout, PlanFolder};
use gobby_plans::plan_answer::{PlanFileOutcome, plan_answer};
use gobby_plans::plan_file::read_plan_file;
use serde_json::{Value, json};

const PLAN: &[u8] = b"# Plan\n";
const OUTSIDE: &str = "Plan file is outside the project checkout";
const SYMLINK: &str = "Plan file path contains a symlink";

#[test]
fn guarded_plan_reads_use_the_configured_limit() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path().canonicalize()?;
    let plans = root.join(".gobby/plans");
    fs::create_dir_all(&plans)?;
    fs::write(
        root.join(".gobby/project.json"),
        r#"{"id":"fixture-project"}"#,
    )?;
    fs::write(plans.join("small.md"), PLAN)?;
    fs::write(root.join("root-plan.md"), PLAN)?;
    fs::File::create(plans.join("large.md"))?.set_len(64 * 1024 * 1024 + 1)?;
    let small = Path::new("small.md");
    let large = Path::new("large.md");

    {
        let root_plan = Path::new("root-plan.md");
        let checkout = PlanCheckout::open_with_limit(root.clone(), "fixture-project", 1)?;
        assert!(matches!(checkout.read(root_plan), Err(FileError::Limit)));
        let folder = checkout.into_plan_folder(false)?;
        assert!(matches!(folder.read(small), Err(FileError::Limit)));
        assert!(matches!(
            folder.verify_checkout_source(root_plan, PLAN),
            Err(FileError::Limit)
        ));
        assert!(matches!(
            folder.check_readable(large),
            Err(FileError::Limit)
        ));
        assert_eq!(
            folder.read_review_source(Path::new(".gobby/plans/small.md"))?,
            PLAN
        );
    }

    let folder = PlanFolder::open_with_limit(root, "fixture-project", u64::MAX)?;
    assert_eq!(folder.read(small)?, PLAN);
    assert!(folder.check_readable(large).is_ok());
    Ok(())
}

/// A checkout with one plan file and, beside it, a file outside the checkout.
struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    outside: PathBuf,
}

fn fixture() -> Result<Fixture> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let root = base.join("checkout");
    fs::create_dir_all(root.join("docs"))?;
    fs::write(root.join("docs/plan.md"), PLAN)?;
    let outside = base.join("outside.md");
    fs::write(&outside, b"secret\n")?;
    Ok(Fixture {
        _temp: temp,
        root,
        outside,
    })
}

fn refusal(root: &Path, plan: &Path) -> String {
    match read_plan_file(root, plan, PLAN.len() as u64) {
        Ok(read) => format!("read {} bytes", read.bytes.len()),
        Err(outcome) => format!("{outcome:?}"),
    }
}

fn failure(text: &str) -> Value {
    json!({
        "valid": false,
        "errors": [text],
        "warnings": [],
        "symbol_validation": {
            "status": "skipped",
            "checked_targets": [],
            "checked_symbols": [],
            "issues": [],
        },
    })
}

#[test]
fn reads_a_relative_plan_inside_the_checkout() -> Result<()> {
    let fixture = fixture()?;
    let bytes = read_plan_file(&fixture.root, Path::new("docs/plan.md"), PLAN.len() as u64)
        .map(|read| read.bytes);
    assert_eq!(bytes.ok().as_deref(), Some(PLAN));
    Ok(())
}

#[test]
fn accepts_exact_limit_and_rejects_one_byte_more() -> Result<()> {
    let fixture = fixture()?;
    let path = Path::new("docs/plan.md");
    let limit = PLAN.len() as u64;
    let exact = read_plan_file(&fixture.root, path, limit).ok();
    assert_eq!(exact.as_ref().map(|read| read.bytes.as_slice()), Some(PLAN));
    assert!(matches!(
        read_plan_file(&fixture.root, path, limit - 1),
        Err(PlanFileOutcome::TooLarge)
    ));
    Ok(())
}

#[test]
fn reads_an_absolute_plan_inside_the_checkout() -> Result<()> {
    let fixture = fixture()?;
    let bytes = read_plan_file(
        &fixture.root,
        &fixture.root.join("docs/plan.md"),
        PLAN.len() as u64,
    )
    .map(|read| read.bytes);
    assert_eq!(bytes.ok().as_deref(), Some(PLAN));
    Ok(())
}

/// macOS volumes refuse a file name that is not UTF-8 (EILSEQ), so the file cannot exist there.
#[cfg(not(target_os = "macos"))]
#[test]
fn reads_a_plan_whose_name_is_not_utf8() -> Result<()> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let fixture = fixture()?;
    let name = OsStr::from_bytes(b"docs/plan-\xff.md");
    fs::write(fixture.root.join(name), PLAN)?;
    let bytes =
        read_plan_file(&fixture.root, Path::new(name), PLAN.len() as u64).map(|read| read.bytes);
    assert_eq!(bytes.ok().as_deref(), Some(PLAN));
    Ok(())
}

#[test]
fn paths_outside_the_checkout_are_refused_alike() -> Result<()> {
    let fixture = fixture()?;
    let rows: [(&str, PathBuf); 3] = [
        ("dot-dot escape", PathBuf::from("../outside.md")),
        ("absolute, existing", fixture.outside.clone()),
        (
            "absolute, missing",
            fixture.outside.with_file_name("missing.md"),
        ),
    ];
    for (name, plan) in rows {
        assert_eq!(refusal(&fixture.root, &plan), "OutsideCheckout", "{name}");
    }
    Ok(())
}

#[test]
fn symlinks_under_the_checkout_are_refused() -> Result<()> {
    let fixture = fixture()?;
    symlink(fixture.root.join("docs"), fixture.root.join("linked"))?;
    symlink(
        fixture.root.join("docs/plan.md"),
        fixture.root.join("plan-link.md"),
    )?;
    for plan in ["linked/plan.md", "plan-link.md"] {
        assert_eq!(
            refusal(&fixture.root, Path::new(plan)),
            "SymlinkedPath",
            "{plan}"
        );
    }
    Ok(())
}

#[test]
fn a_missing_plan_inside_the_checkout_is_not_found() -> Result<()> {
    let fixture = fixture()?;
    assert_eq!(
        refusal(&fixture.root, Path::new("docs/missing.md")),
        "NotFound"
    );
    Ok(())
}

#[test]
fn plans_that_cannot_be_read_are_unreadable() -> Result<()> {
    let fixture = fixture()?;
    assert_eq!(
        refusal(&fixture.root, Path::new("docs")),
        "Unreadable",
        "a directory"
    );
    let locked = fixture.root.join("docs/locked.md");
    fs::write(&locked, PLAN)?;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))?;
    let denied = refusal(&fixture.root, Path::new("docs/locked.md"));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600))?;
    assert_eq!(denied, "Unreadable", "no read permission");
    let missing_root = fixture.root.join("absent");
    assert_eq!(
        refusal(&missing_root, Path::new("plan.md")),
        "Unreadable",
        "an unresolvable checkout root"
    );
    Ok(())
}

#[test]
fn refusal_answers_quote_no_path() -> Result<()> {
    let fixture = fixture()?;
    let plan = fixture.outside.as_path();
    for (outcome, text) in [
        (PlanFileOutcome::OutsideCheckout, OUTSIDE),
        (PlanFileOutcome::SymlinkedPath, SYMLINK),
    ] {
        let answer = plan_answer(plan, &outcome);
        assert_eq!(answer, failure(text), "{outcome:?}");
    }
    Ok(())
}
