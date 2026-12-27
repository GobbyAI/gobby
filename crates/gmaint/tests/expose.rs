//! Binding the datastores to a Tailscale address.
//!
//! `docker` and `tailscale` are scripts in the test's own directory, and the environment that
//! the code sees names only that directory, so no test can reach a real one.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_maintenance::expose::{
    Exposed, SharedEndpoints, endpoints, expose, validate_bind, validate_host,
};
use gobby_maintenance::services::environment::Hub;
use gobby_maintenance::services::{Services, lock};
use serde_json::{Value, json};
use tempfile::TempDir;

const TAILSCALE: &str = "100.64.0.7";
const HOST: &str = "hub.example.ts.net";
const COMPOSE: &str = "\
services:
  falkordb:
    restart: unless-stopped
    profiles: [falkordb, all]
  qdrant:
    restart: unless-stopped
    profiles: [qdrant, all]
  postgres:
    restart: unless-stopped
    profiles: [postgres, all]
";

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("mode");
}

struct Machine {
    root: TempDir,
    services: Services,
}

impl Machine {
    /// Each verb fails while the file `fail-` with its name has a line left; every failure takes
    /// one line away. `ps` lists a service from the first successful `up` to a successful `stop`,
    /// and with `running` from the beginning.
    fn new(running: bool) -> Self {
        let root = tempfile::tempdir().expect("root");
        let at = |name: &str| root.path().join(name);
        for directory in ["home/services", "assets/postgres-pgsearch", "bin"] {
            fs::create_dir_all(at(directory)).expect("directory");
        }
        fs::write(at("assets/docker-compose.services.yml"), COMPOSE).expect("template");
        fs::write(at("home/services/docker-compose.yml"), COMPOSE).expect("manifest");
        fs::write(
            at("assets/postgres-pgsearch/version.json"),
            r#"{"pg_search_version": "0.23.4", "pg_search_sha256": "abc"}"#,
        )
        .expect("version");
        let here = root.path().display();
        if running {
            fs::write(at("running"), "postgres\n").expect("state");
        }
        script(
            &at("bin/docker"),
            &format!(
                "for word in \"$@\"; do case \"$word\" in ps|up|stop) verb=$word; break;; esac; done\n\
                 echo \"$GOBBY_SERVICES_BIND_ADDRESS $verb\" >> '{here}/calls'\n\
                 if [ \"$verb\" = up ] && [ -e '{here}/hang' ]; then\n\
                   mv '{here}/hang' '{here}/hung'; sleep 300\n\
                 fi\n\
                 left='{here}/fail-'$verb\n\
                 if [ -s \"$left\" ]; then\n\
                   sed 1d \"$left\" > \"$left.next\"; mv \"$left.next\" \"$left\"\n\
                   echo \"no $verb\" >&2; exit 1\n\
                 fi\n\
                 case \"$verb\" in\n\
                   ps) echo \"$@\" > '{here}/ps'; cat '{here}/running' 2>/dev/null || :;;\n\
                   up) echo postgres > '{here}/running';;\n\
                   stop) rm -f '{here}/running';;\n\
                 esac"
            ),
        );
        script(
            &at("bin/tailscale"),
            &format!("echo \"$@\" >> '{here}/tailscale'\necho {TAILSCALE}\necho fd7a::1"),
        );
        let environment = ProviderEnvironment::from([(
            "PATH".into(),
            format!("{here}/bin:/usr/bin:/bin").into(),
        )]);
        let services = Services::new(at("home"), at("assets"), environment);
        let machine = Self { root, services };
        machine.write(&json!({
            "hub_backend": "postgres",
            "datastore_mode": "local",
            "hub": false,
            "files_home": "/srv/files",
            "services_bind_address": "127.0.0.1",
            "database_url": "postgresql://gobby:pg-pass-7f3a@127.0.0.1:60999/gobby_db",
        }));
        machine
    }

    fn at(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn write(&self, bootstrap: &Value) {
        let path = self.at("home/bootstrap.yaml");
        fs::write(&path, bootstrap.to_string()).expect("bootstrap");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("mode");
    }

    fn bootstrap(&self) -> Value {
        let text = fs::read_to_string(self.at("home/bootstrap.yaml")).expect("bootstrap");
        serde_yaml::from_str(&text).expect("YAML")
    }

    /// Each docker call: the bind address that it saw, and its verb.
    fn calls(&self) -> Vec<String> {
        let calls = fs::read_to_string(self.at("calls")).unwrap_or_default();
        calls.lines().map(str::to_owned).collect()
    }

    fn fail(&self, verb: &str, times: usize) {
        fs::write(self.at(&format!("fail-{verb}")), "once\n".repeat(times)).expect("failures");
    }

    /// Cancels once the `up` that the file `hang` asked for is running.
    async fn cancel_when_hung(&self, cancel: &CancelSignal) {
        let began = Instant::now();
        while !self.at("hung").exists() {
            assert!(began.elapsed() < Duration::from_secs(20), "no `up` runs");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel.cancel();
    }

    async fn expose(&self, hub: &FakeHub) -> Result<Exposed, String> {
        expose(&self.services, hub, TAILSCALE, HOST, &CancelSignal::new()).await
    }
}

struct FakeHub {
    home: PathBuf,
    refusal: Option<&'static str>,
    /// Cancelled when the schema is applied, which is after the first `up`.
    interrupt: Option<CancelSignal>,
    published: Mutex<Vec<String>>,
}

impl FakeHub {
    fn new(machine: &Machine) -> Self {
        Self {
            home: machine.at("home"),
            refusal: None,
            interrupt: None,
            published: Mutex::default(),
        }
    }

    fn published(&self) -> Vec<String> {
        self.published.lock().expect("published").clone()
    }
}

impl Hub for FakeHub {
    async fn apply_schema(&self, _require_owner: bool) -> Result<(), String> {
        if let Some(cancel) = &self.interrupt {
            cancel.cancel();
        }
        Ok(())
    }

    async fn settings(&self) -> Result<BTreeMap<String, Value>, String> {
        Ok(BTreeMap::from([
            (
                "databases.qdrant.url".into(),
                json!("http://127.0.0.1:6333"),
            ),
            (
                "databases.falkordb.password".into(),
                json!("$secret:falkordb_password"),
            ),
        ]))
    }

    async fn secret(&self, _name: &str) -> Result<Option<String>, String> {
        Ok(Some("falkor-pass-7f3a".into()))
    }
}

impl SharedEndpoints for FakeHub {
    async fn publish(&self, host: &str) -> Result<(), String> {
        // The services lock is held until the endpoints are stored.
        let cancel = CancelSignal::new();
        let other = lock::acquire(&self.home, "services stop", Duration::ZERO, &cancel).await;
        let error = other.err().expect("a second change must wait");
        assert!(error.contains("datastores expose"), "{error}");
        if let Some(refusal) = self.refusal {
            return Err(refusal.to_owned());
        }
        self.published
            .lock()
            .expect("published")
            .push(host.to_owned());
        Ok(())
    }
}

#[tokio::test]
async fn only_a_tailscale_address_is_bound() {
    const FOREIGN: &str =
        "--bind must be loopback or a concrete IPv4 address assigned to local Tailscale";
    const NO_ADDRESS: &str = "--bind must be an IPv4 address";
    let machine = Machine::new(false);
    let environment = &machine.services.environment;
    let cancel = CancelSignal::new();

    // Loopback asks nobody.
    let bind = validate_bind(" 127.0.0.2 ", environment, &cancel).await;
    assert_eq!(bind.map(|bind| bind.to_string()), Ok("127.0.0.2".into()));
    assert!(!machine.at("tailscale").exists());
    let bind = validate_bind(TAILSCALE, environment, &cancel).await;
    assert_eq!(bind.map(|bind| bind.to_string()), Ok(TAILSCALE.into()));
    assert_eq!(
        fs::read_to_string(machine.at("tailscale")).expect("the call"),
        "ip -4\n"
    );

    for (value, expected) in [
        ("100.64.0.8", FOREIGN),
        ("192.168.1.4", FOREIGN),
        ("8.8.8.8", FOREIGN),
        ("0.0.0.0", "--bind cannot use wildcard address 0.0.0.0"),
        ("::1", "--bind accepts IPv4 only"),
        ("fd7a::1", "--bind accepts IPv4 only"),
        ("localhost", NO_ADDRESS),
        ("127.0.0.01", NO_ADDRESS),
        ("", NO_ADDRESS),
    ] {
        let refused = validate_bind(value, environment, &cancel).await;
        assert_eq!(refused, Err(expected.to_owned()), "{value:?}");
        let hub = FakeHub::new(&machine);
        let refused = expose(&machine.services, &hub, value, HOST, &cancel).await;
        assert_eq!(refused, Err(expected.to_owned()), "{value:?}");
    }

    // A tailscale that fails, hangs or is missing names no address.
    let tailscale = machine.at("bin/tailscale");
    script(&tailscale, &format!("echo {TAILSCALE}\nexit 1"));
    let refused = validate_bind(TAILSCALE, environment, &cancel).await;
    assert_eq!(refused, Err(FOREIGN.to_owned()));
    script(&tailscale, &format!("echo {TAILSCALE}\nexec sleep 60"));
    let started = Instant::now();
    let refused = validate_bind(TAILSCALE, environment, &cancel).await;
    assert_eq!(refused, Err(FOREIGN.to_owned()));
    assert!(started.elapsed() < Duration::from_secs(20));
    fs::remove_file(&tailscale).expect("remove");
    let refused = validate_bind(TAILSCALE, environment, &cancel).await;
    assert_eq!(refused, Err(FOREIGN.to_owned()));

    assert!(
        machine.calls().is_empty(),
        "a refused address started docker"
    );
    assert_eq!(machine.bootstrap()["services_bind_address"], "127.0.0.1");
}

#[tokio::test]
async fn only_a_dns_name_is_published() {
    const INVALID: &str = "--host is not a valid DNS name";
    const NOT_CONCRETE: &str = "--host must be a concrete DNS name";
    const ADDRESS: &str = "--host must be a DNS name, not an IP address";
    for (value, expected) in [
        (" Hub.Example.TS.net. ", HOST),
        ("hub", "hub"),
        ("b\u{fc}cher.example", "xn--bcher-kva.example"),
    ] {
        assert_eq!(validate_host(value), Ok(expected.to_owned()), "{value:?}");
    }
    let long_label = format!("{}.example", "a".repeat(64));
    let long_name = ["a".repeat(60).as_str(); 5].join(".");
    for (value, expected) in [
        ("", NOT_CONCRETE),
        (".", NOT_CONCRETE),
        ("*.example", NOT_CONCRETE),
        ("10.0.0.1", ADDRESS),
        ("::1", ADDRESS),
        ("a..b", INVALID),
        ("-a.example", INVALID),
        ("a_b.example", INVALID),
        ("a b", INVALID),
        ("a/b", INVALID),
        ("a:1", INVALID),
        ("user@a", INVALID),
        (&long_label, INVALID),
        (&long_name, INVALID),
    ] {
        assert_eq!(validate_host(value), Err(expected.to_owned()), "{value:?}");
    }

    let machine = Machine::new(false);
    let hub = FakeHub::new(&machine);
    let cancel = CancelSignal::new();
    let refused = expose(&machine.services, &hub, "127.0.0.1", "*", &cancel).await;
    assert_eq!(refused, Err(NOT_CONCRETE.to_owned()));
    assert!(machine.calls().is_empty(), "a refused name started docker");
}

#[test]
fn the_endpoints_keep_the_stored_port() {
    let expected = |port: u16| {
        Ok([
            ("databases.published_host", HOST.to_owned()),
            ("databases.qdrant.url", format!("http://{HOST}:{port}")),
            ("databases.falkordb.host", HOST.to_owned()),
        ])
    };
    assert_eq!(endpoints(HOST, None), expected(6333));
    assert_eq!(endpoints(HOST, Some(&Value::Null)), expected(6333));
    assert_eq!(endpoints(HOST, Some(&json!(7333))), expected(7333));
    assert_eq!(endpoints(HOST, Some(&json!("7333"))), expected(7333));
    for port in [json!(true), json!(0), json!(65536), json!("x"), json!(1.5)] {
        assert_eq!(
            endpoints(HOST, Some(&port)),
            Err("stored datastore port is invalid".to_owned()),
            "{port}"
        );
    }
}

#[tokio::test]
async fn the_services_are_bound_and_then_published() {
    let machine = Machine::new(true);
    let hub = FakeHub::new(&machine);
    let before = machine.bootstrap();

    let exposed = machine.expose(&hub).await.expect("exposed");
    assert_eq!(exposed.bind.to_string(), TAILSCALE);
    assert_eq!(exposed.host, HOST);
    assert_eq!(hub.published(), [HOST]);

    let mut expected = before;
    expected["services_bind_address"] = json!(TAILSCALE);
    expected["hub"] = json!(true);
    assert!(machine.bootstrap() == expected, "the bootstrap file");
    let mode = fs::metadata(machine.at("home/bootstrap.yaml"))
        .expect("bootstrap")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(
        machine.calls(),
        [
            "127.0.0.1 ps".to_owned(),
            format!("{TAILSCALE} up"),
            format!("{TAILSCALE} up"),
        ]
    );
    let manifest = machine.at("home/services/docker-compose.yml");
    assert_eq!(
        fs::read_to_string(machine.at("ps")).expect("the snapshot"),
        format!(
            "compose -f {} ps --status running --services\n",
            manifest.display()
        )
    );

    // The lock is free again.
    let cancel = CancelSignal::new();
    let next = lock::acquire(&machine.at("home"), "next", Duration::ZERO, &cancel).await;
    drop(next.expect("the lock"));
}

#[tokio::test]
async fn a_failure_restores_the_services() {
    const STAGING: &str = "Exposure staging failed: Docker compose up failed: no up";
    const RUNNING: &str = "prior bind and running compose state restored";
    const STOPPED: &str = "prior bind and stopped compose state restored";
    for (running, failing, refusal, expected, after) in [
        (
            true,
            &[("up", 1)][..],
            None,
            format!("{STAGING}; {RUNNING}"),
            &["100.64.0.7 up", "127.0.0.1 up", "127.0.0.1 up"][..],
        ),
        (
            false,
            &[("up", 1)],
            None,
            format!("{STAGING}; {STOPPED}"),
            &["100.64.0.7 up", "127.0.0.1 stop"],
        ),
        (
            false,
            &[("up", 1), ("stop", 1)],
            None,
            format!("{STAGING}; prior bind restored; compose was already stopped"),
            &["100.64.0.7 up", "127.0.0.1 stop", "127.0.0.1 ps"],
        ),
        (
            false,
            &[("stop", 1)],
            Some("the hub is unavailable"),
            "Endpoint publication failed: the hub is unavailable; prior bind restored; rollback \
             failed to stop the datastores: Docker compose stop failed: no stop"
                .to_owned(),
            &[
                "100.64.0.7 up",
                "100.64.0.7 up",
                "127.0.0.1 stop",
                "127.0.0.1 ps",
            ],
        ),
        (
            true,
            &[("up", 2)],
            None,
            format!(
                "{STAGING}; rollback failed to restart prior compose state: \
                 Docker compose up failed: no up"
            ),
            &["100.64.0.7 up", "127.0.0.1 up"],
        ),
        (
            true,
            &[],
            Some("the hub is unavailable"),
            format!("Endpoint publication failed: the hub is unavailable; {RUNNING}"),
            &[
                "100.64.0.7 up",
                "100.64.0.7 up",
                "127.0.0.1 up",
                "127.0.0.1 up",
            ],
        ),
        (
            false,
            &[],
            Some("the hub is unavailable"),
            format!("Endpoint publication failed: the hub is unavailable; {STOPPED}"),
            &["100.64.0.7 up", "100.64.0.7 up", "127.0.0.1 stop"],
        ),
    ] {
        let machine = Machine::new(running);
        for (verb, times) in failing {
            machine.fail(verb, *times);
        }
        let mut hub = FakeHub::new(&machine);
        hub.refusal = refusal;
        let before = machine.bootstrap();

        let error = machine.expose(&hub).await.expect_err("a failure");
        assert_eq!(error.replace('\n', ""), expected);
        assert!(machine.bootstrap() == before, "{expected}");
        assert!(hub.published().is_empty(), "{expected}");
        let calls = machine.calls();
        assert_eq!(calls[0], "127.0.0.1 ps", "{expected}");
        assert_eq!(calls[1..], *after, "{expected}");
    }
}

/// The rollback needs the earlier state, so an exposure does not begin without it.
#[tokio::test]
async fn an_unknown_earlier_state_changes_nothing() {
    for running in [true, false] {
        let machine = Machine::new(running);
        machine.fail("ps", 1);
        let hub = FakeHub::new(&machine);
        let before = machine.bootstrap();
        assert_eq!(
            machine.expose(&hub).await,
            Err(
                "Could not tell whether the datastores are running, so nothing was changed: \
                 Docker compose ps failed: no ps\n"
                    .to_owned()
            )
        );
        assert!(machine.bootstrap() == before, "the bootstrap file changed");
        assert!(hub.published().is_empty());
        assert_eq!(machine.calls(), ["127.0.0.1 ps"]);
    }
}

#[tokio::test]
async fn an_interrupted_exposure_is_undone() {
    // Interrupted while the first `up` runs, and between the first and the second.
    for hangs in [true, false] {
        for (running, restored, after) in [
            (
                true,
                "running",
                &["100.64.0.7 up", "127.0.0.1 up", "127.0.0.1 up"][..],
            ),
            (false, "stopped", &["100.64.0.7 up", "127.0.0.1 stop"]),
        ] {
            let machine = Machine::new(running);
            let mut hub = FakeHub::new(&machine);
            let cancel = CancelSignal::new();
            if hangs {
                fs::write(machine.at("hang"), "").expect("hang");
            } else {
                hub.interrupt = Some(cancel.clone());
            }
            let before = machine.bootstrap();
            let interrupt = async {
                if hangs {
                    machine.cancel_when_hung(&cancel).await;
                }
            };
            let exposure = expose(&machine.services, &hub, TAILSCALE, HOST, &cancel);
            let (result, ()) = tokio::join!(exposure, interrupt);
            assert_eq!(
                result,
                Err(format!(
                    "Exposure staging failed: Docker compose up was interrupted; \
                     prior bind and {restored} compose state restored"
                ))
            );
            assert!(machine.bootstrap() == before, "the bootstrap file changed");
            assert!(hub.published().is_empty(), "{hangs} {running}");
            assert_eq!(machine.calls()[1..], *after, "{hangs} {running}");
            let free = CancelSignal::new();
            let next = lock::acquire(&machine.at("home"), "next", Duration::ZERO, &free).await;
            drop(next.expect("the lock"));
        }
    }

    // Interrupted while another change holds the lock.
    let machine = Machine::new(true);
    let hub = FakeHub::new(&machine);
    let before = machine.bootstrap();
    let cancel = CancelSignal::new();
    let held = lock::acquire(&machine.at("home"), "other", Duration::ZERO, &cancel).await;
    cancel.cancel();
    let refused = expose(&machine.services, &hub, "127.0.0.1", HOST, &cancel).await;
    assert_eq!(
        refused,
        Err("Interrupted while waiting for the managed-services lock".to_owned())
    );
    assert!(machine.bootstrap() == before, "the bootstrap file changed");
    assert!(machine.calls().is_empty());
    drop(held.expect("the lock"));
}

#[tokio::test]
async fn an_irregular_bootstrap_is_refused() {
    let machine = Machine::new(true);
    let hub = FakeHub::new(&machine);
    let path = machine.at("home/bootstrap.yaml");
    let target = machine.at("target.yaml");
    let refusal = Err("bootstrap.yaml must be a regular file".to_owned());
    fs::rename(&path, &target).expect("target");
    let original = fs::read(&target).expect("target");
    std::os::unix::fs::symlink(&target, &path).expect("symlink");
    assert_eq!(machine.expose(&hub).await, refusal);
    assert_eq!(fs::read_link(&path).expect("the link"), target);
    assert!(fs::read(&target).expect("target") == original);

    fs::remove_file(&path).expect("remove");
    fs::create_dir(&path).expect("directory");
    assert_eq!(machine.expose(&hub).await, refusal);
    assert!(machine.calls().is_empty());
}

#[tokio::test]
async fn a_remote_hub_is_not_exposed() {
    let machine = Machine::new(false);
    let remote = json!({
        "datastore_mode": "remote",
        "hub_daemon_url": "http://hub.invalid:60887",
    });
    machine.write(&remote);
    let hub = FakeHub::new(&machine);
    assert_eq!(
        machine.expose(&hub).await,
        Err("datastores expose runs only on the local hub".to_owned())
    );
    assert_eq!(machine.bootstrap(), remote);
    assert!(machine.calls().is_empty());
}
