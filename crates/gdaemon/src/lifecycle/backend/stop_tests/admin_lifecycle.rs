use axum::body::{Body, to_bytes};
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;

use super::*;
use crate::admin_lifecycle::RESTART_PATH;
use crate::front_door::registry::FAMILIES;
use crate::front_door::worker_admission::{AdmissionHandle, AdmissionState, AdmissionWriter};
use crate::lifecycle::stop::budget::NOTICE;
use crate::lifecycle::worker_ops::{OpError, WorkerOpClient};

use crate::admin_lifecycle::tests::support::{
    Script, context_with_backend, key, native_door, peer, ports, request, state,
};

mod lease_drop;
mod reexec;
mod supervisor_races;

/// Waits for spawn `spawn` to boot and run its readiness op within the boot ceiling, then for its
/// generation to open with its op client published within the admission bound (the two bounds
/// at periodic_tests.rs `SPAWN_WAIT` and `ADMIT_WAIT`). The error carries the state at the bound.
async fn serving_generation(
    life: &Lifetime,
    home: &Path,
    spawn: u64,
    status: &watch::Receiver<BackendStatus>,
    admission: &AdmissionHandle,
    ops: &WorkerOps,
    predecessor: Option<u32>,
) -> Result<(u32, WorkerOpClient), String> {
    let mut ready = None;
    let since = Instant::now();
    let booted = life
        .wait(SPAWN_WAIT, || op_call(home, spawn, READY).is_some())
        .await;
    let found = booted
        && life
            .wait(ADMIT_WAIT, || {
                let BackendStatus::Starting { pid } = *status.borrow() else {
                    return false;
                };
                let snapshot = admission.snapshot();
                ready = ops
                    .current()
                    .filter(|client| {
                        Some(pid) != predecessor
                            && snapshot.state == AdmissionState::Open
                            && snapshot.generation == client.generation()
                    })
                    .map(|client| (pid, client));
                ready.is_some()
            })
            .await;
    // A stuck generation and a slow one fail alike; the state at the bound tells them apart.
    found.then_some(ready).flatten().ok_or_else(|| {
        format!(
            "after {:?}: spawn {spawn} readiness op ran={booted}, status={:?}, admission={:?}, \
             ops generation={:?}, lifetime ended={}",
            since.elapsed(),
            *status.borrow(),
            admission.snapshot(),
            ops.current().map(|client| client.generation()),
            life.exited(),
        )
    })
}

/// Spawn `spawn`'s DAEMON BACK notices. The supervisor sends `NOTICE` as decimal text; the
/// test's own notice carries another budget.
fn backs(home: &Path, spawn: u64) -> usize {
    let budget = json!(NOTICE.as_secs_f64().to_string());
    spawn_ops(home, spawn)
        .iter()
        .filter(|record| {
            record["name"] == json!("restart_notice")
                && record["params"]["timeout_seconds"] == budget
        })
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_http_restarts_in_one_process() {
    let home = tempfile::tempdir().expect("test home");
    let (writer, admission) = AdmissionWriter::new();
    let driver = Arc::try_unwrap(recovery_driver(Vec::new()))
        .ok()
        .expect("fresh recovery driver")
        .with_admission(writer);
    let mut config = stop_config(home.path(), &json!({"periodic_groups": [FREE_A, FREE_B]}));
    config.command[1] = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/admin_restart_worker.py")
        .into_os_string();
    let startup = Arc::new(Mutex::new(Vec::new()));
    let reports = startup.clone();
    config.reporter = Arc::new(move |line| lock(&reports).push(line.to_owned()));
    let probe = LeaseProbe::new(free_groups());
    let mut supervisor =
        BackendSupervisor::with_runner(None, claim(home.path()), config, RunnerMode::Rust)
            .with_periodic(probe.builder(), HUB)
            .with_recovery(Arc::new(driver));
    let status = supervisor.subscribe();
    let ops = supervisor.worker_ops();
    let mut state = state(
        peer(),
        context_with_backend(
            home.path(),
            RunnerMode::Rust,
            Some(ports(
                Arc::new(Script::default()),
                supervisor.stop_control(),
            )),
            Some(status.clone()),
        ),
    );
    state.admission = Some(admission.clone());
    let door = native_door(state, FAMILIES);
    let restart = || {
        door.handle(
            request(RESTART_PATH)
                .header(AUTHORIZATION, format!("Bearer {}", key()))
                .body(Body::empty())
                .unwrap(),
            peer(),
            false,
        )
    };
    let life = Lifetime::new();
    let (exit, observed) = life.run(&mut supervisor, async {
        let (pid1, old) = match serving_generation(&life, home.path(), 1, &status, &admission, &ops, None).await {
            Ok(serving) => serving,
            Err(state) => return Err(format!(
                "first worker did not open {state}; last fixture record={:?}",
                records(home.path()).last(),
            )),
        };
        // Plan 5.3: each restart follows its generation's BACK.
        if !life.wait(ADMIT_WAIT, || backs(home.path(), 1) == 1).await {
            return Err(format!("worker {pid1} sent no BACK: {:?}", spawn_ops(home.path(), 1)));
        }
        let response = restart().await;
        if response.status() != StatusCode::OK {
            return Err(format!("first HTTP restart answered {}", response.status()));
        }
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
        if body["status"] != "restarting" || body["backend_pid"] != pid1 {
            return Err(format!("first HTTP restart body was {body}"));
        }
        let (pid2, fresh) = match serving_generation(&life, home.path(), 2, &status, &admission, &ops, Some(pid1)).await {
            Ok(serving) => serving,
            Err(state) => return Err(format!(
                "successor did not open after worker {pid1} {state}; last fixture record={:?}",
                records(home.path()).last(),
            )),
        };
        let signed_request = json!({
            "method": "POST", "raw_path": RESTART_PATH, "query_string": "", "body": "",
            "headers": json!([
                ["x-gobby-signed-payload", "fixture"],
                ["x-gobby-signed-nonce", "generation-2"],
                ["x-gobby-signed-mac", "fixture"],
            ]).to_string(),
            "budget_ms": 4500,
        });
        let stale = old.invoke("admit_managed_activation", signed_request.clone(), Instant::now() + OP_DEADLINE).await;
        let signed = fresh.invoke("admit_managed_activation", signed_request, Instant::now() + OP_DEADLINE).await;
        if !life.wait(ADMIT_WAIT, || backs(home.path(), 2) == 1).await {
            return Err(format!("worker {pid2} sent no BACK: {:?}", spawn_ops(home.path(), 2)));
        }
        let notice = fresh.invoke("restart_notice", json!({"notice":"back","timeout_seconds":"4"}), Instant::now() + OP_DEADLINE).await;
        let response = restart().await;
        let status = response.status();
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
        Ok((pid2, stale, signed, notice, status, body))
    }).await;
    assert!(exit.is_ok(), "supervisor failed: {exit:?}");
    assert!(
        observed.is_ok(),
        "{observed:?}; worker output: {:?}",
        *lock(&startup)
    );
    let (pid2, stale, signed, notice, status, body) = observed.unwrap();
    assert_eq!(stale, Err(OpError::Channel));
    assert_eq!(signed, Ok(json!({"admitted":true,"spawn":2})));
    assert_eq!(notice, Ok(json!({"queued":true,"spawn":2})));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "restarting");
    assert_eq!(body["backend_pid"], pid2);
    assert_eq!(frames(home.path(), 1, "admit_managed_activation"), 0);
    assert_eq!(frames(home.path(), 2, "admit_managed_activation"), 1);
    // BACK is sent exactly twice: once by each generation before its restart.
    assert_eq!(backs(home.path(), 1), 1);
    assert_eq!(backs(home.path(), 2), 1);
    assert_eq!(frames(home.path(), 2, "restart_notice"), 2);
}
