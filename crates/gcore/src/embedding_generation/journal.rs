use super::{
    CollectionNameResolver, CompletedSwitchRecord, EmbeddingGenerationError, SwitchJournal,
    SwitchPhase,
};

impl SwitchJournal {
    /// Validate the fields required to identify and serve a generation.
    pub fn validate(&self) -> Result<(), EmbeddingGenerationError> {
        if self.run_id.is_empty()
            || self.run_id == "unknown"
            || self.catalog_key.is_empty()
            || self.target_model.is_empty()
            || self.target_dim == 0
            || self.caught_up_watermark < 0
        {
            return Err(EmbeddingGenerationError::InvalidSwitchJournal);
        }
        Ok(())
    }

    /// Construct the proof to persist at the revision allocated by the config writer.
    pub fn completion_record(
        &self,
        committed_revision: i64,
    ) -> Result<CompletedSwitchRecord, EmbeddingGenerationError> {
        self.validate()?;
        if self.phase != SwitchPhase::Flipping || committed_revision <= 0 {
            return Err(EmbeddingGenerationError::InvalidCompletion);
        }
        let physical_names = if self.physical_names.is_empty() {
            CollectionNameResolver::for_run(&self.run_id)?
                .physical_names
                .into_iter()
                .map(|(kind, name)| (kind.collection_key().to_owned(), name))
                .collect()
        } else {
            self.physical_names.clone()
        };
        Ok(CompletedSwitchRecord {
            run_id: self.run_id.clone(),
            committed_revision,
            physical_names,
            old_physical_names: self.old_physical_names.clone(),
            caught_up_watermark: self.caught_up_watermark,
            catalog_key: self.catalog_key.clone(),
            target_dim: self.target_dim,
            target_model: self.target_model.clone(),
            target_query_prefix: self.target_query_prefix.clone(),
            target_api_base: self.target_api_base.clone(),
        })
    }
}
