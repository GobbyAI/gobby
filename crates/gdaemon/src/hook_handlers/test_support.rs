use std::{sync::Arc, time::Duration};

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_ingress::seams::HandlerError;
use gobby_test_support::{
    database::start_migrated_run_database,
    hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
};
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse, SessionSource};
use time::OffsetDateTime;

pub(super) fn event(event_type: HookEventType) -> HookEvent {
    HookEvent {
        event_type,
        session_id: "fixture-session".into(),
        source: SessionSource::Claude,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        machine_id: None,
        project_id: None,
        user_id: None,
        task_id: None,
        workflow_id: None,
        cwd: None,
        data: Default::default(),
        metadata: Default::default(),
        lifecycle: Default::default(),
    }
}

pub(super) fn assert_unavailable(
    event_type: HookEventType,
    result: Result<HookResponse, HandlerError>,
) {
    let Err(HandlerError::SeamUnavailable { message }) = result else {
        panic!("expected a typed refusal for {}", event_type.as_str());
    };
    assert_eq!(
        message,
        format!(
            "native hook handler unavailable for {}",
            event_type.as_str()
        ),
    );
}
pub(super) fn with_hook_database(
    test: impl AsyncFnOnce(Arc<Pool>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-composer-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            test(Arc::new(pool)).await
        })
}
