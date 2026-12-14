//! Bounded result cache with per-text coalescing and cancellation-safe fills.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::time::Instant;

use super::embed::EmbedError;
use super::embed_transport::EndpointId;

const TTL: Duration = Duration::from_secs(60);
const MAX_ENTRIES: usize = 2048;

type Vector = Arc<[f64]>;

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    // Python retains the first 16 hexadecimal digits of SHA-256.
    text: [u8; 8],
    model: String,
    endpoint: EndpointId,
}

impl Key {
    fn new(text: &str, model: &str, endpoint: &EndpointId) -> Self {
        let digest = Sha256::digest(text.as_bytes());
        let mut prefix = [0; 8];
        prefix.copy_from_slice(&digest[..8]);
        Self {
            text: prefix,
            model: model.into(),
            endpoint: endpoint.clone(),
        }
    }
}

struct Entry {
    vector: Vector,
    expires: Instant,
    order: u64,
}

#[derive(Clone)]
enum FillState {
    Pending,
    Ready(Result<Vector, EmbedError>),
    Abandoned,
}

type Fill = watch::Sender<FillState>;

#[derive(Default)]
struct Inner {
    entries: HashMap<Key, Entry>,
    inflight: HashMap<Key, Fill>,
    next_order: u64,
}

impl Inner {
    fn insert(&mut self, key: Key, vector: Vector, expires: Instant) {
        let order = self.next_order;
        self.next_order = self.next_order.wrapping_add(1);
        self.entries.insert(
            key,
            Entry {
                vector,
                expires,
                order,
            },
        );
    }

    fn evict(&mut self) {
        if self.entries.len() <= MAX_ENTRIES {
            return;
        }
        let excess = self.entries.len() - MAX_ENTRIES;
        let mut oldest: Vec<_> = self
            .entries
            .iter()
            .map(|(key, entry)| (entry.expires, entry.order, key.clone()))
            .collect();
        oldest.sort_unstable_by_key(|(expires, order, _)| (*expires, *order));
        for (_, _, key) in oldest.into_iter().take(excess) {
            self.entries.remove(&key);
        }
    }
}

#[derive(Default)]
pub(crate) struct EmbeddingCache {
    inner: Mutex<Inner>,
}

impl EmbeddingCache {
    /// The fresh stored vector of `text`, if any, of the expected dimension. It never joins an
    /// in-flight fill.
    pub(crate) fn cached(
        &self,
        text: &str,
        model: &str,
        endpoint: &EndpointId,
        dim: usize,
    ) -> Option<Vector> {
        let inner = self.inner.lock().expect("embedding cache lock");
        let entry = inner.entries.get(&Key::new(text, model, endpoint))?;
        (entry.expires > Instant::now() && entry.vector.len() == dim).then(|| entry.vector.clone())
    }

    /// Stores a vector fetched outside any fill. A fill in flight for the same key still
    /// publishes its own result when it completes.
    pub(crate) fn store(&self, text: &str, model: &str, endpoint: &EndpointId, vector: Vec<f64>) {
        let mut inner = self.inner.lock().expect("embedding cache lock");
        let expires = Instant::now() + TTL;
        inner.insert(Key::new(text, model, endpoint), vector.into(), expires);
        inner.evict();
    }
}

// The owner alone may publish these fills. Drop synchronously abandons them
// when the producer future is cancelled; surviving waiters retry their misses.
struct FillGuard<'a> {
    cache: &'a EmbeddingCache,
    fills: Vec<(Key, Fill)>,
}

impl FillGuard<'_> {
    fn complete(&mut self, result: Result<Vec<Vec<f64>>, EmbedError>) -> Result<(), EmbedError> {
        let mut inner = self.cache.inner.lock().expect("embedding cache lock");
        match result {
            Ok(vectors) => {
                let expires = Instant::now() + TTL;
                for ((key, fill), vector) in self.fills.drain(..).zip(vectors) {
                    let vector: Vector = vector.into();
                    if inner
                        .inflight
                        .get(&key)
                        .is_some_and(|current| current.same_channel(&fill))
                    {
                        inner.inflight.remove(&key);
                        inner.insert(key, vector.clone(), expires);
                    }
                    fill.send_replace(FillState::Ready(Ok(vector)));
                }
                inner.evict();
                Ok(())
            }
            Err(error) => {
                for (key, fill) in self.fills.drain(..) {
                    if inner
                        .inflight
                        .get(&key)
                        .is_some_and(|current| current.same_channel(&fill))
                    {
                        inner.inflight.remove(&key);
                    }
                    fill.send_replace(FillState::Ready(Err(error.clone())));
                }
                Err(error)
            }
        }
    }
}

impl Drop for FillGuard<'_> {
    fn drop(&mut self) {
        if self.fills.is_empty() {
            return;
        }
        let mut inner = self.cache.inner.lock().expect("embedding cache lock");
        for (key, fill) in self.fills.drain(..) {
            if inner
                .inflight
                .get(&key)
                .is_some_and(|current| current.same_channel(&fill))
            {
                inner.inflight.remove(&key);
            }
            fill.send_replace(FillState::Abandoned);
        }
    }
}

fn dimension_error(model: &str, expected: usize, actual: usize) -> EmbedError {
    EmbedError::Detail(format!(
        "Embedding dimension mismatch for model={model}: expected {expected}, got {actual}"
    ))
}

impl EmbeddingCache {
    pub(crate) async fn generate<F, Fut>(
        &self,
        texts: &[String],
        model: &str,
        endpoint: &EndpointId,
        dim: usize,
        mut fetch: F,
    ) -> Result<Vec<Vec<f64>>, EmbedError>
    where
        F: FnMut(Vec<String>) -> Fut,
        Fut: Future<Output = Result<Vec<Vec<f64>>, EmbedError>>,
    {
        'retry: loop {
            let mut guard = FillGuard {
                cache: self,
                fills: Vec::new(),
            };
            let mut ready = Vec::with_capacity(texts.len());
            let mut pending = Vec::new();
            let mut misses = Vec::new();
            {
                let mut inner = self.inner.lock().expect("embedding cache lock");
                let now = Instant::now();
                inner.entries.retain(|_, entry| entry.expires > now);
                for (index, text) in texts.iter().enumerate() {
                    let key = Key::new(text, model, endpoint);
                    if let Some(entry) = inner.entries.get(&key) {
                        if entry.vector.len() == dim {
                            ready.push(Some(entry.vector.clone()));
                            continue;
                        }
                        inner.entries.remove(&key);
                    }
                    let rx = if let Some(fill) = inner.inflight.get(&key) {
                        fill.subscribe()
                    } else {
                        let (fill, rx) = watch::channel(FillState::Pending);
                        inner.inflight.insert(key.clone(), fill.clone());
                        guard.fills.push((key.clone(), fill));
                        misses.push(text.clone());
                        rx
                    };
                    ready.push(None);
                    pending.push((index, key, rx));
                }
            }

            if !misses.is_empty() {
                let result = fetch(misses).await.and_then(|vectors| {
                    if vectors.len() != guard.fills.len() {
                        return Err(EmbedError::Detail(
                            "Embedding cache fill returned the wrong count".into(),
                        ));
                    }
                    if let Some(vector) = vectors.iter().find(|v| v.len() != dim) {
                        return Err(dimension_error(model, dim, vector.len()));
                    }
                    Ok(vectors)
                });
                guard.complete(result)?;
            }

            for (index, key, mut rx) in pending {
                loop {
                    let value = rx.borrow_and_update().clone();
                    match value {
                        FillState::Pending => {
                            if rx.changed().await.is_err() {
                                continue 'retry;
                            }
                        }
                        FillState::Abandoned => continue 'retry,
                        FillState::Ready(result) => {
                            let vector = result?;
                            if vector.len() != dim {
                                self.inner
                                    .lock()
                                    .expect("embedding cache lock")
                                    .entries
                                    .remove(&key);
                                return Err(dimension_error(model, dim, vector.len()));
                            }
                            ready[index] = Some(vector);
                            break;
                        }
                    }
                }
            }
            return ready
                .into_iter()
                .map(|value| {
                    value.map(|v| v.to_vec()).ok_or_else(|| {
                        EmbedError::Detail("Embedding cache fill left a missing result".into())
                    })
                })
                .collect();
        }
    }
}
