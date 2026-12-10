use super::*;

#[test]
fn unguarded_target_refusal() {
    let build = Path::new("/fixture/build");
    let cache = build.join("cargo-target-v2/project");
    let target = build.join("other-target");
    let actual = target_removal_refusal(build, &cache, &target, |_| false);
    assert_eq!(
        actual,
        Some(format!(
            "Refusing to remove unguarded Cargo target path: {}",
            target.display()
        ))
    );
}

#[test]
fn symlinked_project_cache_refusal_from_probe() {
    let build = Path::new("/fixture/build");
    let cache = build.join("cargo-target-v2/project");
    let target = cache.join("checkout");
    let actual = target_removal_refusal(build, &cache, &target, |path| path == cache);
    assert_eq!(
        actual,
        Some(format!(
            "Refusing to remove Cargo target below symlinked project cache: {}",
            cache.display()
        ))
    );
}

#[test]
fn symlinked_target_refusal_from_probe() {
    let build = Path::new("/fixture/build");
    let cache = build.join("cargo-target-v2/project");
    let target = cache.join("checkout");
    let actual = target_removal_refusal(build, &cache, &target, |path| path == target);
    assert_eq!(
        actual,
        Some(format!(
            "Refusing to remove symlinked Cargo target path: {}",
            target.display()
        ))
    );
}

#[test]
fn cleanup_errors_are_deduplicated_in_order() {
    let actual = join_cleanup_errors(["first", "second", "first", "third"].map(str::to_owned));
    assert_eq!(actual.as_deref(), Some("first; second; third"));
}
