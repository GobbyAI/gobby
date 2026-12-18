use std::cell::RefCell;

use gobby_chat::runtime_health::{BackendHealth, HealthProbe, ManagedBackend, ProviderHealthState};

/// A synthetic host: the binaries on `PATH` and the Antigravity gate's answer.
#[derive(Default)]
struct Probe {
    on_path: RefCell<Vec<&'static str>>,
    agy_unsupported: RefCell<Option<String>>,
}

impl HealthProbe for Probe {
    fn on_path(&self, binary: &str) -> bool {
        self.on_path.borrow().contains(&binary)
    }

    fn agy_unsupported(&self) -> Option<String> {
        self.agy_unsupported.borrow().clone()
    }
}

fn health(available: bool, startup_error: Option<&str>) -> BackendHealth {
    BackendHealth {
        available,
        startup_error: startup_error.map(str::to_owned),
    }
}

const MANAGED: [(&str, ManagedBackend, &str); 4] = [
    (
        "codex",
        ManagedBackend::Codex,
        "codex CLI not found in PATH",
    ),
    ("grok", ManagedBackend::Grok, "Grok CLI not found in PATH"),
    (
        "droid",
        ManagedBackend::Droid,
        "droid CLI not found in PATH",
    ),
    ("agy", ManagedBackend::Agy, "agy CLI not found in PATH"),
];

#[test]
fn initial_health_matches_python_constructors() {
    let state = ProviderHealthState::default();
    let probe = Probe::default();
    assert_eq!(
        state.health("codex", &probe),
        health(false, Some("Codex app-server client not configured")),
    );
    for provider in ["grok", "droid", "agy"] {
        assert_eq!(
            state.health(provider, &probe),
            health(false, None),
            "{provider}"
        );
    }
}

#[test]
fn a_ready_start_makes_each_backend_available() {
    for (provider, backend, _) in MANAGED {
        let state = ProviderHealthState::default();
        state.started(backend, true);
        assert_eq!(
            state.health(provider, &Probe::default()),
            health(true, None),
            "{provider}",
        );
    }
}

#[test]
fn a_start_without_its_cli_names_the_cli() {
    for (provider, backend, missing) in MANAGED {
        let state = ProviderHealthState::default();
        state.started(backend, false);
        assert_eq!(
            state.health(provider, &Probe::default()),
            health(false, Some(missing)),
            "{provider}",
        );
    }
}

#[test]
fn codex_and_grok_keep_an_available_start_while_droid_and_agy_reprobe() {
    let state = ProviderHealthState::default();
    let probe = Probe::default();
    for (_, backend, _) in MANAGED {
        state.started(backend, true);
        state.started(backend, false);
    }
    assert_eq!(state.health("codex", &probe), health(true, None));
    assert_eq!(state.health("grok", &probe), health(true, None));
    assert_eq!(
        state.health("droid", &probe),
        health(false, Some("droid CLI not found in PATH")),
    );
    assert_eq!(
        state.health("agy", &probe),
        health(false, Some("agy CLI not found in PATH")),
    );
}

#[test]
fn a_stop_clears_the_latched_health() {
    for (provider, backend, _) in MANAGED {
        let state = ProviderHealthState::default();
        let probe = Probe::default();
        state.started(backend, true);
        assert_eq!(
            state.health(provider, &probe),
            health(true, None),
            "{provider}"
        );
        state.stopped(backend);
        assert_eq!(
            state.health(provider, &probe),
            health(false, None),
            "{provider}"
        );
    }
}

#[test]
fn claude_reads_path_on_every_call() {
    let state = ProviderHealthState::default();
    let probe = Probe::default();
    probe.on_path.borrow_mut().push("claude");
    assert_eq!(state.health("claude", &probe), health(true, None));
    probe.on_path.borrow_mut().clear();
    assert_eq!(
        state.health("claude", &probe),
        health(false, Some("claude CLI not found in PATH")),
    );
}

#[test]
fn the_agy_version_gate_runs_on_every_call() {
    let state = ProviderHealthState::default();
    let probe = Probe::default();
    state.started(ManagedBackend::Agy, true);
    *probe.agy_unsupported.borrow_mut() = Some("synthetic gate refusal".to_owned());
    assert_eq!(
        state.health("agy", &probe),
        health(false, Some("synthetic gate refusal")),
    );
    *probe.agy_unsupported.borrow_mut() = None;
    assert_eq!(state.health("agy", &probe), health(true, None));
}

#[test]
fn any_other_provider_reads_unknown() {
    let state = ProviderHealthState::default();
    let probe = Probe::default();
    for provider in ["synthetic-provider", "endpoint:synthetic", "Codex", ""] {
        assert_eq!(
            state.health(provider, &probe),
            health(false, Some("unknown")),
            "{provider:?}",
        );
    }
}
