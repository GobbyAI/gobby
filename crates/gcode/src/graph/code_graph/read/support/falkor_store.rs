//! Engine-backed check that every reader of CALLS and DEFINES link metadata answers the same
//! payload from either edge shape: the slim one, which stores only what no reader can derive, and
//! the full one, whose stored values the readers keep.
//!
//! It reaches only the store `gobby_test_support::falkor_store::isolated_falkor` admits (which
//! refuses the live store's address), returns early when `GOBBY_TEST_FALKOR_PASSWORD` is unset, and
//! writes into a uniquely named graph that is deleted when the test ends.

use std::collections::HashMap;

use gobby_core::falkor::{GraphClient, Row};

use super::super::super::payload::row_to_projection_metadata;
use super::super::payload_queries::{
    file_calls_query, file_symbols_query, project_overview_calls_query,
    project_overview_defines_query, symbol_neighbors_query,
};
use super::super::relationship_queries::find_usages_query;
use crate::models::{ProjectionMetadata, ProjectionProvenance};
use crate::visibility::graph_versions::{AdmittedGraphVersions, with_admitted_versions};

const SLIM: &str = "p-link-slim";
const FULL: &str = "p-link-full";

/// Drops the uniquely named graph when the test ends, assertion failures included.
struct LiveGraph(GraphClient);

impl Drop for LiveGraph {
    fn drop(&mut self) {
        if let Err(error) = self.0.delete_graph() {
            eprintln!("could not delete the live link-metadata test graph: {error:#}");
        }
    }
}

/// One project: `a.run` in src/a.rs calls `b.help` in src/b.rs, and each file defines its
/// symbol. `defines` and `calls` are the property maps of the DEFINES and CALLS edges beyond
/// their keys.
fn seed(client: &mut GraphClient, project: &str, defines: &str, calls: &str) -> anyhow::Result<()> {
    client.query(
        &format!(
            "CREATE (a:CodeFile {{project: '{project}', path: 'src/a.rs'}}), \
                    (b:CodeFile {{project: '{project}', path: 'src/b.rs'}}), \
                    (run:CodeSymbol {{project: '{project}', id: 'a.run', name: 'run', \
                     kind: 'function', file_path: 'src/a.rs', file_content_hash: 'ha', \
                     line_start: 3}}), \
                    (help:CodeSymbol {{project: '{project}', id: 'b.help', name: 'help', \
                     kind: 'function', file_path: 'src/b.rs', file_content_hash: 'hb', \
                     line_start: 7}}), \
                    (a)-[:DEFINES {{content_hash: 'ha'{defines}}}]->(run), \
                    (b)-[:DEFINES {{content_hash: 'hb'{defines}}}]->(help), \
                    (run)-[:CALLS {{file: 'src/a.rs', line: 12, content_hash: 'ha'{calls}}}]->(help)"
        ),
        None,
    )?;
    Ok(())
}

fn expected(
    provenance: ProjectionProvenance,
    confidence: f64,
    source_system: &str,
    line: usize,
) -> ProjectionMetadata {
    ProjectionMetadata::new(provenance, source_system)
        .with_confidence(Some(confidence))
        .with_source_file_path("src/a.rs")
        .with_source_line(line)
        .with_source_symbol_id("a.run")
}

/// The link metadata of the one row whose `key` column is `value`.
fn metadata_of(rows: &[Row], key: &str, value: &str) -> Option<ProjectionMetadata> {
    let matching = rows
        .iter()
        .filter(|row| row.get(key).and_then(serde_json::Value::as_str) == Some(value))
        .collect::<Vec<_>>();
    assert_eq!(matching.len(), 1, "one row has {key} = {value}: {rows:?}");
    row_to_projection_metadata(matching[0])
}

#[test]
fn link_metadata_reconstructs_calls_and_defines() -> anyhow::Result<()> {
    let Some(store) = gobby_test_support::falkor_store::isolated_falkor()? else {
        return Ok(());
    };
    let config = gobby_core::config::FalkorConfig {
        host: store.host,
        port: store.port,
        password: Some(store.password),
    };
    let graph_name = gobby_test_support::falkor_store::unique_graph_name("gcode_link_metadata");
    let mut live = LiveGraph(GraphClient::from_config(&config, &graph_name)?);
    let client = &mut live.0;

    seed(client, SLIM, ", sync_token: '1'", ", sync_token: '1'")?;
    seed(
        client,
        FULL,
        ", provenance: 'AMBIGUOUS', confidence: 0.5, source_system: 'semantic', \
         source_file_path: 'src/a.rs', source_line: 3, source_symbol_id: 'a.run', \
         sync_token: '1'",
        ", provenance: 'INFERRED', confidence: 0.7, source_system: 'semantic', \
         source_file_path: 'src/a.rs', source_line: 12, source_symbol_id: 'a.run', \
         sync_token: '1'",
    )?;
    let versions = AdmittedGraphVersions {
        keys: ["src/a.rs|ha", "src/b.rs|hb"].map(String::from).to_vec(),
        paths: ["src/a.rs", "src/b.rs"].map(String::from).to_vec(),
        endpoints: ["src/a.rs|ha", "src/b.rs|hb"].map(String::from).to_vec(),
    };
    let mut run = |built: (String, HashMap<String, String>)| -> anyhow::Result<Vec<Row>> {
        let (query, params) = with_admitted_versions(built, &versions);
        client.query(&query, Some(params))
    };

    for (project, defines, calls) in [
        (
            FULL,
            expected(ProjectionProvenance::Ambiguous, 0.5, "semantic", 3),
            expected(ProjectionProvenance::Inferred, 0.7, "semantic", 12),
        ),
        (
            SLIM,
            expected(ProjectionProvenance::Extracted, 1.0, "gcode", 3),
            expected(ProjectionProvenance::Extracted, 1.0, "gcode", 12),
        ),
    ] {
        let files = vec!["src/a.rs".to_string()];
        let readers = [
            (
                "file symbols (DEFINES)",
                metadata_of(
                    &run(file_symbols_query(project, "src/a.rs"))?,
                    "id",
                    "a.run",
                ),
                &defines,
            ),
            (
                "project overview DEFINES",
                metadata_of(
                    &run(project_overview_defines_query(project, &files, 10))?,
                    "target",
                    "a.run",
                ),
                &defines,
            ),
            (
                "file calls",
                metadata_of(
                    &run(file_calls_query(project, "src/a.rs"))?,
                    "target_id",
                    "b.help",
                ),
                &calls,
            ),
            (
                "project overview CALLS",
                metadata_of(
                    &run(project_overview_calls_query(project, &files, 10))?,
                    "target",
                    "b.help",
                ),
                &calls,
            ),
            (
                "symbol neighbours, incoming CALLS",
                metadata_of(
                    &run(symbol_neighbors_query(project, "b.help", 10))?,
                    "id",
                    "a.run",
                ),
                &calls,
            ),
            (
                "usages",
                metadata_of(
                    &run(find_usages_query(project, "b.help", 0, 10))?,
                    "source_id",
                    "a.run",
                ),
                &calls,
            ),
        ];
        for (reader, actual, want) in readers {
            assert_eq!(
                actual.as_ref(),
                Some(want),
                "{reader} answers the link metadata of the {project} edge shape"
            );
        }
    }
    Ok(())
}
