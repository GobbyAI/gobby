//! Credentials of a captured configuration revision, over the row Python publishes.

use std::collections::BTreeMap;

use anyhow::Result;
use gobby_core::grant::deployment_token;
use gobby_runtime::active_credentials::ActiveCredentials;
use gobby_runtime::secrets::SecretStore;
use serde_json::{Value, json};
use uuid::Uuid;

use super::common::{CONFIG_REVISION, daemon_home, database_case, pool};

const FALKOR: &str = "databases.falkordb.password";
const QDRANT: &str = "databases.qdrant.api_key";

async fn sealed(store: &SecretStore, token: &str, key: &str, value: &str) -> Result<Value> {
    let aad = format!("config-binding:{token}:{key}:fp-1");
    let sealed = store.seal(value.as_bytes(), aad.as_bytes()).await?;
    Ok(json!({"reference": "$secret:test", "fingerprint": "fp-1", "sealed": sealed}))
}

fn values(falkor: Option<&str>, qdrant: Option<&str>) -> BTreeMap<String, Option<String>> {
    BTreeMap::from([
        (FALKOR.to_owned(), falkor.map(str::to_owned)),
        (QDRANT.to_owned(), qdrant.map(str::to_owned)),
    ])
}

#[tokio::test]
async fn resolves_only_the_requested_keys_at_the_captured_revision() -> Result<()> {
    database_case(async |db| {
        let home = daemon_home(Uuid::new_v4(), &db.url)?;
        let token = deployment_token(home.path());
        let store = SecretStore::new(pool(&db.url)?, home.path().to_owned());
        let credentials = ActiveCredentials::new(pool(&db.url)?, home.path());
        let falkor = sealed(&store, &token, FALKOR, "falkor-value").await?;
        let qdrant = sealed(&store, &token, QDRANT, "qdrant-value").await?;
        let empty = json!({"reference": "$secret:test", "fingerprint": "fp-1", "sealed": null});

        // A binding nobody asked for is never opened, so its damage does not matter.
        let damaged = json!({"reference": "$secret:test", "fingerprint": "fp-1", "sealed": "AA=="});
        for (bindings, expected) in [
            (
                json!({FALKOR: falkor, QDRANT: qdrant, "unrequested": damaged}),
                values(Some("falkor-value"), Some("qdrant-value")),
            ),
            (
                json!({FALKOR: falkor, QDRANT: empty}),
                values(Some("falkor-value"), None),
            ),
            // Python publishes no binding for an unset key.
            (json!({FALKOR: falkor}), values(Some("falkor-value"), None)),
        ] {
            db.publish_with_bindings(&token, &json!({}), &bindings)
                .await?;
            let resolved = credentials
                .resolve(CONFIG_REVISION, &[FALKOR, QDRANT])
                .await;
            assert_eq!(resolved, Ok(expected));
            db.unpublish(&token).await?;
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn refuses_a_moved_revision_a_missing_row_and_undeclared_keys() -> Result<()> {
    database_case(async |db| {
        let home = daemon_home(Uuid::new_v4(), &db.url)?;
        let token = deployment_token(home.path());
        let store = SecretStore::new(pool(&db.url)?, home.path().to_owned());
        let credentials = ActiveCredentials::new(pool(&db.url)?, home.path());
        let keys = [FALKOR];

        let unpublished = credentials.resolve(CONFIG_REVISION, &keys).await;
        assert!(unpublished.is_err(), "no published row");

        let falkor = sealed(&store, &token, FALKOR, "falkor-value").await?;
        // Sealed under another key's identity, so it must not open as the Qdrant key.
        db.publish_with_bindings(&token, &json!({}), &json!({FALKOR: falkor, QDRANT: falkor}))
            .await?;
        for (label, revision, keys) in [
            ("older capture", CONFIG_REVISION - 1, &[FALKOR]),
            ("newer capture", CONFIG_REVISION + 1, &[FALKOR]),
            (
                "undeclared key",
                CONFIG_REVISION,
                &["databases.falkordb.host"],
            ),
            ("foreign identity", CONFIG_REVISION, &[QDRANT]),
        ] {
            let refused = credentials.resolve(revision, keys).await;
            assert!(refused.is_err(), "{label}");
        }

        // Nothing is cached: the same capture stops resolving once the row moves.
        assert!(credentials.resolve(CONFIG_REVISION, &keys).await.is_ok());
        db.set_revision(&token, CONFIG_REVISION + 1).await?;
        let moved = credentials.resolve(CONFIG_REVISION, &keys).await;
        assert!(moved.is_err(), "the row moved");
        Ok(())
    })
    .await
}
