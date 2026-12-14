//! Droid capability discovery from the public Factory model table.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::route_family::BoxFut;

use crate::host::TransportError;

use super::{CapabilityCollector, CapabilityModel, CollectorFailure, FactProvenance, SourceSpec};

const SOURCE: &str = "factory-models";
const URL: &str = "https://docs.factory.ai/models.md";

type FetchText =
    Arc<dyn Fn(String) -> BoxFut<'static, Result<String, TransportError>> + Send + Sync>;
type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Collects Droid's documented model facts through an injected public-doc fetch.
pub struct DroidCollector {
    fetch: FetchText,
    clock: Clock,
}

impl DroidCollector {
    pub fn new(fetch: FetchText, clock: Clock) -> Self {
        Self { fetch, clock }
    }
}

fn source_failure() -> CollectorFailure {
    CollectorFailure {
        source_key: Some(SOURCE.into()),
    }
}

impl CapabilityCollector for DroidCollector {
    fn sources(&self) -> Vec<SourceSpec> {
        vec![SourceSpec {
            key: SOURCE.into(),
            url: Some(URL.into()),
            required: true,
        }]
    }

    fn collect(&self) -> BoxFut<'_, Result<Vec<CapabilityModel>, CollectorFailure>> {
        Box::pin(async move {
            let observed_at = (self.clock)().to_rfc3339();
            let text = (self.fetch)(URL.into())
                .await
                .map_err(|_| source_failure())?;
            parse_models(&text, &observed_at).ok_or_else(source_failure)
        })
    }
}

fn parse_models(text: &str, observed_at: &str) -> Option<Vec<CapabilityModel>> {
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('|') || !line.ends_with('|') {
            continue;
        }
        let cells: Vec<_> = line.trim_matches('|').split('|').map(str::trim).collect();
        let [label, id, multiplier, reasoning, ..] = cells.as_slice() else {
            continue;
        };
        let Some(id) = id.strip_prefix('`').and_then(|id| id.strip_suffix('`')) else {
            continue;
        };
        if id.is_empty() || id.contains('`') {
            continue;
        }
        let id = id.trim();
        if id.is_empty() || !seen.insert(id) || !valid_multiplier(multiplier) {
            return None;
        }
        let label = strip_tags(label);
        let label = label.trim();
        let mut model =
            CapabilityModel::new(id.into(), if label.is_empty() { id } else { label }.into());
        parse_reasoning(&mut model, reasoning)?;
        let mut fields = vec![
            "canonical_model",
            "display_name",
            "aliases",
            "available",
            "hidden",
            "is_default",
            "reasoning",
        ];
        if model.efforts.is_some() {
            fields.extend(["supported_efforts", "default_effort"]);
        }
        model.provenance = Some(
            fields
                .into_iter()
                .map(|field| {
                    (
                        field.into(),
                        FactProvenance {
                            source_key: SOURCE.into(),
                            source_url: Some(URL.into()),
                            observed_at: observed_at.into(),
                        },
                    )
                })
                .collect(),
        );
        models.push(model);
    }
    (!models.is_empty()).then_some(models)
}

fn valid_multiplier(cell: &str) -> bool {
    let cell = strip_tags(cell).replace('`', "");
    let Some(number) = cell.trim().strip_suffix(['×', 'x', 'X']) else {
        return false;
    };
    let number = number.trim_end();
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    match number.split_once('.') {
        Some((whole, fraction)) => digits(whole) && digits(fraction),
        None => digits(number),
    }
}

fn parse_reasoning(model: &mut CapabilityModel, mut cell: &str) -> Option<()> {
    let mut efforts = Vec::new();
    let mut default_effort = None;
    while let Some((_, rest)) = cell.split_once('`') {
        let Some((effort, tail)) = rest.split_once('`') else {
            break;
        };
        cell = tail;
        let effort = effort.trim().to_lowercase();
        if effort.is_empty() {
            continue;
        }
        if tail
            .trim_start()
            .get(..9)
            .is_some_and(|s| s.eq_ignore_ascii_case("(default)"))
            && default_effort.replace(effort.clone()).is_some()
        {
            return None;
        }
        efforts.push(effort);
    }
    if !efforts.is_empty() {
        model.default_effort = default_effort.or_else(|| efforts.first().cloned());
        model.efforts = Some(efforts);
    }
    Some(())
}

fn strip_tags(value: &str) -> String {
    let mut clean = value.to_owned();
    while let Some((start, end)) = clean
        .find('<')
        .and_then(|start| clean[start..].find('>').map(|end| (start, start + end)))
    {
        clean.replace_range(start..=end, "");
    }
    clean
}
