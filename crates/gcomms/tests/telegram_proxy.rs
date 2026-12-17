//! Proxy address vectors. `fixtures/telegram_proxy.json` holds `proxy_url` settings with what
//! Python's `resolve_telegram_proxy_url` answered, and accepted addresses with where `httpx`
//! connects for them.

use gobby_comms::adapter::SecretLookup;
use gobby_comms::telegram_http::{TelegramHttp, TelegramHttpError, proxy_target};
use gobby_comms::telegram_proxy::resolve_telegram_proxy_url;
use serde_json::{Map, Value, json};

struct Secrets(Map<String, Value>);

impl SecretLookup for Secrets {
    fn resolve(&self, name: &str) -> Option<String> {
        self.0.get(name)?.as_str().map(str::to_owned)
    }
}

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/telegram_proxy.json")).expect("fixture")
}

#[test]
fn proxy_settings_resolve_as_in_python() {
    let fixture = fixture();
    let secrets = Secrets(fixture["secrets"].as_object().expect("secrets").clone());
    let cases = fixture["resolve"].as_array().expect("cases");
    assert_eq!(cases.len(), 41);
    for case in cases {
        let answer = match resolve_telegram_proxy_url(case.get("value"), &secrets) {
            Ok(url) => json!({"name": case["name"], "value": case["value"], "url": url}),
            Err(error) => {
                json!({"name": case["name"], "value": case["value"], "error": error.to_string()})
            }
        };
        assert_eq!(&answer, case);
    }
    assert_eq!(resolve_telegram_proxy_url(None, &secrets), Ok(None));
}

#[test]
fn the_client_connects_to_the_proxy_python_connects_to() {
    let fixture = fixture();
    let cases = fixture["targets"].as_array().expect("cases");
    assert_eq!(cases.len(), 7);
    for case in cases {
        let address = case["url"].as_str().expect("url");
        let target = proxy_target(address).expect(address);
        // `socks5h` is the scheme that leaves the host lookup to the proxy.
        let scheme = if case["socks"] == true {
            "socks5h"
        } else {
            "http"
        };
        assert_eq!(target.scheme(), scheme, "{address}");
        assert_eq!(target.host_str(), case["host"].as_str(), "{address}");
        assert_eq!(
            target.port_or_known_default().map(u64::from),
            case["port"].as_u64(),
            "{address}"
        );
        let auth = (!target.username().is_empty()).then(|| {
            json!([
                target.username(),
                target.password().unwrap_or_default().replace("%40", "@")
            ])
        });
        assert_eq!(json!(auth), case["auth"], "{address}");
    }
}

#[test]
fn an_unusable_proxy_is_refused_without_repeating_it() {
    for address in [
        "http://user:hunter2@proxy.test:port",
        "socks5://user:hunter2@proxy.test:99999",
    ] {
        let error = TelegramHttp::new("http://127.0.0.1:9", "123:fake-token", Some(address))
            .err()
            .expect(address);
        assert_eq!(error, TelegramHttpError::Proxy, "{address}");
        assert!(!format!("{error} {error:?}").contains("hunter2"));
    }
}
