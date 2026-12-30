use super::*;

#[test]
fn startup_candidate_rejects_a_fresh_replacement() -> io::Result<()> {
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

    assert!(!selected.still_eligible());
    assert!(root.is_dir());
    Ok(())
}
