//! Ordinary JSONL round-trip probes using private files and migrated databases.

use std::{
    fs,
    future::ready,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use gobby_core::{
    admission::{Admission, Caller},
    family::{ConfigEpoch, Extensions},
    mcp::{ToolCaller, ToolContext},
    postgres_pool::{Pool, PoolSettings},
    route_family::RouteFamily,
};
use gobby_memory::{BackupFixtureError, MemoryFamily, backup_to_path};
use gobby_test_support::database::{RunDatabase, new_run_suffix};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::{MEMORY, PROJECT, context, context_at_home, database, execute, get, pool};

pub(super) struct BackupFile(PathBuf);

impl BackupFile {
    pub(super) fn new() -> Self {
        let directory = std::env::temp_dir().join(format!("memory-backup-{}", new_run_suffix()));
        fs::create_dir(&directory).unwrap();
        Self(directory)
    }

    pub(super) fn path(&self) -> PathBuf {
        self.0.join("memories.jsonl")
    }
}

impl Drop for BackupFile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn family(db: &RunDatabase) -> MemoryFamily {
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .unwrap();
    family
}

async fn seed_project(db: &RunDatabase) {
    execute(
        db,
        format!("INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'backup test')"),
    )
    .await;
}

fn backup_tool_caller() -> ToolContext {
    ToolContext {
        project_id: Some(PROJECT.to_owned()),
        caller: Some(ToolCaller::ApiKey {
            user_id: "backup-fixture-user".to_owned(),
        }),
        ..ToolContext::default()
    }
}

#[tokio::test]
async fn served_backup_and_restore_refuse_without_an_active_epoch() {
    let results = check_served_backup_config(ConfigEpoch::unpublished(), false).await;
    assert_eq!(
        results.map(|result| result["success"].as_bool()),
        [Some(false); 2]
    );
}

#[tokio::test]
async fn served_backup_and_restore_refuse_a_malformed_enabled_value() {
    let results = check_served_backup_config(
        ConfigEpoch {
            revision: 1,
            active_values: Arc::new(serde_json::Map::from_iter([(
                "memory_backup.enabled".into(),
                json!("malformed"),
            )])),
        },
        false,
    )
    .await;
    assert_eq!(
        results.map(|result| result["success"].as_bool()),
        [Some(false); 2]
    );
}

#[tokio::test]
async fn served_backup_and_restore_use_defaults_in_a_published_epoch() {
    let [backup, restore] = check_served_backup_config(
        ConfigEpoch {
            revision: 1,
            active_values: Arc::default(),
        },
        true,
    )
    .await;
    assert_eq!(
        (backup["backed_up"].as_u64(), restore["restored"].as_u64()),
        (Some(1), Some(1))
    );
}

const OTHER_BACKUP_PROJECT: &str = "00000000-0000-4000-8000-000000000e3e";
const OTHER_BACKUP_MEMORY: &str = "11111111-0000-4000-8000-000000000001";

/// Serve two projects with one memory each and `path` as their configured backup path.
async fn served_family_with_shared_backup(
    db: &RunDatabase,
    home: &BackupFile,
    path: &Path,
) -> MemoryFamily {
    execute(
        db,
        format!(
            "INSERT INTO projects (id, name) VALUES ('{OTHER_BACKUP_PROJECT}', 'other backup project');
             INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type,
                                   created_at, updated_at)
             VALUES ('{OTHER_BACKUP_MEMORY}', '{OTHER_BACKUP_PROJECT}', false, 'fact',
                     'Other project', 'user', '2026-01-01', '2026-01-01')"
        ),
    )
    .await;
    let epoch = ConfigEpoch {
        revision: 1,
        active_values: Arc::new(serde_json::Map::from_iter([(
            "memory_backup.backup_path".into(),
            json!(path),
        )])),
    };
    let context = context_at_home(pool(db.url()), epoch, Extensions::new(), home.0.clone());
    let family = MemoryFamily::serve_records(false);
    RouteFamily::<()>::start(&family, &context).await.unwrap();
    for (id, project) in [
        (MEMORY, PROJECT),
        (OTHER_BACKUP_MEMORY, OTHER_BACKUP_PROJECT),
    ] {
        let (status, seeded) = get(&family, &format!("/api/memories/{id}")).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{seeded}");
        assert_eq!(seeded["project_id"], project);
    }
    family
}

fn projectless_backup_operators() -> [ToolContext; 2] {
    let user_id = "backup-fixture-user".to_owned();
    [
        ToolCaller::ApiKey {
            user_id: user_id.clone(),
        },
        ToolCaller::Browser { user_id },
    ]
    .map(|caller| ToolContext {
        caller: Some(caller),
        ..ToolContext::default()
    })
}

#[tokio::test]
async fn projectless_operators_back_up_all_projects_to_the_configured_path() {
    let db = database(true).await;
    let home = BackupFile::new();
    let path = home.0.join("all-memories.jsonl");
    let family = served_family_with_shared_backup(&db, &home, &path).await;
    for caller in projectless_backup_operators() {
        let result = family
            .write_tool_fixture("backup_memories", &caller, json!({}))
            .await;
        assert_eq!(result, Some(json!({"success": true, "backed_up": 2})));
        let contents = fs::read_to_string(&path).unwrap();
        let owners: Vec<(Value, Value)> = contents
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .map(|record| (record["id"].clone(), record["project_id"].clone()))
            .collect();
        assert_eq!(
            owners,
            [
                (json!(OTHER_BACKUP_MEMORY), json!(OTHER_BACKUP_PROJECT)),
                (json!(MEMORY), json!(PROJECT)),
            ]
        );
        fs::remove_file(&path).unwrap();
    }
}

#[tokio::test]
async fn projectless_operators_restore_configured_records_without_borrowing_a_project() {
    let db = database(true).await;
    let home = BackupFile::new();
    let path = fs::canonicalize(&home.0)
        .unwrap()
        .join("restore-memories.jsonl");
    // The same file, named from the directory the daemon started in.
    let started_in = std::env::current_dir().unwrap();
    let relative = started_in
        .ancestors()
        .skip(1)
        .map(|_| "..")
        .collect::<PathBuf>()
        .join(path.strip_prefix("/").unwrap());
    let family = served_family_with_shared_backup(&db, &home, &relative).await;
    for (caller, project) in projectless_backup_operators()
        .into_iter()
        .zip([PROJECT, OTHER_BACKUP_PROJECT])
    {
        let id = uuid::Uuid::new_v4().to_string();
        let mut record = incoming(&id, "Restored without a caller project");
        record["project_id"] = json!(project);
        let contents = format!("{record}\n");
        fs::write(&path, &contents).unwrap();
        let result = family
            .write_tool_fixture("restore_memories", &caller, json!({}))
            .await;
        assert_eq!(result, Some(json!({"success": true, "restored": 1})));
        let (status, restored) = get(&family, &format!("/api/memories/{id}")).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(restored["project_id"], project);
        assert_eq!(restored["content"], record["content"]);
        assert_eq!(fs::read_to_string(&path).unwrap(), contents);
    }
}

/// Neither tool runs for `caller`: the configured file and the stored memories stay as they are.
async fn check_configured_backup_refusal(caller: ToolContext) -> axum::http::StatusCode {
    let db = database(true).await;
    let home = BackupFile::new();
    let path = home.0.join("operator-memories.jsonl");
    let family = served_family_with_shared_backup(&db, &home, &path).await;
    let id = uuid::Uuid::new_v4().to_string();
    let contents = format!("{}\n", incoming(&id, "Must not be restored"));
    fs::write(&path, &contents).unwrap();
    for tool in ["backup_memories", "restore_memories"] {
        let result = family
            .write_tool_fixture(tool, &caller, json!({}))
            .await
            .unwrap();
        assert_eq!(result["success"], false, "{tool}: {result}");
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), contents);
    let (status, _) = get(&family, &format!("/api/memories/{id}")).await;
    status
}

#[tokio::test]
async fn a_projectless_bound_caller_cannot_use_the_configured_backup_manager() {
    let session = uuid::Uuid::new_v4().to_string();
    let status = check_configured_backup_refusal(ToolContext {
        session_id: Some(session.clone()),
        caller: Some(ToolCaller::Session {
            session_id: session,
            user_id: None,
            project_id: PROJECT.to_owned(),
        }),
        ..ToolContext::default()
    })
    .await;
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_operator_with_an_invalid_project_does_not_get_all_projects() {
    let status = check_configured_backup_refusal(ToolContext {
        project_id: Some("not-a-project-id".to_owned()),
        ..backup_tool_caller()
    })
    .await;
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
}

async fn check_served_backup_config(epoch: ConfigEpoch, usable: bool) -> [Value; 2] {
    let db = database(false).await;
    seed_project(&db).await;
    let pool = pool(db.url());
    let home = BackupFile::new();
    let checkout = BackupFile::new();
    let source = checkout.0.join(".gobby/memories.jsonl");
    let target = home.0.join("backups").join(PROJECT).join("memories.jsonl");
    let incoming_id = uuid::Uuid::new_v4().to_string();
    let source_contents = format!("{}\n", incoming(&incoming_id, "isolated restore source"));
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(&source, &source_contents).unwrap();
    let user = uuid::Uuid::new_v4().to_string();
    let machine = uuid::Uuid::new_v4().to_string();
    let client = pool.get().await.unwrap();
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1::text::uuid, $2, 'backup-config-fixture', 'fixture')",
            &[&user, &format!("{user}@example.test")],
        )
        .await
        .unwrap();
    client
        .execute(
            "INSERT INTO machines (id, hostname, owner_user_id)
         VALUES ($1::text::uuid, 'backup-config-fixture', $2::text::uuid)",
            &[&machine, &user],
        )
        .await
        .unwrap();
    client
        .execute(
            "INSERT INTO project_checkouts (project_id, machine_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&PROJECT, &machine, &checkout.0.to_str().unwrap()],
        )
        .await
        .unwrap();
    client
        .execute(
            "INSERT INTO memories (id, project_id, content)
         VALUES ($1::text::uuid, $2::text::uuid, 'isolated backup fixture')",
            &[&MEMORY, &PROJECT],
        )
        .await
        .unwrap();
    drop(client);

    let context = context_at_home(Arc::clone(&pool), epoch, Extensions::new(), home.0.clone());
    let family = MemoryFamily::serve_records(false);
    RouteFamily::<()>::start(&family, &context).await.unwrap();
    let caller = ToolContext {
        machine_id: Some(machine),
        caller: Some(ToolCaller::ApiKey { user_id: user }),
        ..backup_tool_caller()
    };
    let snapshot = async || -> String {
        let client = pool.get().await.unwrap();
        client
            .query_one(
                "SELECT jsonb_agg(to_jsonb(m) ORDER BY id)::text FROM memories m",
                &[],
            )
            .await
            .unwrap()
            .get(0)
    };
    let before = snapshot().await;
    let backup = family
        .write_tool_fixture("backup_memories", &caller, json!({}))
        .await
        .unwrap();
    let restore = family
        .write_tool_fixture("restore_memories", &caller, json!({}))
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(source).unwrap(), source_contents);
    if usable {
        let exported: Value = serde_json::from_str(&fs::read_to_string(target).unwrap()).unwrap();
        assert_eq!(exported["id"], MEMORY);
        let after: Vec<Value> = serde_json::from_str(&snapshot().await).unwrap();
        assert_eq!(after.len(), 2);
        assert!(
            after
                .iter()
                .any(|row| row["id"] == incoming_id && row["project_id"] == PROJECT)
        );
    } else {
        assert_eq!(
            snapshot().await,
            before,
            "backup or restore changed durable state"
        );
        assert!(
            !target.exists(),
            "backup created a file before config was usable"
        );
        for (name, result) in [("backup", &backup), ("restore", &restore)] {
            assert!(
                result["error"]
                    .as_str()
                    .is_some_and(|error| error.to_ascii_lowercase().contains("config")),
                "{name} did not identify configuration readiness"
            );
        }
    }
    [backup, restore]
}

#[tokio::test]
async fn backup_tool_binding_requires_trusted_manager() {
    let db = database(false).await;
    let family = family(&db).await;
    let caller = backup_tool_caller();
    let mut mismatches = Vec::new();
    for tool in ["backup_memories", "restore_memories"] {
        let actual = family.write_tool_fixture(tool, &caller, json!({})).await;
        let expected = json!({
            "success": false,
            "error": "Memory backup manager not available"
        });
        if actual.as_ref() != Some(&expected) {
            mismatches.push((tool, actual));
        }
        assert_eq!(
            gobby_memory::MEMORY
                .write_tool_fixture(tool, &caller, json!({}))
                .await,
            None,
            "the production family has no active fixture dispatch for {tool}"
        );
    }
    assert!(
        mismatches.is_empty(),
        "unbound backup tools: {mismatches:?}"
    );
}

#[tokio::test]
async fn backup_tools_use_only_the_trusted_scope_and_paths() {
    let db = database(true).await;
    let other_project = "00000000-0000-0000-0000-000000000e3e";
    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES ('{other_project}', 'other backup project');
             INSERT INTO memories (id, project_id, memory_type, content)
             VALUES ('11111111-0000-4000-8000-000000000001', '{other_project}', 'fact', 'Other project')"
        ),
    )
    .await;
    let target = BackupFile::new();
    let source = BackupFile::new();
    let caller_file = BackupFile::new();
    let family = family(&db).await.with_backup_tool_fixture(
        true,
        target.path(),
        source.path(),
        PROJECT.parse().unwrap(),
    );
    let caller = backup_tool_caller();
    for tool in ["backup_memories", "restore_memories"] {
        assert_eq!(
            family
                .write_tool_fixture(
                    tool,
                    &caller,
                    json!({"path": caller_file.path(), "project_id": other_project}),
                )
                .await,
            Some(json!({"success": false, "error": "Memory backup tools take no arguments"})),
        );
        assert!(!caller_file.path().exists());
        assert!(!target.path().exists());
    }

    assert_eq!(
        family
            .write_tool_fixture("backup_memories", &caller, json!({}))
            .await,
        Some(json!({"success": true, "backed_up": 1})),
    );
    let content = fs::read_to_string(target.path()).unwrap();
    assert_eq!(content.lines().count(), 1);
    let mut restored: Value = serde_json::from_str(&content).unwrap();
    assert_eq!(restored["id"], MEMORY);
    assert_eq!(restored["project_id"], PROJECT);
    restored["content"] = json!("Restored from the configured source");
    restored["updated_at"] = json!("2026-02-01T00:00:00+00:00");
    fs::write(source.path(), format!("{restored}\n")).unwrap();

    // Restore uses its configured source even without a current project.
    let caller = ToolContext {
        project_id: None,
        ..caller
    };
    assert_eq!(
        family
            .write_tool_fixture("restore_memories", &caller, json!({}))
            .await,
        Some(json!({"success": true, "restored": 1})),
    );
    let (status, stored) = get(&family, &format!("/api/memories/{MEMORY}")).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(stored["content"], restored["content"]);
    assert_eq!(fs::read_to_string(target.path()).unwrap(), content);
}

#[tokio::test]
async fn backup_tools_preserve_zero_counts_and_bound_file_errors() {
    let db = database(false).await;
    let target = BackupFile::new();
    let source = BackupFile::new();
    let caller = backup_tool_caller();
    let project = PROJECT.parse().unwrap();
    let family =
        family(&db)
            .await
            .with_backup_tool_fixture(false, target.path(), source.path(), project);
    fs::write(source.path(), "invalid backup fixture").unwrap();
    for (tool, expected) in [
        ("backup_memories", json!({"success": true, "backed_up": 0})),
        ("restore_memories", json!({"success": true, "restored": 0})),
    ] {
        assert_eq!(
            family.write_tool_fixture(tool, &caller, json!({})).await,
            Some(expected),
        );
    }
    assert!(!target.path().exists());

    let family = family.with_backup_tool_fixture(true, target.path(), source.path(), project);
    assert_eq!(
        family
            .write_tool_fixture("restore_memories", &caller, json!({}))
            .await,
        Some(json!({"success": false, "error": "Memory backup operation failed"})),
    );
    fs::remove_file(source.path()).unwrap();
    assert_eq!(
        family
            .write_tool_fixture("restore_memories", &caller, json!({}))
            .await,
        Some(json!({"success": true, "restored": 0})),
    );
}

fn python_update(url: &str) {
    const SCRIPT: &str = r#"
import os
import sys
from tempfile import TemporaryDirectory

with TemporaryDirectory(prefix="memory-backup-oracle-") as state:
    os.environ["GOBBY_HOME"] = state
    from gobby.storage.hub.postgres import PostgresHubDatabase
    from gobby.storage.memories import LocalMemoryManager

    database = PostgresHubDatabase(os.environ["DATABASE_URL"])
    try:
        LocalMemoryManager(database).update_memory(sys.argv[1], content="Changed after first page.")
    finally:
        database.close()
"#;
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new("uv")
        .args(["run", "--no-sync", "python", "-c", SCRIPT, MEMORY])
        .current_dir(&repository)
        .env("PYTHONPATH", repository.join("src"))
        .env("GOBBY_TEST_PROTECT", "1")
        .env("DATABASE_URL", url)
        .output()
        .expect("run real Python memory update");
    assert!(
        output.status.success(),
        "Python update failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn backup_snapshot_contains_each_live_id_once_and_restores() {
    let source = database(true).await;
    execute(&source, format!(
        "INSERT INTO memories (id,project_id,is_global,memory_type,content,source_type,created_at,updated_at)
         SELECT ('00000000-0000-4000-8000-' || lpad(n::text,12,'0'))::uuid, '{PROJECT}', false,
                'fact', 'Snapshot row ' || n, 'user', '2026-01-01', '2026-01-01'
         FROM generate_series(1,1001) AS n;
         INSERT INTO memories (id,project_id,memory_type,content,deleted_at)
         VALUES ('11111111-0000-4000-8000-000000000001','{PROJECT}','fact','Archived row',now());"
    )).await;
    let source_family = family(&source).await;
    let backup = BackupFile::new();
    let path = backup.path();
    assert_eq!(
        source_family
            .backup_file_fixture(&path, Some(PROJECT), async {
                let url = source.url().to_owned();
                tokio::task::spawn_blocking(move || python_update(&url))
                    .await
                    .unwrap();
            })
            .await,
        Ok(1002)
    );
    let content = fs::read_to_string(&path).unwrap();
    let records: Vec<Value> = content
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let ids: Vec<&str> = records
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 1002);
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    for (index, id) in ids[..1001].iter().enumerate() {
        assert_eq!(*id, format!("00000000-0000-4000-8000-{:012}", index + 1));
    }
    assert_eq!(ids[1001], MEMORY);
    assert_eq!(
        records[1001]["content"],
        "Corpus memory for the get ok case."
    );
    assert_eq!(records[1001]["type"], "fact");
    assert_eq!(records[1001]["source"], "user");
    assert_eq!(
        content.lines().last().unwrap(),
        concat!(
            "{\"content\": \"Corpus memory for the get ok case.\", ",
            "\"created_at\": \"2026-01-01T00:00:00+00:00\", \"created_by_agent\": null, ",
            "\"id\": \"a1c532a9-91d3-55d0-8bd2-534f4e767e42\", \"is_global\": false, ",
            "\"project_id\": \"00000000-0000-0000-0000-000000000e2e\", ",
            "\"rationale\": \"Recorded by the memory corpus.\", \"source\": \"user\", ",
            "\"source_id\": null, \"source_task_id\": null, \"tags\": [], ",
            "\"type\": \"fact\", \"updated_at\": \"2026-01-01T00:00:00+00:00\"}"
        )
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let (_, updated) = get(&source_family, &format!("/api/memories/{MEMORY}")).await;
    assert_eq!(updated["content"], "Changed after first page.");

    let destination = database(false).await;
    seed_project(&destination).await;
    let destination_family = family(&destination).await;
    assert_eq!(
        destination_family.restore_file_fixture(&path).await,
        Ok(1002)
    );
    let (_, restored) = get(&destination_family, &format!("/api/memories/{MEMORY}")).await;
    assert_eq!(restored["content"], records[1001]["content"]);
    let (status, list) = get(&destination_family, "/api/memories?limit=2000").await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(list["total_memories"], 1002);
    let mut restored_ids: Vec<_> = list["memories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    restored_ids.sort_unstable();
    assert_eq!(restored_ids, ids);
}

#[tokio::test]
async fn empty_export_keeps_existing_backup() {
    let db = database(false).await;
    seed_project(&db).await;
    let family = family(&db).await;
    let backup = BackupFile::new();
    let path = backup.path();
    fs::write(&path, b"previous snapshot\n").unwrap();
    assert_eq!(
        family
            .backup_file_fixture(&path, Some(PROJECT), ready(()))
            .await,
        Ok(0)
    );
    assert_eq!(fs::read(&path).unwrap(), b"previous snapshot\n");
}

#[tokio::test]
async fn offline_backup_round_trips_and_refuses_a_foreign_destination()
-> Result<(), Box<dyn std::error::Error>> {
    let source = database(true).await;
    let source_pool = pool(source.url());
    let project = PROJECT.parse()?;
    let output = BackupFile::new();
    let path = output.path();
    let foreign = format!("{}\n", json!({"project_id": OTHER_BACKUP_PROJECT}));
    fs::write(&path, &foreign)?;

    let refusal = backup_to_path(&source_pool, &path, Some(project))
        .await
        .unwrap_err();
    assert_eq!(
        refusal.to_string(),
        format!(
            "memory backup file {} may hold another project's memories",
            path.display()
        )
    );
    assert_eq!(fs::read_to_string(&path)?, foreign);
    fs::remove_file(&path)?;

    assert_eq!(backup_to_path(&source_pool, &path, Some(project)).await?, 1);
    let encoded = fs::read_to_string(&path)?;
    let record: Value = serde_json::from_str(&encoded)?;
    assert_eq!(record["id"], MEMORY);
    assert_eq!(record["project_id"], PROJECT);
    assert!(encoded.ends_with('\n'));

    let destination = database(false).await;
    seed_project(&destination).await;
    let destination_family = family(&destination).await;
    assert_eq!(destination_family.restore_file_fixture(&path).await, Ok(1));
    let (status, restored) = get(&destination_family, &format!("/api/memories/{MEMORY}")).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(restored["content"], record["content"]);
    assert_eq!(restored["project_id"], record["project_id"]);
    Ok(())
}

async fn assert_trusted_target_round_trip(path: &Path, project: Option<&str>) {
    let source = database(true).await;
    let source_family = family(&source).await;
    assert_eq!(
        source_family
            .backup_file_fixture(path, project, ready(()))
            .await,
        Ok(1)
    );
    let content = fs::read_to_string(path).unwrap();
    let record: Value = serde_json::from_str(&content).unwrap();
    assert_eq!(record["id"], MEMORY);

    let destination = database(false).await;
    seed_project(&destination).await;
    let destination_family = family(&destination).await;
    assert_eq!(destination_family.restore_file_fixture(path).await, Ok(1));
    let (status, restored) = get(&destination_family, &format!("/api/memories/{MEMORY}")).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(restored["content"], record["content"]);
    assert_eq!(restored["project_id"], record["project_id"]);
}

#[tokio::test]
async fn trusted_project_target() {
    let daemon_home = BackupFile::new();
    let daemon_working_directory = BackupFile::new();
    let project = uuid::Uuid::parse_str(PROJECT).unwrap();
    let expected = daemon_home
        .0
        .join("backups")
        .join(PROJECT)
        .join("memories.jsonl");
    let actual = MemoryFamily::default_backup_path_fixture(
        &daemon_home.0,
        &daemon_working_directory.0,
        Some(project),
    );
    assert_eq!(actual.as_ref(), Ok(&expected), "default project target");
    assert_trusted_target_round_trip(&actual.unwrap(), Some(PROJECT)).await;
}

#[tokio::test]
async fn trusted_daemon_target() {
    let daemon_home = BackupFile::new();
    let daemon_working_directory = BackupFile::new();
    let expected = daemon_working_directory
        .0
        .join(".gobby")
        .join("memories.jsonl");
    let actual = MemoryFamily::default_backup_path_fixture(
        &daemon_home.0,
        &daemon_working_directory.0,
        None,
    );
    assert_eq!(actual.as_ref(), Ok(&expected), "default daemon target");
    assert_trusted_target_round_trip(&actual.unwrap(), None).await;
}

#[cfg(unix)]
struct PythonLock(std::process::Child);

#[cfg(unix)]
impl Drop for PythonLock {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn atomic_export_and_python_sidecar_lock() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::fs::PermissionsExt,
        process::Stdio,
        time::Duration,
    };

    const SCRIPT: &str = r#"
import sys
from pathlib import Path
from gobby.sync.jsonl_io import export_file_lock

with export_file_lock(Path(sys.argv[1])):
    print('ready', flush=True)
    sys.stdin.read()
"#;
    let db = database(true).await;
    let family = family(&db).await;
    let backup = BackupFile::new();
    let path = backup.path();
    let lock_path = path.with_file_name(".memories.jsonl.lock");
    let previous = format!("{}\n", incoming(MEMORY, "Previous snapshot"));
    fs::write(&path, &previous).unwrap();
    fs::write(&lock_path, b"").unwrap();
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o400)).unwrap();
    let write_open = fs::OpenOptions::new().write(true).open(&lock_path);
    assert_eq!(
        write_open.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );

    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut holder = PythonLock(
        Command::new("uv")
            .args(["run", "--no-sync", "python", "-c", SCRIPT])
            .arg(&path)
            .current_dir(&repository)
            .env("PYTHONPATH", repository.join("src"))
            .env("GOBBY_HOME", &backup.0)
            .env("GOBBY_TEST_PROTECT", "1")
            .env("DATABASE_URL", db.url())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = holder.0.stdout.take().unwrap();
    let python_ready = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        line
    });
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), python_ready)
            .await
            .unwrap()
            .unwrap(),
        "ready\n"
    );

    let mut export = Box::pin(family.backup_file_fixture(&path, Some(PROJECT), ready(())));
    let early = tokio::time::timeout(Duration::from_secs(1), &mut export).await;
    assert_eq!(fs::read_to_string(&path).unwrap(), previous);
    drop(holder.0.stdin.take());
    let status = holder.0.wait().unwrap();
    assert!(status.success());
    assert!(
        early.is_err(),
        "export must wait on the Python lock: {early:?}"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), export)
            .await
            .unwrap(),
        Ok(1)
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777,
        0o400
    );
    let row: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(row["id"], MEMORY);
    assert_ne!(row["content"], "Previous snapshot");
}

#[tokio::test]
async fn a_configured_absolute_backup_path_cannot_replace_another_projects_export() {
    let db = database(true).await;
    let home = BackupFile::new();
    let path = home.0.join("shared-memories.jsonl");
    let family = served_family_with_shared_backup(&db, &home, &path).await;
    let caller = backup_tool_caller();
    // An empty file and the project's own export stay writable.
    fs::write(&path, "").unwrap();
    for _ in 0..2 {
        let exported = family
            .write_tool_fixture("backup_memories", &caller, json!({}))
            .await;
        assert_eq!(exported, Some(json!({"success": true, "backed_up": 1})));
    }
    let preserved = fs::read_to_string(&path).unwrap();
    let mut record: Value = serde_json::from_str(&preserved).unwrap();
    assert_eq!(record["project_id"], PROJECT);
    record.as_object_mut().unwrap().remove("project_id");

    let other = ToolContext {
        project_id: Some(OTHER_BACKUP_PROJECT.to_owned()),
        ..caller
    };
    // A line that cannot be read or names no project may be another project's.
    for contents in [
        preserved,
        "unreadable line\n".to_owned(),
        format!("{record}\n"),
    ] {
        fs::write(&path, &contents).unwrap();
        let refused = family
            .write_tool_fixture("backup_memories", &other, json!({}))
            .await
            .unwrap();
        assert_eq!(refused["success"], false, "{refused}");
        assert_eq!(fs::read_to_string(&path).unwrap(), contents);
        // The refusal names the file and the setting that gives each project its own.
        let error = refused["error"].as_str().unwrap();
        assert!(error.contains(path.to_str().unwrap()), "{error}");
        assert!(error.contains("memory_backup.backup_path"), "{error}");
    }
}

fn incoming(id: &str, content: &str) -> Value {
    json!({
        "id": id, "project_id": PROJECT, "is_global": false, "type": "fact",
        "content": content, "source": "user", "tags": ["new", "old"],
        "source_id": "00000000-0000-4000-8000-000000000011",
        "source_task_id": "00000000-0000-4000-8000-000000000012",
        "rationale": "Restored rationale", "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2100-01-01T00:00:00Z"
    })
}

#[tokio::test]
async fn restore_upsert_matches_python() {
    let db = database(true).await;
    execute(
        &db,
        format!(
            "UPDATE memories SET tags='[\"old\"]', access_count=4, surfaced_count=3,
                deleted_at=now(), dream_action='review', last_dreamed_at=now() WHERE id='{MEMORY}'"
        ),
    )
    .await;
    let family = family(&db).await;
    let backup = BackupFile::new();
    let path = backup.path();
    fs::write(
        &path,
        format!("{}\n", incoming(&MEMORY.to_uppercase(), "Restored content")),
    )
    .unwrap();
    assert_eq!(family.restore_file_fixture(&path).await, Ok(1));
    let (_, restored) = get(&family, &format!("/api/memories/{MEMORY}")).await;
    assert_eq!(restored["content"], "Restored content");
    assert_eq!(restored["rationale"], "Restored rationale");
    assert_eq!(restored["tags"], json!(["old", "new"]));
    assert_eq!(restored["access_count"], 4);
    assert_eq!(restored["surfaced_count"], 3);
    assert_eq!(restored["source_session_id"], Value::Null);
    assert_eq!(restored["source_task_id"], Value::Null);
    assert_eq!(restored["deleted_at"], Value::Null);
    assert_eq!(restored["dream_action"], Value::Null);
    assert_eq!(restored["last_dreamed_at"], Value::Null);
    assert_eq!(restored["vector_needs_reindex"], true);
}

#[tokio::test]
async fn restore_rejects_malformed_or_missing_owner_without_writes() {
    let db = database(false).await;
    seed_project(&db).await;
    let family = family(&db).await;
    let backup = BackupFile::new();
    let path = backup.path();
    let valid = incoming(MEMORY, "Valid first row");
    fs::write(&path, format!("{valid}\n{{\n")).unwrap();
    assert_eq!(
        family.restore_file_fixture(&path).await,
        Err(BackupFixtureError::Failed)
    );
    let (status, _) = get(&family, &format!("/api/memories/{MEMORY}")).await;
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
    let mut missing_owner = incoming(
        "00000000-0000-4000-8000-000000000013",
        "Ordinary missing owner",
    );
    missing_owner["project_id"] = json!("00000000-0000-4000-8000-000000000014");
    fs::write(&path, format!("{valid}\n{missing_owner}\n")).unwrap();
    assert_eq!(
        family.restore_file_fixture(&path).await,
        Err(BackupFixtureError::Failed)
    );
    let (status, _) = get(&family, &format!("/api/memories/{MEMORY}")).await;
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn restore_refuses_an_unarmed_pool_without_writing() {
    let db = database(false).await;
    seed_project(&db).await;
    let unarmed = Arc::new(
        Pool::build(
            db.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-memory-unarmed-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("build unarmed fixture pool"),
    );
    let restorer = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&restorer, &context(unarmed))
        .await
        .expect("start restore fixture");
    let observer = family(&db).await;
    let route = format!("/api/memories/{MEMORY}");
    assert_eq!(
        get(&observer, &route).await.0,
        axum::http::StatusCode::NOT_FOUND
    );
    let backup = BackupFile::new();
    let path = backup.path();
    let row = incoming(MEMORY, "Must not be restored without a fence");
    fs::write(&path, format!("{row}\n")).expect("write the restore fixture");

    assert_eq!(
        restorer.restore_file_fixture(&path).await,
        Err(BackupFixtureError::Failed)
    );
    assert_eq!(
        get(&observer, &route).await.0,
        axum::http::StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn restore_rejects_non_exporter_timestamp_forms_atomically() {
    let db = database(false).await;
    seed_project(&db).await;
    let family = family(&db).await;
    let backup = BackupFile::new();
    let path = backup.path();
    let valid = incoming(MEMORY, "Valid first row");
    for timestamp in [
        "2026-01-01T00:00",
        "2026-01-01T00",
        "20260101T000000Z",
        "2026-01-01X00:00:00",
        "2026-01-01T00:00:00,5",
        "2026-01-01T00:00:00+0000",
    ] {
        let mut second = incoming("00000000-0000-4000-8000-000000000013", "Second row");
        second["updated_at"] = json!(timestamp);
        fs::write(&path, format!("{valid}\n{second}\n")).unwrap();
        assert_eq!(
            family.restore_file_fixture(&path).await,
            Err(BackupFixtureError::Failed),
            "hand-edited timestamp: {timestamp}"
        );
        let (status, _) = get(&family, &format!("/api/memories/{MEMORY}")).await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn restore_rejects_non_exporter_jsonl_forms_atomically() {
    let db = database(false).await;
    seed_project(&db).await;
    let family = family(&db).await;
    let backup = BackupFile::new();
    let path = backup.path();
    let valid = incoming(MEMORY, "Valid first row");
    let second = incoming("00000000-0000-4000-8000-000000000013", "Second row");
    let duplicate = incoming(&MEMORY.to_uppercase(), "Case variant duplicate");
    let mut nonstring_rationale = second.clone();
    nonstring_rationale["rationale"] = json!(123);
    let mut nonstring_agent = second.clone();
    nonstring_agent["created_by_agent"] = json!(true);
    let second_text = second.to_string();
    let prefix = second_text.strip_suffix('}').unwrap();
    let cases = [
        ("lone CR", format!("{valid}\r{second}\r")),
        ("case variant duplicate", format!("{valid}\n{duplicate}\n")),
        (
            "nonstring rationale",
            format!("{valid}\n{nonstring_rationale}\n"),
        ),
        ("nonstring agent", format!("{valid}\n{nonstring_agent}\n")),
        (
            "ignored NaN",
            format!("{valid}\n{prefix},\"extra\":NaN}}\n"),
        ),
        (
            "ignored Infinity",
            format!("{valid}\n{prefix},\"extra\":Infinity}}\n"),
        ),
        (
            "ignored negative Infinity",
            format!("{valid}\n{prefix},\"extra\":-Infinity}}\n"),
        ),
    ];
    for (label, contents) in cases {
        fs::write(&path, contents).unwrap();
        assert_eq!(
            family.restore_file_fixture(&path).await,
            Err(BackupFixtureError::Failed),
            "hand-edited JSONL: {label}"
        );
        let (status, _) = get(&family, &format!("/api/memories/{MEMORY}")).await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn export_restore_preserves_unicode_separators_and_microseconds() {
    let source = database(true).await;
    let content = "NEL\u{85}LS\u{2028}PS\u{2029}end";
    execute(
        &source,
        format!(
            "UPDATE memories SET content='{content}', created_at='2026-01-01T00:00:00.123456Z',
                updated_at='2026-01-01T00:00:00.654321Z' WHERE id='{MEMORY}'"
        ),
    )
    .await;
    let source_family = family(&source).await;
    let backup = BackupFile::new();
    let path = backup.path();
    assert_eq!(
        source_family
            .backup_file_fixture(&path, Some(PROJECT), ready(()))
            .await,
        Ok(1)
    );
    let bytes = fs::read_to_string(&path).unwrap();
    assert!(bytes.contains(content));
    let record: Value = serde_json::from_str(bytes.trim_end_matches('\n')).unwrap();
    assert_eq!(record["created_at"], "2026-01-01T00:00:00.123456+00:00");
    assert_eq!(record["updated_at"], "2026-01-01T00:00:00.654321+00:00");
    let destination = database(false).await;
    seed_project(&destination).await;
    let destination_family = family(&destination).await;
    assert_eq!(destination_family.restore_file_fixture(&path).await, Ok(1));
    let (_, restored) = get(&destination_family, &format!("/api/memories/{MEMORY}")).await;
    assert_eq!(restored["content"], content);
    assert_eq!(restored["created_at"], record["created_at"]);
    assert_eq!(restored["updated_at"], record["updated_at"]);
}

#[tokio::test]
async fn restore_leap_second_uses_native_timestamp_normalization() {
    let db = database(false).await;
    seed_project(&db).await;
    let family = family(&db).await;
    let backup = BackupFile::new();
    let path = backup.path();
    let mut row = incoming(MEMORY, "Leap second timestamp");
    row["created_at"] = json!("2016-12-31T23:59:60Z");
    fs::write(&path, format!("{row}\n")).unwrap();
    assert_eq!(family.restore_file_fixture(&path).await, Ok(1));
    let (_, restored) = get(&family, &format!("/api/memories/{MEMORY}")).await;
    assert_eq!(restored["created_at"], "2017-01-01T00:00:00+00:00");
}

pub(super) async fn upload_restore(family: &MemoryFamily, body: String) -> Value {
    let family: &dyn RouteFamily<()> = family;
    let response = family
        .router()
        .oneshot(
            Request::post("/api/memories/backup/restore")
                .extension(Admission::Admitted(Caller::BreakGlass))
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.unwrap();
    assert_eq!(
        parts.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn restore_reconciles_only_committed_winning_outcomes() {
    restore_winning_outcomes(false).await;
}

#[tokio::test]
async fn restore_upload_reconciles_only_committed_winning_outcomes() {
    restore_winning_outcomes(true).await;
}

async fn restore_winning_outcomes(upload: bool) {
    const REACTIVATED: &str = "00000000-0000-4000-8000-000000000013";
    const CREATED: &str = "00000000-0000-4000-8000-000000000014";
    const KEPT: &str = "00000000-0000-4000-8000-000000000015";
    let db = Arc::new(database(true).await);
    execute(
        &db,
        format!(
            "INSERT INTO memories (id, project_id, memory_type, content, updated_at,
                                    deleted_at, vector_needs_reindex)
             VALUES ('{REACTIVATED}', '{PROJECT}', 'fact', 'Archived content',
                     '2026-01-01', now(), TRUE),
                    ('{KEPT}', '{PROJECT}', 'fact', 'Newer stored content',
                     '2026-01-01', NULL, TRUE)"
        ),
    )
    .await;
    let (context, _transport) = super::writes::vector_projection_context(&db).await;
    let family = if upload {
        MemoryFamily::serve_records(true)
    } else {
        MemoryFamily::record_fixture()
    };
    RouteFamily::<()>::start(&family, &context).await.unwrap();
    let mut kept = incoming(KEPT, "Stale backup content");
    kept["updated_at"] = json!("2000-01-01T00:00:00Z");
    let rows = format!(
        "{}\n{}\n{}\n{kept}\n",
        incoming(MEMORY, "Winning update"),
        incoming(REACTIVATED, "Winning reactivation"),
        incoming(CREATED, "Winning creation"),
    );
    if upload {
        assert_eq!(upload_restore(&family, rows).await["restored"], 3);
    } else {
        let backup = BackupFile::new();
        let path = backup.path();
        fs::write(&path, rows).unwrap();
        assert_eq!(family.restore_file_fixture(&path).await, Ok(3));
    }
    for (id, content) in [
        (MEMORY, "Winning update"),
        (REACTIVATED, "Winning reactivation"),
        (CREATED, "Winning creation"),
    ] {
        let (status, row) = get(&family, &format!("/api/memories/{id}")).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(row["content"], content);
        assert!(row["deleted_at"].is_null());
        assert_eq!(row["vector_needs_reindex"], false, "reconciled {id}");
    }
    let (_, kept) = get(&family, &format!("/api/memories/{KEPT}")).await;
    assert_eq!(kept["content"], "Newer stored content");
    assert_eq!(
        kept["vector_needs_reindex"], true,
        "no projection for skipped row"
    );
}

#[tokio::test]
async fn cancelled_restore_finishes_owned_projection() {
    // Same global projection key and bounded waiter protocol as the write-store fixture.
    const PROJECTION_FENCE: i64 = 4_607_187_217_790_855_201;
    const FIXTURE_BUDGET: Duration = Duration::from_secs(5);
    let db = Arc::new(database(false).await);
    seed_project(&db).await;
    let (context, _transport) = super::writes::vector_projection_context(&db).await;
    let family = Arc::new(MemoryFamily::record_fixture());
    RouteFamily::<()>::start(family.as_ref(), &context)
        .await
        .unwrap();
    let backup = BackupFile::new();
    let path = backup.path();
    fs::write(&path, format!("{}\n", incoming(MEMORY, "Owned restore"))).unwrap();
    let (client, connection) = tokio_postgres::connect(db.url(), tokio_postgres::NoTls)
        .await
        .unwrap();
    let connection = tokio::spawn(connection);
    client
        .query_one("SELECT pg_advisory_lock($1)", &[&PROJECTION_FENCE])
        .await
        .unwrap();

    let caller_family = Arc::clone(&family);
    let caller = tokio::spawn(async move { caller_family.restore_file_fixture(&path).await });
    let waiting = tokio::time::timeout(FIXTURE_BUDGET, async {
        loop {
            let count: i64 = client
                .query_one(
                    "SELECT count(*) FROM pg_locks holder JOIN pg_locks waiter
                       USING (locktype, database, classid, objid, objsubid)
                     WHERE holder.pid = pg_backend_pid() AND holder.locktype = 'advisory'
                       AND holder.granted AND NOT waiter.granted",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if count == 1 || caller.is_finished() {
                break count;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    caller.abort();
    let cancelled = caller.await;
    let released: bool = client
        .query_one("SELECT pg_advisory_unlock($1)", &[&PROJECTION_FENCE])
        .await
        .unwrap()
        .get(0);
    drop(client);
    connection.await.unwrap().unwrap();
    assert!(released);
    assert_eq!(waiting.unwrap(), 1, "restore reached the transaction fence");
    assert!(cancelled.unwrap_err().is_cancelled());

    let projected = tokio::time::timeout(FIXTURE_BUDGET, async {
        loop {
            let (status, row) = get(family.as_ref(), &format!("/api/memories/{MEMORY}")).await;
            if status == axum::http::StatusCode::OK && row["vector_needs_reindex"] == false {
                break row;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        projected.is_ok(),
        "owned projection must finish after caller cancellation"
    );
    assert_eq!(projected.unwrap()["content"], "Owned restore");
}
