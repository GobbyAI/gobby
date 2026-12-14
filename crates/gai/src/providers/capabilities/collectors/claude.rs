//! Claude capability facts from public documentation, through an injected fetcher.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::route_family::BoxFut;

use crate::host::TransportError;

use super::{CapabilityCollector, CapabilityModel, CollectorFailure, FactProvenance, SourceSpec};

#[derive(Clone, Copy)]
struct Document {
    key: &'static str,
    url: &'static str,
}

impl Document {
    fn require<T>(self, value: Option<T>) -> Result<T, CollectorFailure> {
        value.ok_or_else(|| CollectorFailure {
            source_key: Some(self.key.into()),
        })
    }

    fn fact(self, observed_at: &str) -> FactProvenance {
        FactProvenance {
            source_key: self.key.into(),
            source_url: Some(self.url.into()),
            observed_at: observed_at.into(),
        }
    }
}

const OVERVIEW: Document = Document {
    key: "models-overview",
    url: "https://platform.claude.com/docs/en/about-claude/models/overview.md",
};
const CONFIG: Document = Document {
    key: "model-config",
    url: "https://code.claude.com/docs/en/model-config.md",
};
const EFFORT: Document = Document {
    key: "effort-docs",
    url: "https://platform.claude.com/docs/en/build-with-claude/effort.md",
};
const EFFORT_ORDER: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

type FetchText =
    Arc<dyn Fn(String) -> BoxFut<'static, Result<String, TransportError>> + Send + Sync>;
type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Collects and reconciles the three required Claude documentation sources.
pub struct ClaudeCollector {
    fetch: FetchText,
    clock: Clock,
}

impl ClaudeCollector {
    pub fn new(fetch: FetchText, clock: Clock) -> Self {
        Self { fetch, clock }
    }
}

impl CapabilityCollector for ClaudeCollector {
    fn sources(&self) -> Vec<SourceSpec> {
        [OVERVIEW, CONFIG, EFFORT]
            .into_iter()
            .map(|doc| SourceSpec {
                key: doc.key.into(),
                url: Some(doc.url.into()),
                required: true,
            })
            .collect()
    }

    fn collect(&self) -> BoxFut<'_, Result<Vec<CapabilityModel>, CollectorFailure>> {
        Box::pin(async move {
            let (overview, config, effort) = tokio::join!(
                (self.fetch)(OVERVIEW.url.into()),
                (self.fetch)(CONFIG.url.into()),
                (self.fetch)(EFFORT.url.into()),
            );
            let overview = OVERVIEW.require(overview.ok())?;
            let config = CONFIG.require(config.ok())?;
            let effort = EFFORT.require(effort.ok())?;
            let (mut models, has_default_row) = OVERVIEW.require(parse_overview(&overview))?;
            let aliases = CONFIG.require(parse_aliases(&config, &models))?;
            let mut efforts = EFFORT.require(parse_efforts(&effort, &models, has_default_row))?;
            let observed_at = (self.clock)().to_rfc3339();
            for model in &mut models {
                let config_aliases = aliases.get(&model.id);
                if let Some(extra) = config_aliases {
                    for alias in extra {
                        if !model.aliases.contains(alias) {
                            model.aliases.push(alias.clone());
                        }
                    }
                }
                model.efforts = efforts.remove(&model.id);
                let default_source = if has_default_row {
                    model.default_effort.as_ref().map(|_| OVERVIEW)
                } else {
                    model.default_effort = model.efforts.as_ref().map(|_| "high".into());
                    model.default_effort.as_ref().map(|_| EFFORT)
                };
                model.provenance = Some(provenance(
                    &observed_at,
                    config_aliases.is_some(),
                    model.efforts.is_some(),
                    default_source,
                ));
            }
            Ok(models)
        })
    }
}

fn provenance(
    observed_at: &str,
    config_aliases: bool,
    efforts: bool,
    default_source: Option<Document>,
) -> BTreeMap<String, FactProvenance> {
    let mut facts: BTreeMap<_, _> = [
        "canonical_model",
        "display_name",
        "available",
        "hidden",
        "context_length",
        "max_output_tokens",
        "latency_class",
        "input_modalities",
        "reasoning",
    ]
    .into_iter()
    .map(|key| (key.into(), OVERVIEW.fact(observed_at)))
    .collect();
    let alias_doc = if config_aliases { CONFIG } else { OVERVIEW };
    facts.insert("aliases".into(), alias_doc.fact(observed_at));
    facts.insert("is_default".into(), CONFIG.fact(observed_at));
    if efforts {
        facts.insert("supported_efforts".into(), EFFORT.fact(observed_at));
    }
    if let Some(source) = default_source {
        facts.insert("default_effort".into(), source.fact(observed_at));
    }
    facts
}

fn parse_overview(doc: &str) -> Option<(Vec<CapabilityModel>, bool)> {
    let heading = doc
        .lines()
        .find(|line| matches!(line.trim(), "## Latest models" | "## Compare models"))?;
    let (_, section) = doc.split_once(heading)?;
    let section = section.split("\n## ").next()?;
    let table = table(section, &["feature"])?;
    let rows: BTreeMap<_, _> = table
        .rows
        .iter()
        .map(|row| (row[0].to_lowercase(), &row[1..]))
        .collect();
    let ids = rows.get("claude api id")?;
    let aliases = rows.get("claude api alias")?;
    let thinking = rows.iter().find(|(key, _)| key.starts_with("thinking"))?.1;
    let latency = rows.get("comparative latency")?;
    let contexts = rows.get("context window")?;
    let outputs = rows.get("max output")?;
    let defaults = rows.get("default effort");

    let mut models = Vec::new();
    let mut seen = BTreeSet::new();
    for (i, name) in table.headers[1..].iter().enumerate() {
        let id = &ids[i];
        if !claude_id(id) || !seen.insert(id) || name.is_empty() || aliases[i].is_empty() {
            return None;
        }
        let thinking = thinking[i].to_lowercase();
        let latency = latency[i].to_lowercase();
        if !(thinking.starts_with("adaptive") || thinking.starts_with("extended"))
            || !matches!(latency.as_str(), "slower" | "moderate" | "fast" | "fastest")
        {
            return None;
        }
        let mut model = CapabilityModel::new(id.clone(), name.clone());
        model.aliases.push(aliases[i].clone());
        model.context_length = Some(token_count(&contexts[i])?);
        model.max_output_tokens = Some(token_count(&outputs[i])?);
        model.reasoning_known = true;
        if let Some(defaults) = defaults {
            let value = defaults[i].to_lowercase();
            if !matches!(value.as_str(), "" | "-" | "—") {
                if !EFFORT_ORDER.contains(&value.as_str()) {
                    return None;
                }
                model.default_effort = Some(value);
            }
        }
        model.latency_class = Some(latency);
        model.input_modalities = Some(vec!["text".into(), "image".into()]);
        models.push(model);
    }
    (!models.is_empty()).then_some((models, defaults.is_some()))
}

fn parse_aliases(doc: &str, models: &[CapabilityModel]) -> Option<BTreeMap<String, Vec<String>>> {
    let aliases = table(doc, &["model alias", "behavior"])?;
    let providers = table(doc, &["provider", "opus", "sonnet"])?;
    let provider = providers
        .rows
        .iter()
        .find(|row| row[0].to_lowercase().contains("anthropic api"))?;
    let behaviors: BTreeMap<_, _> = aliases
        .rows
        .iter()
        .map(|row| (row[0].as_str(), row[1].to_lowercase()))
        .collect();
    behaviors.get("default")?;
    let mut result = BTreeMap::<String, Vec<String>>::new();
    // The documented Claude Code aliases are routing names, not catalog IDs.
    for (alias, family) in [
        ("fable", "fable"),
        ("opus", "opus"),
        ("opus[1m]", "opus"),
        ("opusplan", "opus"),
        ("sonnet", "sonnet"),
        ("sonnet[1m]", "sonnet"),
        ("haiku", "haiku"),
    ] {
        let behavior = behaviors.get(alias)?;
        let target = if let Some(col) = providers
            .headers
            .iter()
            .position(|header| header.eq_ignore_ascii_case(family))
        {
            let version = format!("Claude {}", provider[col]);
            models
                .iter()
                .find(|model| model.display_name.eq_ignore_ascii_case(&version))?
        } else {
            let mut family_models = models.iter().filter(|model| {
                model
                    .id
                    .strip_prefix("claude-")
                    .and_then(|id| id.split('-').next())
                    == Some(family)
            });
            let first = family_models.next()?;
            std::iter::once(first)
                .chain(family_models)
                .find(|model| behavior.contains(&model.display_name.to_lowercase()))
                .unwrap_or(first)
        };
        result
            .entry(target.id.clone())
            .or_default()
            .push(alias.into());
    }
    Some(result)
}

fn parse_efforts(
    doc: &str,
    models: &[CapabilityModel],
    has_default_row: bool,
) -> Option<BTreeMap<String, Vec<String>>> {
    let supported = effort_models(doc)?;
    let table = table(doc, &["level", "description", "typical use case"])?;
    let mut result = BTreeMap::new();
    for model in models
        .iter()
        .filter(|model| supported.contains(model.id.as_str()))
    {
        let display = model.display_name.to_lowercase();
        let mut levels = BTreeSet::new();
        for row in &table.rows {
            let description = row[1].to_lowercase();
            if !description.contains("available on") || description.contains(&display) {
                let level = row[0].to_lowercase();
                if level.is_empty() {
                    return None;
                }
                levels.insert(level);
            }
        }
        if levels.is_empty() || (!has_default_row && !levels.contains("high")) {
            return None;
        }
        let mut ordered: Vec<_> = EFFORT_ORDER
            .into_iter()
            .filter_map(|level| levels.take(level))
            .collect();
        ordered.extend(levels);
        result.insert(model.id.clone(), ordered);
    }
    (!result.is_empty()).then_some(result)
}

// Read the documented block-list shape without interpreting arbitrary YAML.
fn effort_models(doc: &str) -> Option<BTreeSet<&str>> {
    let mut lines = doc.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let mut metadata = Vec::new();
    loop {
        let line = lines.next()?;
        if line.trim_end() == "---" {
            break;
        }
        metadata.push(line);
    }
    let mut feature = metadata
        .into_iter()
        .skip_while(|line| line.trim_end() != "featureMetadata:");
    feature.next()?;
    let mut children = feature.take_while(|line| line.starts_with(' ') || line.trim().is_empty());
    let key = children.find(|line| line.trim() == "supportedModels:")?;
    let indent = key.len() - key.trim_start().len();
    let mut ids = BTreeSet::new();
    for line in children.filter(|line| !line.trim().is_empty()) {
        if line.len() - line.trim_start().len() <= indent {
            break;
        }
        let id = line.trim().strip_prefix("- ")?.trim();
        if !claude_id(id) {
            return None;
        }
        ids.insert(id);
    }
    (!ids.is_empty()).then_some(ids)
}

fn claude_id(id: &str) -> bool {
    id.strip_prefix("claude-").is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

fn token_count(cell: &str) -> Option<i32> {
    let value = cell.strip_suffix("tokens")?.trim_end();
    let (value, scale) = if let Some(value) = value.strip_suffix(['k', 'K']) {
        (value, 1_000u64)
    } else if let Some(value) = value.strip_suffix(['m', 'M']) {
        (value, 1_000_000)
    } else {
        (value, 1)
    };
    let (whole, fraction) = value
        .trim_end()
        .split_once('.')
        .unwrap_or((value.trim_end(), ""));
    let whole = whole.parse::<u64>().ok()?.checked_mul(scale)?;
    let extra = if fraction.is_empty() {
        0
    } else {
        let divisor = 10u64.checked_pow(u32::try_from(fraction.len()).ok()?)?;
        fraction.parse::<u64>().ok()?.checked_mul(scale)? / divisor
    };
    let count = i32::try_from(whole.checked_add(extra)?).ok()?;
    (count > 0).then_some(count)
}

struct Table {
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
}

fn table(doc: &str, prefix: &[&str]) -> Option<Table> {
    let mut lines = doc.lines();
    while let Some(line) = lines.next() {
        let Some(headers) = row(line) else { continue };
        if headers.len() < prefix.len()
            || !headers
                .iter()
                .zip(prefix)
                .all(|(header, expected)| header.eq_ignore_ascii_case(expected))
        {
            continue;
        }
        let separator = row(lines.next()?)?;
        if separator.len() != headers.len()
            || !separator.iter().all(|cell| {
                let dashes = cell.trim_matches(':');
                !dashes.is_empty() && dashes.bytes().all(|b| b == b'-')
            })
        {
            return None;
        }
        let rows: Vec<_> = lines.map_while(row).collect();
        if rows.is_empty() || rows.iter().any(|row| row.len() != headers.len()) {
            return None;
        }
        return Some(Table { headers, rows });
    }
    None
}

fn row(line: &str) -> Option<Vec<String>> {
    Some(
        line.trim()
            .strip_prefix('|')?
            .strip_suffix('|')?
            .split('|')
            .map(clean)
            .collect(),
    )
}

fn clean(cell: &str) -> String {
    let mut cell = cell.replace('`', "").replace("**", "");
    while let Some((start, end)) = cell
        .find('<')
        .and_then(|start| cell[start..].find('>').map(|end| (start, start + end)))
    {
        cell.replace_range(start..=end, "");
    }
    while let Some((start, middle, end)) = cell.find("](").and_then(|middle| {
        Some((
            cell[..middle].rfind('[')?,
            middle,
            middle + cell[middle..].find(')')?,
        ))
    }) {
        cell.replace_range(middle..=end, "");
        cell.remove(start);
    }
    cell.trim().into()
}
