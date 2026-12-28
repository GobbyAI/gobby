//! The no-worker after-admission step that [`ActiveServices::start`] runs.

use super::ActiveServices;
use super::tests::terminal_process_with;
use crate::family_start::ProcessFamilies;
use crate::nodes::NativeRoutes;
use crate::startup::StartForm;
use crate::startup::sequence::AfterAdmissionStep;
use anyhow::{Context, Result};
use gobby_core::bootstrap::{RouteBackend, parse_hub_database_bootstrap};
use gobby_core::family::Extensions;
use gobby_core::write_fence::WriteFence;
use gobby_terminals::family::{RouteLatch, WsRoutes};
use gobby_terminals::write_api::TokenSlot;
use gobby_terminals::ws::TerminalHandle;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// Each call the step saw: the fence it was given, and whether the terminal family's lease
/// was bound when it ran.
type Calls = Arc<Mutex<Vec<(WriteFence, bool)>>>;

/// A process whose terminal family activates natively, so its lease is bound once the
/// families activate, and whose context holds `form` and a step that records each call and
/// then fails when `fail` is set.
fn process(form: Option<StartForm>, fail: bool) -> Result<(ProcessFamilies, Calls)> {
    let calls = Calls::default();
    let handle: Arc<OnceLock<Arc<TerminalHandle>>> = Arc::default();
    let step = {
        let (calls, handle) = (Arc::clone(&calls), Arc::clone(&handle));
        AfterAdmissionStep(Arc::new(move |fence| {
            let bound = handle
                .get()
                .is_some_and(|handle| handle.current().is_some());
            calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((fence, bound));
            Box::pin(async move {
                if fail {
                    anyhow::bail!("the publisher refused");
                }
                Ok(())
            })
        }))
    };
    let mut extensions = Extensions::new();
    extensions.insert(step);
    if let Some(form) = form {
        extensions.insert(form);
    }
    let families = terminal_process_with(RouteBackend::Native, extensions)?;
    let terminal = families
        .ctx
        .extension::<TerminalHandle>()
        .context("the process has a terminal handle")?;
    let _ = handle.set(terminal);
    Ok((families, calls))
}

/// Starts the lease's services for `families` under `fence`, with no database.
async fn start(
    families: &ProcessFamilies,
    home: &Path,
    fence: Option<WriteFence>,
) -> Result<ActiveServices> {
    let mut bootstrap =
        parse_hub_database_bootstrap("bind_host: 127.0.0.1\n")?.context("fixture bootstrap")?;
    bootstrap
        .front_door
        .routes
        .insert(gobby_terminals::FAMILY_NAME.to_owned(), RouteBackend::Proxy);
    let latch = RouteLatch::new(RouteBackend::Proxy, WsRoutes::Registered)?;
    ActiveServices::start(
        &bootstrap,
        &latch,
        home,
        TokenSlot::default(),
        (families, None),
        &NativeRoutes::default(),
        fence,
    )
    .await
}

fn calls_of(calls: &Calls) -> Vec<(WriteFence, bool)> {
    calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn fence(epoch: i64) -> WriteFence {
    WriteFence::new("after-admission-fixture", epoch)
}

#[tokio::test]
async fn a_no_worker_start_runs_the_step_once_under_its_fence_after_the_families_activate()
-> Result<()> {
    let home = tempfile::tempdir()?;
    let (families, calls) = process(Some(StartForm::NoWorker), false)?;
    let services = start(&families, home.path(), Some(fence(7))).await?;
    services.stop(false, None).await?;
    assert_eq!(calls_of(&calls), vec![(fence(7), true)]);
    Ok(())
}

#[tokio::test]
async fn a_failing_step_leaves_the_start_standing() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (families, calls) = process(Some(StartForm::NoWorker), true)?;
    let started = start(&families, home.path(), Some(fence(7))).await;
    let services = started.context("a failing step must not fail the start")?;
    services.stop(false, None).await?;
    assert_eq!(calls_of(&calls), vec![(fence(7), true)], "the step ran");
    Ok(())
}

#[tokio::test]
async fn each_admitted_lifetime_runs_the_step_again_under_its_own_fence() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (families, calls) = process(Some(StartForm::NoWorker), false)?;
    for epoch in [7, 8] {
        let services = start(&families, home.path(), Some(fence(epoch))).await?;
        services.stop(false, None).await?;
    }
    assert_eq!(calls_of(&calls), vec![(fence(7), true), (fence(8), true)]);
    Ok(())
}

#[tokio::test]
async fn a_start_outside_the_no_worker_form_runs_no_step() -> Result<()> {
    let home = tempfile::tempdir()?;
    for form in [Some(StartForm::Worker), None] {
        let (families, calls) = process(form, false)?;
        let services = start(&families, home.path(), Some(fence(7))).await?;
        services.stop(false, None).await?;
        assert_eq!(calls_of(&calls), Vec::new(), "{form:?}");
    }
    Ok(())
}

#[tokio::test]
async fn a_lifetime_without_a_fence_runs_no_step() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (families, calls) = process(Some(StartForm::NoWorker), false)?;
    let services = start(&families, home.path(), None).await?;
    services.stop(false, None).await?;
    assert_eq!(calls_of(&calls), Vec::new());
    Ok(())
}
