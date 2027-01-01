//! Starting and stopping the managed compose services.
//!
//! `docker` is always a script in the test's own directory, and the environment that the
//! services see names only that directory, so no test can reach a real docker.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::future::poll_fn;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Mutex;
use std::task::Poll;
use std::time::{Duration, Instant};

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use gobby_maintenance::services::environment::{Hub, Profile};
use gobby_maintenance::services::{Services, lock};
use rustix::process::{Pid, test_kill_process};
use serde_json::{Value, json};
use tempfile::TempDir;

const POSTGRES_PASSWORD: &str = "pg p@ss/word";
const POSTGRES_PASSWORD_ENCODED: &str = "pg%20p%40ss%2Fword";
const FALKOR_PASSWORD: &str = "falkor-pass-7f3a";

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

/// A home with a private bootstrap, a deployed manifest and a fake docker.
struct Machine {
    root: TempDir,
    services: Services,
}

impl Machine {
    /// `script` is the body of the fake docker, after it recorded its arguments.
    fn new(script: &str) -> Self {
        let root = tempfile::tempdir().expect("root");
        let home = root.path().join("home");
        let assets = root.path().join("assets");
        let bin = root.path().join("bin");
        for directory in [
            &home.join("services"),
            &assets.join("postgres-pgsearch"),
            &bin,
        ] {
            fs::create_dir_all(directory).expect("directory");
        }
        fs::write(assets.join("docker-compose.services.yml"), COMPOSE).expect("template");
        fs::write(home.join("services/docker-compose.yml"), COMPOSE).expect("manifest");
        fs::write(
            assets.join("postgres-pgsearch/version.json"),
            r#"{"pg_search_version": "0.23.4", "pg_search_sha256": "abc"}"#,
        )
        .expect("version");
        let docker = bin.join("docker");
        fs::write(
            &docker,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\n{script}\n",
                root.path().join("calls").display()
            ),
        )
        .expect("docker");
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).expect("mode");

        let environment = ProviderEnvironment::from([(
            "PATH".into(),
            format!("{}:/usr/bin:/bin", bin.display()).into(),
        )]);
        let machine = Self {
            services: Services::new(home, assets, environment),
            root,
        };
        machine.bootstrap(&format!(
            "files_home: /srv/files\ndatabase_url: \
             postgresql://gobby:{POSTGRES_PASSWORD_ENCODED}@127.0.0.1:60999/gobby_db\n"
        ));
        machine
    }

    fn bootstrap(&self, text: &str) {
        let path = self.services.home.join("bootstrap.yaml");
        fs::write(&path, text).expect("bootstrap");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("mode");
    }

    fn manifest(&self) -> PathBuf {
        self.services.home.join("services/docker-compose.yml")
    }

    fn set(&mut self, name: &str, value: &str) {
        self.services.environment.insert(name.into(), value.into());
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.root.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    async fn start(&self, hub: &FakeHub) -> Result<String, String> {
        self.services.start(hub, true, &CancelSignal::new()).await
    }

    async fn stop(&self) -> Result<(), String> {
        self.services.stop(&CancelSignal::new()).await
    }
}

struct FakeHub {
    settings: BTreeMap<String, Value>,
    secret: Option<String>,
    schema: Result<(), String>,
    events: Mutex<Vec<&'static str>>,
}

impl FakeHub {
    fn new() -> Self {
        Self {
            settings: BTreeMap::from([
                (
                    "databases.qdrant.url".into(),
                    json!("http://127.0.0.1:6333"),
                ),
                (
                    "databases.falkordb.password".into(),
                    json!("$secret:falkordb_password"),
                ),
            ]),
            secret: Some(FALKOR_PASSWORD.into()),
            schema: Ok(()),
            events: Mutex::default(),
        }
    }

    fn with(mut self, key: &str, value: Value) -> Self {
        self.settings.insert(key.into(), value);
        self
    }

    fn event(&self, name: &'static str) {
        self.events.lock().expect("events").push(name);
    }
}

impl Hub for FakeHub {
    async fn apply_schema(&self, require_owner: bool) -> Result<(), String> {
        assert!(require_owner, "the start path must own the migration");
        self.event("schema");
        self.schema.clone()
    }

    async fn settings(&self) -> Result<BTreeMap<String, Value>, String> {
        self.event("settings");
        Ok(self.settings.clone())
    }

    async fn secret(&self, name: &str) -> Result<Option<String>, String> {
        assert_eq!(name, "falkordb_password");
        Ok(self.secret.clone())
    }
}

#[tokio::test]
async fn compose_commands_match_python() {
    let machine = Machine::new("exit 0");
    let hub = FakeHub::new();
    let file = machine.manifest().display().to_string();

    assert_eq!(
        machine.start(&hub).await.as_deref(),
        Ok("Docker services started")
    );
    machine.stop().await.expect("stop");

    let up = "up -d --remove-orphans --wait";
    let every = "--profile postgres --profile qdrant --profile falkordb";
    assert_eq!(
        machine.calls(),
        [
            format!("compose -f {file} --profile postgres {up}"),
            format!("compose -f {file} {every} {up}"),
            format!("compose -f {file} {every} stop"),
        ]
    );
    // PostgreSQL runs before the contract is applied, and the contract before its first reader.
    assert_eq!(*hub.events.lock().expect("events"), ["schema", "settings"]);
}

#[tokio::test]
async fn a_start_that_cannot_finish_names_its_cause() {
    let unreachable = || {
        let mut hub = FakeHub::new();
        hub.schema = Err("hub is unreachable".into());
        hub
    };
    let no_secret = || {
        let mut hub = FakeHub::new();
        hub.secret = None;
        hub
    };
    // The docker script, the hub and the expected text. Each fails after the first compose run.
    let cases = [
        (
            "echo unhealthy >&2; exit 1",
            FakeHub::new(),
            "Docker compose up failed: unhealthy",
        ),
        (
            "exit 0",
            unreachable(),
            "Could not apply the hub schema contract: hub is unreachable",
        ),
        (
            "exit 0",
            no_secret(),
            "FalkorDB SecretStore entry 'falkordb_password' is missing",
        ),
        (
            "exit 0",
            FakeHub::new().with("databases.falkordb.password", json!("plain-text-value")),
            "databases.falkordb.password must be a SecretStore reference",
        ),
        (
            "exit 0",
            FakeHub::new().with("databases.qdrant.url", Value::Null),
            "Qdrant config is required",
        ),
        (
            "exit 0",
            FakeHub::new().with("databases.qdrant.port", json!(true)),
            "databases.qdrant.port must be a valid TCP port",
        ),
        (
            "exit 0",
            FakeHub::new().with("databases.falkordb.port", json!(70000)),
            "databases.falkordb.port must be between 1 and 65535",
        ),
    ];
    for (script, hub, expected) in cases {
        let machine = Machine::new(script);
        let error = machine.start(&hub).await.expect_err(expected);
        assert!(error.contains(expected), "{error}");
        assert!(!error.contains("plain-text-value"), "{error}");
        assert_eq!(machine.calls().len(), 1, "{expected}");
    }

    // Refusals before any docker process.
    let missing = Machine::new("exit 0");
    fs::remove_file(missing.manifest()).expect("remove");
    let error = missing.start(&FakeHub::new()).await.expect_err("manifest");
    assert!(error.starts_with("Compose file is missing: "), "{error}");
    assert!(missing.stop().await.is_err());

    let incomplete = Machine::new("exit 0");
    fs::write(
        incomplete
            .services
            .assets
            .join("docker-compose.services.yml"),
        COMPOSE.replace("falkordb, all", "all"),
    )
    .expect("template");
    let error = incomplete
        .start(&FakeHub::new())
        .await
        .expect_err("profile");
    assert_eq!(error, "Compose file is missing required profiles: falkordb");

    let mut unavailable = Machine::new("exit 0");
    unavailable.set("PATH", "/nonexistent");
    let error = unavailable
        .start(&FakeHub::new())
        .await
        .expect_err("docker");
    assert!(
        error.starts_with("Docker executable is unavailable"),
        "{error}"
    );

    let open = Machine::new("exit 0");
    fs::set_permissions(
        open.services.home.join("bootstrap.yaml"),
        fs::Permissions::from_mode(0o644),
    )
    .expect("mode");
    let error = open.start(&FakeHub::new()).await.expect_err("mode");
    assert!(error.contains("permissions must be 0600"), "{error}");
    for machine in [missing, incomplete, unavailable, open] {
        assert!(machine.calls().is_empty());
    }
}

#[tokio::test]
async fn a_remote_datastore_is_left_to_its_hub() {
    let machine = Machine::new("exit 0");
    machine.bootstrap(
        "datastore_mode: remote\nhub_daemon_url: https://hub.example.test:60887\n\
         database_url: postgresql://gobby:secret-word@hub.example.test:5432/gobby\n",
    );
    assert_eq!(
        machine.start(&FakeHub::new()).await.as_deref(),
        Ok("Remote datastore mode: using shared services at hub.example.test")
    );
    let error = machine.stop().await.expect_err("remote stop");
    assert!(
        error.contains("compose management runs on the hub"),
        "{error}"
    );
    assert!(machine.calls().is_empty());
}

#[tokio::test]
async fn the_manifest_is_refreshed_and_keeps_a_disabled_restart_policy() {
    let machine = Machine::new("exit 0");
    let disabled = COMPOSE.replace("unless-stopped", "\"no\"");
    let deployed = || fs::read_to_string(machine.manifest()).expect("manifest");
    fs::write(
        machine.manifest(),
        format!("{disabled}# an older manifest\n"),
    )
    .expect("manifest");
    machine.start(&FakeHub::new()).await.expect("start");
    assert_eq!(deployed(), disabled);

    // One service with the default policy is not that customization.
    fs::write(
        machine.manifest(),
        disabled.replacen("\"no\"", "unless-stopped", 1),
    )
    .expect("manifest");
    machine.start(&FakeHub::new()).await.expect("start");
    assert_eq!(deployed(), COMPOSE);
}

#[tokio::test]
async fn restart_policy_is_persisted_before_updating_docker()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let home = root.path().canonicalize()?;
    let services = home.join("services");
    fs::create_dir(&services)?;
    let manifest = services.join("docker-compose.yml");
    fs::write(&manifest, COMPOSE)?;
    fs::write(services.join("docker-compose.services.yml"), COMPOSE)?;
    let bootstrap = home.join("bootstrap.yaml");
    let local = format!(
        "files_home: {}\ndatabase_url: postgresql://example:synthetic-policy-secret@127.0.0.1:1/example\n",
        home.display()
    );
    fs::write(&bootstrap, local)?;
    fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600))?;

    let docker = home.join("docker");
    fs::write(
        &docker,
        r#"#!/bin/sh
test "$#" = 6 && test "$1" = update && test "$2" = --restart &&
    test "$4" = gobby-postgres && test "$5" = services-falkordb-1 &&
    test "$6" = services-qdrant-1 || exit 95
case "$3" in
    no) pattern='restart: "no"' ;;
    unless-stopped) pattern='restart: unless-stopped' ;;
    *) exit 96 ;;
esac
count=0
while IFS= read -r line; do
    case "$line" in *"$pattern") count=$((count + 1)) ;; esac
done < docker-compose.yml
test "$count" = 3 || exit 97
printf '%s' "$3" > applied
if test -f refuse; then
    printf '%s\n' 'stdout fallback'
    if test ! -f only-stdout; then
        printf '%s\n' 'managed container unavailable: synthetic-policy-secret' >&2
    fi
    exit 19
fi
"#,
    )?;
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o700))?;
    let environment = ProviderEnvironment::from([("PATH".into(), home.as_os_str().into())]);
    let installer = Services::new(home, services.clone(), environment);
    let cancel = CancelSignal::new();

    installer.set_restart_policy(false, &cancel).await?;
    assert_eq!(
        fs::read_to_string(&manifest)?,
        COMPOSE.replace("unless-stopped", "\"no\"")
    );
    assert_eq!(fs::read_to_string(services.join("applied"))?, "no");

    fs::write(services.join("refuse"), [])?;
    let error = installer
        .set_restart_policy(true, &cancel)
        .await
        .expect_err("the fake Docker update must fail");
    assert!(error.contains("19"), "{error}");
    assert!(error.contains("managed container unavailable"), "{error}");
    assert!(!error.contains("synthetic-policy-secret"));
    assert!(!error.contains("stdout fallback"));
    assert_eq!(fs::read_to_string(&manifest)?, COMPOSE);
    assert_eq!(
        fs::read_to_string(services.join("applied"))?,
        "unless-stopped"
    );

    fs::write(services.join("only-stdout"), [])?;
    let error = installer
        .set_restart_policy(true, &cancel)
        .await
        .expect_err("the fake Docker update must still fail");
    assert!(error.contains("stdout fallback"), "{error}");

    fs::write(
        &bootstrap,
        "datastore_mode: remote\nhub_daemon_url: https://hub.example.test:60887\n",
    )?;
    fs::remove_file(services.join("applied"))?;
    let error = installer
        .set_restart_policy(false, &cancel)
        .await
        .expect_err("a remote datastore must refuse local policy changes");
    assert!(error.contains("local hub"), "{error}");
    assert_eq!(fs::read_to_string(manifest)?, COMPOSE);
    assert!(!services.join("applied").exists());
    Ok(())
}

#[tokio::test]
async fn the_lock_names_its_holder() {
    let home = tempfile::tempdir().expect("home");
    let cancel = CancelSignal::new();
    let held = lock::acquire(home.path(), "services stop", Duration::ZERO, &cancel)
        .await
        .expect("first holder");
    let path = home.path().join("managed-services.lock");
    let mode = fs::metadata(&path).expect("lock").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    let error = lock::acquire(
        home.path(),
        "services start",
        Duration::from_millis(200),
        &cancel,
    )
    .await
    .err()
    .expect("the lock is held");
    assert!(
        error.starts_with("Timed out after 0.2s waiting for managed-services lock; holder: "),
        "{error}"
    );
    assert!(
        error.contains("\"operation\": \"services stop\""),
        "{error}"
    );
    assert!(
        error.contains(&format!("\"pid\": {}", std::process::id())),
        "{error}"
    );

    // A waiter gets the lock when the holder ends, and the holder leaves no name behind.
    let next = lock::acquire(
        home.path(),
        "services start",
        Duration::from_secs(10),
        &cancel,
    );
    tokio::pin!(next);
    poll_fn(|cx| {
        assert!(
            next.as_mut().poll(cx).is_pending(),
            "the holder still owns the lock"
        );
        Poll::Ready(())
    })
    .await;
    drop(held);
    drop(next.await.expect("the next holder"));
    assert_eq!(fs::read_to_string(&path).expect("lock"), "");
}

#[tokio::test]
async fn passwords_stay_in_the_child_environment() {
    let first = Machine::new(
        "printf 'GOBBY_POSTGRES_PASSWORD=%s\\n' \"$GOBBY_POSTGRES_PASSWORD\" >&2; exit 1",
    );
    let hub = FakeHub::new();
    let first_error = first.start(&hub).await.expect_err("compose fails");
    assert!(
        first_error.contains("GOBBY_POSTGRES_PASSWORD="),
        "{first_error}"
    );
    let stop_error = first.stop().await.expect_err("stop fails");

    let full = Machine::new(
        r#"
case "$*" in
    *falkordb*)
        printf 'GOBBY_FALKORDB_PASSWORD=%s\n' "$GOBBY_FALKORDB_PASSWORD" >&2
        printf '%s\n' \
            "GOBBY_POSTGRES_PASSWORD=$GOBBY_POSTGRES_PASSWORD" \
            "GOBBY_FALKORDB_PASSWORD=$GOBBY_FALKORDB_PASSWORD" \
            "GOBBY_POSTGRES_USER=$GOBBY_POSTGRES_USER" \
            "GOBBY_POSTGRES_DB=$GOBBY_POSTGRES_DB" \
            "GOBBY_POSTGRES_PORT=$GOBBY_POSTGRES_PORT" \
            "GOBBY_QDRANT_HTTP_PORT=$GOBBY_QDRANT_HTTP_PORT" \
            "GOBBY_QDRANT_GRPC_PORT=$GOBBY_QDRANT_GRPC_PORT" \
            "GOBBY_FALKORDB_HOST=$GOBBY_FALKORDB_HOST" \
            "GOBBY_FALKORDB_PORT=$GOBBY_FALKORDB_PORT" \
            "GOBBY_PG_SEARCH_VERSION=$GOBBY_PG_SEARCH_VERSION" \
            "GOBBY_PG_SEARCH_SHA256=$GOBBY_PG_SEARCH_SHA256" \
            "GOBBY_SERVICES_BIND_ADDRESS=$GOBBY_SERVICES_BIND_ADDRESS" \
            "GOBBY_FILES_HOME=$GOBBY_FILES_HOME" > seen
        exit 1
        ;;
esac
"#,
    );
    let full_error = full.start(&hub).await.expect_err("the full run fails");
    assert!(
        full_error.contains("GOBBY_FALKORDB_PASSWORD="),
        "{full_error}"
    );

    let seen = fs::read_to_string(full.services.home.join("services/seen")).expect("environment");
    for expected in [
        format!("GOBBY_POSTGRES_PASSWORD={POSTGRES_PASSWORD}"),
        format!("GOBBY_FALKORDB_PASSWORD={FALKOR_PASSWORD}"),
        "GOBBY_POSTGRES_USER=gobby".into(),
        "GOBBY_POSTGRES_DB=gobby_db".into(),
        "GOBBY_POSTGRES_PORT=60999".into(),
        "GOBBY_QDRANT_HTTP_PORT=6333".into(),
        "GOBBY_QDRANT_GRPC_PORT=6334".into(),
        "GOBBY_FALKORDB_HOST=127.0.0.1".into(),
        "GOBBY_FALKORDB_PORT=16379".into(),
        "GOBBY_PG_SEARCH_VERSION=0.23.4".into(),
        "GOBBY_PG_SEARCH_SHA256=abc".into(),
        "GOBBY_SERVICES_BIND_ADDRESS=127.0.0.1".into(),
        "GOBBY_FILES_HOME=/srv/files".into(),
    ] {
        assert!(
            seen.lines().any(|line| line == expected),
            "missing {expected}"
        );
    }
    // Only the last 64 KiB are kept, and here they begin inside the password.
    let long = Machine::new(
        "printf '%s\\n' \"$GOBBY_POSTGRES_PASSWORD\" >&2\n\
         head -c 65530 /dev/zero | tr '\\0' x >&2\nexit 1",
    );
    let long_error = long.start(&hub).await.expect_err("compose fails");
    assert!(
        long_error.ends_with(&"x".repeat(65_530)),
        "the rest of the output stays"
    );
    assert!(!long_error.contains("word"), "a part of the password shows");

    let arguments = [first.calls(), full.calls()].concat().join("\n");
    for text in [&first_error, &stop_error, &full_error, &arguments] {
        for password in [
            POSTGRES_PASSWORD,
            POSTGRES_PASSWORD_ENCODED,
            FALKOR_PASSWORD,
        ] {
            assert!(!text.contains(password), "{text}");
        }
    }
}

#[tokio::test]
async fn test_protection_refuses_docker() {
    for (protect, allow, runs) in [
        ("1", None, false),
        ("unknown", None, false),
        ("1", Some("no"), false),
        ("1", Some(" 1"), false),
        ("1", Some("true "), false),
        ("1", Some("yes\n"), false),
        ("1", Some("TRUE"), true),
        (" off ", None, true),
    ] {
        let mut machine = Machine::new("exit 0");
        machine.set("GOBBY_TEST_PROTECT", protect);
        if let Some(allow) = allow {
            machine.set("GOBBY_TEST_ALLOW_DOCKER", allow);
        }
        let start = machine.start(&FakeHub::new()).await;
        let stop = machine.stop().await;
        let refusal = machine.services.refusal().await.expect("no containers");
        assert_eq!(start.is_ok(), runs, "{protect}: {start:?}");
        assert_eq!(stop.is_ok(), runs, "{protect}: {stop:?}");
        assert_eq!(!machine.calls().is_empty(), runs, "{protect}");
        assert_eq!(
            refusal.contains("GOBBY_TEST_PROTECT blocks"),
            !runs,
            "{refusal}"
        );
    }
}

#[tokio::test]
async fn a_hung_compose_group_is_ended() {
    // The plugin is a child of the docker command, as compose is of the real one.
    let script = "sleep 300 &\necho $! > \"$PWD/plugin\"\nwait";
    for interrupted in [false, true] {
        let mut machine = Machine::new(script);
        machine.services.limits.up = Duration::from_secs(if interrupted { 60 } else { 1 });
        let plugin = machine.services.home.join("services/plugin");
        let cancel = CancelSignal::new();
        let hub = FakeHub::new();
        let began = Instant::now();
        let interrupt = async {
            if interrupted {
                let mut readiness = tokio::time::interval(Duration::from_millis(20));
                while !fs::read_to_string(&plugin).is_ok_and(|pid| pid.ends_with('\n')) {
                    assert!(began.elapsed() < Duration::from_secs(30), "no plugin");
                    readiness.tick().await;
                }
                cancel.cancel();
            }
        };
        let (result, ()) = tokio::join!(machine.services.start(&hub, true, &cancel), interrupt);
        let expected = if interrupted {
            "Docker compose up was interrupted"
        } else {
            "Docker compose up timed out after 1s"
        };
        assert_eq!(result.expect_err("compose hangs"), expected);
        assert!(began.elapsed() < Duration::from_secs(30));

        let pid: i32 = fs::read_to_string(&plugin)
            .expect("the plugin started")
            .trim()
            .parse()
            .expect("pid");
        let pid = Pid::from_raw(pid).expect("pid");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut reaping = tokio::time::interval(Duration::from_millis(20));
        while test_kill_process(pid).is_ok() {
            assert!(Instant::now() < deadline, "the plugin outlived its run");
            reaping.tick().await;
        }
    }
}

#[tokio::test]
async fn an_unhealthy_service_is_named_without_docker_text() {
    const RESTART: &str = "`gobby restart --docker` restarts them";
    let healthy = |service: &str| format!("{service}\\trunning\\tUp 2 hours (healthy)\\n");
    let others = [healthy("postgres"), healthy("falkordb")].concat();
    let every = format!("{others}{}", healthy("qdrant"));
    let cases = [
        (format!("printf '{every}'"), None),
        (
            format!("printf '{others}'"),
            Some(format!(
                "managed services are not healthy: qdrant (no container). {RESTART}"
            )),
        ),
        (
            format!("printf '{others}qdrant\\texited\\tExited (137) 3 minutes ago\\n'"),
            Some(format!(
                "managed services are not healthy: qdrant (Exited (137) 3 minutes ago). {RESTART}"
            )),
        ),
        (
            format!("printf '{every}{}'", healthy("qdrant")),
            Some("docker lists more than one qdrant service container".into()),
        ),
        (
            // The end of this answer alone would be healthy: its duplicate row is cut off.
            format!(
                "printf '{}'\nhead -c 70000 /dev/zero | tr '\\0' x\nprintf '\\n{every}'",
                healthy("qdrant")
            ),
            Some("the docker service health check gave too much output".into()),
        ),
        (
            "echo synthetic-credential".into(),
            Some("the docker service health check gave an unreadable line".into()),
        ),
        (
            "echo synthetic-credential >&2; exit 125".into(),
            Some("the docker service health check failed: exit status 125".into()),
        ),
        (
            "sleep 60".into(),
            Some("the docker service health check timed out after 1 seconds".into()),
        ),
    ];
    for (script, expected) in cases {
        let mut machine = Machine::new(&script);
        if script.starts_with("sleep") {
            machine.services.limits.query = Duration::from_secs(1);
        }
        assert_eq!(machine.services.refusal().await, expected, "{script}");
    }

    let mut machine = Machine::new("exit 0");
    machine.set("PATH", "/nonexistent");
    assert_eq!(
        machine.services.refusal().await.as_deref(),
        Some("the docker service health check could not run: FileNotFoundError")
    );
}

#[tokio::test]
async fn the_environment_check_reads_the_hub_only_when_it_must() {
    let machine = Machine::new("exit 0");
    let hub = FakeHub::new();
    machine
        .services
        .check_environment(&hub, &[Profile::Postgres])
        .await
        .expect("postgres needs no hub");
    assert!(hub.events.lock().expect("events").is_empty());
    machine
        .services
        .check_environment(&hub, &Profile::ALL)
        .await
        .expect("every profile");
    assert_eq!(*hub.events.lock().expect("events"), ["settings"]);

    for (database_url, expected) in [
        ("", "must define a PostgreSQL database_url"),
        (
            "database_url: postgresql://gobby@127.0.0.1/gobby\n",
            "is missing PostgreSQL password, port;",
        ),
        (
            "database_url: mysql://gobby:hidden-word@127.0.0.1:1/gobby\n",
            "must use postgresql://",
        ),
        (
            "database_url: \"unclosed hidden-word\n",
            "bootstrap.yaml is not valid YAML",
        ),
        // Valid YAML that the first and then the second bootstrap parser refuses.
        (
            "hub: \"postgresql://gobby:hidden-word@127.0.0.1:1/gobby\"\n",
            "hub must be a boolean",
        ),
        (
            "database_url: [\"postgresql://gobby:hidden-word@127.0.0.1:1/gobby\"]\n",
            "a database, daemon address or front_door field is invalid",
        ),
        (
            "front_door:\n  \"postgresql://gobby:hidden-word@127.0.0.1:1/gobby\": 1\n",
            "a database, daemon address or front_door field is invalid",
        ),
    ] {
        machine.bootstrap(&format!("files_home: /srv/files\n{database_url}"));
        let error = machine
            .services
            .check_environment(&hub, &[Profile::Postgres])
            .await
            .expect_err(expected);
        assert!(error.contains(expected), "{error}");
        assert!(!error.contains("hidden-word"), "{error}");
    }
    assert!(machine.calls().is_empty());
}
