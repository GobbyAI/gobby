use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;

use gobby_core::bootstrap::RunMode;
use gobby_core::family::DegradedServices;
use gobby_core::recovery_step::{RecoveryRegistry, RecoverySlot};
use http_body_util::BodyExt;
use serde_json::Value;

use super::*;
use crate::front_door::worker_admission::AdmissionWriter;
use crate::periodic::{
    GroupStatus, LastResult, NativeFuture, NativeStep, NativeStop, Registry, steps,
};

#[derive(Debug)]
struct Wrapped(std::io::Error);

impl fmt::Display for Wrapped {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("client error (SendRequest)")
    }
}

impl Error for Wrapped {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

#[tokio::test]
async fn unavailable_names_the_supervisor_wait_reason() {
    let target = SocketAddr::from(([127, 0, 0, 1], 60987));
    let wait = "backend supervisor waiting on the lease lock held by admin lease request";
    let response = unavailable_waiting(target, BackendState::Starting, Some(wait));

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let body: Value = serde_json::from_slice(&body).expect("json body");
    assert_eq!(
        body,
        json!({
            "status": "unavailable",
            "backend": {"state": "starting", "target": "127.0.0.1:60987", "wait": wait},
        })
    );
}

#[tokio::test]
async fn bad_gateway_error_names_its_source_chain() {
    let cause = std::io::Error::other("connection closed before message completed");
    let target = SocketAddr::from(([127, 0, 0, 1], 60987));
    let response = bad_gateway(target, Wrapped(cause));

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let body: Value = serde_json::from_slice(&body).expect("json body");
    assert_eq!(
        body,
        json!({
            "status": "bad_gateway",
            "backend": {"target": "127.0.0.1:60987"},
            "error": "client error (SendRequest): connection closed before message completed",
        })
    );
}

fn periodic_registry(groups: &[&str]) -> Registry {
    let groups = steps::groups()
        .into_iter()
        .filter(|spec| groups.contains(&spec.group.as_str()))
        .collect();
    Registry::new(groups)
}

fn edit_group(registry: &Registry, group: &str, edit: impl FnOnce(&mut GroupStatus)) {
    let index = registry
        .groups()
        .iter()
        .position(|spec| spec.group == group)
        .expect("compiled group");
    registry.update(index, None, edit);
}

async fn json_body(response: Response<Body>) -> Value {
    let bytes = response.into_body().collect().await.expect("body");
    serde_json::from_slice(&bytes.to_bytes()).expect("health JSON")
}

async fn periodic_health(worker: bool, degraded: &DegradedServices, _registry: &Registry) -> Value {
    let (_writer, admission) = AdmissionWriter::new();
    let response = if worker {
        let worker_response = json_response(StatusCode::OK, json!({"status": "ok"}), false);
        with_admission_report(worker_response, &admission, degraded).await
    } else {
        unavailable_with_admission(
            SocketAddr::from(([127, 0, 0, 1], 60987)),
            BackendState::Starting,
            None,
            Some(admission.snapshot()),
        )
    };
    assert_eq!(
        response.status(),
        if worker {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        }
    );
    json_body(response).await
}

#[tokio::test]
async fn health_reports_withheld_groups_and_missing_owners() {
    let registry = periodic_registry(&["cron-tick", "service-health"]);
    edit_group(&registry, "cron-tick", |status| {
        status.withheld = Some("withheld:CronScheduler".to_owned());
    });
    edit_group(&registry, "service-health", |status| {
        status.withheld = Some("withheld:no_native_owner:graph-ping".to_owned());
    });
    let expected = json!({
        "cron-tick": "withheld:CronScheduler",
        "service-health": "withheld:no_native_owner:graph-ping",
    });
    let statuses = registry.statuses();
    assert_eq!(statuses.groups.len(), 2);
    for status in statuses.groups {
        assert_eq!(json!(status.withheld), expected[status.group.as_str()]);
    }

    for worker in [true, false] {
        let body = periodic_health(worker, &DegradedServices::default(), &registry).await;
        let report = &body["gdaemon"]["periodic"];
        assert_eq!(report["withheld"], expected, "worker={worker}");
        let missing = report["missing_owners"].as_array().expect("missing owners");
        if worker {
            assert!(missing.is_empty(), "worker owns the remaining entries");
        } else {
            assert!(missing.contains(&json!(RecoverySlot::CronScheduler.name())));
            assert!(missing.contains(&json!("service-health/graph-ping")));
            let names: Vec<_> = missing
                .iter()
                .map(|name| name.as_str().expect("compiled owner name"))
                .collect();
            let mut sorted_unique = names.clone();
            sorted_unique.sort_unstable();
            sorted_unique.dedup();
            assert_eq!(names, sorted_unique);
        }
    }
}

#[tokio::test]
async fn only_faults_mark_periodic_degraded() {
    let degraded = DegradedServices::default();
    degraded.mark("database_pool");
    for (group, reason, expected) in [
        (
            "cron-tick",
            "withheld:CronScheduler",
            json!(["database_pool", "periodic"]),
        ),
        (
            "service-health",
            "withheld:no_native_owner:graph-ping",
            json!(["database_pool", "periodic"]),
        ),
        ("cron-tick", "withheld:not_built", json!(["database_pool"])),
    ] {
        let registry = periodic_registry(&[group]);
        edit_group(&registry, group, |status| {
            status.withheld = Some(reason.to_owned());
        });
        assert_eq!(
            registry.statuses().groups[0].withheld.as_deref(),
            Some(reason)
        );

        let body = periodic_health(false, &degraded, &registry).await;
        assert_eq!(body["gdaemon"]["degraded"], expected, "{reason}");
    }

    let registry = periodic_registry(&["cron-tick"]);
    edit_group(&registry, "cron-tick", |status| {
        status.withheld = Some("withheld:CronScheduler".to_owned());
    });
    let body = periodic_health(true, &degraded, &registry).await;
    assert_eq!(
        body["gdaemon"]["periodic"]["withheld"]["cron-tick"],
        "withheld:CronScheduler"
    );
    assert_eq!(body["gdaemon"]["degraded"], json!(["database_pool"]));
}

async fn missing_inventory(
    registry: &Registry,
    _recovery: &RecoveryRegistry,
    mode: RunMode,
    platform: &str,
) -> Vec<Value> {
    let body = periodic_health(false, &DegradedServices::default(), registry).await;
    body["gdaemon"]["periodic"]["missing_owners"]
        .as_array()
        .unwrap_or_else(|| panic!("missing inventory for {mode:?} on {platform}"))
        .clone()
}

#[tokio::test]
async fn missing_owners_follow_mode_platform_and_native_bindings() {
    struct BoundStep;

    impl NativeStep for BoundStep {
        fn run(&self, _stop: NativeStop) -> NativeFuture {
            panic!("an inventory read must not execute its step");
        }
    }

    for (mode, platform) in [
        (RunMode::Hub, "unix"),
        (RunMode::Hub, "windows"),
        (RunMode::Node, "unix"),
        (RunMode::Node, "windows"),
    ] {
        let registry = periodic_registry(&["cron-tick", "hook-inbox-drain"]);
        let recovery = RecoveryRegistry::default();
        let cron_slot = json!(RecoverySlot::CronScheduler.name());
        let cron_step = json!("cron-tick/check-due-jobs");
        let hook_step = json!("hook-inbox-drain/hook-inbox-drain");
        let before = missing_inventory(&registry, &recovery, mode, platform).await;
        assert_eq!(before.contains(&cron_slot), mode == RunMode::Hub);
        assert_eq!(before.contains(&cron_step), mode == RunMode::Hub);
        assert!(before.contains(&hook_step), "unbound on {platform}");
        for slot in [
            RecoverySlot::CoreServices,
            RecoverySlot::SystemAutomationStart,
            RecoverySlot::NodeMachineLocalLifecycle,
            RecoverySlot::RecoveryReady,
        ] {
            assert!(!before.contains(&json!(slot.name())), "{slot:?}");
        }

        registry
            .bind_native("hook-inbox-drain", Arc::new(BoundStep))
            .expect("bind the real row's step");
        let after = missing_inventory(&registry, &recovery, mode, platform).await;
        let expected: Vec<_> = before
            .into_iter()
            .filter(|name| name != &hook_step)
            .collect();
        assert_eq!(after, expected, "binding removes only the bound name");
    }
}

#[tokio::test]
async fn periodic_diagnostics_exclude_registry_error_text() {
    const WORKER_REFUSAL: &str = "synthetic-worker-refusal-marker";
    const DATABASE_ERROR: &str = "synthetic-database-error-marker";
    const UNKNOWN_REASON: &str = "withheld:no_native_owner:synthetic-unknown-step";
    let registry = periodic_registry(&["cron-tick", "service-health"]);
    edit_group(&registry, "cron-tick", |status| {
        status.withheld = Some("withheld:CronScheduler".to_owned());
        status.refused = Some(format!("refused:{WORKER_REFUSAL}"));
        status.last_result = Some(LastResult {
            ok: false,
            error: Some(DATABASE_ERROR.to_owned()),
            timed_out: false,
            skipped_rest: false,
            counts: Default::default(),
        });
    });
    edit_group(&registry, "service-health", |status| {
        status.withheld = Some(UNKNOWN_REASON.to_owned());
    });
    let statuses = registry.statuses();
    let status = statuses.group("cron-tick").expect("compiled group");
    assert_eq!(status.refused, Some(format!("refused:{WORKER_REFUSAL}")));
    assert_eq!(
        status
            .last_result
            .as_ref()
            .and_then(|result| result.error.as_deref()),
        Some(DATABASE_ERROR)
    );

    for worker in [true, false] {
        let body = periodic_health(worker, &DegradedServices::default(), &registry).await;
        assert_eq!(
            body["gdaemon"]["periodic"]["withheld"],
            json!({
                "cron-tick": "withheld:CronScheduler",
                "service-health": "withheld:unknown_reason",
            })
        );
        let text = body.to_string();
        assert!(!text.contains(WORKER_REFUSAL));
        assert!(!text.contains(DATABASE_ERROR));
        assert!(!text.contains("synthetic-unknown-step"));
    }
}
