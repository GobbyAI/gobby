use std::collections::VecDeque;
use std::convert::Infallible;
use std::future::pending;
use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

use super::{MachineList, WaitError, WaitPolicy, wait_for_connection};

fn machines(rows: &[Value]) -> MachineList {
    serde_json::from_value(json!({"machines": rows})).unwrap()
}

fn policy() -> WaitPolicy {
    WaitPolicy {
        poll_interval: Duration::from_secs(2),
        connect_timeout: Duration::from_secs(5),
        converge_timeout: Duration::from_secs(12),
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_node_can_converge_past_its_initial_connection_deadline() {
    let id = Uuid::from_u128(1);
    let unrelated = json!({"id": Uuid::from_u128(2), "connected": true});
    let moving = json!({
        "id": id,
        "connected": false,
        "refusal": {"reason": "node_too_old", "message": "Old contract", "at": "2026-12-30T00:00:00Z"},
        "target_release": "1.2.3"
    });
    let connected =
        json!({"id": id, "connected": true, "node_version": "1.2.3", "hostname": "test-node"});
    let mut polls = VecDeque::from([
        machines(&[unrelated]),
        machines(std::slice::from_ref(&moving)),
        machines(&[]),
        machines(&[moving]),
        machines(&[connected]),
    ]);
    let mut announced = Vec::new();

    let matched = wait_for_connection(
        id,
        policy(),
        async || Ok::<_, Infallible>(polls.pop_front().unwrap()),
        |target| announced.push(target.to_owned()),
    )
    .await
    .unwrap();
    assert_eq!(matched.id, id);
    assert_eq!(matched.hostname.as_deref(), Some("test-node"));
    assert_eq!(matched.node_version.as_deref(), Some("1.2.3"));
    assert_eq!(announced, ["1.2.3"]);
}

#[tokio::test(start_paused = true)]
async fn a_refusal_with_no_target_returns_the_hubs_reason() {
    let id = Uuid::from_u128(1);
    let error = wait_for_connection(
        id,
        policy(),
        async || {
            Ok::<_, Infallible>(machines(&[json!({
                "id": id,
                "connected": false,
                "refusal": {"message": "No published compatible version"},
                "target_release": null
            })]))
        },
        |_| panic!("a target was announced for a terminal refusal"),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, WaitError::Refused { message } if message == "No published compatible version")
    );
}

#[tokio::test(start_paused = true)]
async fn the_connection_deadline_also_bounds_an_in_flight_poll() {
    let started = tokio::time::Instant::now();
    let error = wait_for_connection(
        Uuid::from_u128(1),
        policy(),
        async || pending::<Result<MachineList, Infallible>>().await,
        |_| panic!("a target was announced without a hub response"),
    )
    .await
    .unwrap_err();
    assert_eq!(started.elapsed(), policy().connect_timeout);
    assert!(matches!(error, WaitError::TimedOut { last_refusal: None }));
}

#[tokio::test(start_paused = true)]
async fn convergence_uses_one_deadline_and_retains_the_last_refusal() {
    let started = tokio::time::Instant::now();
    let id = Uuid::from_u128(1);
    let error = wait_for_connection(
        id,
        policy(),
        async || {
            Ok::<_, Infallible>(machines(&[json!({
                "id": id,
                "connected": false,
                "refusal": {"message": "Waiting for the update"},
                "target_release": "1.2.3"
            })]))
        },
        |_| {},
    )
    .await
    .unwrap_err();
    assert_eq!(started.elapsed(), policy().converge_timeout);
    assert!(matches!(
        error,
        WaitError::TimedOut { last_refusal: Some(message) } if message == "Waiting for the update"
    ));
}
