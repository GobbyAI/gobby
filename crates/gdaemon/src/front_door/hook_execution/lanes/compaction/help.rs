//! Help routing over the installed router skill. The router is identified only by its installed
//! folder, and its expansion routes only while its body equals the installed one.

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapters::help_routing::{HelpRouting, SkillExpansion};
use gobby_skills::registry::installed_bundled_body;

use super::super::HelpRoutingSource;

/// The router's installed folder, which is also its route and its `<name>`.
const ROUTER: &str = "gobby";

/// The source path bundled sync records for the installed router skill.
pub(in crate::front_door::hook_execution::lanes) fn router_source_path() -> String {
    format!("gobby/install/shared/skills/{ROUTER}/SKILL.md")
}

pub(super) struct InstalledHelp {
    pub(super) pool: Arc<Pool>,
}

impl HelpRoutingSource for InstalledHelp {
    fn load(&self) -> BoxFut<'_, Arc<dyn HelpRouting + Send + Sync>> {
        Box::pin(async {
            let path = router_source_path();
            let body = installed_bundled_body(&self.pool, &path)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(class = ?error.class(), "could not read the installed router");
                    None
                });
            Arc::new(RouterHelp { body }) as Arc<dyn HelpRouting + Send + Sync>
        })
    }
}

/// One delivery's routing, with the router body installed when the delivery loaded it.
struct RouterHelp {
    body: Option<String>,
}

impl HelpRouting for RouterHelp {
    /// Python's `gobby_help_prefix`: a bare route or an explicit help request, in any case.
    fn help_prefix(&self, prompt: &str) -> Option<String> {
        let prompt = prompt.trim();
        let sigil = prompt
            .chars()
            .next()
            .filter(|sigil| matches!(sigil, '/' | '$'))?;
        let (route, rest) = prompt[1..].split_at_checked(ROUTER.len())?;
        let help = rest.is_empty()
            || (rest.starts_with(char::is_whitespace)
                && rest.trim_start().eq_ignore_ascii_case("help"));
        (route.eq_ignore_ascii_case(ROUTER) && help).then(|| format!("{sigil}{ROUTER}"))
    }

    /// Python's `_normalize_router_help`, whose trailing `help` is case-sensitive.
    fn rewrite_skill_expansion(&self, expansion: &SkillExpansion<'_>) -> Option<String> {
        let mut folders = expansion.file_path.strip_suffix("/SKILL.md")?.rsplit('/');
        if folders.next() != Some(ROUTER)
            || folders.next() != Some("skills")
            || expansion.name != ROUTER
            || self.body.as_deref() != Some(expansion.body)
        {
            return None;
        }
        match expansion.trailing.trim() {
            "" => Some(format!("/{ROUTER}")),
            "help" => Some(format!("/{ROUTER} help")),
            _ => None,
        }
    }
}
