//! Hub reads behind skill routing and discovery: installed metadata and the exclusions of
//! a session's current definition. Dormant: an owner constructs it later.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use gobby_core::{domain_error::DomainError, postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::handlers::skill_interceptor::{
    InstalledSkill, SkillInterceptionError, SkillMetadataSource,
};
use gobby_ingress::seams::HandlerError;
use gobby_skills::mcp::DiscoveryExclusions;
use uuid::Uuid;

pub struct HubSkillMetadata {
    pool: Arc<Pool>,
}

impl HubSkillMetadata {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }
}

impl SkillMetadataSource for HubSkillMetadata {
    fn installed(
        &self,
        _project: Option<Uuid>,
        _require_complete: bool,
    ) -> BoxFut<'_, Result<Vec<InstalledSkill>, SkillInterceptionError>> {
        let _ = &self.pool;
        Box::pin(async { Ok(Vec::new()) })
    }

    fn exclusions(
        &self,
        _session: Uuid,
        _project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<String>, HandlerError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl DiscoveryExclusions for HubSkillMetadata {
    fn excluded_names(
        &self,
        _project: Option<Uuid>,
        _session: Uuid,
    ) -> Pin<Box<dyn Future<Output = Result<BTreeSet<String>, DomainError>> + Send + '_>> {
        Box::pin(async { Ok(BTreeSet::new()) })
    }
}
