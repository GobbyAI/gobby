use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt::Write as _;

use gobby_core::telemetry::{SECONDS_HISTOGRAM_BOUNDS, SampleValue, Telemetry};

type Labels = BTreeMap<String, String>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Counter,
    Gauge,
    Histogram,
}

impl Kind {
    fn exposition(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Histogram => "histogram",
        }
    }
}

#[derive(Debug)]
enum Series {
    Number(f64),
    Histogram(Histogram),
}

#[derive(Debug)]
struct Histogram {
    count: f64,
    sum: f64,
    buckets: Vec<(f64, f64)>,
}

struct Family {
    kind: Kind,
    series: BTreeMap<Labels, Series>,
    ambiguous_gauges: BTreeSet<Labels>,
}

impl Family {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            series: BTreeMap::new(),
            ambiguous_gauges: BTreeSet::new(),
        }
    }

    fn insert(&mut self, labels: Labels, sample: Series, prefer_existing: bool) -> Option<()> {
        if self.ambiguous_gauges.contains(&labels) {
            return Some(());
        }
        match self.series.entry(labels) {
            Entry::Vacant(entry) => {
                entry.insert(sample);
            }
            Entry::Occupied(mut entry) => match (entry.get_mut(), sample) {
                (Series::Number(lhs), Series::Number(rhs)) if self.kind == Kind::Counter => {
                    *lhs += rhs;
                }
                (Series::Number(_), Series::Number(_)) if self.kind == Kind::Gauge => {
                    if !prefer_existing {
                        self.ambiguous_gauges.insert(entry.remove_entry().0);
                    }
                }
                (Series::Histogram(lhs), Series::Histogram(rhs)) if same_bounds(lhs, &rhs) => {
                    lhs.count += rhs.count;
                    lhs.sum += rhs.sum;
                    for (left, right) in lhs.buckets.iter_mut().zip(rhs.buckets) {
                        left.1 += right.1;
                    }
                }
                _ => return None,
            },
        }
        Some(())
    }
}

fn same_bounds(lhs: &Histogram, rhs: &Histogram) -> bool {
    lhs.buckets
        .iter()
        .map(|(le, _)| le)
        .eq(rhs.buckets.iter().map(|(le, _)| le))
}

#[derive(Default)]
pub(super) struct Families(BTreeMap<String, Family>);

impl Families {
    fn insert(&mut self, name: &str, kind: Kind, labels: Labels, series: Series) -> Option<()> {
        let family = self
            .0
            .entry(name.to_owned())
            .or_insert_with(|| Family::new(kind));
        (family.kind == kind).then_some(())?;
        family.insert(labels, series, false)
    }

    pub(super) fn merge(&mut self, worker: Self) {
        for (name, worker) in worker.0 {
            match self.0.entry(name) {
                Entry::Vacant(entry) => {
                    entry.insert(worker);
                }
                Entry::Occupied(mut entry) => {
                    let native = entry.get_mut();
                    let compatible = native.kind == worker.kind
                        && native.series.values().next().is_none_or(|sample| {
                            match sample {
                            Series::Histogram(lhs) => worker.series.values().all(|sample| {
                                matches!(sample, Series::Histogram(rhs) if same_bounds(lhs, rhs))
                            }),
                            Series::Number(_) => true,
                        }
                        });
                    if compatible {
                        for (labels, worker) in worker.series {
                            let _ = native.insert(labels, worker, true);
                        }
                    } else {
                        tracing::debug!(target: "gobby.obs", "Incompatible worker Prometheus metric family");
                    }
                }
            }
        }
    }

    pub(super) fn render(self) -> String {
        let mut out = String::new();
        for (name, family) in self.0 {
            if family.series.is_empty() {
                continue;
            }
            let _ = writeln!(out, "# TYPE {name} {}", family.kind.exposition());
            for (mut labels, series) in family.series {
                match series {
                    Series::Number(value) => line(&mut out, &name, &labels, value),
                    Series::Histogram(histogram) => {
                        let bucket_name = format!("{name}_bucket");
                        for (bound, value) in histogram.buckets {
                            labels.insert("le".to_owned(), bound.to_string());
                            line(&mut out, &bucket_name, &labels, value);
                        }
                        labels.insert("le".to_owned(), "+Inf".to_owned());
                        line(&mut out, &bucket_name, &labels, histogram.count);
                        labels.remove("le");
                        line(&mut out, &format!("{name}_count"), &labels, histogram.count);
                        line(&mut out, &format!("{name}_sum"), &labels, histogram.sum);
                    }
                }
            }
        }
        out
    }
}

fn line(out: &mut String, name: &str, labels: &Labels, value: f64) {
    out.push_str(name);
    if !labels.is_empty() {
        out.push('{');
        for (index, (key, value)) in labels.iter().enumerate() {
            if index != 0 {
                out.push(',');
            }
            // Labels can only come from the fixed vocabulary below or a numeric bucket.
            let _ = write!(out, "{key}=\"{value}\"");
        }
        out.push('}');
    }
    match value {
        f64::INFINITY => out.push_str(" +Inf\n"),
        f64::NEG_INFINITY => out.push_str(" -Inf\n"),
        _ => {
            let _ = writeln!(out, " {value}");
        }
    }
}

pub(super) fn native() -> Families {
    let mut metrics = Families::default();
    for (sample, buckets) in Telemetry::global().snapshot_with_buckets() {
        if !is_name(sample.name) {
            continue;
        }
        let labels = project(
            sample.name,
            sample.labels.iter().map(|(k, v)| (*k, v.as_str())),
        );
        let (kind, series) = match sample.value {
            SampleValue::Counter(value) => (Kind::Counter, Series::Number(value as f64)),
            SampleValue::Gauge(value) => (Kind::Gauge, Series::Number(value)),
            SampleValue::Histogram { count, sum } => (
                Kind::Histogram,
                Series::Histogram(Histogram {
                    count: count as f64,
                    sum,
                    buckets: SECONDS_HISTOGRAM_BOUNDS
                        .into_iter()
                        .zip(
                            buckets
                                .iter()
                                .flat_map(|buckets| buckets.iter().map(|&n| n as f64)),
                        )
                        .collect(),
                }),
            ),
        };
        let _ = metrics.insert(sample.name, kind, labels, series);
    }
    metrics
}

fn is_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn project<'a>(family: &str, labels: impl IntoIterator<Item = (&'a str, &'a str)>) -> Labels {
    labels
        .into_iter()
        .filter(|(key, value)| match (family, *key) {
            ("logging_records_total", "surface") => {
                matches!(*value, "daemon" | "hooks" | "mcp" | "automation" | "parser")
            }
            ("logging_records_total", "severity") => {
                matches!(*value, "WARNING" | "ERROR" | "CRITICAL")
            }
            ("automation_events_total", "component") => {
                matches!(*value, "cron" | "pipeline-heartbeat")
            }
            ("automation_events_total", "outcome") => {
                matches!(*value, "fired" | "succeeded" | "failed" | "recovered")
            }
            ("rule_evaluations_total" | "rule_evaluation_duration_seconds", "result") => {
                matches!(*value, "allow" | "block")
            }
            (
                "python_gc_objects_collected_total"
                | "python_gc_objects_uncollectable_total"
                | "python_gc_collections_total",
                "generation",
            ) => {
                matches!(*value, "0" | "1" | "2")
            }
            _ => false,
        })
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

// Python's known metric families. Worker text never supplies arbitrary exported names or HELP.
fn worker_kind(name: &str) -> Option<Kind> {
    Some(match name {
        "http_requests_total"
        | "http_requests_errors_total"
        | "session_registrations_total"
        | "tts_feed_failures_total"
        | "memory_saves_total"
        | "memory_saves_succeeded_total"
        | "memory_saves_failed_total"
        | "context_restores_total"
        | "context_restores_succeeded_total"
        | "context_restores_failed_total"
        | "mcp_calls_total"
        | "mcp_calls_succeeded_total"
        | "mcp_calls_failed_total"
        | "mcp_tool_calls_total"
        | "mcp_tool_calls_succeeded_total"
        | "mcp_tool_calls_failed_total"
        | "background_tasks_total"
        | "background_tasks_completed_total"
        | "background_tasks_failed_total"
        | "logging_records_total"
        | "automation_events_total"
        | "rule_evaluations_total"
        | "rule_allow_audit_dropped_lines_total"
        | "rule_allow_audit_write_errors_total"
        | "database_saturation_events_total"
        | "shutdown_requests_total"
        | "shutdown_succeeded_total"
        | "shutdown_failed_total"
        | "hooks_total"
        | "hooks_succeeded_total"
        | "hooks_failed_total"
        | "adapter_degradations_total"
        | "agent_spawns_total"
        | "agent_lifecycle_dispatch_mutex_refreshed_runs_total"
        | "agent_lifecycle_dispatch_mutex_skipped_runs_total"
        | "agent_lifecycle_autonomous_stuck_detected_total"
        | "python_gc_objects_collected_total"
        | "python_gc_objects_uncollectable_total"
        | "python_gc_collections_total" => Kind::Counter,
        "mcp_active_connections"
        | "background_tasks_active"
        | "daemon_uptime_seconds"
        | "daemon_memory_usage_bytes"
        | "daemon_cpu_percent"
        | "database_executor_active"
        | "database_executor_queued"
        | "database_executor_oldest_queue_age_seconds"
        | "database_pool_size"
        | "database_pool_available"
        | "database_pool_waiting"
        | "database_coverage_active"
        | "database_coverage_waiting"
        | "database_coverage_oldest_wait_age_seconds" => Kind::Gauge,
        "http_request_duration_seconds"
        | "memory_save_duration_seconds"
        | "context_restore_duration_seconds"
        | "mcp_call_duration_seconds"
        | "mcp_tool_call_duration_seconds"
        | "rule_evaluation_duration_seconds"
        | "database_executor_queue_wait_seconds"
        | "worktree_delete_executor_queue_wait_seconds"
        | "database_pool_acquire_wait_seconds"
        | "database_coverage_admission_wait_seconds"
        | "list_mcp_tools_seconds"
        | "agent_lifecycle_dispatch_mutex_refresh_seconds" => Kind::Histogram,
        _ => return None,
    })
}

#[derive(Default)]
struct WorkerHistogram {
    count: Option<f64>,
    sum: Option<f64>,
    buckets: Vec<(f64, f64)>,
}

impl WorkerHistogram {
    fn sample(&mut self, suffix: &str, bound: Option<&str>, value: f64) -> Option<()> {
        match (suffix, bound) {
            ("_count", None) if self.count.is_none() => self.count = Some(value),
            ("_sum", None) if self.sum.is_none() => self.sum = Some(value),
            ("_bucket", Some(bound)) if self.buckets.len() < 64 => {
                let bound = bound.parse::<f64>().ok()?;
                if bound.is_nan() || bound == f64::NEG_INFINITY {
                    return None;
                }
                self.buckets.push((bound, value));
            }
            _ => return None,
        }
        Some(())
    }

    fn finish(mut self) -> Option<Histogram> {
        let count = self.count?;
        let sum = self.sum?;
        self.buckets.sort_by(|lhs, rhs| lhs.0.total_cmp(&rhs.0));
        if self.buckets.pop()? != (f64::INFINITY, count)
            || count < 0.0
            || self.buckets.first().is_some_and(|bucket| bucket.1 < 0.0)
            || self.buckets.last().is_some_and(|bucket| bucket.1 > count)
            || self
                .buckets
                .windows(2)
                .any(|pair| pair[0].0 >= pair[1].0 || pair[0].1 > pair[1].1)
        {
            return None;
        }
        Some(Histogram {
            count,
            sum,
            buckets: self.buckets,
        })
    }
}

pub(super) fn parse(text: &str) -> Option<Families> {
    let mut types = BTreeMap::new();
    let mut metrics = Families::default();
    let mut histograms: BTreeMap<(&str, Labels), WorkerHistogram> = BTreeMap::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(declaration) = line.strip_prefix("# TYPE ") {
            let (name, kind) = declaration.split_once(' ')?;
            if let Some(expected) = worker_kind(name)
                && types.insert(name, (expected, kind)).is_some()
            {
                return None;
            }
        } else if !line.starts_with('#') {
            let end = line.find(|ch: char| ch == '{' || ch.is_ascii_whitespace())?;
            let (sample, rest) = line.split_at(end);
            let base = ["_bucket", "_count", "_sum"]
                .into_iter()
                .find_map(|suffix| {
                    let name = sample.strip_suffix(suffix)?;
                    (worker_kind(name) == Some(Kind::Histogram)).then_some((name, suffix))
                });
            let (name, suffix) = base.unwrap_or((sample, ""));
            let Some(&(kind, declared)) = types.get(name) else {
                continue;
            };
            if kind.exposition() != declared {
                continue;
            }
            let (mut raw_labels, rest) = parse_labels(rest)?;
            let value: f64 = rest.split_ascii_whitespace().next()?.parse().ok()?;
            if !value.is_finite() {
                return None;
            }
            if kind == Kind::Histogram {
                let bound = raw_labels.remove("le");
                histograms.entry((name, raw_labels)).or_default().sample(
                    suffix,
                    bound.as_deref(),
                    value,
                )?;
            } else {
                if kind == Kind::Counter && value < 0.0 {
                    return None;
                }
                let labels = project(
                    name,
                    raw_labels.iter().map(|(k, v)| (k.as_str(), v.as_str())),
                );
                metrics.insert(name, kind, labels, Series::Number(value))?;
            }
        }
    }
    for ((name, raw_labels), histogram) in histograms {
        let labels = project(
            name,
            raw_labels.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        );
        metrics.insert(
            name,
            Kind::Histogram,
            labels,
            Series::Histogram(histogram.finish()?),
        )?;
    }
    Some(metrics)
}

fn parse_labels(mut rest: &str) -> Option<(Labels, &str)> {
    let mut labels = Labels::new();
    let Some(after_open) = rest.strip_prefix('{') else {
        return Some((labels, rest));
    };
    rest = after_open;
    loop {
        rest = rest.trim_start();
        if let Some(values) = rest.strip_prefix('}') {
            return Some((labels, values));
        }
        let (key, value) = rest.split_once('=')?;
        if !is_name(key.trim()) || labels.contains_key(key.trim()) {
            return None;
        }
        let value = value.trim_start().strip_prefix('"')?;
        let mut escaped = false;
        let end = value.char_indices().find_map(|(index, ch)| {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                return Some(index);
            }
            None
        })?;
        // Escapes are kept only for grouping and can never match an allowed label value.
        labels.insert(key.trim().to_owned(), value[..end].to_owned());
        rest = value[end + 1..].trim_start();
        if let Some(next) = rest.strip_prefix(',') {
            rest = next;
        } else if !rest.starts_with('}') {
            return None;
        }
    }
}
