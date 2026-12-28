//! What a launched provider CLI gets for a generation endpoint.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

const FIXTURE: &str = "endpoint:fixture";
const KEY_VARIABLE: &str = "GOBBY_CODEX_ENDPOINT_API_KEY";

async fn launch(rig: &Rig, provider: &str) -> Result<LaunchEndpoint, &'static str> {
    let idle = Box::pin(async { false });
    prepare_launch(&rig.state, provider, FIXTURE, false, idle)
        .await
        .map(|endpoint| endpoint.expect("an endpoint selector"))
}

/// The same launch for an agent on another machine.
async fn launch_elsewhere(rig: &Rig, provider: &str) -> Result<LaunchEndpoint, &'static str> {
    let unasked = Box::pin(async { panic!("the hub's local model is not concerned") });
    prepare_launch(&rig.state, provider, FIXTURE, true, unasked)
        .await
        .map(|endpoint| endpoint.expect("an endpoint selector"))
}

/// The error of a launch that must be refused.
async fn refusal(rig: &Rig, provider: &str) -> &'static str {
    launch(rig, provider).await.expect_err("a refused launch")
}

#[tokio::test]
async fn a_plain_model_launches_without_an_endpoint() {
    let rig = rig("lmstudio", "wanted", &[]);
    let idle = || Box::pin(async { false });
    let plain = prepare_launch(&rig.state, "claude", "opus", false, idle()).await;
    assert!(matches!(plain, Ok(None)));
    let removed = prepare_launch(&rig.state, "claude", "local", false, idle()).await;
    assert_eq!(removed.err(), Some(REMOVED));
    assert!(rig.log().is_empty());
}

/// There a loopback address is another server than the one the hub reaches.
#[tokio::test]
async fn a_loopback_server_of_another_machine_is_not_asked() {
    for protocol in ["vllm", "lmstudio", "ollama"] {
        // The hub's own server neither serves nor loaded the model.
        let named = rig(protocol, "absent", &[]).loaded(&["other"]);
        for provider in ["claude", "codex"] {
            let endpoint = launch_elsewhere(&named, provider).await.unwrap();
            assert_eq!(endpoint.model, "absent", "{provider} {protocol}");
            assert!(endpoint.is_local);
        }
        assert!(named.log().is_empty(), "{protocol}");
        let auto = rig(protocol, "auto", &[]).loaded(&["other"]);
        let refused = launch_elsewhere(&auto, "claude").await;
        assert_eq!(refused.err(), Some(AUTO_ELSEWHERE), "{protocol}");
        assert!(auto.log().is_empty(), "{protocol}");
    }
}

#[tokio::test]
async fn a_shared_server_is_asked_for_another_machine_too() {
    let rig = rig("vllm", "auto", &[("api_base", SHARED)]);
    rig.host.server().models = vec!["served"];
    let endpoint = launch_elsewhere(&rig, "claude").await.unwrap();
    assert_eq!(endpoint.model, "served");
    assert!(!endpoint.is_local && !rig.log().is_empty());
}

#[tokio::test]
async fn every_provider_but_codex_gets_the_address_and_the_key() {
    for provider in ["claude", "droid", "grok"] {
        for protocol in PROTOCOLS {
            for key in [Some(KEY), None] {
                let extra: Vec<_> = key.map(|key| ("api_key", key)).into_iter().collect();
                let rig = rig(protocol, "wanted", &extra).loaded(&["wanted"]);
                let endpoint = launch(&rig, provider).await.unwrap();
                assert_eq!(endpoint.model, "wanted", "{provider} {protocol}");
                assert_eq!(endpoint.api_base.as_deref(), Some(ORIGIN));
                assert_eq!(endpoint.api_token.as_deref(), key);
                assert!(endpoint.is_local);
                // The address itself names the host.
                assert_eq!(endpoint.sandbox_host, None);
                assert!(endpoint.codex_config_overrides.is_empty());
                assert!(endpoint.child_env.is_empty());
            }
        }
    }
}

/// Codex's own entries for Ollama and LM Studio know only their local addresses.
#[tokio::test]
async fn codex_reaches_a_model_server_through_overrides_without_the_key() {
    for (protocol, title) in [
        ("vllm", "vLLM"),
        ("lmstudio", "LM Studio"),
        ("ollama", "Ollama"),
    ] {
        let entry = format!("model_providers.gobby-{protocol}-fixture");
        let keyed = [
            format!(r#"model_provider="gobby-{protocol}-fixture""#),
            r#"model="wanted""#.to_owned(),
            format!(r#"{entry}.name="{title} (fixture)""#),
            format!(r#"{entry}.base_url="http://127.0.0.1:9123/v1""#),
            format!(r#"{entry}.env_key="GOBBY_CODEX_ENDPOINT_API_KEY""#),
            format!(r#"{entry}.wire_api="responses""#),
            r#"shell_environment_policy.exclude=["GOBBY_CODEX_ENDPOINT_API_KEY"]"#.to_owned(),
            "features.shell_snapshot=false".to_owned(),
        ];
        // With or without the version, the address names it once.
        for base in [ORIGIN.to_owned(), format!("{ORIGIN}/v1")] {
            let extra = [("api_base", base.as_str()), ("api_key", KEY)];
            let rig = rig(protocol, "wanted", &extra).loaded(&["wanted"]);
            let endpoint = launch(&rig, "codex").await.unwrap();
            assert_eq!(endpoint.model, "wanted");
            assert_eq!(endpoint.codex_config_overrides, keyed);
            assert_eq!(
                endpoint.child_env,
                BTreeMap::from([(KEY_VARIABLE.to_owned(), KEY.to_owned())])
            );
            assert!(endpoint.is_local);
            assert_eq!((endpoint.api_base, endpoint.api_token), (None, None));
            assert_eq!(endpoint.sandbox_host.as_deref(), Some("127.0.0.1"));
        }
        let rig = rig(protocol, "wanted", &[]).loaded(&["wanted"]);
        let endpoint = launch(&rig, "codex").await.unwrap();
        let keyless: Vec<_> = keyed
            .into_iter()
            .filter(|line| !line.contains(KEY_VARIABLE))
            .collect();
        assert_eq!(endpoint.codex_config_overrides, keyless);
        assert!(endpoint.child_env.is_empty());
    }
}

/// The hub's server at the address that another machine reaches it by.
#[tokio::test]
async fn codex_on_another_machine_gets_the_address_of_a_shared_server() {
    for protocol in ["lmstudio", "ollama"] {
        let rig = rig(protocol, "auto", &[("api_base", SHARED)]).loaded(&["other"]);
        let endpoint = launch_elsewhere(&rig, "codex").await.unwrap();
        assert_eq!(endpoint.model, "other", "the loaded model, not `auto`");
        let entry = format!("model_providers.gobby-{protocol}-fixture");
        let address = format!(r#"{entry}.base_url="{SHARED}/v1""#);
        assert!(endpoint.codex_config_overrides.contains(&address));
        assert_eq!(
            endpoint.sandbox_host.as_deref(),
            Some("models.example.test")
        );
    }
}

#[tokio::test]
async fn a_responses_endpoint_serves_codex_alone() {
    let base = "https://models.example.test/v1";
    let own = [
        ("api_base", base),
        ("wire_api", "responses"),
        ("api_key", KEY),
    ];
    let rig = self::rig("openai-compatible", "wanted", &own);
    let endpoint = launch(&rig, "codex").await.unwrap();
    assert_eq!(endpoint.model, "wanted");
    assert_eq!(
        endpoint.codex_config_overrides,
        [
            r#"model_provider="gobby_endpoint_fixture""#,
            r#"model="wanted""#,
            r#"model_providers.gobby_endpoint_fixture.name="Fixture""#,
            r#"model_providers.gobby_endpoint_fixture.base_url="https://models.example.test/v1""#,
            r#"model_providers.gobby_endpoint_fixture.env_key="GOBBY_CODEX_ENDPOINT_API_KEY""#,
            r#"model_providers.gobby_endpoint_fixture.wire_api="responses""#,
            r#"shell_environment_policy.exclude=["GOBBY_CODEX_ENDPOINT_API_KEY"]"#,
            "features.shell_snapshot=false",
        ]
    );
    assert_eq!(
        endpoint.child_env.get(KEY_VARIABLE).map(String::as_str),
        Some(KEY)
    );
    assert!(!endpoint.is_local && endpoint.route.is_none());
    assert_eq!((endpoint.api_base, endpoint.api_token), (None, None));
    assert_eq!(
        endpoint.sandbox_host.as_deref(),
        Some("models.example.test")
    );
    assert_eq!(refusal(&rig, "claude").await, RESPONSES);
    // Codex reads the key from its variable, so an endpoint without one cannot start.
    let keyless = self::rig("openai-compatible", "wanted", &own[..2]);
    assert_eq!(refusal(&keyless, "codex").await, CREDENTIAL);
    assert!(rig.log().is_empty() && keyless.log().is_empty());
}

#[tokio::test]
async fn codex_refuses_a_generic_endpoint() {
    let rig = rig("openai-compatible", "wanted", &[]);
    assert_eq!(refusal(&rig, "codex").await, CODEX_PROTOCOL);
    assert!(rig.log().is_empty());
}

#[tokio::test]
async fn running_local_agents_keep_their_model() {
    for protocol in ["lmstudio", "ollama"] {
        let [list, unload, load] = swap(protocol);
        // What is loaded, whether agents run, how often that is asked, and the requests.
        type Case = (
            &'static [&'static str],
            bool,
            usize,
            &'static [usize],
            Option<&'static str>,
        );
        let cases: [Case; 4] = [
            (&["other", "wanted"], true, 0, &[0], None),
            (&["other"], true, 1, &[0], Some(BUSY)),
            (&["other"], false, 1, &[0, 1, 2], None),
            // Nothing is taken away from anyone.
            (&[], true, 0, &[0, 2], None),
        ];
        for (loaded, busy, asked, sent, error) in cases {
            let rig = rig(protocol, "wanted", &[]).loaded(loaded);
            let asks = AtomicUsize::new(0);
            let running = Box::pin(async {
                asks.fetch_add(1, Ordering::SeqCst);
                busy
            });
            let answer = prepare_launch(&rig.state, "claude", FIXTURE, false, running).await;
            match error {
                Some(error) => assert_eq!(answer.err(), Some(error)),
                None => assert_eq!(answer.unwrap().expect("an endpoint").model, "wanted"),
            }
            assert_eq!(asks.load(Ordering::SeqCst), asked, "{protocol} {loaded:?}");
            let requests: Vec<_> = sent.iter().map(|&at| [list, unload, load][at]).collect();
            assert_eq!(rig.log(), requests, "{protocol} {loaded:?} {busy}");
        }
    }
}

#[tokio::test]
async fn an_endpoint_elsewhere_is_not_local() {
    let base = "https://models.example.test/v1";
    let rig = rig("openai-compatible", "wanted", &[("api_base", base)]);
    let endpoint = launch(&rig, "claude").await.unwrap();
    assert_eq!(endpoint.api_base.as_deref(), Some(base));
    assert!(!endpoint.is_local && endpoint.route.is_none());
}

#[tokio::test]
async fn debug_shows_no_address_or_key_of_a_launch() {
    let rig = rig("vllm", "wanted", &[("api_key", KEY)]);
    for provider in ["claude", "codex"] {
        let text = format!("{:?}", launch(&rig, provider).await.unwrap());
        assert!(text.contains("wanted"));
        assert!(!text.contains(KEY) && !text.contains("127.0.0.1"));
    }
}
