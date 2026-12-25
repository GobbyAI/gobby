//! Replay the recorded Python DELETE cases through the native history door.

use std::fs::{self, DirBuilder, File};
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::http_replay::compare::{first_difference, normalized_document};
use crate::http_replay::corpus::{parse_case, recorded_db_delta, recorded_side_effects};
use crate::http_replay::db_delta::{Row, table_delta};
use crate::http_replay::side_effects::{files_home_snapshot, home_captures};
use crate::http_replay::{open_window, v3_manifest};

use super::{AttachmentNamespace, ConfinedHistory, DELETE, DELETE_SQL, Fixture, Harness, corpus};

const ATTACHMENT_DELETE: &str =
    include_str!("../../../../tests/contracts/v3/chat_history_delete_attachment_sweep.json");
const ATTACHMENT_DELETE_SQL: &str =
    include_str!("../../../../tests/contracts/v3/seeds/chat_history_delete_attachment_sweep.sql");

async fn snapshot(db: &Fixture, table: &str) -> Result<Vec<Row>> {
    let sql = match table {
        "chat_messages" => {
            "SELECT row_to_json(snapshot_row)::text FROM (
                 SELECT id, conversation_id, role, content, seq FROM chat_messages
             ) snapshot_row"
        }
        "chat_attachments" => {
            "SELECT row_to_json(snapshot_row)::text FROM (
                 SELECT id, project_id, conversation_id, message_id, filename, local_path
                 FROM chat_attachments
             ) snapshot_row"
        }
        _ => bail!("unexpected chat history capture table {table}"),
    };
    db.client
        .query(sql, &[])
        .await?
        .into_iter()
        .map(|row| Ok(serde_json::from_str(row.try_get::<_, &str>(0)?)?))
        .collect()
}

async fn seed_attachments(db: &Fixture, files: &Path) -> Result<()> {
    db.client
        .batch_execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ('21000000-0000-4000-8000-000000000001', 'corpus@example.test', 'Corpus', 'fixture');
             INSERT INTO machines (id, owner_user_id)
             VALUES ('21000000-0000-4000-8000-000000000002', '21000000-0000-4000-8000-000000000001');
             INSERT INTO projects (id, name)
             VALUES ('6b7d25ba-e974-5682-8351-d09742fdb091', 'Corpus');",
        )
        .await?;
    let manifest: Value = serde_json::from_reader(File::open(v3_manifest())?)?;
    let seeds = manifest["startup"]["chat_history"]["files_home_files"]
        .as_object()
        .context("recorded chat-history file seeds")?;
    assert_eq!(seeds.len(), 2);
    for (locator, data) in seeds {
        let path = files.join(locator);
        let mut directory = DirBuilder::new();
        directory.recursive(true);
        #[cfg(unix)]
        directory.mode(0o700);
        directory.create(path.parent().context("recorded attachment directory")?)?;
        fs::write(path, data.as_str().context("recorded attachment bytes")?)?;
    }
    Ok(())
}

async fn replay_delete(recording: &str, sql: &str, with_attachments: bool) -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let home = tempfile::tempdir()?;
    let files = home.path().join("files");
    let directory = &mut DirBuilder::new();
    #[cfg(unix)]
    directory.mode(0o700);
    directory.create(&files)?;
    if with_attachments {
        seed_attachments(&db, &files).await?;
    }
    db.client.batch_execute(sql).await?;
    let case = parse_case(&serde_json::from_str(recording)?)?;
    let mut before = Vec::new();
    for entry in &case.db_delta {
        let table = entry["table"].as_str().context("recorded capture table")?;
        before.push(snapshot(&db, table).await?);
    }
    let before_files = files_home_snapshot(home.path())?;
    let harness = Harness::open_with_bootstrap(
        Some(Arc::clone(&db.pool)),
        AttachmentNamespace::Legacy,
        ConfinedHistory::default(),
        None,
        &format!("datastore_mode: local\nfiles_home: {}\n", json!(files)),
    )
    .await?;
    let (method, target, _, _) = corpus(recording)?;
    let (status, body) = harness.operator(method, &target).await?;
    let response = json!({
        "status": status.as_u16(),
        "headers": {"content-type": "application/json"},
        "body": body,
    });
    let window = open_window();
    let mut db_delta = Vec::new();
    for (entry, before) in case.db_delta.iter().zip(before) {
        let table = entry["table"].as_str().context("recorded capture table")?;
        let after = snapshot(&db, table).await?;
        let delta = table_delta(&before, &after, entry, &window)
            .map_err(|error| anyhow::anyhow!("capture {table} delta: {error:?}"))?;
        db_delta.push(delta);
    }
    let after_files = files_home_snapshot(home.path())?;
    let side_effects: Vec<_> = case
        .side_effects
        .iter()
        .map(|entry| json!(home_captures(&before_files, &after_files, &entry["match"])))
        .collect();
    let expected = normalized_document(
        &case,
        case.response.as_ref().context("recorded response")?,
        &recorded_db_delta(&case)?,
        &recorded_side_effects(&case)?,
        &window,
    )?;
    let actual = normalized_document(&case, &response, &db_delta, &side_effects, &window)?;
    if let Some(pointer) = first_difference(&expected, &actual) {
        bail!(
            "{} differs from the Python recording at {pointer}\nexpected: {expected}\nactual: {actual}",
            case.name
        );
    }
    Ok(())
}

#[tokio::test]
async fn history_delete_native_replays_corpus() -> Result<()> {
    replay_delete(DELETE, DELETE_SQL, false).await
}

#[tokio::test]
async fn history_delete_attachment_native_replays_corpus() -> Result<()> {
    replay_delete(ATTACHMENT_DELETE, ATTACHMENT_DELETE_SQL, true).await
}
