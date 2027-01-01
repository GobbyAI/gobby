use std::io;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::{NativeContext, NativeEntry, NativeFuture, NativeOutcome, NativeStep, NativeStop};
use crate::mcp::oauth::{OAuthError, OAuthService, OAuthTarget};
use crate::periodic::run_lease::{RunLease, lost};

pub(super) const ENTRY: NativeEntry = NativeEntry::existing(
    "mcp-oauth-keepalive",
    "oauth-keepalive",
    Some("mcp-operations"),
    false,
    step,
)
.cut("CP-WAVE5-CUT", |_, ctx| {
    ctx.family.is_some_and(crate::mcp::runtime::external_owner)
});

fn step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("MCP OAuth keepalive requires a lease fence"))?;
    let pool = context
        .family
        .and_then(|family| family.serve_pool())
        .ok_or_else(|| io::Error::other("MCP OAuth keepalive requires the shared serve pool"))?;
    let lease = RunLease::new(Arc::clone(&pool), fence).ok_or_else(|| {
        io::Error::other("MCP OAuth keepalive pool does not match the lease fence")
    })?;
    Ok(Arc::new(Keepalive {
        lease,
        oauth: Arc::new(OAuthService::new(
            pool,
            context.home.to_path_buf(),
            fence.clone(),
        )),
        clock: context.clock.unwrap_or(SystemTime::now),
    }))
}

struct Keepalive {
    lease: RunLease,
    oauth: Arc<OAuthService>,
    clock: fn() -> SystemTime,
}

impl NativeStep for Keepalive {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let lease = self.lease.clone();
        let oauth = Arc::clone(&self.oauth);
        let clock = self.clock;
        Box::pin(self.lease.clone().run(async move {
            let mut outcome = NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            };
            if *stop.0.borrow() || stop.0.has_changed().is_err() {
                return outcome;
            }
            let Ok(targets) = enabled_targets(lease.pool()).await else {
                outcome.ok = false;
                outcome.error = Some("could not read the MCP OAuth target inventory".into());
                return outcome;
            };
            let now = clock()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64();
            for (project, server, url) in targets {
                if *stop.0.borrow() || stop.0.has_changed().is_err() {
                    break;
                }
                let result = match OAuthTarget::from_config(project, server, &url) {
                    Ok(target) => oauth.refresh_due(&target, now).await,
                    Err(error) => Err(error),
                };
                match result {
                    Ok(_) | Err(OAuthError::AuthorizationRequired) => {}
                    Err(OAuthError::StaleLease) => return lost(),
                    Err(error) => {
                        tracing::warn!(target: "gobby.mcp.oauth", %error, "MCP OAuth keepalive deferred");
                    }
                }
            }
            outcome
        }))
    }
}

async fn enabled_targets(pool: &Pool) -> anyhow::Result<Vec<(Uuid, Uuid, String)>> {
    // Refresh takes its own checkouts, including a dedicated advisory lock session.
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT project_id, id, url FROM mcp_servers
             WHERE enabled IS TRUE AND requires_oauth IS TRUE
               AND transport IN ('http', 'sse') AND url <> ''",
            &[],
        )
        .await?;
    rows.into_iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
        .collect()
}
