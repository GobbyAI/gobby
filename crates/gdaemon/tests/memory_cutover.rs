//! Memory activation readiness (memory-family 8.2.3): a compare window establishes the memory
//! family's readiness only with an ordinary passed case, no failing or unwaived skipped case,
//! no unknown or stale waiver citation, and a waived case for every memory inventory entry.
//! The inventory is the embedded manifest's `memory.*` entries, the one source of truth that
//! `tests/contracts/test_memory_corpus.py` holds equal to the recorded waiver baselines.
//! The `cutover` module covers the switch itself (8.2.1).

use gobby_daemon::front_door::compare::{
    CompareLog, Outcome, Record, Report, Unready, WaiverRef, log_path, report,
};
use gobby_daemon::front_door::waivers::WaiverManifest;

const FAMILY: &str = "memory";
/// The recorded memory waiver baselines (`WAIVER_BASELINES` in
/// `tests/contracts/memory_waivers.py`); the plan's other eight inventory rows cannot record.
const RECORDED_WAIVERS: usize = 56;

fn manifest() -> WaiverManifest {
    WaiverManifest::embedded().expect("the embedded waiver manifest parses")
}

fn case(ts: i64, family: &str, outcome: Outcome) -> Record {
    Record {
        ts,
        family: family.to_owned(),
        method: "GET".to_owned(),
        path: "/api/memories".to_owned(),
        outcome,
        native_status: Some(200),
        proxied_status: Some(200),
        detail: None,
        waiver: None,
        ledger_key: None,
    }
}

/// A route template with each `{name}` segment filled, so the path is one the template covers.
fn concrete(template: &str) -> String {
    template
        .split('/')
        .map(|segment| {
            if segment.starts_with('{') && segment.ends_with('}') {
                "x1"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// A waived memory case on the waiver's own surface, citing its manifest decision.
fn waived(ts: i64, manifest: &WaiverManifest, id: &str) -> Record {
    let entry = manifest
        .get(id)
        .expect("an inventory waiver is in the manifest");
    let mut record = case(ts, FAMILY, Outcome::Waived);
    match entry.surface.strip_prefix("HTTP ") {
        Some(rest) => {
            let (method, template) = rest.split_once(' ').expect("an HTTP surface");
            record.method = method.to_owned();
            record.path = concrete(template);
        }
        None => {
            record.method = "POST".to_owned();
            record.path = "/mcp".to_owned();
            record.ledger_key = Some(entry.surface.clone());
        }
    }
    record.waiver = Some(WaiverRef {
        id: id.to_owned(),
        decision: entry.decision.clone(),
    });
    record
}

fn window(records: &[Record]) -> anyhow::Result<Report> {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    for record in records {
        log.append(record);
    }
    report(&log_path(home.path()), None, &manifest())
}

/// One passed case and a waived case for every memory inventory entry.
fn covered(manifest: &WaiverManifest) -> Vec<Record> {
    let mut records = vec![case(1, FAMILY, Outcome::Match)];
    for (index, id) in manifest.family_inventory(FAMILY).enumerate() {
        records.push(waived(10 + index as i64, manifest, id));
    }
    records
}

#[test]
fn waiver_readiness_gates_memory_activation() {
    let manifest = manifest();
    let inventory: Vec<&str> = manifest.family_inventory(FAMILY).collect();
    assert_eq!(
        inventory.len(),
        RECORDED_WAIVERS,
        "the manifest carries every recorded memory waiver"
    );
    assert!(inventory.iter().all(|id| id.starts_with("memory.")));

    // An ordinary passed case and every inventory entry waived: ready.
    let ready = window(&covered(&manifest)).expect("a covered window");
    assert_eq!(ready.family_readiness(FAMILY, &manifest), Ok(()));

    // Zero passed: every entry waived and nothing matched.
    let waived_only: Vec<Record> = covered(&manifest).into_iter().skip(1).collect();
    let zero_passed = window(&waived_only).expect("a waived-only window");
    assert_eq!(
        zero_passed.family_readiness(FAMILY, &manifest),
        Err(Unready::NoPassedCase)
    );

    // All skipped.
    let all_skipped = window(&[
        case(1, FAMILY, Outcome::Skipped),
        case(2, FAMILY, Outcome::Skipped),
    ])
    .expect("a skipped window");
    assert_eq!(
        all_skipped.family_readiness(FAMILY, &manifest),
        Err(Unready::Failing(Outcome::Skipped))
    );

    // An unwaived skipped case beside a fully covered window.
    let mut skipped = covered(&manifest);
    skipped.push(case(500, FAMILY, Outcome::Skipped));
    let unwaived_skipped = window(&skipped).expect("a window with a skipped case");
    assert_eq!(
        unwaived_skipped.family_readiness(FAMILY, &manifest),
        Err(Unready::Failing(Outcome::Skipped))
    );

    // An inventory entry with no waived case.
    let mut partial = covered(&manifest);
    let dropped = partial.pop().expect("a waived case");
    let missing = dropped.waiver.expect("its waiver").id;
    let uncovered = window(&partial).expect("a partial window");
    assert_eq!(
        uncovered.family_readiness(FAMILY, &manifest),
        Err(Unready::Uncovered(missing))
    );

    // An unknown waiver citation refuses the window.
    let first = inventory[0];
    let mut unknown = waived(2, &manifest, first);
    unknown.waiver = Some(WaiverRef {
        id: "memory.http-list.unknown-behaviour".to_owned(),
        decision: ".gobby/plans/memory-family.md#1.1".to_owned(),
    });
    let error = window(&[case(1, FAMILY, Outcome::Match), unknown]).expect_err("an unknown waiver");
    assert!(
        error.to_string().contains("is not in the manifest"),
        "{error}"
    );

    // A stale citation: the manifest records another decision.
    let mut stale_decision = waived(2, &manifest, first);
    if let Some(waiver) = stale_decision.waiver.as_mut() {
        waiver.decision = "#1".to_owned();
    }
    let error =
        window(&[case(1, FAMILY, Outcome::Match), stale_decision]).expect_err("a stale decision");
    assert!(
        error.to_string().contains("but the manifest records"),
        "{error}"
    );

    // A stale citation: the case is not the waiver's surface.
    let mut stale_surface = waived(2, &manifest, "memory.http-list.internal-error-redaction");
    stale_surface.path = "/api/memories/stats/extra".to_owned();
    let error =
        window(&[case(1, FAMILY, Outcome::Match), stale_surface]).expect_err("a stale surface");
    assert!(error.to_string().contains("is not waiver"), "{error}");

    // Readiness is scoped: another family's diff neither blocks memory nor is excused globally.
    let mut mixed = covered(&manifest);
    mixed.push(case(600, "tasks", Outcome::Diff));
    let scoped = window(&mixed).expect("a mixed window");
    assert_eq!(scoped.family_readiness(FAMILY, &manifest), Ok(()));
    assert!(
        !scoped.passes(),
        "the global verdict still counts every family"
    );
}

#[test]
fn failing_outcomes_and_unstable_cases_decide_readiness() {
    let manifest = manifest();
    for failing in [Outcome::Diff, Outcome::NativeError, Outcome::Mismatch] {
        let mut records = covered(&manifest);
        records.push(case(500, FAMILY, failing));
        let failed = window(&records).expect("a window with a failing case");
        assert_eq!(
            failed.family_readiness(FAMILY, &manifest),
            Err(Unready::Failing(failing))
        );
    }

    // An empty window has no passed case.
    let empty = window(&[]).expect("an empty window");
    assert_eq!(
        empty.family_readiness(FAMILY, &manifest),
        Err(Unready::NoPassedCase)
    );

    // Unstable is neither a pass nor a failure.
    let unstable_only = window(&[case(1, FAMILY, Outcome::Unstable)]).expect("an unstable window");
    assert_eq!(
        unstable_only.family_readiness(FAMILY, &manifest),
        Err(Unready::NoPassedCase)
    );
    let mut records = covered(&manifest);
    records.push(case(500, FAMILY, Outcome::Unstable));
    let unstable_beside = window(&records).expect("a covered window with an unstable case");
    assert_eq!(unstable_beside.family_readiness(FAMILY, &manifest), Ok(()));
}

/// The real admin family name; its waiver ids are spelled `admin-lifecycle.*`.
const ADMIN_FAMILY: &str = "admin_lifecycle";
const ADMIN_WAIVER: &str = "admin-lifecycle.restart.already-restarting";

/// A waived case on the admin restart surface, recorded under `family`.
fn admin_waived(ts: i64, manifest: &WaiverManifest, family: &str) -> Record {
    let entry = manifest
        .get(ADMIN_WAIVER)
        .expect("the admin waiver stays in the manifest");
    let mut admin = case(ts, family, Outcome::Waived);
    admin.method = "POST".to_owned();
    admin.path = "/api/admin/restart".to_owned();
    admin.waiver = Some(WaiverRef {
        id: ADMIN_WAIVER.to_owned(),
        decision: entry.decision.clone(),
    });
    admin
}

#[test]
fn waiver_citations_stay_inside_their_family() {
    let manifest = manifest();

    // A memory record citing another family's waiver is refused.
    let borrowed = admin_waived(2, &manifest, FAMILY);
    let error = window(&[case(1, FAMILY, Outcome::Match), borrowed])
        .expect_err("a memory record citing an admin waiver");
    assert!(
        error
            .to_string()
            .contains("cites a waiver of another family"),
        "{error}"
    );

    // Another family's record citing a memory waiver is refused.
    let first = manifest
        .family_inventory(FAMILY)
        .next()
        .expect("a memory inventory entry");
    let mut foreign = waived(2, &manifest, first);
    foreign.family = "tasks".to_owned();
    let error = window(&[case(1, "tasks", Outcome::Match), foreign])
        .expect_err("a tasks record citing a memory waiver");
    assert!(
        error
            .to_string()
            .contains("cites a waiver of another family"),
        "{error}"
    );
}

#[test]
fn other_families_keep_their_readiness_verdict() {
    let manifest = manifest();
    // `admin_lifecycle` owns `admin-lifecycle.*`: '_' in a family reads as '-' in a waiver id.
    let admin = admin_waived(2, &manifest, ADMIN_FAMILY);
    let passing =
        window(&[case(1, ADMIN_FAMILY, Outcome::Match), admin.clone()]).expect("an admin window");
    assert!(passing.passes(), "a matched and waived admin window passes");
    let failing = window(&[case(1, ADMIN_FAMILY, Outcome::Skipped), admin])
        .expect("an admin window with a skipped case");
    assert!(
        !failing.passes(),
        "an unwaived skipped admin case still fails"
    );
}

/// Scope and single effect (memory-family 8.2.1): one memory family over one private database
/// moves through Proxy, Native, Compare and back behind the real front door, while a Python
/// peer keeps its own surfaced statistics in the same database.
///
/// The record routes are claimed by the record fixture alone, for every admitted caller. The
/// registered family leaves them to Python, so this proves the switch and not that production
/// serves them.
#[cfg(unix)]
mod cutover {
    use std::collections::BTreeMap;
    use std::net::SocketAddr;
    use std::sync::{Arc, LazyLock, Mutex};
    use std::time::Duration;

    use axum::body::Body;
    use axum::extract::{Request, State};
    use axum::http::{Method, StatusCode};
    use axum::{Json, Router};
    use gobby_core::admission::AgentClaims;
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::family::lifecycle::{ActivationEntry, activate_families};
    use gobby_core::family::{ConfigEpoch, Extensions, FamilyContext};
    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_core::postgres_pool::{Pool, PoolSettings};
    use gobby_core::route_family::{BoxFut, RouteFamily};
    use gobby_core::write_fence::WriteFence;
    use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
    use gobby_daemon::front_door::admission::browser::{
        BrowserTesting, BrowserTestingRegistry, CapabilityLiveness,
    };
    use gobby_daemon::front_door::auth::AuthState;
    use gobby_daemon::front_door::compare::{CompareLog, Outcome, Record, log_path};
    use gobby_daemon::front_door::health::BackendState;
    use gobby_daemon::front_door::registry::activation_plan;
    use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
    use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
    use gobby_memory::MemoryFamily;
    use gobby_test_support::credentials::{
        AgentTokenClaims, mint_agent_token, write_capability_signing_key,
    };
    use gobby_test_support::database::RunDatabase;
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    use super::FAMILY;
    use crate::admission_local::{BREAK_GLASS, CredentialHome};
    use crate::common::TIMEOUT;
    use crate::fixture_database::ready_database;
    use crate::mcp_runtime::ContextHandles;

    const SEED: &str = include_str!("../../../tests/contracts/v3/seeds/memory_get_ok.sql");
    const PROJECT: &str = "00000000-0000-0000-0000-000000000e2e";
    /// The seeded record, ranked first by the search.
    const FIRST: &str = "a1c532a9-91d3-55d0-8bd2-534f4e767e42";
    const SECOND: &str = "e4c532a9-91d3-55d0-8bd2-534f4e767e42";
    const RECORDS: &str = "/api/memories";
    const SEARCH: &str = "/api/memories/search?q=Corpus";
    const DREAM: &str = "/memory/dream";
    /// A Memory 2 route the record fixture never claims.
    const MAINTENANCE: &str = "/api/memories/reconcile";
    const FOREIGN_PROJECT: &str = "00000000-0000-0000-0000-0000000000f1";
    const FOREIGN: &str = "f1c532a9-91d3-55d0-8bd2-534f4e767e42";
    const AGENT_SESSION: &str = "00000000-0000-4000-8000-000000000a01";
    const AGENT_KEY: [u8; 32] = [7; 32];
    const OTHER_FAMILY: &str = "projects";
    const OTHER_PATH: &str = "/api/projects";
    const NATIVE: &str = "gobby-gdaemon-cutover-native";
    const PYTHON: &str = "gobby-gdaemon-cutover-python";

    static MEMORY: LazyLock<MemoryFamily> = LazyLock::new(MemoryFamily::record_fixture);

    /// The registry with its memory entry replaced by the record fixture.
    fn families() -> Vec<&'static dyn RouteFamily<FrontDoorState>> {
        FAMILIES
            .iter()
            .map(|&family| {
                if family.name() == FAMILY {
                    &*MEMORY
                } else {
                    family
                }
            })
            .collect()
    }

    fn pool(url: &str, writer: &str) -> Pool {
        Pool::build(
            url,
            PoolSettings {
                max_size: 2,
                application_name: writer.into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("build the fixture pool")
    }

    /// Two records and a ledger of every committed surfaced write, named by its connection.
    /// A rolled back write leaves no ledger row.
    fn seeded_database() -> RunDatabase {
        let database = ready_database().expect("the isolated test hub is required");
        assert!(
            database.name().is_some(),
            "the fixture tables and triggers need a database that is dropped after the run"
        );
        let mut connection =
            connect_readwrite_without_grant(database.url()).expect("open the private database");
        connection
            .batch_execute(&format!(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                     VALUES ('{NATIVE}', 1, 'fixture');
                 INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'memory cutover');
                 {SEED}
                 INSERT INTO memories (id, project_id, content) VALUES ('{SECOND}', '{PROJECT}',
                     'A longer record that names the Corpus once among many unrelated words, '
                     'so that the keyword ranking places it after the shorter seeded record.');
                 CREATE TABLE surfaced_writes (writer text NOT NULL, memory_id uuid NOT NULL);
                 CREATE FUNCTION note_surfaced_write() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN
                     INSERT INTO surfaced_writes
                         VALUES (current_setting('application_name'), NEW.id);
                     RETURN NULL;
                 END;
                 $$;
                 CREATE TRIGGER note_surfaced_write AFTER UPDATE OF surfaced_count ON memories
                 FOR EACH ROW EXECUTE FUNCTION note_surfaced_write();"
            ))
            .expect("seed the cutover records");
        database
    }

    /// Refuse the native pool's surfaced write to the second record. A sequence counts the
    /// refusals, because its steps outlive the rollback.
    fn refuse_native_writes(url: &str) {
        connect_readwrite_without_grant(url)
            .expect("open the private database")
            .batch_execute(&format!(
                "CREATE SEQUENCE refused_writes;
                 GRANT SELECT ON refused_writes TO PUBLIC;
                 CREATE FUNCTION refuse_native_write() RETURNS trigger
                 LANGUAGE plpgsql SECURITY DEFINER AS $$
                 BEGIN
                     PERFORM nextval('public.refused_writes');
                     RAISE EXCEPTION 'fixture surfaced write refused';
                 END;
                 $$;
                 CREATE TRIGGER refuse_native_write BEFORE UPDATE OF surfaced_count ON memories
                 FOR EACH ROW
                 WHEN (NEW.id = '{SECOND}' AND current_setting('application_name') = '{NATIVE}')
                 EXECUTE FUNCTION refuse_native_write();"
            ))
            .expect("create the native fault");
    }

    /// The Python peer: it counts every request it serves, and a search writes its own
    /// surfaced statistics, one committed statement per record.
    struct Python {
        pool: Arc<Pool>,
        served: Mutex<Vec<String>>,
        record: Mutex<Value>,
    }

    async fn python(State(python): State<Arc<Python>>, request: Request) -> Json<Value> {
        let path = request.uri().path().to_owned();
        python
            .served
            .lock()
            .expect("served requests")
            .push(format!("{} {path}", request.method()));
        if path == "/api/memories/search" {
            let connection = python.pool.get().await.expect("the Python connection");
            for id in [FIRST, SECOND] {
                connection
                    .execute(
                        "UPDATE memories SET surfaced_count = COALESCE(surfaced_count, 0) + 1
                         WHERE id = $1::text::uuid",
                        &[&id],
                    )
                    .await
                    .expect("Python writes its surfaced statistics");
            }
        } else if path == format!("{RECORDS}/{FIRST}") {
            return Json(python.record.lock().expect("the Python record").clone());
        }
        Json(json!({"from": PYTHON}))
    }

    struct Harness {
        families: Vec<&'static dyn RouteFamily<FrontDoorState>>,
        context: FamilyContext,
        state: FrontDoorState,
        home: CredentialHome,
        python: Arc<Python>,
        read: usize,
        /// Mints the managed browser-testing cookies the door admits.
        registry: Arc<BrowserTestingRegistry>,
    }

    /// Every agent capability is live; the record rows refuse agents before liveness.
    struct LiveAgents;

    impl AgentAuthority for LiveAgents {
        fn is_live<'a>(
            &'a self,
            _claims: &'a AgentClaims,
        ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
            Box::pin(async { Ok(true) })
        }

        fn resolve_session<'a>(
            &'a self,
            _reference: &'a str,
            _project_id: &'a str,
        ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
            Box::pin(async { Ok(None) })
        }
    }

    /// Every managed browser-testing capability is live.
    struct LiveCapability;

    impl CapabilityLiveness for LiveCapability {
        fn try_is_live<'a>(
            &'a self,
            _claims: &'a AgentClaims,
        ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
            Box::pin(async { Ok(true) })
        }
    }

    fn agent_claims() -> AgentClaims {
        AgentClaims {
            kind: "agent_run".into(),
            session_id: AGENT_SESSION.into(),
            project_id: PROJECT.into(),
            machine_id: "memory-cutover-machine".into(),
            agent_run_id: Some("memory-cutover-run".into()),
            managed_execution_id: None,
            iat: 0,
            exp: i64::MAX,
        }
    }

    /// What one request did outside its own reply.
    #[derive(Debug, Default, PartialEq)]
    struct Effects {
        /// The requests Python served.
        python: Vec<String>,
        /// The committed surfaced writes, by writer and record.
        surfaced: Vec<(String, String)>,
        /// The compare records, by family, outcome and native status.
        compared: Vec<(String, Outcome, Option<u16>)>,
    }

    impl Effects {
        fn python(request: &str) -> Self {
            Self {
                python: vec![request.to_owned()],
                ..Self::default()
            }
        }

        fn surfaced_by(self, writer: &str) -> Self {
            Self {
                surfaced: [FIRST, SECOND]
                    .map(|id| (writer.to_owned(), id.to_owned()))
                    .to_vec(),
                ..self
            }
        }

        fn compared(self, outcome: Outcome, native_status: Option<u16>) -> Self {
            Self {
                compared: vec![(FAMILY.to_owned(), outcome, native_status)],
                ..self
            }
        }
    }

    impl Harness {
        async fn new(database: &RunDatabase) -> Self {
            // The native leg must always write, so a surviving write cannot hide. The debounce
            // is zero, and Python leaves `last_surfaced_at` alone: a time Python committed
            // after the native transaction began would make that leg skip the record.
            let epoch = ConfigEpoch {
                revision: 0,
                active_values: Arc::new(
                    json!({"memory.access_debounce_seconds": 0})
                        .as_object()
                        .expect("config values")
                        .clone(),
                ),
            };
            let mut handles = ContextHandles::new(None, epoch);
            handles.serve_pool = Some(Arc::new(
                pool(database.url(), NATIVE).with_fence(WriteFence::new(NATIVE, 1)),
            ));
            let context = handles.context(Extensions::new());
            RouteFamily::<FrontDoorState>::start(&*MEMORY, &context)
                .await
                .expect("start the memory fixture");
            // The dream routes are claimed only with a bound service.
            let dreams = crate::memory_dream::idle_service(Arc::new(pool(database.url(), NATIVE)));
            assert!(MEMORY.bind_dream_http(dreams), "one harness per process");

            let python_peer = Arc::new(Python {
                pool: Arc::new(pool(database.url(), PYTHON)),
                served: Mutex::default(),
                record: Mutex::default(),
            });
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind Python");
            let target = listener.local_addr().expect("the Python address");
            let router = Router::new()
                .fallback(python)
                .with_state(Arc::clone(&python_peer));
            tokio::spawn(async move { axum::serve(listener, router).await });

            let home = CredentialHome::new(BREAK_GLASS);
            let auth = AuthState::new("boot-secret".into(), None, Default::default())
                .expect("front door authentication");
            write_capability_signing_key(home.path(), &AGENT_KEY).expect("the signing key");
            let registry = Arc::new(BrowserTestingRegistry::new());
            let mut state = FrontDoorState::new(target, BackendState::Down, Arc::new(auth))
                .with_credential_home(home.path().to_owned())
                .with_agent_authority(Arc::new(LiveAgents));
            state.browser_testing = BrowserTesting::Native {
                registry: Arc::clone(&registry),
                liveness: Arc::new(LiveCapability),
            };
            state.compare_log = Some(Arc::new(
                CompareLog::open(home.path()).expect("the compare log"),
            ));
            Self {
                families: families(),
                context,
                state,
                home,
                python: python_peer,
                read: 0,
                registry,
            }
        }

        /// Select `backend` for memory and activate it, as a restart with that route does.
        async fn select(&self, backend: RouteBackend) -> FrontDoor {
            let routes = BTreeMap::from([(FAMILY.to_owned(), backend)]);
            let defaults = activation_plan(&self.families, &BTreeMap::new());
            let plan = activation_plan(&self.families, &routes);
            assert_eq!(plan.len(), defaults.len());
            for (entry, default) in plan.iter().zip(&defaults) {
                let name = entry.family.name();
                assert_eq!(name, default.family.name());
                let expected = if name == FAMILY {
                    backend
                } else {
                    default.backend
                };
                assert_eq!(entry.backend, expected, "{name}");
                if name == OTHER_FAMILY {
                    assert_eq!(entry.backend, RouteBackend::Proxy);
                }
            }
            let family: &'static dyn RouteFamily<FrontDoorState> = &*MEMORY;
            activate_families(
                &[ActivationEntry { family, backend }],
                &self.context,
                Duration::ZERO,
            )
            .await
            .expect("activate memory");
            let table = RouteTable::new(&self.families, &routes, &self.state);
            FrontDoor::new(self.state.clone(), table)
        }

        /// The reply to one break-glass request, and its effects alone.
        async fn send(&mut self, door: &FrontDoor, method: Method, path: &str) -> (Value, Effects) {
            let credential = [("x-gobby-break-glass", BREAK_GLASS.to_owned())];
            let (status, reply, effects) =
                self.send_as(door, method, path, &credential, None).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            (reply, effects)
        }

        /// The status and reply to one loopback request carrying `headers` and a JSON `body`,
        /// and its effects alone.
        async fn send_as(
            &mut self,
            door: &FrontDoor,
            method: Method,
            path: &str,
            headers: &[(&str, String)],
            body: Option<&Value>,
        ) -> (StatusCode, Value, Effects) {
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("host", "127.0.0.1");
            for (name, value) in headers {
                request = request.header(*name, value);
            }
            let request = match body {
                Some(body) => request
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string())),
                None => request.body(Body::empty()),
            }
            .expect("a request");
            let peer = SocketAddr::from(([127, 0, 0, 1], 45001));
            let response = tokio::time::timeout(TIMEOUT, door.handle(request, peer, false))
                .await
                .expect("the front door answers");
            let status = response.status();
            let body = response
                .into_body()
                .collect()
                .await
                .expect("a reply body")
                .to_bytes();
            let reply = serde_json::from_slice(&body).expect("a JSON reply");
            (status, reply, self.effects().await)
        }

        /// The live memory rows, every project's.
        async fn rows(&self) -> i64 {
            let connection = self.python.pool.get().await.expect("the row connection");
            connection
                .query_one(
                    "SELECT count(*) FROM memories WHERE deleted_at IS NULL",
                    &[],
                )
                .await
                .expect("count the memory rows")
                .get(0)
        }

        async fn effects(&mut self) -> Effects {
            let connection = self.python.pool.get().await.expect("the ledger connection");
            let mut surfaced: Vec<(String, String)> = connection
                .query(
                    "DELETE FROM surfaced_writes RETURNING writer, memory_id::text",
                    &[],
                )
                .await
                .expect("read the surfaced ledger")
                .iter()
                .map(|row| (row.get(0), row.get(1)))
                .collect();
            surfaced.sort();
            let log = std::fs::read_to_string(log_path(self.home.path())).unwrap_or_default();
            let records: Vec<Record> = log
                .lines()
                .map(|line| serde_json::from_str(line).expect("a compare record"))
                .collect();
            let compared = records[self.read..]
                .iter()
                .map(|record| (record.family.clone(), record.outcome, record.native_status))
                .collect();
            self.read = records.len();
            let python = std::mem::take(&mut *self.python.served.lock().expect("served requests"));
            Effects {
                python,
                surfaced,
                compared,
            }
        }

        /// The surfaced count of every record, so an added record shows as well.
        async fn counts(&self) -> Vec<i32> {
            let connection = self.python.pool.get().await.expect("the count connection");
            connection
                .query(
                    "SELECT COALESCE(surfaced_count, 0) FROM memories ORDER BY id",
                    &[],
                )
                .await
                .expect("read the surfaced counts")
                .iter()
                .map(|row| row.get(0))
                .collect()
        }

        /// Python answers another family, and a memory write memory does not claim, once each.
        async fn assert_python_keeps_the_rest(&mut self, door: &FrontDoor) {
            for (method, path) in [(Method::GET, OTHER_PATH), (Method::POST, MAINTENANCE)] {
                let request = format!("{method} {path}");
                let (reply, effects) = self.send(door, method, path).await;
                assert_eq!(reply["from"], PYTHON, "{request}");
                assert_eq!(effects, Effects::python(&request));
            }
        }
    }

    #[tokio::test]
    async fn memory_cutover_is_scoped_and_single_effect() {
        let database = tokio::task::spawn_blocking(seeded_database)
            .await
            .expect("the database fixture");
        let mut harness = Harness::new(&database).await;
        let python_search = || Effects::python("GET /api/memories/search").surfaced_by(PYTHON);
        let record = format!("{RECORDS}/{FIRST}");

        // Proxy, the default: Python alone answers and writes.
        let door = harness.select(RouteBackend::Proxy).await;
        let (reply, effects) = harness.send(&door, Method::GET, SEARCH).await;
        assert_eq!(reply["from"], PYTHON);
        assert_eq!(effects, python_search());
        harness.assert_python_keeps_the_rest(&door).await;

        // Native: gdaemon alone answers and writes; the rest stays with Python.
        let door = harness.select(RouteBackend::Native).await;
        let (reply, effects) = harness.send(&door, Method::GET, SEARCH).await;
        let ranked: Vec<_> = reply["results"]
            .as_array()
            .expect("native results")
            .iter()
            .map(|row| row["id"].as_str().expect("a record id"))
            .collect();
        assert_eq!(ranked, [FIRST, SECOND]);
        assert_eq!(effects, Effects::default().surfaced_by(NATIVE));
        harness.assert_python_keeps_the_rest(&door).await;
        let (native_record, effects) = harness.send(&door, Method::GET, &record).await;
        assert_eq!(native_record["surfaced_count"], 2);
        assert_eq!(effects, Effects::default());
        *harness.python.record.lock().expect("the Python record") = native_record.clone();

        // Compare: both legs run and Python answers.
        let door = harness.select(RouteBackend::Compare).await;
        let (reply, effects) = harness.send(&door, Method::GET, &record).await;
        assert_eq!(reply, native_record);
        assert_eq!(
            effects,
            Effects::python(&format!("GET {record}")).compared(Outcome::Match, Some(200)),
        );
        // Only Python's surfaced writes survive. Its placeholder body makes the pair differ.
        let compared_search = || python_search().compared(Outcome::Diff, Some(200));
        let (reply, effects) = harness.send(&door, Method::GET, SEARCH).await;
        assert_eq!(reply["from"], PYTHON);
        assert_eq!(effects, compared_search());
        harness.assert_python_keeps_the_rest(&door).await;
        // A claimed write runs in Python alone, and its record is skipped.
        let (reply, effects) = harness.send(&door, Method::POST, DREAM).await;
        assert_eq!(reply["from"], PYTHON);
        assert_eq!(
            effects,
            Effects::python(&format!("POST {DREAM}")).compared(Outcome::Skipped, None),
        );

        // The native leg fails at its second record, after writing the first: neither write
        // survives. A search swallows that failure, so its native status stays 200. A leg that
        // answers 500 fails before it reaches any surfaced write.
        let url = database.url().to_owned();
        tokio::task::spawn_blocking(move || refuse_native_writes(&url))
            .await
            .expect("install the native fault");
        let (reply, effects) = harness.send(&door, Method::GET, SEARCH).await;
        assert_eq!(reply["from"], PYTHON);
        assert_eq!(effects, compared_search());
        let connection = harness.python.pool.get().await.expect("a connection");
        let refused: (i64, bool) = connection
            .query_one("SELECT last_value, is_called FROM refused_writes", &[])
            .await
            .map(|row| (row.get(0), row.get(1)))
            .expect("read the refusals");
        assert_eq!(refused, (1, true), "the native leg met the fault once");
        drop(connection);

        // Back to Proxy: the switch itself writes nothing, and Python serves every request.
        let before = harness.counts().await;
        assert_eq!(before, [4, 4]);
        let door = harness.select(RouteBackend::Proxy).await;
        assert_eq!(harness.counts().await, before);
        let (reply, effects) = harness.send(&door, Method::GET, SEARCH).await;
        assert_eq!(reply["from"], PYTHON);
        assert_eq!(effects, python_search());
        harness.assert_python_keeps_the_rest(&door).await;
        assert_eq!(harness.counts().await, [5, 5]);
    }

    /// The real door answers each caller class on the record rows as Python does, with the
    /// memory family Native (memory-family 8.1, #26993). A refused request reaches neither
    /// Python nor a handler; a managed browser's read is served natively with Python's
    /// visibility, every project's records when it names none.
    #[tokio::test]
    async fn record_door_answers_each_caller_class() {
        let database = tokio::task::spawn_blocking(seeded_database)
            .await
            .expect("the database fixture");
        let mut harness = Harness::new(&database).await;
        harness
            .python
            .pool
            .get()
            .await
            .expect("a connection")
            .batch_execute(&format!(
                "INSERT INTO projects (id, name) VALUES ('{FOREIGN_PROJECT}', 'foreign');
                 INSERT INTO memories (id, project_id, content)
                 VALUES ('{FOREIGN}', '{FOREIGN_PROJECT}', 'A record of another project.');"
            ))
            .await
            .expect("seed a foreign record");
        let door = harness.select(RouteBackend::Native).await;
        let rows = harness.rows().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock")
            .as_secs() as i64;
        let token = mint_agent_token(
            &AGENT_KEY,
            &AgentTokenClaims {
                session_id: AGENT_SESSION,
                project_id: PROJECT,
                machine_id: "memory-cutover-machine",
                iat: now - 60,
                exp: now + 3600,
                agent_run_id: Some("memory-cutover-run"),
                managed_execution_id: None,
                kind: Some("agent_run"),
            },
        );
        let agent = [("authorization", format!("Bearer {token}"))];
        let cookie = [(
            "cookie",
            format!(
                "gobby_session={}",
                harness.registry.mint("fixture-user", &agent_claims())
            ),
        )];
        let body = json!({"content": "Refused at the door.", "rationale": "Never written."});

        // No credential: Python's middleware refuses it, and so does the door.
        let (status, reply, effects) = harness
            .send_as(&door, Method::GET, RECORDS, &[], None)
            .await;
        assert_eq!(
            (status, &reply["code"]),
            (StatusCode::UNAUTHORIZED, &json!("missing_auth"))
        );
        assert_eq!(effects, Effects::default());

        // An agent token: no record row is in the capability matrix.
        for (method, payload) in [(Method::GET, None), (Method::POST, Some(&body))] {
            let (status, reply, effects) = harness
                .send_as(&door, method.clone(), RECORDS, &agent, payload)
                .await;
            assert_eq!(
                (status, &reply["code"]),
                (StatusCode::UNAUTHORIZED, &json!("route_not_permitted")),
                "agent {method}"
            );
            assert_eq!(effects, Effects::default(), "agent {method}");
        }

        // A managed browser may not write, and may not name another project.
        let (status, reply, effects) = harness
            .send_as(&door, Method::POST, RECORDS, &cookie, Some(&body))
            .await;
        assert_eq!(
            (status, &reply["code"]),
            (StatusCode::FORBIDDEN, &json!("browser_authority_refused"))
        );
        assert_eq!(effects, Effects::default());
        let foreign_selector = format!("{RECORDS}?project_id={FOREIGN_PROJECT}");
        let (status, reply, effects) = harness
            .send_as(&door, Method::GET, &foreign_selector, &cookie, None)
            .await;
        assert_eq!(
            (status, reply),
            (
                StatusCode::FORBIDDEN,
                json!({"error": "Browser project mismatch"})
            )
        );
        assert_eq!(effects, Effects::default());
        // A repeated selector naming its own project and then another is still a mismatch.
        let repeated_selector =
            format!("{RECORDS}?project_id={PROJECT}&project_id={FOREIGN_PROJECT}");
        let (status, reply, effects) = harness
            .send_as(&door, Method::GET, &repeated_selector, &cookie, None)
            .await;
        assert_eq!(
            (status, reply),
            (
                StatusCode::FORBIDDEN,
                json!({"error": "Browser project mismatch"})
            )
        );
        assert_eq!(effects, Effects::default());
        assert_eq!(harness.rows().await, rows, "no refused request wrote");

        // With no project selector, both backends return unscoped records.
        let (status, reply, effects) = harness
            .send_as(&door, Method::GET, RECORDS, &cookie, None)
            .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let mut ids: Vec<_> = reply["memories"]
            .as_array()
            .expect("a record page")
            .iter()
            .map(|row| row["id"].as_str().expect("a record id").to_owned())
            .collect();
        ids.sort();
        assert_eq!(ids, [FIRST, SECOND, FOREIGN]);
        assert_eq!(effects, Effects::default(), "the native leg answered");
        let (status, reply, effects) = harness
            .send_as(
                &door,
                Method::GET,
                &format!("{RECORDS}/{FOREIGN}"),
                &cookie,
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["id"], json!(FOREIGN));
        assert_eq!(effects, Effects::default(), "the native leg answered");

        let (status, reply, effects) = harness
            .send_as(
                &door,
                Method::GET,
                &format!("{RECORDS}/{FOREIGN}?project_id={PROJECT}"),
                &cookie,
                None,
            )
            .await;
        assert_eq!(
            (status, reply),
            (StatusCode::NOT_FOUND, json!({"detail": "Memory not found"}))
        );
        assert_eq!(effects, Effects::default(), "the native leg answered");

        // The door decides a record row on the decoded path: an encoded literal route is never
        // read as a record id, and an encoded record row is still served natively.
        for (method, path) in [
            (Method::PUT, "/api/memories/%67raph"),
            (Method::DELETE, "/api/memories/%73earch"),
            (Method::DELETE, "/api/memories/%73tats"),
        ] {
            let request = format!("{method} {path}");
            let (reply, effects) = harness.send(&door, method, path).await;
            assert_eq!(reply["from"], PYTHON, "{request}");
            assert_eq!(effects, Effects::python(&request), "{request}");
        }
        let (reply, effects) = harness
            .send(&door, Method::GET, "/api/memories/%73tats")
            .await;
        assert!(reply.get("from").is_none(), "native stats: {reply}");
        assert_eq!(effects, Effects::default(), "the native leg answered");
    }

    /// A record write is claimed in every mode: Proxy leaves it to Python, Native writes it
    /// once with no Python request, and Compare runs Python alone and records the skip.
    #[tokio::test]
    async fn record_write_is_claimed_in_every_mode() {
        let database = tokio::task::spawn_blocking(seeded_database)
            .await
            .expect("the database fixture");
        let mut harness = Harness::new(&database).await;
        let credential = [("x-gobby-break-glass", BREAK_GLASS.to_owned())];
        let body = |content: &str| json!({"content": content, "rationale": "Proves the claim."});
        let python_write = || Effects::python(&format!("POST {RECORDS}"));
        let rows = harness.rows().await;

        let door = harness.select(RouteBackend::Proxy).await;
        let (status, reply, effects) = harness
            .send_as(
                &door,
                Method::POST,
                RECORDS,
                &credential,
                Some(&body("Proxy write.")),
            )
            .await;
        assert_eq!((status, &reply["from"]), (StatusCode::OK, &json!(PYTHON)));
        assert_eq!(effects, python_write());
        assert_eq!(harness.rows().await, rows);

        // Native, with a foreign Origin header: the door adds no origin rule of its own to a
        // record write. This row carries the break-glass header, which a browser cannot send
        // cross-site without a preflight, so it pins nothing about cookie writes; a cross-site
        // write with an ordinary login cookie (left to SameSite=lax on both sides) is unpinned.
        let door = harness.select(RouteBackend::Native).await;
        let mut headers = credential.to_vec();
        headers.push(("origin", "https://elsewhere.example".to_owned()));
        let (status, reply, effects) = harness
            .send_as(
                &door,
                Method::POST,
                RECORDS,
                &headers,
                Some(&body("Native write.")),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{reply}");
        assert_eq!(reply["content"], "Native write.");
        assert_eq!(effects, Effects::default(), "Python served nothing");
        assert_eq!(harness.rows().await, rows + 1);

        let door = harness.select(RouteBackend::Compare).await;
        let (status, reply, effects) = harness
            .send_as(
                &door,
                Method::POST,
                RECORDS,
                &credential,
                Some(&body("Compare write.")),
            )
            .await;
        assert_eq!((status, &reply["from"]), (StatusCode::OK, &json!(PYTHON)));
        assert_eq!(effects, python_write().compared(Outcome::Skipped, None));
        assert_eq!(harness.rows().await, rows + 1, "the native leg never wrote");
    }

    const GRAPH: &str = "/api/memories/graph";
    const NEIGHBORS: &str = "/api/memories/graph/entities/shared/neighbors";
    const STATUS: &str = "/api/memories/graph/rebuild/status";

    /// The native door over a seeded database, and a managed browser's session cookie.
    async fn graph_door() -> (RunDatabase, Harness, FrontDoor, String) {
        let database = tokio::task::spawn_blocking(seeded_database)
            .await
            .expect("the database fixture");
        let harness = Harness::new(&database).await;
        let door = harness.select(RouteBackend::Native).await;
        let cookie = format!(
            "gobby_session={}",
            harness.registry.mint("fixture-user", &agent_claims())
        );
        (database, harness, door, cookie)
    }

    /// A managed browser naming no project is admitted to the five graph and rebuild-status
    /// reads, as Python admits it; the door relays each, since no native family claims a
    /// graph path, and the browser scope is consulted only on a claimed request.
    #[tokio::test]
    async fn graph_door_admits_a_managed_browser_read() {
        let (_database, mut harness, door, cookie) = graph_door().await;
        let browser = [("cookie", cookie)];
        for path in [
            GRAPH,
            "/api/memories/graph/counts",
            "/api/memories/graph/entities",
            NEIGHBORS,
            STATUS,
        ] {
            let (status, reply, effects) = harness
                .send_as(&door, Method::GET, path, &browser, None)
                .await;
            assert_eq!(
                (status, reply),
                (StatusCode::OK, json!({"from": PYTHON})),
                "{path}"
            );
            assert_eq!(effects, Effects::python(&format!("GET {path}")), "{path}");
        }
    }

    /// The door refuses a managed browser's foreign or empty selector in any spelling and its
    /// graph writes with no effect, and leaves an agent token or a missing credential on a
    /// graph read to Python.
    #[tokio::test]
    async fn graph_door_refuses_what_python_refuses() {
        let (_database, mut harness, door, cookie) = graph_door().await;
        let rows = harness.rows().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock")
            .as_secs() as i64;
        let token = mint_agent_token(
            &AGENT_KEY,
            &AgentTokenClaims {
                session_id: AGENT_SESSION,
                project_id: PROJECT,
                machine_id: "memory-cutover-machine",
                iat: now - 60,
                exp: now + 3600,
                agent_run_id: Some("memory-cutover-run"),
                managed_execution_id: None,
                kind: Some("agent_run"),
            },
        );
        let agent = [("authorization", format!("Bearer {token}"))];
        let browser = [("cookie", cookie.clone())];

        // Row 9: another project named in any spelling, or an empty selector, is refused.
        let mismatch = (
            StatusCode::FORBIDDEN,
            json!({"error": "Browser project mismatch"}),
        );
        let selected = |path: &str, query: &str| format!("{path}?{query}");
        let mut refused = vec![
            (
                selected(GRAPH, &format!("project_id={FOREIGN_PROJECT}")),
                browser.to_vec(),
            ),
            (
                selected(GRAPH, &format!("projectId={FOREIGN_PROJECT}")),
                browser.to_vec(),
            ),
            (selected(GRAPH, "project_id="), browser.to_vec()),
            (
                selected(NEIGHBORS, &format!("project_id={FOREIGN_PROJECT}")),
                browser.to_vec(),
            ),
            (selected(NEIGHBORS, "project_id="), browser.to_vec()),
        ];
        for header in ["x-gobby-project-id", "x-gobby-caller-project-id"] {
            refused.push((
                GRAPH.to_owned(),
                vec![
                    ("cookie", cookie.clone()),
                    (header, FOREIGN_PROJECT.to_owned()),
                ],
            ));
        }
        for (path, headers) in &refused {
            let (status, reply, effects) = harness
                .send_as(&door, Method::GET, path, headers, None)
                .await;
            assert_eq!((status, reply), mismatch, "{path} {headers:?}");
            assert_eq!(effects, Effects::default(), "{path} {headers:?}");
        }

        // Row 10: a managed browser may not rebuild or clear the graph.
        for path in ["/api/memories/graph/rebuild", "/api/memories/graph/clear"] {
            let (status, reply, effects) = harness
                .send_as(&door, Method::POST, path, &browser, None)
                .await;
            assert_eq!(
                (status, &reply["code"]),
                (StatusCode::FORBIDDEN, &json!("browser_authority_refused")),
                "{path}"
            );
            assert_eq!(effects, Effects::default(), "{path}");
        }

        // Row 11: an agent token and a missing credential on an unclaimed graph read reach
        // Python unchanged, whose middleware answers them (routes.rs `unclaimed`); the door
        // answers neither natively.
        let none: [(&str, String); 0] = [];
        for path in [GRAPH, STATUS] {
            for (caller, headers) in [("agent", &agent[..]), ("no credential", &none[..])] {
                let (status, reply, effects) = harness
                    .send_as(&door, Method::GET, path, headers, None)
                    .await;
                assert_eq!(
                    (status, reply),
                    (StatusCode::OK, json!({"from": PYTHON})),
                    "{caller} {path}"
                );
                assert_eq!(
                    effects,
                    Effects::python(&format!("GET {path}")),
                    "{caller} {path}"
                );
            }
        }
        assert_eq!(harness.rows().await, rows, "no graph request wrote");
    }
}
