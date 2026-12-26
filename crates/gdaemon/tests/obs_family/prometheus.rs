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
    "# TYPE daemon_uptime_seconds gauge\n",
    "daemon_uptime_seconds 42\n",
);

enum WorkerReply {
    Text(&'static str),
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
            match self.reply {
                WorkerReply::Text(text) => Ok(Response::builder()
                    .header(CONTENT_TYPE, FORMAT)
                    .body(Body::from(text))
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
    let worker = Worker::new(WorkerReply::Text(WORKER));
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
    assert_eq!(metric(body, "daemon_uptime_seconds")?, 42.0);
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
        WorkerReply::Text("daemon_uptime_seconds{session=\"private-python-project-fixture\" 42\n"),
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
        let worker = Worker::new(WorkerReply::Text(WORKER));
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
