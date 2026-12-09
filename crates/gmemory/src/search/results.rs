use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::{Candidates, Search, Vectors};
use crate::graph::{cosine, decay_at};

struct Scored {
    id: String,
    row: Value,
    similarity: Option<(f64, f64)>,
    fused: f64,
}

pub(super) fn materialize(
    mut records: HashMap<String, Value>,
    candidates: &Candidates,
    vectors: &Vectors,
    request: &Search<'_>,
    half_life: f64,
) -> Vec<Value> {
    let now = Utc::now();
    let mut ranked: Vec<_> = candidates
        .ids
        .iter()
        .filter_map(|id| {
            let row = records.remove(id)?;
            score(row, id, candidates, request.min_score, half_life, now)
        })
        .collect();
    let order = result_order(&ranked);
    let mut result: Vec<usize> = Vec::new();
    for index in order {
        let duplicate = vectors.get(&ranked[index].id).and_then(|vector| {
            result.iter().copied().find(|&better| {
                vectors
                    .get(&ranked[better].id)
                    .and_then(|other| cosine(vector, other))
                    .is_some_and(|similarity| similarity >= 0.92)
            })
        });
        if let Some(representative) = duplicate {
            let id = ranked[index].id.clone();
            let row = &mut ranked[representative].row;
            let duplicates = row["collapsed_duplicates"].as_array_mut();
            if let Some(duplicates) = duplicates {
                duplicates.push(json!(id));
            } else {
                row["collapsed_duplicates"] = json!([id]);
            }
        } else {
            result.push(index);
        }
    }
    result
        .into_iter()
        .take(request.limit)
        .map(|index| std::mem::take(&mut ranked[index].row))
        .collect()
}

fn score(
    mut row: Value,
    id: &str,
    candidates: &Candidates,
    floor: f64,
    half_life: f64,
    now: DateTime<Utc>,
) -> Option<Scored> {
    let in_semantic = candidates.semantic.contains(id);
    let in_graph = candidates.graph.contains_key(id);
    let in_keyword = candidates.keyword.contains(id);
    let confidence = (!in_semantic)
        .then(|| candidates.graph.get(id).copied())
        .flatten();
    let raw = candidates.raw.get(id).copied();
    let synthetic = raw.is_none() && confidence.is_some();
    let undecayed = raw
        .map(|score| {
            if row["source_type"] == "user" {
                score * 1.2
            } else {
                score
            }
        })
        .or_else(|| confidence.map(|score| score * 0.9));
    if floor > 0.0
        && confidence.map_or_else(
            || undecayed.is_some_and(|score| score < floor),
            |score| score < 0.611,
        )
    {
        return None;
    }
    let similarity = undecayed.map(|undecayed| {
        let decay = recency_decay(&row, now, half_life);
        row["temporal_decay_factor"] = json!(decay);
        row["undecayed_similarity"] = json!(undecayed);
        row["similarity"] = json!(undecayed * decay);
        (undecayed, undecayed * decay)
    });
    if let Some(raw) = raw {
        row["raw_semantic_score"] = json!(raw);
    }
    if let Some(confidence) = confidence {
        row["graph_confidence"] = json!(confidence);
    }
    let sources = [
        (in_semantic, "semantic"),
        (in_graph, "graph"),
        (in_keyword, "keyword"),
    ];
    row["search_via"] = json!(
        sources
            .into_iter()
            .filter_map(|(included, name)| included.then_some(name))
            .collect::<Vec<_>>()
            .join("|")
    );
    let ranking_mode = if synthetic {
        "graph_synthetic"
    } else if candidates.rrf_applied {
        "rrf"
    } else if in_semantic {
        "semantic_only"
    } else {
        "nonsemantic_fallback"
    };
    row["ranking_mode"] = json!(ranking_mode);
    let fused = candidates.fused[id];
    row["ranking_score"] = json!(fused);
    Some(Scored {
        id: id.to_owned(),
        row,
        similarity,
        fused,
    })
}

fn recency_decay(record: &Value, now: DateTime<Utc>, half_life: f64) -> f64 {
    ["updated_at", "last_accessed_at"]
        .into_iter()
        .filter_map(|key| DateTime::parse_from_rfc3339(record[key].as_str()?).ok())
        .max()
        .map_or(1.0, |anchor| decay_at(anchor.to_utc(), now, half_life))
}

fn result_order(hits: &[Scored]) -> Vec<usize> {
    let (mut similarity, mut unscored): (Vec<_>, Vec<_>) =
        (0..hits.len()).partition(|index| hits[*index].similarity.is_some());
    let mut fused = similarity.clone();
    let similar = |left: usize, right: usize| {
        let left = hits[left].similarity.unwrap_or_default();
        let right = hits[right].similarity.unwrap_or_default();
        right
            .0
            .total_cmp(&left.0)
            .then_with(|| right.1.total_cmp(&left.1))
    };
    let by_fused = |left: usize, right: usize| hits[right].fused.total_cmp(&hits[left].fused);
    similarity.sort_by(|&left, &right| similar(left, right).then_with(|| by_fused(left, right)));
    fused.sort_by(|&left, &right| by_fused(left, right).then_with(|| similar(left, right)));
    unscored.sort_by(|&left, &right| by_fused(left, right));
    let mut seen = HashSet::new();
    similarity
        .into_iter()
        .zip(fused)
        .flat_map(|(left, right)| [left, right])
        .filter(|index| seen.insert(*index))
        .chain(unscored)
        .collect()
}

// Python HTTP Memory.to_dict omits these two MCP-only fields.
pub(super) fn http_rows(mut rows: Vec<Value>) -> Vec<Value> {
    for row in &mut rows {
        if let Some(fields) = row.as_object_mut() {
            fields.retain(|key, _| key != "graph_confidence" && key != "collapsed_duplicates");
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::GraphSearchResult;

    fn fixture() -> Vec<Value> {
        let candidates = Candidates::new(
            vec![("first".into(), 0.95), ("duplicate".into(), 0.93)],
            GraphSearchResult {
                scored: vec![("graph".into(), 0.8)],
                ..Default::default()
            },
            vec![],
            60.0,
        );
        let records = ["first", "duplicate", "graph"]
            .into_iter()
            .map(|id| (id.to_owned(), json!({"id":id,"source_type":"agent"})))
            .collect();
        let vectors = [
            ("first".into(), vec![1.0, 0.0]),
            ("duplicate".into(), vec![1.0, 0.0]),
            ("graph".into(), vec![0.0, 1.0]),
        ]
        .into_iter()
        .collect();
        materialize(
            records,
            &candidates,
            &vectors,
            &Search {
                query: "synthetic",
                embed_text: None,
                project_id: None,
                include_global: true,
                memory_type: None,
                limit: 2,
                min_score: 0.0,
                tags_all: &[],
                tags_any: &[],
                tags_none: &[],
            },
            30.0,
        )
    }

    #[test]
    fn synthetic_score_metadata_is_preserved() {
        let rows = fixture();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], "first");
        assert_eq!(rows[0]["collapsed_duplicates"], json!(["duplicate"]));
        assert_eq!(rows[1]["id"], "graph");
        assert_eq!(rows[1]["graph_confidence"], json!(0.8));
    }

    #[test]
    fn synthetic_http_projection_unchanged() {
        let rows = http_rows(fixture());
        let body = json!({"query":"synthetic","count":rows.len(),"results":rows});
        let graph_score = 0.8 * 0.9;
        let fused = 1.0 / 61.0;
        let expected = json!({
            "query":"synthetic", "count":2, "results":[
                {"id":"first","source_type":"agent","temporal_decay_factor":1.0,
                 "undecayed_similarity":0.95,"similarity":0.95,"raw_semantic_score":0.95,
                 "search_via":"semantic","ranking_mode":"rrf","ranking_score":fused},
                {"id":"graph","source_type":"agent","temporal_decay_factor":1.0,
                 "undecayed_similarity":graph_score,"similarity":graph_score,
                 "search_via":"graph","ranking_mode":"graph_synthetic","ranking_score":fused},
            ]
        });
        assert_eq!(
            serde_json::to_vec(&body).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
    }
}
