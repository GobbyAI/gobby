use std::sync::Mutex;
use std::time::Duration;

use gobby_ai::config::SecretSource;
use gobby_ai::config::{AiConfigSnapshot, BindingError, ConfigError, DecisionKind, DecisionRoute};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};

const DEPLOYMENT: &str = "ai-config-fixture";
const EMBEDDING_KEY: &str = "ai.embeddings.api_key";
const EMBEDDING_REF: &str = "$secret:embedding-fixture";
const ACTIVE_SEAL: &str = "fixture-seal-active";
const ACTIVE_VALUE: &str = "fixture-plaintext-active";

fn state_document(active: Value, active_bindings: Value) -> Value {
    json!({
        "desired_values": {},
        "active_values": active,
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": active_bindings,
    })
}

fn snapshot(active: Value) -> Result<AiConfigSnapshot, ConfigError> {
    AiConfigSnapshot::from_active(
        ActiveState {
            revision: 41,
            document: serde_json::from_value(state_document(active, json!({})))
                .expect("fixture uses the active-state document shape"),
        },
        DEPLOYMENT,
    )
}

fn decision_route(
    provider: &str,
    wire_api: &str,
    model: &str,
    max_input_tokens: u32,
) -> DecisionRoute {
    DecisionRoute::Available {
        provider: provider.into(),
        wire_api: wire_api.into(),
        model: model.into(),
        max_input_tokens,
    }
}

#[test]
fn decisions_validate_overrides() {
    let parsed = snapshot(json!({
        "ai.decisions.api_base": "https://default.example.test/v1",
        "ai.decisions.wire_api": "openrouter-decisions",
        "ai.decisions.model": "fixture/default",
        "ai.decisions.max_input_tokens": 4096,
        "ai.decisions.overrides.choice.api_base": "https://choice.example.test",
        "ai.decisions.overrides.choice.wire_api": "workers-ai",
        "ai.decisions.overrides.choice.model": "clef",
        "ai.decisions.overrides.choice.max_input_tokens": 1024,
        "ai.decisions.overrides.noul.api_base": null,
        "ai.decisions.overrides.noul.wire_api": "systemone",
        "ai.decisions.overrides.noul.identity_contract": null,
        "ai.decisions.overrides.noul.api_key": null,
        "ai.decisions.overrides.noul.model": null,
        "ai.decisions.overrides.noul.timeout_seconds": 2.0,
        "ai.decisions.overrides.noul.max_input_tokens": 8192,
        "ai.decisions.overrides.noul.max_request_bytes": null,
        "ai.decisions.overrides.noul.backend_max_state_tokens": null,
        "ai.decisions.overrides.noul.backend_max_question_tokens": null,
        "ai.decisions.overrides.noul.long_context": false,
        "ai.decisions.overrides.noul.failure_cooldown_seconds": 60.0,
        "ai.decisions.overrides.score.api_base": "https://score.example.test",
        "ai.decisions.overrides.score.model": "fixture-score",
        "ai.decisions.overrides.box.api_base": "https://box.example.test/v1",
        "ai.decisions.overrides.box.wire_api": "openrouter-decisions",
        "ai.decisions.overrides.box.model": "fixture/box",
        "ai.decisions.overrides.box.max_input_tokens": 2048,
    }));
    assert!(
        parsed.is_ok(),
        "valid per-kind decision overrides: {parsed:?}"
    );
    let parsed = parsed.expect("valid decision configuration");
    for (kind, expected) in [
        (
            DecisionKind::Choice,
            decision_route("cloudflare", "workers-ai", "clef", 1024),
        ),
        (
            DecisionKind::Noul,
            decision_route(
                "openrouter",
                "openrouter-decisions",
                "fixture/default",
                4096,
            ),
        ),
        (
            DecisionKind::Score,
            decision_route("systemone", "systemone", "fixture-score", 8192),
        ),
        (
            DecisionKind::Box,
            decision_route("openrouter", "openrouter-decisions", "fixture/box", 2048),
        ),
    ] {
        assert_eq!(
            parsed.decision_route(kind),
            expected,
            "decision route for {kind:?}"
        );
    }

    let absent = snapshot(json!({})).expect("missing decisions config uses defaults");
    assert_eq!(
        absent.decision_route(DecisionKind::Score),
        DecisionRoute::Unavailable {
            reason: "no decisions endpoint serves score".into()
        }
    );
    for (values, expected_message) in [
        (
            json!({"ai.decisions.overrides.choice.model": "fixture-choice"}),
            "overrides.choice needs api_base and model",
        ),
        (
            json!({
                "ai.decisions.overrides.box.api_base": "https://box.example.test",
                "ai.decisions.overrides.box.model": "fixture-box",
                "ai.decisions.overrides.box.wire_api": "systemone",
            }),
            "box cannot run on wire_api 'systemone'; route box to a backend that can serve it: openrouter-decisions",
        ),
        (
            json!({
                "ai.decisions.overrides.score.api_base": "https://score.example.test",
                "ai.decisions.overrides.score.model": "unsupported-workers-model",
                "ai.decisions.overrides.score.wire_api": "workers-ai",
            }),
            "workers-ai model must be clef or clef-flash",
        ),
    ] {
        let result = snapshot(values);
        assert!(
            matches!(&result, Err(ConfigError::Invalid(violations)) if violations.iter().any(|violation|
                (violation.key == "ai.decisions" || violation.key.starts_with("ai.decisions."))
                && violation.message == expected_message)),
            "expected the decision validator message {expected_message:?}, got {result:?}"
        );
    }
}

fn isolated_database() -> Option<RunDatabase> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return None;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let identity = schema_identity();
    Some(
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("start an isolated migrated run database"),
    )
}

async fn publish(pool: &Pool, revision: i64, state: Value) {
    pool.get()
        .await
        .expect("acquire the fixture pool")
        .execute(
            "INSERT INTO config_active_state (deployment_token, revision, state) \
             VALUES ($1, $2, $3::text::jsonb) ON CONFLICT (deployment_token) DO UPDATE \
             SET revision = excluded.revision, state = excluded.state",
            &[&DEPLOYMENT, &revision, &state.to_string()],
        )
        .await
        .expect("publish the fixture revision");
}

fn binding(fingerprint: &str, sealed: Option<&str>) -> Value {
    json!({
        "reference": EMBEDDING_REF,
        "fingerprint": fingerprint,
        "sealed": sealed,
    })
}

#[derive(Default)]
struct RecordingSecrets {
    opens: Mutex<Vec<(String, Vec<u8>)>>,
    named: Mutex<Vec<String>>,
}

impl SecretSource for RecordingSecrets {
    fn open_sealed<'a>(
        &'a self,
        token: &'a str,
        aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        Box::pin(async move {
            self.opens.lock().unwrap().push((token.into(), aad.into()));
            if token == ACTIVE_SEAL
                && aad == b"config-binding:ai-config-fixture:ai.embeddings.api_key:fp-active"
            {
                Ok(ACTIVE_VALUE.as_bytes().into())
            } else {
                Err(SecretError::InvalidToken)
            }
        })
    }

    fn secret<'a>(&'a self, name: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async move {
            self.named.lock().unwrap().push(name.into());
            Ok(Some("fixture-unrelated-named-value".into()))
        })
    }
}

#[tokio::test]
async fn snapshot_captures_config_and_secret_bindings_atomically() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-ai-config-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("build the isolated fixture pool");
    assert!(matches!(
        AiConfigSnapshot::capture(&pool, DEPLOYMENT).await,
        Ok(None)
    ));

    let mut first = state_document(
        json!({
            "ai.embeddings.api_base": "https://active.example.test/v1",
            "ai.embeddings.api_key": EMBEDDING_REF,
            "ai.embeddings.model": "fixture-active-model",
            "ai.embeddings.dim": 768,
            "ai.embeddings.query_prefix": "fixture search: ",
        }),
        json!({(EMBEDDING_KEY): binding("fp-active", Some(ACTIVE_SEAL))}),
    );
    first["desired_values"] = json!({
        "ai.embeddings.api_base": "https://desired.example.test/v1",
        "ai.embeddings.api_key": EMBEDDING_REF,
        "ai.embeddings.model": "fixture-desired-model",
        "ai.embeddings.dim": 192,
        "ai.embeddings.query_prefix": null,
    });
    first["desired_bindings"] =
        json!({(EMBEDDING_KEY): binding("fp-desired", Some("fixture-seal-desired"))});
    publish(&pool, 41, first).await;
    let captured = AiConfigSnapshot::capture(&pool, DEPLOYMENT).await;
    assert!(
        matches!(&captured, Ok(Some(snapshot)) if snapshot.revision() == 41),
        "capture the published active revision 41"
    );
    let captured = captured
        .expect("capture active configuration")
        .expect("active state is present");

    let secrets = RecordingSecrets::default();
    assert!(!format!("{captured:?}").contains(ACTIVE_SEAL));
    for (revision, fingerprint, sealed) in [
        (42, "fp-unresolved", None),
        (43, "fp-corrupt", Some("fixture-invalid-seal")),
    ] {
        publish(
            &pool,
            revision,
            state_document(
                json!({
                    "ai.embeddings.api_base": "https://new.example.test/v1",
                    "ai.embeddings.api_key": EMBEDDING_REF,
                    "ai.embeddings.model": "fixture-new-model",
                    "ai.embeddings.dim": 384,
                }),
                json!({(EMBEDDING_KEY): binding(fingerprint, sealed)}),
            ),
        )
        .await;
        let new = AiConfigSnapshot::capture(&pool, DEPLOYMENT)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(new.revision(), revision);
        assert_eq!(
            new.embedding_binding(&secrets).await,
            Err(BindingError::Unresolved {
                key: EMBEDDING_KEY.into()
            })
        );
    }

    // The original snapshot must resolve against its own binding after the row changes.
    let resolved = captured
        .embedding_binding(&secrets)
        .await
        .expect("resolve the original sealed binding");
    assert_eq!(
        resolved.api_base.as_deref(),
        Some("https://active.example.test/v1")
    );
    assert!(resolved.api_key.as_deref() == Some(ACTIVE_VALUE));
    assert_eq!(resolved.model, "fixture-active-model");
    assert_eq!(resolved.dim, 768);
    assert_eq!(resolved.query_prefix.as_deref(), Some("fixture search: "));
    assert!(!format!("{resolved:?}").contains(ACTIVE_VALUE));
    assert!(
        secrets.named.lock().unwrap().is_empty(),
        "sealed bindings must never fall back to a named secret"
    );
    assert_eq!(
        *secrets.opens.lock().unwrap(),
        [
            (
                "fixture-invalid-seal".to_owned(),
                b"config-binding:ai-config-fixture:ai.embeddings.api_key:fp-corrupt".to_vec()
            ),
            (
                ACTIVE_SEAL.to_owned(),
                b"config-binding:ai-config-fixture:ai.embeddings.api_key:fp-active".to_vec()
            ),
        ],
        "the sealed binding and AAD come from the captured active revision"
    );

    drop(pool);
    database.teardown().expect("drop the isolated run database");
}
