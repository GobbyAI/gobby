//! Launches on a generation endpoint and with an agent definition's own address and key.

use std::collections::BTreeMap;

use anyhow::Context as _;
use gobby_ai::llm::endpoint_prepare::{LaunchEndpoint, ModelLookup};

use super::*;

pub(super) const SELECTOR: &str = "endpoint:fixture/wanted";
const BASE: &str = "http://127.0.0.1:9123/v1";
const KEY: &str = "synthetic-endpoint-key";
pub(super) const OWN_BASE: &str = "https://definition.example.test/v1";
pub(super) const OWN_KEY: &str = "synthetic-definition-key";

/// What a provider that takes an address and a key gets.
pub(super) fn served() -> SpawnEndpoint {
    SpawnEndpoint {
        launch: LaunchEndpoint {
            model: "wanted".into(),
            api_base: Some(BASE.into()),
            api_token: Some(KEY.into()),
            is_local: true,
            ..LaunchEndpoint::default()
        },
        local_context: Some((
            json!({"endpoint_id": "fixture", "model_id": "wanted"}),
            json!({"effective_limit": 32768}),
        )),
    }
}

pub(super) fn answering(endpoint: SpawnEndpoint) -> FakeIo {
    FakeIo {
        endpoint: Mutex::new(Some(Ok(endpoint))),
        ..FakeIo::default()
    }
}

/// Droid takes the address and the key, and its launch needs no composer.
pub(super) fn arguments(model: &str) -> Value {
    let mut args = spawn_arguments();
    args["provider"] = json!("droid");
    args["model"] = json!(model);
    args
}

/// Launch and return the payload. A node has it when the call returns; a launch on this machine
/// is awaited, because it goes on after the answer.
async fn launched(
    pool: &Pool,
    registry: &ToolRegistry,
    io: &FakeIo,
    args: Value,
) -> Result<(Value, SpawnPayload)> {
    let remote = args.get("machine").is_some();
    let answer = call(registry, PARENT, args).await?;
    assert_eq!(answer["success"], true, "the spawn is refused");
    if !remote {
        wait_for_status(pool, read_id(&answer, "run_id"), "running").await?;
    }
    let payload = io.payloads.lock().unwrap().last().cloned();
    Ok((answer, payload.context("a launch payload")?))
}

/// The address and the key, compared without printing a key.
pub(super) fn uses(payload: &SpawnPayload, base: Option<&str>, key: Option<&str>) {
    assert_eq!(payload.api_base.as_deref(), base);
    assert!(payload.api_token.as_deref() == key, "another key is used");
}

pub(super) async fn define(pool: &Pool, fields: Value) -> Result<()> {
    let changed = pool
        .get()
        .await?
        .execute(
            "UPDATE agent_definitions
             SET definition_json = (definition_json::jsonb || $1::jsonb)
             WHERE name = 'synthetic-open-recipient'",
            &[&fields],
        )
        .await?;
    anyhow::ensure!(changed == 1, "the fixture definition is missing");
    Ok(())
}

#[test]
fn an_endpoint_launch_runs_the_resolved_model_and_stores_no_key() -> Result<()> {
    fixture(answering(served()), async |pool, registry, io| {
        let (answer, payload) = launched(pool, registry, io, arguments(SELECTOR)).await?;
        assert_eq!(
            *io.endpoint_requests.lock().unwrap(),
            [(MACHINE.parse()?, "droid".to_owned(), SELECTOR.to_owned())]
        );
        assert_eq!(payload.model.as_deref(), Some("wanted"));
        uses(&payload, Some(BASE), Some(KEY));
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT r.model, r.is_local, r.resume_metadata_json ->> 'model', v.variables,
                        row_to_json(r)::text || row_to_json(s)::text || v.variables::text
                 FROM agent_runs r JOIN sessions s ON s.id = r.child_session_id
                 JOIN session_variables v ON v.session_id = s.id WHERE r.id = $1",
                &[&read_id(&answer, "run_id")],
            )
            .await?;
        assert_eq!(row.get::<_, Option<&str>>(0), Some("wanted"));
        assert_eq!(row.get::<_, Option<bool>>(1), Some(true));
        // A resume selects the endpoint again.
        assert_eq!(row.get::<_, Option<&str>>(2), Some(SELECTOR));
        let variables: Value = row.get(3);
        let (route, observation) = served().local_context.context("a local context")?;
        assert_eq!(variables["_local_context_route"], route);
        assert_eq!(variables["_local_context_observation"], observation);
        assert!(!row.get::<_, &str>(4).contains(KEY) && !answer.to_string().contains(KEY));
        Ok(())
    })
}

#[test]
fn a_node_launch_uses_the_endpoint_too() -> Result<()> {
    const SHARED: &str = "https://models.example.test/v1";
    let mut shared = served();
    shared.launch.api_base = Some(SHARED.into());
    shared.launch.is_local = false;
    shared.local_context = None;
    fixture(answering(shared), async |pool, registry, io| {
        let mut args = arguments(SELECTOR);
        args["machine"] = json!(NODE);
        let (_, payload) = launched(pool, registry, io, args).await?;
        assert_eq!(io.node.load(Ordering::SeqCst), 1);
        assert_eq!(payload.model.as_deref(), Some("wanted"));
        uses(&payload, Some(SHARED), Some(KEY));
        Ok(())
    })
}

/// A loopback address means the machine the agent runs on.
#[test]
fn a_node_launch_keeps_a_loopback_address() -> Result<()> {
    fixture(answering(served()), async |pool, registry, io| {
        let mut args = arguments(SELECTOR);
        args["machine"] = json!(NODE);
        let (_, payload) = launched(pool, registry, io, args).await?;
        assert_eq!(io.node.load(Ordering::SeqCst), 1);
        assert_eq!(payload.model.as_deref(), Some("wanted"));
        uses(&payload, Some(BASE), Some(KEY));
        // The endpoint is prepared for the node, whose server the hub cannot ask.
        assert_eq!(
            *io.endpoint_requests.lock().unwrap(),
            [(NODE.parse()?, "droid".to_owned(), SELECTOR.to_owned())]
        );
        Ok(())
    })
}

fn lookup() -> ModelLookup {
    ModelLookup {
        protocol: "lmstudio".into(),
        api_base: BASE.into(),
        api_key: Some(KEY.into()),
    }
}

/// An `auto` endpoint on the agent's own machine.
fn unnamed() -> SpawnEndpoint {
    let mut endpoint = served();
    endpoint.launch.model = "auto".into();
    endpoint.launch.lookup = Some(lookup());
    endpoint.local_context = None;
    endpoint
}

/// The run's model, status and error.
async fn stored(pool: &Pool, run: Uuid) -> Result<(Option<String>, String, Option<String>)> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT model, status, error FROM agent_runs WHERE id = $1",
            &[&run],
        )
        .await?;
    Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
}

#[test]
fn a_node_names_the_loaded_model_of_its_own_server() -> Result<()> {
    fixture(answering(unnamed()), async |pool, registry, io| {
        let mut args = arguments(SELECTOR);
        args["machine"] = json!(NODE);
        let answers = |name: &str| {
            let outcome = LaunchOutcome::NodeAccepted(Some(name.into()));
            *io.node_outcome.lock().unwrap() = Some(outcome);
        };

        answers("loaded/model");
        let (answer, payload) = launched(pool, registry, io, args.clone()).await?;
        assert_eq!(payload.model.as_deref(), Some("auto"));
        assert_eq!(payload.model_lookup, Some(lookup()));
        assert!(!format!("{:?}", payload.model_lookup).contains(KEY));
        // LM Studio alone may take 15 seconds to answer.
        let budget = io.launch_budget.lock().unwrap().context("a deadline")?;
        assert!(budget > Duration::from_secs(60));
        let (model, ..) = stored(pool, read_id(&answer, "run_id")).await?;
        assert_eq!(model.as_deref(), Some("loaded/model"));
        assert!(!answer.to_string().contains(KEY));

        // A name that a CLI could take for an option is not stored.
        answers("--config");
        let (answer, _) = launched(pool, registry, io, args.clone()).await?;
        let (model, ..) = stored(pool, read_id(&answer, "run_id")).await?;
        assert_eq!(model.as_deref(), Some("auto"));

        // A named model is not looked up, and no answer replaces it.
        *io.endpoint.lock().unwrap() = Some(Ok(served()));
        answers("loaded/model");
        let (answer, payload) = launched(pool, registry, io, args).await?;
        assert_eq!(payload.model_lookup, None);
        let (model, ..) = stored(pool, read_id(&answer, "run_id")).await?;
        assert_eq!(model.as_deref(), Some("wanted"));
        Ok(())
    })
}

#[test]
fn a_node_without_a_loaded_model_fails_the_run_with_its_reason() -> Result<()> {
    const REASON: &str = "The agent's machine: model: auto requires a loaded model";
    let io = FakeIo {
        node_outcome: Mutex::new(Some(LaunchOutcome::NodeRefused(REASON.into()))),
        ..answering(unnamed())
    };
    fixture(io, async |pool, registry, io| {
        let mut args = arguments(SELECTOR);
        args["machine"] = json!(NODE);
        let answer = call(registry, PARENT, args).await?;
        assert_eq!(answer["success"], false);
        assert_eq!(answer["error_code"], "spawn_not_dispatched");
        assert_eq!(answer["error"], REASON);
        let run = io.last_launch().context("a launch")?.run_id;
        assert_eq!(answer["run_id"], json!(run));
        let (model, status, error) = stored(pool, run).await?;
        assert_eq!(model.as_deref(), Some("auto"));
        assert_eq!((status.as_str(), error.as_deref()), ("error", Some(REASON)));
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        Ok(())
    })
}

#[test]
fn codex_gets_its_overrides_and_its_own_key_variable() -> Result<()> {
    let variable = "GOBBY_CODEX_ENDPOINT_API_KEY";
    let overrides = vec!["model_provider=\"gobby-vllm-fixture\"".to_owned()];
    let endpoint = |launch| SpawnEndpoint {
        launch,
        local_context: None,
    };
    let keyed = endpoint(LaunchEndpoint {
        model: "wanted".into(),
        codex_config_overrides: overrides.clone(),
        child_env: BTreeMap::from([(variable.to_owned(), KEY.to_owned())]),
        sandbox_host: Some("models.example.test".into()),
        ..LaunchEndpoint::default()
    });
    let keyless = endpoint(LaunchEndpoint {
        model: "wanted".into(),
        codex_config_overrides: overrides.clone(),
        ..LaunchEndpoint::default()
    });
    fixture(answering(keyless), async |pool, registry, io| {
        let mut args = arguments(SELECTOR);
        args["provider"] = json!("codex");
        let (_, payload) = launched(pool, registry, io, args.clone()).await?;
        assert_eq!(payload.codex_config_overrides, overrides);
        assert!(!payload.extra_env.contains_key(variable));
        let mut allowed = payload.sandbox.allowed_domains;

        *io.endpoint.lock().unwrap() = Some(Ok(keyed));
        let (_, payload) = launched(pool, registry, io, args).await?;
        assert_eq!(payload.model.as_deref(), Some("wanted"));
        assert_eq!(payload.codex_config_overrides, overrides);
        assert!(payload.extra_env.get(variable).map(String::as_str) == Some(KEY));
        assert_eq!(payload.codex_oss_provider, None);
        uses(&payload, None, None);
        // The address stands in the overrides alone, so the sandbox learns its host this way.
        allowed.push("models.example.test".to_owned());
        assert_eq!(payload.sandbox.allowed_domains, allowed);
        Ok(())
    })
}

#[test]
fn a_refused_endpoint_starts_nothing() -> Result<()> {
    let refused = FakeIo {
        endpoint: Mutex::new(Some(Err("The endpoint is refused"))),
        ..FakeIo::default()
    };
    fixture(refused, async |pool, registry, io| {
        let before = launch_rows(pool).await?;
        let answer = call(registry, PARENT, arguments(SELECTOR)).await?;
        assert_eq!(answer["success"], false);
        assert_eq!(answer["error"], "The endpoint is refused");
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        Ok(())
    })
}

/// Only the way to another machine names the code and the stage, as recorded.
#[test]
fn a_refused_endpoint_names_its_code_on_the_way_to_a_node() -> Result<()> {
    const ERROR: &str = "Unknown generation endpoint: synthetic-missing";
    let refused = FakeIo {
        endpoint: Mutex::new(Some(Err(ERROR))),
        ..FakeIo::default()
    };
    fixture(refused, async |pool, registry, io| {
        let before = launch_rows(pool).await?;
        let mut args = arguments(SELECTOR);
        let local = call(registry, PARENT, args.clone()).await?;
        assert_eq!(local, json!({"success": false, "error": ERROR}));
        args["machine"] = json!(NODE);
        assert_eq!(
            call(registry, PARENT, args).await?,
            json!({
                "success": false,
                "error_code": "invalid_model",
                "error": ERROR,
                "stage": "none",
            })
        );
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.dispatches(), 0);
        Ok(())
    })
}

/// The prepared endpoint belongs to the model that was selected before it was prepared.
#[test]
fn a_model_that_changes_while_its_endpoint_is_prepared_is_refused() -> Result<()> {
    let pause = Arc::new(Pause::default());
    let io = FakeIo {
        endpoint_pause: Some(Arc::clone(&pause)),
        ..answering(served())
    };
    fixture(io, async |pool, registry, io| {
        define(pool, json!({"model": SELECTOR})).await?;
        let before = launch_rows(pool).await?;
        let mut args = arguments(SELECTOR);
        args.as_object_mut().context("arguments")?.remove("model");
        let change = async {
            tokio::time::timeout(Duration::from_secs(3), pause.entered.notified())
                .await
                .context("the endpoint is prepared before admission")?;
            define(pool, json!({"model": "another-model"})).await?;
            pause.release.notify_one();
            Ok::<_, anyhow::Error>(())
        };
        let (answer, changed) = tokio::join!(call(registry, PARENT, args), change);
        changed?;
        let answer = answer?;
        assert_eq!(answer["success"], false);
        assert_eq!(
            answer["error"],
            "Spawn authority or checkout changed during admission"
        );
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        Ok(())
    })
}

/// A definition also chooses the address, so it could send the daemon's credentials anywhere.
#[test]
fn a_definition_cannot_name_the_daemons_own_credentials() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        let before = launch_rows(pool).await?;
        // A secret's name is stored in lower case.
        for name in [
            "${DATABASE_URL}",
            "${GOBBY_FIXTURE_CREDENTIAL}",
            "${database_url}",
            "${gobby_fixture_credential}",
            "$secret:database_url",
            "$secret:Gobby_Fixture_Credential",
        ] {
            for own in [
                json!({"api_base": OWN_BASE, "api_token": name}),
                json!({"api_base": name, "api_token": OWN_KEY}),
            ] {
                define(pool, own).await?;
                let answer = call(registry, PARENT, arguments("plain-model")).await?;
                assert_eq!(answer["success"], false);
                assert_eq!(
                    answer["error"],
                    "An agent definition cannot use the daemon's own credentials"
                );
            }
        }
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        Ok(())
    })
}

#[test]
fn a_definition_names_its_own_address_and_key() -> Result<()> {
    let mut keyless = served();
    keyless.launch.api_token = None;
    fixture(answering(keyless), async |pool, registry, io| {
        define(pool, json!({"api_base": OWN_BASE, "api_token": OWN_KEY})).await?;
        let (_, payload) = launched(pool, registry, io, arguments("plain-model")).await?;
        uses(&payload, Some(OWN_BASE), Some(OWN_KEY));

        // The definition's key never goes to another server, even to one without a key.
        let (_, payload) = launched(pool, registry, io, arguments(SELECTOR)).await?;
        uses(&payload, Some(BASE), None);

        // A key can name a variable of the daemon.
        let home = std::env::var("HOME")?;
        for (token, key) in [
            ("${HOME}", Some(home.as_str())),
            ("${ABSENT_FIXTURE_VARIABLE}", None),
        ] {
            define(pool, json!({"api_token": token})).await?;
            let (_, payload) = launched(pool, registry, io, arguments("plain-model")).await?;
            uses(&payload, Some(OWN_BASE), key);
        }

        // Python sends neither to a node.
        let mut args = arguments("plain-model");
        args["machine"] = json!(NODE);
        let (_, payload) = launched(pool, registry, io, args).await?;
        uses(&payload, None, None);
        Ok(())
    })
}

#[test]
fn a_definition_reads_its_key_from_a_secret() -> Result<()> {
    let io = FakeIo {
        secret: Some(("fixture_key", OWN_KEY)),
        ..answering(served())
    };
    fixture(io, async |pool, registry, io| {
        let own = |token| json!({"api_base": OWN_BASE, "api_token": token});
        define(pool, own("$secret:fixture_key")).await?;
        let (answer, payload) = launched(pool, registry, io, arguments("plain-model")).await?;
        uses(&payload, Some(OWN_BASE), Some(OWN_KEY));
        assert!(!answer.to_string().contains(OWN_KEY));

        define(pool, own("$secret:absent")).await?;
        let before = launch_rows(pool).await?;
        let launches = io.hub.load(Ordering::SeqCst);
        let answer = call(registry, PARENT, arguments("plain-model")).await?;
        assert_eq!(answer["success"], false);
        assert_eq!(
            answer["error"],
            "The secret that the agent definition's api_token names is unavailable"
        );
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.hub.load(Ordering::SeqCst), launches);

        // A selected endpoint brings its own key, so the definition's is not needed.
        let (_, payload) = launched(pool, registry, io, arguments(SELECTOR)).await?;
        uses(&payload, Some(BASE), Some(KEY));
        Ok(())
    })
}

/// The key that was read belongs to the address that was read with it.
#[test]
fn a_definition_whose_address_changes_while_its_key_is_read_is_refused() -> Result<()> {
    let pause = Arc::new(Pause::default());
    let io = FakeIo {
        secret: Some(("fixture_key", OWN_KEY)),
        secret_pause: Some(Arc::clone(&pause)),
        ..FakeIo::default()
    };
    fixture(io, async |pool, registry, io| {
        define(
            pool,
            json!({"api_base": OWN_BASE, "api_token": "$secret:fixture_key"}),
        )
        .await?;
        let before = launch_rows(pool).await?;
        let change = async {
            tokio::time::timeout(Duration::from_secs(3), pause.entered.notified())
                .await
                .context("the key is read before admission")?;
            define(pool, json!({"api_base": "https://other.example.test/v1"})).await?;
            pause.release.notify_one();
            Ok::<_, anyhow::Error>(())
        };
        let (answer, changed) =
            tokio::join!(call(registry, PARENT, arguments("plain-model")), change);
        changed?;
        let answer = answer?;
        assert_eq!(answer["success"], false);
        assert_eq!(
            answer["error"],
            "Spawn authority or checkout changed during admission"
        );
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        Ok(())
    })
}
