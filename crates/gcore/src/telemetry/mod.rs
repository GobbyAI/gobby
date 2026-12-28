//! The in-process metric registry: named counters, gauges and histograms with labels.
//!
//! Callers name a metric with one of the constants in [`names`]. The methods accept any
//! `&'static str`, so the declaration is a convention, not a compile-time check.
//!
//! Label values are runtime values (rule, server and tool names), so each metric keeps
//! at most [`MAX_LABEL_SETS`] distinct label sets; further sets fold into one series
//! labelled `overflow="true"`.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock, PoisonError};

/// The declared metric names.
pub mod names {
    /// Log records at WARNING and above, labelled by surface and severity.
    pub const LOGGING_RECORDS_TOTAL: &str = "logging_records_total";
}

/// The most distinct label sets one metric name keeps before it folds into overflow.
pub const MAX_LABEL_SETS: usize = 256;

/// Cumulative finite bounds shared with the Python seconds histograms.
pub const SECONDS_HISTOGRAM_BOUNDS: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0,
];

/// The registry. The process has one, from [`Telemetry::global`]; tests build their own.
///
/// A series keeps the kind of its first update; a later update of another kind to the
/// same name and labels is ignored.
#[derive(Debug, Default)]
pub struct Telemetry {
    metrics: Mutex<BTreeMap<&'static str, Metric>>,
}

/// One metric name's series: at most [`MAX_LABEL_SETS`] label sets, then overflow.
#[derive(Debug, Default)]
struct Metric {
    series: BTreeMap<Labels, Stored>,
    overflow: Option<Stored>,
}

type Labels = Vec<(&'static str, String)>;
type Buckets = [u64; SECONDS_HISTOGRAM_BOUNDS.len()];

#[derive(Debug)]
struct Stored {
    value: SampleValue,
    buckets: Option<Box<Buckets>>,
}

/// The update one call applies to a series.
#[derive(Clone, Copy)]
enum Update {
    Add(u64),
    Observe(f64),
    Set(f64),
}

impl Update {
    fn first(self) -> Stored {
        let (value, buckets) = match self {
            Update::Add(amount) => (SampleValue::Counter(amount), None),
            Update::Observe(value) => {
                let mut buckets = [0; SECONDS_HISTOGRAM_BOUNDS.len()];
                observe_buckets(&mut buckets, value);
                (
                    SampleValue::Histogram {
                        count: 1,
                        sum: value,
                    },
                    Some(Box::new(buckets)),
                )
            }
            Update::Set(value) => (SampleValue::Gauge(value), None),
        };
        Stored { value, buckets }
    }

    fn apply(self, current: &mut Stored) {
        match (self, &mut current.value) {
            (Update::Add(amount), SampleValue::Counter(total)) => {
                *total = total.saturating_add(amount);
            }
            (Update::Observe(value), SampleValue::Histogram { count, sum }) => {
                *count = count.saturating_add(1);
                *sum += value;
                if let Some(buckets) = &mut current.buckets {
                    observe_buckets(buckets, value);
                }
            }
            (Update::Set(value), SampleValue::Gauge(current)) => *current = value,
            _ => {}
        }
    }
}

fn observe_buckets(buckets: &mut Buckets, value: f64) {
    if value.is_nan() {
        return;
    }
    let first = SECONDS_HISTOGRAM_BOUNDS.partition_point(|bound| *bound < value);
    for bucket in &mut buckets[first..] {
        *bucket = bucket.saturating_add(1);
    }
}

impl Telemetry {
    /// The process's registry.
    pub fn global() -> &'static Telemetry {
        static GLOBAL: OnceLock<Telemetry> = OnceLock::new();
        GLOBAL.get_or_init(Telemetry::new)
    }

    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `amount` to the counter `name` under `labels`.
    pub fn inc_counter(&self, name: &'static str, labels: &[(&'static str, &str)], amount: u64) {
        self.update(name, labels, Update::Add(amount));
    }

    /// Records `value` in the histogram `name` under `labels`.
    pub fn observe_histogram(
        &self,
        name: &'static str,
        labels: &[(&'static str, &str)],
        value: f64,
    ) {
        self.update(name, labels, Update::Observe(value));
    }

    /// Sets the gauge `name` under `labels` to `value`.
    pub fn set_gauge(&self, name: &'static str, labels: &[(&'static str, &str)], value: f64) {
        self.update(name, labels, Update::Set(value));
    }

    /// Every series, sorted by name and then by labels.
    pub fn snapshot(&self) -> Vec<Sample> {
        self.collect(|sample, _| sample)
    }

    /// The same point-in-time snapshot with cumulative finite buckets for histograms.
    pub fn snapshot_with_buckets(&self) -> Vec<(Sample, Option<Box<Buckets>>)> {
        self.collect(|sample, stored| (sample, stored.buckets.clone()))
    }

    fn collect<T>(&self, project: impl Fn(Sample, &Stored) -> T) -> Vec<T> {
        let metrics = self.metrics.lock().unwrap_or_else(PoisonError::into_inner);
        let mut samples = Vec::new();
        for (&name, metric) in metrics.iter() {
            let overflow = metric
                .overflow
                .iter()
                .map(|value| (overflow_labels(), value));
            let series = metric
                .series
                .iter()
                .map(|(labels, value)| (labels.clone(), value));
            let mut ordered: Vec<_> = series.chain(overflow).collect();
            ordered.sort_by(|left, right| left.0.cmp(&right.0));
            samples.extend(ordered.into_iter().map(|(labels, stored)| {
                project(
                    Sample {
                        name,
                        labels,
                        value: stored.value.clone(),
                    },
                    stored,
                )
            }));
        }
        samples
    }

    fn update(&self, name: &'static str, labels: &[(&'static str, &str)], update: Update) {
        let mut labels: Labels = labels
            .iter()
            .map(|(key, value)| (*key, (*value).to_owned()))
            .collect();
        labels.sort();
        let mut metrics = self.metrics.lock().unwrap_or_else(PoisonError::into_inner);
        let metric = metrics.entry(name).or_default();
        if let Some(current) = metric.series.get_mut(&labels) {
            update.apply(current);
        } else if metric.series.len() < MAX_LABEL_SETS {
            metric.series.insert(labels, update.first());
        } else {
            match metric.overflow.as_mut() {
                Some(current) => update.apply(current),
                None => metric.overflow = Some(update.first()),
            }
        }
    }
}

fn overflow_labels() -> Labels {
    vec![("overflow", "true".to_owned())]
}

/// One series of the registry.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub name: &'static str,
    /// The series' labels, sorted by key.
    pub labels: Vec<(&'static str, String)>,
    pub value: SampleValue,
}

/// The value of one series.
#[derive(Debug, Clone, PartialEq)]
pub enum SampleValue {
    Counter(u64),
    Gauge(f64),
    Histogram { count: u64, sum: f64 },
}

#[cfg(test)]
mod tests;
