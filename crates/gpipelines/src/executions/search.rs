//! Text search and reference resolution over pipeline executions.

use gobby_core::domain_error::DomainError;
use uuid::Uuid;

use super::{
    ExecutionSearch, ExecutionStatus, ExecutionStore, PipelineExecution, check_page, column,
    executions, first_count, validation,
};

impl ExecutionSearch<'_> {
    /// The OR-joined match conditions, all bound to the escaped pattern in `$2`.
    fn like_clause(&self) -> String {
        let mut conditions = vec!["pe.pipeline_name LIKE $2 ESCAPE '\\'"];
        if self.search_errors {
            conditions.push("se.error LIKE $2 ESCAPE '\\'");
        }
        if self.search_outputs {
            conditions.push("CAST(se.output_json AS TEXT) LIKE $2 ESCAPE '\\'");
        }
        conditions.join(" OR ")
    }

    /// `FROM ... WHERE ...` of a search: `$1` project scope, `$2` pattern, `$3` status.
    /// The status clause sits outside the parenthesised OR, so it binds every branch.
    fn join_and_filter_sql(&self) -> String {
        format!(
            "FROM pipeline_executions pe
             LEFT JOIN step_executions se ON se.execution_id = pe.id
             WHERE ($1::uuid IS NULL OR pe.project_id = $1)
               AND ({}) AND ($3::text IS NULL OR pe.status = $3)",
            self.like_clause()
        )
    }

    fn pattern(&self) -> String {
        format!("%{}%", escape_like(self.query))
    }
}

impl ExecutionStore {
    pub async fn search_executions(
        &self,
        search: ExecutionSearch<'_>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<PipelineExecution>, DomainError> {
        check_page(limit, offset)?;
        let pattern = search.pattern();
        let status = search.status.map(ExecutionStatus::as_str);
        let rows = self
            .read(
                &format!(
                    "SELECT DISTINCT pe.* {}
                     ORDER BY pe.created_at DESC
                     LIMIT $4 OFFSET $5",
                    search.join_and_filter_sql()
                ),
                &[&self.project_id, &pattern, &status, &limit, &offset],
            )
            .await?;
        executions(&rows)
    }

    pub async fn count_search_executions(
        &self,
        search: ExecutionSearch<'_>,
    ) -> Result<i64, DomainError> {
        let pattern = search.pattern();
        let status = search.status.map(ExecutionStatus::as_str);
        let rows = self
            .read(
                &format!(
                    "SELECT COUNT(*) AS cnt FROM (
                         SELECT DISTINCT pe.id {}
                     ) AS matching_executions",
                    search.join_and_filter_sql()
                ),
                &[&self.project_id, &pattern, &status],
            )
            .await?;
        first_count(&rows)
    }

    pub async fn resolve_execution_reference(&self, reference: &str) -> Result<Uuid, DomainError> {
        if let Some(id) = parse_full_uuid(reference)
            && let Some(execution) = self.get_execution(id).await?
        {
            return Ok(execution.id);
        }
        let pattern = format!("{}%", escape_like(reference));
        let rows = self
            .read(
                "SELECT id FROM pipeline_executions
                 WHERE id::text LIKE $1 ESCAPE '\\' AND ($2::uuid IS NULL OR project_id = $2)
                 ORDER BY id ASC
                 LIMIT 2",
                &[&pattern, &self.project_id],
            )
            .await?;
        match rows.as_slice() {
            [row] => column(row, "id"),
            [] => Err(validation(format!(
                "Cannot resolve execution reference: {reference}"
            ))),
            _ => Err(validation(format!(
                "Execution reference is ambiguous: {reference}"
            ))),
        }
    }
}

/// Escapes `\`, `%` and `_` for `LIKE ... ESCAPE '\'`, backslash first.
fn escape_like(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Python's `is_full_uuid`: 36 characters that `uuid.UUID` accepts once its
/// `urn:`/`uuid:` prefixes, surrounding braces and hyphens are removed.
fn parse_full_uuid(reference: &str) -> Option<Uuid> {
    if reference.chars().count() != 36 {
        return None;
    }
    let stripped = reference.replace("urn:", "").replace("uuid:", "");
    let hex: String = stripped
        .trim_matches(['{', '}'])
        .chars()
        .filter(|&character| character != '-')
        .collect();
    if hex.len() != 32 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Uuid::try_parse(&hex).ok()
}
