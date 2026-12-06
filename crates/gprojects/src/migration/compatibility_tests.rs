//! Isolated preflight compatibility and descriptor-budget regressions.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;

use serde_json::json;

use super::supported::{Progress, apply};
use super::{MigrationError, MigrationReport, SingletonClaim, migrate};

type Result<T> = std::result::Result<T, MigrationError>;
const PERSONAL: &str = "_personal";
const ATTACHMENTS: &str = "attachments";

struct FixtureClaim;
impl SingletonClaim for FixtureClaim {}

struct ImportFixture {
    home: tempfile::TempDir,
    files: tempfile::TempDir,
}

impl ImportFixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        fs::set_permissions(files.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            home.path().join("bootstrap.yaml"),
            format!(
                "datastore_mode: local\nfiles_home: {}\n",
                json!(files.path())
            ),
        )
        .unwrap();
        fs::create_dir(home.path().join("personal")).unwrap();
        fs::create_dir(home.path().join("projects")).unwrap();
        fs::write(home.path().join("personal/USER.md"), b"profile").unwrap();
        Self { home, files }
    }

    async fn migrate(&self) -> Result<MigrationReport> {
        migrate(self.home.path(), &FixtureClaim, None).await
    }

    fn assert_profile_moved(&self) {
        assert_eq!(
            fs::read(self.files.path().join("USER.md")).unwrap(),
            b"profile"
        );
        assert!(!self.home.path().join("personal/USER.md").exists());
    }
}

#[tokio::test]
async fn import_parity_unrelated_personal_links_remain_intact() {
    let fixture = ImportFixture::new();
    let personal = fixture.files.path().join(PERSONAL);
    fs::create_dir(&personal).unwrap();
    let external = tempfile::tempdir().unwrap();
    let original = external.path().join("document");
    fs::write(&original, b"elsewhere").unwrap();
    symlink(&original, personal.join("link")).unwrap();
    fs::hard_link(&original, personal.join("hard-link")).unwrap();
    fixture.migrate().await.unwrap();
    fixture.assert_profile_moved();
    assert_eq!(fs::read_link(personal.join("link")).unwrap(), original);
    assert_eq!(fs::read(personal.join("hard-link")).unwrap(), b"elsewhere");
}

#[tokio::test]
async fn import_parity_project_link_without_attachments_is_skipped() {
    let fixture = ImportFixture::new();
    let external = tempfile::tempdir().unwrap();
    let project = fixture.home.path().join("projects/linked");
    let target = external.path().canonicalize().unwrap();
    symlink(&target, &project).unwrap();
    let indirect = fixture.home.path().join("target-alias");
    symlink(&target, &indirect).unwrap();
    let chain = fixture.home.path().join("projects/chain");
    let relative = Path::new("../target-alias");
    symlink(relative, &chain).unwrap();
    #[cfg(target_vendor = "apple")]
    let absolute_alias = {
        let alias = fixture.home.path().join("projects/absolute-alias");
        let directory = tempfile::tempdir_in("/private/tmp").unwrap();
        let alternate = Path::new("/tmp").join(directory.path().file_name().unwrap());
        symlink(&alternate, &alias).unwrap();
        (alias, alternate, directory)
    };
    fixture.migrate().await.unwrap();
    fixture.assert_profile_moved();
    assert_eq!(fs::read_link(project).unwrap(), target);
    assert_eq!(fs::read_link(chain).unwrap(), relative);
    #[cfg(target_vendor = "apple")]
    assert_eq!(fs::read_link(absolute_alias.0).unwrap(), absolute_alias.1);
}

#[tokio::test]
async fn import_parity_dangling_project_link_is_skipped() {
    let fixture = ImportFixture::new();
    let project = fixture.home.path().join("projects/dangling");
    let target = Path::new("../absent");
    symlink(target, &project).unwrap();
    fixture.migrate().await.unwrap();
    fixture.assert_profile_moved();
    assert_eq!(fs::read_link(project).unwrap(), target);
}

#[tokio::test]
async fn import_parity_linked_project_attachments_require_local_source() {
    let fixture = ImportFixture::new();
    let external = tempfile::tempdir().unwrap();
    let target = external.path().canonicalize().unwrap();
    let original = target.join("attachments/ab/id/file.png");
    fs::create_dir_all(original.parent().unwrap()).unwrap();
    fs::write(&original, b"external").unwrap();
    let project = fixture
        .home
        .path()
        .canonicalize()
        .unwrap()
        .join("projects/linked");
    symlink(&target, &project).unwrap();
    let error = fixture.migrate().await.unwrap_err();
    assert_eq!(error.code(), "linked_project_attachments");
    let detail = error.to_string();
    assert!(detail.contains(project.to_str().unwrap()));
    assert!(detail.contains(target.to_str().unwrap()));
    assert!(detail.contains("then rerun"));
    assert_eq!(fs::read(&original).unwrap(), b"external");
    assert_eq!(fs::read_link(project).unwrap(), target);
    assert_eq!(
        fs::read(fixture.home.path().join("personal/USER.md")).unwrap(),
        b"profile"
    );
    assert!(fs::read_dir(fixture.files.path()).unwrap().next().is_none());
}

#[tokio::test]
async fn import_parity_gobby_home_may_be_a_symlink() {
    let fixture = ImportFixture::new();
    let links = tempfile::tempdir().unwrap();
    let home_alias = links.path().join("owner");
    symlink(fixture.home.path(), &home_alias).unwrap();
    migrate(&home_alias, &FixtureClaim, None).await.unwrap();
    fixture.assert_profile_moved();
    assert_eq!(fs::read_link(home_alias).unwrap(), fixture.home.path());
}

#[tokio::test]
async fn import_parity_round_two_existing_seed_links_are_preserved() {
    let fixture = ImportFixture::new();
    let external = tempfile::tempdir().unwrap();
    let personal = fixture.files.path().join(PERSONAL);
    fs::create_dir(&personal).unwrap();
    for name in ["notes", "reminders"] {
        let target = external.path().join(name);
        fs::create_dir(&target).unwrap();
        fs::write(target.join("existing"), name).unwrap();
        symlink(target, personal.join(name)).unwrap();
    }

    fixture.migrate().await.unwrap();

    fixture.assert_profile_moved();
    for name in ["notes", "reminders"] {
        let target = external.path().join(name);
        assert_eq!(fs::read_link(personal.join(name)).unwrap(), target);
        assert_eq!(fs::read(target.join("existing")).unwrap(), name.as_bytes());
    }
}

#[tokio::test]
async fn import_parity_round_two_unneeded_profile_link_is_preserved() {
    let fixture = ImportFixture::new();
    let external = tempfile::tempdir().unwrap();
    let target = external.path().join("external-profile");
    fs::write(&target, b"existing profile").unwrap();
    let profile = fixture.files.path().join("USER.md");
    symlink(&target, &profile).unwrap();
    fs::remove_file(fixture.home.path().join("personal/USER.md")).unwrap();
    fs::write(fixture.home.path().join("personal/extra.md"), b"leftover").unwrap();

    fixture.migrate().await.unwrap();

    assert_eq!(fs::read_link(profile).unwrap(), target);
    assert_eq!(fs::read(target).unwrap(), b"existing profile");
    assert_eq!(
        fs::read(fixture.files.path().join("_personal/extra.md")).unwrap(),
        b"leftover"
    );
}

#[tokio::test]
async fn import_parity_round_two_linked_projects_root_without_pending_attachments_is_skipped() {
    let fixture = ImportFixture::new();
    let external = tempfile::tempdir().unwrap();
    let target = external.path().canonicalize().unwrap();
    let empty = target.join("project/attachments/empty");
    fs::create_dir_all(&empty).unwrap();
    let projects = fixture.home.path().join("projects");
    fs::remove_dir(&projects).unwrap();
    symlink(&target, &projects).unwrap();

    fixture.migrate().await.unwrap();

    fixture.assert_profile_moved();
    assert_eq!(fs::read_link(projects).unwrap(), target);
    assert!(empty.is_dir());
}

#[tokio::test]
async fn import_parity_round_two_linked_projects_root_with_pending_attachments_refuses_preflight() {
    let fixture = ImportFixture::new();
    let external = tempfile::tempdir().unwrap();
    let target = external.path().canonicalize().unwrap();
    let pending = target.join("project/attachments/id/file.png");
    fs::create_dir_all(pending.parent().unwrap()).unwrap();
    fs::write(&pending, b"keep these bytes").unwrap();
    let projects = fixture.home.path().canonicalize().unwrap().join("projects");
    fs::remove_dir(&projects).unwrap();
    symlink(&target, &projects).unwrap();

    let error = fixture.migrate().await.unwrap_err();

    assert_eq!(error.code(), "linked_project_attachments");
    assert!(error.to_string().contains(projects.to_str().unwrap()));
    assert!(error.to_string().contains("then rerun"));
    assert_eq!(fs::read_link(projects).unwrap(), target);
    assert_eq!(fs::read(pending).unwrap(), b"keep these bytes");
    assert!(fixture.home.path().join("personal/USER.md").is_file());
    assert!(fs::read_dir(fixture.files.path()).unwrap().next().is_none());
}

#[tokio::test]
async fn import_parity_round_two_linked_project_attachment_link_with_entries_refuses_preflight() {
    let fixture = ImportFixture::new();
    let checkout = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let target = checkout.path().canonicalize().unwrap();
    let storage_path = storage.path().canonicalize().unwrap();
    let pending = storage_path.join("file.png");
    fs::write(&pending, b"keep these bytes").unwrap();
    let project = fixture
        .home
        .path()
        .canonicalize()
        .unwrap()
        .join("projects/link");
    symlink(&target, &project).unwrap();
    symlink(&storage_path, target.join("attachments")).unwrap();

    let error = fixture.migrate().await.unwrap_err();

    assert_eq!(error.code(), "linked_project_attachments");
    let detail = error.to_string();
    assert!(detail.contains(project.to_str().unwrap()));
    assert!(detail.contains(target.to_str().unwrap()));
    assert!(detail.contains("then rerun"));
    assert_eq!(fs::read_link(project).unwrap(), target);
    assert_eq!(
        fs::read_link(target.join("attachments")).unwrap(),
        storage_path
    );
    assert_eq!(fs::read(pending).unwrap(), b"keep these bytes");
    assert!(fixture.home.path().join("personal/USER.md").is_file());
    assert!(fs::read_dir(fixture.files.path()).unwrap().next().is_none());
}

#[tokio::test]
async fn import_parity_round_two_linked_project_empty_and_dangling_attachment_links_are_skipped() {
    let fixture = ImportFixture::new();
    let external = tempfile::tempdir().unwrap();
    let empty = external.path().join("empty");
    let absent = external.path().join("absent");
    fs::create_dir(&empty).unwrap();
    for (name, storage) in [("empty-project", &empty), ("dangling-project", &absent)] {
        let target = external.path().join(name);
        fs::create_dir(&target).unwrap();
        symlink(storage, target.join("attachments")).unwrap();
        symlink(target, fixture.home.path().join("projects").join(name)).unwrap();
    }

    fixture.migrate().await.unwrap();

    fixture.assert_profile_moved();
    for (name, storage) in [("empty-project", &empty), ("dangling-project", &absent)] {
        let target = external.path().join(name);
        assert_eq!(
            fs::read_link(fixture.home.path().join("projects").join(name)).unwrap(),
            target
        );
        assert_eq!(fs::read_link(target.join("attachments")).unwrap(), *storage);
    }
}

fn descriptor_limited_child(test: &str, limit: &str) -> bool {
    const CHILD: &str = "GOBBY_MIGRATION_DESCRIPTOR_FIXTURE";
    if std::env::var_os(CHILD).is_none() {
        // Lower the limit only in the test subprocess, including when
        // the crate is run with the parallel libtest runner.
        let output = Command::new("sh")
            .args([
                "-c",
                "ulimit -n \"$1\" && shift && exec \"$@\"",
                "migration-test",
                limit,
            ])
            .arg(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(format!("migration::compatibility_tests::{test}"))
            .arg("--nocapture")
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return false;
    }
    true
}

#[tokio::test]
async fn import_parity_large_existing_destination_respects_descriptor_limit() {
    if !descriptor_limited_child(
        "import_parity_large_existing_destination_respects_descriptor_limit",
        "256",
    ) {
        return;
    }
    let fixture = ImportFixture::new();
    for directory in [PERSONAL, "_personal/notes", ATTACHMENTS] {
        let existing = fixture.files.path().join(directory);
        fs::create_dir_all(&existing).unwrap();
        for index in 0..445 {
            fs::write(existing.join(index.to_string()), b"existing").unwrap();
        }
    }
    fixture.migrate().await.unwrap();
    fixture.assert_profile_moved();
    // Simulate relocation's destination-only replay filesystem phase.
    apply(
        fixture.home.path(),
        fixture.files.path(),
        false,
        &mut Progress::default(),
    )
    .unwrap();
    assert_eq!(
        fs::read(fixture.files.path().join("attachments/444")).unwrap(),
        b"existing"
    );
    assert_eq!(
        fs::read(fixture.files.path().join("_personal/444")).unwrap(),
        b"existing"
    );
    assert_eq!(
        fs::read(fixture.files.path().join("_personal/notes/444")).unwrap(),
        b"existing"
    );
}

#[tokio::test]
async fn import_parity_large_legacy_attachment_tree_respects_descriptor_limit() {
    if !descriptor_limited_child(
        "import_parity_large_legacy_attachment_tree_respects_descriptor_limit",
        "640",
    ) {
        return;
    }
    let fixture = ImportFixture::new();
    for index in 0..556 {
        let locator = format!("attachments/project/ab/{}/{index}.png", index % 120);
        for root in [
            fixture.home.path().join("personal"),
            fixture.files.path().to_path_buf(),
        ] {
            let path = root.join(&locator);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"attachment").unwrap();
        }
    }
    let report = fixture.migrate().await.unwrap();
    fixture.assert_profile_moved();
    assert_eq!(report.skipped.len(), 556);
    let last = "attachments/project/ab/75/555.png";
    assert!(!fixture.home.path().join("personal").join(last).exists());
    assert_eq!(
        fs::read(fixture.files.path().join(last)).unwrap(),
        b"attachment"
    );
}

fn link_source_attachments(
    fixture: &ImportFixture,
    source: &str,
    target: &Path,
) -> std::path::PathBuf {
    let link = fixture.home.path().canonicalize().unwrap().join(source);
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(target, &link).unwrap();
    link
}

fn assert_source_attachment_refusal(
    fixture: &ImportFixture,
    error: &MigrationError,
    link: &Path,
    target: &Path,
) {
    let detail = error.to_string();
    assert!(detail.contains(link.to_str().unwrap()), "{detail}");
    assert!(detail.contains("then rerun"), "{detail}");
    assert_eq!(fs::read_link(link).unwrap(), target);
    assert_eq!(
        fs::read(target.join("file.png")).unwrap(),
        b"keep these bytes"
    );
    assert_eq!(
        fs::read(fixture.home.path().join("personal/USER.md")).unwrap(),
        b"profile"
    );
    assert!(fs::read_dir(fixture.files.path()).unwrap().next().is_none());
}

#[tokio::test]
async fn import_parity_source_attachment_link_in_real_project_refuses_preflight() {
    let fixture = ImportFixture::new();
    let storage = tempfile::tempdir().unwrap();
    fs::write(storage.path().join("file.png"), b"keep these bytes").unwrap();
    let link = link_source_attachments(&fixture, "projects/real/attachments", storage.path());

    let error = fixture.migrate().await.unwrap_err();

    assert_eq!(error.code(), "linked_project_attachments", "{error}");
    assert_source_attachment_refusal(&fixture, &error, &link, storage.path());
}

#[tokio::test]
async fn import_parity_source_attachment_link_in_personal_refuses_preflight() {
    let fixture = ImportFixture::new();
    let storage = tempfile::tempdir().unwrap();
    fs::write(storage.path().join("file.png"), b"keep these bytes").unwrap();
    let link = link_source_attachments(&fixture, "personal/attachments", storage.path());

    let error = fixture.migrate().await.unwrap_err();

    assert_eq!(error.code(), "linked_project_attachments", "{error}");
    assert_source_attachment_refusal(&fixture, &error, &link, storage.path());
}

#[tokio::test]
async fn import_parity_source_attachment_link_in_real_project_skips_dangling() {
    let fixture = ImportFixture::new();
    let storage = tempfile::tempdir().unwrap();
    let target = storage.path().join("missing");
    let link = link_source_attachments(&fixture, "projects/real/attachments", &target);

    fixture.migrate().await.unwrap();

    fixture.assert_profile_moved();
    assert_eq!(fs::read_link(link).unwrap(), target);
    assert!(!target.exists());
}

#[tokio::test]
async fn import_parity_source_attachment_link_in_personal_skips_dangling() {
    let fixture = ImportFixture::new();
    let storage = tempfile::tempdir().unwrap();
    let target = storage.path().join("missing");
    let link = link_source_attachments(&fixture, "personal/attachments", &target);

    fixture.migrate().await.unwrap();

    fixture.assert_profile_moved();
    assert_eq!(fs::read_link(link).unwrap(), target);
    assert!(!target.exists());
}
