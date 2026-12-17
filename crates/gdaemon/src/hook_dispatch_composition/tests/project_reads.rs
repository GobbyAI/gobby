use std::{sync::Arc, time::Duration};

use gobby_core::{
    hook_ledger::EpochScope,
    postgres_pool::{Pool, PoolSettings},
};
use gobby_ingress::pipeline::{
    DispatchError,
    project::{ProjectReads, ProjectSession, ProjectSource, resolve_project},
};
use gobby_sessions::{
    hook_rows::{HookExternalSession, HookRows},
    mutate::StatusSink,
};
use gobby_workflows::engine::driver::PassProject;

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
            assert!(matches!(
                reads.cached_session(&hook).await,
                Err(DispatchError::ProjectUnavailable { .. }),
            ));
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
