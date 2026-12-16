use std::fs;
use std::path::Path;

use anyhow::Result;
use gobby_plans::checkout::{PlanPathError, normalize_plan_path};

#[test]
fn normalizes_the_path_within_the_selected_checkout() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let plan = root.join("plan.md");
    fs::write(&plan, "# Plan\n")?;
    assert_eq!(
        normalize_plan_path(&root, Path::new("sub/../plan.md"))?,
        plan
    );
    assert_eq!(normalize_plan_path(&root, Path::new("plan.md"))?, plan);
    assert_eq!(normalize_plan_path(&root, &plan)?, plan);
    Ok(())
}

#[test]
fn rejects_files_outside_the_checkout() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("checkout");
    let sibling = temp.path().join("checkout-other");
    fs::create_dir(&root)?;
    fs::create_dir(&sibling)?;
    let outside = sibling.canonicalize()?.join("plan.md");
    fs::write(&outside, "# Plan\n")?;
    for path in [Path::new("../checkout-other/plan.md"), outside.as_path()] {
        let result = normalize_plan_path(&root, path);
        assert!(
            matches!(result, Err(PlanPathError::Escape(ref input)) if input == path),
            "{result:?}"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_symlinks_at_any_path_component() -> Result<()> {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let real = root.join("real");
    fs::create_dir(&real)?;
    fs::write(real.join("plan.md"), "# Plan\n")?;
    symlink("real/plan.md", root.join("link.md"))?;
    symlink("real", root.join("link"))?;
    symlink("missing.md", root.join("broken.md"))?;
    for name in ["link.md", "link/plan.md", "broken.md"] {
        let path = Path::new(name);
        let result = normalize_plan_path(root, path);
        assert!(
            matches!(result, Err(PlanPathError::Symlink(ref input)) if input == path),
            "{result:?}"
        );
    }
    Ok(())
}

#[test]
fn rejects_directories_and_missing_plan_files() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let directory = Path::new("folder");
    fs::create_dir(root.join(directory))?;
    let result = normalize_plan_path(root, directory);
    assert!(
        matches!(result, Err(PlanPathError::NotRegularFile(ref input)) if input == directory),
        "{result:?}"
    );
    let missing = Path::new("missing.md");
    let result = normalize_plan_path(root, missing);
    assert!(
        matches!(result, Err(PlanPathError::Unresolvable { ref path, .. }) if path == missing),
        "{result:?}"
    );
    Ok(())
}
