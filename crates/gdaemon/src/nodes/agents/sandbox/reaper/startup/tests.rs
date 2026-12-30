use super::*;

#[test]
fn startup_candidate_rejects_an_equally_stale_replacement_at_cleanup() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let parent = home.path().join("sandbox");
    let run = Uuid::new_v4().to_string();
    let root = parent.join(&run);
    std::fs::create_dir_all(&root)?;
    let cutoff = SystemTime::now() - Duration::from_secs(3600);
    File::open(&root)?.set_modified(cutoff - Duration::from_secs(1))?;
    let directory = held_directory::open(&parent)?;
    let selected = RootCandidate::open(&directory, &parent, &run, cutoff)?.unwrap();
    assert!(selected.still_eligible());

    std::fs::rename(&root, parent.join("old-root"))?;
    std::fs::create_dir(&root)?;
    std::fs::write(root.join("preserve"), b"replacement")?;
    File::open(&root)?.set_modified(cutoff - Duration::from_secs(1))?;

    assert!(!selected.still_eligible());
    let mut entries = 10;
    let mut bytes = 128;
    let candidates = [selected];
    let guard = |_: &Path| candidates[0].still_eligible();
    let retention = held_directory::open(home.path())?;
    let mut scope = StartupAdmission {
        is_current: &guard,
        roots: &candidates,
        owns_startup: &|| true,
        retention: &retention,
        remaining_artifact_bytes: &mut bytes,
        remaining_entries: &mut entries,
    };
    assert!(cleanup_root(&root, &mut scope).is_err());
    let reaped = SandboxReaper::new(home.path().to_owned(), &BTreeMap::new()).reap_admitted_roots(
        &run,
        std::slice::from_ref(&root),
        Some(scope),
    );
    assert_eq!(reaped.skipped_roots, 1);
    assert_eq!(reaped.removed_roots, 0);
    assert_eq!(std::fs::read(root.join("preserve"))?, b"replacement");
    Ok(())
}
