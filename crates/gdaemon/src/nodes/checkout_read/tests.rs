use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::read_files;
use crate::node_commands::checkout_read::{CheckoutReadResult, EntryKind, FilesQuery};

const PROJECT_ID: &str = "22000000-0000-4000-8000-000000000002";

struct Fixture {
    _temporary: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    temp_dir: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temporary = tempfile::tempdir()?;
        let base = temporary.path().canonicalize()?;
        let root = base.join("checkout");
        let home = base.join("home");
        let temp_dir = base.join("tmp");
        fs::create_dir_all(root.join(".gobby"))?;
        fs::create_dir_all(root.join(".git"))?;
        fs::create_dir_all(root.join("src"))?;
        fs::create_dir_all(home.join(".gobby"))?;
        fs::create_dir(&temp_dir)?;
        fs::write(
            root.join(".gobby/project.json"),
            serde_json::json!({"id": PROJECT_ID}).to_string(),
        )?;
        Ok(Self {
            _temporary: temporary,
            root,
            home,
            temp_dir,
        })
    }

    fn read(
        &self,
        cwd: &Path,
        paths: &[&Path],
        read_limit: Option<u64>,
    ) -> Result<CheckoutReadResult, &'static str> {
        read_files(
            cwd,
            &self.home,
            &self.home.join(".gobby"),
            &self.temp_dir,
            FilesQuery {
                paths: paths
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect(),
                read_limit,
            },
        )
    }
}

#[test]
fn nested_cwd_reads_ordered_file_facts_and_bounds_bytes() -> Result<()> {
    let fixture = Fixture::new()?;
    let cwd = fixture.root.join("src");
    let file = cwd.join("lib.rs");
    let missing = cwd.join("missing.rs");
    fs::write(&file, b"abcdef")?;

    let reply = fixture
        .read(&cwd, &[&file, &missing, &cwd], Some(3))
        .expect("read checkout file facts");
    assert_eq!(Path::new(&reply.root), fixture.root);
    assert_eq!(reply.project_id, PROJECT_ID);
    assert_eq!(Path::new(&reply.home), fixture.home);
    assert_eq!(Path::new(&reply.temp_dir), fixture.temp_dir);
    assert!(reply.git.is_none());
    let entries = reply.files.expect("files result");
    assert_eq!(entries.len(), 3);
    assert_eq!(Path::new(&entries[0].path), file);
    assert_eq!(Path::new(&entries[0].resolved), file);
    assert_eq!(entries[0].kind, EntryKind::File);
    assert_eq!(
        entries[0].checkout_root.as_deref().map(Path::new),
        Some(fixture.root.as_path())
    );
    assert_eq!(
        entries[0].project_root.as_deref().map(Path::new),
        Some(fixture.root.as_path())
    );
    assert_eq!(entries[0].project_id.as_deref(), Some(PROJECT_ID));
    assert_eq!(entries[0].data.as_deref(), Some("YWJj"));
    assert!(entries[0].truncated);
    assert_eq!(entries[1].kind, EntryKind::Missing);
    assert!(entries[1].data.is_none());
    assert_eq!(entries[2].kind, EntryKind::Dir);
    assert!(entries[2].data.is_none());
    Ok(())
}

#[cfg(unix)]
#[test]
fn path_resolved_outside_checkout_has_no_content_or_checkout_metadata() -> Result<()> {
    let fixture = Fixture::new()?;
    let outside = fixture.home.join(".gobby/private.txt");
    let link = fixture.root.join("link.txt");
    fs::write(&outside, b"fixture outside content")?;
    std::os::unix::fs::symlink(&outside, &link)?;

    let reply = fixture
        .read(&fixture.root, &[&link], Some(100))
        .expect("outside path is reported in the files result");
    let entries = reply.files.expect("files result");
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(Path::new(&entry.path), link);
    assert_eq!(Path::new(&entry.resolved), outside);
    assert_eq!(entry.kind, EntryKind::Outside);
    assert_eq!(entry.checkout_root, None);
    assert_eq!(entry.git_common_dir, None);
    assert_eq!(entry.project_root, None);
    assert_eq!(entry.project_id, None);
    assert_eq!(entry.data, None);
    assert!(!entry.truncated);
    Ok(())
}

#[test]
fn distinguishes_invalid_cwd_from_directory_without_a_project() -> Result<()> {
    let fixture = Fixture::new()?;
    let file = fixture.root.join("file-cwd");
    fs::write(&file, b"fixture")?;

    assert_eq!(fixture.read(&file, &[], None), Err("invalid_payload"));
    assert_eq!(
        fixture.read(&fixture.temp_dir, &[], None),
        Err("no_project_root")
    );
    Ok(())
}
