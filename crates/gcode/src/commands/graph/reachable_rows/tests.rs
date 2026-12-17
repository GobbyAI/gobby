use super::retain_reachable_rows;
use crate::models::{GraphResult, ProjectionProvenance};

fn row(id: &str, file_path: &str) -> GraphResult {
    GraphResult {
        id: id.to_string(),
        name: id.to_string(),
        file_path: file_path.to_string(),
        line: 1,
        confidence: ProjectionProvenance::Extracted,
        relation: Some("CALLS".to_string()),
        distance: None,
        metadata: None,
        node_kind: None,
    }
}

#[test]
fn graph_rows_keep_reachable_files_and_count_each_dropped_file_once() {
    let rows = vec![
        row("kept-1", "src/kept.rs"),
        row("gone-1", "src/gone.rs"),
        row("kept-2", "src/kept.rs"),
        row("gone-2", "src/gone.rs"),
    ];
    let mut offered = Vec::new();
    let mut dropped = 0;
    let kept = retain_reachable_rows(rows, |paths| {
        offered.clone_from(&paths);
        let (kept, gone): (Vec<String>, Vec<String>) =
            paths.into_iter().partition(|path| path == "src/kept.rs");
        dropped = gone.len();
        kept
    });

    let kept_ids: Vec<&str> = kept.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(kept_ids, ["kept-1", "kept-2"]);
    offered.sort();
    assert_eq!(offered, ["src/gone.rs", "src/kept.rs"]);
    assert_eq!(dropped, 1);
}
