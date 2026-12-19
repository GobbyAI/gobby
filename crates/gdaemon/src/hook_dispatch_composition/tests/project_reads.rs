use std::{sync::Arc, time::Duration};

use gobby_core::{
    hook_ledger::EpochScope,
    postgres_pool::{Pool, PoolSettings},
    route_family::BoxFut,
};
use gobby_ingress::pipeline::{
    DispatchError,
    project::{ProjectCheckout, ProjectReads, ProjectSession, ProjectSource, resolve_project},
};
use gobby_sessions::{
    hook_rows::{HookExternalSession, HookRows},
    mutate::StatusSink,
};
use gobby_workflows::{engine::driver::PassProject, event::HookEvent};

use super::{Fixture, HUB, LOCAL_SESSION, PROJECT, database, event, seed};
use crate::hook_preparation_reads::PreparationProjectReads;

#[test]
fn bound_cache_read_failure_falls_through_but_unbound_read_stops_resolution() -> anyhow::Result<()>
{
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-project-proof".into(),
                    acquire_timeout: Duration::from_secs(2),
                },
            )?;
            seed(&pool).await?;
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            let mut hook = event(LOCAL_SESSION);
            hook.project_id = None;
            hook.metadata.remove("_platform_session_id");
            let query = HookExternalSession {
                external_id: &hook.session_id,
                source: hook.source.as_str(),
                project_id: Some(PROJECT),
                session_type: Some("terminal"),
            };
            assert_eq!(rows.lookup_session_id(query).await?, Some(LOCAL_SESSION));

            let remaining = Fixture {
                active_project_read: Some(Ok(Some(ProjectSession {
                    machine_id: Some(HUB.to_string()),
                    project_id: Some(PROJECT.to_string()),
                    cached_candidate: None,
                }))),
                ..Fixture::default()
            };
            let reads = PreparationProjectReads {
                rows: &rows,
                remaining: &remaining,
            };
            let cached = reads.cached_session(&hook).await.expect("bound cache read");
            assert!(cached.and_then(|row| row.cached_candidate).is_some());

            // Occupy both slots so validating the real cached row fails at pool checkout.
            let occupied = (pool.get().await?, pool.get().await?);
            // Python logs this read's failure as "Failed to read hook session cache for %s: %s"
            // (project_context.py:281); native keeps the text and omits the session id and the
            // raw error (record.md, native project-read error classification).
            assert_eq!(
                reads.cached_session(&hook).await,
                Err(DispatchError::ProjectUnavailable {
                    reason: "Failed to read hook session cache".into(),
                }),
            );
            let mut recovered = hook.clone();
            let resolution =
                resolve_project(&mut recovered, EpochScope::Local, &HUB.to_string(), &reads)
                    .await
                    .expect("a bound candidate failure falls through");
            assert_eq!(resolution.project, PassProject::Project(PROJECT));
            assert_eq!(resolution.source, ProjectSource::ExistingSession);
            assert!(resolution.cached_session.is_none());

            let unbound = Fixture {
                active_project_read: Some(Err(DispatchError::SeamUnavailable)),
                ..Fixture::default()
            };
            let reads = PreparationProjectReads {
                rows: &rows,
                remaining: &unbound,
            };
            assert_eq!(
                resolve_project(&mut hook, EpochScope::Local, &HUB.to_string(), &reads).await,
                Err(DispatchError::SeamUnavailable),
            );
            drop(occupied);
            Ok(())
        })
}

/// Answers every remaining read with one scripted failure.
struct Failing(DispatchError);

impl Failing {
    fn answer<'a, T: Send + 'a>(&'a self) -> BoxFut<'a, Result<T, DispatchError>> {
        Box::pin(async { Err(self.0.clone()) })
    }
}

impl ProjectReads for Failing {
    fn by_session_id<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        self.answer()
    }
    fn cached_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        self.answer()
    }
    fn active_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        self.answer()
    }
    fn recover_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        self.answer()
    }
    fn checkouts<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Vec<ProjectCheckout>, DispatchError>> {
        self.answer()
    }
    fn current_context(&self) -> BoxFut<'_, Result<Option<String>, DispatchError>> {
        self.answer()
    }
    fn local_project<'a>(
        &'a self,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>> {
        self.answer()
    }
}

/// The binding maps only its own row read. Reads it forwards keep the remaining binding's
/// answer: candidate reads soften `ProjectUnavailable` in the resolver, final reads propagate,
/// and a missing binding stays `SeamUnavailable`.
#[test]
fn forwarded_reads_keep_the_remaining_bindings_failure() -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-hook-project-forwarding".into(),
                    acquire_timeout: Duration::from_secs(2),
                },
            )?;
            seed(&pool).await?;
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            // No cache row exists for this external session, so the cached read forwards.
            let mut hook = event(LOCAL_SESSION);
            hook.session_id = "external-session-without-a-row".into();
            let hub = HUB.to_string();

            for failure in [
                DispatchError::SeamUnavailable,
                DispatchError::ProjectUnavailable {
                    reason: "remaining read failed".into(),
                },
                DispatchError::CallerScopeRefused,
            ] {
                let remaining = Failing(failure.clone());
                let reads = PreparationProjectReads {
                    rows: &rows,
                    remaining: &remaining,
                };
                let expected = Err(failure.clone());
                // Candidate reads (gingress pipeline/project.rs bound_project_row).
                assert_eq!(reads.by_session_id(&hub).await, expected, "{failure:?}");
                assert_eq!(reads.cached_session(&hook).await, expected, "{failure:?}");
                assert_eq!(reads.active_session(&hook).await, expected, "{failure:?}");
                assert_eq!(reads.recover_session(&hook).await, expected, "{failure:?}");
                // Final reads propagate unchanged.
                let expected = Err(failure.clone());
                assert_eq!(reads.checkouts(&hub).await, expected, "{failure:?}");
                let expected = Err(failure.clone());
                assert_eq!(reads.current_context().await, expected, "{failure:?}");
                assert_eq!(
                    reads.local_project(Some("/repo")).await,
                    expected,
                    "{failure:?}"
                );
            }
            Ok(())
        })
}
