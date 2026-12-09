//! Ordinary synthetic backup and report contracts. No production home or database.
mod support;

use std::{fs, path::PathBuf, sync::Arc, time::Duration};

use anyhow::Result;
use gobby_core::{
    mcp::{LauncherScope, ToolCaller, ToolContext, ToolError, ToolRegistry},
    postgres_pool::{Pool, PoolSettings},
    write_fence::WriteFence,
};
use gobby_tasks::{
    mcp::{compose, operator_fragments, read_fragments, write_fragments},
    write::{
        WriteError,
        backup::{BackupFile, backup, project_backup_path, restore},
        ops::{doctor, task_stats, validation_history},
    },
};
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use support::{BLOCKED, BLOCKER, CHILD, PROJECT, ROOT, with_database_url};

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("gobby-write-ops-{}", std::process::id()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pool(url: &str) -> Result<Pool> {
    Ok(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-write-ops-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

async fn fenced(client: &Client, url: &str) -> Result<Pool> {
    client.execute("INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) VALUES ('write-ops-fixture', 1, 'fixture')", &[]).await?;
    Ok(pool(url)?.with_fence(WriteFence::new("write-ops-fixture", 1)))
}

async fn snapshot(client: &Client) -> Result<Value> {
    Ok(client.query_one("SELECT jsonb_build_object('tasks', (SELECT jsonb_agg(to_jsonb(t) ORDER BY id) FROM tasks t), 'dependencies', (SELECT jsonb_agg(to_jsonb(d) ORDER BY id) FROM task_dependencies d), 'comments', (SELECT jsonb_agg(to_jsonb(c) ORDER BY id) FROM task_comments c))", &[]).await?.get(0))
}

#[test]
fn backup_and_restore_preserve_rows_and_evidence() -> Result<()> {
    with_database_url(async |client, url| {
        let home = Scratch::new()?;
        let pool = fenced(&client, &url).await?;
        let project = PROJECT.parse::<Uuid>()?;
        let path = project_backup_path(&home.0, project);
        assert_eq!(
            path,
            home.0.join("backups").join(PROJECT).join("tasks.jsonl")
        );
        client.execute("INSERT INTO task_comments (id, task_id, author, body) VALUES ('20000000-0000-0000-0000-000000000010', $1::text::uuid, 'synthetic-operator', 'ordinary task note')", &[&ROOT]).await?;
        let before = snapshot(&client).await?;
        assert_eq!(
            backup(&pool, &home.0, project, BackupFile::Default).await?,
            5
        );
        let first = fs::read_to_string(&path)?;
        let records: Vec<Value> = first
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()?;
        assert_eq!(records.len(), 5);
        assert!(
            records
                .windows(2)
                .all(|w| w[0]["id"].as_str() < w[1]["id"].as_str())
        );
        let blocked = records
            .iter()
            .find(|v| v["id"] == BLOCKED)
            .expect("blocked fixture");
        assert_eq!(blocked["deps_on"], json!([BLOCKER]));
        let child = records
            .iter()
            .find(|v| v["id"] == CHILD)
            .expect("child fixture");
        assert_eq!(child["parent_id"], ROOT);
        assert_eq!(child["seq_num"], 2);
        assert_eq!(child["path_cache"], "1.2");
        assert_eq!(
            backup(&pool, &home.0, project, BackupFile::Default).await?,
            5
        );
        assert_eq!(fs::read_to_string(&path)?, first);
        let explicit = home.0.join("explicit.jsonl");
        assert_eq!(
            backup(&pool, &home.0, project, BackupFile::Explicit(&explicit)).await?,
            5
        );
        assert_eq!(fs::read_to_string(&explicit)?, first);
        restore(&pool, &home.0, project, BackupFile::Explicit(&explicit)).await?;
        assert_eq!(snapshot(&client).await?, before);
        client.execute("UPDATE tasks SET title = 'newer local title', updated_at = TIMESTAMPTZ '2026-12-09 00:00:00+00' WHERE id = $1::text::uuid", &[&ROOT]).await?;
        let newer = snapshot(&client).await?;
        restore(&pool, &home.0, project, BackupFile::Default).await?;
        assert_eq!(snapshot(&client).await?, newer);
        fs::write(&explicit, format!("{first}{{invalid json\n"))?;
        assert!(matches!(
            restore(&pool, &home.0, project, BackupFile::Explicit(&explicit)).await,
            Err(WriteError::Restore(_))
        ));
        assert_eq!(snapshot(&client).await?, newer);
        Ok(())
    })
}

#[test]
fn missing_default_backup_has_a_typed_error() -> Result<()> {
    with_database_url(async |client, url| {
        let home = Scratch::new()?;
        let pool = fenced(&client, &url).await?;
        let project = PROJECT.parse()?;
        let expected = project_backup_path(&home.0, project);
        let error = restore(&pool, &home.0, project, BackupFile::Default)
            .await
            .expect_err("missing file");
        assert!(
            matches!(&error, WriteError::BackupMissing(path) if path == &expected),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!("No task backup file found at {}", expected.display())
        );
        Ok(())
    })
}

#[test]
fn operator_ops_enforce_scope_and_match_reports() -> Result<()> {
    with_database_url(async |client, url| {
        let pool = pool(&url)?;
        assert!(doctor(&pool).await?.is_clean());
        let stats = task_stats(&pool, PROJECT.parse()?).await?;
        assert_eq!(stats["total"], 5);
        assert_eq!(
            stats["by_priority"],
            json!({"critical":0,"high":2,"medium":2,"low":1,"backlog":0,"other":0})
        );
        assert_eq!(stats["claimed"], 0);
        assert_eq!(stats["unclaimed"], 5);
        assert_eq!(stats["closed"], 0);
        assert_eq!(stats["escalated"], 0);
        assert_eq!(
            task_stats(&pool, support::FOREIGN_PROJECT.parse()?).await?["total"],
            1
        );
        assert_eq!(
            validation_history(&pool, ROOT).await?,
            json!({"task_id":ROOT,"iterations":[]})
        );
        client.execute("INSERT INTO task_validation_history (task_id, iteration, status, feedback, issues, created_at) VALUES ($1::text::uuid, 2, 'success', 'second', '[]', '2026-01-03T00:00:00Z'), ($1::text::uuid, 1, 'pending', 'first', '[]', '2026-01-02T00:00:00Z')", &[&ROOT]).await?;
        let history = validation_history(&pool, ROOT).await?;
        assert_eq!(history["task_id"], ROOT);
        let iterations = history["iterations"].as_array().expect("iterations array");
        assert_eq!(iterations.len(), 2);
        assert_eq!(iterations[0]["iteration"], 1);
        assert_eq!(iterations[0]["feedback"], "first");
        assert_eq!(iterations[1]["iteration"], 2);
        assert_eq!(iterations[1]["feedback"], "second");
        let absent = "20000000-0000-0000-0000-000000000099";
        assert!(matches!(
            validation_history(&pool, absent).await,
            Err(WriteError::NotFound(_))
        ));
        support::add_edge(&client, BLOCKER, BLOCKED).await?;
        let report = doctor(&pool).await?;
        assert!(!report.is_clean());
        assert!(
            report
                .cycles
                .iter()
                .any(|cycle| cycle.iter().any(|id| id == BLOCKED)
                    && cycle.iter().any(|id| id == BLOCKER))
        );
        Ok(())
    })
}

#[test]
fn write_and_operator_descriptor_registry_matches_oracle() -> Result<()> {
    let pool = Arc::new(pool("postgresql://test@127.0.0.1:1/test")?);
    let mut fragments = read_fragments(Arc::clone(&pool));
    fragments.extend(write_fragments(Arc::clone(&pool)));
    let dormant = ToolRegistry::new(compose(fragments))?;
    let names = [
        "doctor_tasks",
        "get_task_stats",
        "get_validation_history",
        "restore_tasks",
    ];
    for name in names {
        assert!(dormant.tool("gobby-tasks-ops", name).is_none());
    }
    let mut fragments = read_fragments(Arc::clone(&pool));
    fragments.extend(write_fragments(Arc::clone(&pool)));
    fragments.extend(operator_fragments(pool));
    let registry = ToolRegistry::new(compose(fragments))?;
    let actual: Vec<_> = registry
        .tools("gobby-tasks-ops")
        .map(|tool| tool.name())
        .collect();
    assert!(actual.ends_with(&names));
    for (name, parameter) in
        names
            .into_iter()
            .zip([None, Some("project"), Some("task_id"), Some("project")])
    {
        let tool = registry
            .tool("gobby-tasks-ops", name)
            .expect("operator descriptor");
        let schema = tool.input_schema();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        let properties = schema["properties"].as_object().expect("object properties");
        assert_eq!(properties.len(), usize::from(parameter.is_some()));
        if let Some(parameter) = parameter {
            assert_eq!(properties[parameter]["type"], "string");
            assert_eq!(schema["required"], json!([parameter]));
        }
        assert!(tool.brief().is_some_and(|brief| !brief.is_empty()));
    }
    Ok(())
}

// Post-green defensive contract against an intentionally unavailable database.
// No gateway, tokens, real users, or live data participate in these calls.
#[test]
fn operator_tools_refuse_non_operator_callers() -> Result<()> {
    let pool = Arc::new(pool("postgresql://test@127.0.0.1:1/test")?);
    let registry = ToolRegistry::new(compose(operator_fragments(pool)))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let marker = "synthetic-caller";
        let callers = [
            Some(ToolCaller::Session {
                session_id: marker.into(),
                user_id: None,
                project_id: PROJECT.into(),
            }),
            Some(ToolCaller::Agent {
                session_id: marker.into(),
                user_id: None,
                project_id: PROJECT.into(),
                agent_run_id: None,
            }),
            Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::Unbound,
            }),
            None,
        ];
        for caller in callers {
            let context = ToolContext {
                caller,
                ..Default::default()
            };
            for (name, args) in [
                ("doctor_tasks", json!({})),
                ("get_task_stats", json!({"project":PROJECT})),
                ("get_validation_history", json!({"task_id":ROOT})),
                ("restore_tasks", json!({"project":PROJECT})),
            ] {
                let error = registry
                    .call("gobby-tasks-ops", name, context.clone(), args)
                    .await
                    .expect_err(name);
                assert!(
                    matches!(error, ToolError::Failed { ref code, ref message }
                    if code == "forbidden" && !message.is_empty() && !message.contains(marker)
                    && !message.contains(PROJECT)),
                    "{name}: {error:?}"
                );
            }
        }
        Ok(())
    })
}

#[test]
fn admitted_operator_callers_receive_ordinary_doctor_report() -> Result<()> {
    with_database_url(async |_client, url| {
        let registry = ToolRegistry::new(compose(operator_fragments(Arc::new(pool(&url)?))))?;
        for caller in [
            ToolCaller::ApiKey {
                user_id: "synthetic-operator".into(),
            },
            ToolCaller::Browser {
                user_id: "synthetic-operator".into(),
            },
        ] {
            let context = ToolContext {
                caller: Some(caller),
                ..Default::default()
            };
            let report = registry
                .call("gobby-tasks-ops", "doctor_tasks", context, json!({}))
                .await?;
            assert_eq!(
                report,
                json!({"orphan_dependencies":[],"invalid_projects":[],"cycles":[]})
            );
        }
        Ok(())
    })
}

#[test]
fn restore_rejects_out_of_range_sequence_without_changing_rows() -> Result<()> {
    with_database_url(async |client, url| {
        let home = Scratch::new()?;
        let pool = fenced(&client, &url).await?;
        let project = PROJECT.parse::<Uuid>()?;
        let path = project_backup_path(&home.0, project);
        backup(&pool, &home.0, project, BackupFile::Default).await?;
        let export = fs::read_to_string(&path)?;
        let mut record: Value =
            serde_json::from_str(export.lines().next().expect("seeded backup"))?;
        // An ordinary new task in the same synthetic project, with a sequence
        // outside the storage column's integer range.
        record["id"] = json!("20000000-0000-0000-0000-000000000099");
        record["title"] = json!("invalid sequence fixture");
        record["seq_num"] = json!(i64::from(i32::MAX) + 1);
        record["path_cache"] = Value::Null;
        fs::write(&path, format!("{}\n", serde_json::to_string(&record)?))?;
        let before = snapshot(&client).await?;
        let result = restore(&pool, &home.0, project, BackupFile::Default).await;
        assert_eq!(snapshot(&client).await?, before);
        assert!(matches!(result, Err(WriteError::Restore(_))), "{result:?}");
        Ok(())
    })
}
