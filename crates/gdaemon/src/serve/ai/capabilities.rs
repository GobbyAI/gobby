//! Daemon-owned provider capability inputs and coverage publication.

mod agy;
mod cli;
mod docs;

use std::{path::Path, sync::Arc, time::Instant};

use chrono::Utc;
use gobby_ai::AiState;
use gobby_ai::config::SecretSource;
use gobby_ai::host::AiHost;
use gobby_ai::providers::capabilities::CapabilityCoordinator;
use gobby_ai::providers::capabilities::collectors::{
    CollectorRegistry, agy::AgyCollector, claude::ClaudeCollector, codex::CodexCollector,
    droid::DroidCollector, grok::GrokCollector,
};
use gobby_ai::providers::capabilities::coverage::{
    AuditFailure, CoverageAudit, CoverageAuditor, audit_store,
};
use gobby_ai::providers::version_gate;
use gobby_core::family::Extensions;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;

use super::generation_host::SnapshotReceiver;

pub(super) fn install(
    extensions: &mut Extensions,
    state: &Arc<AiState>,
    config: SnapshotReceiver,
    secrets: Arc<dyn SecretSource>,
    host: Arc<dyn AiHost>,
    home: &Path,
) -> anyhow::Result<()> {
    let Some(store) = state.local_store() else {
        return Ok(());
    };
    let audit: Arc<dyn CoverageAudit> = Arc::new(DaemonCoverage {
        state: Arc::clone(state),
        pool: Arc::clone(&store.pool),
        machine_id: store.machine_id.clone(),
        auditor: CoverageAuditor::default(),
    });
    let collectors = collectors(config, secrets, host, home)?;
    let boot = Instant::now();
    let coordinator = CapabilityCoordinator::new(
        Arc::clone(&store.pool),
        collectors,
        Arc::new(Utc::now),
        Arc::new(move || boot.elapsed()),
        Some(Arc::clone(&audit)),
    );
    extensions.insert(audit);
    extensions.insert_shared(Arc::new(coordinator));
    Ok(())
}

fn collectors(
    config: SnapshotReceiver,
    secrets: Arc<dyn SecretSource>,
    host: Arc<dyn AiHost>,
    home: &Path,
) -> anyhow::Result<CollectorRegistry> {
    let fetch = docs::fetcher()?;
    let clock = Arc::new(Utc::now);
    let mut collectors = CollectorRegistry::new();
    collectors.insert(
        "claude".into(),
        Arc::new(ClaudeCollector::new(fetch.clone(), clock.clone())),
    );
    collectors.insert(
        "droid".into(),
        Arc::new(DroidCollector::new(fetch, clock.clone())),
    );

    let codex_host = Arc::clone(&host);
    collectors.insert(
        "codex".into(),
        Arc::new(CodexCollector::new(
            Arc::new(move |limit, hidden| {
                let executable = codex_host.which("codex");
                Box::pin(async move {
                    cli::codex_models(executable.ok_or_else(cli::unavailable)?, limit, hidden).await
                })
            }),
            Arc::new(|| Box::pin(cli::codex_cache())),
            clock.clone(),
        )),
    );

    let grok_host = Arc::clone(&host);
    let grok_home = home.to_owned();
    collectors.insert(
        "grok".into(),
        Arc::new(GrokCollector::new(
            Arc::new(move || {
                let executable = grok_host.which("grok");
                let home = grok_home.clone();
                Box::pin(async move {
                    cli::grok_session(executable.ok_or_else(cli::unavailable)?, home).await
                })
            }),
            // The discovery closure owns and joins its client even when session creation fails.
            Arc::new(|| Box::pin(async {})),
            Arc::new(|| Box::pin(cli::grok_cache())),
            clock.clone(),
        )),
    );

    let agy_host: Arc<dyn AiHost> = Arc::new(agy::CatalogHost(host));
    let agy_state = Arc::new(AiState::new(config, secrets, Arc::clone(&agy_host)));
    collectors.insert(
        "agy".into(),
        Arc::new(AgyCollector::new(
            agy_host,
            Arc::new(move || {
                let state = Arc::clone(&agy_state);
                Box::pin(async move {
                    version_gate::publish(&state).await;
                    version_gate::peek(&state)
                })
            }),
            clock,
        )),
    );
    Ok(collectors)
}

struct DaemonCoverage {
    state: Arc<AiState>,
    pool: Arc<Pool>,
    machine_id: String,
    auditor: CoverageAuditor,
}

impl CoverageAudit for DaemonCoverage {
    fn audit(&self) -> BoxFut<'_, Result<(), AuditFailure>> {
        Box::pin(async move {
            let snapshot = self.state.config().ok_or(AuditFailure)?;
            audit_store(&self.pool, &snapshot, &self.machine_id, &self.auditor)
                .await
                .map(drop)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_ai_install_shares_capability_owner_and_coverage() {
        let home = tempfile::tempdir().expect("isolated daemon home");
        let pool = Arc::new(
            crate::native_pools::build_serve("postgresql://fixture@127.0.0.1:9/gobby")
                .expect("unopened serve pool"),
        );
        let mut extensions = Extensions::new();
        super::super::install(&mut extensions, &pool, home.path());
        assert!(extensions.get::<CapabilityCoordinator>().is_none());
        assert!(extensions.get::<Arc<dyn CoverageAudit>>().is_none());

        super::super::install_native(&mut extensions, &pool, home.path(), Some("fixture-machine"))
            .expect("composes native AI without network or database I/O");
        assert!(extensions.get::<CapabilityCoordinator>().is_some());
        assert!(extensions.get::<Arc<dyn CoverageAudit>>().is_some());
    }
}
