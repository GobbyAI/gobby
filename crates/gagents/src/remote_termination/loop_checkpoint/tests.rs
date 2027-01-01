use super::*;
use gobby_core::git_child::{GitExit, run_git};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{ffi::OsString, fs, fs::File, time::Duration};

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

#[tokio::test]
async fn held_checkpoint_stages_locally_and_preserves_the_real_checkout() -> Result<()> {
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

#[test]
fn held_checkpoint_counts_renames_and_multiline_paths_once() -> Result<()> {
    assert_eq!(count_status_entries(b"R  new\0old\0?? line\nbreak\0")?, 2);
    assert!(count_status_entries(b"R  new\0").is_err());
    Ok(())
}

#[tokio::test]
async fn untracked_only_counts_as_dirty_without_changing_the_tree() -> Result<()> {
    let repo = tempfile::tempdir()?;
    let cwd = repo.path().canonicalize()?;
    init_repo(&cwd);
    let head = commit_file(&cwd);
    fs::write(cwd.join("untracked"), "leave alone\n")?;
    let held = HeldCheckoutGit::open(&cwd, File::open(&cwd)?)?;
    let mut view = CheckpointView::open(&held).await?;
    let checkpoint = stage_held_checkpoint(&mut view, TASK, RUN)
        .await?
        .expect("porcelain has an untracked entry");
    assert_eq!(checkpoint.files_changed, 1);
    assert_eq!(
        view.write_tree().await?.as_str(),
        git(&cwd, &["show", "-s", "--format=%T", &head]).trim_end()
    );
    Ok(())
}

#[tokio::test]
async fn unborn_checkout_preserves_the_real_index() -> Result<()> {
    let repo = tempfile::tempdir()?;
    let cwd = repo.path().canonicalize()?;
    init_repo(&cwd);
    fs::write(cwd.join("tracked"), "staged\n")?;
    git(&cwd, &["add", "tracked"]);
    fs::write(cwd.join("tracked"), "unstaged\n")?;

    let index = cwd.join(".git/index");
    let original_index = fs::read(&index)?;
    let held = HeldCheckoutGit::open(&cwd, File::open(&cwd)?)?;
    let result = async {
        let mut view = CheckpointView::open(&held).await?;
        stage_held_checkpoint(&mut view, TASK, RUN).await
    }
    .await;
    assert!(result.is_err(), "HEAD is unborn");
    assert_eq!(fs::read(index)?, original_index);
    assert_eq!(git(&cwd, &["show", ":tracked"]), "staged\n");
    assert_eq!(git(&cwd, &["for-each-ref", "refs/gobby/ckpt"]), "");
    Ok(())
}

#[test]
fn serial_db_checkpoint_agent_work_stores_the_git_ref_and_skips_missing_inputs() -> Result<()> {
    use gobby_core::{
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
    let protected = |path: &Path| path.starts_with(&git_dir) || git_dir.starts_with(path);

    let result = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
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

            assert!(checkpoint_held_agent_work(&pool, Some(&held), &protected, None, Some(SESSION), RUN).await?.is_none());
            assert!(checkpoint_held_agent_work(&pool, None, &protected, Some(TASK), Some(SESSION), RUN).await?.is_none());
            assert_eq!(git(cwd, &["for-each-ref", "refs/gobby/ckpt"]), "");
            // A retained Git ref with no row must survive the next allocation.
            let retained = format!("refs/gobby/ckpt/{TASK}/2");
            git(cwd, &["update-ref", &retained, &parent]);
            let checkpoint = checkpoint_held_agent_work(&pool, Some(&held), &protected, Some(TASK), Some(SESSION), RUN)
                .await?
                .expect("dirty held checkout yields a stored checkpoint");
            assert_eq!(git(cwd, &["show", "-s", "--format=%an <%ae>", &checkpoint.ref_name]), "Checkpoint Fixture <fixture@example.invalid>\n");
            assert_eq!(git(cwd, &["ls-tree", "--name-only", &checkpoint.ref_name]), "tracked\n");
            assert_eq!(git(cwd, &["show", &format!("{}:tracked", checkpoint.ref_name)]), "changed\n");
            assert_eq!(fs::read(&index)?, before);
            assert_eq!(git(cwd, &["show", ":tracked"]), "staged\n");
            assert_eq!(git(cwd, &["rev-parse", "HEAD"]).trim_end(), parent);
            let (repeat, parallel) = tokio::join!(
                checkpoint_held_agent_work(&pool, Some(&held), &protected, Some(TASK), Some(SESSION), RUN),
                checkpoint_held_agent_work(&pool, Some(&held), &protected, Some(TASK), Some(SESSION), RUN),
            );
            let mut repeated_refs = [repeat?.context("repeat checkpoint")?.ref_name, parallel?.context("parallel checkpoint")?.ref_name];
            repeated_refs.sort();
            assert_eq!(repeated_refs, [format!("refs/gobby/ckpt/{TASK}/4"), format!("refs/gobby/ckpt/{TASK}/5")]);
            let missing_session = Some(Uuid::from_u128(8));
            assert!(checkpoint_held_agent_work(&pool, Some(&held), &protected, Some(TASK), missing_session, RUN).await.is_err());
            let denied_lock = git_dir.join(format!("refs/gobby/ckpt/{TASK}/6.lock"));
            let encountered_denial = AtomicBool::new(false);
            let deny_publication = |path: &Path| {
                if path == denied_lock {
                    encountered_denial.store(true, Ordering::Relaxed);
                    return false;
                }
                protected(path)
            };
            assert!(checkpoint_held_agent_work(&pool, Some(&held), &deny_publication, Some(TASK), Some(SESSION), RUN).await.is_err());
            assert!(encountered_denial.load(Ordering::Relaxed));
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
                assert_eq!(git(cwd, &["rev-parse", &expected_ref]).trim_end(), row.get::<_, &str>(2));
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
