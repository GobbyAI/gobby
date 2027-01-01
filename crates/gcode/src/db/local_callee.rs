use std::collections::HashMap;

use postgres::GenericClient;

use super::ids::{id_param, id_string, opt_id_string};
use crate::index::indexer::IndexTimings;

const MODULE_ROOT_FILES: &[&str] = &[
    "mod.rs",
    "lib.rs",
    "main.rs",
    "__init__.py",
    "__init__.pyi",
    "index.js",
    "index.jsx",
    "index.ts",
    "index.tsx",
    "index.mjs",
    "index.cjs",
];

/// Resolve a cross-file local-import call target to its canonical `code_symbols`
/// id by `(candidate files, original name)`. Returns the real indexed id (no
/// UUID recompute, so a phantom edge is structurally impossible), or `None` when
/// nothing matches or the match is ambiguous.
///
/// Preference tiers, highest first:
/// 1. top-level (`parent_symbol_id IS NULL`) `function`/`class`
/// 2. `method`
/// 3. module-scoped `function` (Elixir `def` inside `defmodule`)
/// 4. top-level `type`
///
/// The best non-empty tier must contain exactly one symbol; otherwise the call
/// degrades to unresolved rather than risk a wrong edge.
///
/// When the exact-file query misses, module-root candidates (`mod.rs`, `lib.rs`,
/// `main.rs`, `__init__.py[i]`, `index.{js,jsx,ts,tsx,mjs,cjs}`) fall back to a
/// unique top-level `function`/`class`/`type` under that directory.
pub fn resolve_local_callee_symbol_id(
    conn: &mut impl GenericClient,
    project_id: &str,
    machine_id: &str,
    target_files: &[String],
    name: &str,
) -> anyhow::Result<Option<String>> {
    let request = [(target_files.to_vec(), name.to_string())];
    Ok(
        resolve_local_callee_symbol_ids(conn, project_id, machine_id, &request)?
            .pop()
            .flatten(),
    )
}

/// Batch form of [`resolve_local_callee_symbol_id`]: one answer per
/// `(candidate files, name)` request, in request order, with the same tiers and
/// fallback. Two statements at most however many requests: one exact-file query,
/// then one module-prefix query for the requests whose exact query found nothing.
/// An exact hit, even an ambiguous one, never falls through to the prefix query.
pub fn resolve_local_callee_symbol_ids(
    conn: &mut impl GenericClient,
    project_id: &str,
    machine_id: &str,
    requests: &[(Vec<String>, String)],
) -> anyhow::Result<Vec<Option<String>>> {
    let mut answers = vec![None; requests.len()];
    let live: Vec<usize> = (0..requests.len())
        .filter(|&slot| !requests[slot].0.is_empty() && !requests[slot].1.is_empty())
        .collect();
    if live.is_empty() {
        return Ok(answers);
    }
    let machine_id = id_param(machine_id)?;
    let project_id = id_param(project_id)?;
    let mut exact = SlotRequests::default();
    for &slot in &live {
        let (files, name) = &requests[slot];
        for file in files {
            exact.push(slot, [file.clone(), name.clone()])?;
        }
    }
    let rows = IndexTimings::sql("local_import_calls.lookup_exact", || {
        conn.query(
            &exact_callee_query(),
            &[
                &machine_id,
                &project_id,
                &exact.slots,
                &exact.columns[0],
                &exact.columns[1],
            ],
        )
    })?;
    let found = candidates_by_slot(&rows)?;
    let mut prefix = SlotRequests::default();
    for &slot in &live {
        if let Some(candidates) = found.get(&slot) {
            answers[slot] = select_local_callee_candidate_id(candidates);
            continue;
        }
        let (files, name) = &requests[slot];
        for module_prefix in module_root_like_prefixes(files) {
            prefix.push(slot, [module_prefix, name.clone()])?;
        }
    }
    if prefix.slots.is_empty() {
        return Ok(answers);
    }
    let kinds = ["function", "class", "type"];
    let rows = IndexTimings::sql("local_import_calls.lookup_prefix", || {
        conn.query(
            prefix_callee_query(),
            &[
                &machine_id,
                &project_id,
                &prefix.slots,
                &prefix.columns[0],
                &prefix.columns[1],
                &kinds.as_slice(),
            ],
        )
    })?;
    for (slot, candidates) in candidates_by_slot(&rows)? {
        answers[slot] = select_local_callee_candidate_id(&candidates);
    }
    Ok(answers)
}

fn exact_callee_query() -> String {
    // Keep the subquery correlated so the inherited leg can probe a pin by the
    // requested path before looking up its symbols.
    format!(
        "SELECT DISTINCT req.slot, s.id, s.kind, s.parent_symbol_id
         FROM unnest($3::int8[], $4::text[], $5::text[]) AS req(slot, file_path, name)
         CROSS JOIN LATERAL (
             SELECT s.id, s.kind, s.parent_symbol_id{LOCAL_SYMBOL_FROM}
               AND s.name = req.name
               AND s.file_path = req.file_path
             OFFSET 0
         ) s"
    )
}

fn prefix_callee_query() -> &'static str {
    // Match each distinct prefix against the file selectors first. Materialize
    // the file's matching symbols before restoring slots, so requests sharing
    // a prefix don't repeat its file probes. The visibility rules are the same
    // as LOCAL_SYMBOL_FROM, including shadowing without a symbol hit.
    "WITH req AS MATERIALIZED (
         SELECT * FROM unnest($3::int8[], $4::text[], $5::text[])
              AS r(slot, module_prefix, name)
     ), prefixes AS (
         SELECT module_prefix, array_agg(DISTINCT name) AS names
         FROM req
         GROUP BY module_prefix
     ), files AS MATERIALIZED (
         SELECT r.module_prefix, r.names, c.project_id, c.file_path, c.content_hash
         FROM prefixes r
         JOIN code_indexed_file_states c ON c.file_path LIKE r.module_prefix ESCAPE '#'
         WHERE c.machine_id = $1 AND c.project_id = $2
         UNION ALL
         SELECT r.module_prefix, r.names, p.source_project_id, p.file_path, p.content_hash
         FROM prefixes r
         JOIN code_overlay_pins p ON p.file_path LIKE r.module_prefix ESCAPE '#'
         WHERE p.machine_id = $1 AND p.overlay_project_id = $2
           AND NOT EXISTS (
               SELECT 1 FROM code_indexed_file_states shadow
               WHERE shadow.machine_id = $1 AND shadow.project_id = $2
                 AND shadow.file_path = p.file_path
           )
     ), matches AS MATERIALIZED (
         SELECT f.module_prefix, s.id, s.kind, s.parent_symbol_id, s.name
         FROM files f
         CROSS JOIN LATERAL (
             SELECT s.id, s.kind, s.parent_symbol_id, s.name FROM code_symbols s
             WHERE s.project_id = f.project_id AND s.file_path = f.file_path
               AND s.file_content_hash = f.content_hash AND s.name = ANY(f.names)
               AND s.parent_symbol_id IS NULL AND s.kind = ANY($6)
             OFFSET 0
         ) s
     )
     SELECT DISTINCT req.slot, s.id, s.kind, s.parent_symbol_id
     FROM matches s
     JOIN req ON req.module_prefix = s.module_prefix AND req.name = s.name"
}

/// Resolve Rust `Type::assoc()` calls whose UpperCamelCase qualifier came from a
/// local item import (`use crate::foo::Bar; Bar::new()`), one answer per
/// `(candidate files, qualifier, name)` request, in one statement. Each request
/// searches the files import resolution attributed to its qualifier. Only a method
/// whose `qualified_name` is `"{qualifier}::{name}"` matches (cross-file `impl`
/// blocks keep that name, see `parser::collapse_rust_impl_symbols`), and it must
/// be unique — a free `fn new` or another type's `new` never binds.
pub fn resolve_local_type_member_symbol_ids(
    conn: &mut impl GenericClient,
    project_id: &str,
    machine_id: &str,
    requests: &[(Vec<String>, String, String)],
) -> anyhow::Result<Vec<Option<String>>> {
    let mut answers = vec![None; requests.len()];
    let mut members = SlotRequests::default();
    for (slot, (files, qualifier, name)) in requests.iter().enumerate() {
        if qualifier.is_empty() || name.is_empty() {
            continue;
        }
        for file in files {
            members.push(
                slot,
                [file.clone(), name.clone(), format!("{qualifier}::{name}")],
            )?;
        }
    }
    if members.slots.is_empty() {
        return Ok(answers);
    }
    let machine_id = id_param(machine_id)?;
    let project_id = id_param(project_id)?;
    let rows = IndexTimings::sql("local_import_calls.lookup_member", || {
        conn.query(
            member_callee_query(),
            &[
                &machine_id,
                &project_id,
                &members.slots,
                &members.columns[0],
                &members.columns[1],
                &members.columns[2],
            ],
        )
    })?;
    for (slot, candidates) in candidates_by_slot(&rows)? {
        let ids: Vec<&String> = candidates.iter().map(|candidate| &candidate.id).collect();
        answers[slot] = unique_id(&ids);
    }
    Ok(answers)
}

fn member_callee_query() -> &'static str {
    // Resolve requested file visibility first, then probe the qualified-name
    // index once per visible project and qualified name. Keep the probe
    // correlated so the planner does not widen it into a scan by method kind.
    "WITH req AS MATERIALIZED (
         SELECT * FROM unnest($3::int8[], $4::text[], $5::text[], $6::text[])
                      AS r(slot, file_path, name, qualified_name)
     ), visible AS MATERIALIZED (
         SELECT r.*, c.project_id, c.content_hash
           FROM req r JOIN code_indexed_file_states c ON c.file_path = r.file_path
          WHERE c.machine_id = $1 AND c.project_id = $2
         UNION ALL
         SELECT r.*, p.source_project_id, p.content_hash
           FROM req r JOIN code_overlay_pins p ON p.file_path = r.file_path
          WHERE p.machine_id = $1 AND p.overlay_project_id = $2
            AND NOT EXISTS (
                SELECT 1 FROM code_indexed_file_states c
                 WHERE c.machine_id = $1 AND c.project_id = $2 AND c.file_path = p.file_path
            )
     ), names AS (
         SELECT DISTINCT project_id, qualified_name FROM visible
     ), methods AS MATERIALIZED (
         SELECT n.project_id, n.qualified_name, s.*
           FROM names n CROSS JOIN LATERAL (
               SELECT id, file_path, file_content_hash, name, kind, parent_symbol_id
                 FROM code_symbols s
                WHERE s.qualified_name = n.qualified_name
                  AND s.project_id = n.project_id AND s.kind = 'method'
               OFFSET 0
           ) s
     )
     SELECT DISTINCT v.slot, s.id, s.kind, s.parent_symbol_id
       FROM visible v JOIN methods s
         ON s.project_id = v.project_id AND s.qualified_name = v.qualified_name
        AND s.file_path = v.file_path AND s.file_content_hash = v.content_hash AND s.name = v.name"
}

/// Resolve JavaScript default imports, one answer per candidate-file request, in
/// one statement: the unique top-level `function`/`class`/`type` in the files.
pub fn resolve_default_import_symbol_ids(
    conn: &mut impl GenericClient,
    project_id: &str,
    machine_id: &str,
    requests: &[Vec<String>],
) -> anyhow::Result<Vec<Option<String>>> {
    let mut answers = vec![None; requests.len()];
    let mut defaults = SlotRequests::default();
    for (slot, files) in requests.iter().enumerate() {
        for file in files {
            defaults.push(slot, [file.clone()])?;
        }
    }
    if defaults.slots.is_empty() {
        return Ok(answers);
    }
    let machine_id = id_param(machine_id)?;
    let project_id = id_param(project_id)?;
    let target_kinds = ["function", "class", "type"];
    let sql = format!(
        "SELECT DISTINCT req.slot, s.id, s.kind, s.parent_symbol_id
         FROM unnest($3::int8[], $4::text[]) AS req(slot, file_path)
         CROSS JOIN LATERAL (
             SELECT s.id, s.kind, s.parent_symbol_id{LOCAL_SYMBOL_FROM}
               AND s.file_path = req.file_path
               AND s.parent_symbol_id IS NULL
               AND s.kind = ANY($5)
         ) s"
    );
    let rows = IndexTimings::sql("local_import_calls.lookup_default", || {
        conn.query(
            &sql,
            &[
                &machine_id,
                &project_id,
                &defaults.slots,
                &defaults.columns[0],
                &target_kinds.as_slice(),
            ],
        )
    })?;
    for (slot, candidates) in candidates_by_slot(&rows)? {
        answers[slot] = select_default_import_candidate_id(&candidates);
    }
    Ok(answers)
}

/// Parallel arrays for one `unnest` batch: the owning request slot of each row
/// plus `N` text columns. A request contributes one row per candidate file (or
/// module prefix); `SELECT DISTINCT` keeps a symbol that several of one request's
/// rows reach from counting twice, matching the single-request `= ANY` form.
struct SlotRequests<const N: usize> {
    slots: Vec<i64>,
    columns: [Vec<String>; N],
}

impl<const N: usize> Default for SlotRequests<N> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            columns: std::array::from_fn(|_| Vec::new()),
        }
    }
}

impl<const N: usize> SlotRequests<N> {
    fn push(&mut self, slot: usize, values: [String; N]) -> anyhow::Result<()> {
        self.slots.push(i64::try_from(slot)?);
        for (column, value) in self.columns.iter_mut().zip(values) {
            column.push(value);
        }
        Ok(())
    }
}

fn candidates_by_slot(
    rows: &[postgres::Row],
) -> anyhow::Result<HashMap<usize, Vec<LocalCalleeCandidate>>> {
    let mut by_slot: HashMap<usize, Vec<LocalCalleeCandidate>> = HashMap::new();
    for row in rows {
        let slot = usize::try_from(row.try_get::<_, i64>("slot")?)?;
        by_slot
            .entry(slot)
            .or_default()
            .push(candidate_from_row(row)?);
    }
    Ok(by_slot)
}

// The overlay's effective view: its own active symbols plus symbols of the
// content its pins serve for paths it does not shadow. A pinned provider that
// the overlay never re-indexed resolves here; the parent's moving rows never do.
const LOCAL_SYMBOL_FROM: &str = "
         FROM (
            SELECT s.*
            FROM code_symbols s
            JOIN code_indexed_file_states cifs
              ON cifs.project_id = s.project_id
             AND cifs.file_path = s.file_path
             AND cifs.content_hash = s.file_content_hash
             AND cifs.machine_id = $1
            WHERE s.project_id = $2
            UNION ALL
            SELECT s.*
            FROM code_overlay_pins p
            JOIN code_symbols s
              ON s.project_id = p.source_project_id
             AND s.file_path = p.file_path
             AND s.file_content_hash = p.content_hash
            WHERE p.machine_id = $1 AND p.overlay_project_id = $2
              AND NOT EXISTS (
                  SELECT 1 FROM code_indexed_file_states shadow
                  WHERE shadow.machine_id = $1 AND shadow.project_id = $2
                    AND shadow.file_path = p.file_path
              )
         ) s
         WHERE TRUE";

fn candidate_from_row(row: &postgres::Row) -> anyhow::Result<LocalCalleeCandidate> {
    Ok(LocalCalleeCandidate {
        id: id_string(row, "id")?,
        kind: row.try_get("kind")?,
        parent_symbol_id: opt_id_string(row, "parent_symbol_id")?,
    })
}

fn module_root_like_prefixes(target_files: &[String]) -> Vec<String> {
    let mut prefixes = Vec::new();
    for path in target_files {
        let Some(dir) = module_root_dir(path) else {
            continue;
        };
        let prefix = like_prefix(dir);
        if !prefixes.contains(&prefix) {
            prefixes.push(prefix);
        }
    }
    prefixes
}

fn module_root_dir(path: &str) -> Option<&str> {
    let (dir, name) = path.rsplit_once('/')?;
    MODULE_ROOT_FILES.contains(&name).then_some(dir)
}

fn like_prefix(dir: &str) -> String {
    let escaped = dir.replace('#', "##").replace('%', "#%").replace('_', "#_");
    format!("{escaped}/%")
}

#[derive(Debug)]
struct LocalCalleeCandidate {
    id: String,
    kind: String,
    parent_symbol_id: Option<String>,
}

fn select_local_callee_candidate_id(candidates: &[LocalCalleeCandidate]) -> Option<String> {
    let top_level: Vec<&String> = candidates
        .iter()
        .filter(|candidate| {
            candidate.parent_symbol_id.is_none()
                && matches!(candidate.kind.as_str(), "function" | "class")
        })
        .map(|candidate| &candidate.id)
        .collect();
    if !top_level.is_empty() {
        return unique_id(&top_level);
    }

    let methods: Vec<&String> = candidates
        .iter()
        .filter(|candidate| candidate.kind == "method")
        .map(|candidate| &candidate.id)
        .collect();
    if !methods.is_empty() {
        return unique_id(&methods);
    }

    // Elixir `def greet(name)` remains a function under its defmodule parent.
    // Non-Elixir nested functions are normalized to method in parser::link_parents,
    // so this tier only catches module-scoped Elixir functions. Multi-clause or
    // multi-arity defs still produce multiple same-name rows; the unique guard
    // keeps those ambiguous calls unresolved until resolution tracks arity.
    let module_scoped_functions: Vec<&String> = candidates
        .iter()
        .filter(|candidate| candidate.parent_symbol_id.is_some() && candidate.kind == "function")
        .map(|candidate| &candidate.id)
        .collect();
    if !module_scoped_functions.is_empty() {
        return unique_id(&module_scoped_functions);
    }

    // A top-level type (struct/enum/protocol/interface/...) is a valid
    // construction/initializer target. Checked last — only when no function,
    // class, or method matched — so it never overrides existing resolution for
    // any language; it just lets languages whose constructible types are kind
    // `type` (e.g. Swift structs/enums) resolve their initializer calls.
    let types: Vec<&String> = candidates
        .iter()
        .filter(|candidate| candidate.parent_symbol_id.is_none() && candidate.kind == "type")
        .map(|candidate| &candidate.id)
        .collect();
    unique_id(&types)
}

fn select_default_import_candidate_id(candidates: &[LocalCalleeCandidate]) -> Option<String> {
    let top_level: Vec<&String> = candidates
        .iter()
        .filter(|candidate| {
            candidate.parent_symbol_id.is_none()
                && matches!(candidate.kind.as_str(), "function" | "class" | "type")
        })
        .map(|candidate| &candidate.id)
        .collect();
    unique_id(&top_level)
}

fn unique_id(ids: &[&String]) -> Option<String> {
    match ids {
        [single] => Some((*single).clone()),
        _ => None,
    }
}

#[cfg(test)]
#[path = "local_callee/plan_tests.rs"]
mod plan_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn code_symbol_row(
        id: &str,
        kind: &str,
        parent_symbol_id: Option<&str>,
    ) -> LocalCalleeCandidate {
        LocalCalleeCandidate {
            id: id.to_string(),
            kind: kind.to_string(),
            parent_symbol_id: parent_symbol_id.map(str::to_string),
        }
    }

    #[test]
    fn resolves_unique_module_scoped_function_candidate() {
        let candidates = [code_symbol_row("greet-fn", "function", Some("app-greeter"))];

        assert_eq!(
            select_local_callee_candidate_id(&candidates),
            Some("greet-fn".to_string())
        );
    }

    #[test]
    fn method_tier_precedes_module_scoped_function_candidates() {
        let candidates = [
            code_symbol_row("greet-fn", "function", Some("app-greeter")),
            code_symbol_row("greet-method", "method", Some("app-greeter")),
        ];

        assert_eq!(
            select_local_callee_candidate_id(&candidates),
            Some("greet-method".to_string())
        );
    }

    #[test]
    fn leaves_ambiguous_module_scoped_function_candidates_unresolved() {
        let candidates = [
            code_symbol_row("greet-1", "function", Some("app-greeter")),
            code_symbol_row("greet-2", "function", Some("app-greeter")),
        ];

        assert_eq!(select_local_callee_candidate_id(&candidates), None);
    }

    #[test]
    fn default_import_selector_resolves_unique_top_level_candidate() {
        let candidates = [
            code_symbol_row("helper", "function", None),
            code_symbol_row("nested", "function", Some("helper")),
            code_symbol_row("method", "method", Some("helper")),
        ];

        assert_eq!(
            select_default_import_candidate_id(&candidates),
            Some("helper".to_string())
        );
    }

    #[test]
    fn default_import_selector_leaves_ambiguous_top_level_candidates_unresolved() {
        let candidates = [
            code_symbol_row("helper", "function", None),
            code_symbol_row("Widget", "class", None),
        ];

        assert_eq!(select_default_import_candidate_id(&candidates), None);
    }

    #[test]
    fn module_root_dir_maps_known_roots_and_ignores_plain_files() {
        assert_eq!(module_root_dir("pkg/__init__.py"), Some("pkg"));
        assert_eq!(module_root_dir("store/mod.rs"), Some("store"));
        assert_eq!(
            module_root_dir("crates/app/src/lib.rs"),
            Some("crates/app/src")
        );
        assert_eq!(module_root_dir("pkg/api.py"), None);
        assert_eq!(module_root_dir("index/api.rs"), None);
    }

    #[test]
    fn like_prefix_escapes_like_wildcards() {
        assert_eq!(like_prefix("pkg"), "pkg/%");
        assert_eq!(like_prefix("foo_bar"), "foo#_bar/%");
        assert_eq!(like_prefix("a%b#c"), "a#%b##c/%");
    }
}
