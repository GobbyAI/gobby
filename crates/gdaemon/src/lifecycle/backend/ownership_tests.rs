use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::ActivationEntry;
use gobby_core::route_family::RouteFamily;
use serde_json::{Value, json};

use super::BackendSupervisor;
use super::tests::rust_mode_supervisor;
use crate::lifecycle::services::{LIFESPAN_START_ORDER, StartEntry, run_worker_start};
use crate::lifecycle::test_channel::ScriptedChannel;
use crate::lifecycle::worker_handshake::{CONTENT_STEPS, INIT_PHASES, WorkerSession};
use crate::lifecycle::worker_phases::initialize_phases;
use crate::startup::progress::StartupProgress;

const GENERATION: u64 = 7;
const TRACE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/worker_owner_trace.json",
));

struct ProbeFamily;

impl RouteFamily<()> for ProbeFamily {
    fn name(&self) -> &'static str {
        "owner-probe"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> axum::Router<()> {
        axum::Router::new()
    }
}

fn activation(backend: RouteBackend) -> [ActivationEntry<()>; 1] {
    [ActivationEntry {
        family: &ProbeFamily,
        backend,
    }]
}

async fn startup_trace(supervisor: &BackendSupervisor) -> anyhow::Result<Value> {
    let initialize = INIT_PHASES.iter().enumerate().map(|(index, phase)| {
        json!({
            "phase": phase,
            "status": "ready",
            "next_phase": INIT_PHASES.get(index + 1),
            "message": null,
            "error_type": null,
        })
    });
    let starts = supervisor.service_list().iter().map(|entry| {
        let result = match entry {
            StartEntry::HttpServe => json!({"bound": true}),
            StartEntry::CodeIndexBm25 => json!(true),
            _ => Value::Null,
        };
        json!({"entry": entry.name(), "ran": true, "result": result})
    });
    let replies = initialize.chain(starts).enumerate().map(|(index, result)| {
        Ok(json!({
            "protocol_version": 1,
            "generation": GENERATION,
            "operation_id": format!("{GENERATION}:{}", index + 1),
            "result": result,
        })
        .to_string()
        .into_bytes())
    });
    let mut channel = ScriptedChannel::replying(replies);
    let mut session = WorkerSession::new(GENERATION).expect("a nonzero fixture generation");
    let progress = StartupProgress::new();
    initialize_phases(&mut channel, &mut session, CONTENT_STEPS, &progress)
        .await
        .expect("the scripted worker initializes");
    run_worker_start(
        &mut channel,
        &mut session,
        supervisor.service_list(),
        LIFESPAN_START_ORDER,
        None,
        &progress,
        &|| {},
    )
    .await
    .expect("the scripted worker completes startup");

    let requests = channel
        .requests
        .iter()
        .map(|request| serde_json::from_slice::<Value>(request))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!(requests))
}

#[tokio::test]
async fn proxy_compare_owner_trace_matches_record() -> anyhow::Result<()> {
    let expected: Value = serde_json::from_str(TRACE)?;
    for backend in [RouteBackend::Proxy, RouteBackend::Compare] {
        let home = tempfile::tempdir()?;
        let supervisor = rust_mode_supervisor(&home)
            .with_native_families(&FamilyContext::unconfigured(), &activation(backend));
        assert_eq!(startup_trace(&supervisor).await?, expected, "{backend:?}");
    }
    Ok(())
}
