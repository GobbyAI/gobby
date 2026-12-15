//! AGY capability discovery through the live model catalog. No bundled model IDs.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::route_family::BoxFut;
use serde_json::Value;

use crate::host::AiHost;
use crate::providers::version_gate::VersionEvidence;

use super::{CapabilityCollector, CapabilityModel, CollectorFailure, FactProvenance, SourceSpec};

const SOURCE: &str = "agy_models_cli";
const COMMAND: [&str; 4] = ["agy", "--output-format", "json", "models"];
const TIMEOUT: Duration = Duration::from_secs(30);

type VersionResolver = Arc<dyn Fn() -> BoxFut<'static, VersionEvidence> + Send + Sync>;
type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// AGY's live catalog collector. The owner supplies the same version gate
/// evidence it publishes for provider availability, and the owned host seam.
pub struct AgyCollector {
    host: Arc<dyn AiHost>,
    support: VersionResolver,
    clock: Clock,
}

impl AgyCollector {
    pub fn new(host: Arc<dyn AiHost>, support: VersionResolver, clock: Clock) -> Self {
        Self {
            host,
            support,
            clock,
        }
    }
}

fn failure() -> CollectorFailure {
    CollectorFailure {
        source_key: Some(SOURCE.into()),
    }
}

impl CapabilityCollector for AgyCollector {
    fn sources(&self) -> Vec<SourceSpec> {
        vec![SourceSpec {
            key: SOURCE.into(),
            url: None,
            required: true,
        }]
    }

    fn collect(&self) -> BoxFut<'_, Result<Vec<CapabilityModel>, CollectorFailure>> {
        Box::pin(async move {
            if !(self.support)().await.supported {
                return Err(failure());
            }
            let result = self
                .host
                .run(&COMMAND, TIMEOUT)
                .await
                .map_err(|_| failure())?;
            if result.code != Some(0) {
                return Err(failure());
            }
            let observed_at = (self.clock)().to_rfc3339();
            parse_models(&result.stdout, &observed_at).ok_or_else(failure)
        })
    }
}

fn parse_models(stdout: &str, observed_at: &str) -> Option<Vec<CapabilityModel>> {
    let payload: Value = serde_json::from_str(stdout).ok()?;
    if payload["status"] != "SUCCESS" || payload["command"]["name"] != "models" {
        return None;
    }
    let entries = payload["command"]["data"]["models"].as_array()?;
    if entries.is_empty() {
        return None;
    }
    let mut seen = HashSet::new();
    let mut models = Vec::with_capacity(entries.len());
    for entry in entries {
        let id = entry["id"].as_str()?;
        let label = entry["label"].as_str()?;
        if id.trim().is_empty() || label.trim().is_empty() || !seen.insert(id) {
            return None;
        }
        let effort = [("-high", "high"), ("-medium", "medium"), ("-low", "low")]
            .into_iter()
            .find_map(|(suffix, effort)| id.ends_with(suffix).then_some(effort));
        let mut model = CapabilityModel::new(id.into(), label.into());
        let mut fields = vec![
            "canonical_model",
            "display_name",
            "available",
            "hidden",
            "is_default",
            "reasoning",
        ];
        if let Some(effort) = effort {
            model.efforts = Some(vec![effort.into()]);
            model.default_effort = Some(effort.into());
            fields.extend(["supported_efforts", "default_effort"]);
        } else {
            fields.push("aliases");
        }
        model.provenance = Some(
            fields
                .into_iter()
                .map(|field| {
                    (
                        field.into(),
                        FactProvenance {
                            source_key: SOURCE.into(),
                            source_url: None,
                            observed_at: observed_at.into(),
                        },
                    )
                })
                .collect::<BTreeMap<_, _>>(),
        );
        models.push(model);
    }
    Some(models)
}
