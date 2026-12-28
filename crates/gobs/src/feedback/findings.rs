use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Deserializer};
use serde_json::{Number, Value};

use super::FeedbackError;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Findings {
    pub clusters: Vec<Cluster>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cluster {
    pub observation_ids: Vec<String>,
    pub cited_paths: Vec<String>,
    pub implementation_paths: Vec<String>,
    pub theme: String,
    pub classification: Classification,
    pub proposed_task: Option<Proposal>,
    pub digest_note: String,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Classification {
    Defect,
    GuidanceGap,
    Noise,
    Praise,
}

impl Classification {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Defect => "defect",
            Self::GuidanceGap => "guidance-gap",
            Self::Noise => "noise",
            Self::Praise => "praise",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Proposal {
    pub title: String,
    pub description: String,
    pub verification_evidence: String,
    #[serde(default, deserialize_with = "present")]
    priority: Option<Number>,
    // Python validates reviewer-proposed labels and supplies its own filing labels.
    #[serde(rename = "labels", default, deserialize_with = "present")]
    _labels: Option<Vec<String>>,
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    value: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(value).map(Some)
}

fn whole_priority(number: &Number) -> Option<i64> {
    match number.as_f64() {
        Some(1.0) => Some(1),
        Some(2.0) => Some(2),
        Some(3.0) => Some(3),
        Some(4.0) => Some(4),
        _ => None,
    }
}

impl Proposal {
    pub fn filing_priority(&self) -> i64 {
        self.priority.as_ref().and_then(whole_priority).unwrap_or(2)
    }
}

impl Cluster {
    pub fn actionable(&self) -> Option<&Proposal> {
        if matches!(
            self.classification,
            Classification::Defect | Classification::GuidanceGap
        ) {
            self.proposed_task.as_ref()
        } else {
            None
        }
    }
}

impl Findings {
    pub fn validate(value: &Value, observations: &[Value]) -> Result<Self, FeedbackError> {
        let findings = Self::deserialize(value)?;
        let mut actual = BTreeMap::new();
        for cluster in &findings.clusters {
            if cluster.observation_ids.is_empty() {
                return Err(FeedbackError::Invalid(
                    "a cluster needs at least one observation".into(),
                ));
            }
            if let Some(task) = &cluster.proposed_task
                && (task.verification_evidence.trim().is_empty()
                    || task
                        .priority
                        .as_ref()
                        .is_some_and(|value| whole_priority(value).is_none()))
            {
                return Err(FeedbackError::Invalid(
                    "invalid task verification evidence or priority".into(),
                ));
            }
            for id in &cluster.observation_ids {
                *actual.entry(id.as_str()).or_insert(0) += 1;
            }
        }
        let expected: BTreeSet<_> = observations
            .iter()
            .filter_map(|row| row["id"].as_str())
            .collect();
        let observed: BTreeSet<_> = actual.keys().copied().collect();
        let missing: Vec<_> = expected.difference(&observed).collect();
        let unknown: Vec<_> = observed.difference(&expected).collect();
        let repeated: Vec<_> = actual
            .into_iter()
            .filter_map(|(id, count)| (count != 1).then_some(id))
            .collect();
        if !missing.is_empty() || !unknown.is_empty() || !repeated.is_empty() {
            return Err(FeedbackError::Invalid(format!(
                "feedback coverage must include each frozen observation exactly once: missing={missing:?}, unknown={unknown:?}, repeated={repeated:?}"
            )));
        }
        Ok(findings)
    }
}
