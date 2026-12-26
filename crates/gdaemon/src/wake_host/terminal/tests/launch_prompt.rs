use std::io::Write;
use std::path::Path;

use gobby_terminals::write_api::Fence;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};

use super::super::{LaunchPromptOutcome, submit_launch_prompt};
use super::*;
use crate::hook_handlers::test_support::event;
use crate::hub_launch::composition::LaunchIdentity;

const MULTILINE: &str = "first synthetic line\nsecond synthetic line";
const DRAFT_CHECK_LIMIT: Duration = Duration::from_secs(2);

async fn target(rig: &Rig, number: u128) -> Result<LaunchIdentity> {
    let (session, terminal) = rig.seat(number).await?;
    claude(rig, session).await?;
    Ok(LaunchIdentity {
        attempt_id: id(number + 2),
        machine_id: LOCAL,
        project_id: PROJECT,
        run_id: id(number + 3),
        child_session_id: session,
        parent_session_id: id(number + 4),
        terminal_id: Some(terminal),
    })
}

fn private_prompt(text: &str) -> Result<tempfile::NamedTempFile> {
    let mut file = tempfile::NamedTempFile::new()?;
    file.write_all(text.as_bytes())?;
    Ok(file)
}

fn start_event(launch: &LaunchIdentity, mode: &str, source: SessionSource) -> HookEvent {
    let mut start = event(HookEventType::SessionStart);
    start.source = source;
    start.session_id = format!("wake-{}", launch.child_session_id);
    start.project_id = Some(launch.project_id.to_string());
    start.machine_id = Some(launch.machine_id.to_string());
    start.data.insert("source".into(), json!(mode));
    start
}

async fn submit(
    rig: &Rig,
    launch: &LaunchIdentity,
    start: Option<&LaunchIdentity>,
    path: &Path,
) -> Result<LaunchPromptOutcome> {
    let event = start_event(launch, "startup", SessionSource::Claude);
    submit_start(rig, launch, start.map(|start| (start, &event)), path).await
}

async fn submit_start(
    rig: &Rig,
    launch: &LaunchIdentity,
    start: Option<(&LaunchIdentity, &HookEvent)>,
    path: &Path,
) -> Result<LaunchPromptOutcome> {
    submit_launch_prompt(rig.host(), launch, start, path, None).await
}

#[tokio::test]
async fn launch_prompt_pastes_exact_multiline_once_after_its_authenticated_start() -> Result<()> {
    let rig = Rig::new().await?;
    let launch = target(&rig, 700).await?;
    let file = private_prompt(MULTILINE)?;
    let mut stale = launch.clone();
    stale.attempt_id = id(710);

    assert_eq!(
        submit(&rig, &launch, None, file.path()).await?,
        LaunchPromptOutcome::NotReady
    );
    assert_eq!(
        submit(&rig, &launch, Some(&stale), file.path()).await?,
        LaunchPromptOutcome::NotReady
    );
    assert!(rig.pane.writes().is_empty());
    assert!(file.path().try_exists()?);

    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::Submitted
    );
    let expected = [
        (Kind::Paste, MULTILINE.to_owned()),
        (Kind::Key, "enter".to_owned()),
    ];
    assert_eq!(rig.pane.writes(), expected);

    let terminal = launch.terminal_id.context("bound terminal")?;
    rig.pane.ledger.lock().await.release(&terminal.to_string());
    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::NotReady
    );
    assert_eq!(rig.pane.writes(), expected);
    Ok(())
}

#[tokio::test]
async fn launch_prompt_waits_for_a_real_resume_start_instead_of_clear_or_compact() -> Result<()> {
    let rig = Rig::new().await?;
    let launch = target(&rig, 710).await?;
    let file = private_prompt(MULTILINE)?;
    for mode in ["clear", "compact"] {
        let event = start_event(&launch, mode, SessionSource::Claude);
        assert_eq!(
            submit_start(&rig, &launch, Some((&launch, &event)), file.path()).await?,
            LaunchPromptOutcome::NotReady
        );
        assert!(rig.pane.writes().is_empty());
        assert!(file.path().try_exists()?);
    }

    let resume = start_event(&launch, "resume", SessionSource::Claude);
    assert_eq!(
        submit_start(&rig, &launch, Some((&launch, &resume)), file.path()).await?,
        LaunchPromptOutcome::Submitted
    );
    assert_eq!(
        rig.pane.writes(),
        [
            (Kind::Paste, MULTILINE.to_owned()),
            (Kind::Key, "enter".to_owned()),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn launch_prompt_refuses_synthetic_antigravity_start_until_the_native_start() -> Result<()> {
    let rig = Rig::new().await?;
    let launch = target(&rig, 750).await?;
    rig.pane
        .execute(
            "UPDATE sessions SET source = 'agy' WHERE id = $1",
            &[&launch.child_session_id],
        )
        .await;
    let file = private_prompt(MULTILINE)?;
    let native = start_event(&launch, "startup", SessionSource::Agy);
    let mut synthetic = native.clone();
    synthetic
        .metadata
        .insert("_synthetic_session_start".into(), json!(true));

    assert_eq!(
        submit_start(&rig, &launch, Some((&launch, &synthetic)), file.path()).await?,
        LaunchPromptOutcome::NotReady
    );
    assert!(rig.pane.writes().is_empty());
    assert!(file.path().try_exists()?);
    assert_eq!(
        submit_start(&rig, &launch, Some((&launch, &native)), file.path()).await?,
        LaunchPromptOutcome::Submitted
    );
    assert_eq!(
        rig.pane.writes(),
        [
            (Kind::Paste, MULTILINE.to_owned()),
            (Kind::Key, "enter".to_owned()),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn launch_prompt_never_sends_enter_or_retries_after_an_uncertain_paste() -> Result<()> {
    let rig = Rig::new().await?;
    let launch = target(&rig, 720).await?;
    let file = private_prompt(MULTILINE)?;
    rig.pane.uncertain_paste.store(true, Ordering::SeqCst);

    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::Unconfirmed
    );
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);

    let terminal = launch.terminal_id.context("bound terminal")?;
    rig.pane.ledger.lock().await.release(&terminal.to_string());
    rig.pane.uncertain_paste.store(false, Ordering::SeqCst);
    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::NotReady
    );
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    Ok(())
}

#[tokio::test]
async fn launch_prompt_remains_consumed_after_interruption_between_paste_and_enter() -> Result<()> {
    let rig = Rig::new().await?;
    let launch = target(&rig, 730).await?;
    let file = private_prompt(MULTILINE)?;
    Pane::arm(&rig.pane.after_paste, Interrupt::HoldPasteReceipt);
    {
        let submit = submit(&rig, &launch, Some(&launch), file.path());
        tokio::pin!(submit);
        tokio::select! {
            result = &mut submit => anyhow::bail!("launch prompt finished before pasting: {result:?}"),
            held = tokio::time::timeout(STAGE, rig.pane.paste_held.notified()) => {
                held.context("the host pasted the prompt and held the receipt")?;
            }
        }
    }
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    assert!(
        !file.path().try_exists()?,
        "consumption precedes terminal I/O"
    );

    let terminal = launch.terminal_id.context("bound terminal")?;
    rig.pane.ledger.lock().await.release(&terminal.to_string());
    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::NotReady
    );
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    Ok(())
}

#[tokio::test]
async fn launch_prompt_refuses_a_lease_lost_before_paste() -> Result<()> {
    let rig = Rig::new().await?;
    let launch = target(&rig, 770).await?;
    let file = private_prompt(MULTILINE)?;
    let start = start_event(&launch, "startup", SessionSource::Claude);
    let slot = TokenSlot::default();
    let lease = slot.install("launch-prompt-fixture".into());
    let fence = Fence::new(slot.clone(), slot.current().context("installed lease")?);
    assert!(fence.holds());
    drop(lease);
    assert!(!fence.holds());

    let outcome = submit_launch_prompt(
        rig.host(),
        &launch,
        Some((&launch, &start)),
        file.path(),
        Some(&fence),
    )
    .await?;

    assert_eq!(outcome, LaunchPromptOutcome::NotReady);
    assert!(rig.pane.writes().is_empty());
    assert!(file.path().try_exists()?);
    Ok(())
}

#[tokio::test]
async fn launch_prompt_withholds_enter_and_replay_after_a_lease_lost_during_paste() -> Result<()> {
    let rig = Rig::new().await?;
    let launch = target(&rig, 780).await?;
    let file = private_prompt(MULTILINE)?;
    let start = start_event(&launch, "startup", SessionSource::Claude);
    let slot = TokenSlot::default();
    let lease = slot.install("launch-prompt-fixture".into());
    let fence = Fence::new(slot.clone(), slot.current().context("installed lease")?);
    assert!(fence.holds());
    Pane::arm(&rig.pane.after_paste, Interrupt::HoldPasteReceipt);

    let send = submit_launch_prompt(
        rig.host(),
        &launch,
        Some((&launch, &start)),
        file.path(),
        Some(&fence),
    );
    tokio::pin!(send);
    tokio::select! {
        result = &mut send => anyhow::bail!("launch prompt finished before its paste: {result:?}"),
        held = tokio::time::timeout(STAGE, rig.pane.paste_held.notified()) => {
            held.context("the host pasted the prompt and held the receipt")?;
        }
    }
    drop(lease);
    assert!(!fence.holds());
    rig.pane.paste_resumed.notify_one();

    assert_eq!(
        tokio::time::timeout(STAGE, &mut send).await??,
        LaunchPromptOutcome::Unconfirmed
    );
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    assert!(!file.path().try_exists()?);

    let terminal = launch.terminal_id.context("bound terminal")?;
    rig.pane.ledger.lock().await.release(&terminal.to_string());
    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::NotReady
    );
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    Ok(())
}

#[tokio::test]
async fn unconfirmed_launch_prompt_ends_the_run_with_a_prompt_neutral_reason() -> Result<()> {
    const REASON: &str = "launch_prompt_submission_unconfirmed";

    let rig = Rig::new().await?;
    let mut launch = target(&rig, 790).await?;
    let (parent, _) = rig.seat(800).await?;
    launch.parent_session_id = parent;
    let terminal = launch.terminal_id.context("bound terminal")?;
    rig.pane
        .execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     terminal_id, provider, prompt, status)
             VALUES ($1, $2, $3, $4, $5, 'claude', '', 'running')",
            &[
                &launch.run_id,
                &LOCAL,
                &parent,
                &launch.child_session_id,
                &terminal,
            ],
        )
        .await;
    let file = private_prompt(MULTILINE)?;
    rig.pane.uncertain_paste.store(true, Ordering::SeqCst);

    let trace = tempfile::NamedTempFile::new()?;
    let writer = trace.reopen()?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.try_clone().expect("clone fixture log writer"))
        .finish();
    let outcome = {
        let _subscriber = tracing::subscriber::set_default(subscriber);
        submit(&rig, &launch, Some(&launch), file.path()).await?
    };
    let row = rig
        .pane
        .pool
        .get()
        .await?
        .query_one(
            "SELECT status, error, completed_at IS NOT NULL FROM agent_runs WHERE id = $1",
            &[&launch.run_id],
        )
        .await?;
    let status: String = row.get(0);
    let reason: Option<String> = row.get(1);
    let completed: bool = row.get(2);
    let log = std::fs::read_to_string(trace.path())?;

    assert_eq!(outcome, LaunchPromptOutcome::Unconfirmed);
    assert_eq!(
        (status.as_str(), reason.as_deref(), completed),
        ("error", Some(REASON), true)
    );
    assert!(log.contains(REASON));
    for marker in MULTILINE.lines() {
        assert!(!log.contains(marker));
    }
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    Ok(())
}

#[tokio::test]
async fn launch_prompt_declines_an_operator_draft_without_waiting_or_typing() -> Result<()> {
    let rig = Rig::new().await?;
    let launch = target(&rig, 760).await?;
    let terminal = launch.terminal_id.context("bound terminal")?;
    let file = private_prompt(MULTILINE)?;
    rig.pane.fire(Interrupt::Draft(terminal)).await;
    assert!(matches!(
        rig.ledger(terminal).await,
        ComposerRead::Draft { .. }
    ));

    let outcome = tokio::time::timeout(
        DRAFT_CHECK_LIMIT,
        submit(&rig, &launch, Some(&launch), file.path()),
    )
    .await
    .context("launch must return without waiting for the operator to clear the draft")??;

    assert_eq!(outcome, LaunchPromptOutcome::NotReady);
    assert!(rig.pane.writes().is_empty());
    assert!(matches!(
        rig.ledger(terminal).await,
        ComposerRead::Draft { .. }
    ));
    assert_eq!(
        rig.pane.frame.lock().unwrap().as_deref(),
        Some("operator draft")
    );
    assert!(file.path().try_exists()?);
    Ok(())
}

#[tokio::test]
async fn launch_prompt_payload_cannot_end_the_bracketed_paste() -> Result<()> {
    let rig = Rig::new().await?;
    let launch = target(&rig, 740).await?;
    let file = private_prompt("first line\x1b[201~\nsecond line\x03")?;

    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::Submitted
    );

    let writes = rig.pane.writes();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].0, Kind::Paste);
    assert!(writes[0].1.contains("first line"));
    assert!(writes[0].1.contains("\nsecond line"));
    assert!(!writes[0].1.contains('\x1b'));
    assert!(!writes[0].1.contains('\x03'));
    assert_eq!(writes[1], (Kind::Key, "enter".to_owned()));
    Ok(())
}
