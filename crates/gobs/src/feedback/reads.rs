use std::collections::HashSet;

use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{FeedbackError, FeedbackReviewService, LIVE_REVIEWER, ReviewerIdentity};

/// Scope at the public HTTP or MCP read boundary.
#[derive(Clone, Copy)]
pub enum FeedbackReadScope {
    Operator,
    Project(Uuid),
    Assigned(ReviewerIdentity),
}

// The daily digest can include earlier runs outside the frozen batch's project.
const PROJECT_RUNS: &str = "SELECT to_jsonb(r) || jsonb_build_object('digest_md', NULL)
    FROM feedback_review_runs r
    CROSS JOIN LATERAL (SELECT CASE WHEN jsonb_typeof(r.observations) = 'array'
               THEN r.observations ELSE '[]'::jsonb END AS items) frozen
    WHERE ($2::uuid IS NULL OR r.id = $2) AND r.rows_considered > 0
      AND jsonb_array_length(frozen.items) = r.rows_considered
      AND NOT EXISTS (
          SELECT 1 FROM jsonb_array_elements(frozen.items) item
          LEFT JOIN session_feedback f ON f.id = CASE
              WHEN item->>'id' ~ '^[a-fA-F0-9]{8}(-[a-fA-F0-9]{4}){3}-[a-fA-F0-9]{12}$'
              THEN (item->>'id')::uuid END
          LEFT JOIN sessions s ON s.id = f.session_id AND s.id::text = item->>'session_id'
          WHERE s.project_id IS DISTINCT FROM $1
      )
    ORDER BY r.created_at DESC, r.id DESC LIMIT $3";

/// Filters for the newest-first feedback backlog view.
#[derive(Default)]
pub struct FeedbackFilter<'a> {
    pub unreviewed: bool,
    pub kind: Option<&'a str>,
    pub frequency: Option<&'a str>,
    pub disposition: Option<&'a str>,
}

impl FeedbackReviewService {
    pub async fn visible_run(
        &self,
        scope: FeedbackReadScope,
        id: Uuid,
    ) -> Result<Option<Value>, FeedbackError> {
        match scope {
            FeedbackReadScope::Operator => self.get_run(id).await,
            FeedbackReadScope::Project(project) => {
                let client = self.pool.get().await?;
                Ok(client
                    .query_opt(PROJECT_RUNS, &[&project, &Some(id), &1_i64])
                    .await?
                    .map(|row| row.get(0)))
            }
            FeedbackReadScope::Assigned(reviewer) => {
                let client = self.pool.get().await?;
                Ok(client
                    .query_opt(
                        &format!(
                            "SELECT to_jsonb(r) FROM feedback_review_runs r
                                  WHERE r.id = $5 AND r.status = 'running'
                                    AND r.actions->>'reviewer_agent_run_id' = $1::uuid::text
                                    AND EXISTS ({LIVE_REVIEWER} AND a.machine_id = $4)"
                        ),
                        &[
                            &reviewer.agent_run_id,
                            &reviewer.session_id,
                            &reviewer.project_id,
                            &reviewer.machine_id,
                            &id,
                        ],
                    )
                    .await?
                    .map(|row| row.get(0)))
            }
        }
    }

    pub async fn project_runs(
        &self,
        project: Uuid,
        limit: i64,
    ) -> Result<Vec<Value>, FeedbackError> {
        page_limit(limit)?;
        let client = self.pool.get().await?;
        Ok(client
            .query(PROJECT_RUNS, &[&project, &Option::<Uuid>::None, &limit])
            .await?
            .into_iter()
            .map(|row| row.get(0))
            .collect())
    }

    pub async fn project_backlog(&self, project: Uuid) -> Result<i64, FeedbackError> {
        let client = self.pool.get().await?;
        Ok(client
            .query_one(
                "SELECT count(*) FROM session_feedback f JOIN sessions s ON s.id = f.session_id
                 WHERE s.project_id = $1 AND NOT f.reviewed",
                &[&project],
            )
            .await?
            .get(0))
    }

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
        self.visible_observations_page(FeedbackReadScope::Operator, id, offset, limit)
            .await
    }

    pub async fn visible_observations_page(
        &self,
        scope: FeedbackReadScope,
        id: Uuid,
        offset: usize,
        limit: i64,
    ) -> Result<Value, FeedbackError> {
        let limit = page_limit(limit)?;
        let run = self.required_run(scope, id).await?;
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
        self.visible_results_page(FeedbackReadScope::Operator, id, offset, limit)
            .await
    }

    pub async fn visible_results_page(
        &self,
        scope: FeedbackReadScope,
        id: Uuid,
        offset: usize,
        limit: i64,
    ) -> Result<Value, FeedbackError> {
        let limit = page_limit(limit)?;
        let run = self.required_run(scope, id).await?;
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

    async fn required_run(
        &self,
        scope: FeedbackReadScope,
        id: Uuid,
    ) -> Result<Value, FeedbackError> {
        self.visible_run(scope, id)
            .await?
            .ok_or_else(|| match scope {
                FeedbackReadScope::Operator => {
                    FeedbackError::Invalid(format!("Unknown feedback review run: {id}"))
                }
                FeedbackReadScope::Project(_) | FeedbackReadScope::Assigned(_) => {
                    FeedbackError::Invalid("Unknown feedback review run".into())
                }
            })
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
