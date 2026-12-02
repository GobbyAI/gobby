use std::collections::HashSet;

use postgres::{Client, Row};
use uuid::Uuid;

use crate::config::Context;
use crate::db;
use crate::models::Symbol;
use crate::visibility;

use super::common::ResolvedGraphSymbol;
use super::symbols::{
    search_symbols_by_name, search_symbols_by_name_visible, search_symbols_fts,
    search_symbols_fts_visible,
};

const EXACT_ID_MATCH_LIMIT: usize = 2;
const EXACT_QUALIFIED_NAME_MATCH_LIMIT: usize = 6;
const EXACT_NAME_MATCH_LIMIT: usize = 6;
const FUZZY_NAME_MATCH_LIMIT: usize = 6;

fn exact_symbol_matches_result(
    conn: &mut Client,
    project_id: &str,
    machine_id: Option<Uuid>,
    column: &str,
    input: &str,
    limit: usize,
) -> anyhow::Result<Vec<Symbol>> {
    let columns = db::symbol_select_columns("cs");
    let column = match column {
        "id" | "qualified_name" | "name" => column,
        _ => return Ok(Vec::new()),
    };
    // Both project_id and the id column are native uuid; non-uuid inputs
    // cannot match any row.
    let Ok(project_id) = db::id_param(project_id) else {
        return Ok(Vec::new());
    };
    // Without a resolvable machine identity no content version is visible.
    let Some(machine_id) = machine_id else {
        return Ok(Vec::new());
    };
    let input_uuid = if column == "id" {
        match db::id_param(input) {
            Ok(id) => Some(id),
            Err(_) => return Ok(Vec::new()),
        }
    } else {
        None
    };
    let machine_state = visibility::machine_state_condition("cs", "file_content_hash", "$4");
    let sql = format!(
        "SELECT {columns}
         FROM code_symbols cs
         WHERE cs.project_id = $1 AND cs.{column} = $2 AND {machine_state}
         ORDER BY cs.file_path ASC, cs.line_start ASC
         LIMIT $3"
    );
    let limit = limit as i64;
    let rows = if let Some(id) = input_uuid {
        conn.query(&sql, &[&project_id, &id, &limit, &machine_id])?
    } else {
        conn.query(&sql, &[&project_id, &input, &limit, &machine_id])?
    };
    let mut symbols = Vec::new();
    for row in &rows {
        match Symbol::from_row(row) {
            Ok(symbol) => symbols.push(symbol),
            Err(error) => log::warn!(
                "discarding malformed graph symbol row during exact {column} lookup \
                 for project_id={project_id} input={input:?}: id={} name={} file_path={}: {error}",
                row_string(row, "id"),
                row_string(row, "name"),
                row_string(row, "file_path"),
            ),
        }
    }
    Ok(symbols)
}

fn row_string(row: &Row, column: &str) -> String {
    row.try_get::<_, String>(column)
        .unwrap_or_else(|_| "<unavailable>".to_string())
}

fn suggestion_label(symbol: &Symbol) -> String {
    format!(
        "{} ({}:{})",
        symbol.qualified_name, symbol.file_path, symbol.line_start
    )
}

fn resolved_symbol(symbol: &Symbol) -> ResolvedGraphSymbol {
    ResolvedGraphSymbol {
        id: symbol.id.clone(),
        display_name: symbol.name.clone(),
        file_path: Some(symbol.file_path.clone()),
    }
}

pub fn resolve_graph_symbol_by_id(
    conn: &mut Client,
    symbol_id: &str,
    project_id: &str,
) -> anyhow::Result<Option<ResolvedGraphSymbol>> {
    let machine_id = visibility::local_machine_uuid_or_invisible();
    let matches = exact_symbol_matches_result(conn, project_id, machine_id, "id", symbol_id, 1)?;
    Ok(matches.first().map(resolved_symbol))
}

fn resolve_from_candidates(candidates: Vec<Symbol>) -> (Option<ResolvedGraphSymbol>, Vec<String>) {
    match candidates.len() {
        0 => (None, vec![]),
        1 => (Some(resolved_symbol(&candidates[0])), vec![]),
        _ => {
            let mut suggestions = Vec::new();
            let mut seen = HashSet::new();
            for symbol in &candidates {
                let label = suggestion_label(symbol);
                if seen.insert(label.clone()) {
                    suggestions.push(label);
                }
            }
            (None, suggestions)
        }
    }
}

fn decisive_resolution(
    candidates: Vec<Symbol>,
) -> Option<(Option<ResolvedGraphSymbol>, Vec<String>)> {
    let (resolved, suggestions) = resolve_from_candidates(candidates);
    (resolved.is_some() || !suggestions.is_empty()).then_some((resolved, suggestions))
}

/// Resolve user input to a canonical symbol id for graph queries.
///
/// Resolution is fail-closed: ambiguous matches return `None` with suggestions.
pub fn resolve_graph_symbol(
    conn: &mut Client,
    input: &str,
    project_id: &str,
) -> anyhow::Result<(Option<ResolvedGraphSymbol>, Vec<String>)> {
    let machine_id = visibility::local_machine_uuid_or_invisible();
    if let Some(exact) = decisive_resolution(exact_graph_symbol_candidates(
        conn, project_id, machine_id, input,
    )?) {
        return Ok(exact);
    }

    if let Some(result) = decisive_resolution(search_symbols_by_name(
        conn,
        input,
        project_id,
        None,
        None,
        &[],
        FUZZY_NAME_MATCH_LIMIT,
    )?) {
        return Ok(result);
    }

    let fts_results = search_symbols_fts(
        conn,
        input,
        project_id,
        None,
        None,
        &[],
        FUZZY_NAME_MATCH_LIMIT,
    )?;
    Ok(resolve_from_candidates(fts_results))
}

fn exact_graph_symbol_candidates(
    conn: &mut Client,
    project_id: &str,
    machine_id: Option<Uuid>,
    input: &str,
) -> anyhow::Result<Vec<Symbol>> {
    for (column, limit) in [
        ("id", EXACT_ID_MATCH_LIMIT),
        ("qualified_name", EXACT_QUALIFIED_NAME_MATCH_LIMIT),
        ("name", EXACT_NAME_MATCH_LIMIT),
    ] {
        let candidates =
            exact_symbol_matches_result(conn, project_id, machine_id, column, input, limit)?;
        if !candidates.is_empty() {
            return Ok(candidates);
        }
    }
    Ok(Vec::new())
}

/// Resolve an endpoint in the hub's selected project and machine.
pub(crate) fn resolve_graph_path_endpoint(
    conn: &mut Client,
    ctx: &Context,
    input: &str,
) -> anyhow::Result<Option<ResolvedGraphSymbol>> {
    let machine_id = visibility::machine_uuid_or_invisible(&ctx.machine_id);
    if let Ok(id) = Uuid::parse_str(input) {
        return Ok(exact_symbol_matches_result(
            conn,
            &ctx.project_id,
            machine_id,
            "id",
            &id.to_string(),
            1,
        )?
        .first()
        .map(resolved_symbol));
    }
    if let Some((resolved, _)) = decisive_resolution(exact_graph_symbol_candidates(
        conn,
        &ctx.project_id,
        machine_id,
        input,
    )?) {
        return Ok(resolved);
    }
    if let Some((resolved, _)) = decisive_resolution(search_symbols_by_name_visible(
        conn,
        input,
        ctx,
        None,
        None,
        &[],
        FUZZY_NAME_MATCH_LIMIT,
    )?) {
        return Ok(resolved);
    }
    let fts = search_symbols_fts_visible(conn, input, ctx, None, None, &[], FUZZY_NAME_MATCH_LIMIT);
    let candidates = match fts {
        Ok(candidates) => candidates,
        Err(error) => {
            // A hub without optional BM25 can still resolve IDs and names.
            let installed: bool = conn
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'pg_search')",
                    &[],
                )?
                .try_get(0)?;
            if installed {
                return Err(error);
            }
            return Ok(None);
        }
    };
    Ok(resolve_from_candidates(candidates).0)
}
