use super::*;
use gobby_core::git_child::{GitExit, run_git};
use std::{ffi::OsString, fs, time::Duration};

const TASK: Uuid = Uuid::from_u128(1);
const RUN: Uuid = Uuid::from_u128(0x12345678000000000000000000000002);
const MESSAGE: &str =
    "gobby: auto-checkpoint for task 00000000-0000-0000-0000-000000000001 (run 12345678)";

fn git(cwd: &Path, args: &[&str]) -> String {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let output = run_git(cwd, &args, None, Duration::from_secs(30)).expect("run fixture Git");
    assert_eq!(output.status, GitExit::Code(0), "fixture Git failed");
    String::from_utf8(output.stdout).expect("fixture Git stdout is UTF-8")
}

fn init_repo(cwd: &Path) {
    git(cwd, &["init", "--quiet", "--template=", "-b", "fixture"]);
    git(cwd, &["config", "user.name", "Checkpoint Fixture"]);
    git(cwd, &["config", "user.email", "fixture@example.invalid"]);
    git(cwd, &["config", "commit.gpgsign", "false"]);
    git(cwd, &["config", "core.hooksPath", ".git/no-hooks"]);
    git(cwd, &["config", "status.showUntrackedFiles", "normal"]);
    git(cwd, &["config", "core.autocrlf", "false"]);
}

fn commit_file(cwd: &Path) -> String {
    fs::write(cwd.join("tracked"), "original\n").unwrap();
    git(cwd, &["add", "tracked"]);
    git(cwd, &["commit", "--quiet", "-m", "initial"]);
    git(cwd, &["rev-parse", "HEAD"]).trim_end().to_owned()
}

#[cfg(unix)]
#[tokio::test]
async fn held_checkpoint_stages_locally_and_preserves_the_real_checkout() -> Result<()> {
    use gobby_core::git_checkout::{CheckpointView, HeldCheckoutGit};

    let repo = tempfile::tempdir()?;
    let cwd = repo.path().canonicalize()?;
    init_repo(&cwd);
    let head = commit_file(&cwd);
    let held = HeldCheckoutGit::open(&cwd, File::open(&cwd)?)?;
    let mut clean = CheckpointView::open(&held).await?;
    assert!(
        stage_held_checkpoint(&mut clean, TASK, RUN)
            .await?
            .is_none()
    );
    drop(clean);

    fs::write(cwd.join("tracked"), "staged\n")?;
    git(&cwd, &["add", "tracked"]);
    fs::write(cwd.join("tracked"), "working copy\n")?;
    fs::write(cwd.join("untracked"), "leave alone\n")?;
    let index = cwd.join(".git/index");
    let before = fs::read(&index)?;
    let mut view = CheckpointView::open(&held).await?;
    let checkpoint = stage_held_checkpoint(&mut view, TASK, RUN)
        .await?
        .expect("dirty checkout yields a privately staged checkpoint");
    assert_eq!(checkpoint.parent.as_str(), head);
    assert_ne!(checkpoint.commit, checkpoint.parent);
    assert_eq!(checkpoint.files_changed, 2);
    assert_eq!(checkpoint.message, MESSAGE);
    assert_eq!(view.status().await?, b"M  tracked\0?? untracked\0");
    assert_eq!(fs::read(index)?, before);
    assert_eq!(git(&cwd, &["show", ":tracked"]), "staged\n");
    assert_eq!(git(&cwd, &["rev-parse", "HEAD"]).trim_end(), head);
    assert_eq!(git(&cwd, &["for-each-ref", "refs/gobby/ckpt"]), "");
    let args = ["cat-file", "-e", checkpoint.commit.as_str()].map(OsString::from);
    let object = run_git(&cwd, &args, None, Duration::from_secs(30))?;
    assert_ne!(object.status, GitExit::Code(0));
    Ok(())
}

#[cfg(unix)]
#[test]
fn held_checkpoint_counts_renames_and_multiline_paths_once() -> Result<()> {
    assert_eq!(count_status_entries(b"R  new\0old\0?? line\nbreak\0")?, 2);
    assert!(count_status_entries(b"R  new\0").is_err());
    Ok(())
}

#[tokio::test]
async fn checkpoints_tracked_work_under_sequenced_ref_and_preserves_staging() {
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path();
    init_repo(cwd);
    let head = commit_file(cwd);

    fs::write(cwd.join("tracked"), "staged\n").unwrap();
    git(cwd, &["add", "tracked"]);
    fs::write(cwd.join("tracked"), "unstaged\n").unwrap();
    fs::write(cwd.join("untracked"), "leave alone\n").unwrap();
    let index = cwd.join(".git/index");
    let original_index = fs::read(&index).unwrap();

    let checkpoint = create_git_commit(cwd, TASK, RUN)
        .await
        .unwrap()
        .expect("dirty repo");
    let reference = format!("refs/gobby/ckpt/{TASK}/2");
    let runner = checkpoint_git();
    publish_git_ref(&runner, cwd, &reference, &checkpoint.commit_sha)
        .await
        .unwrap();
    assert!(
        publish_git_ref(&runner, cwd, &reference, &head)
            .await
            .is_err()
    );
    assert_eq!(fs::read(index).unwrap(), original_index);
    assert_eq!(
        git(cwd, &["rev-parse", &reference]).trim_end(),
        checkpoint.commit_sha
    );
    assert_eq!(checkpoint.parent_sha, head);
    assert_eq!(checkpoint.message, MESSAGE);
    assert_eq!(checkpoint.files_changed, 2);
    assert_eq!(
        git(cwd, &["show", "-s", "--format=%P", &reference]).trim_end(),
        head
    );
    assert_eq!(
        git(cwd, &["show", "-s", "--format=%s", &reference]).trim_end(),
        MESSAGE
    );
    assert_eq!(
        git(cwd, &["ls-tree", "--name-only", &reference]),
        "tracked\n"
    );
    assert_eq!(
        git(cwd, &["show", &format!("{reference}:tracked")]),
        "unstaged\n"
    );
    assert_eq!(
        git(cwd, &["symbolic-ref", "HEAD"]).trim_end(),
        "refs/heads/fixture"
    );
    assert_eq!(git(cwd, &["rev-parse", "HEAD"]).trim_end(), head);
    assert_eq!(git(cwd, &["show", ":tracked"]), "staged\n");
    assert_eq!(
        fs::read_to_string(cwd.join("tracked")).unwrap(),
        "unstaged\n"
    );
    assert_eq!(
        fs::read_to_string(cwd.join("untracked")).unwrap(),
        "leave alone\n"
    );
}

#[tokio::test]
async fn clean_checkout_skips_but_untracked_only_still_counts_as_dirty() {
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path();
    init_repo(cwd);
    let head = commit_file(cwd);

    assert!(create_git_commit(cwd, TASK, RUN).await.unwrap().is_none());
    fs::write(cwd.join("untracked"), "leave alone\n").unwrap();
    let checkpoint = create_git_commit(cwd, TASK, RUN)
        .await
        .unwrap()
        .expect("porcelain has an untracked entry");
    assert_eq!(checkpoint.files_changed, 1);
    assert_eq!(
        git(cwd, &["show", "-s", "--format=%T", &checkpoint.commit_sha]),
        git(cwd, &["show", "-s", "--format=%T", &head])
    );
}

#[tokio::test]
async fn git_failure_after_staging_preserves_the_real_index() {
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path();
    init_repo(cwd);
    fs::write(cwd.join("tracked"), "staged\n").unwrap();
    git(cwd, &["add", "tracked"]);
    fs::write(cwd.join("tracked"), "unstaged\n").unwrap();

    let index = cwd.join(".git/index");
    let original_index = fs::read(&index).unwrap();
    assert!(
        create_git_commit(cwd, TASK, RUN).await.is_err(),
        "HEAD is unborn"
    );
    assert_eq!(fs::read(index).unwrap(), original_index);
    assert_eq!(git(cwd, &["show", ":tracked"]), "staged\n");
    assert_eq!(git(cwd, &["for-each-ref", "refs/gobby/ckpt"]), "");
}

#[cfg(unix)]
#[test]
fn index_snapshot_is_owner_only_and_retains_source_mtime() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, UNIX_EPOCH};

    let source = tempfile::NamedTempFile::new()?;
    source
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    source
        .as_file()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))?;
    let snapshot = snapshot_index(open_index(source.path())?)?;
    let contents = snapshot.path().join("index").metadata()?;
    assert_eq!(
        snapshot.path().metadata()?.permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(contents.permissions().mode() & 0o777, 0o600);
    assert_eq!(
        contents.modified()?,
        source.as_file().metadata()?.modified()?
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn index_snapshot_requires_regular_source_without_following_symlinks() -> Result<()> {
    let checkout = tempfile::tempdir()?;
    let index = checkout.path().join("index");
    assert!(open_index(&index)?.is_none());
    fs::create_dir(&index)?;
    let source = open_index(&index)?;
    assert_eq!(
        snapshot_index(source).unwrap_err().to_string(),
        "checkpoint index is not a regular file"
    );
    fs::remove_dir(&index)?;
    let regular_index = tempfile::NamedTempFile::new_in(checkout.path())?;
    std::os::unix::fs::symlink(regular_index.path(), &index)?;
    assert!(open_index(&index).is_err());
    Ok(())
}

#[tokio::test]
async fn checkpoints_same_size_edit_at_index_timestamp() -> Result<()> {
    use std::time::{Duration, UNIX_EPOCH};

    let repo = tempfile::tempdir()?;
    let cwd = repo.path();
    init_repo(cwd);
    commit_file(cwd);
    git(cwd, &["config", "core.trustctime", "false"]);
    let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let tracked = cwd.join("tracked");
    fs::write(&tracked, "bbbb\n")?;
    File::open(&tracked)?.set_modified(modified)?;
    git(cwd, &["add", "tracked"]);
    File::open(cwd.join(".git/index"))?.set_modified(modified)?;
    fs::write(&tracked, "cccc\n")?;
    File::open(&tracked)?.set_modified(modified)?;

    let checkpoint = create_git_commit(cwd, TASK, RUN)
        .await?
        .expect("same-size edit is dirty");
    assert_eq!(
        git(
            cwd,
            &["show", &format!("{}:tracked", checkpoint.commit_sha)]
        ),
        "cccc\n"
    );
    assert_eq!(git(cwd, &["show", ":tracked"]), "bbbb\n");
    Ok(())
}

#[cfg(unix)]
#[test]
fn serial_db_checkpoint_agent_work_stores_the_git_ref_and_skips_missing_inputs() -> Result<()> {
    use gobby_core::{
        git_checkout::HeldCheckoutGit,
        postgres::connect_readwrite_without_grant,
        postgres_pool::PoolSettings,
        schema::{SchemaRunner, schema_identity},
        write_fence::WriteFence,
    };
    use gobby_test_support::{
        database::start_migrated_run_database,
        hub_guard::{check_test_hub, database_url_for_tests},
    };

    const DEPLOYMENT: &str = "loop-checkpoint-fixture";
    const SESSION: Uuid = Uuid::from_u128(3);
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-loop-checkpoint-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let repo = tempfile::tempdir()?;
    let canonical = repo.path().canonicalize()?;
    let cwd = canonical.as_path();
    init_repo(cwd);
    let parent = commit_file(cwd);
    fs::write(cwd.join("tracked"), "staged\n")?;
    git(cwd, &["add", "tracked"]);
    fs::write(cwd.join("tracked"), "changed\n")?;
    let index = cwd.join(".git/index");
    let before = fs::read(&index)?;
    let held = HeldCheckoutGit::open(cwd, File::open(cwd)?)?;
    let git_dir = cwd.join(".git");
    let protected = |path: &Path| path.starts_with(&git_dir);

    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let client = pool.get().await?;
            let project = Uuid::from_u128(4);
            let owner = Uuid::from_u128(5);
            let machine = Uuid::from_u128(6);
            client.batch_execute(&format!(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ('{DEPLOYMENT}', 1, 'synthetic');
                 INSERT INTO projects (id, name) VALUES ('{project}', 'Checkpoint fixture');
                 INSERT INTO tasks (id, project_id, title, seq_num)
                 VALUES ('{TASK}', '{project}', 'Checkpoint fixture', 1);
                 INSERT INTO users (id, email, name, password_hash)
                 VALUES ('{owner}', 'fixture@example.invalid', 'Fixture', 'synthetic');
                 INSERT INTO machines (id, hostname, owner_user_id)
                 VALUES ('{machine}', 'checkpoint-fixture', '{owner}');
                 INSERT INTO sessions (id, external_id, project_id, machine_id, source, seq_num, status)
                 VALUES ('{SESSION}', 'checkpoint-fixture', '{project}', '{machine}', 'codex', 1, 'active');
                 INSERT INTO agent_runs (id, machine_id, parent_session_id, task_id, provider, prompt, status)
                 VALUES ('{RUN}', '{machine}', '{SESSION}', '{TASK}', 'fixture', 'fixture', 'running');
                 INSERT INTO checkpoints (id, task_id, run_id, ref_name, commit_sha, parent_sha)
                 VALUES ('00000000-0000-0000-0000-000000000007', '{TASK}', '{RUN}', 'refs/gobby/ckpt/{TASK}/1', 'old', 'old');"
            )).await?;
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));

            assert!(checkpoint_agent_work(&pool, Some(cwd), None, Some(SESSION), RUN).await?.is_none());
            assert!(checkpoint_agent_work(&pool, None, Some(TASK), Some(SESSION), RUN).await?.is_none());
            assert_eq!(git(cwd, &["for-each-ref", "refs/gobby/ckpt"]), "");
            // A retained Git ref with no row must survive the next allocation.
            let retained = format!("refs/gobby/ckpt/{TASK}/2");
            git(cwd, &["update-ref", &retained, &parent]);
            let checkpoint = checkpoint_held_agent_work(&pool, &held, &protected, TASK, Some(SESSION), RUN)
                .await?
                .expect("dirty held checkout yields a stored checkpoint");
            let commit_sha = git(cwd, &["rev-parse", &checkpoint.ref_name]).trim_end().to_owned();
            assert_eq!(git(cwd, &["show", "-s", "--format=%an <%ae>", &checkpoint.ref_name]), "Checkpoint Fixture <fixture@example.invalid>\n");
            assert_eq!(git(cwd, &["show", &format!("{}:tracked", checkpoint.ref_name)]), "changed\n");
            assert_eq!(fs::read(&index)?, before);
            assert_eq!(git(cwd, &["show", ":tracked"]), "staged\n");
            assert_eq!(git(cwd, &["rev-parse", "HEAD"]).trim_end(), parent);
            let same_commit = CheckpointCommit {
                commit_sha: commit_sha.clone(), parent_sha: parent.clone(),
                files_changed: 1, message: MESSAGE.to_owned(),
            };
            let (repeat, parallel) = tokio::join!(
                persist_checkpoint(&pool, cwd, TASK, Some(SESSION), RUN, &same_commit),
                persist_checkpoint(&pool, cwd, TASK, Some(SESSION), RUN, &same_commit),
            );
            let mut repeated_refs = [repeat?.ref_name, parallel?.ref_name];
            repeated_refs.sort();
            assert_eq!(repeated_refs, [format!("refs/gobby/ckpt/{TASK}/4"), format!("refs/gobby/ckpt/{TASK}/5")]);
            let missing_session = Some(Uuid::from_u128(8));
            assert!(persist_checkpoint(&pool, cwd, TASK, missing_session, RUN, &same_commit).await.is_err());
            let denied_lock = git_dir.join(format!("refs/gobby/ckpt/{TASK}/6.lock"));
            let encountered_denial = std::sync::atomic::AtomicBool::new(false);
            let deny_publication = |path: &Path| {
                if path == denied_lock {
                    encountered_denial.store(true, std::sync::atomic::Ordering::Relaxed);
                    return false;
                }
                protected(path)
            };
            assert!(checkpoint_held_agent_work(&pool, &held, &deny_publication, TASK, Some(SESSION), RUN).await.is_err());
            assert!(encountered_denial.load(std::sync::atomic::Ordering::Relaxed));
            assert_eq!(git(cwd, &["for-each-ref", "--format=%(refname)", &format!("refs/gobby/ckpt/{TASK}/6")]), "");
            let rows = client.query(
                "SELECT session_id, ref_name, commit_sha, parent_sha, files_changed, message FROM checkpoints
                 WHERE task_id = $1 AND run_id = $2 ORDER BY ref_name",
                &[&TASK, &RUN],
            ).await?;
            assert_eq!(rows.len(), 4, "ref publication refusal rolls back its pending row");
            assert_eq!(checkpoint.ref_name, format!("refs/gobby/ckpt/{TASK}/3"));
            assert_eq!(checkpoint.files_changed, 1);
            assert_eq!(git(cwd, &["rev-parse", &retained]).trim_end(), parent);
            for (row, expected_ref) in rows[1..].iter().zip([checkpoint.ref_name].into_iter().chain(repeated_refs)) {
                assert_eq!(row.get::<_, Option<Uuid>>(0), Some(SESSION));
                assert_eq!(row.get::<_, &str>(1), expected_ref);
                assert_eq!(row.get::<_, &str>(2), commit_sha);
                assert_eq!(git(cwd, &["rev-parse", &expected_ref]).trim_end(), commit_sha);
                assert_eq!(row.get::<_, &str>(3), parent);
                assert_eq!(row.get::<_, i32>(4), 1);
                assert_eq!(row.get::<_, &str>(5), MESSAGE);
            }
            Ok(())
        });
    drop(pool);
    database.teardown()?;
    result
}
