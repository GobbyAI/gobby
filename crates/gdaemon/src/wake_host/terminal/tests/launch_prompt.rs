use std::io::Write;
use std::path::Path;

use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};

use super::super::submit_launch_prompt;
use super::*;
use crate::hook_handlers::test_support::event;
use crate::hub_launch::composition::LaunchIdentity;

const MULTILINE: &str = "first synthetic line\nsecond synthetic line";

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
) -> Result<()> {
    let event = start_event(launch, "startup", SessionSource::Claude);
    submit_start(rig, launch, start.map(|start| (start, &event)), path).await
}

async fn submit_start(
    rig: &Rig,
    launch: &LaunchIdentity,
    start: Option<(&LaunchIdentity, &HookEvent)>,
    path: &Path,
) -> Result<()> {
    let handles = rig.host().terminal.as_ref().context("terminal handles")?;
    submit_launch_prompt(handles, launch, start, path).await
}

#[tokio::test]
async fn launch_prompt_pastes_exact_multiline_once_after_its_authenticated_start() -> Result<()> {
    let rig = Rig::new().await?;
    let launch = target(&rig, 700).await?;
    let file = private_prompt(MULTILINE)?;
    let mut stale = launch.clone();
    stale.attempt_id = id(710);

    submit(&rig, &launch, None, file.path()).await?;
    submit(&rig, &launch, Some(&stale), file.path()).await?;
    assert!(rig.pane.writes().is_empty());
    assert!(file.path().try_exists()?);

    submit(&rig, &launch, Some(&launch), file.path()).await?;
    let expected = [
        (Kind::Paste, MULTILINE.to_owned()),
        (Kind::Key, "enter".to_owned()),
    ];
    assert_eq!(rig.pane.writes(), expected);

    let terminal = launch.terminal_id.context("bound terminal")?;
    rig.pane.ledger.lock().await.release(&terminal.to_string());
    submit(&rig, &launch, Some(&launch), file.path()).await?;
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
        submit_start(&rig, &launch, Some((&launch, &event)), file.path()).await?;
        assert!(rig.pane.writes().is_empty());
        assert!(file.path().try_exists()?);
    }

    let resume = start_event(&launch, "resume", SessionSource::Claude);
    submit_start(&rig, &launch, Some((&launch, &resume)), file.path()).await?;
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

    submit_start(&rig, &launch, Some((&launch, &synthetic)), file.path()).await?;
    assert!(rig.pane.writes().is_empty());
    assert!(file.path().try_exists()?);
    submit_start(&rig, &launch, Some((&launch, &native)), file.path()).await?;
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

    submit(&rig, &launch, Some(&launch), file.path()).await?;
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);

    let terminal = launch.terminal_id.context("bound terminal")?;
    rig.pane.ledger.lock().await.release(&terminal.to_string());
    rig.pane.uncertain_paste.store(false, Ordering::SeqCst);
    submit(&rig, &launch, Some(&launch), file.path()).await?;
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
    submit(&rig, &launch, Some(&launch), file.path()).await?;
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    Ok(())
}

#[tokio::test]
async fn launch_prompt_payload_cannot_end_the_bracketed_paste() -> Result<()> {
    let rig = Rig::new().await?;
    let launch = target(&rig, 740).await?;
    let file = private_prompt("first line\x1b[201~\nsecond line\x03")?;

    submit(&rig, &launch, Some(&launch), file.path()).await?;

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
