//! Bounded 6.4 replay: ordinary JSONL backup/restore on one synthetic project.
use std::{fs, path::Path, time::Duration};

use anyhow::Result;
use assert_cmd::Command;
use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    write_fence::WriteFence,
};
use gobby_tasks::write::{
    WriteError,
    backup::{BackupFile, backup, project_backup_path, restore},
};
use uuid::Uuid;

const PROJECT: &str = "d5000000-0000-4000-8000-000000000001";
const FIRST: &str = "d5000000-0000-4000-8000-000000000002";
const SECOND: &str = "d5000000-0000-4000-8000-000000000003";
const OTHER_PROJECT: &str = "d5000000-0000-4000-8000-000000000004";
const OTHER_TASK: &str = "d5000000-0000-4000-8000-000000000005";

fn private_home() -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("task-backup-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

fn tasks_backup_command(home: &Path, url: &str, target: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gdaemon"));
    command
        .arg("tasks-backup")
        .arg("--output")
        .arg(target)
        .env_remove("GOBBY_AGENT_RUN_ID")
        .env_remove("GOBBY_MANAGED_EXECUTION_ID")
        .env_remove("GOBBY_MANAGED_EXECUTION_BOOTSTRAP")
        .env_remove("GOBBY_AGENT_API_TOKEN")
        .env("GOBBY_HOME", home)
        .env("GOBBY_DATABASE_URL", url)
        .timeout(Duration::from_secs(30));
    command
}

#[test]
fn tasks_backup_one_shot_refuses_disabled_configuration() -> Result<()> {
    let Some(database) = crate::fixture_database::ready_database() else {
        return Ok(());
    };
    let result = (|| {
        let home = private_home()?;
        let target = home.path().join("disabled.jsonl");
        let mut client = connect_readwrite_without_grant(database.url())?;
        client.execute(
            "INSERT INTO config_store (key, value) VALUES ('gobby-tasks.enabled', 'false')
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[],
        )?;
        tasks_backup_command(home.path(), database.url(), &target)
            .assert()
            .code(1)
            .stdout("")
            .stderr("Error: gobby-tasks is disabled in configuration\n");
        assert!(!target.exists());
        Ok::<(), anyhow::Error>(())
    })();
    database.teardown()?;
    result
}

#[test]
fn tasks_backup_one_shot_exports_the_requested_scope() -> Result<()> {
    let Some(database) = crate::fixture_database::ready_database() else {
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let home = private_home()?;
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-task-backup-scope".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                "INSERT INTO projects (id, name) VALUES
                    ('{PROJECT}', 'backup scoped'), ('{OTHER_PROJECT}', 'backup other');
                 INSERT INTO tasks (id, project_id, title, seq_num, path_cache, created_at, updated_at)
                    VALUES
                    ('{FIRST}', '{PROJECT}', 'first', 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('{OTHER_TASK}', '{OTHER_PROJECT}', 'other', 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');"
            ))
            .await?;
        let scoped = project_backup_path(home.path(), PROJECT.parse()?);
        assert_eq!(
            backup(&pool, home.path(), PROJECT.parse()?, BackupFile::Default).await?,
            1
        );
        let expected = fs::read(&scoped)?;
        let output = home.path().join("explicit tasks.jsonl");
        fs::write(&output, b"previous contents")?;

        let command = || tasks_backup_command(home.path(), database.url(), &output);
        command()
            .args(["--project-id", PROJECT])
            .assert()
            .success()
            .stdout("1\n");
        assert_eq!(fs::read(&output)?, expected);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&output)?.permissions().mode() & 0o777, 0o600);
        }
        command().assert().success().stdout("2\n");
        let records: Vec<serde_json::Value> = fs::read_to_string(&output)?
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        let ids: Vec<_> = records.iter().map(|record| record["id"].as_str()).collect();
        assert_eq!(ids, [Some(FIRST), Some(OTHER_TASK)]);
        Ok::<(), anyhow::Error>(())
    });
    database.teardown()?;
    result
}

#[test]
fn owned_task_writes_replay_with_single_commit_and_hooks() -> Result<()> {
    let Some(database) = crate::fixture_database::ready_database() else {
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let home = private_home()?;
        let pool = Pool::build(database.url(), PoolSettings { max_size: 2, application_name: "gobby-gdaemon-task-backup-replay".into(), acquire_timeout: Duration::from_secs(5) })?;
        let client = pool.get().await?;
        client.batch_execute(&format!("INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'backup-replay');
            INSERT INTO tasks (id, project_id, title, seq_num, path_cache, created_at, updated_at) VALUES
            ('{FIRST}', '{PROJECT}', 'first', 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
            ('{SECOND}', '{PROJECT}', 'second', 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
            INSERT INTO task_dependencies (task_id, depends_on, dep_type) VALUES ('{SECOND}', '{FIRST}', 'blocks');
            INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) VALUES ('backup-replay-fixture',1,'fixture');")).await?;
        let pool = pool.with_fence(WriteFence::new("backup-replay-fixture", 1));
        let project = PROJECT.parse::<Uuid>()?;
        let path = project_backup_path(home.path(), project);
        assert_eq!(backup(&pool, home.path(), project, BackupFile::Default).await?, 2);
        let original = fs::read(&path)?;
        assert_eq!(backup(&pool, home.path(), project, BackupFile::Default).await?, 2);
        assert_eq!(fs::read(&path)?, original);
        client.execute("UPDATE tasks SET title = 'locally edited', updated_at = TIMESTAMPTZ '2026-02-01 00:00:00+00' WHERE id = $1::text::uuid", &[&FIRST]).await?;
        restore(&pool, home.path(), project, BackupFile::Default).await?;
        let titles: Vec<String> = client.query("SELECT title FROM tasks WHERE project_id = $1::text::uuid ORDER BY id", &[&PROJECT]).await?.iter().map(|row| row.get(0)).collect();
        assert_eq!(titles, ["locally edited", "second"]);
        let edges: i64 = client.query_one("SELECT count(*) FROM task_dependencies WHERE task_id = $1::text::uuid AND depends_on = $2::text::uuid", &[&SECOND, &FIRST]).await?.get(0);
        assert_eq!(edges, 1);
        let absent = private_home()?;
        assert!(matches!(restore(&pool, absent.path(), project, BackupFile::Default).await, Err(WriteError::BackupMissing(_))));
        Ok::<(), anyhow::Error>(())
    });
    database.teardown()?;
    result
}
