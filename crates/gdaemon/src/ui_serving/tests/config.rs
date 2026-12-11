use std::path::Path;

use serde_json::{Map, Value, json};

use crate::ui_serving::config::{
    EffectiveUiMode, UiExposureMode, UiMode, UiSettings, effective_ui_host, is_loopback_bind_host,
    lan_dev_ui,
};

fn values(document: Value) -> Map<String, Value> {
    match document {
        Value::Object(map) => map,
        other => panic!("active values are an object, not {other}"),
    }
}

fn settings(host: &str, enabled: bool, mode: UiMode) -> UiSettings {
    UiSettings {
        enabled,
        mode,
        host: host.to_owned(),
        web_dir: None,
        exposure: UiExposureMode::Off,
    }
}

/// `UIConfig` defaults (`src/gobby/config/ui.py:86-92`) and `UiExposureConfig.mode`
/// (`src/gobby/config/app.py:155-158`).
#[test]
fn empty_values_take_python_defaults() {
    let read = UiSettings::from_values(&Map::new());
    assert_eq!(
        read,
        UiSettings {
            enabled: false,
            mode: UiMode::Auto,
            host: "localhost".to_owned(),
            web_dir: None,
            exposure: UiExposureMode::Off,
        }
    );
}

/// Explicit `ui.*` and `ui_exposure.mode` values are read as set. An empty `ui.web_dir`
/// is unset, as `find_web_dir`'s truthiness check treats it
/// (`src/gobby/cli/utils_ui.py:86-87`).
#[test]
fn explicit_values_read() {
    let read = UiSettings::from_values(&values(json!({
        "ui.enabled": true,
        "ui.mode": "dev",
        "ui.host": "0.0.0.0",
        "ui.web_dir": "/srv/gobby/web",
        "ui_exposure.mode": "tailnet",
    })));
    assert_eq!(
        read,
        UiSettings {
            enabled: true,
            mode: UiMode::Dev,
            host: "0.0.0.0".to_owned(),
            web_dir: Some("/srv/gobby/web".to_owned()),
            exposure: UiExposureMode::Tailnet,
        }
    );

    let production = UiSettings::from_values(&values(json!({
        "ui.mode": "production",
        "ui.web_dir": "",
    })));
    assert_eq!(production.mode, UiMode::Production);
    assert_eq!(production.web_dir, None, "an empty web_dir reads as unset");
}

/// `is_loopback_bind_host` (`src/gobby/config/ui.py:32-55`) casefolds, drops one
/// trailing dot and accepts `localhost` or a numeric loopback address, IPv4-mapped
/// included; it does not trim or unbracket. A `%` scope suffix on an IPv6 address is
/// accepted as `IPv6Address._split_scope_id` accepts it: split at the first `%`, the
/// scope non-empty and free of `%`, its contents otherwise unchecked; an IPv4 address
/// takes no scope. `ipaddress` refuses a `/` anywhere, the scope included.
/// `effective_ui_host`
/// (`src/gobby/config/ui.py:21-29`) swaps only an exact `localhost` UI host for a
/// non-loopback bind host. Each vector was read from Python.
#[test]
fn effective_host_vectors() {
    for (host, loopback) in [
        ("localhost", true),
        ("LOCALHOST", true),
        ("localhost.", true),
        ("localho\u{17f}t", true),
        ("127.0.0.1", true),
        ("127.8.9.10", true),
        ("127.0.0.1.", true),
        ("::1", true),
        ("::ffff:127.0.0.1", true),
        ("::1%0", true),
        ("::1%eth0", true),
        ("::1%EN0", true),
        ("::1%lo0.", true),
        ("::1%0..", true),
        ("::1%0 ", true),
        ("::1% x", true),
        ("::ffff:127.0.0.1%1", true),
        ("::2%0", false),
        ("fe80::1%en0", false),
        ("::1%", false),
        ("::1%.", false),
        ("::1%%0", false),
        ("::1%0%1", false),
        ("::1%x/64", false),
        ("::1%/", false),
        ("%0", false),
        ("127.0.0.1%0", false),
        ("[::1]%0", false),
        ("[::1%0]", false),
        ("[::1]", false),
        (" localhost", false),
        ("localhost..", false),
        ("0.0.0.0", false),
        ("192.168.1.5", false),
        ("example.com", false),
        ("", false),
    ] {
        assert_eq!(is_loopback_bind_host(host), loopback, "loopback {host:?}");
    }

    for (ui_host, bind_host, effective) in [
        ("localhost", "127.0.0.1", "localhost"),
        ("localhost", "::1", "localhost"),
        ("localhost", "localhost.", "localhost"),
        ("localhost", "0.0.0.0", "0.0.0.0"),
        ("localhost", "192.168.1.5", "192.168.1.5"),
        ("localhost", "example.com", "example.com"),
        ("localhost", "::1%0", "localhost"),
        ("localhost", "::1%eth0", "localhost"),
        ("localhost", "::1%", "::1%"),
        ("localhost", "::1%%0", "::1%%0"),
        ("localhost", "fe80::1%en0", "fe80::1%en0"),
        ("localhost", "127.0.0.1%0", "127.0.0.1%0"),
        ("::1%0", "0.0.0.0", "::1%0"),
        ("LOCALHOST", "0.0.0.0", "LOCALHOST"),
        ("localhost.", "0.0.0.0", "localhost."),
        ("0.0.0.0", "127.0.0.1", "0.0.0.0"),
        ("127.0.0.1", "0.0.0.0", "127.0.0.1"),
        ("vite.test", "127.0.0.1", "vite.test"),
    ] {
        assert_eq!(
            effective_ui_host(ui_host, bind_host),
            effective,
            "effective host for ui {ui_host:?} bind {bind_host:?}"
        );
    }
}

/// `resolve_ui_mode` (`src/gobby/cli/ui_mode.py:31-51`): `dev` is dev with or without
/// a source web dir, `production` is production, and `auto` is dev only when
/// `find_web_dir(require_source=True)` found a directory holding `package.json`
/// (`src/gobby/cli/utils_ui.py:77-84`). A dist-only directory is not found there, so it
/// arrives here as none.
#[test]
fn effective_mode_dev_auto_prod() {
    let source = Path::new("/srv/gobby/web");
    for (configured, found, effective) in [
        (UiMode::Dev, None, EffectiveUiMode::Dev),
        (UiMode::Dev, Some(source), EffectiveUiMode::Dev),
        (UiMode::Production, None, EffectiveUiMode::Production),
        (
            UiMode::Production,
            Some(source),
            EffectiveUiMode::Production,
        ),
        (UiMode::Auto, Some(source), EffectiveUiMode::Dev),
        (UiMode::Auto, None, EffectiveUiMode::Production),
    ] {
        assert_eq!(
            configured.effective(found),
            effective,
            "{configured:?} with source dir {found:?}"
        );
    }
}

/// `_login_client_id`'s `lan_dev_ui` (`src/gobby/servers/routes/auth.py:109-111`):
/// `not is_loopback_bind_host(effective_ui_host(ui.host, bind_host))`. The UI host is
/// swapped only when it is exactly `localhost`, and neither `ui.enabled` nor `ui.mode`
/// is read.
#[test]
fn lan_dev_ui_exact_localhost() {
    for (ui_host, bind_host, lan) in [
        ("localhost", "127.0.0.1", false),
        ("localhost", "0.0.0.0", true),
        ("LOCALHOST", "0.0.0.0", false),
        ("localhost.", "0.0.0.0", false),
        ("192.168.1.5", "127.0.0.1", true),
        ("127.0.0.1", "192.168.1.5", false),
        ("localhost", "::1%0", false),
        ("localhost", "::1%eth0", false),
        ("localhost", "::1%", true),
        ("localhost", "::1%%0", true),
        ("localhost", "fe80::1%en0", true),
        ("localhost", "127.0.0.1%0", true),
        ("::1%0", "0.0.0.0", false),
        ("fe80::1%en0", "127.0.0.1", true),
    ] {
        for enabled in [false, true] {
            for mode in [UiMode::Auto, UiMode::Production, UiMode::Dev] {
                assert_eq!(
                    lan_dev_ui(&settings(ui_host, enabled, mode), bind_host),
                    lan,
                    "ui {ui_host:?} bind {bind_host:?} enabled {enabled} mode {mode:?}"
                );
            }
        }
    }
}
