use std::fs;
use std::io;
use std::path::PathBuf;

use anyhow::Result;
use gobby_skills::materialize::{MaterializeError, publish_literal_generation};
use gobby_skills::scanner::ScanFile;
use uuid::Uuid;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> io::Result<Self> {
        let root =
            std::env::temp_dir().join(format!("gobby-skills-materialize-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        Ok(Self(root))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn literal_generation_preserves_previous_on_interruption() -> Result<()> {
    let fixture = Fixture::new()?;
    let previous = fixture.0.join("previous");
    let candidate = fixture.0.join("candidate");
    fs::create_dir(&previous)?;
    fs::write(previous.join("report.py"), "print('previous')\n")?;
    fs::write(
        previous.join("provenance.json"),
        "{\"revision\":\"previous\"}",
    )?;
    let files = [ScanFile {
        path: "scripts/report.py",
        content: "print('candidate')\n",
    }];

    let result = publish_literal_generation(&candidate, "# Example skill", &files, |stage| {
        assert_eq!(
            fs::read_to_string(stage.join("report.py")).as_deref().ok(),
            Some("print('candidate')\n")
        );
        assert!(!candidate.exists(), "candidate exposed before publication");
        Err(MaterializeError::Interrupted)
    });

    assert_eq!(
        fs::read_to_string(previous.join("report.py"))?,
        "print('previous')\n"
    );
    assert_eq!(
        fs::read_to_string(previous.join("provenance.json"))?,
        "{\"revision\":\"previous\"}"
    );
    assert!(!candidate.exists(), "interrupted generation became visible");
    assert_eq!(result, Err(MaterializeError::Interrupted));
    Ok(())
}
