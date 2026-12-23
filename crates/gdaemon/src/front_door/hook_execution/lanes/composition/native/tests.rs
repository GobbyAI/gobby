use std::path::{Path, PathBuf};

use anyhow::Result;
use gobby_ingress::project_checkouts::CheckoutRow;
use uuid::Uuid;

use super::only_checkout;

const OWN: Uuid = Uuid::from_u128(268_971);
const OTHER: Uuid = Uuid::from_u128(268_972);

fn checkout(project: Uuid, root: &Path) -> CheckoutRow {
    CheckoutRow {
        project_id: project.to_string(),
        root_path: root.display().to_string(),
    }
}

/// An existing folder named `name` under `parent`.
fn folder(parent: &Path, name: &str) -> Result<PathBuf> {
    let path = parent.join(name);
    std::fs::create_dir(&path)?;
    Ok(path)
}

/// A removal falls back to the project's only checkout from outside every registered one, and
/// from a directory that is already gone.
#[test]
fn a_directory_outside_every_checkout_falls_back_to_the_projects_only_one() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let own = folder(temp.path(), "own")?;
    let outside = folder(temp.path(), "outside")?;
    let rows = [checkout(OWN, &own)];

    for cwd in [outside.clone(), outside.join("removed")] {
        assert_eq!(
            only_checkout(&cwd, &rows, OWN),
            Some(own.canonicalize()?),
            "{}",
            cwd.display()
        );
    }
    Ok(())
}

/// A hook that ran in another project's checkout never acts in this project's, whether its
/// directory still exists, is gone, or is reached through a link.
#[test]
fn a_directory_in_another_projects_checkout_has_no_fallback() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let own = folder(temp.path(), "own")?;
    let other = folder(temp.path(), "other")?;
    let rows = [checkout(OWN, &own), checkout(OTHER, &other)];
    #[cfg(unix)]
    let linked = temp.path().join("linked");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&other, &linked)?;

    for cwd in [
        other.clone(),
        other.join("removed"),
        #[cfg(unix)]
        linked.clone(),
        #[cfg(unix)]
        linked.join("removed"),
    ] {
        assert_eq!(only_checkout(&cwd, &rows, OWN), None, "{}", cwd.display());
    }
    Ok(())
}

#[test]
fn a_project_with_two_checkouts_has_no_only_one() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let rows = [
        checkout(OWN, &folder(temp.path(), "first")?),
        checkout(OWN, &folder(temp.path(), "second")?),
    ];
    let outside = folder(temp.path(), "outside")?;

    assert_eq!(only_checkout(&outside, &rows, OWN), None);
    Ok(())
}
