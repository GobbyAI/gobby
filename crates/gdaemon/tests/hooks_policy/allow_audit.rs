//! The rule pass's allowed-rule audit lines (telemetry/rule_allow_audit.py:24-238), seen as
//! the daemon's log routing sees them: events on the audit target, from whatever thread wrote
//! them. Each test names its own rules, so lines from tests sharing a process stay apart.

use std::fmt::Debug;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::telemetry::{SampleValue, Telemetry};
use gobby_daemon::front_door::hook_execution::RulePass;
use gobby_daemon::front_door::hook_runtime::allow_audit::{AllowAuditCounts, AllowAuditSettings};
use gobby_daemon::front_door::hook_runtime::policy::{adapter_execution, rule_pass};
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PolicyOutcome};
use gobby_ingress::adapter_execution::AdapterExecutionPort;
use serde_json::{Map, Value, json};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context as LayerContext, Layer, SubscriberExt};

use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

use super::{
    BLOCK_REASON, GATEWAY_TOOL, MCP_SERVER, WAIT, context, run, seams, seams_with_config,
    seed_rule, session_variables, tool,
};

/// The target the daemon routes to `rule-allow-audit.jsonl` (logging/classify.rs:24).
const AUDIT_TARGET: &str = "gobby.rule_allow_audit";
/// How long a test waits for a line that must not come.
const SETTLE: Duration = Duration::from_millis(300);

/// A completed hook pass offers one allow line per allowing rule, in Python's line schema.
#[test]
fn hook_pass_writes_its_allow_line() -> Result<()> {
    const RULE: &str = "fixture-audit-hook-allow";
    let capture = capture()?;
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_allow(&hub, RULE)?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = door(&hub, passes.hook)?;

    let glob = run(
        &port,
        &Delivery::claude("pre-tool-use", EpochScope::Local, tool("Glob", &hub)).header(SESSION),
    )?
    .map_err(|error| anyhow!("the Glob delivery failed: {error:?}"))?;
    assert!(glob.evaluated, "the pass evaluated the Glob call");
    assert_eq!(
        session_variables(&hub)?.get(RULE),
        Some(&json!(true)),
        "the audited pass still applies its effects"
    );

    let lines = capture.lines_within(RULE, 1, WAIT)?;
    assert_allow_line(&lines[0], RULE)?;
    std::thread::sleep(SETTLE);
    assert_eq!(capture.lines(RULE)?.len(), 1, "one allowing rule, one line");
    assert_rule_metrics(RULE, "allow", Some(&lines[0]))?;
    Ok(())
}

/// The gateway's pass over the same driver offers its allow line the same way.
#[test]
fn gateway_pass_writes_its_allow_line() -> Result<()> {
    const RULE: &str = "fixture-audit-gateway-allow";
    let capture = capture()?;
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_allow(&hub, RULE)?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
    let call = CanonicalCall {
        server: MCP_SERVER.to_owned(),
        tool: GATEWAY_TOOL.to_owned(),
        arguments: Map::new(),
    };

    let decided = runtime.block_on(passes.gateway.before(&caller, &call));
    assert!(
        matches!(decided, Ok(PolicyOutcome::Allow)),
        "the allowing rule lets the call through: {decided:?}"
    );

    let lines = capture.lines_within(RULE, 1, WAIT)?;
    assert_allow_line(&lines[0], RULE)?;
    assert_rule_metrics(RULE, "allow", Some(&lines[0]))?;
    Ok(())
}

/// With the configured queue full, a pass drops its line and completes unchanged: it never
/// waits on the writer (rule_allow_audit.py:73-80, drop newest).
#[test]
fn full_queue_drops_the_line_without_holding_the_pass() -> Result<()> {
    const RULE: &str = "fixture-audit-overflow-allow";
    let capture = capture()?;
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_allow(&hub, RULE)?;
    let Value::Object(values) = json!({"logging.allow_audit_queue_capacity": 1}) else {
        return Err(anyhow!("config values are an object"));
    };
    let (_publisher, config) = config_channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(values),
    });
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        seams_with_config(&hub, config),
    );
    let port = door(&hub, passes.hook)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    // A pass must finish without waiting on the writer: the timer is made inside the runtime,
    // and a writer held on the pass's own thread shows as a pass that took the hold's bound.
    let pass = |attempt: usize| -> Result<()> {
        let delivery =
            Delivery::claude("pre-tool-use", EpochScope::Local, tool("Glob", &hub)).header(SESSION);
        let started = Instant::now();
        let outcome = runtime
            .block_on(async {
                tokio::time::timeout(WAIT, port.0.execute(delivery.admitted())).await
            })
            .map_err(|_| anyhow!("pass {attempt} waited on the held writer"))?
            .map_err(|error| anyhow!("pass {attempt} failed: {error:?}"))?;
        ensure!(
            started.elapsed() < WAIT,
            "pass {attempt} waited on the held writer"
        );
        ensure!(outcome.evaluated, "pass {attempt} evaluated");
        ensure!(
            outcome.response.get("hookSpecificOutput").is_none(),
            "pass {attempt} still allows: {:?}",
            outcome.response
        );
        Ok(())
    };

    // The writer parks on the first line it takes; then one more line fits the queue and the
    // third is dropped. The hold ends when `held` drops, on every exit.
    let held = capture.hold(RULE)?;
    pass(0)?;
    capture.parked_within(WAIT)?;
    pass(1)?;
    pass(2)?;
    drop(held);

    let lines = capture.lines_within(RULE, 2, WAIT)?;
    for line in &lines {
        assert_allow_line(line, RULE)?;
    }
    std::thread::sleep(SETTLE);
    assert_eq!(
        capture.lines(RULE)?.len(),
        2,
        "the line taken and the one queued are written; the third is dropped"
    );
    Ok(())
}

/// Control: a pass whose only matching rule blocks offers no allow line.
#[test]
fn blocking_pass_writes_no_allow_line() -> Result<()> {
    const RULE: &str = "fixture-audit-block-only";
    let capture = capture()?;
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rule(
        &hub,
        RULE,
        10,
        json!({"event": "before_tool", "effects": [
            {"type": "block", "tools": ["Read"], "reason": BLOCK_REASON},
        ]}),
    )?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = door(&hub, passes.hook)?;

    let read = run(
        &port,
        &Delivery::claude("pre-tool-use", EpochScope::Local, tool("Read", &hub)).header(SESSION),
    )?
    .map_err(|error| anyhow!("the Read delivery failed: {error:?}"))?;
    let output = read
        .response
        .get("hookSpecificOutput")
        .context("the Read deny carries Claude's hook output")?;
    assert_eq!(output["permissionDecision"], json!("deny"));

    std::thread::sleep(SETTLE);
    assert!(
        capture.lines(RULE)?.is_empty(),
        "a block is audited in the hub, not as an allow line"
    );
    assert_rule_metrics(RULE, "block", None)?;
    Ok(())
}

fn assert_rule_metrics(rule: &str, result: &str, allow_line: Option<&str>) -> Result<()> {
    let labels = [("result", result.to_owned()), ("rule", rule.to_owned())];
    let samples = Telemetry::global().snapshot();
    let value = |name| {
        samples
            .iter()
            .find(|sample| sample.name == name && sample.labels == labels)
            .map(|sample| &sample.value)
    };
    assert_eq!(
        value("rule_evaluations_total"),
        Some(&SampleValue::Counter(1)),
        "each {result} audit record increments the labeled evaluation counter"
    );
    let Some(SampleValue::Histogram { count, sum }) = value("rule_evaluation_duration_seconds")
    else {
        anyhow::bail!("missing labeled evaluation duration histogram for {result}");
    };
    assert_eq!(*count, 1, "one duration observation for the audit record");
    assert!(sum.is_finite() && *sum >= 0.0);
    if let Some(line) = allow_line {
        let record: Value = serde_json::from_str(line)?;
        let latency_ms = record["latency_ms"].as_f64().context("audit latency")?;
        assert!((*sum - latency_ms / 1000.0).abs() <= f64::EPSILON);
    }
    Ok(())
}

/// Shutdown drains every accepted line, then refuses and counts any later one, while the
/// pass that offered it completes unchanged (rule_allow_audit.py:52-58, :89-125).
#[test]
fn shutdown_drains_the_queue_then_refuses_lines() -> Result<()> {
    const RULE: &str = "fixture-audit-drain-allow";
    let capture = capture()?;
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_allow(&hub, RULE)?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let audit = passes.allow_audit.clone();
    let port = door(&hub, passes.hook)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let glob = || Delivery::claude("pre-tool-use", EpochScope::Local, tool("Glob", &hub));

    for attempt in 0..2 {
        let outcome = runtime
            .block_on(port.0.execute(glob().header(SESSION).admitted()))
            .map_err(|error| anyhow!("pass {attempt} failed: {error:?}"))?;
        ensure!(outcome.evaluated, "pass {attempt} evaluated");
    }
    let counts = runtime
        .block_on(async { tokio::time::timeout(WAIT, audit.shutdown()).await })
        .map_err(|_| anyhow!("shutdown overran its bound"))?;
    assert_eq!(
        counts,
        AllowAuditCounts {
            submitted: 2,
            ..AllowAuditCounts::default()
        },
        "shutdown returns once both accepted lines are submitted"
    );
    assert_eq!(capture.lines(RULE)?.len(), 2);

    let late = runtime
        .block_on(port.0.execute(glob().header(SESSION).admitted()))
        .map_err(|error| anyhow!("the late pass failed: {error:?}"))?;
    ensure!(late.evaluated, "the pass after shutdown still evaluates");
    ensure!(
        late.response.get("hookSpecificOutput").is_none(),
        "the pass after shutdown still allows: {:?}",
        late.response
    );
    assert_eq!(audit.counts().dropped_shutdown, 1, "its line is refused");
    std::thread::sleep(SETTLE);
    assert_eq!(capture.lines(RULE)?.len(), 2, "and never written");
    Ok(())
}

/// A full queue counts its drop. Shutdown waits only the configured deadline, then counts
/// the lines it could not drain and skips the queued one (rule_allow_audit.py:131-160). A
/// cancelled, overlapping or later call keeps that deadline and counts those lines once.
#[test]
fn shutdown_deadline_counts_what_it_could_not_drain() -> Result<()> {
    const RULE: &str = "fixture-audit-deadline-allow";
    let capture = capture()?;
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_allow(&hub, RULE)?;
    let Value::Object(values) = json!({
        "logging.allow_audit_queue_capacity": 1,
        "logging.allow_audit_shutdown_timeout_seconds": 0.2,
    }) else {
        return Err(anyhow!("config values are an object"));
    };
    let (_publisher, config) = config_channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(values),
    });
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        seams_with_config(&hub, config),
    );
    let audit = passes.allow_audit.clone();
    let port = door(&hub, passes.hook)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let pass = |attempt: usize| -> Result<()> {
        let delivery =
            Delivery::claude("pre-tool-use", EpochScope::Local, tool("Glob", &hub)).header(SESSION);
        let outcome = runtime
            .block_on(async {
                tokio::time::timeout(WAIT, port.0.execute(delivery.admitted())).await
            })
            .map_err(|_| anyhow!("pass {attempt} waited on the held writer"))?
            .map_err(|error| anyhow!("pass {attempt} failed: {error:?}"))?;
        ensure!(outcome.evaluated, "pass {attempt} evaluated");
        Ok(())
    };

    let held = capture.hold(RULE)?;
    pass(0)?;
    capture.parked_within(WAIT)?;
    pass(1)?;
    pass(2)?;
    assert_eq!(
        audit.counts().dropped_overflow,
        1,
        "the third line is dropped"
    );

    // A shutdown cancelled while the writer is parked fixes the deadline and takes nothing
    // from the calls after it.
    let started = Instant::now();
    let cancelled = runtime.block_on(async {
        tokio::time::timeout(Duration::from_millis(20), audit.shutdown()).await
    });
    ensure!(
        cancelled.is_err(),
        "a shutdown reported completion while the writer was parked: {cancelled:?}"
    );
    let (counts, overlapping) = runtime
        .block_on(async {
            tokio::time::timeout(WAIT, async {
                tokio::join!(audit.shutdown(), audit.shutdown())
            })
            .await
        })
        .map_err(|_| anyhow!("shutdown overran its bound"))?;
    let waited = started.elapsed();
    ensure!(
        waited >= Duration::from_millis(200),
        "shutdown returned after {waited:?}, before its 0.2 s deadline"
    );
    ensure!(
        waited < WAIT / 2,
        "shutdown waited {waited:?}, past its 0.2 s deadline"
    );
    let expected = AllowAuditCounts {
        submitted: 0,
        submit_errors: 0,
        dropped_overflow: 1,
        dropped_shutdown: 2,
    };
    assert_eq!(
        counts, expected,
        "the parked line and the queued one were not drained by the deadline"
    );
    assert_eq!(
        overlapping, expected,
        "an overlapping shutdown counts them once"
    );
    let again = runtime
        .block_on(async { tokio::time::timeout(WAIT / 4, audit.shutdown()).await })
        .map_err(|_| anyhow!("a later shutdown waited again"))?;
    assert_eq!(again, expected, "a later shutdown counts them once");
    drop(held);

    capture.lines_within(RULE, 1, WAIT)?;
    std::thread::sleep(SETTLE);
    assert_eq!(
        capture.lines(RULE)?.len(),
        1,
        "the parked write finishes; the queued line is skipped"
    );
    Ok(())
}

/// Missing or non-positive settings keep Python's defaults (config/logging.py:76-108).
#[test]
fn allow_audit_settings_default_like_python() -> Result<()> {
    let settings = |values: Value| -> Result<AllowAuditSettings> {
        let Value::Object(values) = values else {
            return Err(anyhow!("config values are an object"));
        };
        Ok(AllowAuditSettings::from_values(&values))
    };
    let defaults = AllowAuditSettings {
        queue_capacity: 8192,
        shutdown_timeout: Duration::from_secs(2),
    };
    assert_eq!(settings(json!({}))?, defaults);
    assert_eq!(
        settings(json!({
            "logging.allow_audit_queue_capacity": 0,
            "logging.allow_audit_shutdown_timeout_seconds": -1.0,
        }))?,
        defaults
    );
    assert_eq!(
        settings(json!({
            "logging.allow_audit_queue_capacity": 16,
            "logging.allow_audit_shutdown_timeout_seconds": 0.5,
        }))?,
        AllowAuditSettings {
            queue_capacity: 16,
            shutdown_timeout: Duration::from_millis(500),
        }
    );
    Ok(())
}

/// The hook door over `pass`, with no frames or worker calls observed.
fn door(hub: &Hub, pass: RulePass) -> Result<AdapterExecutionPort> {
    Ok(adapter_execution(context(
        hub,
        &Arc::default(),
        &Arc::default(),
        pass,
    )?))
}

/// One project rule on every before-tool call that sets a variable named after itself.
fn seed_allow(hub: &Hub, name: &str) -> Result<()> {
    seed_rule(
        hub,
        name,
        10,
        json!({"event": "before_tool", "effects": [
            {"type": "set_variable", "variable": name, "value": true},
        ]}),
    )
}

/// Python's line (rule_allow_audit.py:61-71): six keys, `allow`, this event and session, and
/// a UTC timestamp with an explicit offset.
fn assert_allow_line(line: &str, rule: &str) -> Result<()> {
    let line: Value = serde_json::from_str(line).context("an allow line is JSON")?;
    let fields = line.as_object().context("an allow line is an object")?;
    let mut keys: Vec<&str> = fields.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "event",
            "latency_ms",
            "result",
            "rule_name",
            "session_id",
            "timestamp"
        ]
    );
    assert_eq!(fields["result"], json!("allow"));
    assert_eq!(fields["rule_name"], json!(rule));
    assert_eq!(fields["event"], json!("before_tool"));
    assert_eq!(fields["session_id"], json!(SESSION));
    ensure!(
        fields["latency_ms"].as_f64().is_some_and(|ms| ms >= 0.0),
        "latency is a non-negative number: {line}"
    );
    let timestamp = fields["timestamp"]
        .as_str()
        .context("the timestamp is text")?;
    chrono::DateTime::parse_from_rfc3339(timestamp).context("the timestamp is RFC 3339")?;
    ensure!(
        timestamp.ends_with("+00:00"),
        "the timestamp carries Python's UTC offset: {timestamp}"
    );
    Ok(())
}

/// The audit lines this process emitted, with one rule's writer optionally held.
#[derive(Default)]
struct Capture {
    lines: Mutex<Vec<String>>,
    arrived: Condvar,
    hold: Mutex<Hold>,
    /// Signals both a writer parking and the hold ending.
    moved: Condvar,
}

/// The rule whose writer is held, and how many writers are parked on it.
#[derive(Default)]
struct Hold {
    rule: Option<String>,
    parked: usize,
}

/// The hold on one rule's writer. Dropping it ends the hold, on every exit.
struct Held<'a>(&'a Capture);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if let Ok(mut hold) = self.0.hold.lock() {
            hold.rule = None;
        }
        self.0.moved.notify_all();
    }
}

/// The process-wide capture. The writer runs on its own thread, so a thread's default
/// subscriber cannot see it: the capture is the global one.
fn capture() -> Result<Arc<Capture>> {
    static CAPTURE: OnceLock<Result<Arc<Capture>, String>> = OnceLock::new();
    CAPTURE
        .get_or_init(|| {
            let capture = Arc::new(Capture::default());
            let subscriber = tracing_subscriber::registry().with(Audit(Arc::clone(&capture)));
            tracing::subscriber::set_global_default(subscriber)
                .map(|()| capture)
                .map_err(|error| error.to_string())
        })
        .clone()
        .map_err(|error| anyhow!("the audit capture is not the global subscriber: {error}"))
}

fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
    mutex.lock().map_err(|_| anyhow!("capture lock"))
}

impl Capture {
    /// Keep `line`. A line of the held rule first parks its writer until the hold ends, or
    /// for WAIT at most, so no writer is stranded.
    fn arrive(&self, line: String) {
        let deadline = Instant::now() + WAIT;
        if let Ok(mut hold) = self.hold.lock()
            && hold.rule.as_deref().is_some_and(|rule| line.contains(rule))
        {
            hold.parked += 1;
            self.moved.notify_all();
            while hold.rule.as_deref().is_some_and(|rule| line.contains(rule)) {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                let Ok((next, _)) = self.moved.wait_timeout(hold, left) else {
                    return;
                };
                hold = next;
            }
            hold.parked -= 1;
        }
        if let Ok(mut lines) = self.lines.lock() {
            lines.push(line);
            self.arrived.notify_all();
        }
    }

    /// Hold the writer that takes a line of `rule` until the returned guard drops.
    fn hold(&self, rule: &str) -> Result<Held<'_>> {
        lock(&self.hold)?.rule = Some(rule.to_owned());
        Ok(Held(self))
    }

    /// Wait up to `wait` for a writer to park on the held rule.
    fn parked_within(&self, wait: Duration) -> Result<()> {
        let deadline = Instant::now() + wait;
        let mut hold = lock(&self.hold)?;
        while hold.parked == 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "no writer took the held line");
            hold = self
                .moved
                .wait_timeout(hold, left)
                .map_err(|_| anyhow!("capture lock"))?
                .0;
        }
        Ok(())
    }

    fn lines(&self, rule: &str) -> Result<Vec<String>> {
        Ok(lock(&self.lines)?
            .iter()
            .filter(|line| line.contains(rule))
            .cloned()
            .collect())
    }

    /// At least `count` lines of `rule`, waiting up to `wait` for them.
    fn lines_within(&self, rule: &str, count: usize, wait: Duration) -> Result<Vec<String>> {
        let deadline = Instant::now() + wait;
        let mut lines = lock(&self.lines)?;
        loop {
            let matched: Vec<String> = lines
                .iter()
                .filter(|line| line.contains(rule))
                .cloned()
                .collect();
            if matched.len() >= count {
                return Ok(matched);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !left.is_zero(),
                "{} of {count} allow lines of {rule} arrived",
                matched.len()
            );
            lines = self
                .arrived
                .wait_timeout(lines, left)
                .map_err(|_| anyhow!("capture lock"))?
                .0;
        }
    }
}

/// The layer that keeps each audit event's message.
struct Audit(Arc<Capture>);

impl<S: Subscriber> Layer<S> for Audit {
    fn on_event(&self, event: &Event<'_>, _: LayerContext<'_, S>) {
        if event.metadata().target() != AUDIT_TARGET {
            return;
        }
        let mut message = Message(None);
        event.record(&mut message);
        if let Some(line) = message.0 {
            self.0.arrive(line);
        }
    }
}

struct Message(Option<String>);

impl Visit for Message {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.0 = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = Some(format!("{value:?}"));
        }
    }
}
