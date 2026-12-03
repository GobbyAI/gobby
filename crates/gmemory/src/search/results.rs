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
        if duplicate.is_none() {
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
