//! Engine-backed check of the provenance column the wiki facts edge queries return.
//!
//! It reaches only the store `gobby_test_support::falkor_store::isolated_falkor` admits (which
//! refuses the live store's address), returns early when `GOBBY_TEST_FALKOR_PASSWORD` is unset, and
//! writes into a uniquely named graph that is deleted when the test ends.

use super::*;
use gobby_core::falkor::GraphClient;

const PROJECT: &str = "p-wiki-calls";

/// Drops the uniquely named graph when the test ends, assertion failures included.
struct LiveGraph(GraphClient);

impl Drop for LiveGraph {
    fn drop(&mut self) {
        if let Err(error) = self.0.delete_graph() {
            eprintln!("could not delete the live wiki-facts test graph: {error:#}");
        }
    }
}

/// `(source, target, provenance)` for every edge of `kind` in the project.
fn provenances(
    client: &mut GraphClient,
    kind: GraphEdgeKind,
) -> anyhow::Result<Vec<(String, String, String)>> {
    let plan = EdgeQueryPlan::new(
        kind,
        GraphDirection::Outgoing,
        GraphScopeMode::Incident,
        ScopeKeys::All,
        10,
    );
    let (query, params) = plan.render(PROJECT);
    let text = |row: &gobby_core::falkor::Row, key: &str| {
        row.get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Ok(client
        .query(&query, Some(params))?
        .iter()
        .map(|row| {
            (
                text(row, "source"),
                text(row, "target"),
                text(row, "provenance"),
            )
        })
        .collect())
}

/// A CALLS edge that stores no provenance was extracted by gcode, so it reads as EXTRACTED; a
/// stored provenance is kept. Heritage and import edges with no provenance still read as
/// UNRESOLVED.
#[test]
fn call_edges_default_to_extracted() -> anyhow::Result<()> {
    let Some(store) = gobby_test_support::falkor_store::isolated_falkor()? else {
        return Ok(());
    };
    let config = gobby_core::config::FalkorConfig {
        host: store.host,
        port: store.port,
        password: Some(store.password),
    };
    let graph_name = gobby_test_support::falkor_store::unique_graph_name("gcode_wiki_calls");
    let mut live = LiveGraph(GraphClient::from_config(&config, &graph_name)?);
    let client = &mut live.0;
    client.query(
        &format!(
            "CREATE (run:CodeSymbol {{project: '{PROJECT}', id: 'a.run', name: 'run', \
                     file_path: 'src/a.rs', file_content_hash: 'ha'}}), \
                    (help:CodeSymbol {{project: '{PROJECT}', id: 'b.help', name: 'help', \
                     file_path: 'src/b.rs', file_content_hash: 'hb'}}), \
                    (guess:CodeSymbol {{project: '{PROJECT}', id: 'c.guess', name: 'guess', \
                     file_path: 'src/c.rs', file_content_hash: 'hc'}}), \
                    (file:CodeFile {{project: '{PROJECT}', path: 'src/a.rs'}}), \
                    (module:CodeModule {{project: '{PROJECT}', name: 'crate::dep'}}), \
                    (run)-[:CALLS {{file: 'src/a.rs', line: 4, content_hash: 'ha', \
                                    sync_token: '1'}}]->(help), \
                    (run)-[:CALLS {{file: 'src/a.rs', line: 5, content_hash: 'ha', \
                                    provenance: 'INFERRED', sync_token: '1'}}]->(guess), \
                    (help)-[:INHERITS {{file: 'src/b.rs', line: 1, content_hash: 'hb'}}]->(guess), \
                    (file)-[:IMPORTS {{content_hash: 'ha'}}]->(module)"
        ),
        None,
    )?;

    let edge = |source: &str, target: &str, provenance: &str| {
        (
            source.to_string(),
            target.to_string(),
            provenance.to_string(),
        )
    };
    assert_eq!(
        provenances(client, GraphEdgeKind::Inheritance)?,
        vec![edge("b.help", "c.guess", "UNRESOLVED")],
        "a heritage edge with no stored provenance still reads as UNRESOLVED"
    );
    assert_eq!(
        provenances(client, GraphEdgeKind::Import)?,
        vec![edge("src/a.rs", "crate::dep", "UNRESOLVED")],
        "an import edge with no stored provenance still reads as UNRESOLVED"
    );
    assert_eq!(
        provenances(client, GraphEdgeKind::Call)?,
        vec![
            edge("a.run", "b.help", "EXTRACTED"),
            edge("a.run", "c.guess", "INFERRED"),
        ],
        "a CALLS edge with no stored provenance reads as EXTRACTED and a stored one is kept"
    );
    Ok(())
}
