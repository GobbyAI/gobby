//! The daemon handles memory reads, looked up under the keys serve registers them with.
//!
//! Serve stores each handle by the type it inserts: the shared generation service with
//! `insert_shared(Arc<TextGenerationService>)` and the serving slot with
//! `insert_shared(Arc<EmbeddingServingSlot>)`. A lookup under any other type finds nothing.

use std::sync::Arc;

use gobby_ai::llm::TextGenerationService;
use gobby_core::{embedding_generation::EmbeddingServingSlot, family::FamilyContext};

/// The daemon's one text-generation service, so every caller shares its breaker and cold gate.
pub fn text_generation(context: &FamilyContext) -> Option<Arc<TextGenerationService>> {
    context.extension::<TextGenerationService>()
}

/// The embedding serving slot the daemon fills before any family is admitted.
pub fn serving_slot(context: &FamilyContext) -> Option<Arc<EmbeddingServingSlot>> {
    context.extension::<EmbeddingServingSlot>()
}
