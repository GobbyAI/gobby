use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use gobby_core::admission::NodeCheckoutBinding;

use super::RegisteredCheckout;
use super::encode_reply;
use super::read_files;
use crate::node_commands::checkout_read::{CheckoutReadResult, EntryKind, FilesQuery};
use crate::nodes::agents::checkouts::hold_registered_root;

const PROJECT_ID: &str = "22000000-0000-4000-8000-000000000002";

struct Fixture {
    _temporary: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    temp_dir: PathBuf,
    directory: std::os::fd::OwnedFd,
    marker_limit: NonZeroU32,
}

impl Fixture {
    fn new() -> Result<Self> {
        Self::with_marker_limit(None)
    }

    fn with_marker_limit(marker_max_bytes: Option<NonZeroU32>) -> Result<Self> {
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
        let marker_limit = NodeCheckoutBinding {
            root_path: root.clone(),
            marker_max_bytes,
        }
        .marker_limit()
        .expect("valid fixture marker limit");
        let directory = hold_registered_root(&home, &root, PROJECT_ID.parse()?, marker_limit)
            .expect("hold the registered checkout");
        Ok(Self {
            _temporary: temporary,
            root,
            home,
            temp_dir,
            directory,
            marker_limit,
        })
    }

    fn read(
        &self,
        cwd: &Path,
        paths: &[&Path],
        read_limit: Option<u64>,
    ) -> Result<CheckoutReadResult, &'static str> {
        read_files(
            RegisteredCheckout {
                root: &self.root,
                directory: &self.directory,
                project: PROJECT_ID.parse().expect("fixture project UUID"),
                marker_limit: self.marker_limit,
            },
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

#[test]
fn checkout_facts_stop_at_the_registered_root() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::remove_dir(fixture.root.join(".git"))?;
    let parent = fixture.root.parent().expect("checkout fixture parent");
    fs::create_dir(parent.join(".git"))?;
    let file = fixture.root.join("src/file");
    fs::write(&file, b"ok")?;

    let reply = fixture
        .read(&fixture.root, &[&file], Some(8))
        .expect("read a file inside the registered root");
    let entries = reply.files.expect("files result");
    assert_eq!(entries[0].kind, EntryKind::File);
    assert_eq!(entries[0].data.as_deref(), Some("b2s="));
    assert_eq!(entries[0].checkout_root, None);
    assert_eq!(entries[0].git_common_dir, None);
    Ok(())
}

#[test]
fn registered_admission_and_file_reads_share_the_custom_marker_limit() -> Result<()> {
    let fixture = Fixture::with_marker_limit(NonZeroU32::new(64))?;
    let marker = fixture.root.join(".gobby/project.json");
    let mut contents = fs::read(&marker)?;
    contents.resize(64, b' ');
    fs::write(&marker, &contents)?;
    assert!(fixture.read(&fixture.root, &[], None).is_ok());

    contents.push(b' ');
    fs::write(&marker, &contents)?;
    assert!(
        hold_registered_root(
            &fixture.home,
            &fixture.root,
            PROJECT_ID.parse()?,
            fixture.marker_limit,
        )
        .is_none()
    );
    assert_eq!(fixture.read(&fixture.root, &[], None), Err("outside"));
    Ok(())
}

#[test]
fn replacement_root_cannot_borrow_the_held_checkout_identity() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::rename(&fixture.root, fixture.root.with_extension("previous"))?;
    fs::create_dir_all(fixture.root.join(".gobby"))?;
    fs::write(
        fixture.root.join(".gobby/project.json"),
        serde_json::json!({"id": PROJECT_ID}).to_string(),
    )?;
    let replacement = fixture.root.join("file");
    fs::write(&replacement, b"replacement checkout")?;

    assert_eq!(
        fixture.read(&fixture.root, &[&replacement], Some(32)),
        Err("outside")
    );
    Ok(())
}

#[test]
fn cwd_cannot_switch_projects_below_the_registered_root() -> Result<()> {
    let fixture = Fixture::new()?;
    let nested = fixture.root.join("src");
    fs::create_dir(nested.join(".gobby"))?;
    fs::write(
        nested.join(".gobby/project.json"),
        serde_json::json!({"id": "22000000-0000-4000-8000-000000000003"}).to_string(),
    )?;

    assert_eq!(fixture.read(&nested, &[], None), Err("outside"));
    Ok(())
}

#[test]
fn the_registered_root_grants_direct_and_alias_reads_into_a_nested_project() -> Result<()> {
    let fixture = Fixture::new()?;
    let nested = fixture.root.join("src/nested");
    let nested_id = "22000000-0000-4000-8000-000000000003";
    fs::create_dir_all(nested.join(".gobby"))?;
    fs::write(
        nested.join(".gobby/project.json"),
        serde_json::json!({"id": nested_id}).to_string(),
    )?;
    let file = nested.join("file");
    fs::write(&file, b"nested project content")?;
    let alias = fixture.root.join("alias");
    std::os::unix::fs::symlink(&file, &alias)?;

    let reply = fixture
        .read(&fixture.root, &[&file, &alias], Some(32))
        .expect("classify nested project operands");
    let entries = reply.files.expect("files result");
    assert_eq!(entries.len(), 2);
    for (entry, requested) in entries.iter().zip([&file, &alias]) {
        assert_eq!(Path::new(&entry.path), requested);
        assert_eq!(Path::new(&entry.resolved), file);
        assert_eq!(entry.kind, EntryKind::File);
        assert_eq!(
            entry.checkout_root.as_deref().map(Path::new),
            Some(fixture.root.as_path())
        );
        assert_eq!(
            entry.git_common_dir.as_deref().map(Path::new),
            Some(fixture.root.join(".git").as_path())
        );
        assert_eq!(
            entry.project_root.as_deref().map(Path::new),
            Some(nested.as_path())
        );
        assert_eq!(entry.project_id.as_deref(), Some(nested_id));
        assert_eq!(
            entry.data.as_deref(),
            Some("bmVzdGVkIHByb2plY3QgY29udGVudA==")
        );
        assert!(!entry.truncated);
    }
    Ok(())
}

#[test]
fn expands_node_home_and_preserves_requested_path() -> Result<()> {
    let fixture = Fixture::new()?;
    let home_file = fixture.home.join("notes");
    fs::write(&home_file, b"outside checkout")?;

    let reply = fixture
        .read(&fixture.root, &[Path::new("~/notes")], Some(32))
        .expect("classify a path relative to the node home");
    let entries = reply.files.expect("files result");
    assert_eq!(entries[0].path, "~/notes");
    assert_eq!(Path::new(&entries[0].resolved), home_file);
    assert_eq!(entries[0].kind, EntryKind::Outside);
    assert_eq!(entries[0].data, None);
    Ok(())
}

#[test]
fn invalid_nested_project_markers_do_not_abort_admitted_file_reads() -> Result<()> {
    let fixture = Fixture::with_marker_limit(NonZeroU32::new(64))?;
    let nested = fixture.root.join("src/nested");
    fs::create_dir_all(nested.join(".gobby"))?;
    let marker = nested.join(".gobby/project.json");
    let file = nested.join("file");
    let sibling = fixture.root.join("src/sibling");
    fs::write(&file, b"nested")?;
    fs::write(&sibling, b"sibling")?;

    let mut oversized = serde_json::json!({"id": PROJECT_ID})
        .to_string()
        .into_bytes();
    oversized.resize(65, b' ');
    for invalid in [b"{".as_slice(), &oversized] {
        fs::write(&marker, invalid)?;
        let entries = fixture
            .read(&fixture.root, &[&file, &sibling], Some(32))
            .expect("read both files under the registered root")
            .files
            .expect("files result");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, EntryKind::File);
        assert_eq!(entries[0].data.as_deref(), Some("bmVzdGVk"));
        assert_eq!(entries[0].project_root, None);
        assert_eq!(entries[0].project_id, None);
        assert_eq!(entries[1].kind, EntryKind::File);
        assert_eq!(entries[1].data.as_deref(), Some("c2libGluZw=="));
        assert_eq!(entries[1].project_id.as_deref(), Some(PROJECT_ID));
        assert_eq!(fixture.read(&nested, &[], None), Err("outside"));
    }
    Ok(())
}

#[test]
fn expands_named_node_account_home() -> Result<()> {
    let fixture = Fixture::new()?;
    let account = nix::unistd::User::from_uid(nix::unistd::Uid::current())?
        .expect("node test user has an account record");
    let requested = format!("~{}/gobby-checkout-read-notes", account.name);
    let expected =
        gobby_core::deployment::resolve_links(&account.dir.join("gobby-checkout-read-notes"))
            .map_err(|_| anyhow::anyhow!("could not resolve the node test account home"))?;

    let reply = fixture
        .read(&fixture.root, &[Path::new(&requested)], Some(32))
        .expect("classify a path relative to the named node account");
    let entries = reply.files.expect("files result");
    assert_eq!(entries[0].path, requested);
    assert_eq!(Path::new(&entries[0].resolved), expected);
    assert_eq!(entries[0].kind, EntryKind::Outside);
    assert_eq!(entries[0].data, None);
    Ok(())
}

#[test]
fn wire_budget_counts_the_complete_encoded_reply() -> Result<()> {
    let fixture = Fixture::new()?;
    let file = fixture.root.join("quoted\"file");
    fs::write(&file, [255, 0, 128])?;
    let result = fixture
        .read(&fixture.root, &[&file], Some(3))
        .expect("read file facts");
    let request_id = "request\"id";
    let encoded = encode_reply(result.clone(), request_id.into(), 4096).expect("encode frame");
    let frame: serde_json::Value = serde_json::from_slice(&encoded)?;
    assert_eq!(frame["type"], "reply");
    assert_eq!(frame["request_id"], request_id);
    assert_eq!(frame["result"]["files"][0]["data"], "/wCA");
    assert_eq!(
        encode_reply(result.clone(), request_id.into(), encoded.len()),
        Ok(encoded.clone())
    );
    assert_eq!(
        encode_reply(result, request_id.into(), 1),
        Err("invalid_payload")
    );
    Ok(())
}

#[test]
fn wire_budget_trims_content_without_losing_ordered_file_entries() -> Result<()> {
    let fixture = Fixture::new()?;
    let first = fixture.root.join("first\"file");
    let second = fixture.root.join("second\\file");
    let first_bytes = [255; 256];
    let second_bytes = [42; 256];
    fs::write(&first, first_bytes)?;
    fs::write(&second, second_bytes)?;
    let result = fixture
        .read(&fixture.root, &[&first, &second], Some(256))
        .expect("read both files");
    let request_id = "request\"id";
    let full = encode_reply(result.clone(), request_id.into(), 4096).expect("full reply");
    let cap = full.len() - 32;
    let encoded = encode_reply(result, request_id.into(), cap)
        .expect("reply retains both file entries under the encoded frame cap");

    assert!(encoded.len() <= cap);
    let frame: serde_json::Value = serde_json::from_slice(&encoded)?;
    assert_eq!(frame["request_id"], request_id);
    let files = frame["result"]["files"].as_array().expect("file entries");
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["path"], first.to_str().expect("fixture path"));
    assert_eq!(files[1]["path"], second.to_str().expect("fixture path"));
    assert_eq!(files[0]["truncated"], false);
    assert_eq!(files[1]["truncated"], true);
    let first_data = STANDARD.decode(files[0]["data"].as_str().expect("complete first file"))?;
    assert_eq!(first_data, first_bytes);
    let second_data = STANDARD.decode(files[1]["data"].as_str().expect("partial second file"))?;
    assert!(!second_data.is_empty());
    assert!(second_data.len() < second_bytes.len());
    assert!(second_bytes.starts_with(&second_data));
    Ok(())
}
