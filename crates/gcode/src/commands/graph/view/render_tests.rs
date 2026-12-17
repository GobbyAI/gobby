use super::*;
use gobby_core::mermaid::is_valid_mermaid;

fn sample_seed() -> ViewSeed {
    ViewSeed {
        id: "11111111-1111-1111-1111-111111111111".to_string(),
        name: "Derived".to_string(),
        kind: "class".to_string(),
        file: Some("src/a.py".to_string()),
    }
}

fn payload_for(
    view: GraphViewKind,
    nodes: Vec<ViewNodeInput>,
    edges: Vec<ViewEdgeInput>,
) -> ViewPayload {
    build_view_payload(
        "proj-1",
        "/abs/project",
        view,
        sample_seed(),
        8,
        false,
        false,
        None,
        nodes,
        edges,
        Vec::new(),
    )
    .expect("payload builds")
}

fn community(community_id: i32, label: &str, nodes: &[&str]) -> ViewCommunity {
    ViewCommunity {
        id: NodeKey::community(community_id.to_string()).canonical(),
        label: label.to_string(),
        size: nodes.len(),
        cohesion: Some(1.0),
        label_source: "deterministic".to_string(),
        label_stale: false,
        nodes: nodes.iter().map(|node| (*node).to_string()).collect(),
        community_id,
    }
}

#[test]
fn view_orders_size_ties_by_numeric_community_id() {
    let communities = vec![
        community(10, "Earlier member", &["file:a", "file:b"]),
        community(2, "Later member", &["file:c", "file:d"]),
        community(20, "Larger", &["file:x", "file:y", "file:z"]),
    ];
    let nodes = communities
        .iter()
        .flat_map(|community| {
            community.nodes.iter().map(|id| ViewNodeInput {
                key: NodeKey::file(id.strip_prefix("file:").expect("file fixture")),
                name: id.clone(),
                kind: "file".into(),
                file: Some(id.clone()),
                community: Some(community.id.clone()),
            })
        })
        .collect();
    let payload = build_view_payload(
        "proj-1",
        "/abs/project",
        GraphViewKind::Mcg,
        sample_seed(),
        1,
        false,
        false,
        None,
        nodes,
        Vec::new(),
        communities,
    )
    .expect("payload");
    let order = payload
        .communities
        .iter()
        .map(|community| community.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(order, ["community:20", "community:2", "community:10"]);
}

#[test]
fn view_render_is_deterministic_and_escapes_hostile_labels() {
    let hostile = ViewNodeInput {
        key: NodeKey::file("src/a\"b[c].py"),
        name: "a\"b[c]\nfile".to_string(),
        kind: "file".to_string(),
        file: Some("src/a\"b[c].py".to_string()),
        community: None,
    };
    let module = ViewNodeInput {
        key: NodeKey::module("src/a\"b[c].py"),
        name: "mod|name".to_string(),
        kind: "module".to_string(),
        file: None,
        community: None,
    };
    let uuid_like = ViewNodeInput {
        key: NodeKey::symbol("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"),
        name: "名前".to_string(),
        kind: "class".to_string(),
        file: Some("src/a.py".to_string()),
        community: None,
    };
    let colliding_a = ViewNodeInput {
        key: NodeKey::file("a b"),
        name: "file a b".to_string(),
        kind: "file".to_string(),
        file: Some("a b".to_string()),
        community: None,
    };
    let colliding_b = ViewNodeInput {
        key: NodeKey::file("a_b"),
        name: "file a_b".to_string(),
        kind: "file".to_string(),
        file: Some("a_b".to_string()),
        community: None,
    };
    let edge = ViewEdgeInput {
        source: NodeKey::symbol("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"),
        target: NodeKey::file("src/a\"b[c].py"),
        rel: "CALLS".to_string(),
    };
    let mut shuffled_nodes = vec![
        colliding_b.clone(),
        uuid_like.clone(),
        module.clone(),
        hostile.clone(),
        colliding_a.clone(),
    ];
    shuffled_nodes.reverse();
    let first = payload_for(GraphViewKind::Fcg, shuffled_nodes, vec![edge.clone()]);
    let second = payload_for(
        GraphViewKind::Fcg,
        vec![hostile, module, uuid_like, colliding_a, colliding_b],
        vec![edge],
    );
    let first_json = format_view_output(&first).expect("json");
    let second_json = format_view_output(&second).expect("json");
    assert_eq!(first_json, second_json);
    assert!(!first_json.contains("\"count\""));
    assert!(is_valid_mermaid(&first.mermaid));
    assert!(first.mermaid.starts_with("```mermaid\n"));
    assert!(first.mermaid.trim_end().ends_with("```"));
    assert!(first.mermaid.contains("n0[\""));
    assert!(first.mermaid.contains("n1[\""));
    assert!(!first.mermaid.contains("src/a\"b"));
    assert!(first.mermaid.contains("#quot;"));
    assert!(first.mermaid.contains("#91;"));
    let tokens: Vec<_> = first
        .mermaid
        .lines()
        .filter(|line| line.trim_start().starts_with('n') && line.contains("[\""))
        .collect();
    assert!(tokens.len() >= 4);
    assert_eq!(first.nodes.len(), 5);
}

#[test]
fn view_render_does_not_clip_above_historical_budget() {
    for view in [
        GraphViewKind::Fcg,
        GraphViewKind::Mcg,
        GraphViewKind::ClassHierarchy,
    ] {
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        for index in 0..80 {
            let name = format!("Node_{index}_{}", "x".repeat(40));
            nodes.push(ViewNodeInput {
                key: NodeKey::symbol(format!("00000000-0000-0000-0000-{index:012}")),
                name: name.clone(),
                kind: "class".to_string(),
                file: Some(format!("src/file_{index}.py")),
                community: None,
            });
            if index > 0 {
                edges.push(ViewEdgeInput {
                    source: NodeKey::symbol(format!("00000000-0000-0000-0000-{index:012}")),
                    target: NodeKey::symbol(format!("00000000-0000-0000-0000-{:012}", index - 1)),
                    rel: match view {
                        GraphViewKind::Fcg => "CALLS".to_string(),
                        GraphViewKind::Mcg => "IMPORTS".to_string(),
                        GraphViewKind::ClassHierarchy => "EXTENDS".to_string(),
                        GraphViewKind::Communities => "IMPORTS".to_string(),
                    },
                });
            }
        }
        let payload = payload_for(view, nodes, edges);
        let printed = format_view_output(&payload).expect("complete payload");
        assert!(
            printed.len() > 10_000,
            "{} payload should exceed historical clip threshold, got {}",
            view.as_str(),
            printed.len()
        );
        let parsed: serde_json::Value = serde_json::from_str(&printed).expect("complete JSON");
        assert_eq!(parsed["view"], view.as_str());
        assert_eq!(parsed["nodes"].as_array().expect("nodes").len(), 80);
        assert_eq!(parsed["edges"].as_array().expect("edges").len(), 79);
        let mermaid = parsed["mermaid"].as_str().expect("mermaid field");
        assert!(is_valid_mermaid(mermaid));
        assert!(mermaid.starts_with("```mermaid\n"));
        assert!(mermaid.contains("n0[\""));
        assert!(mermaid.contains("n79[\""));
        assert!(!printed.contains('\u{0}'));
    }
}

#[test]
fn view_payload_includes_project_identity() {
    let payload = payload_for(GraphViewKind::ClassHierarchy, Vec::new(), Vec::new());
    let printed = format_view_output(&payload).expect("json");
    let parsed: serde_json::Value = serde_json::from_str(&printed).expect("json");
    assert_eq!(parsed["project_id"], "proj-1");
    assert_eq!(parsed["project_root"], "/abs/project");
    assert_eq!(payload.project_id, "proj-1");
    assert_eq!(payload.project_root, "/abs/project");
}

#[test]
fn view_node_file_nullability_by_kind() {
    assert_eq!(
        node_file_for_kind(NodeKind::File, Some("src/a.py".into()), &[]),
        Some("src/a.py".into())
    );
    assert_eq!(
        node_file_for_kind(NodeKind::Symbol, Some("src/a.py".into()), &[]),
        Some("src/a.py".into())
    );
    assert_eq!(
        node_file_for_kind(NodeKind::Module, None, &["src/mod.py".into()]),
        Some("src/mod.py".into())
    );
    assert_eq!(node_file_for_kind(NodeKind::Module, None, &[]), None);
    assert_eq!(
        node_file_for_kind(
            NodeKind::Module,
            None,
            &["src/a.py".into(), "src/b.py".into()]
        ),
        None
    );
    assert_eq!(
        node_file_for_kind(NodeKind::External, Some("src/a.py".into()), &[]),
        None
    );
    assert_eq!(
        node_file_for_kind(NodeKind::Unresolved, Some("src/a.py".into()), &[]),
        None
    );

    let payload = payload_for(
        GraphViewKind::Mcg,
        vec![
            ViewNodeInput {
                key: NodeKey::file("src/a.py"),
                name: "a.py".into(),
                kind: "file".into(),
                file: node_file_for_kind(NodeKind::File, Some("src/a.py".into()), &[]),
                community: None,
            },
            ViewNodeInput {
                key: NodeKey::external("ext.Type"),
                name: "Type".into(),
                kind: "external".into(),
                file: node_file_for_kind(NodeKind::External, Some("src/a.py".into()), &[]),
                community: None,
            },
            ViewNodeInput {
                key: NodeKey::unresolved("Missing"),
                name: "Missing".into(),
                kind: "unresolved".into(),
                file: node_file_for_kind(NodeKind::Unresolved, Some("src/a.py".into()), &[]),
                community: None,
            },
            ViewNodeInput {
                key: NodeKey::module("pkg.mod"),
                name: "pkg.mod".into(),
                kind: "module".into(),
                file: node_file_for_kind(NodeKind::Module, None, &["src/mod.py".into()]),
                community: None,
            },
        ],
        Vec::new(),
    );
    let by_id = payload
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node.file.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(by_id["file:src/a.py"], Some("src/a.py".into()));
    assert_eq!(by_id["external:ext.Type"], None);
    assert_eq!(by_id["unresolved:Missing"], None);
    assert_eq!(by_id["module:pkg.mod"], Some("src/mod.py".into()));
}

#[test]
fn view_empty_payload_uses_seed_name_without_symbol_prefix() {
    let seed = ViewSeed {
        id: "src/pkg/mod.py".to_string(),
        name: "src/pkg/mod.py".to_string(),
        kind: "file".to_string(),
        file: Some("src/pkg/mod.py".to_string()),
    };
    let payload = build_view_payload(
        "proj-1",
        "/abs/project",
        GraphViewKind::Mcg,
        seed,
        1,
        false,
        false,
        None,
        Vec::new(),
        Vec::new(),
        Vec::new(),
    )
    .expect("payload builds");
    assert!(payload.nodes.is_empty());
    assert!(payload.mermaid.contains("n0[\"src/pkg/mod.py\"]"));
    assert!(!payload.mermaid.contains("symbol:"));
    assert!(is_valid_mermaid(&payload.mermaid));
}

#[test]
fn payload_rejects_unknown_community_member() {
    let node = ViewNodeInput {
        key: NodeKey::file("src/a.py"),
        name: "a.py".into(),
        kind: "file".into(),
        file: Some("src/a.py".into()),
        community: None,
    };
    let unknown_member = build_view_payload(
        "proj-1",
        "/abs/project",
        GraphViewKind::Mcg,
        sample_seed(),
        1,
        false,
        false,
        None,
        vec![node.clone()],
        Vec::new(),
        vec![community(1, "Core", &["file:src/missing.py"])],
    );
    assert!(
        unknown_member
            .expect_err("unknown community member must fail")
            .to_string()
            .contains("file:src/missing.py")
    );

    let missing_membership = build_view_payload(
        "proj-1",
        "/abs/project",
        GraphViewKind::Mcg,
        sample_seed(),
        1,
        false,
        false,
        None,
        vec![ViewNodeInput {
            community: Some("community:1".into()),
            ..node.clone()
        }],
        Vec::new(),
        vec![community(1, "Core", &[])],
    );
    assert!(
        missing_membership
            .expect_err("node missing from its listed community must fail")
            .to_string()
            .contains("file:src/a.py")
    );

    let unlisted_community = build_view_payload(
        "proj-1",
        "/abs/project",
        GraphViewKind::Mcg,
        sample_seed(),
        1,
        false,
        false,
        None,
        vec![ViewNodeInput {
            community: Some("community:9".into()),
            ..node
        }],
        Vec::new(),
        Vec::new(),
    );
    assert!(
        unlisted_community
            .expect_err("unlisted node community must fail")
            .to_string()
            .contains("community:9")
    );
}

#[test]
fn community_node_has_null_file() {
    let key = NodeKey::community("7");
    assert_eq!(key.canonical(), "community:7");
    let file = node_file_for_kind(NodeKind::Community, Some("src/a.py".into()), &[]);
    assert_eq!(file, None);
    let payload = payload_for(
        GraphViewKind::Mcg,
        vec![ViewNodeInput {
            key,
            name: "Core".into(),
            kind: "community".into(),
            file,
            community: None,
        }],
        Vec::new(),
    );
    assert_eq!(payload.nodes[0].file, None);
}

#[test]
fn edge_count_renders_in_mermaid() {
    let mermaid = render_mermaid(
        &sample_seed(),
        &[
            ViewNode {
                id: "file:src/a.py".into(),
                name: "a.py".into(),
                kind: "file".into(),
                file: Some("src/a.py".into()),
                community: None,
            },
            ViewNode {
                id: "file:src/b.py".into(),
                name: "b.py".into(),
                kind: "file".into(),
                file: Some("src/b.py".into()),
                community: None,
            },
        ],
        &[ViewEdge {
            source: "file:src/a.py".into(),
            target: "file:src/b.py".into(),
            rel: "IMPORTS".into(),
            count: Some(12),
        }],
        &[],
    )
    .expect("mermaid");
    assert!(mermaid.contains("IMPORTS #40;12#41;"));
}

#[test]
fn mermaid_groups_nodes_into_community_subgraphs() {
    let payload = build_view_payload(
        "proj-1",
        "/abs/project",
        GraphViewKind::Mcg,
        sample_seed(),
        1,
        false,
        false,
        None,
        vec![
            ViewNodeInput {
                key: NodeKey::file("src/a.py"),
                name: "a.py".into(),
                kind: "file".into(),
                file: Some("src/a.py".into()),
                community: Some("community:1".into()),
            },
            ViewNodeInput {
                key: NodeKey::file("src/b.py"),
                name: "b.py".into(),
                kind: "file".into(),
                file: Some("src/b.py".into()),
                community: Some("community:2".into()),
            },
            ViewNodeInput {
                key: NodeKey::file("src/loose.py"),
                name: "loose.py".into(),
                kind: "file".into(),
                file: Some("src/loose.py".into()),
                community: None,
            },
        ],
        vec![ViewEdgeInput {
            source: NodeKey::file("src/a.py"),
            target: NodeKey::file("src/b.py"),
            rel: "IMPORTS".into(),
        }],
        vec![
            community(1, "Core \"API\"", &["file:src/a.py"]),
            community(2, "Data]Store", &["file:src/b.py"]),
            community(3, "Empty", &[]),
        ],
    )
    .expect("payload");

    assert!(
        payload
            .mermaid
            .contains("subgraph community_1[\"Core #quot;API#quot;\"]")
    );
    assert!(
        payload
            .mermaid
            .contains("subgraph community_2[\"Data#93;Store\"]")
    );
    assert!(!payload.mermaid.contains("subgraph community_3"));
    assert!(
        payload
            .mermaid
            .lines()
            .any(|line| line == "    n2[\"loose.py\"]")
    );
    assert!(!payload.mermaid.contains("a.py [community:1]"));
    let last_subgraph = payload.mermaid.rfind("    end").expect("subgraph end");
    let cross_edge = payload.mermaid.find("n0 -->").expect("cross-subgraph edge");
    assert!(cross_edge > last_subgraph);
}
