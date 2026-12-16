use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;
use chrono::DateTime;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_sessions::git_views::{
    CheckoutMode, CheckoutRead, CheckoutSession, CommitWindow, Workspace, changed_files,
    detail_commit_count, file_diff, get_session_commits, is_safe_relative_path,
    resolve_changes_workspace,
};
use gobby_sessions::ports::ProjectScope;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;
use uuid::Uuid;

#[path = "support/git.rs"]
mod git_support;

use git_support::git;

const PROJECT: Uuid = Uuid::from_u128(0x10000000_0000_0000_0000_000000000001);
const AWAY_PROJECT: Uuid = Uuid::from_u128(0x10000000_0000_0000_0000_000000000002);
const MACHINE: Uuid = Uuid::from_u128(0x60000000_0000_0000_0000_000000000001);
const AWAY_MACHINE: Uuid = Uuid::from_u128(0x60000000_0000_0000_0000_000000000002);
const FIRST: Uuid = Uuid::from_u128(0xa2000000_0000_0000_0000_000000000001);
const SECOND: Uuid = Uuid::from_u128(0xa2000000_0000_0000_0000_000000000002);
const LOCAL: CheckoutSession = CheckoutSession {
    id: FIRST,
    project_id: PROJECT,
    machine_id: MACHINE,
};
const REMOTE: CheckoutSession = CheckoutSession {
    id: SECOND,
    project_id: PROJECT,
    machine_id: AWAY_MACHINE,
};

#[derive(Default)]
struct CheckoutFixture {
    primary: Option<PathBuf>,
    isolated: Vec<Workspace>,
    isolated_fault: bool,
    isolated_calls: AtomicUsize,
    primary_calls: AtomicUsize,
}

impl CheckoutRead for CheckoutFixture {
    fn isolated_workspace(
        &self,
        _: CheckoutSession,
        _: ProjectScope,
    ) -> BoxFut<'_, Result<Vec<Workspace>, DomainError>> {
        Box::pin(async {
            self.isolated_calls.fetch_add(1, Ordering::Relaxed);
            if self.isolated_fault {
                return Err(DomainError::internal(std::io::Error::other(
                    "task lookup fixture failure",
                )));
            }
            Ok(self.isolated.clone())
        })
    }

    fn primary_checkout(
        &self,
        project: Uuid,
        machine: Uuid,
    ) -> BoxFut<'_, Result<Option<PathBuf>, DomainError>> {
        Box::pin(async move {
            self.primary_calls.fetch_add(1, Ordering::Relaxed);
            assert_eq!(project, PROJECT);
            assert_eq!(machine, MACHINE);
            Ok(self.primary.clone())
        })
    }
}

fn workspace(path: &Path) -> Workspace {
    Workspace {
        directory: path.to_path_buf(),
        project_id: PROJECT,
        base_ref: "HEAD".into(),
        mode: CheckoutMode::None,
        base_branch: None,
        base_tip: None,
    }
}

fn with_fixture(test: impl AsyncFnOnce(&Pool) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let db = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    connect_readwrite_without_grant(db.url())?.batch_execute(&format!(r"
INSERT INTO users (id, email, name, password_hash)
VALUES ('50000000-0000-0000-0000-000000000001', 'sessions-git@example.test', 'Fixture', 'synthetic');
INSERT INTO machines (id, hostname, owner_user_id)
VALUES ('{MACHINE}', 'sessions-git', '50000000-0000-0000-0000-000000000001'),
       ('{AWAY_MACHINE}', 'sessions-git-away', '50000000-0000-0000-0000-000000000001');
INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'reads-a'), ('{AWAY_PROJECT}', 'reads-b');
INSERT INTO sessions (id, external_id, source, project_id, machine_id, seq_num, created_at, updated_at) VALUES
    ('{FIRST}', '50000000-0000-0000-0000-000000000098', 'codex', '{PROJECT}', '{MACHINE}', 7,
     '2026-11-01T13:10:00-05:00', '2026-11-01T13:20:00-05:00'),
    ('{SECOND}', '50000000-0000-0000-0000-000000000098', 'claude', '{PROJECT}', '{AWAY_MACHINE}', 8,
     '2026-11-01T13:10:00-05:00', '2026-11-01T13:20:00-05:00');
"))?;
    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-sessions-git-fixture".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(test(&pool));
    drop(pool);
    db.teardown()?;
    result
}

fn window() -> CommitWindow {
    CommitWindow {
        since: DateTime::parse_from_rfc3339("2026-11-01T13:10:00-05:00")
            .expect("fixture timestamp"),
        until: DateTime::parse_from_rfc3339("2026-11-01T13:20:00-05:00")
            .expect("fixture timestamp"),
    }
}

#[test]
fn detail_commit_count_shares_offset_timeframe() -> Result<()> {
    let repo = tempfile::tempdir()?;
    git(repo.path(), &["init", "-q"], None)?;
    let mut commits = Vec::new();
    for (minute, label) in [
        ("00", "before"),
        ("12", "first"),
        ("18", "second"),
        ("30", "after"),
    ] {
        let date = format!("2026-11-01T18:{minute}:00Z");
        git(
            repo.path(),
            &["commit", "--allow-empty", "-qm", label],
            Some(&date),
        )?;
        commits.push(git(repo.path(), &["rev-parse", "HEAD"], None)?);
    }
    with_fixture(async |pool| {
        let owner = CheckoutFixture {
            primary: Some(repo.path().to_path_buf()),
            ..CheckoutFixture::default()
        };
        let window = window();
        let count = detail_commit_count(
            Some(LOCAL),
            MACHINE,
            ProjectScope::Unconfined,
            &window,
            &owner,
        )
        .await;
        assert_eq!(count, 2);
        let listed =
            get_session_commits(pool, &FIRST.to_string(), Some(PROJECT), MACHINE, 20, &owner)
                .await?;
        let listed = serde_json::to_value(listed)?;
        assert_eq!(listed["success"], json!(true));
        assert_eq!(listed["count"], json!(count));
        assert_eq!(listed["commits"][0]["hash"], json!(commits[2]));
        assert_eq!(listed["commits"][1]["hash"], json!(commits[1]));
        for (field, expected) in [("since", window.since), ("until", window.until)] {
            let observed = listed["timeframe"][field]
                .as_str()
                .expect("timeframe bound");
            assert_eq!(DateTime::parse_from_rfc3339(observed)?, expected);
        }
        assert_eq!(owner.isolated_calls.load(Ordering::Relaxed), 0);
        assert_eq!(owner.primary_calls.load(Ordering::Relaxed), 2);
        Ok(())
    })
}

#[tokio::test]
async fn changes_prefers_isolated_checkout_and_falls_back_on_lookup_error() -> Result<()> {
    let primary = tempfile::tempdir()?;
    let isolated = tempfile::tempdir()?;
    let mut chosen = workspace(isolated.path());
    chosen.mode = CheckoutMode::Worktree;
    chosen.base_ref = "synthetic-base".into();
    let owner = CheckoutFixture {
        primary: Some(primary.path().into()),
        isolated: vec![chosen.clone()],
        ..CheckoutFixture::default()
    };
    let found =
        resolve_changes_workspace(Some(REMOTE), MACHINE, ProjectScope::Unconfined, &owner).await;
    assert_eq!(found.as_ref().ok(), Some(&chosen));
    assert_eq!(owner.isolated_calls.load(Ordering::Relaxed), 1);
    assert_eq!(owner.primary_calls.load(Ordering::Relaxed), 0);

    let fallback = CheckoutFixture {
        primary: Some(primary.path().into()),
        isolated_fault: true,
        ..CheckoutFixture::default()
    };
    let found =
        resolve_changes_workspace(Some(LOCAL), MACHINE, ProjectScope::Unconfined, &fallback)
            .await?;
    assert_eq!(found, workspace(primary.path()));
    assert_eq!(fallback.primary_calls.load(Ordering::Relaxed), 1);
    Ok(())
}

/// Python serves the first claimed checkout whose directory exists
/// (`session_changes.py:205-222`). A candidate outside a confined caller's project
/// refuses before anything is stat'ed, even ahead of a live in-scope candidate.
#[tokio::test]
async fn changes_walk_isolated_candidates_in_order() -> Result<()> {
    let primary = tempfile::tempdir()?;
    let live = tempfile::tempdir()?;
    let later = tempfile::tempdir()?;
    let gone = live.path().join("removed-worktree");
    let mut missing = workspace(&gone);
    missing.mode = CheckoutMode::Worktree;
    let mut chosen = workspace(live.path());
    chosen.mode = CheckoutMode::Clone;
    chosen.base_ref = "synthetic-base".into();
    let owner = CheckoutFixture {
        primary: Some(primary.path().into()),
        isolated: vec![missing.clone(), chosen.clone(), workspace(later.path())],
        ..CheckoutFixture::default()
    };
    let found =
        resolve_changes_workspace(Some(LOCAL), MACHINE, ProjectScope::Unconfined, &owner).await?;
    assert_eq!(
        found, chosen,
        "a removed directory is skipped, the next live one wins"
    );
    assert_eq!(owner.primary_calls.load(Ordering::Relaxed), 0);

    let all_gone = CheckoutFixture {
        primary: Some(primary.path().into()),
        isolated: vec![missing.clone()],
        ..CheckoutFixture::default()
    };
    let found =
        resolve_changes_workspace(Some(LOCAL), MACHINE, ProjectScope::Unconfined, &all_gone)
            .await?;
    assert_eq!(
        found,
        workspace(primary.path()),
        "no live candidate: the primary checkout"
    );
    assert_eq!(all_gone.primary_calls.load(Ordering::Relaxed), 1);

    let mut foreign = workspace(later.path());
    foreign.project_id = AWAY_PROJECT;
    let confined = CheckoutFixture {
        primary: Some(primary.path().into()),
        isolated: vec![missing, foreign, chosen.clone()],
        ..CheckoutFixture::default()
    };
    let refused = resolve_changes_workspace(
        Some(LOCAL),
        MACHINE,
        ProjectScope::Confined(PROJECT),
        &confined,
    )
    .await;
    assert!(
        refused.is_err(),
        "a foreign candidate ahead of a live one refuses"
    );
    assert_eq!(confined.primary_calls.load(Ordering::Relaxed), 0);
    let served =
        resolve_changes_workspace(Some(LOCAL), MACHINE, ProjectScope::Unconfined, &confined)
            .await?;
    assert_eq!(
        served.project_id, AWAY_PROJECT,
        "unconfined, Python's first live candidate"
    );
    Ok(())
}

#[tokio::test]
async fn changes_and_diff_match_workspace_views() -> Result<()> {
    let repo = tempfile::tempdir()?;
    let path = repo.path();
    git(path, &["init", "-q"], None)?;
    fs::write(path.join("edited.txt"), "original\n")?;
    fs::write(path.join("gone.txt"), "deleted\n")?;
    fs::write(path.join("kept.txt"), "unchanged\n")?;
    git(
        path,
        &["add", "--", "edited.txt", "gone.txt", "kept.txt"],
        None,
    )?;
    git(
        path,
        &["commit", "-qm", "base"],
        Some("2026-11-01T18:00:00Z"),
    )?;
    fs::write(path.join("edited.txt"), "changed\n")?;
    fs::remove_file(path.join("gone.txt"))?;
    fs::write(path.join("new.txt"), "new content\n")?;
    fs::write(path.join("image.bin"), [0xff, 0x00])?;
    fs::create_dir(path.join(".gobby"))?;
    fs::create_dir_all(path.join(".claude/plans"))?;
    fs::write(path.join(".gobby/local.txt"), "internal\n")?;
    fs::write(path.join(".claude/plans/local.txt"), "plan\n")?;
    let workspace = workspace(path);
    assert_eq!(
        serde_json::to_value(changed_files(&workspace).await?)?,
        json!([
            {"path":"image.bin", "status":"W"}, {"path":"new.txt", "status":"W"},
            {"path":"edited.txt", "status":"E"}, {"path":"gone.txt", "status":"D"},
        ])
    );
    let tracked = file_diff(&workspace, "edited.txt").await?;
    assert!(tracked.contains("diff --git a/edited.txt b/edited.txt"));
    assert!(tracked.contains("\n-original\n+changed"));
    let untracked = file_diff(&workspace, "new.txt").await?;
    assert!(untracked.contains("diff --git a/new.txt b/new.txt"));
    assert!(untracked.contains("new file mode"));
    assert!(untracked.contains("\n+new content"));
    assert_eq!(file_diff(&workspace, "image.bin").await?, "");
    Ok(())
}

#[test]
fn checkout_outcomes_preserve_each_surface() -> Result<()> {
    with_fixture(async |pool| {
        let owner = CheckoutFixture::default();
        let scope = ProjectScope::Unconfined;
        let checkout = resolve_changes_workspace(Some(LOCAL), MACHINE, scope, &owner)
            .await
            .expect_err("local project checkout is missing");
        assert_eq!(checkout.class(), DomainErrorClass::Missing);
        assert_eq!(
            checkout.detail(),
            Some(&json!({
                "error":"CheckoutNotFoundError", "message":"No checkout for this session's project on this machine",
            }))
        );
        let remote = resolve_changes_workspace(Some(REMOTE), MACHINE, scope, &owner)
            .await
            .expect_err("remote checkout is inaccessible");
        assert_eq!(remote.class(), DomainErrorClass::Conflict);
        assert_eq!(
            remote.detail(),
            Some(&json!({
                "error": "MachineOwnershipMismatchError",
                "message": format!("Project_checkout {PROJECT} belongs to machine {AWAY_MACHINE}, not current machine {MACHINE}"),
            }))
        );
        let unknown = resolve_changes_workspace(None, MACHINE, scope, &owner)
            .await
            .expect_err("unknown session");
        assert_eq!(unknown.class(), DomainErrorClass::Missing);
        assert_eq!(unknown.message(), "Session working directory not found");
        for session in [Some(LOCAL), Some(REMOTE), None] {
            assert_eq!(
                detail_commit_count(session, MACHINE, scope, &window(), &owner).await,
                0
            );
        }
        let response =
            get_session_commits(pool, &FIRST.to_string(), Some(PROJECT), MACHINE, 20, &owner)
                .await?;
        assert_eq!(
            serde_json::to_value(response)?,
            json!({
                "success":false, "session_id":FIRST, "error":"Registered project checkout is unavailable",
            })
        );
        // A remote owner's commits are served through the owner channel (B9), not refused:
        // `session_commits_serve_a_remote_owner` and
        // `session_commits_refuse_an_unreachable_owner` in tests/messages.rs.
        Ok(())
    })
}

#[test]
fn get_session_commits_preserves_reference_diagnostics() -> Result<()> {
    with_fixture(async |pool| {
        let owner = CheckoutFixture::default();
        let cases = [
            ("", None, "Empty session reference"),
            (
                "unknown-project#7",
                Some(PROJECT),
                "Cannot resolve session 'unknown-project#7': project 'unknown-project' not found",
            ),
            (
                "reads-a#90",
                None,
                "Session #90 not found in project 'reads-a'",
            ),
            (
                "#7",
                None,
                "Cannot resolve session #7: project context is required for #N lookups. Pass a full UUID or ensure project context is set.",
            ),
            (
                "#90",
                Some(PROJECT),
                "Session #90 not found in project. #N refs are project-scoped; address a session in another project as '<project>#N' (project name or UUID) or by its full session UUID.",
            ),
            (
                "50000000-0000-0000-0000-000000000099",
                None,
                "Session '50000000-0000-0000-0000-000000000099' not found",
            ),
            ("no-session", None, "Session 'no-session' not found"),
        ];
        for (reference, project, expected) in cases {
            let reply = get_session_commits(pool, reference, project, MACHINE, 20, &owner).await?;
            assert_eq!(
                serde_json::to_value(reply)?,
                json!({"success":false,"error":expected}),
                "{reference}"
            );
        }
        for (reference, project) in [
            ("a2000000", Some(PROJECT)),
            ("50000000-0000-0000-0000-000000000098", Some(PROJECT)),
            ("50000000-0000-0000-0000-00000000009", None),
        ] {
            let reply = serde_json::to_value(
                get_session_commits(pool, reference, project, MACHINE, 20, &owner).await?,
            )?;
            let expected = |first, second| {
                let text = match (reference, project) {
                    ("a2000000", _) => {
                        format!("Ambiguous session '{reference}' matches: {first}, {second}...")
                    }
                    (_, Some(project)) => format!(
                        "Ambiguous session reference '{reference}' — external_id matches 2 sessions in project {project} (ids: {first}, {second}). Pass the primary-key UUID to disambiguate."
                    ),
                    (_, None) => format!(
                        "Ambiguous session prefix '{reference}' — external_id prefix matches 2 sessions in database (ids: {first}, {second}). Pass the primary-key UUID to disambiguate."
                    ),
                };
                json!({"success":false,"error":text})
            };
            assert!(
                reply == expected(FIRST, SECOND) || reply == expected(SECOND, FIRST),
                "{reference}: {reply}"
            );
        }
        assert_eq!(owner.isolated_calls.load(Ordering::Relaxed), 0);
        assert_eq!(owner.primary_calls.load(Ordering::Relaxed), 0);
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn diff_path_matches_python_on_posix() -> Result<()> {
    let root = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    fs::write(root.path().join("inside.txt"), "inside")?;
    fs::write(outside.path().join("outside.txt"), "outside")?;
    std::os::unix::fs::symlink(outside.path(), root.path().join("escape"))?;
    assert!(is_safe_relative_path(root.path(), Path::new("inside.txt")));
    assert!(!is_safe_relative_path(
        root.path(),
        Path::new("escape/outside.txt")
    ));
    assert!(!is_safe_relative_path(
        root.path(),
        Path::new("../outside.txt")
    ));
    assert!(!is_safe_relative_path(
        root.path(),
        &root.path().join("inside.txt")
    ));
    // A missing component still pops, and a link to nothing is followed.
    let link = |target: &Path, name| std::os::unix::fs::symlink(target, root.path().join(name));
    link(&outside.path().join("absent"), "dangling-out")?;
    link(Path::new("absent"), "dangling-in")?;
    for (path, safe) in [
        ("gone/../inside.txt", true),
        ("gone/../../x", false),
        ("dangling-in", true),
        ("dangling-out", false),
        ("dangling-out/../../x", false),
    ] {
        assert_eq!(
            is_safe_relative_path(root.path(), Path::new(path)),
            safe,
            "{path}"
        );
    }
    Ok(())
}

#[cfg(windows)]
#[test]
fn diff_path_matches_python_on_windows() -> Result<()> {
    use std::os::windows::fs::symlink_file;

    let temp = tempfile::tempdir()?;
    let root = temp.path().join("checkout");
    let outside = temp.path().join("outside");
    fs::create_dir(&root)?;
    fs::create_dir(&outside)?;
    let inside_file = root.join("inside.txt");
    let outside_file = outside.join("outside.txt");
    fs::create_dir(root.join("nested"))?;
    fs::write(root.join("nested/inside.txt"), "inside")?;
    fs::write(&inside_file, "inside")?;
    fs::write(&outside_file, "outside")?;
    symlink_file(&outside_file, root.join("escape.txt"))?;

    let canonical = fs::canonicalize(&inside_file)?;
    let plain = canonical
        .to_str()
        .and_then(|value| value.strip_prefix(r"\\?\"))
        .ok_or_else(|| anyhow::anyhow!("test requires a drive-letter TEMP directory"))?;
    let (drive, rooted) = plain
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("test requires a drive-letter TEMP directory"))?;
    let other_drive = if drive.eq_ignore_ascii_case("C") {
        'D'
    } else {
        'C'
    };
    assert!(is_safe_relative_path(&root, Path::new("inside.txt")));
    assert!(is_safe_relative_path(
        &root,
        Path::new(r"nested\inside.txt")
    ));
    assert!(is_safe_relative_path(&root, &canonical));
    assert!(is_safe_relative_path(&root, Path::new(plain)));
    assert!(is_safe_relative_path(&root, Path::new(rooted)));
    let forward_rooted = rooted.replace('\\', "/");
    assert!(!is_safe_relative_path(&root, Path::new(&forward_rooted)));
    let other_drive_path = format!("{other_drive}:{rooted}");
    assert!(!is_safe_relative_path(&root, Path::new(&other_drive_path)));
    assert!(!is_safe_relative_path(&root, &outside_file));
    let drive_relative = format!(r"{drive}:..\outside\outside.txt");
    assert!(!is_safe_relative_path(&root, Path::new(&drive_relative)));
    assert!(!is_safe_relative_path(
        &root,
        Path::new(r"..\outside\outside.txt")
    ));
    assert!(!is_safe_relative_path(&root, Path::new("escape.txt")));
    Ok(())
}

#[cfg(windows)]
#[test]
fn diff_path_matches_python_on_windows_unc() -> Result<()> {
    use std::path::{Component, Prefix};

    let root = std::env::var_os("GOBBY_TEST_UNC_ROOT");
    let other = std::env::var_os("GOBBY_TEST_OTHER_UNC_ROOT");
    if root.is_none() && other.is_none() {
        eprintln!("UNC assertions require GOBBY_TEST_UNC_ROOT and GOBBY_TEST_OTHER_UNC_ROOT");
        return Ok(());
    }
    let (Some(root), Some(other)) = (root, other) else {
        anyhow::bail!("configure both UNC test shares");
    };
    let root = tempfile::tempdir_in(PathBuf::from(root))?;
    let other = tempfile::tempdir_in(PathBuf::from(other))?;
    let root_path = fs::canonicalize(root.path())?;
    let other_path = fs::canonicalize(other.path())?;
    let Some(Component::Prefix(root_prefix)) = root_path.components().next() else {
        anyhow::bail!("expected a canonical UNC checkout path");
    };
    let Some(Component::Prefix(other_prefix)) = other_path.components().next() else {
        anyhow::bail!("expected a canonical UNC path on the other share");
    };
    assert!(matches!(root_prefix.kind(), Prefix::VerbatimUNC(..)));
    assert!(matches!(other_prefix.kind(), Prefix::VerbatimUNC(..)));
    assert_ne!(root_prefix, other_prefix, "fixture requires two shares");

    let inside_file = root.path().join("inside.txt");
    let outside_file = other.path().join("outside.txt");
    fs::write(&inside_file, "inside")?;
    fs::write(&outside_file, "outside")?;
    assert!(is_safe_relative_path(&root_path, &inside_file));
    assert!(is_safe_relative_path(
        &root_path,
        &fs::canonicalize(&inside_file)?
    ));
    assert!(!is_safe_relative_path(
        &root_path,
        &fs::canonicalize(&outside_file)?
    ));
    Ok(())
}
