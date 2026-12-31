use postgres::Client;
use postgres::types::ToSql;

use super::{GrepFilters, GrepOptions, push_grep_sql_prefilters};
use crate::config::Context;
use crate::db;

/// The literal every matching line contains, when grep can prefilter on it.
///
/// Only case-sensitive, non-regex patterns qualify. `-w` stays sound because a
/// word match still contains the literal. Case-insensitive matching is excluded:
/// Postgres `lower()` and Rust's Unicode case folding disagree on some
/// characters, so a substring test could drop a match.
pub(super) fn content_literal<'a>(options: &GrepOptions<'a>) -> Option<&'a str> {
    let pattern = options.pattern;
    if options.ignore_case || pattern.is_empty() || pattern.contains('\n') {
        return None;
    }
    let is_literal = options.fixed_strings || regex::escape(pattern) == pattern;
    is_literal.then_some(pattern)
}

/// Files in the grep scope with a chunk that contains the literal. This is a
/// superset of the matching files: visibility and path checks still run on the
/// loaded rows, and every chunk of a listed file loads, so context lines survive.
pub(super) fn literal_files(
    conn: &mut Client,
    ctx: &Context,
    filters: &GrepFilters,
    literal: &str,
) -> anyhow::Result<Vec<String>> {
    let selectors = crate::visibility::visible_selectors_sql(ctx, "$1", "$2");
    let machine_id = db::id_param(&ctx.machine_id)?;
    let project_id = db::id_param(crate::visibility::scope_project_id(ctx))?;
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&machine_id, &project_id, &literal];
    let mut conditions = Vec::new();
    push_grep_sql_prefilters(&mut conditions, &mut params, "visible", filters);
    let predicate = if conditions.is_empty() {
        "TRUE".to_owned()
    } else {
        conditions.join(" AND ")
    };
    // Repeat the indexed identity predicates in CASE so the planner cannot
    // evaluate strpos on a different chunk version before the WHERE terms.
    let rows = conn.query(
        &format!(
            "SELECT DISTINCT visible.file_path FROM ({selectors}) visible
                  JOIN LATERAL (
                      SELECT 1 FROM code_content_chunks c
                      WHERE c.project_id = visible.project_id
                        AND c.file_path = visible.file_path
                        AND c.content_hash = visible.content_hash
                        AND CASE WHEN c.project_id = visible.project_id
                                   AND c.file_path = visible.file_path
                                   AND c.content_hash = visible.content_hash
                                 THEN strpos(c.content, $3) > 0
                                 ELSE FALSE END
                      LIMIT 1
                  ) matched ON TRUE
                  WHERE {predicate}"
        ),
        &params,
    )?;
    let files = rows
        .iter()
        .map(|row| row.try_get::<_, String>(0))
        .collect::<Result<Vec<String>, postgres::Error>>()?;
    Ok(files)
}
