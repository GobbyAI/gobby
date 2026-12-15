//! `FeatureDefaultConfig.populate_and_validate_candidates`
//! (`gobby.config.feature_base`) and `DaemonConfig.apply_generation_profile_defaults`,
//! which read and fill every feature section's `candidates`.

use super::{Port, ai, field, set, str_field, text};
use crate::json::Json;
use crate::validation::carrier;
use crate::validation::interpret::{self, Refusal, value_error};
use crate::validation::messages::{self, ErrorKind, LineError, Loc};
use crate::validation::schema::{Node, member};

const CANDIDATE: &str = "gobby.config.feature_base.FeatureCandidateConfig";
const DAEMON: &str = "gobby.config.app.DaemonConfig";
const REMOVED_SELECTOR: &str = "removed local: selector";

pub(super) fn lookup(name: &str) -> Option<Port> {
    match name {
        "gobby.config.app.DaemonConfig.apply_generation_profile_defaults" => {
            Some(apply_generation_profile_defaults)
        }
        _ => None,
    }
}

/// `FeatureDefaultConfig.populate_and_validate_candidates`: the profile's static
/// candidates when `input` names none, else the given ones validated.
///
/// Python's `_candidates_omitted` needs no port of its own: after this validator it is
/// true exactly when the candidates equal the profile's static ones.
pub(super) fn populate_and_validate_candidates(
    input: &Json,
    feature: &Json,
) -> Result<Json, Vec<LineError>> {
    let candidates = if member(input, "candidates").is_none() {
        let profile = str_field(feature, "profile");
        static_candidates(profile)
            .cloned()
            .ok_or_else(|| value_error(format!("no default candidates for profile {profile}")))?
    } else {
        match field(feature, "candidates") {
            Json::Array(candidates) => Json::Array(validate_feature_candidates(candidates)?),
            other => other.clone(),
        }
    };
    let mut populated = feature.clone();
    set(&mut populated, "candidates", candidates);
    Ok(populated)
}

/// `validate_feature_candidates`. A candidate with the removed `local:` selector
/// re-raises its own `ValidationError`, whose lines pydantic reports as they are; the
/// others are named together.
///
/// Python looks for the selector text in `str(exc)`: the errors' own text, and the
/// shortened input each one quotes.
fn validate_feature_candidates(candidates: &[Json]) -> Result<Vec<Json>, Vec<LineError>> {
    let schema = &carrier().candidate;
    let Some(model) = schema.refs.get(CANDIDATE) else {
        return Err(value_error(format!("the carrier names no {CANDIDATE}")));
    };
    let mut parsed = Vec::with_capacity(candidates.len());
    let mut invalid = Vec::new();
    for candidate in candidates {
        match interpret::validate_node(schema, model, candidate) {
            Ok(valid) => parsed.push(valid),
            Err(Refusal::Invalid(lines)) => {
                if messages::detail(&lines).contains(REMOVED_SELECTOR)
                    || lines
                        .iter()
                        .any(|line| preview_names_selector(quoted_input(line, candidate)))
                {
                    return Err(lines);
                }
                invalid.push(messages::value_repr(candidate));
            }
            Err(Refusal::Unported(functions)) => {
                return Err(functions
                    .into_iter()
                    .map(|name| LineError::new(ErrorKind::Unported(name)))
                    .collect());
            }
        }
    }
    if !invalid.is_empty() {
        return Err(value_error(format!(
            "feature candidates must use provider/model format: {}",
            invalid.join(", ")
        )));
    }
    Ok(ai::dedupe_normalized_candidates(&parsed))
}

/// The input pydantic quotes for `line`: the named member's value, or the whole
/// candidate when that member is missing or the candidate is a bare label.
fn quoted_input<'a>(line: &LineError, candidate: &'a Json) -> &'a Json {
    match line.loc.first() {
        Some(Loc::Key(key)) => member(candidate, key).unwrap_or(candidate),
        _ => candidate,
    }
}

/// Whether pydantic-core's `input_value=` keeps the selector text: it quotes a repr of
/// up to 50 bytes whole, and a longer one as its first 25 and last 24 bytes.
fn preview_names_selector(input: &Json) -> bool {
    let repr = messages::value_repr(input);
    repr.match_indices(REMOVED_SELECTOR).any(|(start, found)| {
        repr.len() <= 50 || start + found.len() <= 25 || start >= repr.len() - 24
    })
}

/// `iter_feature_default_configs(DaemonConfig)`: the dump path of every feature section,
/// which are the sections with a registered `candidates` key.
fn feature_sections() -> impl Iterator<Item = Vec<String>> {
    carrier()
        .specs()
        .iter()
        .filter(|spec| !spec.is_pattern())
        .filter_map(|spec| spec.key().strip_suffix(".candidates"))
        .map(|section| {
            section
                .split('.')
                // `gobby-tasks` is the alias of the field `gobby_tasks`.
                .map(|segment| segment.replace('-', "_"))
                .collect()
        })
}

/// `DEFAULT_PROFILE_CANDIDATES[profile]`, read from the default dump of a feature
/// section that uses the profile.
fn static_candidates(profile: &str) -> Option<&'static Json> {
    let mut root = carrier().candidate.refs.get(DAEMON)?;
    while let Node::Function { schema, .. } = root {
        root = schema;
    }
    let Node::Object { fields, .. } = root else {
        return None;
    };
    feature_sections().find_map(|path| {
        let (first, nested) = path.split_first()?;
        let Node::Default { value, .. } = &fields.iter().find(|field| field.name == *first)?.schema
        else {
            return None;
        };
        let section = nested
            .iter()
            .try_fold(value, |section, name| member(section, name))?;
        if text(member(section, "profile")?) == Some(profile) {
            member(section, "candidates")
        } else {
            None
        }
    })
}

fn section_mut<'a>(config: &'a mut Json, path: &[String]) -> Option<&'a mut Json> {
    path.iter().try_fold(config, |section, name| match section {
        Json::Object(entries) => entries
            .iter_mut()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value),
        _ => None,
    })
}

/// `DaemonConfig.apply_generation_profile_defaults`: the configured profile defaults
/// replace the static ones wherever a feature names no candidates.
fn apply_generation_profile_defaults(config: &Json) -> Result<Json, String> {
    let defaults = field(field(field(config, "ai"), "generation"), "profile_defaults");
    let mut applied = config.clone();
    if !matches!(defaults, Json::Object(entries) if !entries.is_empty()) {
        return Ok(applied);
    }
    for path in feature_sections() {
        let section = section_mut(&mut applied, &path)
            .ok_or_else(|| format!("{} is missing from the config", path.join(".")))?;
        let profile = str_field(section, "profile");
        // `GenerationConfig.validate_profile_defaults` already validated these.
        if let Some(configured) = member(defaults, profile)
            && static_candidates(profile) == Some(field(section, "candidates"))
        {
            set(section, "candidates", configured.clone());
        }
    }
    Ok(applied)
}
