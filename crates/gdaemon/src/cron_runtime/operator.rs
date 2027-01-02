use std::path::PathBuf;
use std::sync::Arc;

use gobby_cron::family::OperatorService;

use crate::front_door::admission::local::presents_machine_bearer;
use crate::front_door::browser_testing::ObservedPeer;

pub(crate) fn operator_service(bootstrap: PathBuf) -> OperatorService {
    OperatorService(Arc::new(move |parts| {
        let bootstrap = bootstrap.clone();
        Box::pin(async move {
            parts
                .extensions
                .get::<ObservedPeer>()
                .is_some_and(|peer| peer.0.ip().to_canonical().is_loopback())
                && presents_machine_bearer(&bootstrap, &parts.headers).await
        })
    }))
}

#[cfg(test)]
mod tests {
    use axum::http::{Request, header::AUTHORIZATION};

    use super::*;

    #[tokio::test]
    async fn operator_cron_credential_requires_machine_bearer_and_observed_loopback()
    -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let bootstrap = home.path().join("bootstrap.yaml");
        tokio::fs::write(&bootstrap, "api_key: fixture-machine-key\n").await?;
        let service = operator_service(bootstrap);
        let (mut parts, ()) = Request::builder()
            .header(AUTHORIZATION, "Bearer fixture-machine-key")
            .header("X-Forwarded-For", "127.0.0.1")
            .body(())?
            .into_parts();
        assert!(!(service.0)(&parts).await);
        parts
            .extensions
            .insert(ObservedPeer("192.0.2.1:50123".parse()?));
        assert!(!(service.0)(&parts).await);
        parts
            .extensions
            .insert(ObservedPeer("127.0.0.1:50123".parse()?));
        assert!((service.0)(&parts).await);
        parts
            .headers
            .insert(AUTHORIZATION, "Bearer fixture-ordinary-api-key".parse()?);
        assert!(!(service.0)(&parts).await);
        Ok(())
    }
}
