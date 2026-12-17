use futures_util::future::BoxFuture;
use uuid::Uuid;

use super::DreamScope;

/// Ranked stored-vector matches for one candidate.
pub struct DreamVectorHits {
    pub candidate: Uuid,
    pub matches: Vec<(Uuid, f64)>,
}

/// Search vectors for candidate IDs whose embeddings are already stored.
pub trait DreamVectors: Sync {
    fn search<'a>(
        &'a self,
        candidates: &'a [Uuid],
        scope: DreamScope,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<DreamVectorHits>, String>>;
}
