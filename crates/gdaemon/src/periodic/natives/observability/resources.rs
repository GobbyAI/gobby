use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::host_usage;
use gobby_core::periodic::{AttemptContext, NativeContext, NativeFuture, NativeStep, NativeStop};
use gobby_obs::resources::{
    LogSizes, ProcessUsage, ResourceOutcome, ResourcePolicy, RuntimeOutput,
};
use serde_json::Value;

use super::outcome;

const MIB: u64 = 1024 * 1024;
const OVER_LIMIT: &str = "runtime_output_over_limit";

pub(super) fn bind(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let family = context
        .family
        .ok_or_else(|| io::Error::other("resource monitor requires a family context"))?;
    Ok(Arc::new(ResourceMonitor {
        family: family.clone(),
        previous: Arc::new(Mutex::new(None)),
    }))
}

struct ResourceMonitor {
    family: FamilyContext,
    previous: Arc<Mutex<Option<Sample>>>,
}

struct Sample {
    directory: PathBuf,
    sizes: LogSizes,
}

impl NativeStep for ResourceMonitor {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    fn run_attempt(&self, stop: NativeStop, attempt: Option<&AttemptContext>) -> NativeFuture {
        let family = self.family.clone();
        let epoch = attempt.map_or_else(|| family.config_epoch(), |attempt| attempt.epoch.clone());
        let previous = self.previous.clone();
        Box::pin(async move {
            if *stop.0.borrow() {
                return outcome(Ok(0));
            }
            let result = tokio::task::spawn_blocking(move || {
                let dir = log_directory(&epoch, family.home());
                let mut sampled = previous.lock().unwrap_or_else(PoisonError::into_inner);
                let prior = sampled
                    .as_ref()
                    .filter(|sample| sample.directory == dir)
                    .map(|sample| &sample.sizes);
                let ResourceOutcome {
                    sizes,
                    growth,
                    runtime_output,
                } = gobby_obs::resources::resource_monitor(
                    &dir,
                    &dir.join("runtime.log"),
                    prior,
                    resource_policy(&epoch),
                    process_usage,
                );
                *sampled = Some(Sample {
                    directory: dir,
                    sizes,
                });
                (family, growth, runtime_output)
            })
            .await;
            let Ok((family, growth, runtime_output)) = result else {
                return outcome(Err("OBS resource sampling task failed".into()));
            };
            if !*stop.0.borrow() {
                if let Some(growth) = growth {
                    tracing::warn!(
                        target: "gobby.daemon",
                        growth_bytes = growth.total_bytes,
                        rss_bytes = growth.process.rss_bytes,
                        open_fds = growth.process.open_fds,
                        "daemon logs exceeded the per-interval growth threshold"
                    );
                }
                match runtime_output {
                    RuntimeOutput::OverLimit => {
                        family.degraded().mark(OVER_LIMIT);
                        tracing::warn!(target: "gobby.daemon", "runtime output exceeded its configured size limit");
                    }
                    RuntimeOutput::WithinLimit => family.degraded().clear(OVER_LIMIT),
                    RuntimeOutput::Unchanged => {}
                }
            }
            outcome(Ok(0))
        })
    }
}

fn log_directory(epoch: &ConfigEpoch, home: &Path) -> PathBuf {
    let configured = epoch
        .active_values
        .get("logging.dir")
        .and_then(Value::as_str)
        .filter(|dir| !dir.is_empty())
        .map(Path::new);
    crate::logging::resolve_dir(&|key| std::env::var(key).ok(), configured, home)
}

fn resource_policy(epoch: &ConfigEpoch) -> ResourcePolicy {
    let defaults = ResourcePolicy::default();
    let size = |key, default| {
        epoch
            .active_values
            .get(key)
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .map_or(default, |value| value.saturating_mul(MIB))
    };
    ResourcePolicy {
        growth_warn_bytes: size(
            "logging.growth_warn_mb_per_interval",
            defaults.growth_warn_bytes,
        ),
        runtime_max_bytes: size("logging.runtime_max_size_mb", defaults.runtime_max_bytes),
    }
}

fn process_usage() -> ProcessUsage {
    let usage = host_usage::process_usage();
    ProcessUsage {
        rss_bytes: usage.rss_bytes,
        open_fds: usage.open_fds,
    }
}
