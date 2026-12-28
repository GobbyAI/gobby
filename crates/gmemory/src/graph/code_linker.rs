use std::time::Duration;

use gobby_core::{
    config::QdrantConfig,
    falkor::GraphClient,
    qdrant::{SearchRequest, search_scores_with_timeout},
};
use serde_json::{Value, json};

use crate::store::Result;

use super::writer::{GraphScope, Vectors, query};

pub(super) fn find_links(
    qdrant: &QdrantConfig,
    collection: &str,
    min_score: f64,
    vectors: &Vectors,
) -> Vec<Value> {
    let mut links = Vec::new();
    for (entity, vector) in vectors {
        let request = SearchRequest {
            vector: vector.clone(),
            limit: 3,
            filter: None,
        };
        match search_scores_with_timeout(qdrant, collection, request, Duration::from_secs(10)) {
            Ok(matches) => links.extend(matches.into_iter().filter_map(|(symbol, score)| {
                (score.is_finite() && score >= min_score).then(|| json!([entity, symbol, score]))
            })),
            Err(_) => tracing::debug!("Code symbol collection unavailable during graph extraction"),
        }
    }
    links
}

pub(super) fn write_links(
    graph: &mut GraphClient,
    scope: GraphScope,
    links: &[Value],
) -> Result<()> {
    if !links.is_empty() {
        let mut params = scope.params();
        params["links"] = json!(links);
        query(
            graph,
            "UNWIND $links AS link
            WITH link[0] AS entity, link[1] AS symbol, link[2] AS score
            MATCH (e:_Entity {entity_key: entity}), (c:CodeSymbol {id: symbol, project: $project})
            WHERE e.project_id = $project AND e.is_global = false
            MERGE (e)-[r:RELATES_TO_CODE]->(c)
            SET r.score = score, r.updated_at = timestamp()",
            &params,
        )?;
    }
    Ok(())
}
