use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, Write};

use super::{PlanFileOutcome, read_bounded};

#[test]
fn growth_after_open_is_bounded() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("plan.md");
    fs::write(&path, b"plan")?;
    let held = File::open(&path)?;
    let mut same_descriptor = held.try_clone()?;
    assert_eq!(held.metadata()?.len(), 4);
    OpenOptions::new()
        .append(true)
        .open(&path)?
        .write_all(b" changed after open")?;

    assert!(matches!(
        read_bounded(held, 4),
        Err(PlanFileOutcome::TooLarge)
    ));
    assert_eq!(same_descriptor.stream_position()?, 5);
    assert!(same_descriptor.metadata()?.len() > 5);
    Ok(())
}
