use std::future::poll_fn;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::routing::post;
use gobby_ai::AiState;
use gobby_ai::host::{GenerationTransportError, HostRequest, HostTimeouts, TransportError};
use gobby_ai::llm::{GenerationError, TextGenerationRequest, TextGenerationService};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_runtime::config::ActiveState;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::{ServeConfigSource, install_generation, publish_ai_config};

const FIXTURE_TIMEOUT: Duration = Duration::from_secs(2);
const ENDPOINT: &str = "synthetic-loopback";
const MODEL: &str = "synthetic-model";
const ANSWER: &str = "The synthetic summary is ready.";

#[cfg(unix)]
#[test]
fn served_summary_uses_an_isolated_codex_cli_after_refused_candidates() -> anyhow::Result<()> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    use gobby_memory::dream::{
        DreamPlanner, DreamPlannerRequest, DreamPlannerSettings, ServiceDreamPlanner,
    };
    use gobby_sessions::ports::{SummaryModelFailure, SummaryModelPort, SummaryModelRequest};

    const CHILD: &str = "GOBBY_TEST_SUMMARY_CLI_CHILD";
    const MODEL_OUTPUT: &str = "The isolated Codex fixture wrote this summary.";

    if std::env::var_os(CHILD).is_some() {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let (context, source) = installed_context();
                publish_endpoint(&source, "http://127.0.0.1:9");
                let service = context
                    .extension::<TextGenerationService>()
                    .expect("general proxy service installed");
                let general = service
                    .generate_result(TextGenerationRequest {
                        prompt: "The general proxy service cannot start a CLI.".into(),
                        candidates: vec![json!("codex/fixture-model")],
                        ..Default::default()
                    })
                    .await;
                assert!(
                    matches!(general, Err(GenerationError::Unavailable(details)) if details.message().contains("Codex CLI is not installed")),
                    "the general proxy service permits no CLI candidate"
                );
                let model = context
                    .extension::<SummaryModelPort>()
                    .expect("proxy summary port installed");
                for candidate in ["droid/fixture-model", "grok/fixture-model", "agy/fixture-model"] {
                    let refused = model
                        .0
                        .generate(SummaryModelRequest {
                            prompt: "The refused provider must start no process.".into(),
                            system_prompt: "Synthetic summary instructions.".into(),
                            caller: "sessions.summary",
                            feature: json!({"candidates": [candidate]}),
                        })
                        .await;
                    assert!(
                        matches!(refused, Err(SummaryModelFailure::Unavailable(_))),
                        "the summary port refuses {candidate}"
                    );
                }
                let generated = model
                    .0
                    .generate(SummaryModelRequest {
                        prompt: "synthetic summary input".into(),
                        system_prompt: "synthetic summary instructions".into(),
                        caller: "sessions.summary",
                        feature: json!({"candidates": ["grok/fixture-model", "codex/fixture-model"]}),
                    })
                    .await;
                let claude = timeout(
                    Duration::from_secs(5),
                    model.0.generate(SummaryModelRequest {
                        prompt: "synthetic summary input".into(),
                        system_prompt: "synthetic summary instructions".into(),
                        caller: "sessions.summary",
                        feature: json!({"candidates": ["claude/sonnet"]}),
                    }),
                )
                .await?;
                assert!(
                    matches!(&generated, Ok(text) if text == MODEL_OUTPUT),
                    "the installed summary model did not use the isolated Codex fixture: {generated:?}"
                );
                assert!(
                    matches!(&claude, Ok(text) if text == "The isolated Claude fixture wrote this summary."),
                    "Claude did not summarize in a home without hook settings: {claude:?}"
                );
                let dream_plan = ServiceDreamPlanner::new(context)
                    .generate(DreamPlannerRequest {
                        prompt: "Plan the isolated memory dream.".into(),
                        schema: json!({
                            "type": "object",
                            "required": ["actions"],
                            "additionalProperties": false,
                            "properties": {"actions": {"type": "array"}},
                        }),
                        profile: "memory.dream",
                        settings: DreamPlannerSettings {
                            candidates: vec![json!("codex/fixture-model")],
                            ..Default::default()
                        },
                        max_tokens: Some(128),
                        deadline: Duration::from_secs(5),
                    })
                    .await;
                assert_eq!(
                    dream_plan,
                    Ok(json!({"actions": []})),
                    "the installed dream planner should use the isolated Codex fixture"
                );
                Ok(())
            });
    }

    let root = tempfile::tempdir()?;
    let bin = root.path().join("bin");
    fs::create_dir(&bin)?;
    let codex = bin.join("codex");
    fs::write(
        &codex,
        format!(
            r#"#!/bin/sh
[ "$GOBBY_HOOKS_DISABLED" = 1 ] || exit 2
[ -z "${{GOBBY_AGENT_API_TOKEN+x}}" ] || exit 3
while [ "$#" -gt 0 ]; do
  if [ "$1" = --output-last-message ]; then
    shift
    prompt=$(/bin/cat)
    case "$prompt" in
      *'Plan the isolated memory dream.'*) printf '%s' '{{"actions":[]}}' > "$1" ;;
      *) printf '%s' '{MODEL_OUTPUT}' > "$1" ;;
    esac
    exit 0
  fi
  shift
done
exit 1
"#
        ),
    )?;
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o700))?;
    let claude = bin.join("claude");
    fs::write(
        &claude,
        r#"#!/bin/sh
[ "$GOBBY_HOOKS_DISABLED" = 1 ] || exit 2
[ -z "${GOBBY_AGENT_API_TOKEN+x}" ] || exit 3
IFS= read -r initialize || exit 4
request=${initialize#*\"request_id\":\"}
request_id=${request%%\"*}
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s"}}\n' "$request_id"
IFS= read -r prompt || exit 5
case "$prompt" in
    *'synthetic summary input'*) ;;
    *) exit 6 ;;
esac
printf '{"type":"result","result":"The isolated Claude fixture wrote this summary."}\n'
"#,
    )?;
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o700))?;
    for provider in ["droid", "grok", "agy"] {
        let executable = bin.join(provider);
        fs::write(
            &executable,
            format!("#!/bin/sh\n: > \"$TMPDIR/{provider}-started\"\nexit 1\n"),
        )?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
    }

    let (_, module) = module_path!().split_once("::").expect("test module path");
    let child = Command::new(std::env::current_exe()?)
        .env_clear()
        .env(CHILD, "1")
        .env("GOBBY_AGENT_API_TOKEN", "synthetic-token-must-be-stripped")
        .env("PATH", &bin)
        .env("HOME", root.path())
        .env("TMPDIR", root.path())
        .current_dir(root.path())
        .arg("--exact")
        .arg(format!(
            "{module}::served_summary_uses_an_isolated_codex_cli_after_refused_candidates"
        ))
        .output()?;
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "isolated summary child failed\n{}\n{}",
        stdout,
        String::from_utf8_lossy(&child.stderr),
    );
    for provider in ["droid", "grok", "agy"] {
        assert!(!root.path().join(format!("{provider}-started")).exists());
    }
    Ok(())
}

fn installed_service(
    api_base: &str,
) -> (Arc<TextGenerationService>, Arc<AiState>, ServeConfigSource) {
    let (context, source) = installed_context();
    let ai = context
        .extension::<Arc<AiState>>()
        .expect("shared AI state");
    let service = context
        .extension::<TextGenerationService>()
        .expect("shared generation service");
    publish_endpoint(&source, api_base);
    assert!(
        ai.config().is_some(),
        "production publisher accepted the fixture"
    );
    (service, Arc::clone(ai.as_ref()), source)
}

fn installed_context() -> (FamilyContext, ServeConfigSource) {
    let home = tempfile::tempdir().expect("isolated daemon home");
    let pool = Arc::new(
        crate::native_pools::build_serve("postgresql://test@127.0.0.1:9/gobby")
            .expect("unopened serve pool"),
    );
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    let source = install_generation(&mut extensions, &pool, home.path());
    let context = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.path().to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    (context, source)
}

fn publish_endpoint(source: &ServeConfigSource, api_base: &str) {
    publish_endpoints(source, &[(ENDPOINT, api_base)], None);
}

fn publish_endpoints(
    source: &ServeConfigSource,
    endpoints: &[(&str, &str)],
    configured_credential: Option<&str>,
) {
    let mut values = serde_json::Map::new();
    let mut candidates = Vec::new();
    for (name, api_base) in endpoints {
        let prefix = format!("ai.generation.endpoints.{name}");
        values.insert(format!("{prefix}.api_base"), json!(api_base));
        values.insert(format!("{prefix}.model"), json!(MODEL));
        values.insert(format!("{prefix}.protocol"), json!("openai-compatible"));
        candidates.push(format!("endpoint:{name}/{MODEL}"));
    }
    values.insert(
        "ai.generation.profile_defaults.feature_low".into(),
        json!(candidates),
    );
    if let Some(credential) = configured_credential {
        values.insert(
            format!("ai.generation.endpoints.{ENDPOINT}.api_key"),
            json!(credential),
        );
    }
    let active = ActiveState {
        revision: 1,
        document: serde_json::from_value(json!({
            "desired_values": {},
            "active_values": values,
            "desired_overrides": {},
            "pending_restart_keys": [],
            "failed_live_keys": {},
            "desired_bindings": {},
            "active_bindings": {},
        }))
        .expect("fixture active config"),
    };
    publish_ai_config(
        Some(active),
        "synthetic-fixture",
        &source.snapshots,
        &source.invalid,
    );
}

fn request() -> TextGenerationRequest {
    TextGenerationRequest {
        prompt: "Summarize a synthetic session.".into(),
        profile: Some("feature_low".into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn production_generation_reaches_granted_loopback() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    let (service, _, _source) = installed_service(&format!("http://{local}/v1"));
    let app = Router::new().route(
        "/v1/chat/completions",
        post(async |headers: HeaderMap, body: Bytes| {
            assert!(!headers.contains_key(header::AUTHORIZATION));
            let payload: Value = serde_json::from_slice(&body).expect("generation request JSON");
            assert_eq!(payload["model"], MODEL);
            (
                [(header::CONTENT_TYPE, "application/json")],
                json!({"choices": [{"message": {"content": ANSWER}}]}).to_string(),
            )
        }),
    );
    let result = timeout(FIXTURE_TIMEOUT, async {
        tokio::select! {
            result = service.generate_result(request()) => result,
            _ = axum::serve(listener, app) => panic!("the loopback fixture stopped early"),
        }
    })
    .await
    .expect("synthetic generation completed within the fixture budget");
    assert!(
        matches!(&result, Ok(reply) if reply.text == ANSWER),
        "the daemon-installed generation service must reach a granted keyless endpoint: {result:?}"
    );
}

#[tokio::test]
async fn production_generation_refuses_ungranted_origin() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    let (service, _, _source) = installed_service(&format!("https://{local}/v1"));
    let result = timeout(FIXTURE_TIMEOUT, service.generate_result(request()))
        .await
        .expect("the ungranted origin is refused within the fixture budget");
    assert!(
        matches!(&result, Err(GenerationError::Unavailable(_))),
        "TLS authority has no grant in this binding: {result:?}"
    );
    assert!(
        poll_fn(|cx| Poll::Ready(listener.poll_accept(cx)))
            .await
            .is_pending(),
        "the ungranted origin received no connection"
    );
}

#[tokio::test]
async fn production_generation_keeps_http_failure_classification() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    let (service, _, source) = installed_service(&format!("http://{local}/v1"));
    let app = Router::new().route(
        "/v1/chat/completions",
        post(async || StatusCode::BAD_GATEWAY),
    );
    timeout(FIXTURE_TIMEOUT, async {
        tokio::select! {
            () = async {
                for _ in 0..8 {
                    assert_eq!(
                        service.generate_result(request()).await,
                        Err(GenerationError::Failed("endpoint returned HTTP 502".into()))
                    );
                }
                assert!(matches!(
                    service.generate_result(request()).await,
                    Err(GenerationError::Failed(message)) if message.starts_with("circuit open")
                ));
                // Credential presence alone is enough to refuse the same HTTP grant.
                let base = format!("http://{local}/v1");
                for configured in ["$secret:synthetic-generation", ""] {
                    publish_endpoints(&source, &[(ENDPOINT, &base)], Some(configured));
                    assert!(matches!(
                        service.generate_result(request()).await,
                        Err(GenerationError::Unavailable(unavailable))
                            if unavailable.provider.as_deref() == Some("endpoint:synthetic-loopback")
                    ));
                }
                publish_endpoint(&source, &format!("https://{local}/v1"));
                assert!(matches!(
                    service.generate_result(request()).await,
                    Err(GenerationError::Unavailable(_))
                ));
            } => {}
            _ = axum::serve(listener, app) => panic!("the loopback fixture stopped early"),
        }
    })
    .await
    .expect("HTTP failures and subsequent authority refusal returned within the fixture budget");
}

#[tokio::test]
async fn all_refused_endpoints_stay_unavailable_across_repeated_requests() {
    let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let first_base = format!("https://{}/v1", first.local_addr().unwrap());
    let second_base = format!("https://{}/v1", second.local_addr().unwrap());
    let (service, _, source) = installed_service(&first_base);
    let alternate = "synthetic-alternate";
    publish_endpoints(
        &source,
        &[(ENDPOINT, &first_base), (alternate, &second_base)],
        None,
    );
    timeout(FIXTURE_TIMEOUT, async {
        for _ in 0..9 {
            let error = service.generate_result(request()).await.unwrap_err();
            let GenerationError::Unavailable(unavailable) = error else {
                panic!("expected unavailable after both endpoint grants were refused: {error:?}");
            };
            let message = unavailable.message();
            assert!(message.contains(ENDPOINT));
            assert!(message.contains(alternate));
        }
    })
    .await
    .expect("unavailable requests finished within the fixture budget");
    assert_no_connection(&first).await;
    assert_no_connection(&second).await;
}

#[tokio::test]
async fn generation_authority_checks_origin_credentials_and_snapshot() {
    let allowed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", allowed.local_addr().unwrap());
    let wrong_base = format!("http://{}/v1", other.local_addr().unwrap());
    let (_, state, source) = installed_service(&base);
    let snapshot = state.config().expect("active endpoint snapshot");
    let request = |base: &str, headers| HostRequest {
        method: Method::POST,
        url: format!("{base}/chat/completions"),
        headers,
        body: Bytes::new(),
        timeouts: HostTimeouts {
            connect: FIXTURE_TIMEOUT,
            read: FIXTURE_TIMEOUT,
        },
    };
    let auth = HeaderMap::from_iter([(header::AUTHORIZATION, "fixture".parse().unwrap())]);
    let refused = || GenerationTransportError::AuthorityRefused;
    let wrong_origin = GenerationTransportError::Hop(TransportError::Other(
        crate::ai_transport::REFUSED_DESTINATION.into(),
    ));
    for (origin, has_key, headers, expected) in [
        (wrong_base.as_str(), false, HeaderMap::new(), wrong_origin),
        (base.as_str(), true, HeaderMap::new(), refused()),
        (base.as_str(), false, auth, refused()),
    ] {
        let result = state
            .host()
            .send_generation(&snapshot, ENDPOINT, has_key, request(origin, headers))
            .await;
        assert_eq!(result.unwrap_err(), expected);
    }

    publish_endpoint(&source, &base);
    let result = state
        .host()
        .send_generation(&snapshot, ENDPOINT, false, request(&base, HeaderMap::new()))
        .await;
    assert_eq!(result.unwrap_err(), refused());
    assert_no_connection(&allowed).await;
    assert_no_connection(&other).await;
}

#[tokio::test]
async fn generation_cancels_exchange_when_its_snapshot_is_replaced() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (service, _, source) = installed_service(&base);
    let received = Arc::new(tokio::sync::Notify::new());
    let app = Router::new().route(
        "/v1/chat/completions",
        post({
            let received = Arc::clone(&received);
            async move || {
                received.notify_one();
                std::future::pending::<&'static str>().await
            }
        }),
    );
    let result = timeout(FIXTURE_TIMEOUT, async {
        tokio::select! {
            result = async {
                let (result, ()) = tokio::join!(service.generate_result(request()), async {
                    received.notified().await;
                    publish_endpoint(&source, &base);
                });
                result
            } => result,
            _ = axum::serve(listener, app) => panic!("the loopback fixture stopped early"),
        }
    })
    .await
    .expect("snapshot replacement cancels the exchange before any HTTP response");
    assert!(matches!(result, Err(GenerationError::Unavailable(_))));
}

async fn assert_no_connection(listener: &TcpListener) {
    assert!(
        poll_fn(|cx| Poll::Ready(listener.poll_accept(cx)))
            .await
            .is_pending(),
        "the refused request received no connection"
    );
}

/// A serving source the guard never drives: no driver runs, so neither method is called.
#[cfg(unix)]
struct UndrivenSource;

#[cfg(unix)]
impl crate::serve::embedding_generation::ServingSource for UndrivenSource {
    fn capture(
        &self,
    ) -> gobby_core::route_family::BoxFut<
        '_,
        Result<
            gobby_core::embedding_generation::EmbeddingServingBinding,
            gobby_core::embedding_generation::EmbeddingGenerationError,
        >,
    > {
        unreachable!("the guard starts no serving driver")
    }

    fn rebuild<'a>(
        &'a self,
        _: &'a gobby_core::embedding_generation::EmbeddingServingBinding,
    ) -> gobby_core::route_family::BoxFut<
        'a,
        Result<(), gobby_core::embedding_generation::EmbeddingGenerationError>,
    > {
        unreachable!("the guard starts no serving driver")
    }
}

/// Memory must find each handle under the key serve's own registration uses.
#[cfg(unix)]
#[tokio::test]
async fn memory_finds_the_handles_serve_registers() {
    use crate::serve::embedding_generation::ServingConsumer;

    let home = tempfile::tempdir().expect("isolated daemon home");
    let pool = Arc::new(
        crate::native_pools::build_serve("postgresql://test@127.0.0.1:9/gobby")
            .expect("unopened serve pool"),
    );
    let consumer = Arc::new(ServingConsumer::new(Arc::new(UndrivenSource)));
    let mut extensions = Extensions::new();
    let _source = install_generation(&mut extensions, &pool, home.path());
    extensions.insert_shared(Arc::clone(&consumer));
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let activation = [gobby_core::family::lifecycle::ActivationEntry {
        family: &gobby_memory::MEMORY,
        backend: gobby_core::bootstrap::RouteBackend::Native,
    }];
    let parts = crate::serve::install_mcp_runtime(
        ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool),
            config,
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        },
        &activation,
    )
    .await
    .expect("memory runtime installation");
    let context = FamilyContext::new(parts);

    let service = context
        .extension::<TextGenerationService>()
        .expect("serve's shared generation service");
    let found = gobby_memory::serve_handles::text_generation(&context)
        .expect("memory finds serve's generation service");
    assert!(Arc::ptr_eq(&service, &found));
    let graph = gobby_memory::serve_handles::graph_generation(&context)
        .expect("memory finds serve's graph extraction service");
    assert!(
        !Arc::ptr_eq(&service, &graph),
        "the general service starts no program, so graph extraction has its own"
    );
    let dream = context
        .extension::<gobby_memory::serve_handles::DreamGeneration>()
        .expect("memory finds serve's dream planner service");
    assert!(Arc::ptr_eq(&graph, &dream.0));
    let slot = gobby_memory::serve_handles::serving_slot(&context)
        .expect("memory finds serve's serving slot");
    assert!(Arc::ptr_eq(&consumer.slot(), &slot));
}
