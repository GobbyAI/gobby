//! The YAML deferral object of a deferred section.

use std::fmt;

use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, Visitor},
};

use super::{
    PlanSectionDetailErrorKind as DetailError, is_dotted_id, is_plan_whitespace,
    yaml_shape::{Scalar, SkippedMapping, YamlShape},
};

#[derive(Debug, PartialEq, Eq)]
pub struct PlanDeferral {
    pub task_ref: String,
    pub reason: String,
    pub owner: String,
    pub original_acceptance_ids: Vec<String>,
    pub raw_block: String,
}

type OriginalItems = YamlShape<SkippedMapping, Vec<Scalar>>;
type DeferralMapping = YamlShape<DeferralFields, IgnoredAny>;

#[derive(Deserialize)]
struct DeferralFields {
    task_ref: Option<Scalar>,
    reason: Option<Scalar>,
    owner: Option<Scalar>,
    original_acceptance_items: Option<OriginalItems>,
}

struct DeferralWrapper(Option<DeferralFields>);

impl<'de> Deserialize<'de> for DeferralWrapper {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(WrapperVisitor)
    }
}

struct WrapperVisitor;

impl<'de> Visitor<'de> for WrapperVisitor {
    type Value = DeferralWrapper;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a single deferral mapping")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let Some(key) = map.next_key::<String>()? else {
            return Ok(DeferralWrapper(None));
        };
        let mut fields = if key == "deferral" {
            match map.next_value::<DeferralMapping>()? {
                YamlShape::Mapping(fields) => Some(fields),
                _ => None,
            }
        } else {
            map.next_value::<IgnoredAny>()?;
            None
        };
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {
            fields = None;
        }
        Ok(DeferralWrapper(fields))
    }
}

fn required_scalar(
    field: &'static str,
    value: Option<Scalar>,
) -> Result<String, DetailError<'static>> {
    match value {
        Some(YamlShape::Text(text) | YamlShape::OtherScalar(Some(text))) if !text.is_empty() => {
            Ok(text)
        }
        Some(YamlShape::Boolean(true)) => Ok("True".into()),
        Some(YamlShape::Mapping(SkippedMapping { is_empty: false })) => {
            Err(DetailError::InvalidDeferralField { field })
        }
        Some(YamlShape::Sequence(items)) if !items.is_empty() => {
            Err(DetailError::InvalidDeferralField { field })
        }
        _ => Err(DetailError::MissingDeferralFields {
            fields: vec![field],
        }),
    }
}

fn original_ids(value: Option<OriginalItems>) -> Result<Vec<String>, DetailError<'static>> {
    let missing = || DetailError::MissingDeferralFields {
        fields: vec!["original_acceptance_items"],
    };
    let items = match value {
        Some(YamlShape::Sequence(items)) if !items.is_empty() => items,
        Some(
            YamlShape::Sequence(_)
            | YamlShape::Mapping(SkippedMapping { is_empty: true })
            | YamlShape::OtherScalar(None)
            | YamlShape::Boolean(false),
        )
        | None => return Err(missing()),
        Some(YamlShape::Text(text)) if text.is_empty() => return Err(missing()),
        _ => return Err(DetailError::OriginalAcceptanceItemsNotList),
    };
    items
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
            let YamlShape::Text(text) = value else {
                return Err(DetailError::OriginalAcceptanceItemNotScalar { index: index + 1 });
            };
            let id = text.trim_matches(is_plan_whitespace).to_owned();
            if is_dotted_id(&id) {
                Ok(id)
            } else {
                Err(DetailError::InvalidAcceptanceId { item_id: id.into() })
            }
        })
        .collect()
}

pub(super) fn parse_deferral(raw_block: String) -> Result<PlanDeferral, DetailError<'static>> {
    // The caller already holds the local agent-authored plan. Decode only its typed
    // fields, skipping unused subtrees. This data grants no authority; the pinned
    // decoder bounds nesting and alias traversals, including aliases in the ID list.
    // A blank block decodes to None.
    let document: Option<YamlShape<DeferralWrapper, IgnoredAny>> =
        serde_yaml::from_str(&raw_block).map_err(|_| DetailError::InvalidDeferralYaml)?;
    let Some(YamlShape::Mapping(DeferralWrapper(fields))) = document else {
        return Err(DetailError::InvalidDeferralMapping);
    };
    let fields = fields.ok_or(DetailError::InvalidDeferralWrapper)?;
    let task_ref = required_scalar("task_ref", fields.task_ref);
    let reason = required_scalar("reason", fields.reason);
    let owner = required_scalar("owner", fields.owner);
    let original_items = original_ids(fields.original_acceptance_items);

    // Python names every missing field before it looks at any value.
    let errors = [
        task_ref.as_ref().err(),
        reason.as_ref().err(),
        owner.as_ref().err(),
        original_items.as_ref().err(),
    ];
    let mut missing = Vec::new();
    for error in errors.into_iter().flatten() {
        if let DetailError::MissingDeferralFields { fields } = error {
            missing.extend(fields);
        }
    }
    if !missing.is_empty() {
        return Err(DetailError::MissingDeferralFields { fields: missing });
    }
    // Python accepts a structured text field, so its complaint about the items wins.
    let original_acceptance_ids = original_items?;
    Ok(PlanDeferral {
        task_ref: task_ref?,
        reason: reason?,
        owner: owner?,
        original_acceptance_ids,
        raw_block,
    })
}
