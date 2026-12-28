//! An attached worker that stops answering costs a tool call one 5 s limit, once for each frame
//! that holds its link. Rows run on a paused clock. Where the hub does not matter the reducer has
//! no database: its half fails at once, and the composer half still runs.

use gobby_terminals::composer_ledger::{
    ComposerLedger, ComposerRead, Edit, EditSummary, HostEvent, InputEffect, WaitOutcome,
};

use super::*;

/// The longest a call that waits for nothing may take.
const AT_ONCE: Duration = Duration::from_millis(100);

fn assert_at_once(waited: Duration, case: &str) {
    assert!(waited < AT_ONCE, "{case} waited {waited:?}");
}

fn assert_one_limit(waited: Duration, case: &str) {
    let limit = Duration::from_millis(4900)..=Duration::from_millis(5100);
    assert!(limit.contains(&waited), "{case} waited {waited:?}");
}

/// The composer over a pool whose every checkout fails at once, so no row waits on a database.
fn unreduced_over(
    current: watch::Receiver<Option<crate::lifecycle::worker_ops::WorkerOpClient<FakeWorker>>>,
) -> Result<WorkerTurnComposer<FakeWorker>> {
    let pool = Pool::build(
        "postgresql://gobby_test:gobby_test@127.0.0.1:1/none",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-turn-composer-test".into(),
            acquire_timeout: Duration::ZERO,
        },
    )?;
    Ok(WorkerTurnComposer::new(
        Arc::new(pool),
        WorkerOps::new(current),
        Arc::new(|_| {}),
        Arc::new(|| None),
    ))
}

fn unreduced(worker: &Rig) -> Result<WorkerTurnComposer<FakeWorker>> {
    unreduced_over(watch::channel(Some(worker.ops.clone())).1)
}

fn other_seat() -> Result<WakeBinding<'static>> {
    Ok(WakeBinding {
        session: Uuid::parse_str("99999999-2222-4333-8444-555555555555")?,
        ..binding()?
    })
}

async fn timed(call: BoxFut<'_, Result<()>>) -> Result<Duration> {
    let started = Instant::now();
    call.await?;
    Ok(started.elapsed())
}

/// How long one tool event's resume takes on `seat`.
async fn resume(
    composer: &WorkerTurnComposer<FakeWorker>,
    seat: WakeBinding<'_>,
) -> Result<Duration> {
    timed(composer.resume(seat, evidence("prompt-1", 10), None)).await
}

/// Holds the link with another caller's frame until the fake's held answer is released.
async fn hold_link(worker: &Rig) {
    let ops = worker.ops.clone();
    tokio::spawn(async move {
        let far = Instant::now() + Duration::from_secs(100);
        let _ = ops.invoke("probe.op", json!({}), far).await;
    });
    tokio::time::sleep(Duration::from_millis(1)).await;
}

/// Releases the held answer and lets the driver finish with its frame.
async fn answer(worker: &Rig) {
    worker.worker.release();
    tokio::time::sleep(Duration::from_millis(1)).await;
}

/// `holding` answers the first frame when released; every later frame is answered true.
fn held_then_true(holding: Value) -> Vec<Answer> {
    let mut answers = vec![Answer::Held(holding)];
    answers.extend(vec![Answer::Reply(json!(true)); 4]);
    answers
}

/// Resumes a turn that adopts a queued prompt, so it owes a queued submit and a close. The clock
/// pauses when the first frame is written, after the reducer's half. Returns the time from then
/// and the ops written. With `answered_after`, the held first answer is released that much later.
fn adopting_resume(
    answers: Vec<Answer>,
    answered_after: Option<Duration>,
) -> Result<(Duration, Vec<String>)> {
    let hub = Hub::new()?;
    let runtime = runtime()?;
    let worker = worker(&runtime, answers);
    let composer = composer(&hub, &worker);
    runtime.block_on(composer.begin(binding()?, evidence("prompt-1", 0)))?;
    hub.queued_prompt("prompt-2", 5)?;
    let waited = runtime.block_on(async {
        let resuming = async {
            composer
                .resume(binding()?, evidence("prompt-2", 10), None)
                .await?;
            anyhow::Ok(Instant::now())
        };
        let pausing = async {
            while worker.worker.ops().is_empty() {
                tokio::task::yield_now().await;
            }
            tokio::time::pause();
            let written = Instant::now();
            if let Some(after) = answered_after {
                tokio::time::sleep(after).await;
                worker.worker.release();
            }
            written
        };
        let (ended, written) = tokio::join!(resuming, pausing);
        anyhow::Ok(ended?.duration_since(written))
    })?;
    Ok((waited, worker.worker.ops()))
}

/// The queued submit and the close of one resume share one 5 s limit, however the first one ends.
#[test]
fn a_resume_with_a_hung_queued_submit_takes_one_limit() -> Result<()> {
    let (waited, ops) = adopting_resume(vec![Answer::Wedged], None)?;
    assert_eq!(ops, ["composer.record_queued_submit"]);
    assert_one_limit(waited, "the resume");
    Ok(())
}

#[test]
fn a_resume_with_a_slow_queued_submit_takes_one_limit() -> Result<()> {
    let answers = vec![Answer::Held(json!(true)), Answer::Wedged];
    let (waited, ops) = adopting_resume(answers, Some(Duration::from_secs(3)))?;
    assert_eq!(
        ops,
        ["composer.record_queued_submit", "composer.close_wait"]
    );
    assert_one_limit(waited, "the resume");
    Ok(())
}

#[test]
fn a_resume_after_a_miss_returns_at_once() -> Result<()> {
    let runtime = paused_runtime()?;
    let worker = worker(&runtime, vec![Answer::Wedged]);
    let composer = unreduced(&worker)?;
    runtime.block_on(async {
        assert_one_limit(resume(&composer, binding()?).await?, "the first resume");
        assert_at_once(resume(&composer, binding()?).await?, "the second resume");
        anyhow::Ok(())
    })?;
    assert_eq!(worker.worker.ops(), ["composer.close_wait"]);
    Ok(())
}

/// The link carries one frame at a time, so another caller's hung frame holds up every seat.
#[test]
fn a_miss_behind_another_callers_frame_spares_every_seat() -> Result<()> {
    let runtime = paused_runtime()?;
    let worker = worker(&runtime, vec![Answer::Wedged]);
    let composer = unreduced(&worker)?;
    runtime.block_on(async {
        hold_link(&worker).await;
        assert_one_limit(resume(&composer, binding()?).await?, "the first seat");
        assert_at_once(resume(&composer, other_seat()?).await?, "the second seat");
        anyhow::Ok(())
    })?;
    assert_eq!(worker.worker.ops(), ["probe.op"]);
    Ok(())
}

/// The worker's late answer ends the skipping. A skipped close was not recorded as answered, so
/// the next resume sends it, and only the one after that owes nothing.
#[test]
fn a_late_answer_lets_the_next_resume_send_its_close() -> Result<()> {
    let runtime = paused_runtime()?;
    let worker = worker(&runtime, held_then_true(json!(true)));
    let composer = unreduced(&worker)?;
    let written = runtime.block_on(async {
        resume(&composer, binding()?).await?;
        assert_at_once(resume(&composer, binding()?).await?, "the skipped resume");
        let mut written = vec![worker.worker.ops().len()];
        answer(&worker).await;
        for _ in 0..2 {
            resume(&composer, binding()?).await?;
            written.push(worker.worker.ops().len());
        }
        anyhow::Ok(written)
    })?;
    assert_eq!(written, [1, 2, 2], "frames after each resume");
    Ok(())
}

#[test]
fn a_replaced_worker_is_sent_the_close_at_once() -> Result<()> {
    let runtime = paused_runtime()?;
    let hung = worker(&runtime, vec![Answer::Wedged]);
    let fresh = {
        let _entered = runtime.enter();
        rig_at(8, vec![Answer::Reply(json!(true)); 2])
    };
    let (attached, current) = watch::channel(Some(hung.ops.clone()));
    let composer = unreduced_over(current)?;
    runtime.block_on(async {
        resume(&composer, binding()?).await?;
        assert_at_once(resume(&composer, binding()?).await?, "the skipped resume");
        attached.send_replace(Some(fresh.ops.clone()));
        assert_at_once(resume(&composer, binding()?).await?, "the new worker");
        anyhow::Ok(())
    })?;
    assert_eq!(hung.worker.ops(), ["composer.close_wait"]);
    assert_eq!(fresh.worker.ops(), ["composer.close_wait"]);
    Ok(())
}

/// A caller that goes away leaves its written frame on the link, which stays held until the
/// worker answers that frame.
#[test]
fn a_dropped_callers_frame_still_holds_the_link() -> Result<()> {
    let runtime = paused_runtime()?;
    let worker = worker(&runtime, held_then_true(json!(true)));
    let composer = unreduced(&worker)?;
    runtime.block_on(async {
        let submit = composer.submitted(other_seat()?, at(5));
        let dropped = tokio::time::timeout(Duration::from_secs(1), submit).await;
        assert!(dropped.is_err(), "the caller gave up on a written frame");
        assert_one_limit(resume(&composer, binding()?).await?, "the first resume");
        assert_at_once(resume(&composer, binding()?).await?, "the second resume");
        answer(&worker).await;
        resume(&composer, binding()?).await?;
        anyhow::Ok(())
    })?;
    assert_eq!(
        worker.worker.ops(),
        ["composer.record_submit", "composer.close_wait"]
    );
    Ok(())
}

/// A skipped open opened nothing, so the next close finds no wait and that answer is recorded.
#[test]
fn a_skipped_open_leaves_one_close_to_send() -> Result<()> {
    let runtime = paused_runtime()?;
    let mut answers = vec![Answer::Held(Value::Null)];
    answers.extend(vec![Answer::Reply(json!(false)); 3]);
    let worker = worker(&runtime, answers);
    let composer = unreduced(&worker)?;
    runtime.block_on(async {
        hold_link(&worker).await;
        resume(&composer, other_seat()?).await?;
        assert_at_once(timed(composer.open_wait(binding()?)).await?, "the open");
        answer(&worker).await;
        for _ in 0..2 {
            resume(&composer, binding()?).await?;
        }
        anyhow::Ok(())
    })?;
    assert_eq!(worker.worker.ops(), ["probe.op", "composer.close_wait"]);
    Ok(())
}

/// An open the worker applies late is closed by the first resume after it, though a resume in
/// between skipped its close.
#[test]
fn a_late_open_is_closed_after_a_skipped_close() -> Result<()> {
    let runtime = paused_runtime()?;
    let worker = worker(&runtime, held_then_true(json!(true)));
    let composer = unreduced(&worker)?;
    runtime.block_on(async {
        assert_one_limit(timed(composer.open_wait(binding()?)).await?, "the open");
        assert_at_once(resume(&composer, binding()?).await?, "the skipped resume");
        answer(&worker).await;
        resume(&composer, binding()?).await?;
        anyhow::Ok(())
    })?;
    assert_eq!(
        worker.worker.ops(),
        ["composer.open_wait", "composer.close_wait"]
    );
    Ok(())
}

/// An approval before a tool skips its open at once, and the hub still holds the wait, which is
/// what keeps a wake out of the dialog.
#[test]
fn an_approval_behind_a_hung_frame_still_enters_the_hubs_wait() -> Result<()> {
    let hub = Hub::new()?;
    let runtime = paused_runtime()?;
    let worker = worker(&runtime, vec![Answer::Wedged]);
    let composer = composer(&hub, &worker);
    let waited = runtime.block_on(async {
        composer.submitted(binding()?, at(5)).await?;
        // The reducer's half needs a real database, and so a real clock.
        tokio::time::resume();
        composer.begin(binding()?, evidence("prompt-1", 0)).await?;
        let entering = composer.enter(
            binding()?,
            WaitKind::Approval,
            "wait-1",
            evidence("prompt-1", 1),
        );
        timed(entering).await
    })?;
    assert_eq!(hub.status()?.as_deref(), Some("awaiting_approval"));
    assert_eq!(worker.worker.ops(), ["composer.record_submit"]);
    assert!(
        waited < Duration::from_secs(4),
        "the approval waited {waited:?} for the worker"
    );
    Ok(())
}

/// Nothing repeats a prompt's submit, a turn's last close or a provider-limit hold, so each still
/// gets its own 5 s for the link to free up.
#[test]
fn an_op_nothing_repeats_still_waits_its_limit() -> Result<()> {
    type Call = for<'a> fn(&'a WorkerTurnComposer<FakeWorker>) -> Result<BoxFut<'a, Result<()>>>;
    let calls: [(&str, Call); 5] = [
        ("submit", |composer| {
            Ok(composer.submitted(binding()?, at(5)))
        }),
        ("end", |composer| {
            Ok(composer.end(
                binding()?,
                TurnDisposition::Completed,
                evidence("prompt-1", 12),
            ))
        }),
        ("resolve", |composer| {
            Ok(composer.resolve(
                binding()?,
                "wait-1",
                WaitResolution::Abandoned,
                evidence("prompt-1", 12),
            ))
        }),
        ("close", |composer| {
            Ok(composer.close_wait(binding()?, WaitResolution::Abandoned))
        }),
        ("hold", |composer| {
            Ok(composer.hold(binding()?, BlockReason::ProviderLimit))
        }),
    ];
    for (case, call) in calls {
        let runtime = paused_runtime()?;
        let worker = worker(&runtime, vec![Answer::Wedged]);
        let composer = unreduced(&worker)?;
        let waited = runtime.block_on(async {
            resume(&composer, binding()?).await?;
            timed(call(&composer)?).await
        })?;
        assert_one_limit(waited, case);
        assert_eq!(worker.worker.ops(), ["composer.close_wait"], "{case}");
    }
    Ok(())
}

/// Skipping sends nothing, so it neither hurries nor delays the hung worker's replacement.
#[test]
fn a_hung_worker_is_still_retired_at_60_s() -> Result<()> {
    let runtime = paused_runtime()?;
    let mut worker = worker(&runtime, vec![Answer::Wedged]);
    let composer = unreduced(&worker)?;
    let retired = runtime.block_on(async {
        let written = Instant::now();
        for _ in 0..3 {
            resume(&composer, binding()?).await?;
        }
        assert!(worker.retires.recv().await.is_some(), "the worker retires");
        anyhow::Ok(written.elapsed())
    })?;
    assert_eq!(retired.as_secs(), 60);
    Ok(())
}

const TERMINAL: &str = "terminal-1";

/// One seat's composer ledger, with a dialog wait opened on an empty composer. The native ledger
/// mirrors the worker's.
struct Seat {
    ledger: ComposerLedger,
    events: u64,
}

impl Seat {
    fn in_a_dialog() -> Self {
        let mut ledger = ComposerLedger::default();
        ledger.record_spawn(TERMINAL, "epoch-1");
        ledger.open_wait(TERMINAL);
        Self { ledger, events: 0 }
    }

    /// A person types one character.
    fn typed(mut self) -> Self {
        self.events += 1;
        self.ledger.observe_host_event(
            "epoch-1",
            self.events,
            HostEvent::Input {
                terminal_id: TERMINAL,
                effect: InputEffect::Edit,
                interrupt: false,
                submit: Some(false),
                edits: EditSummary::Known(&[Edit::Insert(1)]),
            },
            None,
            1.0,
        );
        self
    }

    /// The worker applies the opens and closes it was sent.
    fn applied(mut self, frames: &[(String, Value)]) -> Self {
        for (op, params) in frames {
            match (op.as_str(), params["outcome"].as_str()) {
                ("composer.open_wait", _) => self.ledger.open_wait(TERMINAL),
                (_, Some("resumed")) => self.ledger.close_wait(TERMINAL, WaitOutcome::Resumed),
                (_, Some("ambiguous")) => self.ledger.close_wait(TERMINAL, WaitOutcome::Ambiguous),
                _ => panic!("the row sends only opens, resumed and ambiguous closes: {op}"),
            }
        }
        self
    }

    fn reads_a_draft(&self) -> bool {
        matches!(self.ledger.read(TERMINAL), ComposerRead::Draft { .. })
    }
}

/// The frames after the one that held the link.
fn after_hold(worker: &Rig) -> Vec<(String, Value)> {
    worker.worker.frames().into_iter().skip(1).collect()
}

/// A person may have typed while a missed close left the wait open, so the next close says
/// "ambiguous" and the ledger keeps that text. The one after it is an ordinary close again.
#[test]
fn a_close_after_a_missed_one_keeps_a_draft() -> Result<()> {
    let runtime = paused_runtime()?;
    let worker = worker(&runtime, held_then_true(Value::Null));
    let composer = unreduced(&worker)?;
    runtime.block_on(async {
        hold_link(&worker).await;
        resume(&composer, binding()?).await?;
        answer(&worker).await;
        resume(&composer, binding()?).await?;
        composer
            .close_wait(binding()?, WaitResolution::Resumed)
            .await
    })?;
    let closes = after_hold(&worker);
    assert_eq!(closes, [close("ambiguous"), close("resumed")]);
    assert!(Seat::in_a_dialog().typed().applied(&closes).reads_a_draft());
    Ok(())
}

/// The same after a skipped close, and for a close sent by the turn's end.
#[test]
fn a_close_after_a_skipped_one_keeps_a_draft() -> Result<()> {
    let runtime = paused_runtime()?;
    let worker = worker(&runtime, held_then_true(Value::Null));
    let composer = unreduced(&worker)?;
    let skipped = runtime.block_on(async {
        hold_link(&worker).await;
        resume(&composer, other_seat()?).await?;
        let skipped = resume(&composer, binding()?).await?;
        answer(&worker).await;
        composer
            .end(
                binding()?,
                TurnDisposition::Completed,
                evidence("prompt-1", 12),
            )
            .await?;
        anyhow::Ok(skipped)
    })?;
    let closes = after_hold(&worker);
    assert_eq!(closes, [close("ambiguous")]);
    assert!(Seat::in_a_dialog().typed().applied(&closes).reads_a_draft());
    assert_at_once(skipped, "the skipped resume");
    Ok(())
}

/// With no close missed, what was typed into the wait was the dialog's answer.
#[test]
fn a_close_with_none_missed_still_says_resumed() -> Result<()> {
    let runtime = paused_runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(true)); 2]);
    let composer = unreduced(&worker)?;
    runtime.block_on(async {
        composer.open_wait(binding()?).await?;
        resume(&composer, binding()?).await
    })?;
    let closes = after_hold(&worker);
    assert_eq!(closes, [close("resumed")]);
    assert!(!Seat::in_a_dialog().typed().applied(&closes).reads_a_draft());
    Ok(())
}

/// A close no worker was there to take is owed too: the ledger keeps its open waits on disk.
#[test]
fn a_close_after_one_with_no_worker_says_ambiguous() -> Result<()> {
    let runtime = paused_runtime()?;
    let worker = worker(&runtime, vec![Answer::Reply(json!(true))]);
    let (attached, current) = watch::channel(None);
    let composer = unreduced_over(current)?;
    runtime.block_on(async {
        assert_at_once(resume(&composer, binding()?).await?, "no worker");
        attached.send_replace(Some(worker.ops.clone()));
        resume(&composer, binding()?).await
    })?;
    assert_eq!(worker.worker.frames(), [close("ambiguous")]);
    Ok(())
}

/// A new dialog resets the old wait, so an owed close goes first. Text typed before the new
/// dialog stays a draft, and with none, the dialog's own answer does not become one.
#[test]
fn a_new_dialog_sends_the_owed_close_first() -> Result<()> {
    let runtime = paused_runtime()?;
    let worker = worker(&runtime, held_then_true(Value::Null));
    let composer = unreduced(&worker)?;
    runtime.block_on(async {
        hold_link(&worker).await;
        resume(&composer, binding()?).await?;
        answer(&worker).await;
        composer.open_wait(binding()?).await?;
        resume(&composer, binding()?).await
    })?;
    let frames = after_hold(&worker);
    let open = op("composer.open_wait", &[]);
    assert_eq!(frames, [close("ambiguous"), open, close("resumed")]);
    let (opened, closed) = frames.split_at(2);
    let drafted = Seat::in_a_dialog().typed().applied(opened);
    assert!(drafted.typed().applied(closed).reads_a_draft());
    let untouched = Seat::in_a_dialog().applied(opened);
    assert!(!untouched.typed().applied(closed).reads_a_draft());
    Ok(())
}

/// An owed close that goes unanswered takes the open's whole limit. The open is not sent, and the
/// close is still owed.
#[test]
fn an_unanswered_owed_close_drops_the_open() -> Result<()> {
    let runtime = paused_runtime()?;
    let mut answers = vec![Answer::Held(Value::Null), Answer::Held(json!(true))];
    answers.extend(vec![Answer::Reply(json!(true)); 2]);
    let worker = worker(&runtime, answers);
    let composer = unreduced(&worker)?;
    let opening = runtime.block_on(async {
        hold_link(&worker).await;
        resume(&composer, binding()?).await?;
        answer(&worker).await;
        let opening = timed(composer.open_wait(binding()?)).await?;
        answer(&worker).await;
        resume(&composer, binding()?).await?;
        anyhow::Ok(opening)
    })?;
    assert_eq!(
        after_hold(&worker),
        [close("ambiguous"), close("ambiguous")]
    );
    assert_one_limit(opening, "the open");
    Ok(())
}

/// A submit closes the wait in the ledger itself, so it settles an owed close.
#[test]
fn an_answered_submit_settles_an_owed_close() -> Result<()> {
    let runtime = paused_runtime()?;
    let worker = worker(&runtime, held_then_true(Value::Null));
    let composer = unreduced(&worker)?;
    runtime.block_on(async {
        hold_link(&worker).await;
        resume(&composer, binding()?).await?;
        answer(&worker).await;
        composer.submitted(binding()?, at(5)).await?;
        resume(&composer, binding()?).await
    })?;
    assert_eq!(
        after_hold(&worker),
        [op("composer.record_submit", &[]), close("resumed")]
    );
    Ok(())
}

/// A full queue refuses a close at once, which says nothing about the frame on the link. The next
/// open is not skipped: it waits for room, and sends the owed close first.
#[test]
fn a_close_refused_by_a_full_queue_skips_nothing() -> Result<()> {
    let runtime = paused_runtime()?;
    let mut answers = held_then_true(Value::Null);
    answers.extend(vec![Answer::Reply(json!(true)); 2]);
    let worker = worker(&runtime, answers);
    let composer = unreduced(&worker)?;
    runtime.block_on(async {
        fill_link(&worker).await;
        assert_at_once(resume(&composer, binding()?).await?, "the refused close");
        let (opened, ()) = tokio::join!(composer.open_wait(binding()?), answer(&worker));
        opened
    })?;
    let frames = worker.worker.frames().split_off(PROBES);
    assert_eq!(frames, [close("ambiguous"), op("composer.open_wait", &[])]);
    Ok(())
}

/// Only an answered close or submit settles an owed close. A false submit may have left the wait
/// open, a close the worker failed closed nothing, and an unknown end sends no close at all.
#[test]
fn a_close_stays_owed_until_one_is_answered() -> Result<()> {
    type Call = for<'a> fn(&'a WorkerTurnComposer<FakeWorker>) -> Result<BoxFut<'a, Result<()>>>;
    type Case = (&'static str, Call, Vec<Answer>, Vec<(String, Value)>);
    let failed = || Answer::Error("op_failed", "composer terminal lookup failed");
    let submit = op("composer.record_submit", &[]);
    let cases: [Case; 3] = [
        (
            "a false submit",
            |composer| Ok(composer.submitted(binding()?, at(5))),
            vec![Answer::Reply(json!(false))],
            vec![submit],
        ),
        (
            "a failed close before an open",
            |composer| Ok(composer.open_wait(binding()?)),
            vec![failed()],
            vec![close("ambiguous")],
        ),
        (
            "an unknown end",
            |composer| {
                Ok(composer.end(
                    binding()?,
                    TurnDisposition::Unknown,
                    evidence("prompt-1", 12),
                ))
            },
            vec![],
            vec![],
        ),
    ];
    for (case, call, answers, mut sent) in cases {
        let runtime = paused_runtime()?;
        let mut all = vec![failed()];
        all.extend(answers);
        all.push(Answer::Reply(json!(true)));
        let worker = worker(&runtime, all);
        let composer = unreduced(&worker)?;
        runtime.block_on(async {
            resume(&composer, binding()?).await?;
            call(&composer)?.await?;
            resume(&composer, binding()?).await
        })?;
        sent.push(close("ambiguous"));
        assert_eq!(after_hold(&worker), sent, "{case}");
    }
    Ok(())
}

/// A hook dropped while its close waits got no answer either.
#[test]
fn a_close_whose_hook_is_dropped_stays_owed() -> Result<()> {
    let runtime = paused_runtime()?;
    let worker = worker(&runtime, held_then_true(Value::Null));
    let composer = unreduced(&worker)?;
    runtime.block_on(async {
        hold_link(&worker).await;
        let closing = resume(&composer, binding()?);
        let dropped = tokio::time::timeout(Duration::from_secs(1), closing).await;
        assert!(dropped.is_err(), "the hook gave up on a queued close");
        answer(&worker).await;
        resume(&composer, binding()?).await
    })?;
    assert_eq!(after_hold(&worker), [close("ambiguous")]);
    Ok(())
}
