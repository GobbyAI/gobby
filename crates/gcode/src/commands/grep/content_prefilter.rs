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
    // A scope predicate can become a semi-join. Materialize scoped selectors
    // so that join finishes before the probe reads chunk contents.
    let (materialization, predicate) = if conditions.is_empty() {
        ("", "TRUE".to_owned())
    } else {
        ("MATERIALIZED ", conditions.join(" AND "))
    };
    let rows = conn.query(
        &format!(
            "WITH scoped AS {materialization}(
                 SELECT visible.project_id, visible.file_path, visible.content_hash
                   FROM ({selectors}) visible
                  WHERE {predicate}
             )
             SELECT DISTINCT scoped.file_path FROM scoped
                  JOIN LATERAL (
                      SELECT 1 FROM code_content_chunks c
                      WHERE c.project_id = scoped.project_id
                        AND c.file_path = scoped.file_path
                        AND c.content_hash = scoped.content_hash
                        AND strpos(c.content, $3) > 0
                      LIMIT 1
                  ) matched ON TRUE"
        ),
        &params,
    )?;
    let files = rows
        .iter()
        .map(|row| row.try_get::<_, String>(0))
        .collect::<Result<Vec<String>, postgres::Error>>()?;
    Ok(files)
}
