//! Tier 1 of ruling O2, pinned at the publication boundary. Each test acts on the checkout
//! at `Point::BeforeRename`, after the staged bytes are synced and before they are published.

use std::cell::Cell;
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::Result;
use uuid::Uuid;

use super::sys::{HOOK, Point};
use super::{EffectTarget, LocalEffectError, LocalRoot, SelectedFile};

const TARGET: &str = "entry.md";

struct Fixture {
    base: PathBuf,
    checkout: PathBuf,
    outside: PathBuf,
}

impl Fixture {
    fn new() -> io::Result<Self> {
        let base = std::env::temp_dir().join(format!("gobby-skills-publish-{}", Uuid::new_v4()));
        let checkout = base.join("checkout");
        fs::create_dir_all(&checkout)?;
        fs::write(checkout.join(TARGET), "before")?;
        let outside = base.join("outside.md");
        fs::write(&outside, "external")?;
        Ok(Self {
            base,
            checkout,
            outside,
        })
    }

    fn target(&self) -> PathBuf {
        self.checkout.join(TARGET)
    }

    fn select(&self) -> Result<(LocalRoot, SelectedFile)> {
        let project = Uuid::new_v4();
        let root = LocalRoot::open(project, project, EffectTarget::Standalone, &self.checkout)?;
        let selected = root.select_file(Path::new(TARGET))?;
        Ok((root, selected))
    }

    /// Write `after` with `act` run once at `Point::BeforeRename`.
    fn write_with(
        &self,
        act: impl FnOnce(&Path) -> io::Result<()> + 'static,
    ) -> Result<Result<(), LocalEffectError>> {
        let (root, selected) = self.select()?;
        let checkout = self.checkout.clone();
        let mut act = Some(act);
        let failure = Rc::new(Cell::new(None));
        let seen = Rc::clone(&failure);
        HOOK.set(Some(Box::new(move |point| {
            if point == Point::BeforeRename
                && let Some(act) = act.take()
                && let Err(error) = act(&checkout)
            {
                seen.set(Some(error.kind()));
            }
        })));
        let result = root.write(&selected, b"after");
        HOOK.set(None);
        if let Some(kind) = failure.take() {
            anyhow::bail!("the interposed action failed: {kind:?}");
        }
        Ok(result)
    }

    fn entries(&self) -> io::Result<Vec<String>> {
        let mut names = fs::read_dir(&self.checkout)?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

/// The one entry of `checkout` that the test did not create: the stage.
fn stage(checkout: &Path, known: &[&str]) -> io::Result<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(checkout)? {
        let name = entry?.file_name();
        if !known.iter().any(|known| name == *known) {
            found.push(checkout.join(name));
        }
    }
    match <[PathBuf; 1]>::try_from(found) {
        Ok([stage]) => Ok(stage),
        Err(found) => Err(io::Error::other(format!(
            "expected one stage, found {found:?}"
        ))),
    }
}

/// Move the stage aside and put `replace` at its name.
fn swap_stage(checkout: &Path, replace: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let stage = stage(checkout, &[TARGET])?;
    fs::rename(&stage, checkout.join("parked-stage"))?;
    replace(&stage)
}

#[test]
fn quiet_publication_writes_whole_content_and_leaves_no_stage() -> Result<()> {
    let fixture = Fixture::new()?;
    let reached = Rc::new(Cell::new(0));
    let count = Rc::clone(&reached);
    let result = fixture.write_with(move |_| {
        count.set(count.get() + 1);
        Ok(())
    })?;

    assert_eq!(result, Ok(()));
    assert_eq!(reached.get(), 1);
    assert_eq!(fs::read_to_string(fixture.target())?, "after");
    assert_eq!(fixture.entries()?, [TARGET]);
    Ok(())
}

#[test]
fn target_replaced_before_rename_is_whole_and_success_means_published() -> Result<()> {
    let fixture = Fixture::new()?;
    let result = fixture.write_with(|checkout| {
        fs::rename(checkout.join(TARGET), checkout.join("moved.md"))?;
        fs::write(checkout.join(TARGET), "foreign")
    })?;

    let published = fs::read_to_string(fixture.target())?;
    match result {
        Ok(()) => assert_eq!(published, "after"),
        Err(LocalEffectError::IdentityChanged) => assert_eq!(published, "foreign"),
        Err(other) => panic!("unexpected refusal {other:?}"),
    }
    assert_eq!(fs::read_to_string(&fixture.outside)?, "external");
    assert_eq!(fixture.entries()?, ["entry.md", "moved.md"]);
    Ok(())
}

#[test]
fn stage_name_swapped_to_another_file_is_never_reported_published() -> Result<()> {
    let fixture = Fixture::new()?;
    let result = fixture
        .write_with(|checkout| swap_stage(checkout, |stage| fs::write(stage, "intruder")))?;

    assert_eq!(result, Err(LocalEffectError::IdentityChanged));
    let published = fs::read_to_string(fixture.target())?;
    assert!(
        ["before", "intruder"].contains(&published.as_str()),
        "destination holds {published:?}"
    );
    assert_eq!(fs::read_to_string(&fixture.outside)?, "external");
    Ok(())
}

#[test]
fn stage_name_swapped_to_outside_link_has_no_effect_outside() -> Result<()> {
    let fixture = Fixture::new()?;
    let outside = fixture.outside.clone();
    let result = fixture
        .write_with(move |checkout| swap_stage(checkout, |stage| symlink(&outside, stage)))?;

    assert_eq!(result, Err(LocalEffectError::IdentityChanged));
    assert!(fs::symlink_metadata(&fixture.outside)?.is_file());
    assert_eq!(fs::read_to_string(&fixture.outside)?, "external");
    Ok(())
}

#[test]
fn failed_publication_never_unlinks_an_entry_that_is_not_the_stage() -> Result<()> {
    let fixture = Fixture::new()?;
    let intruder = Rc::new(Cell::new(None));
    let record = Rc::clone(&intruder);
    let result = fixture.write_with(move |checkout| {
        swap_stage(checkout, |stage| {
            record.set(Some(stage.to_path_buf()));
            fs::write(stage, "intruder")
        })?;
        // A non-empty directory at the target makes the publishing rename fail.
        let target = checkout.join(TARGET);
        fs::remove_file(&target)?;
        fs::create_dir(&target)?;
        fs::write(target.join("kept.md"), "kept")
    })?;

    assert!(
        result.is_err(),
        "publication over a directory reported {result:?}"
    );
    let intruder = intruder
        .take()
        .ok_or_else(|| anyhow::anyhow!("the stage was never swapped"))?;
    assert_eq!(fs::read_to_string(intruder)?, "intruder");
    assert_eq!(
        fs::read_to_string(fixture.target().join("kept.md"))?,
        "kept"
    );
    assert_eq!(fs::read_to_string(&fixture.outside)?, "external");
    Ok(())
}
