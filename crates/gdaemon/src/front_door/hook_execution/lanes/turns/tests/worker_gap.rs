//! A prompt submitted while no worker is published or before the seat's terminal is linked: its
//! record waits outside the hook, for a limited time, and carries the time of the submit. These
//! rows read the seat's terminal from the database, so they run on the real clock.

use gobby_core::write_fence::WriteFence;

use super::super::submit_wait;
use super::*;
use crate::lifecycle::worker_ops::WorkerOpClient;

type Current = watch::Receiver<Option<WorkerOpClient<FakeWorker>>>;

const LEASE: &str = "submitwaitfixture";
const OTHER_SESSION: &str = "99999999-2222-4333-8444-555555555555";
/// Longer than any row runs.
const NEVER: Duration = Duration::from_secs(600);
/// Longer than a waiting record needs to notice a change.
const NOTICED: Duration = Duration::from_millis(300);

/// Gives `session` a new live terminal and takes the one it had away.
fn bind_terminal(hub: &Hub, session: &str) -> Result<()> {
    let terminal = Uuid::new_v4();
    hub.sql(&format!(
        "UPDATE terminals SET session_id = NULL WHERE session_id = '{session}';
         INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id,
                                session_id, locator, locator_key, host_epoch)
             VALUES ('{terminal}', 'native', 'gobby', 'live', '{terminal}', '{MACHINE}',
                     '{PROJECT}', '{session}', '{{\"host_terminal_id\": \"submit-wait\"}}'::jsonb,
                     '{terminal}', 'submit-wait-epoch');"
    ))
}

/// A composer over `pool` whose submits wait `limit` for a worker.
fn waiting(pool: &Arc<Pool>, current: Current, limit: Duration) -> WorkerTurnComposer<FakeWorker> {
    WorkerTurnComposer::new(
        Arc::clone(pool),
        WorkerOps::new(current),
        Arc::new(|_| {}),
        Arc::new(|| None),
    )
    .waiting(Arc::new(move || limit))
}

/// The record of a submit that waited.
fn late_submit(submitted_at: &str) -> (String, Value) {
    op("composer.record_submit", &[("submitted_at", submitted_at)])
}

/// The frames `worker` has once there are `count` of them, or after 10 s, and none follow.
async fn frames(worker: &Rig, count: usize) -> Vec<(String, Value)> {
    let limit = Instant::now() + Duration::from_secs(10);
    while worker.worker.frames().len() < count && Instant::now() < limit {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(NOTICED).await;
    worker.worker.frames()
}

/// The first warnings, or none after 10 s.
async fn first_warnings(warnings: &Warnings) -> Vec<Warning> {
    let limit = Instant::now() + Duration::from_secs(10);
    loop {
        let taken = warnings.taken();
        if !taken.is_empty() || Instant::now() >= limit {
            return taken;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Time for a waiting record to read its terminal. Nothing outside the record shows that read, so
/// this is a fixed wait.
async fn terminal_read() {
    tokio::time::sleep(Duration::from_secs(1)).await;
}

/// The record of a prompt and of a `/clear` reaches the next worker once, with the time of the
/// submit, and the hook does not wait for it.
#[test]
fn a_submit_without_a_worker_is_recorded_by_the_next_one() -> Result<()> {
    for clear in [false, true] {
        let hub = Hub::new()?;
        bind_terminal(&hub, SESSION)?;
        let runtime = runtime()?;
        let worker = worker(&runtime, vec![Answer::Reply(json!(true)); 2]);
        let (attach, current) = watch::channel(None);
        let composer = waiting(&hub.pool, current, NEVER);
        let (warnings, _guard) = Warnings::capture();
        let (hook, sent) = runtime.block_on(async {
            let started = Instant::now();
            if clear {
                composer.clear_submit(binding()?, at(5)).await?;
            } else {
                composer.submitted(binding()?, at(5)).await?;
            }
            let hook = started.elapsed();
            attach.send_replace(Some(worker.ops.clone()));
            anyhow::Ok((hook, frames(&worker, 1).await))
        })?;
        assert_eq!(
            sent,
            [late_submit("2026-01-01T00:00:05+00:00")],
            "clear: {clear}"
        );
        assert!(hook < Duration::from_secs(1), "the hook waited {hook:?}");
        assert_eq!(warnings.taken(), warned(OP_FAILED, 0), "clear: {clear}");
    }
    Ok(())
}

/// At its limit the record is given up with one warning, and no later worker gets it.
#[test]
fn a_submit_no_worker_came_for_is_dropped_at_its_limit() -> Result<()> {
    let hub = Hub::new()?;
    bind_terminal(&hub, SESSION)?;
    let runtime = runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(true))]);
    let (attach, current) = watch::channel(None);
    let limit = Duration::from_secs(1);
    let composer = waiting(&hub.pool, current, limit);
    let (warnings, _guard) = Warnings::capture();
    let (waited, given_up, sent) = runtime.block_on(async {
        let started = Instant::now();
        composer.submitted(binding()?, at(5)).await?;
        let given_up = first_warnings(&warnings).await;
        let waited = started.elapsed();
        attach.send_replace(Some(worker.ops.clone()));
        anyhow::Ok((waited, given_up, frames(&worker, 0).await))
    })?;
    assert_eq!(given_up, [failed(ComposerOp::RecordSubmit, "no_worker")]);
    assert!(waited >= limit, "given up after {waited:?}");
    assert_eq!(warnings.taken(), warned(OP_FAILED, 0), "a second warning");
    assert!(sent.is_empty(), "a later worker got {sent:?}");
    Ok(())
}

/// A daemon that lost its lease while the record waited sends it to no worker.
#[test]
fn a_waiting_submit_ends_with_the_lease() -> Result<()> {
    for lost in [false, true] {
        let hub = Hub::new()?;
        bind_terminal(&hub, SESSION)?;
        hub.sql(&format!(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ('{LEASE}', 1, 'synthetic');"
        ))?;
        let fence = WriteFence::new(LEASE, 1);
        let settings = PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-submit-wait-test".into(),
            acquire_timeout: Duration::from_secs(5),
        };
        let pool = Pool::build(hub.database.url(), settings)?.with_fence(fence.clone());
        let runtime = runtime()?;
        let worker = worker(&runtime, vec![Answer::Reply(json!(true))]);
        let (attach, current) = watch::channel(None);
        let composer = waiting(&Arc::new(pool), current, NEVER);
        let sent = runtime.block_on(async {
            composer.submitted(binding()?, at(5)).await?;
            if lost {
                fence.mark_lost();
            }
            attach.send_replace(Some(worker.ops.clone()));
            anyhow::Ok(frames(&worker, usize::from(!lost)).await)
        })?;
        assert_eq!(sent.len(), usize::from(!lost), "lost: {lost}, {sent:?}");
    }
    Ok(())
}

/// The record belongs to the terminal the prompt was typed into. A session that changed its
/// terminal, or lost it, meanwhile gets none.
#[test]
fn a_waiting_submit_is_dropped_once_its_terminal_changed() -> Result<()> {
    for (case, count) in [("kept", 1), ("replaced", 0), ("exited", 0)] {
        let hub = Hub::new()?;
        bind_terminal(&hub, SESSION)?;
        let runtime = runtime()?;
        let worker = worker(&runtime, vec![Answer::Reply(json!(true))]);
        let (attach, current) = watch::channel(None);
        let composer = waiting(&hub.pool, current, NEVER);
        runtime.block_on(async {
            composer.submitted(binding()?, at(5)).await?;
            terminal_read().await;
            anyhow::Ok(())
        })?;
        match case {
            "replaced" => bind_terminal(&hub, SESSION)?,
            "exited" => hub.sql("UPDATE terminals SET state = 'exited';")?,
            _ => {}
        }
        attach.send_replace(Some(worker.ops.clone()));
        let sent = runtime.block_on(frames(&worker, count));
        assert_eq!(sent.len(), count, "{case}: {sent:?}");
    }
    Ok(())
}

/// The first prompt of a new seat can come before its terminal is linked. The worker answers that
/// record false, and it is sent once more after the link, now with the time of the submit, so that
/// the ledger settles nothing typed after it.
#[test]
fn a_submit_answered_false_is_sent_again_once_its_terminal_is_linked() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let answers = vec![Answer::Reply(json!(false)), Answer::Reply(json!(true))];
    let worker = worker(&runtime, answers);
    let (_attach, current) = watch::channel(Some(worker.ops.clone()));
    let composer = waiting(&hub.pool, current, NEVER);
    let (warnings, _guard) = Warnings::capture();
    let before = runtime.block_on(async {
        composer.submitted(binding()?, at(5)).await?;
        terminal_read().await;
        anyhow::Ok(worker.worker.frames())
    })?;
    assert_eq!(before, [op("composer.record_submit", &[])]);
    bind_terminal(&hub, SESSION)?;
    let sent = runtime.block_on(frames(&worker, 2));
    assert_eq!(
        sent,
        [
            op("composer.record_submit", &[]),
            late_submit("2026-01-01T00:00:05+00:00"),
        ]
    );
    assert_eq!(
        warnings.taken(),
        [failed(ComposerOp::RecordSubmit, "no_terminal")]
    );
    Ok(())
}

/// A submit that no worker served and whose terminal is linked later waits for both.
#[test]
fn a_waiting_submit_is_recorded_once_its_terminal_is_linked() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(true))]);
    let (attach, current) = watch::channel(None);
    let composer = waiting(&hub.pool, current, NEVER);
    let before = runtime.block_on(async {
        composer.submitted(binding()?, at(5)).await?;
        attach.send_replace(Some(worker.ops.clone()));
        terminal_read().await;
        anyhow::Ok(worker.worker.frames())
    })?;
    assert!(before.is_empty(), "sent before the link: {before:?}");
    bind_terminal(&hub, SESSION)?;
    let sent = runtime.block_on(frames(&worker, 1));
    assert_eq!(sent, [late_submit("2026-01-01T00:00:05+00:00")]);
    Ok(())
}

/// A terminal that is linked only after the limit gets no record, and one warning names the
/// missing terminal, whether or not a worker served at the submit.
#[test]
fn a_submit_whose_terminal_was_not_linked_in_time_is_dropped() -> Result<()> {
    for served in [true, false] {
        let hub = Hub::new()?;
        let runtime = runtime()?;
        let worker = worker(&runtime, vec![Answer::Reply(json!(false)); 2]);
        let (attach, current) = watch::channel(served.then(|| worker.ops.clone()));
        let limit = Duration::from_secs(1);
        let composer = waiting(&hub.pool, current, limit);
        let (warnings, _guard) = Warnings::capture();
        runtime.block_on(async {
            composer.submitted(binding()?, at(5)).await?;
            attach.send_replace(Some(worker.ops.clone()));
            tokio::time::sleep(limit * 3).await;
            anyhow::Ok(())
        })?;
        bind_terminal(&hub, SESSION)?;
        let sent = runtime.block_on(async {
            terminal_read().await;
            frames(&worker, 0).await
        });
        assert_eq!(
            sent.len(),
            usize::from(served),
            "served: {served}, {sent:?}"
        );
        assert_eq!(
            warnings.taken(),
            [failed(ComposerOp::RecordSubmit, "no_terminal")],
            "served: {served}"
        );
    }
    Ok(())
}

/// A false answer for a linked terminal keeps its own reason. The link may be newer than the
/// answer, so the record is sent once more, and a second false answer ends it.
#[test]
fn a_submit_answered_false_for_a_linked_terminal_is_sent_once_more() -> Result<()> {
    let hub = Hub::new()?;
    bind_terminal(&hub, SESSION)?;
    let runtime = runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(false)); 3]);
    let (_attach, current) = watch::channel(Some(worker.ops.clone()));
    let composer = waiting(&hub.pool, current, NEVER);
    let (warnings, _guard) = Warnings::capture();
    let sent = runtime.block_on(async {
        composer.submitted(binding()?, at(5)).await?;
        frames(&worker, 2).await;
        terminal_read().await;
        anyhow::Ok(worker.worker.frames())
    })?;
    assert_eq!(
        sent,
        [
            op("composer.record_submit", &[]),
            late_submit("2026-01-01T00:00:05+00:00"),
        ]
    );
    assert_eq!(
        warnings.taken(),
        vec![failed(ComposerOp::RecordSubmit, "answered_false"); 2]
    );
    Ok(())
}

/// One record waits per session, the newest by its hook's time: it settles everything an older one
/// would have, and an older one that arrives after it changes nothing.
#[test]
fn the_newest_waiting_submit_replaces_its_sessions_older_one() -> Result<()> {
    let hub = Hub::new()?;
    hub.sql(&format!(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ('{OTHER_SESSION}', 'claude-external-2', '{MACHINE}', 'claude', '{PROJECT}',
                     'idle');"
    ))?;
    bind_terminal(&hub, SESSION)?;
    bind_terminal(&hub, OTHER_SESSION)?;
    let runtime = runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(true)); 3]);
    let (attach, current) = watch::channel(None);
    let composer = waiting(&hub.pool, current, NEVER);
    let sent = runtime.block_on(async {
        let other = WakeBinding {
            session: Uuid::parse_str(OTHER_SESSION)?,
            external_id: "claude-external-2",
            ..binding()?
        };
        composer.submitted(binding()?, at(5)).await?;
        composer.submitted(other, at(6)).await?;
        composer.submitted(binding()?, at(7)).await?;
        composer.submitted(binding()?, at(4)).await?;
        attach.send_replace(Some(worker.ops.clone()));
        anyhow::Ok(frames(&worker, 2).await)
    })?;
    let mut records: Vec<_> = sent
        .iter()
        .map(|(_, params)| (params["session_id"].clone(), params["submitted_at"].clone()))
        .collect();
    records.sort_by_key(|(session, _)| session.to_string());
    assert_eq!(
        records,
        [
            (json!(SESSION), json!("2026-01-01T00:00:07+00:00")),
            (json!(OTHER_SESSION), json!("2026-01-01T00:00:06+00:00")),
        ]
    );
    Ok(())
}

/// A hook dated in the future would settle a draft typed after the submit, so its record is dated
/// no later than its arrival.
#[test]
fn a_waiting_submit_is_dated_no_later_than_its_arrival() -> Result<()> {
    let hub = Hub::new()?;
    bind_terminal(&hub, SESSION)?;
    let runtime = runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(true))]);
    let (attach, current) = watch::channel(None);
    let composer = waiting(&hub.pool, current, NEVER);
    let (before, after, sent) = runtime.block_on(async {
        let before = Utc::now();
        composer
            .submitted(binding()?, before + chrono::TimeDelta::hours(1))
            .await?;
        let after = Utc::now();
        attach.send_replace(Some(worker.ops.clone()));
        anyhow::Ok((before, after, frames(&worker, 1).await))
    })?;
    assert_eq!(sent.len(), 1, "{sent:?}");
    let submitted_at = sent[0].1["submitted_at"].as_str().unwrap_or_default();
    let submitted_at = DateTime::parse_from_rfc3339(submitted_at)?.with_timezone(&Utc);
    assert!(
        (before..=after).contains(&submitted_at),
        "{submitted_at} is outside {before} to {after}"
    );
    Ok(())
}

/// The limit is read live. A missing value or one out of range means the default.
#[test]
fn the_submit_limit_follows_the_live_config() {
    let epoch = |revision, value: Option<Value>| ConfigEpoch {
        revision,
        active_values: Arc::new(
            value
                .map(|value| ("hooks.composer_submit_wait_seconds".to_owned(), value))
                .into_iter()
                .collect(),
        ),
    };
    let (publish, config) = watch::channel(epoch(0, None));
    let limit = submit_wait(config);
    let default = Duration::from_secs(120);
    for (revision, value, expected) in [
        (1, None, default),
        (2, Some(json!(7.5)), Duration::from_millis(7500)),
        (3, Some(json!(0)), default),
        (4, Some(json!(-1)), default),
        (5, Some(json!("soon")), default),
        (6, Some(json!(1e300)), default),
        (7, Some(json!(30)), Duration::from_secs(30)),
    ] {
        let case = format!("{value:?}");
        publish.send_replace(epoch(revision, value));
        assert_eq!(limit(), expected, "{case}");
    }
}
