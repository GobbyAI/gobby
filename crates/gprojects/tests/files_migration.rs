//! Files migration through the dormant Projects service and the old Python command.

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::project::PERSONAL_PROJECT_ID;
use gobby_projects::migration::{SingletonClaim, migrate, relocate_attachments};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

use super::attachment_upload::{MACHINE, PROJECT, database};

const ATTACHMENT: &str = "88434395-f56d-4d0f-a9d1-423dbf7e7d4b";
const PROFILE: &str = "kept profile";
const NOTE: &str = "kept note";
const PAYLOAD: &str = "kept attachment";

struct FixtureClaim;
impl SingletonClaim for FixtureClaim {}

struct MigrationFixture {
    _directory: TempDir,
    home: PathBuf,
    files: PathBuf,
    user: PathBuf,
}

impl MigrationFixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let home = root.join("gobby-home");
        let files = root.join("files");
        let user = root.join("user-home");
        for path in [&home, &files, &user] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let bootstrap = home.join("bootstrap.yaml");
        let path = serde_json::to_string(files.to_str().unwrap()).unwrap();
        fs::write(
            &bootstrap,
            format!("datastore_mode: local\nfiles_home: {path}\n"),
        )
        .unwrap();
        fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600)).unwrap();
        Self {
            _directory: directory,
            home,
            files,
            user,
        }
    }

    fn seed_legacy(&self) {
        write(&self.home.join("personal/USER.md"), PROFILE);
        write(&self.home.join("personal/notes/note.md"), NOTE);
        write(&self.home.join("personal").join(final_locator()), PAYLOAD);
        write(&self.home.join("comms_attachments/keep"), "comms bytes");
    }

    fn configure(&self, bootstrap: &str) {
        fs::write(self.home.join("bootstrap.yaml"), bootstrap).unwrap();
    }

    async fn python_cli(&self) -> Output {
        let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let home = self.home.clone();
        let user = self.user.clone();
        tokio::task::spawn_blocking(move || {
            Command::new("uv")
                .args(["run", "--no-sync", "--project"])
                .arg(project)
                .args(["python", "-m", "gobby.cli", "files", "migrate"])
                .current_dir(&user)
                .env("HOME", &user)
                .env("GOBBY_HOME", &home)
                .env("GOBBY_TEST_PROTECT", "1")
                .output()
                .expect("run the repository Python CLI in the isolated fixture")
        })
        .await
        .unwrap()
    }
}

fn final_locator() -> String {
    format!("attachments/{PROJECT}/88/{ATTACHMENT}/pixel.png")
}

fn old_locator() -> String {
    format!("_personal/{}", final_locator())
}

fn write(path: &Path, payload: &str) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path.parent().unwrap())
        .unwrap();
    fs::write(path, payload).unwrap();
}

fn read(path: &Path) -> Option<String> {
    match fs::read_to_string(path) {
        Ok(payload) => Some(payload),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("reading {}: {error}", path.display()),
    }
}

fn python_report() -> Value {
    json!({
        "status": "success",
        "published": ["profile:USER.md", "leftover:_personal/notes", format!("attachments:{}", old_locator())],
        "skipped": [],
        "seeded": ["_personal/reminders"],
        "rewritten_attachments": 0,
        "unrewritten_attachments": [],
    })
}

async fn seed_attachment(pool: &Pool, local_path: &str) -> Uuid {
    let id = Uuid::parse_str(ATTACHMENT).unwrap();
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO chat_attachments
           (id, machine_id, project_id, filename, mime_type, size_bytes, local_path, published)
         VALUES ($1, $2, $3, 'pixel.png', 'image/png', $4, $5, TRUE)",
            &[
                &id,
                &Uuid::parse_str(MACHINE).unwrap(),
                &Uuid::parse_str(PROJECT).unwrap(),
                &(PAYLOAD.len() as i32),
                &local_path,
            ],
        )
        .await
        .unwrap();
    id
}

async fn locator(pool: &Pool, id: Uuid) -> String {
    pool.get()
        .await
        .unwrap()
        .query_one(
            "SELECT local_path FROM chat_attachments WHERE id = $1",
            &[&id],
        )
        .await
        .unwrap()
        .get(0)
}

async fn fixture_ddl(database: &RunDatabase, sql: &'static str) {
    let url = database.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .unwrap()
            .batch_execute(sql)
            .unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn command_matches_python() {
    let fixture = MigrationFixture::new();
    fixture.seed_legacy();
    let result = migrate(&fixture.home, &FixtureClaim, None).await;
    assert_eq!(
        read(&fixture.files.join("USER.md")).as_deref(),
        Some(PROFILE)
    );
    assert_eq!(
        read(&fixture.files.join("_personal/notes/note.md")).as_deref(),
        Some(NOTE)
    );
    assert!(!fixture.home.join("personal/USER.md").exists());
    assert!(!fixture.home.join("personal/notes/note.md").exists());
    assert_eq!(
        read(&fixture.home.join("comms_attachments/keep")).as_deref(),
        Some("comms bytes")
    );
    let mut report = result.unwrap().to_json();
    report["published"][2] = json!(format!("attachments:{}", old_locator()));
    assert_eq!(report, python_report());
    assert!(fixture.files.join("_personal/reminders").is_dir());
    let identity = fs::read(fixture.files.join("_personal/.gobby/project.json")).unwrap();
    let identity: Value = serde_json::from_slice(&identity).unwrap();
    assert_eq!(identity["id"], PERSONAL_PROJECT_ID);
    assert_eq!(identity["name"], "_personal");

    let blocked = MigrationFixture::new();
    blocked.seed_legacy();
    write(&blocked.files.join("unrecognized"), "foreign data");
    let error = migrate(&blocked.home, &FixtureClaim, None)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "unrecognized");
    assert_eq!(
        read(&blocked.files.join("unrecognized")).as_deref(),
        Some("foreign data")
    );
    assert!(!blocked.files.join("USER.md").exists());
    assert_eq!(
        read(&blocked.home.join("personal/USER.md")).as_deref(),
        Some(PROFILE)
    );

    let overlapping = MigrationFixture::new();
    overlapping.seed_legacy();
    let notes = overlapping.home.join("personal/notes");
    let root = serde_json::to_string(notes.to_str().unwrap()).unwrap();
    overlapping.configure(&format!("datastore_mode: local\nfiles_home: {root}\n"));
    let error = migrate(&overlapping.home, &FixtureClaim, None)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "overlap");
    assert_eq!(read(&notes.join("note.md")).as_deref(), Some(NOTE));
    assert_eq!(
        read(&overlapping.home.join("personal/USER.md")).as_deref(),
        Some(PROFILE)
    );
    assert!(!notes.join("USER.md").exists());
    assert!(!notes.join("attachments").exists());
}

#[tokio::test]
async fn relocation_replays_without_loss() {
    let Some((database, pool)) = database().await else {
        return;
    };
    let fixture = MigrationFixture::new();
    let old = fixture.files.join(old_locator());
    let new = fixture.files.join(final_locator());
    write(&old, PAYLOAD);
    write(&fixture.home.join("personal/USER.md"), PROFILE);
    let id = seed_attachment(&pool, &old_locator()).await;
    fixture_ddl(
        &database,
        "CREATE FUNCTION attachment_fixture.abort_locator() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN RAISE EXCEPTION 'fixture interrupted locator rewrite'; END;
         $$;
         CREATE TRIGGER fixture_abort_locator BEFORE UPDATE OF local_path ON chat_attachments
           FOR EACH ROW WHEN (OLD.local_path IS DISTINCT FROM NEW.local_path)
           EXECUTE FUNCTION attachment_fixture.abort_locator();",
    )
    .await;

    let interrupted = relocate_attachments(&fixture.home, &FixtureClaim, &pool).await;
    assert_eq!(read(&new).as_deref(), Some(PAYLOAD));
    assert_eq!(locator(&pool, id).await, old_locator());
    let error = interrupted.unwrap_err();
    assert!(
        error
            .published()
            .contains(&format!("attachments:{}", final_locator()))
    );
    fixture_ddl(
        &database,
        "DROP TRIGGER fixture_abort_locator ON chat_attachments",
    )
    .await;

    let report = relocate_attachments(&fixture.home, &FixtureClaim, &pool)
        .await
        .unwrap();
    assert_eq!(report.rewritten_attachments, 1);
    assert!(report.unrewritten_attachments.is_empty());
    assert_eq!(locator(&pool, id).await, final_locator());
    assert_eq!(read(&new).as_deref(), Some(PAYLOAD));
    assert!(!old.exists());

    // An equal second copy left by an interrupted publish also converges safely.
    write(&old, PAYLOAD);
    relocate_attachments(&fixture.home, &FixtureClaim, &pool)
        .await
        .unwrap();
    assert!(!old.exists());
    assert_eq!(read(&new).as_deref(), Some(PAYLOAD));
    assert_eq!(locator(&pool, id).await, final_locator());
    assert_eq!(
        read(&fixture.home.join("personal/USER.md")).as_deref(),
        Some(PROFILE)
    );
    assert!(!fixture.files.join("USER.md").exists());

    write(&old, "divergent source");
    let earlier = fixture.files.join(format!(
        "_personal/attachments/{PROJECT}/11/116cd7a8-53c9-4de2-bd39-6d88905c375e/another.txt"
    ));
    write(&earlier, "unrelated earlier leaf");
    let earlier_destination = fixture.files.join(
        earlier
            .strip_prefix(fixture.files.join("_personal"))
            .unwrap(),
    );
    let refused = relocate_attachments(&fixture.home, &FixtureClaim, &pool)
        .await
        .unwrap_err();
    assert_eq!(refused.code(), "divergent");
    assert_eq!(read(&old).as_deref(), Some("divergent source"));
    assert_eq!(read(&new).as_deref(), Some(PAYLOAD));
    assert_eq!(read(&earlier).as_deref(), Some("unrelated earlier leaf"));
    assert!(!earlier_destination.exists());
    assert_eq!(locator(&pool, id).await, final_locator());

    for (bootstrap, code) in [
        (
            "datastore_mode: remote\nhub_daemon_url: http://127.0.0.1:9\n",
            "remote_target",
        ),
        ("datastore_mode: local\n", "missing_files_home"),
    ] {
        let blocked = MigrationFixture::new();
        blocked.seed_legacy();
        let owned_existing = blocked.files.join(old_locator());
        write(&owned_existing, PAYLOAD);
        blocked.configure(bootstrap);
        let import = migrate(&blocked.home, &FixtureClaim, Some(&pool)).await;
        let relocation = relocate_attachments(&blocked.home, &FixtureClaim, &pool).await;
        assert_eq!(import.unwrap_err().code(), code, "legacy import");
        assert_eq!(relocation.unwrap_err().code(), code, "one-time relocation");
        assert_eq!(
            read(&blocked.home.join("personal/USER.md")).as_deref(),
            Some(PROFILE)
        );
        assert_eq!(
            read(&blocked.home.join("personal").join(final_locator())).as_deref(),
            Some(PAYLOAD)
        );
        assert_eq!(read(&owned_existing).as_deref(), Some(PAYLOAD));
        assert!(!blocked.files.join("USER.md").exists());
        assert!(!blocked.files.join(final_locator()).exists());
        assert_eq!(locator(&pool, id).await, final_locator());
    }

    let legacy = MigrationFixture::new();
    legacy.seed_legacy();
    let personal = legacy.home.join("personal").join(final_locator());
    let project_source = legacy.home.join(format!(
        "projects/{PROJECT}/attachments/88/{ATTACHMENT}/pixel.png"
    ));
    let legacy_destination = legacy.files.join(final_locator());
    pool.get()
        .await
        .unwrap()
        .execute(
            "UPDATE chat_attachments SET local_path = $2 WHERE id = $1",
            &[&id, &old_locator()],
        )
        .await
        .unwrap();
    write(&project_source, "project copy differs");

    let refused = migrate(&legacy.home, &FixtureClaim, Some(&pool))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), "collision");
    assert_eq!(read(&personal).as_deref(), Some(PAYLOAD));
    assert_eq!(
        read(&project_source).as_deref(),
        Some("project copy differs")
    );
    assert!(!legacy.files.join("USER.md").exists());
    assert!(!legacy_destination.exists());
    assert_eq!(locator(&pool, id).await, old_locator());

    write(&project_source, PAYLOAD);
    let imported = migrate(&legacy.home, &FixtureClaim, Some(&pool))
        .await
        .unwrap();
    let entry = format!("attachments:{}", final_locator());
    assert_eq!(
        imported
            .published
            .iter()
            .filter(|path| *path == &entry)
            .count(),
        1
    );
    assert_eq!(
        imported
            .skipped
            .iter()
            .filter(|path| *path == &entry)
            .count(),
        1
    );
    assert_eq!(imported.rewritten_attachments, 1);
    assert!(imported.unrewritten_attachments.is_empty());
    assert_eq!(read(&legacy_destination).as_deref(), Some(PAYLOAD));
    assert!(!personal.exists());
    assert!(!project_source.exists());
    assert_eq!(locator(&pool, id).await, final_locator());
}

#[tokio::test]
async fn layout_waiver_is_case_specific() {
    let fixture = MigrationFixture::new();
    fixture.seed_legacy();
    let result = migrate(&fixture.home, &FixtureClaim, None).await;
    assert_eq!(
        read(&fixture.files.join(final_locator())).as_deref(),
        Some(PAYLOAD)
    );
    assert!(!fixture.home.join("personal").join(final_locator()).exists());
    assert!(!fixture.files.join(old_locator()).exists());
    let mut waived = python_report();
    waived["published"][2] = json!(format!("attachments:{}", final_locator()));
    assert_eq!(result.unwrap().to_json(), waived);
    assert_eq!(
        read(&fixture.files.join("USER.md")).as_deref(),
        Some(PROFILE)
    );
    assert_eq!(
        read(&fixture.files.join("_personal/notes/note.md")).as_deref(),
        Some(NOTE)
    );
}

#[tokio::test]
async fn python_migrate_refuses_relocated_tree() {
    let python_only = MigrationFixture::new();
    python_only.seed_legacy();
    let output = python_only.python_cli().await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        python_report()
    );

    let fixture = MigrationFixture::new();
    fixture.seed_legacy();
    let result = migrate(&fixture.home, &FixtureClaim, None).await;
    // Make another legacy source available so the old verb must refuse before mutating it.
    let probe = fixture.home.join("personal/later/keep.txt");
    write(&probe, "untouched source");
    let output = fixture.python_cli().await;
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        "Error: unrecognized destination content: attachments"
    );
    assert!(output.stdout.is_empty());
    assert_eq!(read(&probe).as_deref(), Some("untouched source"));
    assert!(!fixture.files.join("_personal/later").exists());
    assert_eq!(
        read(&fixture.files.join(final_locator())).as_deref(),
        Some(PAYLOAD)
    );
    assert!(result.is_ok());
}
