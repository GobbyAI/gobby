use super::*;
use axum::http::{Response, header::CONTENT_TYPE, request::Parts};
use gobby_core::admission::{InternalCallError, OutboundRequest};
use std::sync::atomic::AtomicUsize;

const PATH: &str = "/api/admin/metrics";
const FORMAT: &str = "text/plain; version=1.0.0; charset=utf-8";
const PRIVATE: &str = "private-python-project-fixture";
const WORKER: &str = concat!(
    "# TYPE automation_events_total counter\n",
    "automation_events_total{component=\"cron\",outcome=\"fired\",project=\"private-python-project-fixture\",deployment_hint=\"private-deployment-fixture\"} 5\n",
    "automation_events_total{component=\"cron\",outcome=\"fired\",project=\"second-private-fixture\"} 3\n",
    "# TYPE background_tasks_active gauge\n",
    "background_tasks_active 2\n",
    "# TYPE memory_saves_succeeded_total counter\n",
    "memory_saves_succeeded_total 42\n",
    "# TYPE arbitrary_worker_series gauge\n",
    "arbitrary_worker_series 3\n",
);
const RULE_SECONDS: &str = "rule_evaluation_duration_seconds";
const PYTHON_BOUNDS: [&str; 14] = [
    "0.005", "0.01", "0.025", "0.05", "0.1", "0.25", "0.5", "1.0", "2.5", "5.0", "10.0", "30.0",
    "60.0", "300.0",
];

enum WorkerReply {
    Text(String),
    NeverReady,
    Unavailable,
}

struct Worker {
    reply: WorkerReply,
    calls: AtomicUsize,
}

impl Worker {
    fn new(reply: WorkerReply) -> Arc<Self> {
        Arc::new(Self {
            reply,
            calls: AtomicUsize::new(0),
        })
    }
}

impl InternalCall for Worker {
    fn forward<'a>(
        &'a self,
        _inbound: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async move {
            assert_eq!(outbound.method, Method::GET);
            assert_eq!(outbound.path, PATH);
            assert!(outbound.query.is_none());
            self.calls.fetch_add(1, Ordering::Relaxed);
            match &self.reply {
                WorkerReply::Text(text) => Ok(Response::builder()
                    .header(CONTENT_TYPE, FORMAT)
                    .body(Body::from(text.clone()))
                    .expect("fixture response")),
                WorkerReply::NeverReady => std::future::pending().await,
                WorkerReply::Unavailable => Err(InternalCallError::Unavailable),
            }
        })
    }
}

fn metric(body: &str, series: &str) -> Result<f64> {
    let mut matches = body.lines().filter_map(|line| {
        line.strip_prefix(series)
            .and_then(|sample| sample.strip_prefix(' '))
    });
    let value = matches
        .next()
        .with_context(|| format!("missing {series}"))?;
    assert!(matches.next().is_none(), "duplicate {series}");
    Ok(value.parse()?)
}

pub(super) fn assert_recorded_response(case: &Case, reply: &Reply) {
    let recorded = &case.fixture["response"];
    assert_eq!(
        recorded["status"].as_u64(),
        Some(u64::from(reply.status.as_u16()))
    );
    assert_eq!(
        recorded["headers"]["content-type"].as_str(),
        reply.headers[CONTENT_TYPE].to_str().ok(),
    );
}

#[tokio::test]
async fn merges_native_and_python_series_once_after_privacy_filtering() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let worker = Worker::new(WorkerReply::Text(WORKER.to_owned()));
    let door = ObsDoor::with_metrics(&db, true, true, Some(worker.clone())).await?;
    Telemetry::global().inc_counter(
        "automation_events_total",
        &[("component", "cron"), ("outcome", "fired")],
        7,
    );
    Telemetry::global().set_gauge("background_tasks_active", &[], 1.0);

    let cookie = format!("gobby_session={TOKEN}");
    let case = Case::load("obs_admin_metrics_operator".to_owned())?;
    let reply = door.get(PATH, Some(&cookie)).await?;
    assert_recorded_response(&case, &reply);
    let body = std::str::from_utf8(&reply.bytes)?;
    assert_eq!(
        body.lines()
            .filter(|line| *line == "# TYPE automation_events_total counter")
            .count(),
        1
    );
    assert_eq!(
        metric(
            body,
            "automation_events_total{component=\"cron\",outcome=\"fired\"}"
        )?,
        15.0
    );
    assert_eq!(metric(body, "background_tasks_active")?, 1.0);
    assert_eq!(metric(body, "memory_saves_succeeded_total")?, 42.0);
    assert!(!body.contains(PRIVATE));
    assert!(!body.contains("second-private-fixture"));
    assert!(!body.contains("private-deployment-fixture"));
    assert!(!body.contains("arbitrary_worker_series"));
    assert_eq!(worker.calls.load(Ordering::Relaxed), 1);
    Ok(())
}

async fn scrape_with_worker_fault(worker_reply: WorkerReply) -> Result<usize> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let cookie = format!("gobby_session={TOKEN}");
    Telemetry::global().set_gauge("background_tasks_active", &[], 1.0);
    let worker = Worker::new(worker_reply);
    let door = ObsDoor::with_metrics(&db, true, true, Some(worker.clone())).await?;
    let reply = tokio::time::timeout(Duration::from_secs(4), door.get(PATH, Some(&cookie)))
        .await
        .context("worker scrape exceeded the test deadline")??;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.headers[CONTENT_TYPE], FORMAT);
    let body = std::str::from_utf8(&reply.bytes)?;
    assert_eq!(metric(body, "background_tasks_active")?, 1.0);
    assert!(!body.contains(PRIVATE));
    Ok(worker.calls.load(Ordering::Relaxed))
}

#[tokio::test]
async fn keeps_native_metrics_when_the_worker_is_invalid() -> Result<()> {
    let calls = scrape_with_worker_fault(WorkerReply::Text(
        "daemon_uptime_seconds{session=\"private-python-project-fixture\" 42\n".to_owned(),
    ))
    .await?;
    assert_eq!(calls, 1);
    Ok(())
}

#[tokio::test]
async fn keeps_native_metrics_when_the_worker_is_slow() -> Result<()> {
    assert_eq!(scrape_with_worker_fault(WorkerReply::NeverReady).await?, 1);
    Ok(())
}

#[tokio::test]
async fn keeps_native_metrics_when_the_worker_is_unavailable() -> Result<()> {
    assert_eq!(scrape_with_worker_fault(WorkerReply::Unavailable).await?, 1);
    Ok(())
}

async fn scrape_with_gate(metrics: bool, prometheus: bool, case_name: &str) -> Result<usize> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let cookie = format!("gobby_session={TOKEN}");
    Telemetry::global().set_gauge("background_tasks_active", &[], 1.0);
    let worker = Worker::new(WorkerReply::Text(WORKER.to_owned()));
    let door = ObsDoor::with_metrics(&db, metrics, prometheus, Some(worker.clone())).await?;
    let authenticated = !metrics || !prometheus;
    let reply = door
        .get(PATH, authenticated.then_some(cookie.as_str()))
        .await?;
    assert_recorded_response(&Case::load(case_name.to_owned())?, &reply);
    if authenticated {
        assert!(!std::str::from_utf8(&reply.bytes)?.contains("background_tasks_active"));
    } else {
        assert_eq!(reply.json()?["code"], "missing_auth");
    }
    Ok(worker.calls.load(Ordering::Relaxed))
}

#[tokio::test]
async fn disabled_metrics_prevents_a_worker_scrape() -> Result<()> {
    let calls = scrape_with_gate(false, true, "obs_admin_metrics_metrics_off").await?;
    assert_eq!(calls, 0);
    Ok(())
}

#[tokio::test]
async fn disabled_prometheus_prevents_a_worker_scrape() -> Result<()> {
    let calls = scrape_with_gate(true, false, "obs_admin_metrics_prometheus_off").await?;
    assert_eq!(calls, 0);
    Ok(())
}

#[tokio::test]
async fn missing_auth_prevents_a_worker_scrape() -> Result<()> {
    let calls = scrape_with_gate(true, true, "obs_admin_metrics_none").await?;
    assert_eq!(calls, 0);
    Ok(())
}

#[tokio::test]
async fn retains_native_metrics_when_the_worker_exceeds_the_response_limit() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    Telemetry::global().set_gauge("background_tasks_active", &[], 1.0);
    let body = format!("{WORKER}# {}\n", "x".repeat(4 * 1024 * 1024));
    let worker = Worker::new(WorkerReply::Text(body));
    let door = ObsDoor::with_metrics(&db, true, true, Some(worker.clone())).await?;
    let cookie = format!("gobby_session={TOKEN}");
    let reply = door.get(PATH, Some(&cookie)).await?;
    assert_eq!(reply.status, StatusCode::OK);
    let body = std::str::from_utf8(&reply.bytes)?;
    assert_eq!(metric(body, "background_tasks_active")?, 1.0);
    assert!(!body.contains("memory_saves_succeeded_total"));
    assert_eq!(worker.calls.load(Ordering::Relaxed), 1);
    Ok(())
}

fn worker_histogram(bounds: &[&str]) -> Result<String> {
    use std::fmt::Write;

    let mut text = format!("# TYPE {RULE_SECONDS} histogram\n");
    for le in bounds {
        let count = u8::from(le.parse::<f64>()? >= 0.02);
        writeln!(
            text,
            "{RULE_SECONDS}_bucket{{le=\"{le}\",result=\"allow\",rule=\"{PRIVATE}\"}} {count}"
        )?;
    }
    writeln!(
        text,
        "{RULE_SECONDS}_bucket{{le=\"+Inf\",result=\"allow\",rule=\"{PRIVATE}\"}} 1"
    )?;
    writeln!(
        text,
        "{RULE_SECONDS}_count{{result=\"allow\",rule=\"{PRIVATE}\"}} 1"
    )?;
    writeln!(
        text,
        "{RULE_SECONDS}_sum{{result=\"allow\",rule=\"{PRIVATE}\"}} 0.02"
    )?;
    Ok(text)
}

struct Histogram {
    count: f64,
    first_bucket: f64,
    third_bucket: f64,
    sum: f64,
}

async fn scrape_histogram(bounds: &[&str]) -> Result<Histogram> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    Telemetry::global().observe_histogram(RULE_SECONDS, &[("result", "allow")], 0.003);
    let cookie = format!("gobby_session={TOKEN}");

    let worker = Worker::new(WorkerReply::Text(worker_histogram(bounds)?));
    let door = ObsDoor::with_metrics(&db, true, true, Some(worker.clone())).await?;
    let reply = door.get(PATH, Some(&cookie)).await?;
    assert_eq!(reply.status, StatusCode::OK);
    let body = std::str::from_utf8(&reply.bytes)?;
    let count = metric(body, &format!("{RULE_SECONDS}_count{{result=\"allow\"}}"))?;
    let bucket = |le| {
        metric(
            body,
            &format!("{RULE_SECONDS}_bucket{{le=\"{le}\",result=\"allow\"}}"),
        )
    };
    assert_eq!(bucket("+Inf")?, count);
    assert!(!body.contains(PRIVATE));
    assert_eq!(worker.calls.load(Ordering::Relaxed), 1);
    Ok(Histogram {
        count,
        first_bucket: bucket("0.005")?,
        third_bucket: bucket("0.025")?,
        sum: metric(body, &format!("{RULE_SECONDS}_sum{{result=\"allow\"}}"))?,
    })
}

#[tokio::test]
async fn sums_compatible_histogram_buckets() -> Result<()> {
    let histogram = scrape_histogram(&PYTHON_BOUNDS).await?;
    assert_eq!(histogram.count, 2.0);
    assert_eq!(histogram.first_bucket, 1.0);
    assert_eq!(histogram.third_bucket, 2.0);
    assert!((histogram.sum - 0.023).abs() < 1e-12);
    Ok(())
}

#[tokio::test]
async fn retains_native_histogram_with_incompatible_worker_bounds() -> Result<()> {
    let histogram = scrape_histogram(&PYTHON_BOUNDS[..2]).await?;
    assert_eq!(histogram.count, 1.0);
    assert_eq!(histogram.first_bucket, 1.0);
    assert_eq!(histogram.third_bucket, 1.0);
    assert!((histogram.sum - 0.003).abs() < 1e-12);
    Ok(())
}

struct OwnerObservation {
    current: Value,
    exported: Reply,
    worker_calls: usize,
}

async fn observe_metrics_owner(owner: Option<gobby_obs::MetricsOwner>) -> Result<OwnerObservation> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let python_snapshot = json!({
        "counters": {"memory_saves_succeeded_total": {"value": 5, "labels": {}}},
        "gauges": {},
        "histograms": {},
        "uptime_seconds": 3600,
    });
    db.client
        .execute(
            "INSERT INTO metric_snapshots (timestamp, metrics_json) VALUES (now(), $1)",
            &[&python_snapshot],
        )
        .await?;
    Telemetry::global().set_gauge("background_tasks_active", &[], 1.0);
    let python = Worker::new(WorkerReply::Text(WORKER.to_owned()));
    let door = ObsDoor::with_metrics_owner(&db, true, true, Some(python.clone()), owner).await?;
    let cookie = format!("gobby_session={TOKEN}");
    let current = door.get("/api/metrics/current", Some(&cookie)).await?;
    let exported = door.get(PATH, Some(&cookie)).await?;
    assert_eq!(current.status, StatusCode::OK);
    Ok(OwnerObservation {
        current: current.json()?,
        exported,
        worker_calls: python.calls.load(Ordering::Relaxed),
    })
}

#[tokio::test]
async fn native_metrics_owner_ignores_the_python_snapshot_and_scrape() -> Result<()> {
    let observation = observe_metrics_owner(Some(gobby_obs::MetricsOwner::Native)).await?;
    assert!(
        observation.current["counters"]
            .get("memory_saves_succeeded_total")
            .is_none()
    );
    assert_eq!(
        observation.current["gauges"]["background_tasks_active"]["value"].as_f64(),
        Some(1.0)
    );
    assert_eq!(observation.exported.status, StatusCode::OK);
    let exported = std::str::from_utf8(&observation.exported.bytes)?;
    assert!(!exported.contains("memory_saves_succeeded_total"));
    assert_eq!(metric(exported, "background_tasks_active")?, 1.0);
    assert_eq!(observation.worker_calls, 0);
    Ok(())
}

#[tokio::test]
async fn default_metrics_owner_retains_the_python_snapshot_and_scrape() -> Result<()> {
    let observation = observe_metrics_owner(None).await?;
    assert_eq!(
        observation.current["counters"]["memory_saves_succeeded_total"]["value"],
        5
    );
    assert_eq!(
        observation.current["gauges"]["background_tasks_active"]["value"].as_f64(),
        Some(1.0)
    );
    assert_eq!(observation.exported.status, StatusCode::OK);
    let exported = std::str::from_utf8(&observation.exported.bytes)?;
    assert_eq!(metric(exported, "memory_saves_succeeded_total")?, 42.0);
    assert_eq!(metric(exported, "background_tasks_active")?, 1.0);
    assert_eq!(observation.worker_calls, 1);
    Ok(())
}
