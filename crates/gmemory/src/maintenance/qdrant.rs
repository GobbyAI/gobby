use std::{
    collections::{BTreeSet, HashSet},
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};

use gobby_core::{
    config::QdrantConfig,
    embedding_generation::{ProjectionSourceKind, ServingGeneration},
    postgres_pool::FenceCapture,
    project_fence::ProjectWriteFence,
    qdrant,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    dream::DreamStoredVectors,
    store::{MemoryStore, Result, StoreError},
    write::projection::write_vector_batch,
};

const COLLECTION: &str = "memories";
const TIMEOUT: Duration = Duration::from_secs(5);
const SCROLL_PAGE: usize = 500;
const FAILED: StoreError = StoreError::Projection("Vector reconciliation failed");

#[derive(Clone)]
pub(super) struct Vectors {
    config: QdrantConfig,
    generation: Arc<ServingGeneration>,
    collection: String,
    authority: FenceCapture,
}

impl Vectors {
    pub(super) fn capture(store: &MemoryStore) -> Result<Option<Self>> {
        let Some(config) = store.settings().qdrant() else {
            return Ok(None);
        };
        let generation =
            store
                .serving_slot()
                .and_then(|slot| slot.current())
                .ok_or(StoreError::Projection(
                    "Memory vector serving generation unavailable",
                ))?;
        generation.lease.assert_serving()?;
        let collection = generation
            .binding
            .collection(ProjectionSourceKind::Memory, COLLECTION)?
            .to_owned();
        Ok(Some(Self {
            config,
            generation,
            collection,
            authority: store.pool().effective_capture(),
        }))
    }

    /// Search the captured collection for dream evidence.
    pub(super) fn into_dream(self, timeout: Duration) -> DreamStoredVectors {
        DreamStoredVectors::new(self.config, self.collection, timeout)
    }

    pub(super) fn profile(&self) -> (&str, &str, u32, i64) {
        let binding = &self.generation.binding;
        (
            &self.collection,
            &binding.generation,
            binding.dim,
            binding.revision,
        )
    }

    pub(super) async fn ids(&self, project: Option<Uuid>) -> Result<BTreeSet<String>> {
        self.read(move |this| this.scroll(project)).await
    }

    pub(super) async fn collection_exists(&self) -> Result<bool> {
        self.read(|this| {
            qdrant::collection_schema(&this.config, &this.collection)
                .map(|schema| schema.is_some())
                .map_err(|_| FAILED)
        })
        .await
    }

    pub(super) async fn create_missing(
        &self,
        store: &MemoryStore,
        project: Option<Uuid>,
    ) -> Result<()> {
        self.write(
            store,
            project,
            self.write_batch(store, |this| {
                qdrant::create_collection(
                    &this.config,
                    &this.collection,
                    &qdrant::VectorCollectionSchema {
                        size: this.generation.binding.dim as usize,
                        distance: "Cosine".into(),
                    },
                )
                .map_err(|_| FAILED)
            }),
        )
        .await
    }

    pub(super) async fn delete_ids(
        &self,
        store: &MemoryStore,
        project: Option<Uuid>,
        ids: Vec<String>,
    ) -> Result<()> {
        self.write(store, project, async {
            for batch in ids.chunks(SCROLL_PAGE) {
                let batch = batch.to_vec();
                self.write_batch(store, move |this| {
                    let result = if let Some(project) = project {
                        let mut filter = project_filter(project);
                        filter["must"]
                            .as_array_mut()
                            .ok_or(FAILED)?
                            .push(json!({"has_id": batch}));
                        qdrant::delete_points_by_filter(&this.config, &this.collection, filter)
                    } else {
                        qdrant::delete_points(&this.config, &this.collection, &batch)
                    };
                    result.map_err(|_| FAILED)
                })
                .await?;
            }
            Ok(())
        })
        .await
    }

    pub(super) async fn clear(&self, store: &MemoryStore, project: Option<Uuid>) -> Result<()> {
        self.write(
            store,
            project,
            self.write_batch(store, move |this| {
                let result = if let Some(project) = project {
                    qdrant::delete_points_by_filter(
                        &this.config,
                        &this.collection,
                        project_filter(project),
                    )
                } else {
                    // Keep the serving collection and its generation identity available for readers.
                    qdrant::delete_points_by_filter(
                        &this.config,
                        &this.collection,
                        json!({"must": []}),
                    )
                };
                result.map_err(|_| FAILED)
            }),
        )
        .await
    }

    async fn read<T: Send + 'static>(
        &self,
        task: impl FnOnce(Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let vectors = self.clone();
        tokio::task::spawn_blocking(move || {
            vectors.generation.lease.assert_serving()?;
            task(vectors)
        })
        .await
        .map_err(|_| FAILED)?
    }

    async fn write(
        &self,
        store: &MemoryStore,
        project: Option<Uuid>,
        operation: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        let fence = ProjectWriteFence::new(store.shared_pool());
        match project {
            Some(project) => fence.writer(project, operation).await,
            None => fence.global_writer(operation).await,
        }
        .map_err(|_| FAILED)?
    }

    async fn write_batch(
        &self,
        store: &MemoryStore,
        task: impl FnOnce(Self) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let vectors = self.clone();
        write_vector_batch(
            store.pool(),
            &self.authority,
            None,
            Instant::now() + TIMEOUT,
            move || {
                vectors.generation.lease.assert_serving()?;
                task(vectors)
            },
        )
        .await
    }

    fn scroll(&self, project: Option<Uuid>) -> Result<BTreeSet<String>> {
        let mut url =
            reqwest::Url::parse(self.config.url.as_deref().ok_or(FAILED)?).map_err(|_| FAILED)?;
        url.path_segments_mut()
            .map_err(|_| FAILED)?
            .pop_if_empty()
            .extend(["collections", &self.collection, "points", "scroll"]);
        let client =
            gobby_core::loopback::dial_localhost_as_loopback(reqwest::blocking::Client::builder())
                .redirect(reqwest::redirect::Policy::none())
                .timeout(TIMEOUT)
                .build()
                .map_err(|_| FAILED)?;
        let mut seen_offsets = HashSet::new();
        let mut ids = BTreeSet::new();
        let mut payload =
            json!({"limit": SCROLL_PAGE, "with_payload": false, "with_vector": false});
        if let Some(project) = project {
            payload["filter"] = project_filter(project);
        }
        loop {
            self.generation.lease.assert_serving()?;
            let mut request = client.post(url.clone()).json(&payload);
            if let Some(key) = &self.config.api_key {
                request = request.header("api-key", key);
            }
            let response = request
                .send()
                .and_then(reqwest::blocking::Response::error_for_status)
                .and_then(|response| response.json::<Value>())
                .map_err(|_| FAILED)?;
            let result = response["result"].as_object().ok_or(FAILED)?;
            let points = result
                .get("points")
                .and_then(Value::as_array)
                .ok_or(FAILED)?;
            for point in points {
                let id = &point["id"];
                if let Some(id) = id.as_str() {
                    ids.insert(id.to_owned());
                } else {
                    ids.insert(id.as_u64().ok_or(FAILED)?.to_string());
                }
            }
            let next = result
                .get("next_page_offset")
                .filter(|value| !value.is_null());
            let Some(next) = next else {
                return Ok(ids);
            };
            if !seen_offsets.insert(next.clone()) {
                return Err(FAILED);
            }
            payload["offset"] = next.clone();
        }
    }
}

fn project_filter(project: Uuid) -> Value {
    json!({"must": [{"key": "project_id", "match": {"value": project.to_string()}}]})
}
