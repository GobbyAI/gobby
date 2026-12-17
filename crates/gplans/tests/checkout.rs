use std::fs;
use std::path::Path;

use anyhow::Result;
use gobby_plans::checkout::{PlanPathError, normalize_plan_path, select_plan_root};

#[test]
fn selects_the_innermost_overlay_for_absolute_plans() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let primary = base.join("primary");
    let outer = base.join("overlay");
    let inner = outer.join("nested");
    fs::create_dir(&primary)?;
    fs::create_dir_all(&inner)?;
    let plan = inner.join("docs/../plan.md");
    let root = select_plan_root(&plan, Some(&primary), &[&outer, &inner], Some(&primary));
    assert_eq!(root.as_deref().ok(), Some(inner.as_path()), "{root:?}");
    Ok(())
}

#[test]
fn selects_the_caller_workspace_overlay_for_relative_plans() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let primary = base.join("primary");
    let overlay = base.join("overlay");
    let caller = overlay.join("src/nested");
    fs::create_dir(&primary)?;
    fs::create_dir_all(&caller)?;
    let root = select_plan_root(
        Path::new("docs/plan.md"),
        Some(&caller),
        &[&overlay],
        Some(&primary),
    );
    assert_eq!(root.as_deref().ok(), Some(overlay.as_path()), "{root:?}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn selects_the_registered_overlay_for_a_directory_alias() -> Result<()> {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let overlay = base.join("overlay");
    let alias = base.join("alias");
    fs::create_dir(&overlay)?;
    symlink(&overlay, &alias)?;
    let root = select_plan_root(&alias.join("new/plan.md"), None, &[&overlay], None);
    assert_eq!(root.as_deref().ok(), Some(overlay.as_path()), "{root:?}");
    Ok(())
}

#[test]
fn selects_the_primary_fallback_without_admitting_an_escape() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let primary = base.join("primary");
    let overlay = base.join("overlay");
    let outside = base.join("overlay-other/plan.md");
    fs::create_dir(&primary)?;
    fs::create_dir(&overlay)?;
    let root = select_plan_root(&outside, Some(&overlay), &[&overlay], Some(&primary));
    assert_eq!(root.as_deref().ok(), Some(primary.as_path()), "{root:?}");
    assert!(matches!(
        normalize_plan_path(&root?, &outside),
        Err(PlanPathError::Escape(_))
    ));
    assert!(matches!(
        select_plan_root(&outside, Some(&overlay), &[&overlay], None),
        Err(PlanPathError::MissingCheckout)
    ));
    Ok(())
}

#[test]
fn rejects_unusable_registered_roots() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let file = base.join("not-a-directory");
    let primary = base.join("primary");
    fs::write(&file, "not a directory")?;
    fs::create_dir(&primary)?;
    let root = select_plan_root(&file.join("plan.md"), None, &[&file], Some(&primary));
    assert!(
        matches!(root, Err(PlanPathError::Checkout { ref path, .. }) if path == &file),
        "{root:?}"
    );
    let missing = base.join("missing");
    let root = select_plan_root(Path::new("plan.md"), None, &[], Some(&missing));
    assert!(
        matches!(root, Err(PlanPathError::Checkout { ref path, .. }) if path == &missing),
        "{root:?}"
    );
    Ok(())
}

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
