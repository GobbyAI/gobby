//! Compare read-point regressions against committed state shared by both legs.

use axum::http::{Method, StatusCode};
use bytes::Bytes;
use gobby_core::bootstrap::RouteBackend;
use gobby_daemon::front_door::compare::CompareLog;
use serde_json::{Value, json};

#[path = "compare_read_point/fixture.rs"]
mod fixture;
use fixture::*;

fn assert_read_log(record: &Value, method: &str, expected: &str, native: Value, proxy: Value) {
    assert_eq!(record["method"], method);
    assert_eq!(record["native_status"], native, "native response status");
    assert_eq!(record["proxied_status"], proxy, "proxied response status");
    assert_eq!(record["outcome"], expected, "compare outcome");
    if expected == "unstable" {
        assert_eq!(
            record["detail"],
            Value::Null,
            "unstable carries no diff detail"
        );
    }
}

fn count(events: &[Event], needle: Event) -> usize {
    events.iter().filter(|event| **event == needle).count()
}

fn assert_pair(events: &[Event], method: &Method, after: i64, writes: usize) {
    assert_eq!(count(events, Event::NativeRead), 1);
    assert_eq!(count(events, Event::ProxyRead), 1);
    assert_eq!(count(events, Event::ProbeCall), 2);
    assert_eq!(count(events, Event::WriteCommitted), writes);
    let sample = |revision| Event::Sample {
        project: PROJECT.into(),
        object: "seed".into(),
        verified_cookie: false,
        revision,
    };
    assert_eq!(
        events.first(),
        Some(&Event::ProbeCall),
        "first probe before either leg"
    );
    assert_eq!(events.get(1), Some(&sample(REVISION)));
    assert_eq!(events.get(2), Some(&Event::NativeRead));
    assert!(
        events[3..3 + writes]
            .iter()
            .all(|event| *event == Event::WriteCommitted)
    );
    assert_eq!(events.get(3 + writes), Some(&Event::ProxyRead));
    if *method == Method::GET {
        assert_eq!(events.get(4 + writes), Some(&Event::NativeBody));
    }
    assert_eq!(
        &events[events.len() - 2..],
        &[Event::ProbeCall, sample(after)]
    );
}

#[tokio::test]
async fn write_between_get_legs_is_unstable() {
    let h = Harness::new(Options {
        barrier: true,
        ..Options::default()
    })
    .await;
    let answer = h
        .between_reads(Method::GET, h.fixture.write(Write::Update))
        .await;
    assert_eq!(
        answer,
        (StatusCode::OK, Bytes::from_static(AFTER.as_bytes()))
    );
    let events = h.fixture.events();
    let stable = h.between_reads(Method::GET, async {}).await;
    assert_eq!(stable, answer);
    h.assert_private_log();
    let log = h.log();
    assert_eq!(log.len(), 2);
    assert_read_log(&log[0], "GET", "unstable", json!(200), json!(200));
    assert_read_log(&log[1], "GET", "match", json!(200), json!(200));
    assert_pair(&events, &Method::GET, REVISION + 1, 1);
    assert_eq!(
        count(&h.fixture.events()[events.len()..], Event::NativeRead),
        1
    );
    assert_eq!(
        count(&h.fixture.events()[events.len()..], Event::ProxyRead),
        1
    );
}

#[tokio::test]
async fn head_uses_the_same_read_point() {
    let h = Harness::new(Options {
        barrier: true,
        ..Options::default()
    })
    .await;
    assert_eq!(
        h.between_reads(Method::HEAD, h.fixture.write(Write::Update))
            .await,
        (StatusCode::OK, Bytes::new()),
    );
    h.assert_private_log();
    assert_read_log(&h.log()[0], "HEAD", "unstable", json!(200), json!(200));
    assert_pair(&h.fixture.events(), &Method::HEAD, REVISION + 1, 1);
}

#[tokio::test]
async fn equal_replies_with_a_moved_point_are_unstable() {
    let h = Harness::new(Options {
        barrier: true,
        equal_replies: true,
        ..Options::default()
    })
    .await;
    assert_eq!(
        h.between_reads(Method::GET, h.fixture.write(Write::Update))
            .await,
        (StatusCode::OK, Bytes::from_static(BEFORE.as_bytes())),
    );
    h.assert_private_log();
    assert_read_log(&h.log()[0], "GET", "unstable", json!(200), json!(200));
    assert_pair(&h.fixture.events(), &Method::GET, REVISION + 1, 1);
}

#[tokio::test]
async fn unavailable_probe_does_not_prove_parity() {
    let mut outcomes = Vec::new();
    let mut details = Vec::new();
    for (label, probe, divergent) in [
        ("failed on equal replies", ProbeMode::Error, false),
        ("failed on divergent replies", ProbeMode::Error, true),
        ("invocation panic", ProbeMode::PanicOnCall, false),
        ("poll panic", ProbeMode::PanicInFuture, false),
        ("second sample missing", ProbeMode::MissingSecond, false),
    ] {
        let h = Harness::new(Options {
            probe,
            barrier: divergent,
            ..Options::default()
        })
        .await;
        let (answer, body) = if divergent {
            (
                h.between_reads(Method::GET, h.fixture.write(Write::Update))
                    .await,
                AFTER,
            )
        } else {
            (h.compare(Method::GET, ITEM).await, BEFORE)
        };
        assert_eq!(
            answer,
            (StatusCode::OK, Bytes::from_static(body.as_bytes()))
        );
        assert_eq!(count(&h.fixture.events(), Event::NativeRead), 1);
        assert_eq!(count(&h.fixture.events(), Event::ProxyRead), 1);
        h.assert_private_log();
        let log = h.log();
        assert_eq!(log.len(), 1);
        details.push(log[0]["detail"].clone());
        outcomes.push((label, log[0]["outcome"].clone()));
    }
    assert_eq!(
        outcomes,
        [
            ("failed on equal replies", json!("unstable")),
            ("failed on divergent replies", json!("unstable")),
            ("invocation panic", json!("unstable")),
            ("poll panic", json!("unstable")),
            ("second sample missing", json!("unstable")),
        ]
    );
    assert_eq!(details, vec![Value::Null; 5]);
}

#[tokio::test]
async fn refused_or_noncompare_requests_never_probe() {
    let h = Harness::new(Options::default()).await;
    for (backend, path, credential, outcome, native, proxy) in [
        (
            RouteBackend::Compare,
            ITEM,
            Credential::None,
            Some((401, "diff")),
            0,
            1,
        ),
        (
            RouteBackend::Compare,
            UNSCOPED,
            Credential::Confined,
            Some((403, "diff")),
            0,
            1,
        ),
        (RouteBackend::Compare, DECLINED, Credential::Key, None, 0, 1),
        (RouteBackend::Proxy, ITEM, Credential::Key, None, 0, 1),
        (RouteBackend::Native, ITEM, Credential::Key, None, 1, 0),
    ] {
        let events = h.fixture.events().len();
        let records = h.log().len();
        assert_eq!(
            h.request(backend, Method::GET, path, credential).await,
            (StatusCode::OK, Bytes::from_static(BEFORE.as_bytes())),
        );
        let events = h.fixture.events()[events..].to_vec();
        assert_eq!(count(&events, Event::ProbeCall), 0, "{backend:?} {path}");
        assert_eq!(count(&events, Event::NativeRead), native);
        assert_eq!(count(&events, Event::ProxyRead), proxy);
        let log = h.log();
        let expected = match outcome {
            Some((status, label)) => {
                assert_read_log(&log[records], "GET", label, json!(status), json!(200));
                1
            }
            None => 0,
        };
        assert_eq!(log.len() - records, expected);
    }
    let events = h.fixture.events().len();
    assert_eq!(
        h.compare(Method::POST, WRITE).await,
        (StatusCode::CREATED, Bytes::from_static(ACK.as_bytes())),
    );
    assert_eq!(
        &h.fixture.events()[events..],
        &[Event::ProxyWrite, Event::WriteCommitted, Event::VerifyWrite],
    );
    assert_eq!(
        h.log().last().expect("mutation record")["outcome"],
        "verified"
    );
}

#[tokio::test]
async fn read_point_never_masks_leg_failure() {
    for native in [NativeMode::BrokenBody, NativeMode::Panic, NativeMode::Reply] {
        let h = Harness::new(Options {
            native,
            barrier: true,
            proxy_down: true,
            ..Options::default()
        })
        .await;
        let answer = h
            .between_reads(Method::GET, h.fixture.write(Write::Update))
            .await;
        assert_eq!(answer.0, StatusCode::SERVICE_UNAVAILABLE);
        let log = h.log();
        assert_read_log(&log[0], "GET", "skipped", Value::Null, Value::Null);
        assert_eq!(log[0]["detail"], "backend_unavailable");
        h.assert_private_log();
    }
    for (native, native_status, detail) in [
        (NativeMode::BrokenBody, json!(200), "body"),
        (NativeMode::Panic, Value::Null, "panic"),
    ] {
        for probe in [
            ProbeMode::Stable,
            ProbeMode::Error,
            ProbeMode::MissingSecond,
        ] {
            let h = Harness::new(Options {
                native,
                probe,
                barrier: true,
                ..Options::default()
            })
            .await;
            assert_eq!(
                h.between_reads(Method::GET, h.fixture.write(Write::Update))
                    .await,
                (StatusCode::OK, Bytes::from_static(AFTER.as_bytes())),
            );
            let log = h.log();
            assert_read_log(
                &log[0],
                "GET",
                "native_error",
                native_status.clone(),
                json!(200),
            );
            assert_eq!(log[0]["detail"], detail);
            h.assert_private_log();
        }
    }
}

#[test]
fn report_lists_unstable_and_requires_real_positive_evidence() {
    use super::{Command, append_line};

    let mut observed = Vec::new();
    for (outcomes, known) in [
        (&["unstable"][..], None),
        (&["unstable", "match"], Some("match")),
        (&["unstable", "verified"], Some("verified")),
        (&["unstable", "match", "diff"], Some("diff")),
    ] {
        let home = tempfile::tempdir().expect("report home");
        let _log = CompareLog::open(home.path()).expect("empty compare log");
        for &outcome in outcomes {
            append_line(
                home.path(),
                &json!({
                    "ts": 100, "family": FAMILY, "method": "GET", "path": ITEM,
                    "native_status": 200, "proxied_status": 200, "detail": null, "outcome": outcome,
                })
                .to_string(),
            );
        }
        let output = Command::cargo_bin("gdaemon")
            .expect("gdaemon binary")
            .env("GOBBY_HOME", home.path())
            .arg("compare-report")
            .output()
            .expect("run compare-report");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        observed.push((
            known,
            output.status.code(),
            report["families"][FAMILY].clone(),
        ));
    }
    assert_eq!(
        observed,
        [
            (None, Some(1), json!({"unstable": 1})),
            (Some("match"), Some(0), json!({"unstable": 1, "match": 1})),
            (
                Some("verified"),
                Some(0),
                json!({"unstable": 1, "verified": 1})
            ),
            (
                Some("diff"),
                Some(1),
                json!({"unstable": 1, "match": 1, "diff": 1})
            ),
        ]
    );
}

#[tokio::test]
async fn committed_delete_moves_read_point() {
    let h = Harness::new(Options {
        barrier: true,
        equal_replies: true,
        ..Options::default()
    })
    .await;
    let answer = h
        .between_reads(Method::GET, h.fixture.write(Write::Delete))
        .await;
    assert_eq!(
        answer,
        (StatusCode::OK, Bytes::from_static(BEFORE.as_bytes()))
    );
    assert!(h.fixture.select(PROJECT, "seed").await.body.is_none());
    h.assert_private_log();
    assert_read_log(&h.log()[0], "GET", "unstable", json!(200), json!(200));
    assert_pair(&h.fixture.events(), &Method::GET, REVISION + 1, 1);
}

#[tokio::test]
async fn cache_refresh_moves_fixture_point() {
    let h = Harness::new(Options {
        barrier: true,
        cache: true,
        ..Options::default()
    })
    .await;
    let answer = h
        .between_reads(Method::GET, async {
            h.fixture.write(Write::Update).await;
            assert_eq!(
                h.fixture.projection(PROJECT, "seed").await.revision,
                REVISION
            );
            h.fixture.refresh().await;
            assert_eq!(
                h.fixture.projection(PROJECT, "seed").await.revision,
                REVISION + 1
            );
        })
        .await;
    assert_eq!(
        answer,
        (StatusCode::OK, Bytes::from_static(AFTER.as_bytes()))
    );
    h.assert_private_log();
    assert_read_log(&h.log()[0], "GET", "unstable", json!(200), json!(200));
    assert_pair(&h.fixture.events(), &Method::GET, REVISION + 1, 1);
}

#[tokio::test]
async fn concurrent_proxied_write_moves_read_point() {
    let h = Harness::new(Options {
        barrier: true,
        ..Options::default()
    })
    .await;
    let read = h
        .between_reads(Method::GET, async {
            assert_eq!(
                h.compare(Method::POST, WRITE).await,
                (StatusCode::CREATED, Bytes::from_static(ACK.as_bytes())),
            );
        })
        .await;
    assert_eq!(read, (StatusCode::OK, Bytes::from_static(AFTER.as_bytes())));
    let mut events = h.fixture.events();
    assert_eq!(count(&events, Event::ProxyWrite), 1);
    assert_eq!(count(&events, Event::VerifyWrite), 1);
    assert_eq!(count(&events, Event::NativeWrite), 0);
    h.assert_private_log();
    let log = h.log();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0]["outcome"], "verified");
    assert_read_log(&log[1], "GET", "unstable", json!(200), json!(200));
    events.retain(|event| !matches!(event, Event::ProxyWrite | Event::VerifyWrite));
    assert_pair(&events, &Method::GET, REVISION + 1, 1);
}

#[tokio::test]
async fn confined_probe_reads_only_its_verified_project() {
    let h = Harness::new(Options::default()).await;
    let compare = h
        .request(
            RouteBackend::Compare,
            Method::GET,
            FOREIGN,
            Credential::Confined,
        )
        .await;
    assert_eq!(
        compare,
        (StatusCode::OK, Bytes::from_static(FOREIGN_BODY.as_bytes()))
    );
    let native = h
        .request(
            RouteBackend::Native,
            Method::GET,
            FOREIGN,
            Credential::Confined,
        )
        .await;
    assert_eq!(native.0, StatusCode::NOT_FOUND);
    assert!(
        !native
            .1
            .windows(b"payload-sentinel".len())
            .any(|bytes| bytes == b"payload-sentinel")
    );
    let log = h.log();
    assert_eq!(log.len(), 1);
    assert_read_log(&log[0], "GET", "diff", json!(404), json!(200));
    h.assert_private_log();
    let events = h.fixture.events();
    assert_eq!(count(&events, Event::NativeRead), 2);
    assert_eq!(count(&events, Event::ProxyRead), 1);
    assert_eq!(count(&events, Event::WriteCommitted), 0);
    let sample = Event::Sample {
        project: PROJECT.into(),
        object: "foreign".into(),
        verified_cookie: true,
        revision: REVISION,
    };
    assert_eq!(
        count(&events, Event::ProbeCall),
        2,
        "only the Compare read samples"
    );
    assert_eq!(
        count(&events, sample),
        2,
        "both samples use the verified project and object selector"
    );
}

#[tokio::test]
async fn value_returning_to_prior_state_is_unstable() {
    let h = Harness::new(Options {
        barrier: true,
        ..Options::default()
    })
    .await;
    let read = h
        .between_reads(Method::GET, async {
            h.fixture.write(Write::InsertTransient).await;
            let inserted = h.fixture.select(PROJECT, "transient").await;
            assert_eq!(inserted.body.as_deref(), Some(AFTER));
            assert_eq!(inserted.revision, REVISION + 1);
            h.fixture.write(Write::DeleteTransient).await;
        })
        .await;
    assert_eq!(
        read,
        (StatusCode::OK, Bytes::from_static(BEFORE.as_bytes()))
    );
    let deleted = h.fixture.select(PROJECT, "transient").await;
    assert!(deleted.body.is_none());
    assert_eq!(deleted.revision, REVISION + 2);
    h.assert_private_log();
    assert_read_log(&h.log()[0], "GET", "unstable", json!(200), json!(200));
    assert_pair(&h.fixture.events(), &Method::GET, REVISION + 2, 2);
}

#[tokio::test]
async fn unauthenticated_compare_get_never_probes() {
    let configured = Harness::new(Options::default()).await;
    let off = Harness::new(Options {
        probe: ProbeMode::Off,
        ..Options::default()
    })
    .await;
    let mut results = Vec::new();
    for h in [&configured, &off] {
        assert_eq!(
            h.request(RouteBackend::Compare, Method::GET, PUBLIC, Credential::None)
                .await,
            (StatusCode::OK, Bytes::from_static(BEFORE.as_bytes())),
        );
        let events = h.fixture.events();
        assert_eq!(
            count(&events, Event::ProbeCall),
            0,
            "public GET never calls the hook"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Sample { .. }))
        );
        assert_eq!(count(&events, Event::NativeRead), 1);
        assert_eq!(count(&events, Event::ProxyRead), 1);
        h.assert_private_log();
        let log = h.log();
        assert_eq!(log.len(), 1);
        results.push((
            log[0]["native_status"].clone(),
            log[0]["proxied_status"].clone(),
            log[0]["outcome"].clone(),
        ));
    }
    assert_eq!(
        results,
        [
            (json!(200), json!(200), json!("match")),
            (json!(200), json!(200), json!("match"))
        ]
    );
}
