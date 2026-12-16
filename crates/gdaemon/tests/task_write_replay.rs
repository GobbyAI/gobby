//! Bounded 6.4 replay: ordinary JSONL backup/restore on one synthetic project.
use std::{fs, time::Duration};

use anyhow::Result;
use gobby_core::{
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
