use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use crate::codewiki_facts::{
    CommunityFact, ContentFact, FileFact, FileId, GraphBounds as FactsGraphBounds, GraphEdge,
    GraphEdgeKind, GraphOutcome, GraphScopeMode, GrepContextLineFact, GrepHit, GrepOutcome,
    GrepQuery, GrepSpanFact, ProjectCommunities, ScopeSelector, ScopedGraph, SearchQuery,
    SymbolFact,
};

use super::*;

const SOURCE: &str =
    "use std::fmt;\n\nfn alpha() {\n    beta();\n    gamma();\n}\n\nfn beta() {}\nfn gamma() {}\n";

fn git(repo: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

fn git_input(repo: &Path, args: &[&str], input: &[u8]) -> anyhow::Result<String> {
    let mut child = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    // Write stdin on its own thread: git can fill its stdout pipe while input is still
    // pending, and a blocked write that never drains stdout never returns.
    let (output, written) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        (child.wait_with_output(), writer.join())
    });
    let output = output?;
    anyhow::ensure!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    written.map_err(|_| anyhow::anyhow!("stdin writer panicked"))??;
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

fn commit(repo: &Path, message: &str) -> anyhow::Result<String> {
    git(
        repo,
        &[
            "-c",
            "user.name=Evidence Test",
            "-c",
            "user.email=evidence@example.invalid",
            "commit",
            "--quiet",
            "-m",
            message,
        ],
    )?;
    git(repo, &["rev-parse", "HEAD"])
}

fn initialize_repo(repo: &Path) -> anyhow::Result<()> {
    git(repo, &["init", "--quiet", "-b", "main"])?;
    Ok(())
}

fn request(binding: &RepositoryBinding, operation: EvidenceOperation) -> EvidenceRequest {
    EvidenceRequest {
        schema_version: EVIDENCE_SCHEMA_VERSION,
        binding: binding.clone(),
        operation,
        max_bytes: DEFAULT_MAX_BYTES,
        continuation: None,
    }
}

fn search_selector(lane: SearchLane, query: &str) -> SearchSelector {
    SearchSelector {
        lane,
        query: query.to_string(),
        paths: Vec::new(),
        language: None,
        kind: None,
        limit: DEFAULT_RESULT_LIMIT,
        hybrid_identity: None,
    }
}

fn graph_selector(query: GraphQuery, source: EntitySelector) -> GraphSelector {
    GraphSelector {
        query,
        source: Some(source),
        target: None,
        direction: None,
        depth: DEFAULT_GRAPH_DEPTH,
        relations: Vec::new(),
        limit: DEFAULT_RESULT_LIMIT,
    }
}

#[derive(Clone)]
struct FakeFacts {
    project_id: String,
    indexed_source: String,
    live_only_sources: Vec<(String, String)>,
    files: Vec<FileFact>,
    symbols: Vec<SymbolFact>,
    edges: Vec<GraphEdge>,
    communities: ProjectCommunities,
}

impl FakeFacts {
    /// Indexed files as (path, source): the bound file, then live-only files.
    fn indexed_sources(&self) -> Vec<(&str, &str)> {
        let mut sources = vec![("src/lib.rs", self.indexed_source.as_str())];
        sources.extend(
            self.live_only_sources
                .iter()
                .map(|(path, source)| (path.as_str(), source.as_str())),
        );
        sources
    }

    fn for_source(binding: &RepositoryBinding) -> Self {
        let hash = gobby_core::indexing::content_hash(SOURCE.as_bytes());
        let files = vec![FileFact {
            id: FileId::new("src/lib.rs"),
            path: "src/lib.rs".to_string(),
            language: "rust".to_string(),
            symbol_count: 3,
            content_hash: hash.clone(),
        }];
        let symbols = ["alpha", "beta", "gamma"]
            .into_iter()
            .map(|name| symbol(name, &hash))
            .collect::<Vec<_>>();
        let edges = vec![
            graph_edge("alpha", "beta", "beta", &hash, GraphEdgeKind::Call),
            graph_edge("alpha", "gamma", "gamma", &hash, GraphEdgeKind::Call),
            graph_edge("gamma", "beta", "beta", &hash, GraphEdgeKind::Call),
            GraphEdge {
                source: "src/lib.rs".to_string(),
                target: "std::fmt".to_string(),
                kind: GraphEdgeKind::Import,
                rel: "IMPORTS".to_string(),
                source_kind: "file".to_string(),
                target_kind: "module".to_string(),
                source_name: "src/lib.rs".to_string(),
                target_name: "std::fmt".to_string(),
                source_file: "src/lib.rs".to_string(),
                target_file: "std::fmt".to_string(),
                owner_path: "src/lib.rs".to_string(),
                owner_hash: hash,
                provenance: "EXTRACTED".to_string(),
            },
        ];
        Self {
            project_id: binding.project_id.clone(),
            indexed_source: SOURCE.to_string(),
            live_only_sources: Vec::new(),
            files,
            symbols,
            edges,
            communities: ProjectCommunities::default(),
        }
    }
}

impl EvidenceFacts for FakeFacts {
    fn project_id(&self) -> &str {
        &self.project_id
    }

    fn project_communities(&self) -> anyhow::Result<ProjectCommunities> {
        Ok(self.communities.clone())
    }

    fn files(&self) -> anyhow::Result<Vec<FileFact>> {
        Ok(self.files.clone())
    }

    fn search_symbols(&self, query: &SearchQuery) -> anyhow::Result<FactPage<SymbolFact>> {
        let needle = query.text.to_lowercase();
        // Mirror the index's glob post-filter so scope handling is exercised.
        let patterns = crate::search::fts::compile_patterns(&query.paths)?;
        let mut items = self
            .symbols
            .iter()
            .filter(|symbol| {
                (symbol.name.to_lowercase().contains(&needle)
                    || symbol.qualified_name.to_lowercase().contains(&needle))
                    && (patterns.is_empty()
                        || patterns
                            .iter()
                            .any(|pattern| pattern.matches(&symbol.file_path)))
                    && query.kind.as_ref().is_none_or(|kind| symbol.kind == *kind)
                    && query
                        .language
                        .as_ref()
                        .is_none_or(|language| symbol.language == *language)
            })
            .cloned()
            .collect::<Vec<_>>();
        items.sort_by(|left, right| left.id.cmp(&right.id));
        let truncated = items.len() > query.limit;
        items.truncate(query.limit);
        Ok(FactPage { items, truncated })
    }

    fn search_content(&self, query: &SearchQuery) -> anyhow::Result<FactPage<ContentFact>> {
        let needle = query.text.to_lowercase();
        let mut items = Vec::new();
        for (path, source) in self.indexed_sources() {
            for (index, line) in source.lines().enumerate() {
                if line.to_lowercase().contains(&needle) {
                    items.push(ContentFact {
                        path: path.to_string(),
                        line_start: index + 1,
                        line_end: index + 1,
                    });
                }
            }
        }
        let truncated = items.len() > query.limit;
        items.truncate(query.limit);
        Ok(FactPage { items, truncated })
    }

    fn grep(&self, query: &GrepQuery) -> anyhow::Result<GrepOutcome> {
        let matcher = if query.fixed_strings {
            None
        } else {
            Some(
                regex::RegexBuilder::new(&query.pattern)
                    .case_insensitive(query.ignore_case)
                    .build()?,
            )
        };
        let needle = if query.ignore_case {
            query.pattern.to_lowercase()
        } else {
            query.pattern.clone()
        };
        let mut hits = Vec::new();
        for (path, source) in self.indexed_sources() {
            for (index, line) in source.lines().enumerate() {
                let comparison = if query.ignore_case {
                    line.to_lowercase()
                } else {
                    line.to_string()
                };
                let matched = matcher.as_ref().map_or_else(
                    || comparison.contains(&needle),
                    |regex| regex.is_match(line),
                );
                if matched {
                    hits.push(GrepHit {
                        path: path.to_string(),
                        line: index + 1,
                        text: line.to_string(),
                        spans: Vec::<GrepSpanFact>::new(),
                        before: Vec::<GrepContextLineFact>::new(),
                        after: Vec::<GrepContextLineFact>::new(),
                    });
                }
            }
        }
        let truncated = hits.len() > query.limit;
        hits.truncate(query.limit);
        Ok(GrepOutcome {
            scanned_chunks: 1,
            matched_lines: hits.len(),
            truncated,
            hits,
        })
    }

    fn symbols_for_file(&self, path: &str) -> anyhow::Result<Vec<SymbolFact>> {
        Ok(self
            .symbols
            .iter()
            .filter(|symbol| symbol.file_path == path)
            .cloned()
            .collect())
    }

    fn symbol_by_id(&self, id: &str) -> anyhow::Result<Option<SymbolFact>> {
        Ok(self.symbols.iter().find(|symbol| symbol.id == id).cloned())
    }

    fn graph_edges(
        &self,
        seed: &ScopeSelector,
        kind: GraphEdgeKind,
        bounds: FactsGraphBounds,
        _mode: GraphScopeMode,
    ) -> anyhow::Result<ScopedGraph> {
        let anchors = seed.symbol_ids();
        let mut incoming = self
            .edges
            .iter()
            .filter(|edge| {
                edge.kind == kind && (anchors.is_empty() || anchors.contains(&edge.target))
            })
            .cloned()
            .collect::<Vec<_>>();
        let mut outgoing = self
            .edges
            .iter()
            .filter(|edge| {
                edge.kind == kind && (anchors.is_empty() || anchors.contains(&edge.source))
            })
            .cloned()
            .collect::<Vec<_>>();
        let incoming_truncated =
            bounds.incoming_limit > 0 && incoming.len() > bounds.incoming_limit;
        let outgoing_truncated =
            bounds.outgoing_limit > 0 && outgoing.len() > bounds.outgoing_limit;
        incoming.truncate(bounds.incoming_limit);
        outgoing.truncate(bounds.outgoing_limit);
        let mut edges = outgoing;
        edges.extend(incoming);
        let outcome = if edges.is_empty() {
            GraphOutcome::Empty
        } else if incoming_truncated || outgoing_truncated {
            GraphOutcome::Truncated(edges)
        } else {
            GraphOutcome::Available(edges)
        };
        Ok(ScopedGraph {
            outcome,
            incoming_truncated,
            outgoing_truncated,
        })
    }
}

struct FailingHybrid {
    identity: HybridIdentity,
}

struct StaticHybrid {
    identity: HybridIdentity,
    symbol_ids: Vec<String>,
}

impl HybridSearch for FailingHybrid {
    fn effective_identity(&self) -> std::result::Result<HybridIdentity, String> {
        Ok(self.identity.clone())
    }

    fn search_symbol_ids(
        &self,
        _selector: &SearchSelector,
    ) -> std::result::Result<FactPage<String>, String> {
        Err("audited endpoint unavailable".to_string())
    }
}

impl HybridSearch for StaticHybrid {
    fn effective_identity(&self) -> std::result::Result<HybridIdentity, String> {
        Ok(self.identity.clone())
    }

    fn search_symbol_ids(
        &self,
        _selector: &SearchSelector,
    ) -> std::result::Result<FactPage<String>, String> {
        Ok(FactPage {
            items: self.symbol_ids.clone(),
            truncated: false,
        })
    }
}

fn symbol(name: &str, file_hash: &str) -> SymbolFact {
    let marker = format!("fn {name}");
    let byte_start = SOURCE.find(&marker).expect("symbol marker");
    let byte_end = if name == "alpha" {
        SOURCE[byte_start..].find("\n}\n").expect("alpha close") + byte_start + 2
    } else {
        SOURCE[byte_start..]
            .find('\n')
            .map(|end| byte_start + end)
            .unwrap_or(SOURCE.len())
    };
    let line_start = 1 + SOURCE[..byte_start]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    let line_end = 1 + SOURCE[..byte_end.saturating_sub(1)]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    SymbolFact {
        id: name.to_string(),
        file: FileId::new("src/lib.rs"),
        file_path: "src/lib.rs".to_string(),
        name: name.to_string(),
        qualified_name: format!("crate::{name}"),
        kind: "function".to_string(),
        language: "rust".to_string(),
        byte_start,
        byte_end,
        line_start,
        line_end,
        signature: None,
        docstring: None,
        parent_symbol_id: None,
        file_content_hash: file_hash.to_string(),
        content_hash: gobby_core::indexing::content_hash(&SOURCE.as_bytes()[byte_start..byte_end]),
        summary: None,
    }
}

fn graph_edge(
    source: &str,
    target: &str,
    target_name: &str,
    owner_hash: &str,
    kind: GraphEdgeKind,
) -> GraphEdge {
    GraphEdge {
        source: source.to_string(),
        target: target.to_string(),
        kind,
        rel: "CALLS".to_string(),
        source_kind: "symbol".to_string(),
        target_kind: "symbol".to_string(),
        source_name: source.to_string(),
        target_name: target_name.to_string(),
        source_file: "src/lib.rs".to_string(),
        target_file: "src/lib.rs".to_string(),
        owner_path: "src/lib.rs".to_string(),
        owner_hash: owner_hash.to_string(),
        provenance: "EXTRACTED".to_string(),
    }
}

fn source_repo() -> anyhow::Result<(tempfile::TempDir, RepositoryBinding)> {
    let temporary = tempfile::tempdir()?;
    let repo = temporary.path();
    initialize_repo(repo)?;
    std::fs::create_dir(repo.join("src"))?;
    std::fs::write(repo.join("src/lib.rs"), SOURCE)?;
    git(repo, &["add", "src/lib.rs"])?;
    let root = commit(repo, "root")?;

    std::fs::write(repo.join("binary.bin"), b"plain prefix\0binary")?;
    git(repo, &["add", "binary.bin"])?;
    let link_oid = git_input(repo, &["hash-object", "-w", "--stdin"], b"src/lib.rs")?;
    git(
        repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{link_oid},source-link"),
        ],
    )?;
    git(
        repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{root},vendor/dependency"),
        ],
    )?;
    let commit_oid = commit(repo, "tracked exclusions")?;
    let binding = RepositoryBinding {
        project_id: "project-1".to_string(),
        tree_oid: git(repo, &["rev-parse", "HEAD^{tree}"])?,
        commit_oid,
    };
    Ok((temporary, binding))
}

#[test]
#[serial_test::serial(evidence_git)]
fn documented_bound_request_reads_committed_source() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    // The request shape the CLI documents for a commit-bound range read.
    let json = r#"{"schema_version":1,"operation":"read","binding":{"project_id":"PROJECT_ID","commit_oid":"COMMIT_OID","tree_oid":"TREE_OID"},"read":{"kind":"range","path":"src/lib.rs","start_line":1,"end_line":1}}"#
        .replace("PROJECT_ID", &binding.project_id)
        .replace("COMMIT_OID", &binding.commit_oid)
        .replace("TREE_OID", &binding.tree_oid);
    let request: EvidenceRequest = serde_json::from_str(&json)?;
    assert_eq!(request.binding, binding);
    let library = EvidenceLibrary::new(
        temporary.path(),
        binding.clone(),
        Arc::new(FakeFacts::for_source(&binding)),
    )?;
    // Commit-bound reads must serve Git bytes even when working-tree bytes differ.
    std::fs::write(
        temporary.path().join("src/lib.rs"),
        "changed working tree\n",
    )?;
    let response = library.query(request)?;
    assert!(response.complete);
    assert!(response.warnings.is_empty());
    assert_eq!(response.binding, binding);
    let EvidenceItem::Source(source) = &response.items[0] else {
        panic!("expected source evidence");
    };
    assert_eq!(source.excerpt, "use std::fmt;\n");
    Ok(())
}

#[test]
#[serial_test::serial(evidence_git)]
fn test_live_evidence_contract() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let facts = FakeFacts::for_source(&binding);
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts.clone()))?;

    let range_request = request(
        &binding,
        EvidenceOperation::Read {
            read: ReadSelector::Range {
                path: "src/lib.rs".to_string(),
                start_line: 3,
                end_line: 6,
            },
        },
    );
    let mut encoded_request = serde_json::to_value(&range_request)?;
    assert_eq!(encoded_request["operation"], "read");
    let decoded_request: EvidenceRequest = serde_json::from_value(encoded_request.clone())?;
    assert_eq!(decoded_request, range_request);
    encoded_request["unexpected"] = serde_json::json!(true);
    assert!(serde_json::from_value::<EvidenceRequest>(encoded_request).is_err());
    let first = library.query(range_request.clone())?;
    let repeated = library.query(range_request)?;
    assert_eq!(first, repeated);
    let EvidenceItem::Source(source) = &first.items[0] else {
        panic!("expected source evidence")
    };
    assert_eq!(
        source.excerpt,
        "fn alpha() {\n    beta();\n    gamma();\n}\n"
    );
    assert_eq!(
        source.numbered_excerpt,
        "3| fn alpha() {\n4|     beta();\n5|     gamma();\n6| }\n"
    );
    assert!(first.warnings.is_empty());
    assert_eq!(source.line_start, 3);
    assert_eq!(source.line_end, 6);
    assert_eq!(source.byte_end - source.byte_start, source.excerpt.len());
    assert_eq!(
        source.excerpt_hash,
        gobby_core::indexing::content_hash(source.excerpt.as_bytes())
    );

    let symbol_response = library.query(request(
        &binding,
        EvidenceOperation::Read {
            read: ReadSelector::Symbol {
                path: "src/lib.rs".to_string(),
                qualified_name: "crate::alpha".to_string(),
            },
        },
    ))?;
    assert_eq!(symbol_response.items.len(), 1);

    for lane in [
        SearchLane::Symbol,
        SearchLane::LexicalSymbol,
        SearchLane::Literal,
        SearchLane::Regex,
        SearchLane::Content,
    ] {
        let query = if lane == SearchLane::Symbol {
            "alpha"
        } else {
            "beta"
        };
        let response = library.query(request(
            &binding,
            EvidenceOperation::Search {
                search: search_selector(lane, query),
            },
        ))?;
        assert!(!response.items.is_empty(), "lane {lane:?}");
        assert!(response.complete, "lane {lane:?}");
    }

    let source_symbol = EntitySelector::SymbolId {
        id: "alpha".to_string(),
    };
    for graph_query in [GraphQuery::Callees, GraphQuery::ScopedView] {
        let response = library.query(request(
            &binding,
            EvidenceOperation::Graph {
                graph: graph_selector(graph_query, source_symbol.clone()),
            },
        ))?;
        assert!(!response.items.is_empty(), "graph {graph_query:?}");
        let expected_direction = if graph_query == GraphQuery::ScopedView {
            GraphDirection::Both
        } else {
            GraphDirection::Outgoing
        };
        assert!(response.items.iter().all(|item| {
            matches!(item, EvidenceItem::Graph(edge) if edge.direction == expected_direction)
        }));
        if graph_query == GraphQuery::ScopedView {
            assert!(response.items.iter().any(|item| {
                matches!(
                    item,
                    EvidenceItem::Graph(edge)
                        if edge.from.id == "gamma" && edge.to.id == "beta"
                )
            }));
        }
    }
    for graph_query in [GraphQuery::Callers, GraphQuery::Usages] {
        let response = library.query(request(
            &binding,
            EvidenceOperation::Graph {
                graph: graph_selector(
                    graph_query,
                    EntitySelector::SymbolId {
                        id: "beta".to_string(),
                    },
                ),
            },
        ))?;
        assert!(!response.items.is_empty(), "graph {graph_query:?}");
        assert!(response.items.iter().all(|item| {
            matches!(
                item,
                EvidenceItem::Graph(edge) if edge.direction == GraphDirection::Incoming
            )
        }));
    }
    let imports = library.query(request(
        &binding,
        EvidenceOperation::Graph {
            graph: graph_selector(
                GraphQuery::Imports,
                EntitySelector::Path {
                    path: "src/lib.rs".to_string(),
                },
            ),
        },
    ))?;
    assert!(!imports.items.is_empty());
    assert!(matches!(
        &imports.items[0],
        EvidenceItem::Graph(edge) if edge.direction == GraphDirection::Outgoing
    ));
    let excluded_graph = library
        .query(request(
            &binding,
            EvidenceOperation::Graph {
                graph: graph_selector(
                    GraphQuery::Imports,
                    EntitySelector::Path {
                        path: "source-link".to_string(),
                    },
                ),
            },
        ))
        .expect_err("excluded graph roots cannot reach indexed facts");
    assert_eq!(excluded_graph.code(), "invalid_selector");

    let mut path_selector = graph_selector(GraphQuery::DirectedPath, source_symbol);
    path_selector.target = Some(EntitySelector::SymbolId {
        id: "beta".to_string(),
    });
    let path = library.query(request(
        &binding,
        EvidenceOperation::Graph {
            graph: path_selector,
        },
    ))?;
    assert_eq!(path.items.len(), 1);

    let mut truncated_selector = graph_selector(
        GraphQuery::Callers,
        EntitySelector::SymbolId {
            id: "beta".to_string(),
        },
    );
    truncated_selector.limit = 1;
    let truncated = library.query(request(
        &binding,
        EvidenceOperation::Graph {
            graph: truncated_selector,
        },
    ))?;
    assert_eq!(truncated.completeness, Completeness::TruncatedTraversal);
    assert!(!truncated.complete);

    let mut contradictory_direction = graph_selector(
        GraphQuery::Callers,
        EntitySelector::SymbolId {
            id: "beta".to_string(),
        },
    );
    contradictory_direction.direction = Some(GraphDirection::Outgoing);
    assert_eq!(
        library
            .query(request(
                &binding,
                EvidenceOperation::Graph {
                    graph: contradictory_direction
                },
            ))
            .expect_err("callers cannot be labeled outgoing")
            .code(),
        "invalid_selector"
    );

    let mut bounded_view = graph_selector(
        GraphQuery::ScopedView,
        EntitySelector::SymbolId {
            id: "alpha".to_string(),
        },
    );
    bounded_view.limit = 3;
    let bounded_view = library.query(request(
        &binding,
        EvidenceOperation::Graph {
            graph: bounded_view,
        },
    ))?;
    assert_eq!(bounded_view.items.len(), 3);
    assert_eq!(bounded_view.completeness, Completeness::Complete);

    let mut ambiguous_facts = FakeFacts::for_source(&binding);
    ambiguous_facts.edges[0].provenance = "AMBIGUOUS".to_string();
    let ambiguous_library =
        EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(ambiguous_facts))?;
    let ambiguous = ambiguous_library.query(request(
        &binding,
        EvidenceOperation::Graph {
            graph: graph_selector(
                GraphQuery::Callees,
                EntitySelector::SymbolId {
                    id: "alpha".to_string(),
                },
            ),
        },
    ))?;
    assert!(matches!(
        &ambiguous.items[0],
        EvidenceItem::Graph(edge) if edge.provenance == GraphProvenance::Unresolved
    ));

    let hybrid_identity = HybridIdentity {
        endpoint: "https://embedding.invalid/v1".to_string(),
        model: "fixed-model".to_string(),
        dimension: 768,
        index_id: "index-7".to_string(),
    };
    let hybrid_library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?
        .with_hybrid(Arc::new(FailingHybrid {
            identity: hybrid_identity.clone(),
        }));
    let mut hybrid_selector = search_selector(SearchLane::Hybrid, "alpha");
    hybrid_selector.hybrid_identity = Some(hybrid_identity);
    let error = hybrid_library
        .query(request(
            &binding,
            EvidenceOperation::Search {
                search: hybrid_selector,
            },
        ))
        .expect_err("semantic failure must not fall back");
    assert_eq!(error.code(), "semantic_failure");

    let mut stale_facts = FakeFacts::for_source(&binding);
    stale_facts.symbols[0].byte_end = SOURCE.len() + 1;
    let stale_library =
        EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(stale_facts))?;
    let error = stale_library
        .query(request(
            &binding,
            EvidenceOperation::Read {
                read: ReadSelector::Symbol {
                    path: "src/lib.rs".to_string(),
                    qualified_name: "crate::alpha".to_string(),
                },
            },
        ))
        .expect_err("stale symbol offsets must fail");
    assert_eq!(error.code(), "stale_range");

    let mut shifted_facts = FakeFacts::for_source(&binding);
    shifted_facts.symbols[1].byte_start += 1;
    let shifted_library =
        EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(shifted_facts))?;
    let error = shifted_library
        .query(request(
            &binding,
            EvidenceOperation::Read {
                read: ReadSelector::Symbol {
                    path: "src/lib.rs".to_string(),
                    qualified_name: "crate::beta".to_string(),
                },
            },
        ))
        .expect_err("same-line stale symbol offsets must fail");
    assert_eq!(error.code(), "stale_range");

    let error = library
        .query(request(
            &binding,
            EvidenceOperation::Read {
                read: ReadSelector::Range {
                    path: "../outside".to_string(),
                    start_line: 1,
                    end_line: 1,
                },
            },
        ))
        .expect_err("unsafe path must fail");
    assert_eq!(error.code(), "unsafe_path");

    let mut narrow = request(
        &binding,
        EvidenceOperation::Read {
            read: ReadSelector::Range {
                path: "src/lib.rs".to_string(),
                start_line: 1,
                end_line: 9,
            },
        },
    );
    narrow.max_bytes = 1;
    assert_eq!(
        library
            .query(narrow)
            .expect_err("whole item is oversized")
            .code(),
        "narrowing_required"
    );

    assert_commit_metadata_contract()?;
    assert_continuation_binding(&library)?;
    Ok(())
}

fn assert_continuation_binding(library: &EvidenceLibrary) -> anyhow::Result<()> {
    let mut metadata = request(
        &library.binding,
        EvidenceOperation::Read {
            read: ReadSelector::CommitMetadata { commit_oid: None },
        },
    );
    let full = library.query(metadata.clone())?;
    let largest = full
        .items
        .iter()
        .map(serde_json::to_vec)
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .map(|item| item.len())
        .max()
        .unwrap_or(1);
    metadata.max_bytes = largest + 1;
    let first = library.query(metadata.clone())?;
    let continuation = first.continuation.clone().expect("metadata must paginate");
    assert_eq!(first.completeness, Completeness::Paginated);
    metadata.continuation = Some(continuation.clone());
    let second = library.query(metadata)?;
    assert_ne!(first.items, second.items);

    let mut changed = request(
        &library.binding,
        EvidenceOperation::Read {
            read: ReadSelector::Range {
                path: "src/lib.rs".to_string(),
                start_line: 1,
                end_line: 1,
            },
        },
    );
    changed.continuation = Some(continuation);
    assert_eq!(
        library.query(changed).expect_err("bound cursor").code(),
        "continuation_mismatch"
    );
    Ok(())
}

#[test]
fn commit_metadata_can_read_history_without_rebinding_the_source_index() -> anyhow::Result<()> {
    let (temporary, mut binding) = source_repo()?;
    let repo = temporary.path();
    std::fs::write(repo.join("history.txt"), "historical value\n")?;
    git(repo, &["add", "history.txt"])?;
    binding.commit_oid = commit(repo, "historical change")?;
    binding.tree_oid = git(repo, &["rev-parse", "HEAD^{tree}"])?;
    std::fs::write(repo.join("history.txt"), "current value\n")?;
    std::fs::write(repo.join("later.txt"), "later\n")?;
    git(repo, &["add", "history.txt", "later.txt"])?;
    let later = commit(repo, "later change")?;
    let current_binding = RepositoryBinding {
        commit_oid: later.clone(),
        tree_oid: git(repo, &["rev-parse", "HEAD^{tree}"])?,
        ..binding.clone()
    };
    let library = EvidenceLibrary::new(
        repo,
        current_binding.clone(),
        Arc::new(FakeFacts::for_source(&current_binding)),
    )?;
    let response = library.query(request(
        &current_binding,
        EvidenceOperation::Read {
            read: ReadSelector::CommitMetadata {
                commit_oid: Some(binding.commit_oid.clone()),
            },
        },
    ))?;
    assert_eq!(response.binding, current_binding);
    assert!(!response.items.is_empty());
    for item in response.items {
        let EvidenceItem::CommitMetadata(item) = item else {
            panic!("expected commit metadata");
        };
        assert_eq!(item.commit_oid, binding.commit_oid);
        assert_ne!(item.commit_oid, later);
        assert!(item.patch.contains("+historical value"));
        assert!(!item.patch.contains("current value"));
        assert_eq!(
            item.record_hash,
            super::source::canonical_hash(&(&item.changed_path, &item.patch))?
        );
        assert_ne!(
            item.changed_path.and_then(|path| path.new_path),
            Some("later.txt".to_string())
        );
    }
    for invalid in ["HEAD", "--all", "", "not-a-commit"] {
        assert!(matches!(
            read::validate_selector(&ReadSelector::CommitMetadata {
                commit_oid: Some(invalid.to_string()),
            }),
            Err(EvidenceError::InvalidSelector { .. })
        ));
    }
    Ok(())
}

/// The documented binding recovery (`commit_metadata` with default options) must
/// succeed even when one changed path's full metadata exceeds the default budget.
#[test]
fn commit_metadata_recovers_binding_within_default_budget_for_oversized_patch() -> anyhow::Result<()>
{
    let (temporary, mut binding) = source_repo()?;
    let repo = temporary.path();
    let large: String = (0..2_000)
        .map(|line| format!("oversized commit metadata line {line:05}\n"))
        .collect();
    std::fs::write(repo.join("large.txt"), &large)?;
    git(repo, &["add", "large.txt"])?;
    binding.commit_oid = commit(repo, "oversized change")?;
    binding.tree_oid = git(repo, &["rev-parse", "HEAD^{tree}"])?;
    let full_patch = git(
        repo,
        &["show", "--format=", &binding.commit_oid, "--", "large.txt"],
    )?;
    assert_eq!(DEFAULT_MAX_BYTES, 16_384);
    assert!(
        full_patch.len() > DEFAULT_MAX_BYTES,
        "fixture must exceed the default budget"
    );

    let library = EvidenceLibrary::new(
        repo,
        binding.clone(),
        Arc::new(FakeFacts::for_source(&binding)),
    )?;
    let metadata = request(
        &binding,
        EvidenceOperation::Read {
            read: ReadSelector::CommitMetadata { commit_oid: None },
        },
    );
    assert_eq!(metadata.max_bytes, DEFAULT_MAX_BYTES);
    let response = library
        .query(metadata)
        .map_err(|error| anyhow::anyhow!("default commit_metadata read failed: {error}"))?;
    assert!(!response.binding.project_id.is_empty());
    assert_eq!(response.binding.project_id, binding.project_id);
    assert!(!response.items.is_empty());
    for item in &response.items {
        assert!(serde_json::to_vec(item)?.len() <= DEFAULT_MAX_BYTES);
        let EvidenceItem::CommitMetadata(item) = item else {
            panic!("expected commit metadata, got {item:?}");
        };
        assert_eq!(item.commit_oid, binding.commit_oid);
    }
    Ok(())
}

#[test]
fn commit_metadata_reports_omitted_patch_and_recovers_it_with_larger_budget() -> anyhow::Result<()>
{
    let (temporary, mut binding) = source_repo()?;
    let repo = temporary.path();
    std::fs::write(repo.join("large.txt"), "large change\n".repeat(2_000))?;
    git(repo, &["add", "large.txt"])?;
    binding.commit_oid = commit(repo, "large change")?;
    binding.tree_oid = git(repo, &["rev-parse", "HEAD^{tree}"])?;
    let library = EvidenceLibrary::new(
        repo,
        binding.clone(),
        Arc::new(FakeFacts::for_source(&binding)),
    )?;
    let mut metadata = request(
        &binding,
        EvidenceOperation::Read {
            read: ReadSelector::CommitMetadata { commit_oid: None },
        },
    );
    let bounded = library.query(metadata.clone())?;
    assert!(!bounded.complete);
    assert_eq!(
        serde_json::to_value(bounded.completeness)?,
        "truncated_patch"
    );
    assert!(bounded.warnings.iter().any(|warning| {
        warning.code == "commit_patch_omitted" && warning.path.as_deref() == Some("large.txt")
    }));
    let EvidenceItem::CommitMetadata(omitted) = &bounded.items[0] else {
        panic!("expected commit metadata");
    };
    assert!(omitted.patch.contains("patch omitted"));
    assert_eq!(
        omitted.record_hash,
        super::source::canonical_hash(&(&omitted.changed_path, &omitted.patch))?
    );

    metadata.max_bytes = 100_000;
    let full = library.query(metadata)?;
    assert!(full.complete);
    assert_eq!(full.completeness, Completeness::Complete);
    assert!(full.warnings.is_empty());
    let EvidenceItem::CommitMetadata(restored) = &full.items[0] else {
        panic!("expected commit metadata");
    };
    assert_eq!(restored.patch.matches("+large change\n").count(), 2_000);
    assert_ne!(restored.record_hash, omitted.record_hash);
    assert_ne!(restored.evidence_id, omitted.evidence_id);
    Ok(())
}

fn assert_commit_metadata_contract() -> anyhow::Result<()> {
    let temporary = tempfile::tempdir()?;
    let repo = temporary.path();
    initialize_repo(repo)?;
    std::fs::write(repo.join("old.txt"), "root\n")?;
    git(repo, &["add", "old.txt"])?;
    let root = commit(repo, "root")?;
    let root_snapshot = provenance::load_commit_binding(repo, &root)?;
    assert!(root_snapshot.parent_oids.is_empty());
    assert_eq!(root_snapshot.comparison_kind, ComparisonKind::EmptyTree);
    assert!(root_snapshot.changed_paths.iter().any(|change| {
        change.status == ChangeStatus::Added && change.new_path.as_deref() == Some("old.txt")
    }));
    git(repo, &["mv", "old.txt", "renamed.txt"])?;
    let renamed = commit(repo, "rename")?;
    let rename_snapshot = provenance::load_commit_binding(repo, &renamed)?;
    assert!(rename_snapshot.changed_paths.iter().any(|change| {
        change.status == ChangeStatus::Renamed
            && change.old_path.as_deref() == Some("old.txt")
            && change.new_path.as_deref() == Some("renamed.txt")
            && change.old_blob_oid == change.new_blob_oid
    }));

    git(repo, &["rm", "--quiet", "renamed.txt"])?;
    let deleted = commit(repo, "delete")?;
    let delete_snapshot = provenance::load_commit_binding(repo, &deleted)?;
    assert!(delete_snapshot.changed_paths.iter().any(|change| {
        change.status == ChangeStatus::Deleted && change.old_path.as_deref() == Some("renamed.txt")
    }));

    std::fs::write(repo.join("shared.txt"), "base\n")?;
    git(repo, &["add", "shared.txt"])?;
    let base = commit(repo, "merge base")?;
    git(repo, &["branch", "feature", &base])?;
    git(repo, &["checkout", "--quiet", "feature"])?;
    std::fs::write(repo.join("shared.txt"), "feature\n")?;
    git(repo, &["add", "shared.txt"])?;
    commit(repo, "feature change")?;
    git(repo, &["checkout", "--quiet", "main"])?;
    std::fs::write(repo.join("main.txt"), "main\n")?;
    git(repo, &["add", "main.txt"])?;
    let first_parent = commit(repo, "main change")?;
    git(
        repo,
        &[
            "-c",
            "user.name=Evidence Test",
            "-c",
            "user.email=evidence@example.invalid",
            "merge",
            "--quiet",
            "--no-ff",
            "feature",
            "-m",
            "merge",
        ],
    )?;
    let merge = git(repo, &["rev-parse", "HEAD"])?;
    let merge_snapshot = provenance::load_commit_binding(repo, &merge)?;
    assert_eq!(merge_snapshot.parent_oids.len(), 2);
    assert_eq!(merge_snapshot.comparison_parent_oid, first_parent);
    assert!(merge_snapshot.changed_paths.iter().any(|change| {
        change.status == ChangeStatus::Modified && change.new_path.as_deref() == Some("shared.txt")
    }));
    Ok(())
}

#[cfg(unix)]
#[test]
fn commit_parents_are_read_without_signature_display() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let temporary = tempfile::tempdir()?;
    let marker = temporary.path().join("marker");
    let signer = temporary.path().join("signer");
    let script = format!(
        "#!/bin/sh\ncat > /dev/null\necho ran >> '{}'\n\
         printf '\\n[GNUPG:] SIG_CREATED \\n' >&2\n\
         echo '-----BEGIN PGP SIGNATURE-----'\n",
        marker.display()
    );
    std::fs::write(&signer, script)?;
    std::fs::set_permissions(&signer, std::fs::Permissions::from_mode(0o755))?;

    let repo = temporary.path().join("repo");
    std::fs::create_dir(&repo)?;
    initialize_repo(&repo)?;
    for (name, value) in [
        ("gpg.program", signer.to_string_lossy().as_ref()),
        ("commit.gpgSign", "true"),
        ("log.showSignature", "true"),
    ] {
        git(&repo, &["config", name, value])?;
    }
    std::fs::write(repo.join("file.txt"), "one\n")?;
    git(&repo, &["add", "file.txt"])?;
    let root = commit(&repo, "root")?;
    std::fs::write(repo.join("file.txt"), "two\n")?;
    git(&repo, &["add", "file.txt"])?;
    let signed = commit(&repo, "signed")?;
    std::fs::remove_file(&marker)?;
    git(&repo, &["show", "-s", "--format=%P", &signed])?;
    anyhow::ensure!(marker.exists(), "plain git show runs the program");
    std::fs::remove_file(&marker)?;

    let snapshot = provenance::load_commit_binding(&repo, &signed);
    assert!(!marker.exists(), "the program ran");
    assert_eq!(snapshot?.parent_oids, [root]);
    Ok(())
}

#[test]
fn hybrid_search_reports_union_truncation() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let mut facts = FakeFacts::for_source(&binding);
    let seed = facts.symbols[0].clone();
    facts.symbols = [
        ("lexical-one", "needle_one"),
        ("lexical-two", "needle_two"),
        ("semantic-one", "other_one"),
        ("semantic-two", "other_two"),
    ]
    .into_iter()
    .map(|(id, name)| SymbolFact {
        id: id.to_string(),
        name: name.to_string(),
        qualified_name: format!("crate::{name}"),
        ..seed.clone()
    })
    .collect();
    let identity = HybridIdentity {
        endpoint: "https://embedding.invalid/v1".to_string(),
        model: "fixed-model".to_string(),
        dimension: 768,
        index_id: "index-union".to_string(),
    };
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?
        .with_hybrid(Arc::new(StaticHybrid {
            identity: identity.clone(),
            symbol_ids: vec!["semantic-one".to_string(), "semantic-two".to_string()],
        }));
    let mut selector = search_selector(SearchLane::Hybrid, "needle");
    selector.limit = 3;
    selector.hybrid_identity = Some(identity);

    let response = library.query(request(
        &binding,
        EvidenceOperation::Search { search: selector },
    ))?;
    assert_eq!(response.items.len(), 3);
    assert_eq!(response.completeness, Completeness::TruncatedIndex);
    assert!(!response.complete);
    assert!(response.continuation.is_none());
    Ok(())
}

#[test]
fn symbol_search_honors_directory_scopes() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let library = EvidenceLibrary::new(
        temporary.path(),
        binding.clone(),
        Arc::new(FakeFacts::for_source(&binding)),
    )?;
    for (scope, expected_items) in [("src", 1), ("src/lib.rs", 1), ("lib", 0)] {
        let mut selector = search_selector(SearchLane::Symbol, "alpha");
        selector.paths = vec![scope.to_string()];
        let response = library.query(request(
            &binding,
            EvidenceOperation::Search { search: selector },
        ))?;
        assert_eq!(response.items.len(), expected_items, "scope {scope}");
    }
    Ok(())
}

#[test]
fn non_directed_graph_queries_reject_target_selectors() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let facts = FakeFacts::for_source(&binding);
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?;

    for query in [
        GraphQuery::Callers,
        GraphQuery::Callees,
        GraphQuery::Usages,
        GraphQuery::Imports,
        GraphQuery::ScopedView,
    ] {
        let source = if query == GraphQuery::Imports {
            EntitySelector::Path {
                path: "src/lib.rs".to_string(),
            }
        } else {
            EntitySelector::SymbolId {
                id: "alpha".to_string(),
            }
        };
        let mut selector = graph_selector(query, source);
        selector.target = Some(EntitySelector::SymbolId {
            id: "beta".to_string(),
        });
        let error = library
            .query(request(
                &binding,
                EvidenceOperation::Graph { graph: selector },
            ))
            .expect_err("target is valid only for directed_path");
        assert_eq!(error.code(), "invalid_selector", "query {query:?}");
    }
    Ok(())
}

#[test]
fn dirty_indexed_files_and_documentation_are_citable() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let root = temporary.path();
    let dirty = "pub fn edited() {}\n";
    std::fs::write(root.join("src/lib.rs"), dirty)?;
    std::fs::create_dir_all(root.join("docs/guides"))?;
    let docs = "Use postgresql://gobby:gobby@localhost for local development.\n";
    std::fs::write(root.join("docs/guides/cli-commands.md"), docs)?;
    let mut facts = FakeFacts::for_source(&binding);
    facts.files[0].content_hash = gobby_core::indexing::content_hash(dirty.as_bytes());
    facts.files.push(FileFact {
        id: FileId::new("docs/guides/cli-commands.md"),
        path: "docs/guides/cli-commands.md".into(),
        language: "markdown".into(),
        symbol_count: 0,
        content_hash: gobby_core::indexing::content_hash(docs.as_bytes()),
    });
    let library = EvidenceLibrary::new(root, binding.clone(), Arc::new(facts))?.with_working_tree();
    for (path, expected) in [("src/lib.rs", dirty), ("docs/guides/cli-commands.md", docs)] {
        let response = library.query(request(
            &binding,
            EvidenceOperation::Read {
                read: ReadSelector::Range {
                    path: path.into(),
                    start_line: 1,
                    end_line: 1,
                },
            },
        ))?;
        let EvidenceItem::Source(source) = &response.items[0] else {
            panic!("source evidence");
        };
        assert_eq!(source.excerpt, expected);
        assert_eq!(
            source.content_hash,
            gobby_core::indexing::content_hash(expected.as_bytes())
        );
    }
    std::fs::write(root.join("src/lib.rs"), "changed after indexing\n")?;
    let error = library
        .query(request(
            &binding,
            EvidenceOperation::Read {
                read: ReadSelector::Range {
                    path: "src/lib.rs".into(),
                    start_line: 1,
                    end_line: 1,
                },
            },
        ))
        .expect_err("unindexed edit cannot carry the old hash");
    assert_eq!(error.code(), "stale_range");
    Ok(())
}

#[test]
fn working_tree_excerpts_that_differ_from_the_binding_are_marked_dirty() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let root = temporary.path();
    let first_line = |path: &str| {
        request(
            &binding,
            EvidenceOperation::Read {
                read: ReadSelector::Range {
                    path: path.into(),
                    start_line: 1,
                    end_line: 1,
                },
            },
        )
    };
    let clean = EvidenceLibrary::new(
        root,
        binding.clone(),
        Arc::new(FakeFacts::for_source(&binding)),
    )?
    .with_working_tree()
    .query(first_line("src/lib.rs"))?;
    assert!(clean.warnings.is_empty());

    std::fs::write(root.join("src/lib.rs"), "pub fn staged() {}\n")?;
    git(root, &["add", "src/lib.rs"])?;
    let dirty = "pub fn staged() {}\npub fn unstaged() {}\n";
    std::fs::write(root.join("src/lib.rs"), dirty)?;
    let untracked = "Working-tree notes.\n";
    std::fs::write(root.join("notes.md"), untracked)?;
    let mut facts = FakeFacts::for_source(&binding);
    facts.files[0].content_hash = gobby_core::indexing::content_hash(dirty.as_bytes());
    facts.files.push(FileFact {
        id: FileId::new("notes.md"),
        path: "notes.md".into(),
        language: "markdown".into(),
        symbol_count: 0,
        content_hash: gobby_core::indexing::content_hash(untracked.as_bytes()),
    });
    let library = EvidenceLibrary::new(root, binding.clone(), Arc::new(facts))?.with_working_tree();
    for (path, excerpt, state) in [
        ("src/lib.rs", "pub fn staged() {}\n", "differ from"),
        ("notes.md", untracked, "are absent from or unreadable at"),
    ] {
        let response = library.query(first_line(path))?;
        let EvidenceItem::Source(source) = &response.items[0] else {
            panic!("source evidence");
        };
        assert_eq!(source.excerpt, excerpt);
        assert_eq!(response.binding, binding);
        assert_eq!(
            response.warnings,
            vec![EvidenceWarning {
                code: "binding_dirty".into(),
                message: format!(
                    "{path} excerpt bytes come from the working tree and {state} binding commit {}",
                    binding.commit_oid
                ),
                path: Some(path.into()),
            }]
        );
    }

    // Graph items embed working-tree source too: commit other bytes, restore SOURCE.
    git(root, &["add", "src/lib.rs"])?;
    let commit_oid = commit(root, "dirty")?;
    std::fs::write(root.join("src/lib.rs"), SOURCE)?;
    let moved = RepositoryBinding {
        tree_oid: git(root, &["rev-parse", "HEAD^{tree}"])?,
        commit_oid,
        ..binding
    };
    let response =
        EvidenceLibrary::new(root, moved.clone(), Arc::new(FakeFacts::for_source(&moved)))?
            .with_working_tree()
            .query(request(
                &moved,
                EvidenceOperation::Graph {
                    graph: graph_selector(
                        GraphQuery::Callees,
                        EntitySelector::SymbolId {
                            id: "alpha".to_string(),
                        },
                    ),
                },
            ))?;
    assert!(!response.items.is_empty());
    assert!(
        response
            .items
            .iter()
            .all(|item| matches!(item, EvidenceItem::Graph(_)))
    );
    assert_eq!(
        response.warnings,
        vec![EvidenceWarning {
            code: "binding_dirty".into(),
            message: format!(
                "src/lib.rs excerpt bytes come from the working tree and differ from binding commit {}",
                moved.commit_oid
            ),
            path: Some("src/lib.rs".into()),
        }]
    );
    Ok(())
}

#[test]
fn evidence_rejects_foreign_index_and_unsafe_provenance() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let mut facts = FakeFacts::for_source(&binding);
    facts.project_id = "another-project".into();
    assert!(EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts)).is_err());
    let mut malformed = request(
        &binding,
        EvidenceOperation::Read {
            read: ReadSelector::CommitMetadata { commit_oid: None },
        },
    );
    malformed.binding.commit_oid = "--output=/tmp/foreign".into();
    assert_eq!(
        validate_request_shape(&malformed)
            .expect_err("full oid required")
            .code(),
        "invalid_selector"
    );
    Ok(())
}

fn range_read(start_line: usize, end_line: usize) -> EvidenceOperation {
    EvidenceOperation::Read {
        read: ReadSelector::Range {
            path: "src/lib.rs".into(),
            start_line,
            end_line,
        },
    }
}

#[test]
fn bound_range_reads_commit_blob_after_head_moves() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let root = temporary.path();
    let original = EvidenceLibrary::new(
        root,
        binding.clone(),
        Arc::new(FakeFacts::for_source(&binding)),
    )?
    .query(request(&binding, range_read(1, 9)))?;
    let changed = "pub fn replacement() {}\n";
    std::fs::write(root.join("src/lib.rs"), changed)?;
    git(root, &["add", "src/lib.rs"])?;
    let head_b = commit(root, "replace source")?;
    assert_ne!(head_b, binding.commit_oid);
    let mut current_facts = FakeFacts::for_source(&binding);
    current_facts.files[0].content_hash = gobby_core::indexing::content_hash(changed.as_bytes());
    let library = EvidenceLibrary::new(root, binding.clone(), Arc::new(current_facts))?;
    let after_move = library.query(request(&binding, range_read(1, 9)))?;
    assert_eq!(after_move, original);
    let EvidenceItem::Source(source) = &after_move.items[0] else {
        anyhow::bail!("expected source");
    };
    assert_eq!(source.excerpt, SOURCE);
    assert_eq!(
        source.content_hash,
        gobby_core::indexing::content_hash(SOURCE.as_bytes())
    );
    assert_ne!(
        source.content_hash,
        gobby_core::indexing::content_hash(changed.as_bytes())
    );
    // Historical range reads remain possible when the refreshed index and checkout lack the path.
    std::fs::remove_file(root.join("src/lib.rs"))?;
    let mut empty = FakeFacts::for_source(&binding);
    empty.files.clear();
    let library = EvidenceLibrary::new(root, binding.clone(), Arc::new(empty))?;
    assert_eq!(
        library.query(request(&binding, range_read(1, 9)))?,
        original
    );
    Ok(())
}

#[test]
fn bound_reads_refuse_missing_commit_path_and_mismatched_tree() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let root = temporary.path();
    std::fs::write(
        root.join("untracked.rs"),
        "working-tree fallback must not escape\n",
    )?;
    let mut absent_commit = binding.clone();
    absent_commit.commit_oid = "f".repeat(40);
    let mut wrong_tree = binding.clone();
    wrong_tree.tree_oid = "f".repeat(40);
    for (selected, path) in [
        (absent_commit, "src/lib.rs"),
        (binding.clone(), "untracked.rs"),
        (wrong_tree, "src/lib.rs"),
        (binding.clone(), "source-link"),
        (binding.clone(), "vendor/dependency"),
    ] {
        let library = EvidenceLibrary::new(
            root,
            selected.clone(),
            Arc::new(FakeFacts::for_source(&selected)),
        )?;
        let operation = EvidenceOperation::Read {
            read: ReadSelector::Range {
                path: path.into(),
                start_line: 1,
                end_line: 1,
            },
        };
        let error = library
            .query(request(&selected, operation))
            .expect_err("no working-tree fallback");
        assert_eq!(error.code(), "repository_binding_mismatch");
        let detail = error.to_string();
        assert!(detail.contains(&selected.commit_oid), "{detail}");
        assert!(detail.contains(&selected.tree_oid), "{detail}");
        assert!(detail.contains(path), "{detail}");
        assert!(
            !detail.contains("working-tree fallback must not escape"),
            "{detail}"
        );
    }
    Ok(())
}

#[test]
fn batched_bound_blob_reads_keep_per_path_results_in_request_order() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let paths = [
        "binary.bin",
        "untracked.rs",
        "src/lib.rs",
        "source-link",
        "vendor/dependency",
        "binary.bin",
    ];
    let blobs = super::provenance::read_bound_blobs(temporary.path(), &binding, &paths);
    assert_eq!(blobs.len(), paths.len());
    let read = |index: usize| {
        blobs[index]
            .as_ref()
            .map(Vec::as_slice)
            .map_err(ToString::to_string)
    };
    assert_eq!(read(0), Ok(&b"plain prefix\0binary"[..]));
    assert_eq!(read(2), Ok(SOURCE.as_bytes()));
    assert_eq!(read(5), Ok(&b"plain prefix\0binary"[..]));
    for (index, reason) in [
        (1, "path is absent from the bound commit"),
        (3, "bound path is not a regular file"),
        (4, "bound path is not a regular file"),
    ] {
        let detail = read(index).expect_err("unreadable bound path");
        assert!(detail.contains(paths[index]), "{detail}");
        assert!(detail.ends_with(reason), "{detail}");
    }
    Ok(())
}

#[test]
fn large_batched_bound_blob_read_completes_past_the_stdin_pipe_limit() -> anyhow::Result<()> {
    // 10000 cat-file requests send about 410 KB of stdin, enough to fill git's stdout
    // pipe several times over. Writing all of stdin before draining stdout hung here.
    const FILES: usize = 10_000;
    let temporary = tempfile::tempdir()?;
    let repo = temporary.path();
    initialize_repo(repo)?;
    let names = (0..FILES)
        .map(|index| format!("batch/file-{index:05}.txt"))
        .collect::<Vec<_>>();
    // One fast-import stream writes the blobs and the commit that tracks them as a pack.
    // Per-file `hash-object -w` wrote 10,000 loose objects and dominated this test's runtime.
    let blobs = names
        .iter()
        .enumerate()
        .map(|(index, name)| format!("blob\nmark :{}\ndata {}\n{name}\n", index + 1, name.len()))
        .collect::<String>();
    let commit_header = "commit refs/heads/main\n\
        committer Evidence Test <evidence@example.invalid> 0 +0000\n\
        data 10\n\
        many files\n";
    let entries = names
        .iter()
        .enumerate()
        .map(|(index, name)| format!("M 100644 :{} {name}\n", index + 1))
        .collect::<String>();
    let stream = format!("{blobs}{commit_header}{entries}");
    git_input(repo, &["fast-import", "--quiet"], stream.as_bytes())?;
    let commit_oid = git(repo, &["rev-parse", "HEAD"])?;
    let binding = RepositoryBinding {
        project_id: "project-1".to_string(),
        tree_oid: git(repo, &["rev-parse", "HEAD^{tree}"])?,
        commit_oid,
    };
    let paths = names.iter().map(String::as_str).collect::<Vec<_>>();
    let blobs = super::provenance::read_bound_blobs(repo, &binding, &paths);
    assert_eq!(blobs.len(), FILES);
    for (name, blob) in names.iter().zip(&blobs) {
        let read = blob
            .as_ref()
            .map(Vec::as_slice)
            .map_err(ToString::to_string);
        assert_eq!(read, Ok(name.as_bytes()));
    }
    Ok(())
}

#[test]
fn bound_index_offsets_refuse_a_different_blob() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let mut facts = FakeFacts::for_source(&binding);
    let changed = SOURCE.replace("use std::fmt", "use std::io;");
    let changed_hash = gobby_core::indexing::content_hash(changed.as_bytes());
    facts.files[0].content_hash = changed_hash.clone();
    for symbol in &mut facts.symbols {
        symbol.file_content_hash = changed_hash.clone();
    }
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?;
    let operations = [
        EvidenceOperation::Read {
            read: ReadSelector::Symbol {
                path: "src/lib.rs".into(),
                qualified_name: "crate::alpha".into(),
            },
        },
        EvidenceOperation::Search {
            search: search_selector(SearchLane::Symbol, "alpha"),
        },
        EvidenceOperation::Search {
            search: search_selector(SearchLane::Literal, "beta"),
        },
    ];
    for operation in operations {
        let error = library
            .query(request(&binding, operation))
            .expect_err("current offsets cannot label historical source");
        assert_eq!(error.code(), "stale_range");
        assert!(error.to_string().contains(&binding.commit_oid));
    }
    Ok(())
}

#[test]
fn bound_search_never_reports_complete_empty_for_a_removed_index_match() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let mut facts = FakeFacts::for_source(&binding);
    facts.indexed_source = SOURCE.replace("beta", "replacement");
    facts.files[0].content_hash =
        gobby_core::indexing::content_hash(facts.indexed_source.as_bytes());
    std::fs::write(temporary.path().join("src/lib.rs"), &facts.indexed_source)?;
    git(temporary.path(), &["add", "src/lib.rs"])?;
    let moved_head = commit(temporary.path(), "remove bound search match")?;
    assert_ne!(moved_head, binding.commit_oid);
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?;

    for lane in [SearchLane::Literal, SearchLane::Regex, SearchLane::Content] {
        let mut search = search_selector(lane, "beta");
        search.paths = vec!["src/lib.rs".to_string()];
        match library.query(request(&binding, EvidenceOperation::Search { search })) {
            Ok(response) => {
                assert_ne!(
                    response.completeness,
                    Completeness::CompleteEmpty,
                    "{lane:?}: the bound blob contains beta, although the live index does not"
                );
                if response.complete {
                    assert!(
                        !response.items.is_empty(),
                        "{lane:?}: complete bound search lost beta"
                    );
                    for item in response.items {
                        let EvidenceItem::Source(source) = item else {
                            panic!("{lane:?}: expected source evidence");
                        };
                        assert!(source.excerpt.contains("beta"));
                        assert_eq!(
                            source.content_hash,
                            gobby_core::indexing::content_hash(SOURCE.as_bytes())
                        );
                    }
                }
            }
            Err(error) => assert!(
                matches!(error.code(), "stale_range" | "fact_mismatch"),
                "{lane:?}: unexpected error: {error}"
            ),
        }
    }
    Ok(())
}

#[test]
fn bound_search_with_matching_index_remains_complete() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let facts = FakeFacts::for_source(&binding);
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?;
    for lane in [SearchLane::Literal, SearchLane::Regex, SearchLane::Content] {
        let mut search = search_selector(lane, "beta");
        search.paths = vec!["src/lib.rs".to_string()];
        let response = library.query(request(&binding, EvidenceOperation::Search { search }))?;
        assert!(response.complete, "{lane:?}");
        assert_eq!(response.completeness, Completeness::Complete, "{lane:?}");
        assert_eq!(response.items.len(), 2, "{lane:?}");
    }
    Ok(())
}

#[test]
fn bound_search_reports_incomplete_for_bound_files_missing_from_the_live_index()
-> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let mut facts = FakeFacts::for_source(&binding);
    facts.files.clear();
    facts.indexed_source = String::new();
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?;
    for paths in [vec!["src/lib.rs".to_string()], vec!["src".to_string()]] {
        for lane in [SearchLane::Literal, SearchLane::Regex, SearchLane::Content] {
            let mut search = search_selector(lane, "beta");
            search.paths = paths.clone();
            let response =
                library.query(request(&binding, EvidenceOperation::Search { search }))?;
            assert_ne!(
                response.completeness,
                Completeness::CompleteEmpty,
                "{paths:?} {lane:?}"
            );
            assert!(!response.complete, "{paths:?} {lane:?}");
        }
    }
    Ok(())
}

#[test]
fn bound_search_skips_live_only_file_hits_for_text_lanes() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let mut facts = FakeFacts::for_source(&binding);
    let added = "fn added() {}\n// beta\n";
    facts.files.push(FileFact {
        id: FileId::new("src/added.rs"),
        path: "src/added.rs".to_string(),
        language: "rust".to_string(),
        symbol_count: 0,
        content_hash: gobby_core::indexing::content_hash(added.as_bytes()),
    });
    facts
        .live_only_sources
        .push(("src/added.rs".to_string(), added.to_string()));
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?;
    for paths in [Vec::new(), vec!["src".to_string()]] {
        for lane in [SearchLane::Literal, SearchLane::Regex, SearchLane::Content] {
            let mut search = search_selector(lane, "beta");
            search.paths = paths.clone();
            let response =
                library.query(request(&binding, EvidenceOperation::Search { search }))?;
            assert_eq!(
                response.completeness,
                Completeness::Complete,
                "{paths:?} {lane:?}"
            );
            assert_eq!(response.items.len(), 2, "{paths:?} {lane:?}");
        }
    }
    Ok(())
}

#[test]
fn bound_search_skips_live_only_symbols_for_symbol_lanes() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let mut facts = FakeFacts::for_source(&binding);
    let added = "fn added() {}\n// beta\n";
    facts.files.push(FileFact {
        id: FileId::new("src/added.rs"),
        path: "src/added.rs".to_string(),
        language: "rust".to_string(),
        symbol_count: 1,
        content_hash: gobby_core::indexing::content_hash(added.as_bytes()),
    });
    let mut beta = facts
        .symbols
        .iter()
        .find(|symbol| symbol.name == "beta")
        .cloned()
        .expect("beta symbol");
    beta.id = "beta-added".to_string();
    beta.file = FileId::new("src/added.rs");
    beta.file_path = "src/added.rs".to_string();
    beta.file_content_hash = gobby_core::indexing::content_hash(added.as_bytes());
    facts.symbols.push(beta);
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?;
    for lane in [SearchLane::Symbol, SearchLane::LexicalSymbol] {
        let search = search_selector(lane, "beta");
        let response = library.query(request(&binding, EvidenceOperation::Search { search }))?;
        assert_eq!(response.completeness, Completeness::Complete, "{lane:?}");
        assert_eq!(response.items.len(), 1, "{lane:?}");
    }
    Ok(())
}

#[test]
fn bound_search_ignores_index_files_absent_from_the_bound_commit() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let mut facts = FakeFacts::for_source(&binding);
    facts.files.push(FileFact {
        id: FileId::new("src/added.rs"),
        path: "src/added.rs".to_string(),
        language: "rust".to_string(),
        symbol_count: 0,
        content_hash: gobby_core::indexing::content_hash(b"fn added() {}\n"),
    });
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?;
    for paths in [Vec::new(), vec!["src".to_string()]] {
        for lane in [SearchLane::Literal, SearchLane::Regex, SearchLane::Content] {
            let mut search = search_selector(lane, "beta");
            search.paths = paths.clone();
            let response =
                library.query(request(&binding, EvidenceOperation::Search { search }))?;
            assert_eq!(
                response.completeness,
                Completeness::Complete,
                "{paths:?} {lane:?}"
            );
            assert_eq!(response.items.len(), 2, "{paths:?} {lane:?}");
        }
    }
    Ok(())
}

fn bound_search_after_path_removal(rename: bool) -> anyhow::Result<Vec<(Completeness, bool)>> {
    let (temporary, binding) = source_repo()?;
    let mut facts = FakeFacts::for_source(&binding);
    if rename {
        git(temporary.path(), &["mv", "src/lib.rs", "src/renamed.rs"])?;
        facts.files[0].id = FileId::new("src/renamed.rs");
        facts.files[0].path = "src/renamed.rs".to_string();
        // FakeFacts search hits model the old path, which has no live content now.
        facts.indexed_source.clear();
    } else {
        git(temporary.path(), &["rm", "src/lib.rs"])?;
        facts.files.clear();
        facts.indexed_source.clear();
    }
    assert_ne!(
        commit(temporary.path(), "remove bound path")?,
        binding.commit_oid
    );
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?;
    let mut outcomes = Vec::new();
    for lane in [SearchLane::Literal, SearchLane::Regex, SearchLane::Content] {
        let mut search = search_selector(lane, "beta");
        search.paths = vec!["src/lib.rs".to_string()];
        let response = library.query(request(&binding, EvidenceOperation::Search { search }))?;
        outcomes.push((response.completeness, response.complete));
    }
    Ok(outcomes)
}

#[test]
fn bound_search_never_reports_complete_empty_after_path_deletion() -> anyhow::Result<()> {
    for (completeness, complete) in bound_search_after_path_removal(false)? {
        assert_ne!(completeness, Completeness::CompleteEmpty);
        assert!(!complete, "deleted bound path remains uncovered");
    }
    Ok(())
}

#[test]
fn bound_search_never_reports_complete_empty_after_path_rename() -> anyhow::Result<()> {
    for (completeness, complete) in bound_search_after_path_removal(true)? {
        assert_ne!(completeness, Completeness::CompleteEmpty);
        assert!(!complete, "renamed bound path remains uncovered");
    }
    Ok(())
}

#[test]
fn bound_search_warns_when_bound_path_is_not_indexed() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let mut facts = FakeFacts::for_source(&binding);
    facts.files.clear();
    facts.indexed_source.clear();
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?;
    for lane in [SearchLane::Literal, SearchLane::Regex, SearchLane::Content] {
        let mut search = search_selector(lane, "beta");
        search.paths = vec!["src/lib.rs".to_string()];
        let response = library.query(request(&binding, EvidenceOperation::Search { search }))?;
        assert!(
            response.warnings.iter().any(|warning| {
                warning.code == "bound_path_not_indexed"
                    && warning.path.as_deref() == Some("src/lib.rs")
            }),
            "{lane:?}: {:?}",
            response.warnings
        );
    }
    Ok(())
}

#[test]
fn bound_search_python_filter_excludes_unindexed_rust_paths() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let mut facts = FakeFacts::for_source(&binding);
    facts.files.clear();
    facts.indexed_source.clear();
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?;
    for lane in [SearchLane::Literal, SearchLane::Regex, SearchLane::Content] {
        let mut search = search_selector(lane, "beta");
        search.paths = vec!["src".to_string()];
        search.language = Some("python".to_string());
        let response = library.query(request(&binding, EvidenceOperation::Search { search }))?;
        assert!(response.complete, "{lane:?}");
        assert_eq!(
            response.completeness,
            Completeness::CompleteEmpty,
            "{lane:?}"
        );
        assert!(response.items.is_empty(), "{lane:?}");
        assert!(
            !response
                .warnings
                .iter()
                .any(|warning| warning.code == "bound_path_not_indexed")
        );
    }
    Ok(())
}

#[test]
fn source_mode_changes_the_request_fingerprint() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let facts = Arc::new(FakeFacts::for_source(&binding));
    let bound = EvidenceLibrary::new(temporary.path(), binding.clone(), facts.clone())?
        .query(request(&binding, range_read(1, 9)))?;
    let unbound = EvidenceLibrary::new(temporary.path(), binding.clone(), facts)?
        .with_working_tree()
        .query(request(&binding, range_read(1, 9)))?;
    assert_eq!(bound.items, unbound.items);
    assert_eq!(bound.warnings, unbound.warnings);
    assert_ne!(bound.request_fingerprint, unbound.request_fingerprint);
    Ok(())
}

#[test]
fn range_read_past_end_of_file_stops_at_last_line_with_warning() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let facts = FakeFacts::for_source(&binding);
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?;

    let response = library.query(request(&binding, range_read(8, 20)))?;
    assert_eq!(response.completeness, Completeness::Complete);
    let EvidenceItem::Source(source) = &response.items[0] else {
        panic!("source evidence")
    };
    assert_eq!((source.line_start, source.line_end), (8, 9));
    assert_eq!(source.excerpt, "fn beta() {}\nfn gamma() {}\n");
    assert_eq!(
        source.numbered_excerpt,
        "8| fn beta() {}\n9| fn gamma() {}\n"
    );
    assert_eq!(
        response.warnings,
        vec![EvidenceWarning {
            code: "range_clamped_to_end_of_file".into(),
            message: "requested lines 8..20; file ends at line 9".into(),
            path: Some("src/lib.rs".into()),
        }]
    );

    let error = library
        .query(request(&binding, range_read(10, 12)))
        .expect_err("a range starting past the file has nothing to clamp");
    assert_eq!(error.code(), "invalid_selector");
    assert!(
        error.to_string().contains("src/lib.rs has 9 line(s)"),
        "{error}"
    );
    Ok(())
}

#[test]
fn index_derived_ranges_past_end_of_file_stay_stale() -> anyhow::Result<()> {
    let (temporary, binding) = source_repo()?;
    let facts = FakeFacts::for_source(&binding);
    let library = EvidenceLibrary::new(temporary.path(), binding, Arc::new(facts))?;
    let error = read::source_for_lines(&library, "src/lib.rs", 8, 20, None)
        .expect_err("search and graph lines past the file mean stale facts");
    assert_eq!(error.code(), "stale_range");
    Ok(())
}

#[test]
fn numbered_excerpt_numbers_every_line_including_an_unterminated_last_line() {
    assert_eq!(
        read::numbered_excerpt("fn beta() {}\nfn gamma() {}", 8),
        "8| fn beta() {}\n9| fn gamma() {}"
    );
    assert_eq!(read::numbered_excerpt("\n\n", 1), "1| \n2| \n");
    assert_eq!(read::numbered_excerpt("", 1), "");
}

fn community_binding() -> RepositoryBinding {
    RepositoryBinding {
        project_id: "project-1".to_string(),
        commit_oid: "a".repeat(40),
        tree_oid: "b".repeat(40),
    }
}

/// A deterministic-labeled community of `size` members named `c{id}/m000.py` upward.
fn community(community_id: i32, label: &str, size: usize) -> CommunityFact {
    CommunityFact {
        community_id,
        label: label.to_string(),
        label_deterministic: format!("c{community_id}"),
        label_source: "deterministic".to_string(),
        label_confidence: None,
        label_stale: false,
        size,
        cohesion: 0.5,
        internal_edges: size,
        member_signature: format!("signature-{community_id}"),
        members: (0..size)
            .map(|index| format!("c{community_id}/m{index:03}.py"))
            .collect(),
        representatives: Vec::new(),
        boundary: Vec::new(),
    }
}

/// Every member of every community is an indexed file except `missing`.
fn community_library(
    binding: &RepositoryBinding,
    refreshed: bool,
    communities: Vec<CommunityFact>,
    missing: &[&str],
) -> anyhow::Result<(tempfile::TempDir, EvidenceLibrary)> {
    let temporary = tempfile::tempdir()?;
    let files = communities
        .iter()
        .flat_map(|community| community.members.iter())
        .filter(|path| !missing.contains(&path.as_str()))
        .map(|path| FileFact {
            id: FileId::new(path.clone()),
            path: path.clone(),
            language: "python".to_string(),
            symbol_count: 0,
            content_hash: format!("hash:{path}"),
        })
        .collect();
    let facts = FakeFacts {
        project_id: binding.project_id.clone(),
        indexed_source: SOURCE.to_string(),
        live_only_sources: Vec::new(),
        files,
        symbols: Vec::new(),
        edges: Vec::new(),
        communities: ProjectCommunities {
            refreshed,
            communities,
        },
    };
    let library = EvidenceLibrary::new(temporary.path(), binding.clone(), Arc::new(facts))?;
    Ok((temporary, library))
}

fn communities_request(
    binding: &RepositoryBinding,
    communities: CommunitiesSelector,
) -> EvidenceRequest {
    request(binding, EvidenceOperation::Communities { communities })
}

fn community_items(response: &EvidenceResponse) -> Vec<&CommunityEvidence> {
    response
        .items
        .iter()
        .map(|item| match item {
            EvidenceItem::Community(community) => community,
            other => panic!("community evidence, got {other:?}"),
        })
        .collect()
}

fn community_ids(response: &EvidenceResponse) -> Vec<i32> {
    community_items(response)
        .iter()
        .map(|community| community.community_id)
        .collect()
}

fn warning_codes(response: &EvidenceResponse) -> Vec<&str> {
    response
        .warnings
        .iter()
        .map(|warning| warning.code.as_str())
        .collect()
}

fn community_member(path: &str) -> CommunityMember {
    CommunityMember {
        path: path.to_string(),
        content_hash: format!("hash:{path}"),
    }
}

#[test]
fn communities_list_orders_by_size_then_id() -> anyhow::Result<()> {
    let binding = community_binding();
    let (_temporary, library) = community_library(
        &binding,
        true,
        vec![
            community(1, "nine", 9),
            community(10, "ten b", 10),
            community(2, "hundred", 100),
            community(9, "ten a", 10),
            community(3, "eleven", 11),
        ],
        &[],
    )?;

    let response = library.query(communities_request(
        &binding,
        CommunitiesSelector::default(),
    ))?;
    assert_eq!(community_ids(&response), vec![2, 3, 9, 10, 1]);
    assert_eq!(response.completeness, Completeness::Complete);
    assert!(
        community_items(&response)
            .iter()
            .all(|community| community.members.is_empty())
    );
    assert!(
        response
            .items
            .iter()
            .all(|item| item.canonical_key().starts_with("3\0"))
    );

    let limited = library.query(communities_request(
        &binding,
        CommunitiesSelector {
            limit: Some(2),
            ..CommunitiesSelector::default()
        },
    ))?;
    assert_eq!(community_ids(&limited), vec![2, 3]);
    assert_eq!(limited.completeness, Completeness::TruncatedIndex);
    Ok(())
}

#[test]
fn communities_detail_bounds_members_and_flags_truncation() -> anyhow::Result<()> {
    let binding = community_binding();
    let mut selected = community(7, "Parsing", 6);
    selected.members = [
        "pkg/e.py",
        "pkg/d.py",
        "pkg/c.py",
        "pkg/b.py",
        "pkg/a.py",
        "pkg/gone.py",
    ]
    .map(String::from)
    .to_vec();
    selected.representatives = vec!["pkg/c.py".to_string(), "pkg/a.py".to_string()];
    selected.boundary = vec![(8, 3), (99, 1)];
    let (_temporary, library) = community_library(
        &binding,
        true,
        vec![selected, community(8, "Rendering", 2)],
        &["pkg/gone.py"],
    )?;

    let response = library.query(communities_request(
        &binding,
        CommunitiesSelector {
            community_id: Some(7),
            max_members: Some(3),
            ..CommunitiesSelector::default()
        },
    ))?;
    let items = community_items(&response);
    assert_eq!(items.len(), 1);
    assert_eq!(response.completeness, Completeness::Complete);
    assert_eq!(items[0].size, 6);
    assert_eq!(
        items[0].members,
        vec![
            community_member("pkg/c.py"),
            community_member("pkg/a.py"),
            community_member("pkg/b.py"),
        ]
    );
    assert!(items[0].members_truncated);
    assert_eq!(
        items[0].boundary,
        vec![
            CommunityBoundary {
                other_community_id: 8,
                label: "Rendering".to_string(),
                import_count: 3,
            },
            CommunityBoundary {
                other_community_id: 99,
                label: String::new(),
                import_count: 1,
            },
        ]
    );
    assert_eq!(
        response
            .warnings
            .iter()
            .map(|warning| (warning.code.as_str(), warning.path.as_deref()))
            .collect::<Vec<_>>(),
        vec![("community_member_not_in_snapshot", None)]
    );

    let by_path = library.query(communities_request(
        &binding,
        CommunitiesSelector {
            path: Some("pkg/d.py".to_string()),
            max_members: Some(5),
            ..CommunitiesSelector::default()
        },
    ))?;
    let items = community_items(&by_path);
    assert_eq!(community_ids(&by_path), vec![7]);
    assert_eq!(items[0].members.len(), 5);
    assert!(!items[0].members_truncated);
    Ok(())
}

#[test]
fn communities_detail_reports_snapshot_misses_in_one_warning() -> anyhow::Result<()> {
    let binding = community_binding();
    let selected = community(9, "Large", 40);
    let missing = selected.members[..35]
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let (_temporary, library) =
        community_library(&binding, true, vec![selected.clone()], &missing)?;

    let response = library.query(communities_request(
        &binding,
        CommunitiesSelector {
            community_id: Some(9),
            max_members: Some(2),
            ..CommunitiesSelector::default()
        },
    ))?;
    let items = community_items(&response);
    assert_eq!(
        items[0].members,
        vec![
            community_member("c9/m035.py"),
            community_member("c9/m036.py")
        ]
    );
    assert!(items[0].members_truncated);
    assert_eq!(
        warning_codes(&response),
        vec!["community_member_not_in_snapshot"]
    );
    assert!(
        response.warnings[0]
            .message
            .ends_with(": 35 (first c9/m000.py)"),
        "{}",
        response.warnings[0].message
    );
    Ok(())
}

#[test]
fn communities_without_rows_is_complete_empty_with_hint() -> anyhow::Result<()> {
    let binding = community_binding();
    let (_temporary, library) = community_library(&binding, false, Vec::new(), &[])?;

    for selector in [
        CommunitiesSelector::default(),
        CommunitiesSelector {
            community_id: Some(1),
            ..CommunitiesSelector::default()
        },
    ] {
        let response = library.query(communities_request(&binding, selector))?;
        assert_eq!(response.completeness, Completeness::CompleteEmpty);
        assert!(response.items.is_empty());
        assert_eq!(
            response.warnings,
            vec![EvidenceWarning {
                code: "community_partition_missing".to_string(),
                message: crate::communities::MISSING_PARTITION_HINT.to_string(),
                path: None,
            }]
        );
    }
    Ok(())
}

#[test]
fn communities_refreshed_but_empty_is_complete_empty() -> anyhow::Result<()> {
    let binding = community_binding();
    let (_temporary, library) = community_library(&binding, true, Vec::new(), &[])?;

    for selector in [
        CommunitiesSelector::default(),
        CommunitiesSelector {
            label: Some("auth".to_string()),
            ..CommunitiesSelector::default()
        },
    ] {
        let response = library.query(communities_request(&binding, selector))?;
        assert_eq!(response.completeness, Completeness::CompleteEmpty);
        assert!(response.items.is_empty());
        assert!(response.warnings.is_empty());
    }
    Ok(())
}

#[test]
fn communities_ambiguous_label_returns_every_match_with_warning() -> anyhow::Result<()> {
    let binding = community_binding();
    let mut first = community(1, "Auth Flow", 3);
    first.label_deterministic = "src/auth".to_string();
    let mut second = community(2, "auth flow", 4);
    second.label_deterministic = "src/login".to_string();
    let mut storage = community(3, "Storage", 3);
    storage.label_deterministic = "src/storage".to_string();
    let mut tools = community(4, "Storage Tools", 3);
    tools.label_deterministic = "src/tools".to_string();
    let mut payments = community(5, "Payments", 2);
    payments.label_deterministic = "src/payments".to_string();
    payments.members = vec!["src/billing.py".to_string(), "src/ledger.py".to_string()];
    let (_temporary, library) = community_library(
        &binding,
        true,
        vec![first, second, storage, tools, payments],
        &[],
    )?;
    let by_label = |label: &str| {
        library.query(communities_request(
            &binding,
            CommunitiesSelector {
                label: Some(label.to_string()),
                ..CommunitiesSelector::default()
            },
        ))
    };

    let ambiguous = by_label("AUTH FLOW")?;
    assert_eq!(community_ids(&ambiguous), vec![2, 1]);
    assert_eq!(
        warning_codes(&ambiguous),
        vec!["community_selector_ambiguous"]
    );

    let exact = by_label("storage")?;
    assert_eq!(community_ids(&exact), vec![3]);
    assert!(exact.warnings.is_empty());

    let deterministic = by_label("src/tools")?;
    assert_eq!(community_ids(&deterministic), vec![4]);

    let substring = by_label("flow")?;
    assert_eq!(community_ids(&substring), vec![2, 1]);
    assert_eq!(
        warning_codes(&substring),
        vec!["community_selector_ambiguous"]
    );

    let member_only = by_label("billing")?;
    assert_eq!(member_only.completeness, Completeness::CompleteEmpty);
    assert!(member_only.items.is_empty());
    assert!(member_only.warnings.is_empty());
    Ok(())
}

#[test]
fn communities_below_min_size_is_complete_empty() -> anyhow::Result<()> {
    let binding = community_binding();
    let (_temporary, library) = community_library(
        &binding,
        true,
        vec![
            community(1, "pair", 2),
            community(2, "triple", 3),
            community(3, "single", 1),
        ],
        &[],
    )?;

    let above = library.query(communities_request(
        &binding,
        CommunitiesSelector {
            min_size: Some(4),
            ..CommunitiesSelector::default()
        },
    ))?;
    assert_eq!(above.completeness, Completeness::CompleteEmpty);
    assert!(above.items.is_empty());

    let singleton = library.query(communities_request(
        &binding,
        CommunitiesSelector {
            community_id: Some(3),
            ..CommunitiesSelector::default()
        },
    ))?;
    assert_eq!(singleton.completeness, Completeness::CompleteEmpty);
    assert!(singleton.items.is_empty());

    let listed = library.query(communities_request(
        &binding,
        CommunitiesSelector::default(),
    ))?;
    assert_eq!(community_ids(&listed), vec![2, 1]);
    Ok(())
}

#[test]
fn communities_evidence_id_survives_relabel() -> anyhow::Result<()> {
    let binding = community_binding();
    let evidence_id =
        |binding: &RepositoryBinding, fact: CommunityFact| -> anyhow::Result<String> {
            let (_temporary, library) = community_library(binding, true, vec![fact], &[])?;
            let response =
                library.query(communities_request(binding, CommunitiesSelector::default()))?;
            assert_eq!(response.items.len(), 1);
            Ok(response.items[0].evidence_id().to_string())
        };
    let original = community(4, "Before", 3);
    let mut relabeled = original.clone();
    relabeled.label = "After".to_string();
    relabeled.label_source = "model".to_string();
    relabeled.label_confidence = Some(0.9);
    let mut regrouped = original.clone();
    regrouped.member_signature = "signature-changed".to_string();
    let mut rebound = binding.clone();
    rebound.commit_oid = "c".repeat(40);

    let original_id = evidence_id(&binding, original.clone())?;
    assert!(original_id.starts_with("com:"), "{original_id}");
    assert_eq!(evidence_id(&binding, relabeled)?, original_id);
    assert_ne!(evidence_id(&binding, regrouped)?, original_id);
    assert_ne!(evidence_id(&rebound, original)?, original_id);
    Ok(())
}

#[test]
fn communities_selector_rejects_two_keys() -> anyhow::Result<()> {
    let binding = community_binding();
    let (_temporary, library) =
        community_library(&binding, true, vec![community(1, "Auth", 2)], &[])?;

    for selector in [
        CommunitiesSelector {
            community_id: Some(1),
            label: Some("Auth".to_string()),
            ..CommunitiesSelector::default()
        },
        CommunitiesSelector {
            community_id: Some(1),
            path: Some("c1/m000.py".to_string()),
            ..CommunitiesSelector::default()
        },
        CommunitiesSelector {
            label: Some("Auth".to_string()),
            path: Some("c1/m000.py".to_string()),
            ..CommunitiesSelector::default()
        },
    ] {
        let error = library
            .query(communities_request(&binding, selector.clone()))
            .expect_err(&format!("two selector keys must be rejected: {selector:?}"));
        assert_eq!(error.code(), "invalid_selector");
    }
    Ok(())
}

#[test]
fn communities_selector_rejects_invalid_bounds() -> anyhow::Result<()> {
    let binding = community_binding();
    let (_temporary, library) =
        community_library(&binding, true, vec![community(1, "Auth", 2)], &[])?;

    for (selector, code) in [
        (
            CommunitiesSelector {
                community_id: Some(1),
                max_members: Some(0),
                ..CommunitiesSelector::default()
            },
            "invalid_selector",
        ),
        (
            CommunitiesSelector {
                community_id: Some(1),
                max_members: Some(501),
                ..CommunitiesSelector::default()
            },
            "invalid_selector",
        ),
        (
            CommunitiesSelector {
                limit: Some(0),
                ..CommunitiesSelector::default()
            },
            "invalid_selector",
        ),
        (
            CommunitiesSelector {
                label: Some("  ".to_string()),
                ..CommunitiesSelector::default()
            },
            "invalid_selector",
        ),
        (
            CommunitiesSelector {
                path: Some("../outside.py".to_string()),
                ..CommunitiesSelector::default()
            },
            "unsafe_path",
        ),
    ] {
        let error = library
            .query(communities_request(&binding, selector.clone()))
            .expect_err(&format!("selector must be rejected: {selector:?}"));
        assert_eq!(error.code(), code, "{selector:?}");
    }
    let widest = library.query(communities_request(
        &binding,
        CommunitiesSelector {
            community_id: Some(1),
            max_members: Some(500),
            ..CommunitiesSelector::default()
        },
    ))?;
    assert_eq!(community_ids(&widest), vec![1]);
    Ok(())
}

/// Three cited files, each holding one public function named for its file.
const CITED_FILES: [(&str, &str); 3] = [
    ("src/one.rs", "pub fn shared_one() {}\n"),
    ("src/two.rs", "pub fn shared_two() {}\n"),
    ("src/three.rs", "pub fn shared_three() {}\n"),
];

/// Commits at a fixed date so commit OIDs and OID-derived output repeat across runs.
fn fixed_commit(repo: &Path, message: &str) -> anyhow::Result<String> {
    let output = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=Evidence Test",
            "-c",
            "user.email=evidence@example.invalid",
            "commit",
            "--quiet",
            "-m",
            message,
        ])
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "git commit: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    git(repo, &["rev-parse", "HEAD"])
}

fn cited_paths_repo() -> anyhow::Result<(tempfile::TempDir, RepositoryBinding)> {
    let temporary = tempfile::tempdir()?;
    let repo = temporary.path();
    initialize_repo(repo)?;
    std::fs::create_dir(repo.join("src"))?;
    for (path, body) in CITED_FILES {
        std::fs::write(repo.join(path), body)?;
        git(repo, &["add", path])?;
    }
    let commit_oid = fixed_commit(repo, "cited paths")?;
    let binding = RepositoryBinding {
        project_id: "project-1".to_string(),
        tree_oid: git(repo, &["rev-parse", "HEAD^{tree}"])?,
        commit_oid,
    };
    Ok((temporary, binding))
}

/// Indexed facts for `files`: one file per entry, each with one function on its first line.
fn cited_paths_facts(binding: &RepositoryBinding, files: &[(&str, &str)]) -> FakeFacts {
    let mut facts = FakeFacts::for_source(binding);
    facts.files = files
        .iter()
        .map(|&(path, body)| FileFact {
            id: FileId::new(path),
            path: path.to_string(),
            language: "rust".to_string(),
            symbol_count: 1,
            content_hash: gobby_core::indexing::content_hash(body.as_bytes()),
        })
        .collect();
    facts.symbols = files
        .iter()
        .map(|&(path, body)| {
            let stem = path.trim_start_matches("src/").trim_end_matches(".rs");
            let name = format!("shared_{stem}");
            let byte_end = body.trim_end_matches('\n').len();
            SymbolFact {
                id: name.clone(),
                file: FileId::new(path),
                file_path: path.to_string(),
                qualified_name: format!("crate::{name}"),
                name,
                kind: "function".to_string(),
                language: "rust".to_string(),
                byte_start: 0,
                byte_end,
                line_start: 1,
                line_end: body.trim_end_matches('\n').lines().count(),
                signature: None,
                docstring: None,
                parent_symbol_id: None,
                file_content_hash: gobby_core::indexing::content_hash(body.as_bytes()),
                content_hash: gobby_core::indexing::content_hash(&body.as_bytes()[..byte_end]),
                summary: None,
            }
        })
        .collect();
    facts
}

/// Git calls of one evidence invocation, counted by the test-only provenance counter.
/// The response is echoed as one `output:` line so before and after runs can be diffed.
fn git_calls(
    library: &EvidenceLibrary,
    request: EvidenceRequest,
) -> anyhow::Result<(usize, usize)> {
    provenance::GIT_INVOCATIONS.with(|count| count.set(0));
    let response = library.query(request)?;
    let calls = provenance::GIT_INVOCATIONS.with(std::cell::Cell::get);
    eprintln!("output: {}", serde_json::to_string(&response)?);
    Ok((response.items.len(), calls))
}

/// Git calls for a one-symbol and a three-symbol search, each on a fresh library.
/// The exact symbol lane needs a full name, so the lexical lane matches "shared" to all three.
fn cited_path_git_calls(
    binding: &RepositoryBinding,
    open: impl Fn() -> anyhow::Result<EvidenceLibrary>,
) -> anyhow::Result<(usize, usize)> {
    let search = |query: &str| {
        request(
            binding,
            EvidenceOperation::Search {
                search: search_selector(SearchLane::LexicalSymbol, query),
            },
        )
    };
    let (one_items, one) = git_calls(&open()?, search("shared_one"))?;
    let (three_items, three) = git_calls(&open()?, search("shared"))?;
    anyhow::ensure!(
        (one_items, three_items) == (1, 3),
        "expected 1 and 3 cited symbols, found {one_items} and {three_items}"
    );
    Ok((one, three))
}

#[test]
fn bound_blob_reads_resolve_every_path_past_the_argv_budget() -> anyhow::Result<()> {
    // 60000 cited paths are about 1.7 MB of argv (27-byte paths plus a separator each), far
    // past the 64 KiB ls-tree budget (MAX_LS_TREE_PATH_BYTES). Each group of paths must
    // resolve on its own call.
    const MISSING: usize = 60_000;
    let temporary = tempfile::tempdir()?;
    let repo = temporary.path();
    initialize_repo(repo)?;
    std::fs::write(repo.join("present.txt"), "present bytes")?;
    git(repo, &["add", "present.txt"])?;
    let commit_oid = commit(repo, "one file")?;
    let binding = RepositoryBinding {
        project_id: "project-1".to_string(),
        tree_oid: git(repo, &["rev-parse", "HEAD^{tree}"])?,
        commit_oid,
    };
    let missing = (0..MISSING)
        .map(|index| format!("absent/cited-path-{index:06}.rs"))
        .collect::<Vec<_>>();
    let mut paths = missing.iter().map(String::as_str).collect::<Vec<_>>();
    paths.push("present.txt");
    let blobs = super::provenance::read_bound_blobs(repo, &binding, &paths);
    assert_eq!(blobs.len(), paths.len());
    let (present, absent) = blobs.split_last().expect("paths are not empty");
    let read = present
        .as_ref()
        .map(Vec::as_slice)
        .map_err(ToString::to_string);
    assert_eq!(read, Ok(&b"present bytes"[..]));
    for (path, blob) in missing.iter().zip(absent) {
        let detail = blob.as_ref().err().map(ToString::to_string);
        assert!(
            detail
                .as_deref()
                .is_some_and(|detail| detail.contains("path is absent from the bound commit")),
            "{path}: {detail:?}"
        );
    }
    Ok(())
}

#[test]
fn bound_blob_cache_holds_at_most_its_cap_of_paths() -> anyhow::Result<()> {
    use super::source::BOUND_BLOB_CACHE_CAP;
    let temporary = tempfile::tempdir()?;
    let repo = temporary.path();
    initialize_repo(repo)?;
    std::fs::write(repo.join("present.txt"), "present bytes")?;
    git(repo, &["add", "present.txt"])?;
    let commit_oid = commit(repo, "one file")?;
    let binding = RepositoryBinding {
        project_id: "project-1".to_string(),
        tree_oid: git(repo, &["rev-parse", "HEAD^{tree}"])?,
        commit_oid,
    };
    let paths = (0..=BOUND_BLOB_CACHE_CAP)
        .map(|index| format!("absent/cached-path-{index:06}.rs"))
        .collect::<Vec<_>>();
    let facts = Arc::new(FakeFacts::for_source(&binding));
    let library = EvidenceLibrary::new(repo, binding, facts)?;
    library.prefetch_bound_blobs(paths.iter().map(String::as_str));
    let cached = library
        .blob_cache
        .lock()
        .expect("bound blob cache lock")
        .len();
    assert!(
        cached <= BOUND_BLOB_CACHE_CAP,
        "cached {cached} blobs, cap is {BOUND_BLOB_CACHE_CAP}"
    );
    Ok(())
}

#[test]
fn evidence_git_calls_do_not_grow_with_cited_paths() -> anyhow::Result<()> {
    let (temporary, binding) = cited_paths_repo()?;
    let root = temporary.path();
    let bound = || -> anyhow::Result<EvidenceLibrary> {
        let facts = Arc::new(cited_paths_facts(&binding, &CITED_FILES));
        Ok(EvidenceLibrary::new(root, binding.clone(), facts)?)
    };
    let clean_tree = || -> anyhow::Result<EvidenceLibrary> { Ok(bound()?.with_working_tree()) };
    let explicit = cited_path_git_calls(&binding, bound)?;
    let clean = cited_path_git_calls(&binding, clean_tree)?;

    // Rewrite two cited files in the working tree and index the rewritten bytes.
    let dirty_files = [
        CITED_FILES[0],
        (
            "src/two.rs",
            "pub fn shared_two() {}\npub fn unstaged() {}\n",
        ),
        (
            "src/three.rs",
            "pub fn shared_three() {}\npub fn unstaged() {}\n",
        ),
    ];
    for (path, body) in &dirty_files[1..] {
        std::fs::write(root.join(path), body)?;
    }
    let dirty_tree = || -> anyhow::Result<EvidenceLibrary> {
        let facts = Arc::new(cited_paths_facts(&binding, &dirty_files));
        Ok(EvidenceLibrary::new(root, binding.clone(), facts)?.with_working_tree())
    };
    let dirty = cited_path_git_calls(&binding, dirty_tree)?;

    let rows = [
        ("explicit bound", explicit),
        ("clean working tree", clean),
        ("dirty working tree", dirty),
    ];
    for (label, (one, three)) in rows {
        eprintln!("{label}: git calls for one cited path = {one}, for three = {three}");
    }
    for (label, (one, three)) in rows {
        assert_eq!(one, three, "{label}: git calls grew with cited paths");
    }
    Ok(())
}
