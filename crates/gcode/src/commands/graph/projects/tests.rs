use super::*;

/// Every code-index node label; a namespace that survives only as one kind of node is still listed.
const CODE_INDEX_LABELS: [&str; 5] = [
    "CodeSymbol",
    "CodeFile",
    "CodeModule",
    "UnresolvedCallee",
    "ExternalSymbol",
];

fn normalized(cypher: &str) -> String {
    cypher.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn query_reads_every_label() {
    let queries = graph_project_ids_queries()
        .iter()
        .map(|query| normalized(&query.cypher))
        .collect::<Vec<_>>();
    let expected = CODE_INDEX_LABELS
        .iter()
        .map(|label| {
            format!(
                "MATCH (n:{label}) WHERE n.project IS NOT NULL RETURN DISTINCT n.project AS project"
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(
        queries, expected,
        "one label-anchored DISTINCT read per code-index label, symbols first"
    );
    assert!(
        queries
            .iter()
            .all(|cypher| !cypher.starts_with("MATCH (n)")),
        "no read scans unlabeled nodes, which would list other graphs' namespaces: {queries:?}"
    );
}

/// Live check against the isolated store only (`gobby_test_support::falkor_store`); skipped when
/// `GOBBY_TEST_FALKOR_PASSWORD` is unset. The test uses a uniquely named graph it deletes.
mod falkor_store {
    use super::*;

    /// Drops the uniquely named graph when the test ends, assertion failures included.
    struct LiveGraph(GraphClient);

    impl Drop for LiveGraph {
        fn drop(&mut self) {
            if let Err(error) = self.0.delete_graph() {
                eprintln!("could not delete the live graph projects test graph: {error:#}");
            }
        }
    }

    /// Each code-index label carries its own namespace, one namespace spans two labels, and a
    /// node of another label or with no project is never listed.
    #[test]
    fn graph_projects_lists_namespaces() -> anyhow::Result<()> {
        let Some(store) = gobby_test_support::falkor_store::isolated_falkor()? else {
            return Ok(());
        };
        let config = gobby_core::config::FalkorConfig {
            host: store.host,
            port: store.port,
            password: Some(store.password),
        };
        let graph_name = gobby_test_support::falkor_store::unique_graph_name("gcode_projects");
        let mut live = LiveGraph(GraphClient::from_config(&config, &graph_name)?);
        live.0.query(
            "CREATE (:CodeSymbol {project: 'p-sym', id: 's1'}),
                    (:CodeSymbol {project: 'p-sym', id: 's2'}),
                    (:CodeFile {project: 'p-sym', path: 'src/lib.rs'}),
                    (:CodeFile {project: 'p-file', path: 'src/main.rs'}),
                    (:CodeModule {project: 'p-mod', name: 'std'}),
                    (:UnresolvedCallee {project: 'p-callee', id: 'callee'}),
                    (:ExternalSymbol {project: 'p-ext', id: 'ext'}),
                    (:CodeSymbol {id: 'no-project'}),
                    (:Entity {project: 'p-other-graph', id: 'entity'})",
            None,
        )?;

        let listed = read_graph_project_ids(&mut live.0)?;

        assert_eq!(
            listed,
            ["p-callee", "p-ext", "p-file", "p-mod", "p-sym"],
            "every code-index namespace once, sorted; other labels and project-less nodes are not \
             listed"
        );
        assert_eq!(
            read_existing_graph_project_ids(&mut live.0)?,
            listed,
            "the daemon's own listing reads the same namespaces"
        );
        Ok(())
    }

    /// An absent graph has no namespaces, and listing it does not create it.
    #[test]
    fn listing_an_absent_graph_does_not_create_it() -> anyhow::Result<()> {
        let Some(store) = gobby_test_support::falkor_store::isolated_falkor()? else {
            return Ok(());
        };
        let config = gobby_core::config::FalkorConfig {
            host: store.host,
            port: store.port,
            password: Some(store.password),
        };
        let graph_name = gobby_test_support::falkor_store::unique_graph_name("gcode_projects");
        let mut client = GraphClient::from_config(&config, &graph_name)?;

        let listed = read_existing_graph_project_ids(&mut client)?;

        let created = client.graph_exists()?;
        if created {
            client.delete_graph()?;
        }
        assert!(listed.is_empty(), "{listed:?}");
        assert!(!created, "the listing must not create the graph");
        Ok(())
    }
}
