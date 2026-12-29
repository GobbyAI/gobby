//! Serve composition and write authority for the native embedding switch.

use std::sync::Arc;

use gobby_ai::{
    config::{AiConfigSnapshot, EmbeddingBinding},
    switch::{
        NativeSwitchRunner, SwitchRouteInputs,
        coordinator::{SwitchRun, SwitchRunInput, SwitchRunner},
    },
};
use gobby_core::{
    config::{FalkorConfig, QdrantConfig, resolve_falkordb_config, resolve_qdrant_config},
    embedding_generation::{
        CollectionNameResolver, ProjectionSourceKind, SwitchJournal, SwitchPhase,
    },
    family::{Extensions, FamilyContext},
    grant::deployment_token,
    postgres_pool::{FenceCapture, Pool},
    qdrant,
};
use gobby_memory::rebuild_seam::MemoryCollectionRebuild;
use gobby_runtime::{active_credentials::ActiveCredentials, config::ActiveState};
use serde_json::Value;

use super::{Error, production::active_config_values, tool_rebuild::ToolCollectionRebuild};
use crate::{
    mcp::{intercept::NativeTools, registry_hook::NativeToolsSlot},
    serve::ai::NativeSwitchHost,
};

const QDRANT_KEY: &str = "databases.qdrant.api_key";
const FALKOR_PASSWORD: &str = "databases.falkordb.password";
const GRAPH_NAME: &str = "databases.falkordb.graph_name";
const JOURNAL_KEY: &str = "ai.embeddings.switch_run";

pub(in crate::serve) fn install(context: &FamilyContext, extensions: &mut Extensions) {
    if let (Some(pool), Some(inputs)) = (
        context.serve_pool(),
        context.extension::<SwitchRouteInputs>(),
    ) {
        extensions.insert(inputs.coordinator(pool));
        return;
    }
    let (Some(pool), Some(host), Some(credentials), Some(catalog)) = (
        context.serve_pool(),
        context.extension::<NativeSwitchHost>(),
        context.extension::<ActiveCredentials>(),
        context
            .extension::<NativeToolsSlot>()
            .and_then(|slot| slot.get()),
    ) else {
        return;
    };
    let token = deployment_token(context.home());
    let inputs = SwitchRouteInputs {
        runner: Arc::new(ServeSwitchRunner {
            pool: Arc::clone(&pool),
            host: Arc::clone(&host),
            catalog,
            stores: Arc::new(StoreSource {
                credentials,
                host: Arc::clone(&host),
                token: token.clone(),
            }),
        }),
        host: Arc::clone(&host.host),
        secrets: Arc::clone(&host.secrets),
        deployment_token: token,
    };
    extensions.insert(inputs.coordinator(pool));
    extensions.insert(inputs);
}

struct ServeSwitchRunner {
    pool: Arc<Pool>,
    host: Arc<NativeSwitchHost>,
    catalog: Arc<NativeTools>,
    stores: Arc<StoreSource>,
}

impl SwitchRunner for ServeSwitchRunner {
    fn run(&self, input: SwitchRunInput) -> SwitchRun<'_> {
        Box::pin(async move {
            let runner = self
                .runner_for(&input)
                .await
                .map_err(|error| error.to_string())?;
            runner.run(input).await
        })
    }
}

impl ServeSwitchRunner {
    async fn runner_for(&self, input: &SwitchRunInput) -> Result<NativeSwitchRunner, Error> {
        let fence = FenceCapture::current_for(&self.pool).ok_or(Error::StaleRetarget)?;
        fence
            .write_fence_for(&self.pool)
            .map_err(|_| Error::StaleRetarget)?;
        let stores = self.stores.capture(input.binding.as_ref()).await?;
        let authority = Arc::new(RunAuthority {
            pool: Arc::clone(&self.pool),
            fence,
            names: CollectionNameResolver::for_run(&input.journal.run_id)?,
            initial: input.journal.clone(),
            binding: input.binding.clone(),
            stores: stores.clone(),
            source: Arc::clone(&self.stores),
        });
        authority.journal().await?;
        let memory_writes = SwitchPointWrites {
            authority: Arc::clone(&authority),
            kind: ProjectionSourceKind::Memory,
        };
        let tools_writes = SwitchPointWrites {
            authority: Arc::clone(&authority),
            kind: ProjectionSourceKind::Tool,
        };
        let dimension = input.journal.target_dim;
        let graph_authority = Arc::clone(&authority);
        let memory = MemoryCollectionRebuild::new(
            Arc::clone(&self.pool),
            stores.qdrant.clone(),
            stores.graph,
            dimension,
        )?
        .with_point_write_check(move || {
            let writes = memory_writes.clone();
            async move { writes.check().await }
        })
        .with_switch_write_check(move |phase| {
            let authority = Arc::clone(&graph_authority);
            async move { authority.check_phase(phase).await }
        });
        let tools = ToolCollectionRebuild::for_switch(
            Arc::clone(&self.pool),
            Arc::clone(&self.catalog),
            tools_writes,
            dimension,
        );
        Ok(NativeSwitchRunner::new(
            Arc::clone(&self.pool),
            Arc::clone(&self.host.secrets),
            Arc::clone(&self.host.host),
            stores.qdrant,
            Arc::new(memory),
            Arc::new(tools),
        )
        .with_store_write_check(move |phase| {
            let authority = Arc::clone(&authority);
            async move {
                authority
                    .check_phase(phase)
                    .await
                    .map_err(|error| error.to_string())
            }
        }))
    }
}

struct StoreSource {
    credentials: Arc<ActiveCredentials>,
    host: Arc<NativeSwitchHost>,
    token: String,
}

#[derive(Clone, PartialEq, Eq)]
struct SwitchStores {
    qdrant: QdrantConfig,
    graph: Option<(FalkorConfig, String)>,
}

impl StoreSource {
    async fn capture(&self, binding: Option<&EmbeddingBinding>) -> Result<SwitchStores, Error> {
        let (active, mut sealed) = self
            .credentials
            .capture(&[QDRANT_KEY, FALKOR_PASSWORD])
            .await
            .map_err(|_| Error::Unavailable)?;
        let stores = resolve_stores(&active, &mut sealed)?;
        if let Some(binding) = binding {
            let snapshot = AiConfigSnapshot::from_active(active, &self.token)
                .map_err(|_| Error::InvalidSnapshot)?;
            if snapshot
                .embedding_binding(self.host.secrets.as_ref())
                .await
                .map_err(|_| Error::Unavailable)?
                != *binding
            {
                return Err(Error::StaleRetarget);
            }
        }
        Ok(stores)
    }
}

fn resolve_stores(
    active: &ActiveState,
    sealed: &mut std::collections::BTreeMap<String, Option<String>>,
) -> Result<SwitchStores, Error> {
    let values = &active.document.active_values;
    let mut config = active_config_values(active.revision, values);
    let mut qdrant = resolve_qdrant_config(&mut config).ok_or(Error::Unavailable)?;
    let mut key = |name: &str| {
        let Some(value) = values.get(name).filter(|value| !value.is_null()) else {
            return Ok(None);
        };
        let value = value.as_str().ok_or(Error::InvalidSnapshot)?;
        if value.is_empty() {
            return Ok(None);
        }
        sealed
            .remove(name)
            .flatten()
            .filter(|key| !key.is_empty())
            .map(Some)
            .ok_or(Error::Unavailable)
    };
    qdrant.api_key = key(QDRANT_KEY)?;
    let graph = key(FALKOR_PASSWORD)?
        .map(|password| -> Result<_, Error> {
            let mut graph = resolve_falkordb_config(&mut config).ok_or(Error::Unavailable)?;
            graph.password = Some(password);
            let name = values
                .get(GRAPH_NAME)
                .and_then(Value::as_str)
                .unwrap_or("gobby_kg");
            Ok((graph, name.to_owned()))
        })
        .transpose()?;
    Ok(SwitchStores { qdrant, graph })
}

struct RunAuthority {
    pool: Arc<Pool>,
    fence: FenceCapture,
    names: CollectionNameResolver,
    initial: SwitchJournal,
    binding: Option<EmbeddingBinding>,
    stores: SwitchStores,
    source: Arc<StoreSource>,
}

impl RunAuthority {
    async fn journal(&self) -> Result<SwitchJournal, Error> {
        let mut client = self.pool.get().await.map_err(|_| Error::Unavailable)?;
        let tx = client.transaction().await.map_err(|_| Error::Unavailable)?;
        let row = self
            .fence
            .clone()
            .scope(async {
                self.pool
                    .check_external_authority(&tx)
                    .await
                    .map_err(|_| Error::StaleRetarget)?;
                tx.query_opt(
                    "SELECT value FROM config_store WHERE key = $1",
                    &[&JOURNAL_KEY],
                )
                .await
                .map_err(|_| Error::Unavailable)
            })
            .await?
            .ok_or(Error::StaleRetarget)?;
        let encoded: String = row.try_get(0).map_err(|_| Error::InvalidSnapshot)?;
        let journal: SwitchJournal =
            serde_json::from_str(&encoded).map_err(|_| Error::InvalidSnapshot)?;
        drop(tx);
        drop(client);
        let binding = match journal.phase {
            SwitchPhase::Staging | SwitchPhase::Building | SwitchPhase::Flipping => {
                self.binding.as_ref()
            }
            SwitchPhase::Active | SwitchPhase::Gc | SwitchPhase::Aborted => None,
        };
        if journal.run_id != self.initial.run_id
            || journal.target_dim != self.initial.target_dim
            || journal.target_model != self.initial.target_model
            || journal.target_api_base != self.initial.target_api_base
            || journal.target_query_prefix != self.initial.target_query_prefix
            || self.source.capture(binding).await? != self.stores
            || !self.fence.is_current_for(&self.pool)
        {
            return Err(Error::StaleRetarget);
        }
        journal.validate()?;
        Ok(journal)
    }

    fn require_names(&self, journal: &SwitchJournal) -> Result<(), Error> {
        if journal.physical_names.len() != self.names.active_aliases.len()
            || self.names.active_aliases.iter().any(|(kind, alias)| {
                journal.physical_names.get(alias) != self.names.physical_names.get(kind)
            })
        {
            return Err(Error::StaleRetarget);
        }
        Ok(())
    }

    async fn check_phase(&self, phase: SwitchPhase) -> Result<(), Error> {
        let journal = self.journal().await?;
        if journal.phase != phase {
            return Err(Error::StaleRetarget);
        }
        if phase != SwitchPhase::Aborted || !journal.physical_names.is_empty() {
            self.require_names(&journal)?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct SwitchPointWrites {
    authority: Arc<RunAuthority>,
    kind: ProjectionSourceKind,
}

impl SwitchPointWrites {
    pub(super) fn require_target(&self, collection: &str) -> Result<(), Error> {
        if self.authority.names.physical_names[&self.kind] != collection {
            return Err(Error::StaleRetarget);
        }
        Ok(())
    }

    async fn check(&self) -> Result<(), Error> {
        let qdrant = self.authority.stores.qdrant.clone();
        let aliases = tokio::task::spawn_blocking(move || qdrant::list_aliases(&qdrant))
            .await
            .map_err(|_| Error::Unavailable)?
            .map_err(|_| Error::Unavailable)?;
        let journal = self.authority.journal().await?;
        self.authority.require_names(&journal)?;
        let target = &self.authority.names.physical_names[&self.kind];
        let active_alias = &self.authority.names.active_aliases[&self.kind];
        if !matches!(journal.phase, SwitchPhase::Building | SwitchPhase::Flipping)
            || aliases.contains_key(target)
            || aliases.iter().any(|(alias, destination)| {
                destination == target
                    && (journal.phase != SwitchPhase::Flipping || alias != active_alias)
            })
        {
            return Err(Error::StaleRetarget);
        }
        Ok(())
    }

    pub(super) async fn write(
        &self,
        operation: impl FnOnce(&QdrantConfig) -> Result<(), Error> + Send + 'static,
    ) -> Result<(), Error> {
        self.check().await?;
        let qdrant = self.authority.stores.qdrant.clone();
        tokio::task::spawn_blocking(move || operation(&qdrant))
            .await
            .map_err(|_| Error::Unavailable)?
    }
}
