//! Engine-backed checks of the CALLS and DEFINES edge shape, and of the two source paths the file
//! calls reader returns, on the isolated store.
//!
//! Each test reaches only the store `gobby_test_support::falkor_store::isolated_falkor` admits
//! (which refuses the live store's address), returns early when `GOBBY_TEST_FALKOR_PASSWORD` is
//! unset, and writes into a uniquely named graph that is deleted when the test ends.

use std::collections::{BTreeMap, BTreeSet};

use super::*;
use gobby_core::falkor::GraphClient;

const PROJECT: &str = "p-edge-shape";
const FILE: &str = "src/shape.rs";
const HASH: &str = "hash-shape";

/// Drops the uniquely named graph when the test ends, assertion failures included.
struct LiveGraph(GraphClient);

impl Drop for LiveGraph {
    fn drop(&mut self) {
        if let Err(error) = self.0.delete_graph() {
            eprintln!("could not delete the live edge-shape test graph: {error:#}");
        }
    }
}

fn live_graph(prefix: &str) -> anyhow::Result<Option<LiveGraph>> {
    let Some(store) = gobby_test_support::falkor_store::isolated_falkor()? else {
        return Ok(None);
    };
    let config = gobby_core::config::FalkorConfig {
        host: store.host,
        port: store.port,
        password: Some(store.password),
    };
    let graph_name = gobby_test_support::falkor_store::unique_graph_name(prefix);
    Ok(Some(LiveGraph(GraphClient::from_config(
        &config,
        &graph_name,
    )?)))
}

fn symbol(id: &str, name: &str, line: usize) -> crate::models::Symbol {
    crate::models::Symbol {
        id: id.to_string(),
        project_id: PROJECT.to_string(),
        file_path: FILE.to_string(),
        name: name.to_string(),
        qualified_name: format!("shape::{name}"),
        kind: "function".to_string(),
        language: "rust".to_string(),
        byte_start: line * 10,
        byte_end: line * 10 + 5,
        line_start: line,
        line_end: line + 2,
        signature: None,
        docstring: None,
        parent_symbol_id: None,
        file_content_hash: HASH.to_string(),
        content_hash: String::new(),
        summary: None,
        created_at: String::new(),
        updated_at: String::new(),
    }
}

/// Projects one file through the production writer: two symbols, a call of each target kind
/// (an indexed symbol, an external symbol and an unresolved callee) and one import.
fn write_sample_file(client: &mut GraphClient) -> anyhow::Result<()> {
    let definitions = [symbol("sym-run", "run", 3), symbol("sym-help", "help", 9)];
    let calls = [
        CallRelation::new("sym-run".into(), "help".into(), FILE.into(), 4)
            .with_symbol_target("sym-help".into()),
        CallRelation::new("sym-run".into(), "dumps".into(), FILE.into(), 5)
            .with_external_target("dumps".into(), "json".into()),
        CallRelation::new("sym-run".into(), "mystery".into(), FILE.into(), 6),
    ];
    let imports = [ImportRelation {
        file_path: FILE.to_string(),
        module_name: "crate::dep".to_string(),
    }];
    let mut graph = CodeGraph::new(PROJECT, client);
    graph.ensure_project_indexes()?;
    graph.sync_file(FILE, HASH, &imports, &definitions, &calls, &[], false)?;
    Ok(())
}

/// Every relationship leaving a node of the project, as its type and its sorted property keys.
fn edge_keys(client: &mut GraphClient) -> anyhow::Result<BTreeMap<String, Vec<Vec<String>>>> {
    let params = std::collections::HashMap::from([(
        "project".to_string(),
        crate::graph::typed_query::cypher_string_literal(PROJECT),
    )]);
    let rows = client.query(
        "MATCH (n {project: $project})-[r]->() RETURN type(r) AS kind, keys(r) AS keys",
        Some(params),
    )?;
    let mut shapes = BTreeMap::<String, Vec<Vec<String>>>::new();
    for row in rows {
        let kind = row
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut keys = row
            .get("keys")
            .and_then(serde_json::Value::as_array)
            .map(|keys| {
                keys.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        keys.sort();
        shapes.entry(kind).or_default().push(keys);
    }
    Ok(shapes)
}

fn sorted(keys: &[&str]) -> Vec<String> {
    let mut keys = keys.iter().map(|key| key.to_string()).collect::<Vec<_>>();
    keys.sort();
    keys
}

/// The writer stores only what no reader can derive: CALLS keeps its MERGE key and the sync
/// token, DEFINES keeps the content hash and the sync token, and IMPORTS is unchanged.
#[test]
fn calls_and_defines_write_no_derived_metadata() -> anyhow::Result<()> {
    let Some(mut live) = live_graph("gcode_edge_shape_write")? else {
        return Ok(());
    };
    write_sample_file(&mut live.0)?;

    let shapes = edge_keys(&mut live.0)?;
    assert_eq!(
        shapes.get("IMPORTS"),
        Some(&vec![sorted(&[
            "content_hash",
            "provenance",
            "confidence",
            "source_system",
            "source_file_path",
            "sync_token",
        ])]),
        "IMPORTS keeps its full property set: {shapes:?}"
    );
    let slim_calls = sorted(&["file", "line", "content_hash", "sync_token"]);
    let slim_defines = sorted(&["content_hash", "sync_token"]);
    assert_eq!(
        shapes.get("CALLS"),
        Some(&vec![slim_calls; 3]),
        "every CALLS edge stores exactly file, line, content_hash and sync_token: {shapes:?}"
    );
    assert_eq!(
        shapes.get("DEFINES"),
        Some(&vec![slim_defines; 2]),
        "every DEFINES edge stores exactly content_hash and sync_token: {shapes:?}"
    );
    Ok(())
}

/// Nanoseconds since the Unix epoch, the clock the sync token reads.
fn epoch_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

/// The sync token is a string of exactly two decimal numbers joined by one colon: the
/// nanoseconds since the Unix epoch at the sync, then the in-process counter. No file path and no
/// process id ride on every edge.
#[test]
fn sync_token_is_decimal_nanoseconds_and_a_counter_joined_by_a_colon() -> anyhow::Result<()> {
    let Some(mut live) = live_graph("gcode_edge_shape_token")? else {
        return Ok(());
    };
    let before = epoch_nanos();
    write_sample_file(&mut live.0)?;
    let after = epoch_nanos();

    let params = std::collections::HashMap::from([(
        "project".to_string(),
        crate::graph::typed_query::cypher_string_literal(PROJECT),
    )]);
    let rows = live.0.query(
        "MATCH (n {project: $project})-[r]->() WHERE type(r) IN ['CALLS', 'DEFINES'] \
         RETURN DISTINCT r.sync_token AS token",
        Some(params),
    )?;
    assert_eq!(rows.len(), 1, "one sync writes one token: {rows:?}");
    let token = rows[0]
        .get("token")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| panic!("the sync token is a string: {rows:?}"));
    let decimal = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let parts = token.split(':').collect::<Vec<_>>();
    assert!(
        parts.len() == 2 && parts.iter().all(|part| decimal(part)),
        "the sync token is digits, one colon, digits: {token}"
    );
    let nanos = parts[0].parse::<u128>()?;
    assert!(
        (before..=after).contains(&nanos),
        "the sync token leads with the nanoseconds of the sync, between {before} and {after}: \
         {token}"
    );
    parts[1].parse::<u64>()?;
    Ok(())
}

/// The metadata source path of a file call comes from the CALLS edge's `file`, never from the
/// caller node's `file_path`. The production writer merges a call's caller by id and never moves
/// it, so a call written by one file whose caller symbol another file defines carries two
/// different paths: the row's `source_file_path` is the file defining the caller and its
/// `metadata_source_file_path` is the file the edge records.
#[test]
fn file_calls_query_keeps_node_and_metadata_source_paths_distinct() -> anyhow::Result<()> {
    let Some(mut live) = live_graph("gcode_edge_shape_paths")? else {
        return Ok(());
    };
    let (home, calling) = ("src/home.rs", "src/calling.rs");
    let mut graph = CodeGraph::new(PROJECT, &mut live.0);
    graph.ensure_project_indexes()?;
    graph.sync_file(
        home,
        "hash-home",
        &[],
        &[symbol("sym-home", "home", 3)],
        &[],
        &[],
        false,
    )?;
    graph.sync_file(
        calling,
        "hash-calling",
        &[],
        &[],
        &[CallRelation::new(
            "sym-home".into(),
            "mystery".into(),
            calling.into(),
            8,
        )],
        &[],
        false,
    )?;
    let versions = crate::visibility::graph_versions::AdmittedGraphVersions {
        keys: ["src/home.rs|hash-home", "src/calling.rs|hash-calling"]
            .map(String::from)
            .to_vec(),
        paths: [home, calling].map(String::from).to_vec(),
        endpoints: ["src/home.rs|hash-home", "src/calling.rs|hash-calling"]
            .map(String::from)
            .to_vec(),
    };
    let (query, params) = crate::visibility::graph_versions::with_admitted_versions(
        file_calls_query(PROJECT, home),
        &versions,
    );
    let rows = live.0.query(&query, Some(params))?;

    let column = |row: &Row, key: &str| {
        row.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    assert_eq!(
        rows.iter()
            .map(|row| (
                column(row, "source_file_path"),
                column(row, "metadata_source_file_path"),
            ))
            .collect::<Vec<_>>(),
        vec![(Some(home.to_string()), Some(calling.to_string()))],
        "the caller's file is the node path and the edge's file is the metadata path: {rows:?}"
    );
    Ok(())
}

/// A slim CALLS edge recorded for a retiring path but owned by a symbol of another file is a
/// detached relationship and refuses the retirement; one owned by the path's own symbol is not.
#[test]
fn detached_retirement_sees_slim_calls_by_file() -> anyhow::Result<()> {
    let Some(mut live) = live_graph("gcode_edge_shape_detached")? else {
        return Ok(());
    };
    let client = &mut live.0;
    let retiring = "wiki/page.md";
    client.query(
        &format!(
            "CREATE (:CodeSymbol {{project: '{PROJECT}', id: 'own', file_path: '{retiring}', \
                     file_content_hash: 'h-page'}}), \
                    (:CodeSymbol {{project: '{PROJECT}', id: 'elsewhere', file_path: 'src/other.rs', \
                     file_content_hash: 'h-other'}}), \
                    (:UnresolvedCallee {{project: '{PROJECT}', id: 'callee'}})"
        ),
        None,
    )?;
    client.query(
        &format!(
            "MATCH (s:CodeSymbol {{project: '{PROJECT}', id: 'own'}}), \
                   (c:UnresolvedCallee {{project: '{PROJECT}', id: 'callee'}}) \
             CREATE (s)-[:CALLS {{file: '{retiring}', line: 2, content_hash: 'h-page', \
                                  sync_token: '1'}}]->(c)"
        ),
        None,
    )?;
    let hashes = BTreeMap::from([(retiring.to_string(), BTreeSet::from(["h-page".to_string()]))]);
    CodeGraph::new(PROJECT, client)
        .validate_detached_retirement(&hashes)
        .expect("a CALLS edge owned by the retiring path's own symbol is attached");

    client.query(
        &format!(
            "MATCH (s:CodeSymbol {{project: '{PROJECT}', id: 'elsewhere'}}), \
                   (c:UnresolvedCallee {{project: '{PROJECT}', id: 'callee'}}) \
             CREATE (s)-[:CALLS {{file: '{retiring}', line: 3, content_hash: 'h-page', \
                                  sync_token: '1'}}]->(c)"
        ),
        None,
    )?;
    let refusal = CodeGraph::new(PROJECT, client)
        .validate_detached_retirement(&hashes)
        .expect_err("a slim CALLS edge whose file is the retiring path but whose caller lives elsewhere is detached");
    assert!(
        format!("{refusal:#}").contains("unlisted graph identity or relationship for wiki/page.md"),
        "the refusal names the retiring path: {refusal:#}"
    );
    Ok(())
}
