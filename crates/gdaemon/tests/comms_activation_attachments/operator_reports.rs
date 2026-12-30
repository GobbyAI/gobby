use super::*;
use gobby_core::admission::verify_run_fact;

const PYTHON_COMPOSE: &str =
    include_str!("../../../../tests/contracts/v3/comms_mcp_compose_status_report.json");
const PYTHON_SNAPSHOT: &str = include_str!("operator_report_snapshot.json");

fn pause_after_capture(rig: &Rig) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
    let started = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    // Initial admission reads the directory's configured channel, active channel, and operator.
    let at = rig.directory.lookups.load(Ordering::SeqCst) + 3;
    *rig.directory.pause.lock().unwrap() = Some(LookupPause {
        at,
        started: started.clone(),
        resume: resume.clone(),
    });
    (started, resume)
}

#[tokio::test(flavor = "current_thread")]
async fn stopped_after_capture_refuses_a_report_without_side_effects() -> Result<()> {
    let rig = Rig::open().await?;
    let caller = report_step(&rig, true).await?;
    let Some(ToolCaller::DaemonOwned { launcher }) = &caller.caller else {
        anyhow::bail!("fixture caller is not daemon-owned");
    };
    let fact = launcher.run_fact().context("fixture run fact")?;
    let run = Uuid::parse_str(fact.run_id())?;
    let payload = b"captured before the run stops";
    let path = rig
        .file(".gobby/reports/stop.md", payload)?
        .canonicalize()?;
    let report = record_report(
        &rig,
        Uuid::parse_str(&rig.project)?,
        &operator_key(),
        &path,
        &format!("{:x}", Sha256::digest(payload)),
    )
    .await?;
    let mark = rig.mark().await?;
    let (started, resume) = pause_after_capture(&rig);
    let call = rig.tool(
        OPERATOR,
        caller,
        json!({"channel": OPERATOR_CHANNEL, "file_path": text(&path)}),
    );
    tokio::pin!(call);
    tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(3), started.notified()) => result?,
        answer = &mut call => anyhow::bail!("send answered before the post-capture check: {answer:?}"),
    }
    rig.pool
        .get()
        .await?
        .execute(
            "UPDATE pipeline_executions SET status = 'cancelled' WHERE id = $1",
            &[&run],
        )
        .await?;
    resume.notify_one();
    let answer = tokio::time::timeout(Duration::from_secs(3), call).await??;
    assert_eq!(answer["success"], false, "{answer}");
    rig.unchanged(&mark, "post-capture run stop").await?;
    assert_eq!(acknowledgement(&rig, report).await?, (false, None));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn an_uncertain_report_send_stays_unacknowledged_and_is_not_repeated() -> Result<()> {
    let rig = Rig::open().await?;
    let caller = report_step(&rig, true).await?;
    let payload = b"uncertain report payload";
    let path = rig
        .file(".gobby/reports/uncertain.md", payload)?
        .canonicalize()?;
    let report = record_report(
        &rig,
        Uuid::parse_str(&rig.project)?,
        &operator_key(),
        &path,
        &format!("{:x}", Sha256::digest(payload)),
    )
    .await?;
    rig.adapter
        .during_next(|| panic!("synthetic adapter stopped during delivery"));
    let answer = rig
        .tool(
            OPERATOR,
            caller,
            json!({"channel": OPERATOR_CHANNEL, "file_path": text(&path)}),
        )
        .await?;
    assert_eq!(
        answer,
        refusal(gobby_comms::attachment_send::OUTCOME_UNKNOWN)
    );
    assert_eq!(
        rig.adapter.sent(),
        vec![(OPERATOR_CHAT.to_owned(), payload.to_vec())]
    );
    assert_eq!(acknowledgement(&rig, report).await?, (false, None));
    Ok(())
}

async fn report_step(rig: &Rig, grant: bool) -> Result<ToolContext> {
    report_step_in(rig, grant, None).await
}

async fn report_step_in(rig: &Rig, grant: bool, parent: Option<Uuid>) -> Result<ToolContext> {
    let run = Uuid::new_v4();
    let project = Uuid::parse_str(&rig.project)?;
    let machine = Uuid::parse_str(&rig.machine)?;
    let session = Uuid::parse_str(&rig.seat)?;
    let db = rig.pool.get().await?;
    db.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, last_activity)
         VALUES ($1, $1::uuid::text, $2, 'codex', $3, 'active', now())
         ON CONFLICT (id) DO NOTHING",
        &[&session, &machine, &project],
    )
    .await?;
    db.execute(
        "INSERT INTO pipeline_executions
         (id, pipeline_name, project_id, status, session_id, parent_execution_id, definition_json)
         VALUES ($1, 'synthetic-file-report', $2, 'running', $3, $4, $5)",
        &[
            &run,
            &project,
            &session,
            &parent,
            &json!({"operator_messaging": grant}),
        ],
    )
    .await?;
    let step: i64 = db
        .query_one(
            "INSERT INTO step_executions (execution_id, step_id, status)
             VALUES ($1, 'synthetic-file-step', 'running') RETURNING id::bigint",
            &[&run],
        )
        .await?
        .get(0);
    drop(db);
    let fact = verify_run_fact(&rig.pool, &run.to_string(), step, &rig.project)
        .await?
        .context("synthetic report step was not verified")?;
    Ok(ToolContext {
        caller: Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::unbound().with_run_fact(fact),
        }),
        ..rig.seat()
    })
}

#[tokio::test(flavor = "current_thread")]
async fn report_tools_require_the_invoking_steps_own_grant() -> Result<()> {
    let rig = Rig::open().await?;
    let parent = report_step(&rig, true).await?;
    let Some(ToolCaller::DaemonOwned { launcher }) = &parent.caller else {
        anyhow::bail!("fixture caller is not daemon-owned");
    };
    let parent_id = Uuid::parse_str(launcher.run_fact().context("fixture run fact")?.run_id())?;
    let nested = report_step_in(&rig, false, Some(parent_id)).await?;
    let ungranted = report_step(&rig, false).await?;
    let missing = ToolContext {
        caller: Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::unbound(),
        }),
        ..rig.seat()
    };
    let path = rig.file(
        ".gobby/reports/unsafe.md",
        b"this report must remain unsent",
    )?;
    let mark = rig.mark().await?;
    for caller in [missing, ungranted, nested] {
        let compose = rig
            .tool("compose_status_report", caller.clone(), compose_arguments())
            .await?;
        assert_eq!(compose["success"], false, "{compose}");
        let send = rig
            .tool(
                OPERATOR,
                caller,
                json!({"channel": OPERATOR_CHANNEL, "file_path": text(&path)}),
            )
            .await?;
        assert_eq!(send["success"], false, "{send}");
    }
    rig.unchanged(&mark, "report caller refused before effects")
        .await?;
    assert_eq!(
        std::fs::read_dir(path.parent().context("reports path")?)?.count(),
        1
    );
    let count: i64 = rig
        .pool
        .get()
        .await?
        .query_one("SELECT count(*) FROM status_report_runs", &[])
        .await?
        .try_get(0)?;
    assert_eq!(count, 0);
    Ok(())
}

async fn record_report(
    rig: &Rig,
    project: Uuid,
    destination: &str,
    report: &Path,
    digest: &str,
) -> Result<i64> {
    let machine = Uuid::parse_str(&rig.machine)?;
    let path = text(&report.canonicalize()?);
    let row = rig
        .pool
        .get()
        .await?
        .query_one(
            "INSERT INTO status_report_runs
             (project_id, machine_id, destination_key, mode, created_at, snapshot,
              file_path, artifact_digest)
             VALUES ($1, $2, $3, 'full', now(), '{}'::jsonb, $4, $5) RETURNING id",
            &[&project, &machine, &destination, &path, &digest],
        )
        .await?;
    Ok(row.get(0))
}

fn operator_key() -> String {
    format!(r#"["{OPERATOR_CHANNEL}", "{OPERATOR_CHAT}"]"#)
}

fn compose_arguments() -> Value {
    json!({
        "channel": OPERATOR_CHANNEL,
        "integration_branch": "main",
        "operator_timezone": "UTC",
        "load_threshold": 10000.0,
    })
}

async fn acknowledgement(rig: &Rig, run: i64) -> Result<(bool, Option<Uuid>)> {
    let row = rig
        .pool
        .get()
        .await?
        .query_one(
            "SELECT delivered_at IS NOT NULL, message_id FROM status_report_runs WHERE id = $1",
            &[&run],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

#[tokio::test(flavor = "current_thread")]
async fn compose_refuses_an_ordinary_caller_before_effects() -> Result<()> {
    let rig = Rig::open().await?;
    let fixture: Value = serde_json::from_str(PYTHON_COMPOSE)?;
    let mark = rig.mark().await?;
    let answer = rig
        .tool(
            "compose_status_report",
            rig.seat(),
            fixture["invocation"]["arguments"].clone(),
        )
        .await;
    rig.unchanged(&mark, "ordinary caller cannot compose")
        .await?;
    assert!(!rig.checkout.join(".gobby/reports").exists());
    assert_eq!(
        answer.as_ref().ok(),
        Some(&fixture["response"]),
        "{answer:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_compose_publishes_a_full_report_without_a_delivered_baseline() -> Result<()> {
    let rig = Rig::open().await?;
    let caller = report_step(&rig, true).await?;
    let project = Uuid::parse_str(&rig.project)?;
    let seat = Uuid::parse_str(&rig.seat)?;
    let machine = Uuid::parse_str(&rig.machine)?;
    let foreign = Uuid::new_v4();
    let foreign_seat = Uuid::new_v4();
    let local_run = Uuid::new_v4();
    let foreign_run = Uuid::new_v4();
    let db = rig.pool.get().await?;
    db.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'synthetic-report-other-project')",
        &[&foreign],
    )
    .await?;
    db.execute(
        "INSERT INTO sessions (id, project_id, external_id, machine_id, source, status)
         VALUES ($1, $2, 'synthetic-report-foreign-parent', $3, 'codex', 'active')",
        &[&foreign_seat, &foreign, &machine],
    )
    .await?;
    for (project, parent, run, title) in [
        (project, seat, local_run, "Synthetic local stalled task"),
        (
            foreign,
            foreign_seat,
            foreign_run,
            "Synthetic foreign stalled task",
        ),
    ] {
        let task = Uuid::new_v4();
        db.execute(
            "INSERT INTO tasks (id, project_id, seq_num, title) VALUES ($1, $2, 42, $3)",
            &[&task, &project, &title],
        )
        .await?;
        db.execute(
            "INSERT INTO agent_runs
             (id, machine_id, parent_session_id, task_id, provider, prompt, status, started_at)
             VALUES ($1, $2, $3, $4, 'codex', 'synthetic', 'running', now() - interval '1 hour')",
            &[&run, &machine, &parent, &task],
        )
        .await?;
    }
    drop(db);
    let answer = rig
        .tool("compose_status_report", caller, compose_arguments())
        .await;
    assert!(answer.is_ok(), "{answer:?}");
    let answer = answer?;
    assert_eq!(answer["mode"], "full", "{answer}");
    assert!(answer["nominal"].is_boolean());
    let path = PathBuf::from(answer["file_path"].as_str().context("published path")?);
    assert!(path.starts_with(rig.checkout.join(".gobby/reports").canonicalize()?));
    let bytes = std::fs::read(&path)?;
    assert!(!bytes.is_empty());
    let markdown = std::str::from_utf8(&bytes)?;
    let local_ref = local_run.simple().to_string();
    let foreign_ref = foreign_run.simple().to_string();
    assert!(markdown.contains(&format!(
        "{}: stalled on #42 Synthetic local stalled task",
        &local_ref[..8]
    )));
    assert!(
        !markdown.contains(&foreign_ref[..8])
            && !markdown.contains("Synthetic foreign stalled task")
    );
    let id = answer["run_id"].as_i64().context("published run id")?;
    let row = rig
        .pool
        .get()
        .await?
        .query_one(
            "SELECT destination_key, file_path, artifact_digest, snapshot
             FROM status_report_runs WHERE id = $1",
            &[&id],
        )
        .await?;
    assert_eq!(row.get::<_, String>(0), operator_key());
    assert_eq!(row.get::<_, String>(1), text(&path.canonicalize()?));
    assert_eq!(
        row.get::<_, String>(2),
        format!("{:x}", Sha256::digest(&bytes))
    );
    assert!(row.get::<_, Value>(3).is_object());
    assert_eq!(acknowledgement(&rig, id).await?, (false, None));
    assert!(rig.adapter.sent().is_empty());
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn unchanged_native_delta_matches_the_python_baseline_claim_rows() -> Result<()> {
    let rig = Rig::open().await?;
    let caller = report_step(&rig, true).await?;
    let project = Uuid::parse_str(&rig.project)?;
    let session = Uuid::parse_str(&rig.seat)?;
    let fixture: Value = serde_json::from_str(PYTHON_SNAPSHOT)?;
    let db = rig.pool.get().await?;
    for (seq, title, timestamp) in [
        (42_i32, "Café 🧪", "2026-12-01T07:08:09+00:00"),
        (
            43_i32,
            "Fractional claim",
            "2026-12-01T07:08:09.123456+00:00",
        ),
    ] {
        let task = Uuid::new_v4();
        db.execute(
            "INSERT INTO tasks (id, project_id, seq_num, title, claimed_by_session_id)
             VALUES ($1, $2, $3, $4, $5)",
            &[&task, &project, &seq, &title, &session],
        )
        .await?;
        db.execute(
            "UPDATE task_claim_intervals SET claimed_at = $2::text::timestamptz
             WHERE task_id = $1 AND released_at IS NULL",
            &[&task, &timestamp],
        )
        .await?;
    }
    // Keep the full slot thirty minutes away while exercising the default delta renderer.
    let full_minute: i32 = db
        .query_one(
            "SELECT (extract(minute FROM timezone('UTC', now()))::integer + 30) % 60",
            &[],
        )
        .await?
        .get(0);
    let policy = json!({"effects": [{
        "type": "set_variable",
        "variable": "project_policy",
        "value": {
            "full_report_minutes": format!("{full_minute:02}-{full_minute:02} UTC"),
            "delta_report_minutes": "00-59 UTC",
        },
    }]});
    db.execute(
        "INSERT INTO rule_definitions (id, project_id, name, definition_json)
         VALUES ($1, $2, 'synthetic-report-schedule', $3)",
        &[&Uuid::new_v4(), &project, &policy],
    )
    .await?;
    drop(db);

    let old_path = rig.file(".gobby/reports/old.md", b"baseline")?;
    let run = record_report(&rig, project, &operator_key(), &old_path, "old digest").await?;
    let mut baseline = fixture["snapshot"].clone();
    // The capture includes the overloaded case. This integration row uses a quiet threshold
    // independent of the host's instantaneous load.
    baseline["load"] = json!({});
    const FOREIGN_STALL: &str = "51:d227783a";
    const OWN_STALL: &str = "52:ca41d609";
    baseline["stalled"] = json!({
        (FOREIGN_STALL): r#"{"session_ref": "d227783a", "task_seq": 51, "task_title": "Foreign stall"}"#,
    });
    rig.pool
        .get()
        .await?
        .execute(
            "UPDATE status_report_runs SET snapshot = $2, delivered_at = now(), message_id = $3
             WHERE id = $1",
            &[&run, &baseline, &Uuid::new_v4()],
        )
        .await?;
    let answer = rig
        .tool("compose_status_report", caller.clone(), compose_arguments())
        .await?;
    assert_eq!(answer["mode"], "delta", "{answer}");
    let path = answer["file_path"]
        .as_str()
        .context("published delta path")?;
    let markdown = std::fs::read_to_string(path)?;
    assert!(markdown.contains("No changes since the delivered full report."));
    assert!(!markdown.contains(FOREIGN_STALL));
    assert!(!markdown.contains("Café"));
    assert!(!markdown.contains("Fractional claim"));
    let id = answer["run_id"].as_i64().context("delta run id")?;
    let snapshot: Value = rig
        .pool
        .get()
        .await?
        .query_one(
            "SELECT snapshot FROM status_report_runs WHERE id = $1",
            &[&id],
        )
        .await?
        .get(0);
    assert_eq!(snapshot["in_flight"], fixture["snapshot"]["in_flight"]);
    assert_eq!(snapshot["stalled_project_scope_v1"], json!({}));

    baseline["stalled_project_scope_v1"] = json!({});
    baseline["stalled"] = json!({
        (OWN_STALL): r#"{"session_ref": "ca41d609", "task_seq": 52, "task_title": "Own stall"}"#,
    });
    rig.pool
        .get()
        .await?
        .execute(
            "UPDATE status_report_runs SET snapshot = $2 WHERE id = $1",
            &[&run, &baseline],
        )
        .await?;
    let answer = rig
        .tool("compose_status_report", caller, compose_arguments())
        .await?;
    assert_eq!(answer["mode"], "delta", "{answer}");
    let path = answer["file_path"]
        .as_str()
        .context("published delta path")?;
    let markdown = std::fs::read_to_string(path)?;
    assert!(markdown.contains(&format!("- stalled: {OWN_STALL}")));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_compose_refuses_a_malformed_delivered_baseline() -> Result<()> {
    let rig = Rig::open().await?;
    let caller = report_step(&rig, true).await?;
    let project = Uuid::parse_str(&rig.project)?;
    let path = rig.file(".gobby/reports/baseline.md", b"previous report")?;
    let run = record_report(&rig, project, &operator_key(), &path, "old digest").await?;
    rig.pool
        .get()
        .await?
        .execute(
            "UPDATE status_report_runs SET snapshot = '{\"closed\":[]}'::jsonb,
             delivered_at = now(), message_id = $2 WHERE id = $1",
            &[&run, &Uuid::new_v4()],
        )
        .await?;
    let mark = rig.mark().await?;
    let answer = rig
        .tool("compose_status_report", caller, compose_arguments())
        .await;
    rig.unchanged(&mark, "malformed baseline refusal").await?;
    assert_eq!(
        std::fs::read_dir(path.parent().context("reports path")?)?.count(),
        1
    );
    let answer = answer?;
    assert_eq!(answer["success"], false, "{answer}");
    let runs: i64 = rig
        .pool
        .get()
        .await?
        .query_one("SELECT count(*) FROM status_report_runs", &[])
        .await?
        .get(0);
    assert_eq!(runs, 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn regular_daemon_attachment_requires_the_invoking_execution_grant() -> Result<()> {
    let rig = Rig::open().await?;
    let ungranted = report_step(&rig, false).await?;
    let granted = report_step(&rig, true).await?;
    let payload = b"regular attachment";
    let path = rig.file("regular.bin", payload)?;
    let arguments = json!({
        "channel": rig.b.name,
        "file_path": text(&path),
        "metadata": {"platform_destination": DEST_B},
    });
    let mark = rig.mark().await?;

    let denied = rig.tool(SEND, ungranted, arguments.clone()).await?;
    assert_eq!(denied["success"], false, "{denied}");
    rig.unchanged(&mark, "ungranted daemon attachment").await?;

    let admitted = rig.tool(SEND, granted, arguments).await?;
    assert_eq!(admitted["message"]["status"], "sent", "{admitted}");
    assert_eq!(
        rig.adapter.sent(),
        vec![(DEST_B.to_owned(), payload.to_vec())]
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn recorded_operator_report_sends_the_captured_bytes_and_acknowledges() -> Result<()> {
    let rig = Rig::open().await?;
    let caller = report_step(&rig, true).await?;
    let payload = b"# Synthetic report\n";
    let report = rig
        .file(".gobby/reports/report.md", payload)?
        .canonicalize()?;
    let project = Uuid::parse_str(&rig.project)?;
    let digest = format!("{:x}", Sha256::digest(payload));
    let run = record_report(&rig, project, &operator_key(), &report, &digest).await?;
    let (started, resume) = pause_after_capture(&rig);
    let call = rig.tool(
        OPERATOR,
        caller,
        json!({"channel": OPERATOR_CHANNEL, "file_path": text(&report)}),
    );
    tokio::pin!(call);
    tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(3), started.notified()) => result?,
        answer = &mut call => anyhow::bail!("send answered before the post-capture check: {answer:?}"),
    }
    let replacement = report.with_extension("replacement");
    std::fs::write(&replacement, b"these bytes were never admitted")?;
    std::fs::rename(replacement, &report)?;
    resume.notify_one();
    let answer = tokio::time::timeout(Duration::from_secs(3), call).await??;
    assert_eq!(answer["message"]["status"], "sent", "{answer}");
    let sent = Uuid::parse_str(answer["message"]["id"].as_str().context("message id")?)?;
    assert_eq!(acknowledgement(&rig, run).await?, (true, Some(sent)));
    assert_eq!(
        rig.adapter.sent(),
        vec![(OPERATOR_CHAT.to_owned(), payload.to_vec())]
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn failed_send_and_failed_acknowledgement_leave_no_delivered_baseline() -> Result<()> {
    let rig = Rig::open().await?;
    let caller = report_step(&rig, true).await?;
    let payload = b"# Undelivered report\n";
    let report = rig
        .file(".gobby/reports/failed.md", payload)?
        .canonicalize()?;
    let project = Uuid::parse_str(&rig.project)?;
    let digest = format!("{:x}", Sha256::digest(payload));
    let run = record_report(&rig, project, &operator_key(), &report, &digest).await?;
    let arguments = json!({"channel": OPERATOR_CHANNEL, "file_path": text(&report)});

    rig.adapter.refuse_next("synthetic-private-provider-detail");
    let failed = rig
        .tool(OPERATOR, caller.clone(), arguments.clone())
        .await?;
    assert_eq!(failed["message"]["status"], "failed", "{failed}");
    assert!(
        !failed
            .to_string()
            .contains("synthetic-private-provider-detail")
    );
    assert_eq!(acknowledgement(&rig, run).await?, (false, None));
    assert_eq!(rig.adapter.sent().len(), 1);

    let url = rig._database.url().to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut client = gobby_core::postgres::connect_readwrite_without_grant(&url)?;
        client.batch_execute(
            "CREATE FUNCTION reject_report_ack() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RAISE EXCEPTION 'synthetic-private-db-detail'; END;
             $$;
             CREATE TRIGGER reject_report_ack BEFORE UPDATE OF delivered_at ON status_report_runs
                 FOR EACH ROW EXECUTE FUNCTION reject_report_ack();",
        )?;
        Ok(())
    })
    .await?
    .context("install the acknowledgement fault in the isolated database")?;
    let unacknowledged = rig.tool(OPERATOR, caller, arguments).await?;
    assert_eq!(
        unacknowledged,
        json!({"success": false, "error": "Report sent but delivery acknowledgement failed"}),
    );
    assert_eq!(acknowledgement(&rig, run).await?, (false, None));
    assert_eq!(rig.adapter.sent().len(), 2);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_started_report_send_acknowledges_after_the_call_is_dropped() -> Result<()> {
    let rig = Rig::open().await?;
    let caller = report_step(&rig, true).await?;
    let payload = b"# Cancellation report\n";
    let report = rig
        .file(".gobby/reports/cancel.md", payload)?
        .canonicalize()?;
    let project = Uuid::parse_str(&rig.project)?;
    let digest = format!("{:x}", Sha256::digest(payload));
    let run = record_report(&rig, project, &operator_key(), &report, &digest).await?;
    let started = Arc::new(tokio::sync::Notify::new());
    let signal = started.clone();
    rig.adapter.during_next(move || signal.notify_one());
    {
        let send = rig.tool(
            OPERATOR,
            caller,
            json!({"channel": OPERATOR_CHANNEL, "file_path": text(&report)}),
        );
        tokio::pin!(send);
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                biased;
                () = started.notified() => Ok(()),
                answer = &mut send => anyhow::bail!("caller answered before cancellation: {answer:?}"),
            }
        })
        .await
        .context("send did not start")??;
    }
    let written = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let outcome = acknowledgement(&rig, run).await?;
            if outcome.0 {
                return Ok::<_, anyhow::Error>(outcome);
            }
        }
    })
    .await??;
    assert!(written.1.is_some());
    assert_eq!(
        rig.adapter.sent(),
        vec![(OPERATOR_CHAT.to_owned(), payload.to_vec())]
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn report_admission_rejects_unsafe_paths_and_the_generic_operator_send() -> Result<()> {
    use std::os::unix::fs::symlink;

    let rig = Rig::open().await?;
    let caller = report_step(&rig, true).await?;
    let report = rig.file(".gobby/reports/report.md", b"admitted")?;
    let outside = rig.file(".gobby/outside.md", b"outside")?;
    let oversize = rig.file(".gobby/reports/oversize", &[b'x'; CAP as usize + 1])?;
    let fifo = rig.fifo(".gobby/reports/fifo")?;
    let reports = report.parent().context("reports path")?;
    let link = reports.join("escape");
    symlink(&outside, &link)?;
    let mark = rig.mark().await?;
    for (tool, channel, path) in [
        (
            OPERATOR,
            OPERATOR_CHANNEL,
            PathBuf::from(".gobby/reports/report.md"),
        ),
        (OPERATOR, OPERATOR_CHANNEL, outside),
        (OPERATOR, OPERATOR_CHANNEL, reports.to_owned()),
        (OPERATOR, OPERATOR_CHANNEL, reports.join("../outside.md")),
        (OPERATOR, OPERATOR_CHANNEL, link),
        (OPERATOR, OPERATOR_CHANNEL, oversize),
        (OPERATOR, OPERATOR_CHANNEL, fifo),
        (OPERATOR, "unbound-channel", report.clone()),
        (SEND, OPERATOR_CHANNEL, report),
    ] {
        let answer = tokio::time::timeout(
            Duration::from_secs(2),
            rig.tool(
                tool,
                caller.clone(),
                json!({"channel": channel, "file_path": text(&path)}),
            ),
        )
        .await??;
        assert_eq!(answer["success"], false, "{tool} {path:?}: {answer}");
        rig.unchanged(&mark, "unsafe report refusal").await?;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn recorded_report_refuses_mismatched_scope_and_digest_even_under_a_checkout_alias()
-> Result<()> {
    use std::os::unix::fs::symlink;

    let rig = Rig::open().await?;
    let caller = report_step(&rig, true).await?;
    let project = Uuid::parse_str(&rig.project)?;
    let foreign = Uuid::new_v4();
    rig.pool
        .get()
        .await?
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'synthetic-foreign-report-project')",
            &[&foreign],
        )
        .await?;
    let payload = b"# Recorded report\n";
    let digest = format!("{:x}", Sha256::digest(payload));
    let wrong_digest = format!("{:x}", Sha256::digest(b"other bytes"));
    let destination = operator_key();
    let alias = rig.outside.join("checkout-alias");
    symlink(&rig.checkout, &alias)?;
    let mark = rig.mark().await?;
    for (file, run_project, run_destination, run_digest) in [
        ("project.md", foreign, destination.as_str(), digest.as_str()),
        (
            "destination.md",
            project,
            "[\"other\", \"123\"]",
            digest.as_str(),
        ),
        (
            "digest.md",
            project,
            destination.as_str(),
            wrong_digest.as_str(),
        ),
        (
            "alias.md",
            project,
            destination.as_str(),
            wrong_digest.as_str(),
        ),
        (
            "hard-link.md",
            project,
            destination.as_str(),
            wrong_digest.as_str(),
        ),
    ] {
        let relative = format!(".gobby/reports/{file}");
        let report = rig.file(&relative, payload)?;
        let run = record_report(&rig, run_project, run_destination, &report, run_digest).await?;
        let supplied = match file {
            "alias.md" => alias.join(relative),
            "hard-link.md" => {
                let second_name = report.with_extension("alternate");
                std::fs::hard_link(report, &second_name)?;
                second_name
            }
            _ => report,
        };
        let answer = rig
            .tool(
                OPERATOR,
                caller.clone(),
                json!({"channel": OPERATOR_CHANNEL, "file_path": text(&supplied)}),
            )
            .await?;
        assert_eq!(answer["success"], false, "{file}: {answer}");
        rig.unchanged(&mark, file).await?;
        let untouched: bool = rig
            .pool
            .get()
            .await?
            .query_one(
                "SELECT delivered_at IS NULL AND message_id IS NULL
                 FROM status_report_runs WHERE id = $1",
                &[&run],
            )
            .await?
            .get(0);
        assert!(untouched, "{file}");
    }
    Ok(())
}
