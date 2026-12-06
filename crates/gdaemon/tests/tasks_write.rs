use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gobby_core::family::Extensions;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};

#[test]
fn write_tools_join_the_production_tasks_registry() -> Result<()> {
    let pool = Arc::new(Pool::build(
        "postgresql://test@127.0.0.1:1/test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-tasks-write-dispatch-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?);
    let registry = production_registry(&mut ServeDeps {
        pool,
        services: &mut Extensions::new(),
    })?;
    let present = registry
        .tools("gobby-tasks")
        .map(|tool| tool.name())
        .collect::<Vec<_>>();
    let missing = [
        "create_task",
        "delete_task",
        "add_dependency",
        "remove_dependency",
    ]
    .into_iter()
    .filter(|name| !present.contains(name))
    .collect::<Vec<_>>();
    assert!(
        missing.is_empty(),
        "missing native Tasks tools: {missing:?}"
    );
    Ok(())
}
