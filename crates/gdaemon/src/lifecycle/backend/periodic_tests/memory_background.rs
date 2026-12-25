use super::*;

use anyhow::Context;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, LeaseState, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

#[tokio::test]
async fn native_memory_reconcile_replaces_its_python_segment_on_a_hub() -> anyhow::Result<()> {
    assert_background_owner("memory-reconcile", "memory-reconcile")
}

#[tokio::test]
async fn native_graph_queue_replaces_its_python_segment_on_a_hub() -> anyhow::Result<()> {
    assert_background_owner("session-kg", "graph-queue")
}

fn assert_background_owner(group: &str, step: &str) -> anyhow::Result<()> {
    const LAZY_URL: &str = "postgresql://127.0.0.1:1/memory_background_fixture";
    let home = tempfile::tempdir()?;
    let fence = WriteFence::new("memory-background-fixture", 1);
    let pool = crate::native_pools::build_serve(LAZY_URL)?.with_fence(fence.clone());
    let family = construct::family(home.path(), false, Some(Arc::new(pool)));
    for (native_memory, hub) in [(false, true), (true, false), (true, true)] {
        let registry = registry(&family, LAZY_URL, &fence, native_memory, hub);
        let rows = registry.groups();
        let row = rows.iter().find(|row| row.group == group).unwrap();
        if native_memory && hub {
            assert!(
                registry.native(step).is_some(),
                "missing native owner for {step}"
            );
            assert!(matches!(
                row.segments.as_slice(),
                [SegmentSpec::Native { step: name, skip_rest_on_error: false, .. }] if name == step
            ));
        } else {
            assert!(
                registry.native(step).is_none(),
                "unexpected native owner for {step}"
            );
            assert_eq!(
                row.segments,
                [SegmentSpec::Python {
                    steps: vec![step.to_owned()]
                }]
            );
        }
    }
    Ok(())
}

fn registry(
    family: &FamilyContext,
    url: &str,
    fence: &WriteFence,
    native_memory: bool,
    hub: bool,
) -> Registry {
    let entries: Vec<_> = crate::periodic::natives::registered().copied().collect();
    let families = if native_memory {
        BTreeSet::from(["memory"])
    } else {
        BTreeSet::new()
    };
    let context = NativeContext {
        database_url: url,
        home: family.home(),
        fence: Some(fence),
        family: Some(family),
        native_families: Some(&families),
        clock: None,
    };
    let registry = Registry::new(crate::periodic::steps::groups());
    super::super::bind_natives(&registry, &entries, &context, &families, hub);
    registry
}

#[tokio::test]
async fn native_memory_reconcile_retries_only_with_current_repair_and_active_lease()
-> anyhow::Result<()> {
    let database = database().await?;
    let home = tempfile::tempdir()?;
    let fence = WriteFence::new("memory-background-fixture", 1);
    let pool = crate::native_pools::build_serve(database.url())?.with_fence(fence.clone());
    let progress = RecoveryProgress::new();
    let (lease, lease_state) = watch::channel(LeaseState::Active);
    let (config_publisher, config) = config_channel(ConfigEpoch {
        revision: 1,
        // A configured vector store with no serving generation returns a vector error.
        active_values: Arc::new(serde_json::Map::from_iter([(
            "databases.qdrant.url".into(),
            json!("http://127.0.0.1:1"),
        )])),
    });
    let mut extensions = Extensions::new();
    extensions.insert(progress.clone());
    let family = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: Some(lease_state),
        budget: None,
        serve_pool: Some(Arc::new(pool)),
        config,
        home: home.path().to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let registry = registry(&family, database.url(), &fence, true, true);
    let owner = registry
        .native("memory-reconcile")
        .context("missing native memory-reconcile binding")?;
    let (_stop, stopped) = watch::channel(false);
    let run = || owner.run(NativeStop(stopped.clone()), None, None);

    progress.begin_attempt(1);
    assert_eq!(run().await.next_delay, None, "repair is still pending");
    progress.succeed(1, RecoverySlot::MemoryProjectionRepair);
    assert_eq!(run().await.next_delay, Some(Duration::from_secs(5 * 60)));

    lease.send_replace(LeaseState::Lost);
    assert_eq!(run().await.next_delay, None, "inactive lease");
    progress.begin_attempt(2);
    progress.succeed(1, RecoverySlot::MemoryProjectionRepair);
    lease.send_replace(LeaseState::Active);
    assert_eq!(run().await.next_delay, None, "stale repair receipt");
    progress.succeed(2, RecoverySlot::MemoryProjectionRepair);
    assert_eq!(run().await.next_delay, Some(Duration::from_secs(5 * 60)));
    Ok(())
}

async fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        Ok(start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )?)
    })
    .await?
}
