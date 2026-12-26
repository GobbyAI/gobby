use super::*;
use axum::http::{Response, header::CONTENT_TYPE, request::Parts};
use gobby_core::admission::{InternalCallError, OutboundRequest};
use std::sync::atomic::AtomicUsize;

const PATH: &str = "/api/admin/metrics";
const FORMAT: &str = "text/plain; version=1.0.0; charset=utf-8";
const PRIVATE: &str = "private-python-project-fixture";
const WORKER: &str = concat!(
    "# TYPE automation_events_total counter\n",
    "automation_events_total{component=\"cron\",outcome=\"fired\",project=\"private-python-project-fixture\"} 5\n",
    "automation_events_total{component=\"cron\",outcome=\"fired\",project=\"second-private-fixture\"} 3\n",
    "# TYPE background_tasks_active gauge\n",
    "background_tasks_active 2\n",
    "# TYPE memory_saves_succeeded_total counter\n",
    "memory_saves_succeeded_total 42\n",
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
    case.assert_status(&reply);
    assert_eq!(reply.headers[CONTENT_TYPE], FORMAT);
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
    assert_eq!(worker.calls.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn keeps_native_metrics_when_the_worker_is_invalid_slow_or_unavailable() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let cookie = format!("gobby_session={TOKEN}");
    Telemetry::global().set_gauge("background_tasks_active", &[], 1.0);
    for worker_reply in [
        WorkerReply::Text(
            "daemon_uptime_seconds{session=\"private-python-project-fixture\" 42\n".to_owned(),
        ),
        WorkerReply::NeverReady,
        WorkerReply::Unavailable,
    ] {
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
        assert_eq!(worker.calls.load(Ordering::Relaxed), 1);
    }
    Ok(())
}

#[tokio::test]
async fn both_export_switches_and_missing_auth_prevent_a_worker_scrape() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let cookie = format!("gobby_session={TOKEN}");
    Telemetry::global().set_gauge("background_tasks_active", &[], 1.0);
    for (metrics, prometheus, case_name) in [
        (false, true, "obs_admin_metrics_metrics_off"),
        (true, false, "obs_admin_metrics_prometheus_off"),
        (true, true, "obs_admin_metrics_none"),
    ] {
        let worker = Worker::new(WorkerReply::Text(WORKER.to_owned()));
        let door = ObsDoor::with_metrics(&db, metrics, prometheus, Some(worker.clone())).await?;
        let authenticated = !metrics || !prometheus;
        let reply = door
            .get(PATH, authenticated.then_some(cookie.as_str()))
            .await?;
        Case::load(case_name.to_owned())?.assert_status(&reply);
        if authenticated {
            assert_eq!(reply.headers[CONTENT_TYPE], FORMAT);
            assert!(!std::str::from_utf8(&reply.bytes)?.contains("background_tasks_active"));
        } else {
            assert_eq!(reply.json()?["code"], "missing_auth");
        }
        assert_eq!(worker.calls.load(Ordering::Relaxed), 0);
    }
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
