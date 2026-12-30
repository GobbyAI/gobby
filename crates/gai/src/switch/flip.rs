use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use gobby_core::{
    config::QdrantConfig,
    embedding_generation::{
        CollectionNameResolver, CompletedSwitchRecord, SwitchJournal, SwitchPhase,
    },
    qdrant::{self, AliasAction},
};

use super::{
    coordinator::SwitchControl,
    runner::{NativeSwitchRunner, current_journal, message, named_collections, target_config},
};
use crate::config::EmbeddingBinding;

const GC_POLL: Duration = Duration::from_millis(100);
const GC_WAIT: Duration = Duration::from_secs(120);

impl NativeSwitchRunner {
    pub(super) async fn flip(
        &self,
        journal: &mut SwitchJournal,
        names: &CollectionNameResolver,
        binding: Option<&EmbeddingBinding>,
    ) -> Result<(), String> {
        let config = target_config(journal, binding)?;
        let expected = named_collections(names);
        if journal.physical_names.is_empty() {
            journal.physical_names = expected.clone();
            self.persist(journal).await?;
        }
        if journal.physical_names != expected {
            return Err("Embedding switch recorded unexpected flip targets".into());
        }
        self.replay(journal, names, &config, None).await?;
        if journal.old_physical_names.is_empty() {
            let aliases = self
                .qdrant(SwitchPhase::Flipping, |qdrant| {
                    qdrant::list_aliases(qdrant).map_err(message)
                })
                .await?;
            journal.old_physical_names = expected
                .keys()
                .map(|alias| (alias.clone(), aliases.get(alias).unwrap_or(alias).clone()))
                .collect();
            validate_names(journal, &expected)?;
            self.persist(journal).await?;
        }
        validate_names(journal, &expected)?;
        let original = journal.old_physical_names.clone();
        self.qdrant(SwitchPhase::Flipping, move |qdrant| {
            flip_aliases(qdrant, &expected, &original)
        })
        .await?;
        for kind in names.active_aliases.keys() {
            self.seam(*kind).promote(&config).await.map_err(message)?;
        }
        let revision = self.current(journal).await?.revision;
        self.writer()
            .complete_embedding_switch(revision, journal)
            .await
            .map_err(message)?;
        Ok(())
    }

    pub(super) async fn collect(
        &self,
        journal: &SwitchJournal,
        names: &CollectionNameResolver,
        control: &SwitchControl,
    ) -> Result<(), String> {
        let expected = named_collections(names);
        let mut snapshot = self.current(journal).await?;
        let mut current =
            current_journal(&snapshot)?.ok_or("Embedding switch cleanup has no journal")?;
        if !matches!(current.phase, SwitchPhase::Active | SwitchPhase::Gc) {
            return Err("Embedding switch is no longer ready for cleanup".into());
        }
        validate_names(&current, &expected)?;
        if current.phase == SwitchPhase::Active {
            current.phase = SwitchPhase::Gc;
            self.persist(&mut current).await?;
            snapshot = self.current(&current).await?;
        }
        let receipt = snapshot
            .rows
            .iter()
            .find(|row| row.key == "ai.embeddings.completed_switch");
        if receipt.is_none_or(|row| {
            serde_json::from_value::<CompletedSwitchRecord>(row.value.clone()).is_err()
        }) {
            let target_aliases = expected.clone();
            self.qdrant(SwitchPhase::Gc, move |qdrant| {
                validate_live_aliases(qdrant, &target_aliases).map(|_| ())
            })
            .await?;
            self.writer()
                .repair_completed_switch(snapshot.revision, &current)
                .await
                .map_err(message)?;
            snapshot = self.current(&current).await?;
        }
        let proof = snapshot
            .verified_completion()
            .map_err(message)?
            .ok_or("Embedding switch completion receipt is missing")?;
        validate_receipt(&current, &proof)?;

        let deadline = tokio::time::Instant::now() + GC_WAIT;
        while !self
            .state
            .can_collect(&proof.run_id, proof.committed_revision)
            .await
            .map_err(message)?
        {
            if control.is_abort_requested() || tokio::time::Instant::now() >= deadline {
                return Err(
                    "Embedding switch cleanup is waiting for serving acknowledgements".into(),
                );
            }
            tokio::time::sleep(GC_POLL).await;
        }
        let snapshot = self.current(&current).await?;
        if current_journal(&snapshot)?.as_ref() != Some(&current)
            || snapshot.verified_completion().map_err(message)?.as_ref() != Some(&proof)
        {
            return Err("Embedding switch cleanup proof changed while waiting".into());
        }
        let old = proof.old_physical_names;
        self.qdrant(SwitchPhase::Gc, move |qdrant| {
            collect_old(qdrant, &expected, &old)
        })
        .await?;
        self.writer()
            .compare_and_set_switch_journal(snapshot.revision, Some(&current.run_id), None)
            .await
            .map_err(message)?;
        Ok(())
    }

    pub(super) async fn discard(
        &self,
        journal: &SwitchJournal,
        names: &CollectionNameResolver,
    ) -> Result<(), String> {
        let snapshot = self.current(journal).await?;
        let active = current_journal(&snapshot)?.ok_or("Embedding switch abort has no journal")?;
        if active.phase != SwitchPhase::Aborted
            || (!active.physical_names.is_empty()
                && active.physical_names != named_collections(names))
        {
            return Err("Embedding switch recorded unexpected abort targets".into());
        }
        if !active.physical_names.is_empty() {
            self.qdrant(SwitchPhase::Aborted, move |qdrant| {
                let aliases = qdrant::list_aliases(qdrant).map_err(message)?;
                delete_unaliased(qdrant, &aliases, active.physical_names.into_values())
            })
            .await?;
        }
        for kind in names.active_aliases.keys() {
            self.seam(*kind).discard().await.map_err(message)?;
        }
        self.writer()
            .compare_and_set_switch_journal(snapshot.revision, Some(&journal.run_id), None)
            .await
            .map_err(message)?;
        Ok(())
    }
}

fn validate_names(
    journal: &SwitchJournal,
    expected: &BTreeMap<String, String>,
) -> Result<(), String> {
    if &journal.physical_names != expected
        || journal.old_physical_names.len() != expected.len()
        || expected.iter().any(|(alias, target)| {
            journal.old_physical_names.get(alias).is_none_or(|old| {
                old == target
                    || (old != alias
                        && !old.split_once('@').is_some_and(|(kind, generation)| {
                            kind == alias && !generation.is_empty()
                        }))
            })
        })
    {
        return Err("Embedding switch has invalid physical or retired collection names".into());
    }
    Ok(())
}

fn validate_receipt(journal: &SwitchJournal, proof: &CompletedSwitchRecord) -> Result<(), String> {
    let mut completed = journal.clone();
    completed.phase = SwitchPhase::Flipping;
    if &completed
        .completion_record(proof.committed_revision)
        .map_err(message)?
        != proof
    {
        return Err("Embedding switch receipt does not match the current journal".into());
    }
    Ok(())
}

pub(super) fn require_unaliased(
    aliases: &BTreeMap<String, String>,
    name: &str,
) -> Result<(), String> {
    if aliases.contains_key(name) || aliases.values().any(|target| target == name) {
        return Err(format!(
            "Refusing to delete or replace aliased collection {name}"
        ));
    }
    Ok(())
}

fn delete_unaliased(
    config: &QdrantConfig,
    aliases: &BTreeMap<String, String>,
    names: impl IntoIterator<Item = String>,
) -> Result<(), String> {
    let names: BTreeSet<_> = names.into_iter().collect();
    for name in &names {
        require_unaliased(aliases, name)?;
    }
    for name in names {
        qdrant::delete_collection(config, &name).map_err(message)?;
    }
    Ok(())
}

fn flip_aliases(
    config: &QdrantConfig,
    expected: &BTreeMap<String, String>,
    original: &BTreeMap<String, String>,
) -> Result<(), String> {
    let aliases = qdrant::list_aliases(config).map_err(message)?;
    let collections = qdrant::list_collections(config).map_err(message)?;
    let mut bare = Vec::new();
    let mut actions = Vec::new();
    for (alias, target) in expected {
        if !collections.contains(target) {
            return Err(format!(
                "Embedding switch target collection {target} does not exist"
            ));
        }
        match aliases.get(alias) {
            Some(current) if current == target => continue,
            Some(current) if current == &original[alias] => {
                actions.push(AliasAction::Delete { alias_name: alias })
            }
            Some(_) => {
                return Err(format!(
                    "Embedding switch alias {alias} changed unexpectedly"
                ));
            }
            None if collections.contains(alias) && original[alias] == *alias => {
                bare.push(alias.clone())
            }
            None if collections.contains(alias) => {
                return Err(format!(
                    "Embedding switch found an unexpected bare collection {alias}"
                ));
            }
            None => {}
        }
        actions.push(AliasAction::Create {
            alias_name: alias,
            collection_name: target,
        });
    }
    delete_unaliased(config, &aliases, bare)?;
    if !actions.is_empty() {
        qdrant::update_aliases(config, &actions).map_err(message)?;
    }
    Ok(())
}

fn validate_live_aliases(
    config: &QdrantConfig,
    expected: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    let aliases = qdrant::list_aliases(config).map_err(message)?;
    if expected
        .iter()
        .any(|(alias, target)| aliases.get(alias) != Some(target))
    {
        return Err("Embedding switch live aliases do not match the completed generation".into());
    }
    Ok(aliases)
}

fn collect_old(
    config: &QdrantConfig,
    expected: &BTreeMap<String, String>,
    old: &BTreeMap<String, String>,
) -> Result<(), String> {
    let aliases = validate_live_aliases(config, expected)?;
    let retired = |name: &str| {
        let kind = name.split_once('@').map_or(name, |(kind, _)| kind);
        CollectionNameResolver::retired_kinds().contains(&kind)
    };
    let old = old
        .iter()
        .filter(|(alias, name)| alias != name)
        .map(|(_, name)| name.clone());
    let remaining = qdrant::list_collections(config).map_err(message)?;
    let delete = old
        .chain(remaining.into_iter().filter(|name| retired(name)))
        .collect::<BTreeSet<_>>();
    let retired_aliases = aliases
        .keys()
        .filter(|alias| retired(alias))
        .collect::<Vec<_>>();
    let surviving_aliases = aliases
        .iter()
        .filter(|(alias, _)| !retired(alias))
        .map(|(alias, target)| (alias.clone(), target.clone()))
        .collect();
    for name in &delete {
        require_unaliased(&surviving_aliases, name)?;
    }
    if !retired_aliases.is_empty() {
        let actions = retired_aliases
            .into_iter()
            .map(|alias| AliasAction::Delete { alias_name: alias })
            .collect::<Vec<_>>();
        qdrant::update_aliases(config, &actions).map_err(message)?;
    }
    let aliases = validate_live_aliases(config, expected)?;
    delete_unaliased(config, &aliases, delete)
}
