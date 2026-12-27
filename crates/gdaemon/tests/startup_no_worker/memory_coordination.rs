use std::{
    fs,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use gobby_core::{
    config::FalkorConfig, database_concurrency::pool_budget::NATIVE_POOL_SHARE_KEY,
    falkor::GraphClient,
};
use gobby_test_support::falkor_store::{isolated_falkor, unique_graph_name};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    BOOT_WAIT, FixtureRoot, boot_with, client, fixture_path, memory_fixture_epoch,
    memory_fixture_root, persist_fixture_epoch, ready_database, request_with_headers, seed,
    wait_for_row_matching,
};

struct FixtureGraph(GraphClient);

impl Drop for FixtureGraph {
    fn drop(&mut self) {
        let _ = self.0.delete_graph();
    }
}

fn observe_file(root: &FixtureRoot, name: &str) -> Result<Option<Value>> {
    if let Ok(error) = fs::read_to_string(root.path().join("memory-coordination-error")) {
        anyhow::bail!("memory coordination observer failed: {error}");
    }
    match fs::read(root.path().join(name)) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn wait_for_config_revision(root: &FixtureRoot, revision: i64) -> Result<()> {
    let deadline = Instant::now() + BOOT_WAIT;
    loop {
        if observe_file(root, "memory-pool-status")?
            .is_some_and(|status| status["config_revision"] == revision)
        {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "serve did not observe config revision {revision}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn queue_waiting(observer: &mut postgres::Client, blocker: i32) -> Result<bool> {
    Ok(observer
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
               WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid))
                 AND query LIKE '%graph_status = ''pending'' FOR UPDATE%')",
            &[&blocker],
        )?
        .get(0))
}

fn wait_for_queue(root: &FixtureRoot, observer: &mut postgres::Client, blocker: i32) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(4);
    // PostgreSQL exposes lock waiters as a snapshot, without a notification channel.
    loop {
        // The queue holds two serve checkouts. The HTTP request needs a third.
        if queue_waiting(observer, blocker)?
            && let Some(pool) = observe_file(root, "memory-pool-status")?
            && pool["max_size"] == 3
            && pool["checked_out"].as_u64().is_some_and(|count| count >= 2)
            && pool["spare"].as_u64().is_some_and(|count| count > 0)
            && pool["waiting"] == 0
        {
            return Ok(());
        }
        anyhow::ensure!(
            observe_file(root, "memory-queue-result")?.is_none() && Instant::now() < deadline,
            "real queue pass never reached the held row with spare serve capacity"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn observe_invalidation(
    root: &FixtureRoot,
    project: Uuid,
    receive: &mpsc::Receiver<Option<(u16, Value)>>,
) -> Result<(Option<(u16, Value)>, bool)> {
    let first_signal_by = Instant::now() + Duration::from_secs(3);
    let mut sample_until = None;
    let mut reply = None;
    let mut job_visible = false;
    loop {
        let remaining = sample_until
            .unwrap_or(first_signal_by)
            .saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let interval = remaining.min(Duration::from_millis(20));
        if reply.is_some() {
            // The request sender has finished. Only the status file can still change.
            thread::sleep(interval);
        } else {
            match receive.recv_timeout(interval) {
                Ok(response) => reply = Some(response.context("operator invalidate response")?),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(job) = observe_file(root, "memory-job-status")?
            && job["status"] == "running"
            && job["project_id"] == json!(project)
            && job["job_id"].as_str().is_some()
        {
            job_visible = true;
        }
        if sample_until.is_none() && (reply.is_some() || job_visible) {
            sample_until = Some(Instant::now() + Duration::from_millis(500));
        }
    }
    Ok((reply, job_visible))
}

#[test]
fn no_worker_native_invalidate_shares_maintenance_coordination() -> Result<()> {
    let run = ready_database().context("memory coordination requires an isolated test hub")?;
    let mut database = client(run.url())?;
    seed(&mut database, true)?;
    // Keep the HTTP request independent of the queue's two held pool checkouts.
    database.execute(
        "INSERT INTO config_store (key, value) VALUES ($1, '3')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        &[&NATIVE_POOL_SHARE_KEY],
    )?;
    let queue_project = Uuid::new_v4();
    let clear_project = Uuid::new_v4();
    let memory = Uuid::new_v4();
    database.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'queue project'), ($2, 'clear project')",
        &[&queue_project, &clear_project],
    )?;
    database.execute(
        "INSERT INTO memories (id, project_id, content, graph_processed, graph_status)
         VALUES ($1, $2, 'Queue coordination fixture', false, 'pending')",
        &[&memory, &queue_project],
    )?;
    database.batch_execute(
        "INSERT INTO prompts (id, name, content, variables, scope) VALUES
         (gen_random_uuid(), 'memory/extract_entities', '{{ content }}', '{}', 'global'),
         (gen_random_uuid(), 'memory/extract_relations', '{{ content }} {{ entities }}', '{}', 'global'),
         (gen_random_uuid(), 'memory/delete_relations', '{{ existing_relations }} {{ new_relations }}', '{}', 'global');",
    )?;

    let graph = isolated_falkor()?.context("set the isolated Falkor fixture credential")?;
    let config = FalkorConfig {
        host: graph.host,
        port: graph.port,
        password: Some(graph.password),
    };
    let graph_name = unique_graph_name("serve_maintenance");
    let mut graph = FixtureGraph(GraphClient::from_config(&config, &graph_name)?);
    graph.0.query("RETURN 1 AS value", None)?;
    let root = memory_fixture_root(run.url(), true)?;
    let mut epoch = memory_fixture_epoch();
    epoch["active_values"] = json!({
        "databases.falkordb.host": config.host,
        "databases.falkordb.port": config.port,
        "databases.falkordb.password": config.password,
        "databases.falkordb.graph_name": graph_name,
    });
    persist_fixture_epoch(&mut database, &root, &epoch)?;
    let port = root.ports.http;
    let mut served = boot_with(&root, "memory-coordination", &fixture_path(), |command| {
        command.arg("--memory-coordination");
    });
    wait_for_row_matching(&mut served, port, BOOT_WAIT, |row| {
        row["restart_recovery_pending"] == false
    })
    .map_err(anyhow::Error::msg)?;
    let credential = fs::read_to_string(root.path().join("break_glass"))?;
    let headers = format!("X-Gobby-Break-Glass: {}\r\n", credential.trim());

    // A row lock in project A stops actual queue work after it acquires graph exclusion.
    // Invalidate targets project B, so its completion cannot depend on the held row lock.
    let mut observer = client(run.url())?;
    let mut hold = database.transaction()?;
    let blocker: i32 = hold.query_one("SELECT pg_backend_pid()", &[])?.get(0);
    hold.query_one(
        "SELECT id FROM memories WHERE id = $1 FOR UPDATE",
        &[&memory],
    )?;
    fs::write(root.path().join("memory-queue-start"), [])?;
    wait_for_queue(&root, &mut observer, blocker)?;
    anyhow::ensure!(
        observe_file(&root, "memory-job-status")?.is_some_and(|job| job["status"] == "idle"),
        "job observer did not report idle before invalidate"
    );

    let path = format!("/api/memories/invalidate?project_id={clear_project}");
    let (send, receive) = mpsc::sync_channel(1);
    let request = thread::spawn(move || {
        let _ = send.send(request_with_headers(port, "POST", &path, &headers));
    });
    let (early_reply, job_visible) = observe_invalidation(&root, clear_project, &receive)?;
    let finished_while_held = early_reply.is_some();
    let held_pool = observe_file(&root, "memory-pool-status")?;
    anyhow::ensure!(
        observe_file(&root, "memory-queue-result")?.is_none()
            && queue_waiting(&mut observer, blocker)?,
        "queue released early"
    );
    hold.rollback()?;
    let reply = match early_reply {
        Some(reply) => reply,
        None => receive
            .recv_timeout(Duration::from_secs(5))
            .with_context(|| format!("operator invalidate reply missing, held pool={held_pool:?}"))?
            .with_context(|| {
                format!("operator invalidate response missing, held pool={held_pool:?}")
            })?,
    };
    request
        .join()
        .map_err(|_| anyhow::anyhow!("invalidate thread panicked"))?;
    fs::write(root.path().join("memory-observer-stop"), [])?;
    assert!(!root.path().join("backend-started").exists());
    anyhow::ensure!(
        finished_while_held || job_visible,
        "invalidate produced no signal within 3 seconds: held pool={held_pool:?}, \
         late status={}, graph clear reported={}, vector failure reported={}",
        reply.0,
        reply.1.get("graph_cleared").is_some(),
        reply.1.get("vectors_error").is_some(),
    );
    assert_eq!(reply.0, 200);
    assert_eq!(
        (finished_while_held, job_visible),
        (false, true),
        "served invalidate must reserve a visible job and wait for the other surface's queue pass"
    );
    Ok(())
}
