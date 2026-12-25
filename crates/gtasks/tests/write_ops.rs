//! Ordinary synthetic backup and report contracts. No production home or database.
mod support;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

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

use support::{
    BLOCKED, BLOCKER, CHILD, FOREIGN, FOREIGN_PROJECT, PROJECT, ROOT, with_database_url,
};

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Result<Self> {
        // One directory per test: tests in this binary run in parallel in one process.
        let path = std::env::temp_dir().join(format!("gobby-write-ops-{}", Uuid::new_v4()));
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder.create(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        // A held files_home root keeps an empty capture directory beside itself.
        if let Some(name) = self.0.file_name() {
            let capture = format!(".{}.gobby-capture", name.to_string_lossy());
            let _ = fs::remove_dir(self.0.with_file_name(capture));
        }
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
                launcher: LauncherScope::unbound(),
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

/// A synthetic task id no fixture uses.
const RESTORED: &str = "20000000-0000-0000-0000-0000000000a1";
/// An `updated_at` later than every fixture row, so an admitted record would be written.
const NEWER: &str = "2030-01-01T00:00:00+00:00";

/// One ordinary backup of the project, parsed.
async fn backed_up(pool: &Pool, home: &Path, project: Uuid) -> Result<Vec<Value>> {
    backup(pool, home, project, BackupFile::Default).await?;
    fs::read_to_string(project_backup_path(home, project))?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

fn lines(records: &[Value]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}

/// A new task record in the project, cloned from the backed-up root.
fn new_record(records: &[Value]) -> Value {
    let mut record = records
        .iter()
        .find(|record| record["id"] == ROOT)
        .expect("root fixture")
        .clone();
    record["id"] = json!(RESTORED);
    record["title"] = json!("restored fixture");
    record["seq_num"] = Value::Null;
    record["path_cache"] = Value::Null;
    record["updated_at"] = json!(NEWER);
    record
}

/// Restores the default backup and asserts a typed refusal that changed no row.
async fn refused(client: &Client, pool: &Pool, home: &Path, project: Uuid) -> Result<()> {
    let before = snapshot(client).await?;
    let result = restore(pool, home, project, BackupFile::Default).await;
    assert_eq!(snapshot(client).await?, before);
    assert!(matches!(result, Err(WriteError::Restore(_))), "{result:?}");
    Ok(())
}

#[test]
fn restore_refuses_records_of_another_project() -> Result<()> {
    with_database_url(async |client, url| {
        let home = Scratch::new()?;
        let pool = fenced(&client, &url).await?;
        let project = PROJECT.parse::<Uuid>()?;
        let records = backed_up(&pool, &home.0, project).await?;
        let mut record = new_record(&records);
        record["project_id"] = json!(FOREIGN_PROJECT);
        fs::write(project_backup_path(&home.0, project), lines(&[record]))?;
        refused(&client, &pool, &home.0, project).await
    })
}

#[test]
fn restore_refuses_a_record_naming_another_projects_task() -> Result<()> {
    with_database_url(async |client, url| {
        let home = Scratch::new()?;
        let pool = fenced(&client, &url).await?;
        let project = PROJECT.parse::<Uuid>()?;
        let records = backed_up(&pool, &home.0, project).await?;
        let mut record = new_record(&records);
        record["id"] = json!(FOREIGN);
        fs::write(project_backup_path(&home.0, project), lines(&[record]))?;
        refused(&client, &pool, &home.0, project).await
    })
}

#[test]
fn restore_refuses_a_parent_in_another_project() -> Result<()> {
    with_database_url(async |client, url| {
        let home = Scratch::new()?;
        let pool = fenced(&client, &url).await?;
        let project = PROJECT.parse::<Uuid>()?;
        let records = backed_up(&pool, &home.0, project).await?;
        let mut record = new_record(&records);
        record["parent_id"] = json!(FOREIGN);
        fs::write(project_backup_path(&home.0, project), lines(&[record]))?;
        refused(&client, &pool, &home.0, project).await
    })
}

#[test]
fn restore_refuses_when_no_sequence_number_remains() -> Result<()> {
    with_database_url(async |client, url| {
        let home = Scratch::new()?;
        let pool = fenced(&client, &url).await?;
        let project = PROJECT.parse::<Uuid>()?;
        let records = backed_up(&pool, &home.0, project).await?;
        client
            .execute(
                "UPDATE tasks SET seq_num = 2147483647 WHERE id = $1::text::uuid",
                &[&BLOCKER],
            )
            .await?;
        fs::write(
            project_backup_path(&home.0, project),
            lines(&[new_record(&records)]),
        )?;
        refused(&client, &pool, &home.0, project).await
    })
}

#[cfg(unix)]
#[test]
fn restore_admits_only_a_private_regular_backup_file() -> Result<()> {
    with_database_url(async |client, url| {
        let home = Scratch::new()?;
        let pool = fenced(&client, &url).await?;
        let project = PROJECT.parse::<Uuid>()?;
        let mut records = backed_up(&pool, &home.0, project).await?;
        let root = records
            .iter_mut()
            .find(|record| record["id"] == ROOT)
            .expect("root fixture");
        root["title"] = json!("restored root title");
        root["updated_at"] = json!(NEWER);
        let path = project_backup_path(&home.0, project);
        let target = home.0.join("elsewhere.jsonl");
        fs::write(&target, lines(&records))?;
        fs::remove_file(&path)?;
        std::os::unix::fs::symlink(&target, &path)?;
        refused(&client, &pool, &home.0, project).await?;
        fs::remove_file(&path)?;
        fs::hard_link(&target, &path)?;
        refused(&client, &pool, &home.0, project).await?;
        fs::remove_file(&path)?;
        fs::rename(&target, &path)?;
        fs::set_permissions(&home.0, fs::Permissions::from_mode(0o755))?;
        refused(&client, &pool, &home.0, project).await?;
        fs::set_permissions(&home.0, fs::Permissions::from_mode(0o700))?;
        restore(&pool, &home.0, project, BackupFile::Default).await?;
        let title: String = client
            .query_one(
                "SELECT title FROM tasks WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?
            .get(0);
        assert_eq!(title, "restored root title");
        Ok(())
    })
}

#[test]
fn session_bearing_operator_callers_are_refused() -> Result<()> {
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
                session_id: Some("synthetic-session".into()),
                caller: Some(caller),
                ..Default::default()
            };
            // restore_tasks names an unknown project, so no call here reaches a backup path.
            for (name, args) in [
                ("doctor_tasks", json!({})),
                ("get_task_stats", json!({"project":PROJECT})),
                ("get_validation_history", json!({"task_id":ROOT})),
                ("restore_tasks", json!({"project":"no-such-project"})),
            ] {
                let error = registry
                    .call("gobby-tasks-ops", name, context.clone(), args)
                    .await
                    .expect_err(name);
                assert!(
                    matches!(error, ToolError::Failed { ref code, .. } if code == "forbidden"),
                    "{name}: {error:?}"
                );
            }
        }
        Ok(())
    })
}

/// `by_type` meets each type in `list_tasks`' hierarchy order, as Python's
/// `task_stats_impl` does, whatever order the rows are stored in.
#[test]
fn task_stats_counts_types_in_hierarchy_order() -> Result<()> {
    with_database_url(async |client, url| {
        let seeded: Vec<String> = client
            .query(
                "SELECT DISTINCT task_type FROM tasks WHERE project_id = $1::text::uuid",
                &[&PROJECT],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        let [seeded] = seeded.as_slice() else {
            panic!("the seed project has one task type: {seeded:?}");
        };
        // Stored after the seed, backlog first and critical last; hierarchy order puts the
        // critical root first and the backlog root last.
        for (id, title, task_type, priority, seq) in [
            (
                "20000000-0000-0000-0000-000000000007",
                "backlog root",
                "alpha",
                4,
                7,
            ),
            (
                "20000000-0000-0000-0000-000000000008",
                "critical root",
                "zeta",
                0,
                8,
            ),
        ] {
            client
                .execute(
                    "INSERT INTO tasks
                        (id, project_id, title, task_type, priority, seq_num, path_cache,
                         created_at, updated_at)
                     VALUES ($1::text::uuid, $2::text::uuid, $3, $4, $5, $6::integer,
                        $6::integer::text,
                        TIMESTAMPTZ '2026-01-01 00:00:00+00' + $6::integer * INTERVAL '1 second',
                        TIMESTAMPTZ '2026-01-01 00:00:00+00' + $6::integer * INTERVAL '1 second')",
                    &[&id, &PROJECT, &title, &task_type, &priority, &seq],
                )
                .await?;
        }
        let stats = task_stats(&pool(&url)?, PROJECT.parse()?).await?;
        let by_type = stats["by_type"].as_object().expect("by_type object");
        assert_eq!(
            by_type.keys().map(String::as_str).collect::<Vec<_>>(),
            ["zeta", seeded.as_str(), "alpha"],
            "{by_type:?}"
        );
        assert_eq!(by_type["zeta"], 1);
        assert_eq!(by_type[seeded.as_str()], 5);
        assert_eq!(by_type["alpha"], 1);
        Ok(())
    })
}
