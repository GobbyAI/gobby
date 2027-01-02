//! Daemon services used by Memory, looked up by the types serve registers them with.
//!
//! Serve stores each handle by the type it inserts: the shared generation service with
//! `insert_shared(Arc<TextGenerationService>)` and the serving slot with
//! `insert_shared(Arc<EmbeddingServingSlot>)`. A lookup under any other type finds nothing.

use std::sync::Arc;

use gobby_ai::llm::TextGenerationService;
use gobby_core::{embedding_generation::EmbeddingServingSlot, family::FamilyContext};

/// The service of Memory's graph extraction. While Python serves the AI routes, the daemon's
/// general service starts no program; this one may start the installed Claude and Codex.
pub struct GraphGeneration(pub Arc<TextGenerationService>);

/// Without the handle extraction fails as unavailable; it never falls back to the general service.
pub fn graph_generation(context: &FamilyContext) -> Option<Arc<TextGenerationService>> {
    context
        .extension::<GraphGeneration>()
        .map(|generation| Arc::clone(&generation.0))
}

/// The restricted generation service used by the dream planner.
pub struct DreamGeneration(pub Arc<TextGenerationService>);

pub(crate) fn dream_generation(context: &FamilyContext) -> Option<Arc<TextGenerationService>> {
    context
        .extension::<DreamGeneration>()
        .map(|generation| Arc::clone(&generation.0))
}

/// The daemon's general text-generation service. Every service shares the limit on cold
/// starts; each has its own breaker.
pub fn text_generation(context: &FamilyContext) -> Option<Arc<TextGenerationService>> {
    context.extension::<TextGenerationService>()
}

/// The embedding serving slot the daemon fills before any family is admitted.
pub fn serving_slot(context: &FamilyContext) -> Option<Arc<EmbeddingServingSlot>> {
    context.extension::<EmbeddingServingSlot>()
}
