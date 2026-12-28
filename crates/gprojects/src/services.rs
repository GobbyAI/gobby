//! The Projects family's service state, built from the shared family context.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use gobby_ai::llm::TextGenerationService;
use gobby_core::admission::NodeAdmissionAuthority;
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::postgres_pool::Pool;
use gobby_core::project::{find_project_root, read_project_id};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::attachments::namespace::AttachmentNamespace;
use crate::files_owner::FilesOwner;

/// Handles the Projects family takes from the [`FamilyContext`].
pub struct ProjectServices {
    serve_pool: Option<Arc<Pool>>,
    home: PathBuf,
    node_admission: Option<Arc<dyn NodeAdmissionAuthority>>,
    hub_machine_id: Option<String>,
    files_owner: Option<Arc<dyn FilesOwner>>,
    working_project: Option<Uuid>,
    attachment_layout: AttachmentNamespace,
    context: FamilyContext,
}

impl ProjectServices {
    /// Builds the service state from the context's handles. It opens no connection: the
    /// pool is carried as the context holds it. The node-admission authority is the one
    /// the context carries, when the hub installed one. The hub's machine is read once from
    /// the home; a home without one, or an unconfigured empty home, leaves it unknown, so no
    /// node question is admitted. The working directory's project is read once too.
    pub fn from_context(ctx: &FamilyContext) -> Self {
        Self::from_context_with_attachment_layout(ctx, AttachmentNamespace::Legacy)
    }

    pub(crate) fn from_context_with_attachment_layout(
        ctx: &FamilyContext,
        attachment_layout: AttachmentNamespace,
    ) -> Self {
        let home = ctx.home();
        let hub_machine_id = if home.as_os_str().is_empty() {
            None
        } else {
            gobby_core::machine::read_machine_id_from_home(home).ok()
        };
        Self {
            serve_pool: ctx.serve_pool(),
            home: ctx.home().to_path_buf(),
            node_admission: ctx
                .extension::<Arc<dyn NodeAdmissionAuthority>>()
                .map(|authority| (*authority).clone()),
            hub_machine_id,
            files_owner: ctx
                .extension::<Arc<dyn FilesOwner>>()
                .map(|owner| (*owner).clone()),
            working_project: working_project(),
            attachment_layout,
            context: ctx.clone(),
        }
    }

    pub(crate) fn attachment_layout(&self) -> AttachmentNamespace {
        self.attachment_layout
    }

    /// The hub's node-admission authority, when the context carries one.
    pub fn node_admission(&self) -> Option<Arc<dyn NodeAdmissionAuthority>> {
        self.node_admission.clone()
    }

    /// The machine the hub runs on, when the home holds its machine id.
    pub fn hub_machine_id(&self) -> Option<&str> {
        self.hub_machine_id.as_deref()
    }

    /// The files owner a remote-mode daemon relays attachments to, when the context carries one.
    pub fn files_owner(&self) -> Option<Arc<dyn FilesOwner>> {
        self.files_owner.clone()
    }

    /// The project whose checkout the daemon was started in.
    pub fn working_project(&self) -> Option<Uuid> {
        self.working_project
    }

    /// The daemon's text-generation service, when the context carries one.
    pub fn text_generation(&self) -> Option<Arc<TextGenerationService>> {
        self.context.extension::<TextGenerationService>()
    }

    /// The configuration epoch now.
    pub fn config_epoch(&self) -> ConfigEpoch {
        self.context.config_epoch()
    }

    /// True when a serve pool is present.
    pub fn has_datastore(&self) -> bool {
        self.serve_pool.is_some()
    }

    /// The serve pool, when one is present.
    pub fn serve_pool(&self) -> Option<&Arc<Pool>> {
        self.serve_pool.as_ref()
    }

    /// The daemon's home directory.
    pub fn home(&self) -> &Path {
        &self.home
    }

    pub(crate) fn checkout_event(&self, event: &str, project: Uuid, checkout: &Value) {
        let message = json!({
            "type": "project_event", "event": event, "project_id": project.to_string(),
            "timestamp": Utc::now().to_rfc3339(), "checkout": checkout,
        });
        if self
            .context
            .publisher()
            .publish_frames(&message, vec![message.to_string()])
            .is_err()
        {
            tracing::warn!(event, project_id = %project, "Could not broadcast project event");
        }
    }
}

fn working_project() -> Option<Uuid> {
    let root = find_project_root(&std::env::current_dir().ok()?)?;
    Uuid::parse_str(&read_project_id(&root).ok()?).ok()
}
