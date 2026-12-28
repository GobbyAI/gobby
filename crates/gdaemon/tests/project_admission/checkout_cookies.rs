//! Hub half of the node checkout cookie fixture. The request uses the real
//! admission handler and both shared cookie authorities.

use super::*;
use axum::{Router, routing::post as post_route};

pub(crate) const PROJECT_ID: &str = PROJECT;
pub(crate) const MACHINE_ID: &str = NODE;

pub(crate) struct Cookies {
    pub(crate) node_key: String,
    pub(crate) cases: [(&'static str, String, bool); 8],
    registry: Arc<BrowserTestingRegistry>,
}

impl Cookies {
    pub(crate) fn seed(client: &mut postgres::Client, root: &str) -> Self {
        let node_key = api_key_format::generate();
        seed(client, &[(&node_key, NODE, false)]);
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&NODE, &PROJECT, &root],
            )
            .expect("register node checkout in the hub database");

        let live = "checkout-cookie-a-live";
        let expired = "checkout-cookie-a-expired";
        let revoked = "checkout-cookie-a-revoked";
        insert_session(client, live, "1 hour");
        insert_session(client, expired, "-1 hour");
        insert_session(client, revoked, "1 hour");
        assert_eq!(
            client
                .execute(
                    "DELETE FROM auth_sessions WHERE token_hash = $1",
                    &[&token_hash(revoked)],
                )
                .expect("revoke a seeded ordinary cookie"),
            1
        );

        let clock = fresh_clock();
        let registry = registry(&clock);
        let claims = claims(SESSION, PROJECT);
        let live_b = registry.mint(USER, &claims);
        let revoked_b = registry.mint(USER, &claims);
        registry.revoke(&revoked_b);
        let unknown_b = registry_for(&clock).mint(USER, &claims);
        // Mint the past-dated entry last so a later mint cannot prune it before verification.
        *clock.lock().expect("fixture clock") = NOW - SESSION_SECONDS - 1.0;
        let expired_b = registry.mint(USER, &claims);
        *clock.lock().expect("fixture clock") = NOW;

        Self {
            node_key,
            cases: [
                ("A valid", live.into(), true),
                ("A expired", expired.into(), false),
                ("A unknown", "checkout-cookie-a-unknown".into(), false),
                ("A revoked", revoked.into(), false),
                ("B valid", live_b, true),
                ("B expired", expired_b, false),
                ("B unknown", unknown_b, false),
                ("B revoked", revoked_b, false),
            ],
            registry,
        }
    }

    pub(crate) async fn hub_routes(&self, database_url: &str) -> Router {
        let home = machine_home(Some(HUB));
        let (pool, keys) = database_door(database_url);
        let browser = native_browser(&self.registry, true);
        let authority = hub_authority(Arc::clone(&keys), Arc::clone(&pool), browser);
        let family: &'static ProjectsFamily = Box::leak(Box::new(ProjectsFamily::new()));
        <ProjectsFamily as RouteFamily<FrontDoorState>>::start(
            family,
            &context_with_pool(Some(authority), home.path(), Some(pool)),
        )
        .await
        .expect("start native Projects with the isolated hub pool");
        let fixture = Arc::new((
            door_for_family(family, peer(), keys, true, |state| state),
            home,
        ));
        Router::new().route(
            NODE_ADMISSION_PATH,
            post_route(move |request: Request<Body>| async move {
                fixture.0.handle(request, peer(), false).await
            }),
        )
    }
}
