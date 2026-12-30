use std::collections::BTreeMap;

use gobby_core::{
    config::EmbeddingConfig,
    embedding_generation::{
        CollectionNameResolver, ProjectionChangeKind, SwitchJournal, SwitchPhase,
    },
    qdrant::{self, VectorCollectionSchema},
};

use super::{
    coordinator::SwitchControl,
    flip::require_unaliased,
    runner::{NativeSwitchRunner, message, named_collections},
};

const REPLAY_MAX_PASSES: usize = 20;

impl NativeSwitchRunner {
    pub(super) async fn build(
        &self,
        journal: &mut SwitchJournal,
        names: &CollectionNameResolver,
        config: &EmbeddingConfig,
        control: &SwitchControl,
    ) -> Result<(), String> {
        let expected = named_collections(names);
        if journal.physical_names.is_empty() {
            // Arm the durable writer targets before reading the replay baseline.
            journal.physical_names = expected;
            self.persist(journal).await?;
            journal.caught_up_watermark = self.state.watermark().await.map_err(message)?;
            self.persist(journal).await?;
        } else if journal.physical_names != expected {
            return Err("Embedding switch recorded unexpected staging names".into());
        }
        // A resumed fill reuses staged collections, so their older points
        // still need tombstones after the persisted watermark.

        for name in names.physical_names.values() {
            if control.is_abort_requested() {
                return Ok(());
            }
            let collection = name.clone();
            let size = journal.target_dim as usize;
            self.qdrant(SwitchPhase::Building, move |qdrant| {
                let aliases = qdrant::list_aliases(qdrant).map_err(message)?;
                require_unaliased(&aliases, &collection)?;
                let expected = VectorCollectionSchema {
                    size,
                    distance: "Cosine".into(),
                };
                if let Some(found) =
                    qdrant::collection_schema(qdrant, &collection).map_err(message)?
                    && (found.size != Some(size) || found.distance.as_deref() != Some("Cosine"))
                {
                    qdrant::delete_collection(qdrant, &collection).map_err(message)?;
                }
                qdrant::ensure_collection(qdrant, &collection, expected).map_err(message)?;
                Ok(())
            })
            .await?;
        }
        for (kind, name) in &names.physical_names {
            if control.is_abort_requested() {
                return Ok(());
            }
            self.seam(*kind)
                .rebuild(name, config)
                .await
                .map_err(message)?;
        }
        self.replay(journal, names, config, Some(control)).await
    }

    pub(super) async fn replay(
        &self,
        journal: &mut SwitchJournal,
        names: &CollectionNameResolver,
        config: &EmbeddingConfig,
        control: Option<&SwitchControl>,
    ) -> Result<(), String> {
        for _ in 0..REPLAY_MAX_PASSES {
            if control.is_some_and(SwitchControl::is_abort_requested) {
                return Ok(());
            }
            let bound = self.state.watermark().await.map_err(message)?;
            let changes = self
                .state
                .changes_after(journal.caught_up_watermark, Some(bound))
                .await
                .map_err(message)?;
            let Some(last) = changes.last() else {
                return Ok(());
            };
            let through = last.sequence;
            let mut latest = BTreeMap::new();
            for change in &changes {
                if let ProjectionChangeKind::Managed(kind) = change.source_kind {
                    latest.insert((kind, change.source_id.as_str()), change.sequence);
                }
            }
            let mut winners = latest.into_iter().collect::<Vec<_>>();
            winners.sort_unstable_by_key(|(_, sequence)| *sequence);
            for ((kind, source_id), _) in winners {
                if control.is_some_and(SwitchControl::is_abort_requested) {
                    return Ok(());
                }
                // The owning seam reads the authoritative source, including deletion.
                self.seam(kind)
                    .project_change(source_id, &names.physical_names[&kind], config)
                    .await
                    .map_err(message)?;
            }
            journal.caught_up_watermark = through;
            self.persist(journal).await?;
        }
        Err("Embedding switch replay did not converge after 20 passes".into())
    }
}
