use std::path::PathBuf;

use reqwest::StatusCode;
use serde_json::{Map, Value, json};

use crate::config::{CodeVectorSettings, QdrantConfig};
use crate::models::Symbol;
use gobby_core::degradation::ServiceState;
use gobby_core::qdrant::UpsertRequest;

use super::embedding::{EmbeddingBackend, EmbeddingSource, dimension_probe_text};
use super::qdrant::{
    VECTOR_DISTANCE_COSINE, collection_path, delete_vectors_for_filter_excluding_ids,
    qdrant_http_error,
};
use super::store::CodeSymbolVectorStore;
use super::types::{
    CodeSymbolVectorLifecycleAction, CodeSymbolVectorLifecycleOutput, CodeSymbolVectorPayload,
    VectorCollectionSchema, VectorLifecycleError,
};
use super::vector_text::vector_text_for_symbol_in;

const VECTOR_SYNC_BATCH_SIZE: usize = gobby_core::qdrant::DEFAULT_UPSERT_BATCH_SIZE;

/// What a rebuild did with one symbol, reported once its round is upserted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebuiltSymbol {
    /// Its vector is in the collection.
    Upserted,
    /// Its source no longer matches the index, so it has no vector.
    Skipped,
    /// The symbol cannot fit in one daemon request. Its prior vector is retained.
    Oversize { body_bytes: usize },
}

#[derive(Debug)]
pub struct CodeSymbolVectorLifecycle {
    store: CodeSymbolVectorStore,
    embedding: EmbeddingBackend,
    settings: CodeVectorSettings,
    /// Symbol paths resolve against this root when embedding source bodies.
    project_root: PathBuf,
    probed_vector_size: Option<usize>,
}

impl CodeSymbolVectorLifecycle {
    pub fn new(
        project_id: String,
        qdrant: QdrantConfig,
        embedding: impl Into<EmbeddingSource>,
        settings: CodeVectorSettings,
    ) -> Result<Self, VectorLifecycleError> {
        let store = CodeSymbolVectorStore::new(project_id, qdrant, settings.vector_dim)?;
        let embedding = EmbeddingBackend::new(embedding.into())?;
        Ok(Self {
            store,
            embedding,
            settings,
            project_root: PathBuf::new(),
            probed_vector_size: None,
        })
    }

    /// Resolve symbol file paths under `project_root` when embedding bodies.
    pub fn with_project_root(mut self, project_root: PathBuf) -> Self {
        self.project_root = project_root;
        self
    }

    pub fn ensure_collection(&mut self) -> Result<VectorCollectionSchema, VectorLifecycleError> {
        let expected = self.expected_schema()?;
        self.require_qdrant_boundary()?;
        match self.store.get_collection_schema()? {
            Some(found) => self.store.ensure_compatible_schema(expected, found),
            None => {
                self.create_collection(&expected)?;
                Ok(expected)
            }
        }
    }

    /// Whether the project's collection already exists in Qdrant.
    pub fn collection_exists(&mut self) -> Result<bool, VectorLifecycleError> {
        self.require_qdrant_boundary()?;
        Ok(self.store.get_collection_schema()?.is_some())
    }

    pub fn sync_file_symbols(
        &mut self,
        file_path: &str,
        symbols: &[Symbol],
    ) -> Result<CodeSymbolVectorLifecycleOutput, VectorLifecycleError> {
        self.sync_file_symbols_with_admission(file_path, symbols, || Ok(()))
    }

    pub(crate) fn sync_file_symbols_with_admission<E: From<VectorLifecycleError>>(
        &mut self,
        file_path: &str,
        symbols: &[Symbol],
        mut admit: impl FnMut() -> Result<(), E>,
    ) -> Result<CodeSymbolVectorLifecycleOutput, E> {
        let prepared = self.preflight_file_embedding(symbols)?;
        admit()?;
        let schema = self.ensure_collection()?;
        let points = self.points_for_symbols(symbols, prepared.as_deref(), schema.size)?;
        admit()?;
        let vectors_upserted = self.upsert_points(points)?;

        Ok(self.output(
            CodeSymbolVectorLifecycleAction::SyncFile,
            Some(file_path.to_string()),
            symbols.len(),
            vectors_upserted,
            0,
        ))
    }

    /// Deletes this project's vector points for `file_path` whose ids are not in `keep_ids`.
    pub fn prune_file_points(
        &self,
        file_path: &str,
        keep_ids: &[String],
    ) -> Result<usize, VectorLifecycleError> {
        self.require_qdrant_boundary()?;
        delete_vectors_for_filter_excluding_ids(
            &self.store.client,
            &self.store.qdrant,
            &self.store.collection,
            &self.store.project_id,
            Some(file_path),
            keep_ids,
        )
    }

    /// Rebuild vectors for `symbols`, calling `on_done` once per symbol, with
    /// its outcome, after its round is upserted.
    ///
    /// Each round embeds as many batches in parallel as the embedding backend
    /// allows (`ai.max_concurrency` on the daemon route) and
    /// upserts them before the next round, so an interrupted rebuild keeps
    /// the vectors it finished. A symbol whose file no longer matches the index is
    /// skipped and counted; the next index refresh re-syncs that file.
    pub fn rebuild_symbols(
        &mut self,
        symbols: &[Symbol],
        on_done: &mut dyn FnMut(&Symbol, RebuiltSymbol),
    ) -> Result<CodeSymbolVectorLifecycleOutput, VectorLifecycleError> {
        self.rebuild_symbols_with_admission(symbols, on_done, || Ok(()))
    }

    pub(crate) fn rebuild_symbols_with_admission<E: From<VectorLifecycleError>>(
        &mut self,
        symbols: &[Symbol],
        on_done: &mut dyn FnMut(&Symbol, RebuiltSymbol),
        mut admit: impl FnMut() -> Result<(), E>,
    ) -> Result<CodeSymbolVectorLifecycleOutput, E> {
        admit()?;
        let schema = self.ensure_collection()?;
        let mut vectors_upserted = 0;
        let mut skipped = 0;
        let mut oversize = Vec::new();
        let round_size = VECTOR_SYNC_BATCH_SIZE * self.embedding.max_concurrency().max(1);
        for round in symbols.chunks(round_size) {
            admit()?;
            let mut batches: Vec<(Vec<&Symbol>, Vec<String>)> = Vec::new();
            let mut round_skipped = Vec::new();
            for batch in round.chunks(VECTOR_SYNC_BATCH_SIZE) {
                let mut kept = Vec::with_capacity(batch.len());
                let mut texts = Vec::with_capacity(batch.len());
                for symbol in batch {
                    let Ok(text) = vector_text_for_symbol_in(&self.project_root, symbol) else {
                        skipped += 1;
                        round_skipped.push((symbol, RebuiltSymbol::Skipped));
                        continue;
                    };
                    if let Some(body_bytes) = self.embedding.oversize_body_len(&text) {
                        oversize.push(format!("{} ({body_bytes} bytes)", symbol.id));
                        round_skipped.push((symbol, RebuiltSymbol::Oversize { body_bytes }));
                        continue;
                    }
                    kept.push(symbol);
                    texts.push(text);
                }
                if !kept.is_empty() {
                    batches.push((kept, texts));
                }
            }
            let embedding = &self.embedding;
            let results = std::thread::scope(|scope| {
                let workers: Vec<_> = batches
                    .iter()
                    .map(|(_, texts)| scope.spawn(move || embedding.embed_text_batch(texts)))
                    .collect();
                workers
                    .into_iter()
                    .map(|worker| {
                        worker.join().unwrap_or_else(|_| {
                            Err(VectorLifecycleError::EmbeddingResponse(
                                "embedding worker panicked".to_string(),
                            ))
                        })
                    })
                    .collect::<Vec<_>>()
            });
            let mut points = Vec::with_capacity(round.len());
            for ((kept, _), vectors) in batches.iter().zip(results) {
                points.extend(points_from_vectors(kept, vectors?, schema.size)?);
            }
            admit()?;
            vectors_upserted += self.upsert_points(points)?;
            for (kept, _) in &batches {
                kept.iter()
                    .for_each(|symbol| on_done(symbol, RebuiltSymbol::Upserted));
            }
            for (symbol, outcome) in round_skipped {
                on_done(symbol, outcome);
            }
        }

        let mut output = self.output(
            CodeSymbolVectorLifecycleAction::Rebuild,
            None,
            symbols.len(),
            vectors_upserted,
            0,
        );
        if skipped > 0 {
            output.summary.push_str(&format!(
                ", {skipped} symbol(s) skipped because their source no longer matches the index"
            ));
        }
        if !oversize.is_empty() {
            output.summary.push_str(&format!(
                ", {} oversize symbol(s) skipped: {}",
                oversize.len(),
                oversize.join(", ")
            ));
        }
        Ok(output)
    }

    fn output(
        &self,
        action: CodeSymbolVectorLifecycleAction,
        file_path: Option<String>,
        symbols: usize,
        vectors_upserted: usize,
        delete_operations_issued: usize,
    ) -> CodeSymbolVectorLifecycleOutput {
        self.store.output(
            action,
            file_path,
            symbols,
            vectors_upserted,
            delete_operations_issued,
        )
    }

    fn expected_schema(&mut self) -> Result<VectorCollectionSchema, VectorLifecycleError> {
        let size = match self.settings.vector_dim {
            Some(size) => size,
            None => match self.probed_vector_size {
                Some(size) => size,
                None => {
                    let size = self.embedding.embed_text(dimension_probe_text())?.len();
                    self.probed_vector_size = Some(size);
                    size
                }
            },
        };

        Ok(VectorCollectionSchema {
            size,
            distance: VECTOR_DISTANCE_COSINE.to_string(),
        })
    }

    fn require_qdrant_boundary(&self) -> Result<(), VectorLifecycleError> {
        self.store.require_qdrant_boundary()
    }

    fn create_collection(
        &self,
        schema: &VectorCollectionSchema,
    ) -> Result<(), VectorLifecycleError> {
        let body = json!({
            "vectors": {
                "size": schema.size,
                "distance": schema.distance,
            },
        });
        let resp = self
            .store
            .qdrant_request(
                reqwest::Method::PUT,
                &collection_path(&self.store.collection),
            )?
            .json(&body)
            .send()
            .map_err(|err| VectorLifecycleError::QdrantOperation(err.to_string()))?;
        let status = resp.status();
        if status == StatusCode::CONFLICT {
            let conflict = qdrant_http_error("create collection", status, resp);
            // Another sync process may have created the collection after our GET.
            // Reuse it only after verifying the installed schema.
            return match self.store.get_collection_schema()? {
                Some(found) => self
                    .store
                    .ensure_compatible_schema(schema.clone(), found)
                    .map(|_| ()),
                None => Err(conflict),
            };
        }
        if !status.is_success() {
            return Err(qdrant_http_error("create collection", status, resp));
        }
        Ok(())
    }

    fn upsert_points(&self, mut points: Vec<UpsertRequest>) -> Result<usize, VectorLifecycleError> {
        if points.is_empty() {
            return Ok(0);
        }
        let write_id = uuid::Uuid::new_v4().to_string();
        for point in &mut points {
            point.payload.insert("write_id".into(), json!(write_id));
        }
        let requested = points.len();
        let (_result, state) =
            gobby_core::qdrant::with_qdrant(Some(&self.store.qdrant), None, |config| {
                gobby_core::qdrant::upsert_batched(config, &self.store.collection, points).map(Some)
            })
            .map_err(|err| VectorLifecycleError::QdrantOperation(err.to_string()))?;
        match state {
            ServiceState::Available => Ok(requested),
            ServiceState::NotConfigured => Err(VectorLifecycleError::MissingQdrantConfig),
            other => Err(VectorLifecycleError::QdrantOperation(format!(
                "unexpected Qdrant service state: {other:?}"
            ))),
        }
    }

    fn preflight_file_embedding(
        &self,
        symbols: &[Symbol],
    ) -> Result<Option<Vec<String>>, VectorLifecycleError> {
        if !self.embedding.uses_daemon_byte_budget() {
            return Ok(None);
        }

        // Preflight the whole file before the dimension probe or the first batch.
        let mut texts = Vec::with_capacity(symbols.len());
        for symbol in symbols {
            let text = self.text_for_sync(symbol)?;
            if let Some(bytes) = self.embedding.oversize_body_len(&text) {
                return Err(VectorLifecycleError::EmbeddingInput(format!(
                    "embedding request for symbol {} is {bytes} bytes and exceeds the daemon limit",
                    symbol.id
                )));
            }
            texts.push(text);
        }
        Ok(Some(texts))
    }

    fn points_for_symbols(
        &self,
        symbols: &[Symbol],
        prepared: Option<&[String]>,
        expected_vector_size: usize,
    ) -> Result<Vec<UpsertRequest>, VectorLifecycleError> {
        let mut points = Vec::with_capacity(symbols.len());
        for (index, batch) in symbols.chunks(VECTOR_SYNC_BATCH_SIZE).enumerate() {
            let direct_texts;
            let texts = if let Some(prepared) = prepared {
                let start = index * VECTOR_SYNC_BATCH_SIZE;
                &prepared[start..start + batch.len()]
            } else {
                direct_texts = batch
                    .iter()
                    .map(|symbol| self.text_for_sync(symbol))
                    .collect::<Result<Vec<_>, _>>()?;
                direct_texts.as_slice()
            };
            let vectors = self.embedding.embed_text_batch(texts)?;
            let batch: Vec<&Symbol> = batch.iter().collect();
            points.extend(points_from_vectors(&batch, vectors, expected_vector_size)?);
        }

        Ok(points)
    }

    fn text_for_sync(&self, symbol: &Symbol) -> Result<String, VectorLifecycleError> {
        vector_text_for_symbol_in(&self.project_root, symbol).map_err(|err| {
            match err.downcast::<VectorLifecycleError>() {
                Ok(typed) => typed,
                Err(err) => {
                    VectorLifecycleError::EmbeddingInput(format!("symbol {}: {err:#}", symbol.id))
                }
            }
        })
    }
}

fn payload_map(
    payload: CodeSymbolVectorPayload,
) -> Result<Map<String, Value>, VectorLifecycleError> {
    match serde_json::to_value(payload)
        .map_err(|err| VectorLifecycleError::QdrantOperation(err.to_string()))?
    {
        Value::Object(map) => Ok(map),
        _ => Err(VectorLifecycleError::QdrantOperation(
            "vector payload did not serialize to an object".to_string(),
        )),
    }
}

/// Pairs one embedding batch with its symbols, checking count and dimension.
fn points_from_vectors(
    symbols: &[&Symbol],
    vectors: Vec<Vec<f32>>,
    expected_vector_size: usize,
) -> Result<Vec<UpsertRequest>, VectorLifecycleError> {
    if vectors.len() != symbols.len() {
        return Err(VectorLifecycleError::EmbeddingResponse(format!(
            "embedding batch returned {} vector(s) for {} symbol(s)",
            vectors.len(),
            symbols.len()
        )));
    }
    symbols
        .iter()
        .zip(vectors)
        .map(|(symbol, vector)| {
            if vector.len() != expected_vector_size {
                return Err(VectorLifecycleError::EmbeddingResponse(format!(
                    "embedding for symbol {} returned {} dimension(s), expected {}",
                    symbol.id,
                    vector.len(),
                    expected_vector_size
                )));
            }
            Ok(UpsertRequest {
                id: symbol.id.clone(),
                vector,
                payload: payload_map(CodeSymbolVectorPayload::from_symbol(symbol))?,
            })
        })
        .collect()
}
