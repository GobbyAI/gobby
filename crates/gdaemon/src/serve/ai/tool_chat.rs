//! Daemon-owned credentials and provider dispatch for native tool chat.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_ai::AiState;
use gobby_ai::llm::chat::{
    ChatCompletion, ChatRequest, ChatService, ManagedChatService, dispatch_native_chat,
};
use gobby_ai::llm::generation::GenerationError;
use gobby_ai::llm::tool_lease::ToolLeaseRuntime;
use gobby_core::admission::grant::RuntimeGrantCaller;
use gobby_core::ai::generation::ToolLoopLimits;
use gobby_core::capability_signing_key::read_capability_signing_key;
use gobby_core::grant::GrantDeployment;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

pub(super) struct HubChat {
    ai: Arc<AiState>,
    pool: Arc<Pool>,
    hub_url: String,
    machine: Uuid,
    home: PathBuf,
    deployment: String,
}

impl HubChat {
    pub(super) fn new(
        ai: Arc<AiState>,
        pool: &Arc<Pool>,
        home: &Path,
        hub_url: &str,
        machine: Uuid,
    ) -> Self {
        Self {
            ai,
            pool: Arc::clone(pool),
            hub_url: hub_url.to_owned(),
            machine,
            home: home.to_owned(),
            deployment: gobby_core::grant::deployment_token(home),
        }
    }
}

impl ChatService for HubChat {
    fn complete(
        &self,
        caller: RuntimeGrantCaller,
        request: ChatRequest,
    ) -> BoxFut<'_, Result<ChatCompletion, GenerationError>> {
        Box::pin(async move {
            let unavailable =
                || GenerationError::Failed("tool credential service unavailable".into());
            let fence = gobby_runtime::read_grant_fence(&self.pool, &self.deployment)
                .await
                .map_err(|_| unavailable())?
                .ok_or_else(unavailable)?;
            let home = self.home.clone();
            let key = tokio::task::spawn_blocking(move || read_capability_signing_key(&home))
                .await
                .map_err(|_| unavailable())?
                .map_err(|_| unavailable())?;
            let runtime = Arc::new(ToolLeaseRuntime {
                pool: self.pool.clone(),
                credentials: gobby_runtime::managed_credentials_for_home(
                    self.pool.clone(),
                    self.hub_url.clone(),
                    self.machine,
                    &self.home,
                ),
                machine_id: self.machine,
                deployment: GrantDeployment {
                    token: self.deployment.clone(),
                    fencing_epoch: fence.epoch,
                },
                signing_secret: fence.secret.into_bytes(),
                capability_key: key.as_bytes().to_vec(),
            });
            let ai = self.ai.clone();
            let service = ManagedChatService::new(
                runtime,
                self.home.join("bin"),
                ToolLoopLimits::default(),
                move |run| {
                    dispatch_native_chat(
                        ai.clone(),
                        run,
                        gobby_ai::llm::tool_chat::native::dispatch,
                    )
                },
            );
            service.complete(caller, request).await
        })
    }
}
