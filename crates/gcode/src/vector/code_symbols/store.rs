//! The project's code-symbol Qdrant collection, without an embedding source.
//!
//! Clearing or dropping vectors never embeds, so those operations run on this
//! store alone; [`super::CodeSymbolVectorLifecycle`] wraps it for the paths
//! that do embed.

use std::time::Duration;

use reqwest::StatusCode;

use crate::config::{CODE_SYMBOL_COLLECTION_PREFIX, Context, QdrantConfig};
use gobby_core::degradation::ServiceState;

use super::qdrant::{
    VECTOR_DISTANCE_COSINE, build_qdrant_client, collection_name, collection_path,
    delete_project_collection, delete_vectors_for_filter, parse_collection_schema,
    qdrant_http_error, qdrant_request_for_config,
};
use super::types::{
    CodeSymbolVectorLifecycleAction, CodeSymbolVectorLifecycleOutput,
    ExistingVectorCollectionSchema, VectorCollectionSchema, VectorLifecycleError,
};

const QDRANT_LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct CodeSymbolVectorStore {
    pub(super) project_id: String,
    pub(super) collection: String,
    pub(super) qdrant: QdrantConfig,
    /// Configured vector dimension; `None` leaves the size to the embedding probe.
    vector_dim: Option<usize>,
    pub(super) client: reqwest::blocking::Client,
}

/// The store for `ctx`'s project: needs Qdrant config, never an embedding source.
pub fn store_from_context(ctx: &Context) -> Result<CodeSymbolVectorStore, VectorLifecycleError> {
    let qdrant = ctx
        .qdrant
        .clone()
        .ok_or(VectorLifecycleError::MissingQdrantConfig)?;
    CodeSymbolVectorStore::new(ctx.project_id.clone(), qdrant, ctx.code_vectors.vector_dim)
}

impl CodeSymbolVectorStore {
    pub fn new(
        project_id: String,
        qdrant: QdrantConfig,
        vector_dim: Option<usize>,
    ) -> Result<Self, VectorLifecycleError> {
        Self::require_qdrant_boundary_config(&qdrant)?;
        let collection = collection_name(CODE_SYMBOL_COLLECTION_PREFIX, &project_id)?;
        let client = build_qdrant_client(QDRANT_LIFECYCLE_TIMEOUT)?;
        Ok(Self {
            project_id,
            collection,
            qdrant,
            vector_dim,
            client,
        })
    }

    /// Delete the project's points, keeping the collection.
    ///
    /// With a configured dimension, an existing collection must match it first.
    pub fn clear_project_vectors(
        &self,
    ) -> Result<CodeSymbolVectorLifecycleOutput, VectorLifecycleError> {
        self.require_qdrant_boundary()?;
        let deleted = match self.get_collection_schema()? {
            Some(found) => {
                if let Some(size) = self.vector_dim {
                    self.ensure_compatible_schema(
                        VectorCollectionSchema {
                            size,
                            distance: VECTOR_DISTANCE_COSINE.to_string(),
                        },
                        found,
                    )?;
                }
                self.delete_vectors(None)?
            }
            None => 0,
        };

        Ok(self.output(CodeSymbolVectorLifecycleAction::Clear, None, 0, 0, deleted))
    }

    /// Delete the project's whole Qdrant collection.
    ///
    /// For purging an indexed project: no schema probe, so a collection left by an
    /// older embedding dimension still goes away, and a missing collection is a
    /// no-op rather than an error.
    pub fn drop_project_collection(
        &self,
    ) -> Result<CodeSymbolVectorLifecycleOutput, VectorLifecycleError> {
        self.require_qdrant_boundary()?;
        let deleted = delete_project_collection(&self.qdrant, &self.project_id)?;
        Ok(self.output(CodeSymbolVectorLifecycleAction::Clear, None, 0, 0, deleted))
    }

    pub(super) fn output(
        &self,
        action: CodeSymbolVectorLifecycleAction,
        file_path: Option<String>,
        symbols: usize,
        vectors_upserted: usize,
        delete_operations_issued: usize,
    ) -> CodeSymbolVectorLifecycleOutput {
        CodeSymbolVectorLifecycleOutput {
            project_id: self.project_id.clone(),
            collection: self.collection.clone(),
            action,
            file_path,
            symbols,
            vectors_upserted,
            delete_operations_issued,
            summary: format!(
                "{vectors_upserted} vector(s) upserted, {delete_operations_issued} delete operation(s) issued"
            ),
        }
    }

    pub(super) fn require_qdrant_boundary(&self) -> Result<(), VectorLifecycleError> {
        Self::require_qdrant_boundary_config(&self.qdrant)
    }

    fn require_qdrant_boundary_config(qdrant: &QdrantConfig) -> Result<(), VectorLifecycleError> {
        let ((), state) = gobby_core::qdrant::with_qdrant(Some(qdrant), (), |_| Ok(()))
            .map_err(|err| VectorLifecycleError::QdrantOperation(err.to_string()))?;
        match state {
            ServiceState::Available => Ok(()),
            ServiceState::NotConfigured => Err(VectorLifecycleError::MissingQdrantConfig),
            other => Err(VectorLifecycleError::QdrantOperation(format!(
                "unexpected Qdrant service state: {other:?}"
            ))),
        }
    }

    pub(super) fn ensure_compatible_schema(
        &self,
        expected: VectorCollectionSchema,
        found: ExistingVectorCollectionSchema,
    ) -> Result<VectorCollectionSchema, VectorLifecycleError> {
        if found.size == Some(expected.size)
            && found.distance.as_deref() == Some(&expected.distance)
        {
            return Ok(VectorCollectionSchema {
                size: expected.size,
                distance: expected.distance,
            });
        }

        Err(VectorLifecycleError::DimensionMismatch {
            collection: self.collection.clone(),
            expected_size: expected.size,
            found_size: found.size,
            expected_distance: VECTOR_DISTANCE_COSINE,
            found_distance: found.distance,
        })
    }

    pub(super) fn get_collection_schema(
        &self,
    ) -> Result<Option<ExistingVectorCollectionSchema>, VectorLifecycleError> {
        let mut retries = 0;
        let resp = loop {
            let resp = self
                .qdrant_request(reqwest::Method::GET, &collection_path(&self.collection))?
                .send()
                .map_err(|err| VectorLifecycleError::QdrantOperation(err.to_string()))?;
            if !resp.status().is_server_error() || retries == 3 {
                break resp;
            }
            // Concurrent creation can expose a collection before its replica is readable.
            drop(resp);
            std::thread::sleep(Duration::from_millis(100 << retries));
            retries += 1;
        };
        let status = resp.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(qdrant_http_error("get collection", status, resp));
        }

        let data: serde_json::Value = resp
            .json()
            .map_err(|err| VectorLifecycleError::QdrantOperation(err.to_string()))?;
        Ok(parse_collection_schema(&data))
    }

    fn delete_vectors(&self, file_path: Option<&str>) -> Result<usize, VectorLifecycleError> {
        delete_vectors_for_filter(
            &self.client,
            &self.qdrant,
            &self.collection,
            &self.project_id,
            file_path,
        )
    }

    pub(super) fn qdrant_request(
        &self,
        method: reqwest::Method,
        path: &str,
    ) -> Result<reqwest::blocking::RequestBuilder, VectorLifecycleError> {
        qdrant_request_for_config(&self.client, &self.qdrant, method, path)
    }
}
