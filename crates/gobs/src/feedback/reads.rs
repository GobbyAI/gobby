use std::collections::HashSet;

use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{FeedbackError, FeedbackReviewService};

/// Filters for the newest-first feedback backlog view.
#[derive(Default)]
pub struct FeedbackFilter<'a> {
    pub unreviewed: bool,
    pub kind: Option<&'a str>,
    pub frequency: Option<&'a str>,
    pub disposition: Option<&'a str>,
}

impl FeedbackReviewService {
    pub async fn get_run(&self, id: Uuid) -> Result<Option<Value>, FeedbackError> {
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                "SELECT to_jsonb(r) FROM feedback_review_runs r WHERE id = $1",
                &[&id],
            )
            .await?;
        Ok(row.map(|row| row.get(0)))
    }

    pub async fn latest_run(&self) -> Result<Option<Value>, FeedbackError> {
        let client = self.pool.get().await?;
        let row = client.query_opt(
            "SELECT to_jsonb(r) FROM feedback_review_runs r ORDER BY created_at DESC, id DESC LIMIT 1", &[],
        ).await?;
        Ok(row.map(|row| row.get(0)))
    }

    pub async fn list_runs(&self, limit: i64) -> Result<Vec<Value>, FeedbackError> {
        page_limit(limit)?;
        let client = self.pool.get().await?;
        Ok(client.query(
            "SELECT to_jsonb(r) - 'observations' FROM feedback_review_runs r ORDER BY created_at DESC, id DESC LIMIT $1",
            &[&limit],
        ).await?.iter().map(|row| row.get(0)).collect())
    }

    pub async fn backlog_count(&self) -> Result<i64, FeedbackError> {
        let client = self.pool.get().await?;
        Ok(client
            .query_one(
                "SELECT count(*) FROM session_feedback WHERE NOT reviewed",
                &[],
            )
            .await?
            .get(0))
    }

    pub async fn list_feedback(
        &self,
        limit: i64,
        filter: FeedbackFilter<'_>,
    ) -> Result<Vec<Value>, FeedbackError> {
        page_limit(limit)?;
        let client = self.pool.get().await?;
        Ok(client
            .query(
                "SELECT to_jsonb(f) FROM session_feedback f
              WHERE (NOT $1 OR NOT reviewed) AND ($2::text IS NULL OR kind = $2)
                AND ($3::text IS NULL OR frequency = $3) AND ($4::text IS NULL OR disposition = $4)
              ORDER BY created_at DESC, id DESC LIMIT $5",
                &[
                    &filter.unreviewed,
                    &filter.kind,
                    &filter.frequency,
                    &filter.disposition,
                    &limit,
                ],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect())
    }

    pub async fn observations_page(
        &self,
        id: Uuid,
        offset: usize,
        limit: i64,
    ) -> Result<Value, FeedbackError> {
        let limit = page_limit(limit)?;
        let run = self.required_run(id).await?;
        let observations = array(&run["observations"]);
        let items = page(observations, offset, limit);
        Ok(json!({
            "run_id": id, "observations": items, "total": observations.len(),
            "next_offset": next_offset(observations.len(), offset, items.len()),
            "historical_inputs_missing": observations.is_empty(),
        }))
    }

    pub async fn results_page(
        &self,
        id: Uuid,
        offset: usize,
        limit: i64,
    ) -> Result<Value, FeedbackError> {
        let limit = page_limit(limit)?;
        let run = self.required_run(id).await?;
        let clusters = array(&run["findings"]["clusters"]);
        let items = page(clusters, offset, limit);
        let ids: HashSet<_> = items
            .iter()
            .flat_map(|cluster| array(&cluster["observation_ids"]))
            .filter_map(Value::as_str)
            .collect();
        let actions = &run["actions"];
        let outcomes: Map<_, _> = ["filed", "suppressed", "deferred", "failed", "retained"]
            .into_iter()
            .map(|key| {
                let matches = array(&actions[key])
                    .iter()
                    .filter(|outcome| {
                        array(&outcome["observation_ids"])
                            .iter()
                            .filter_map(Value::as_str)
                            .any(|id| ids.contains(id))
                    })
                    .cloned()
                    .collect();
                (key.into(), Value::Array(matches))
            })
            .collect();
        Ok(json!({
            "run_id": id, "status": run["status"], "error": run["error"],
            "clusters": items, "outcomes": outcomes, "review_attempts": array(&actions["review_attempts"]),
            "total": clusters.len(), "next_offset": next_offset(clusters.len(), offset, items.len()),
        }))
    }

    async fn required_run(&self, id: Uuid) -> Result<Value, FeedbackError> {
        self.get_run(id)
            .await?
            .ok_or_else(|| FeedbackError::Invalid(format!("Unknown feedback review run: {id}")))
    }
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn page_limit(limit: i64) -> Result<usize, FeedbackError> {
    usize::try_from(limit)
        .ok()
        .filter(|limit| (1..=100).contains(limit))
        .ok_or_else(|| FeedbackError::Invalid("limit must be between 1 and 100".into()))
}

fn page(data: &[Value], offset: usize, limit: usize) -> &[Value] {
    data.get(offset..offset.saturating_add(limit).min(data.len()))
        .unwrap_or_default()
}

fn next_offset(total: usize, offset: usize, count: usize) -> Option<usize> {
    let next = offset.saturating_add(count);
    (next < total).then_some(next)
}
