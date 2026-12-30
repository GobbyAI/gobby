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

#[test]
fn checkpoints_tracked_work_under_sequenced_ref_and_restores_staging() {
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path();
    init_repo(cwd);
    let head = commit_file(cwd);

    fs::write(cwd.join("tracked"), "staged\n").unwrap();
    git(cwd, &["add", "tracked"]);
    fs::write(cwd.join("tracked"), "unstaged\n").unwrap();
    fs::write(cwd.join("untracked"), "leave alone\n").unwrap();

    let checkpoint = create_git_commit(cwd, TASK, RUN)
        .unwrap()
        .expect("dirty repo");
    let reference = publish_git_ref(cwd, TASK, 2, &checkpoint.commit_sha).unwrap();
    assert_eq!(reference, format!("refs/gobby/ckpt/{TASK}/2"));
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

#[test]
fn clean_checkout_skips_but_untracked_only_still_counts_as_dirty() {
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path();
    init_repo(cwd);
    let head = commit_file(cwd);

    assert!(create_git_commit(cwd, TASK, RUN).unwrap().is_none());
    fs::write(cwd.join("untracked"), "leave alone\n").unwrap();
    let checkpoint = create_git_commit(cwd, TASK, RUN)
        .unwrap()
        .expect("porcelain has an untracked entry");
    assert_eq!(checkpoint.files_changed, 1);
    assert_eq!(
        git(cwd, &["show", "-s", "--format=%T", &checkpoint.commit_sha]),
        git(cwd, &["show", "-s", "--format=%T", &head])
    );
}

#[test]
fn git_failure_after_staging_restores_the_original_index() {
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path();
    init_repo(cwd);
    fs::write(cwd.join("tracked"), "staged\n").unwrap();
    git(cwd, &["add", "tracked"]);
    fs::write(cwd.join("tracked"), "unstaged\n").unwrap();

    assert!(create_git_commit(cwd, TASK, RUN).is_err(), "HEAD is unborn");
    assert_eq!(git(cwd, &["show", ":tracked"]), "staged\n");
    assert_eq!(git(cwd, &["for-each-ref", "refs/gobby/ckpt"]), "");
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
            max_size: 2,
            application_name: DEPLOYMENT.into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let repo = tempfile::tempdir()?;
    let cwd = repo.path();
    init_repo(cwd);
    let parent = commit_file(cwd);
    fs::write(cwd.join("tracked"), "changed\n")?;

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
            let checkpoint = checkpoint_agent_work(&pool, Some(cwd), Some(TASK), Some(SESSION), RUN)
                .await?
                .expect("dirty checkout yields a stored checkpoint");
            let rows = client.query(
                "SELECT session_id, ref_name, commit_sha, parent_sha, files_changed, message FROM checkpoints
                 WHERE task_id = $1 AND run_id = $2 ORDER BY ref_name",
                &[&TASK, &RUN],
            ).await?;
            assert_eq!(rows.len(), 2, "one historical row and one new row");
            assert_eq!(checkpoint.ref_name, format!("refs/gobby/ckpt/{TASK}/2"));
            assert_eq!(checkpoint.files_changed, 1);
            let row = &rows[1];
            assert_eq!(row.get::<_, Option<Uuid>>(0), Some(SESSION));
            assert_eq!(row.get::<_, &str>(1), checkpoint.ref_name);
            assert_eq!(row.get::<_, &str>(2), git(cwd, &["rev-parse", &checkpoint.ref_name]).trim_end());
            assert_eq!(row.get::<_, &str>(3), parent);
            assert_eq!(row.get::<_, i32>(4), 1);
            assert_eq!(row.get::<_, &str>(5), MESSAGE);
            Ok(())
        });
    drop(pool);
    database.teardown()?;
    result
}
