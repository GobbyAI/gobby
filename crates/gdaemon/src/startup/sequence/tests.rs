//! The start sequence in process, with no database: every fake appends to one test-owned log, the
//! probes are always injected and the families are synthetic. Time is paused.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use axum::Router;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::capability_signing_key::capability_signing_key_path;
use gobby_core::family::lifecycle::{HookError, PublicRefusal};
use gobby_core::family::{ConfigEpoch, Extensions, FamilyContext, FramePublisher, PublishRefused};
use gobby_core::hub_identity::IdentityError;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_core::startup_step::{self, StepOutcome};
use serde_json::{Value, json};

use super::*;
use crate::family_start::ConfigEpochSource;
use crate::front_door::FrontDoorState;
use crate::startup::hub::{VERIFY_REFUSED, VerifyRefusal, identity_outcome};
use crate::startup::progress::shared;
use crate::startup::readiness::{ProbeError, ReadinessConfig, RedactedSecret};

/// The synthetic family every case starts.
const FAMILY: &str = "fixture_sequence_family";

/// The public text of a no-sole-user refusal over two users.
const TWO_USERS: &str =
    "Expected exactly one installed user, found 2; run gobby install to repair identity";

/// The ordered record every fake appends to.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    fn push(&self, entry: impl Into<String>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry.into());
    }

    fn entries(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// A hub step whose outcome the case scripts; a ready step records itself on the progress state.
struct FakeHub {
    log: Log,
    outcome: Box<dyn Fn() -> HubOutcome<(), HubRefusal> + Send + Sync>,
    /// The schema verify's scripted outcome; ready unless a case sets it.
    verify: Box<dyn Fn() -> HubOutcome<(), HubRefusal> + Send + Sync>,
}

impl HubStep for FakeHub {
    async fn verify(&self) -> HubOutcome<(), HubRefusal> {
        self.log.push("verify");
        (self.verify)()
    }

    async fn run(&self, progress: &StartupProgress) -> HubOutcome<(), HubRefusal> {
        self.log.push("hub");
        let outcome = (self.outcome)();
        if matches!(outcome, HubOutcome::Ready(())) {
            progress.record_hub_step();
        }
        outcome
    }
}

/// A configuration reader that counts its reads and fails when `fails`.
struct FakeReader {
    log: Log,
    fails: bool,
    reads: AtomicUsize,
}

impl ReadinessConfigReader for FakeReader {
    async fn read(&self) -> anyhow::Result<ReadinessConfig> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.log.push("config");
        anyhow::ensure!(!self.fails, "the fixture refuses the configuration read");
        Ok(ReadinessConfig {
            test_mode: false,
            qdrant_url: Some("http://127.0.0.1:1".to_owned()),
            falkor_host: "127.0.0.1".to_owned(),
            falkor_port: 1,
            falkor_password: Some(RedactedSecret::new("fixture-password".to_owned())),
            graph: "fixture_graph".to_owned(),
        })
    }
}

/// Probes that count their calls and answer at once; the PostgreSQL probe returns no row unless
/// `passes`.
struct FakeProbes {
    log: Log,
    passes: bool,
    calls: AtomicUsize,
}

impl ReadinessProbes for FakeProbes {
    async fn postgres(&self) -> Result<bool, ProbeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.log.push("readiness");
        Ok(self.passes)
    }

    async fn qdrant(&self, _url: &str) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        true
    }

    async fn falkor(&self, _config: &ReadinessConfig, _graph: &str) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        true
    }
}

/// A content phase that only records that it ran.
struct FakeContent {
    log: Log,
}

impl ContentPhase for FakeContent {
    async fn run(&self) -> anyhow::Result<()> {
        self.log.push("content");
        Ok(())
    }
}

/// An epoch source that counts its reads and finds no stored row.
struct CountingEpoch {
    log: Log,
    reads: AtomicUsize,
}

impl ConfigEpochSource for CountingEpoch {
    fn read(&self) -> Pin<Box<dyn Future<Output = anyhow::Result<ConfigEpoch>> + Send + '_>> {
        Box::pin(async move {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.log.push("epoch");
            Ok(ConfigEpoch::unpublished())
        })
    }
}

/// A frame publisher with no subscribers.
struct NoFrames;

impl FramePublisher for NoFrames {
    fn publish_frames(&self, _filter: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

type Hook = Box<dyn Fn(&FamilyContext) -> Result<(), HookError> + Send + Sync>;

/// The synthetic family; its start records `hook` and then runs the case's hook.
struct Hooked {
    log: Log,
    hook: Hook,
}

impl RouteFamily<FrontDoorState> for Hooked {
    fn name(&self) -> &'static str {
        FAMILY
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            self.log.push("hook");
            (self.hook)(ctx)
        })
    }
}

/// One case's fakes over one log, with a temporary home of its own.
struct Rig {
    log: Log,
    home: tempfile::TempDir,
    hub: FakeHub,
    reader: FakeReader,
    probes: FakeProbes,
    content: FakeContent,
    epoch: Arc<CountingEpoch>,
}

impl Rig {
    fn new() -> Self {
        Self::scripted(|| HubOutcome::Ready(()))
    }

    fn scripted(outcome: impl Fn() -> HubOutcome<(), HubRefusal> + Send + Sync + 'static) -> Self {
        let log = Log::default();
        Self {
            hub: FakeHub {
                log: log.clone(),
                outcome: Box::new(outcome),
                verify: Box::new(|| HubOutcome::Ready(())),
            },
            reader: FakeReader {
                log: log.clone(),
                fails: false,
                reads: AtomicUsize::new(0),
            },
            probes: FakeProbes {
                log: log.clone(),
                passes: true,
                calls: AtomicUsize::new(0),
            },
            content: FakeContent { log: log.clone() },
            epoch: Arc::new(CountingEpoch {
                log: log.clone(),
                reads: AtomicUsize::new(0),
            }),
            log,
            home: tempfile::tempdir().expect("a temporary home"),
        }
    }

    /// The synthetic family, with `hook` after its log entry.
    fn family(
        &self,
        hook: impl Fn(&FamilyContext) -> Result<(), HookError> + Send + Sync + 'static,
    ) -> &'static Hooked {
        Box::leak(Box::new(Hooked {
            log: self.log.clone(),
            hook: Box::new(hook),
        }))
    }

    /// The start's inputs with no database over this rig's home, the family routed native so its
    /// hook runs.
    fn inputs(&self, family: &'static Hooked) -> PrepareInputs {
        self.inputs_at(family, self.home.path().to_path_buf())
    }

    /// [`Self::inputs`] over `home`.
    fn inputs_at(&self, family: &'static Hooked, home: PathBuf) -> PrepareInputs {
        PrepareInputs {
            serve_pool: None,
            home,
            routes: BTreeMap::from([(FAMILY.to_owned(), RouteBackend::Native)]),
            publisher: Arc::new(NoFrames),
            backend: None,
            lease: None,
            epoch_source: Arc::clone(&self.epoch) as Arc<dyn ConfigEpochSource>,
            cpu_count: 8,
            families: vec![family],
            extensions: Extensions::new(),
            startup: None,
        }
    }

    /// Runs `before_bind` for `form` and `mode` over this rig's fakes and `content`.
    async fn start_with<K: ContentPhase>(
        &self,
        form: StartForm,
        mode: RunnerMode,
        family: &'static Hooked,
        content: &K,
    ) -> anyhow::Result<StartOutcome> {
        self.start_over(form, mode, self.inputs(family), content)
            .await
    }

    /// Runs `before_bind` for `form` and `mode` over this rig's fakes, `prepare` and `content`.
    async fn start_over<K: ContentPhase>(
        &self,
        form: StartForm,
        mode: RunnerMode,
        prepare: PrepareInputs,
        content: &K,
    ) -> anyhow::Result<StartOutcome> {
        let bootstrap_path = prepare.home.join("bootstrap.yaml");
        before_bind(
            form,
            BeforeBind {
                mode,
                hub: &self.hub,
                config: &self.reader,
                probes: &self.probes,
                content,
                prepare,
                progress: shared(),
                bootstrap_path,
            },
        )
        .await
    }

    async fn start(
        &self,
        form: StartForm,
        mode: RunnerMode,
        family: &'static Hooked,
    ) -> anyhow::Result<StartOutcome> {
        self.start_with(form, mode, family, &self.content).await
    }
}

/// A hook that only lets the start continue.
fn passes(_ctx: &FamilyContext) -> Result<(), HookError> {
    Ok(())
}

fn describe(result: &anyhow::Result<StartOutcome>) -> String {
    match result {
        Ok(StartOutcome::Admitted(_)) => "Admitted".to_owned(),
        Ok(StartOutcome::Refused(reason)) => format!("Refused({reason})"),
        Err(error) => format!("Err({error:#})"),
    }
}

fn entries(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn body() -> Value {
    serde_json::from_slice(&shared().body()).expect("the progress body is JSON")
}

#[tokio::test(start_paused = true)]
async fn python_mode_start_reads_no_config() {
    let mut rig = Rig::new();
    rig.reader.fails = true;
    let family = rig.family(passes);

    let result = rig
        .start(StartForm::Worker, RunnerMode::Python, family)
        .await;

    assert_eq!(rig.reader.reads.load(Ordering::SeqCst), 0, "no config read");
    assert_eq!(rig.probes.calls.load(Ordering::SeqCst), 0, "no probe");
    assert!(
        matches!(result, Ok(StartOutcome::Admitted(_))),
        "a Python-mode start is admitted: {}",
        describe(&result)
    );
}

#[tokio::test(start_paused = true)]
async fn rust_mode_worker_start_runs_readiness_once_before_prepare() {
    let rig = Rig::new();
    let family = rig.family(passes);

    let result = rig.start(StartForm::Worker, RunnerMode::Rust, family).await;

    assert_eq!(
        rig.log.entries(),
        entries(&["verify", "config", "readiness", "epoch", "hook"]),
        "the schema verify, then readiness once, before the family start: {}",
        describe(&result)
    );
}

#[tokio::test(start_paused = true)]
async fn rust_mode_readiness_failure_exits_and_prepares_nothing() {
    let mut rig = Rig::new();
    rig.probes.passes = false;
    let family = rig.family(passes);

    let result = rig.start(StartForm::Worker, RunnerMode::Rust, family).await;

    assert_eq!(
        result.as_ref().err().map(ToString::to_string).as_deref(),
        Some("Managed PostgreSQL readiness check returned no result"),
        "a readiness failure exits with the probe's message: {}",
        describe(&result)
    );
    let log = rig.log.entries();
    assert!(
        !log.iter().any(|entry| entry == "epoch" || entry == "hook"),
        "nothing is prepared after a readiness failure: {log:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn no_worker_runs_hub_config_readiness_content_then_start_hooks() {
    let rig = Rig::new();
    let family = rig.family(passes);

    let result = rig
        .start(StartForm::NoWorker, RunnerMode::Python, family)
        .await;

    assert_eq!(
        rig.log.entries(),
        entries(&["hub", "config", "readiness", "content", "epoch", "hook"]),
        "the no-worker order: {}",
        describe(&result)
    );
    assert_eq!(body()["done"], json!(true), "the start finished");
}

#[tokio::test(start_paused = true)]
async fn start_hook_runs_after_hub_and_content_and_records_steps() {
    let rig = Rig::new();
    let seen = rig.log.clone();
    let family = rig.family(move |ctx| {
        let shown = String::from_utf8_lossy(&shared().body()).into_owned();
        if shown.contains("PostgreSQL hub initialized") {
            seen.push("hook saw the hub step");
        }
        if let Some(recorder) = ctx.startup() {
            startup_step::record(
                &*recorder,
                FAMILY,
                "startup_content",
                StepOutcome::Completed,
            );
            startup_step::record(&*recorder, FAMILY, "config_runtime", StepOutcome::Failed);
        }
        Ok(())
    });

    let result = rig
        .start(StartForm::NoWorker, RunnerMode::Python, family)
        .await;

    let log = rig.log.entries();
    let position = |name: &str| log.iter().position(|entry| entry == name);
    assert!(
        log.iter().any(|entry| entry == "hook saw the hub step"),
        "the hook saw the hub step on the body: {log:?} ({})",
        describe(&result)
    );
    assert!(
        position("hub") < position("hook") && position("content") < position("hook"),
        "the hook runs after the hub step and the content phase: {log:?}"
    );
    let body = body();
    assert!(
        body["steps_completed"]
            .as_array()
            .is_some_and(|steps| steps.contains(&json!("startup_content"))),
        "the completed step is on the body: {body}"
    );
    assert!(
        body["errors"]
            .as_array()
            .is_some_and(|errors| errors.contains(
                &json!({"subsystem": "config_runtime", "error": "failed; see the daemon log"})
            )),
        "the failed step is on the body with the fixed text: {body}"
    );
}

#[tokio::test(start_paused = true)]
async fn hub_refusal_skips_readiness_content_and_hooks() {
    let detail = "binary-embedded schema identity v1 does not match database schema v2";
    let rig = Rig::scripted(move || {
        HubOutcome::Refused(HubRefusal::Verify(VerifyRefusal::drift(detail.to_owned())))
    });
    let family = rig.family(passes);

    let result = rig
        .start(StartForm::NoWorker, RunnerMode::Python, family)
        .await;

    assert_eq!(
        describe(&result),
        format!("Refused({VERIFY_REFUSED})"),
        "a verify refusal refuses with its public reason, never its detail"
    );
    assert_eq!(rig.log.entries(), entries(&["hub"]));

    let rig = Rig::scripted(|| HubOutcome::Refused(HubRefusal::NoSoleUser { found: 2 }));
    let family = rig.family(passes);

    let result = rig
        .start(StartForm::NoWorker, RunnerMode::Python, family)
        .await;

    assert_eq!(describe(&result), format!("Refused({TWO_USERS})"));
    assert_eq!(rig.log.entries(), entries(&["hub"]));
}

#[tokio::test(start_paused = true)]
async fn hub_exit_is_an_error() {
    let rig = Rig::scripted(|| HubOutcome::Exit(anyhow::anyhow!("fixture hub step exit")));
    let family = rig.family(passes);

    let result = rig
        .start(StartForm::NoWorker, RunnerMode::Python, family)
        .await;

    assert!(
        result.is_err(),
        "a hub step exit is an error: {}",
        describe(&result)
    );
    assert_eq!(rig.log.entries(), entries(&["hub"]));
}

#[tokio::test(start_paused = true)]
async fn machine_ownership_conflict_exits() {
    // machines.py's text for a conflict, over two sentinel user ids.
    let conflict = "Machine 21000000-0000-4000-8000-000000000002 is owned by user \
                    31000000-0000-4000-8000-000000000001; user \
                    31000000-0000-4000-8000-000000000002 cannot claim it";
    let rig = Rig::scripted(move || {
        identity_outcome::<()>(Err(IdentityError::Other(conflict.to_owned())))
    });
    let family = rig.family(passes);

    let result = rig
        .start(StartForm::NoWorker, RunnerMode::Python, family)
        .await;

    assert_eq!(
        result.as_ref().err().map(ToString::to_string).as_deref(),
        Some(conflict),
        "an ownership conflict exits with its text and is never a refusal: {}",
        describe(&result)
    );
    assert_eq!(rig.log.entries(), entries(&["hub"]));
}

#[tokio::test(start_paused = true)]
async fn content_steps_run_in_list_order() {
    let rig = Rig::new();
    let family = rig.family(passes);
    let step = |log: Log, name: &'static str| -> ContentStep {
        Box::new(move || {
            let log = log.clone();
            Box::pin(async move {
                log.push(name);
                Ok(())
            })
        })
    };
    let content = NativeContentSteps(vec![step(rig.log.clone(), "a"), step(rig.log.clone(), "b")]);

    let result = rig
        .start_with(StartForm::NoWorker, RunnerMode::Python, family, &content)
        .await;

    assert_eq!(
        rig.log.entries(),
        entries(&["hub", "config", "readiness", "a", "b", "epoch", "hook"]),
        "the content steps run in list order between readiness and the epoch read: {}",
        describe(&result)
    );
}

#[tokio::test(start_paused = true)]
async fn epoch_is_read_before_any_start_hook() {
    for form in [StartForm::Worker, StartForm::NoWorker] {
        let rig = Rig::new();
        let epoch = Arc::clone(&rig.epoch);
        let seen = rig.log.clone();
        let family = rig.family(move |_ctx| {
            seen.push(format!(
                "epoch reads {}",
                epoch.reads.load(Ordering::SeqCst)
            ));
            Ok(())
        });

        let result = rig.start(form, RunnerMode::Rust, family).await;

        assert!(
            rig.log.entries().contains(&"epoch reads 1".to_owned()),
            "{form:?}: the hook saw one epoch read: {:?} ({})",
            rig.log.entries(),
            describe(&result)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn fatal_hook_refuses_or_exits_as_its_form_says() {
    for form in [StartForm::Worker, StartForm::NoWorker] {
        for relaunch_could_clear in [false, true] {
            let rig = Rig::new();
            let family = rig.family(move |_ctx| {
                Err(HookError::Fatal {
                    message: "the fixture refuses to start".into(),
                    relaunch_could_clear,
                })
            });

            let result = rig.start(form, RunnerMode::Rust, family).await;

            if relaunch_could_clear {
                assert_eq!(
                    result.as_ref().err().map(ToString::to_string),
                    Some(format!(
                        "family {FAMILY} failed to start: the fixture refuses to start"
                    )),
                    "{form:?}: a fatal hook a relaunch could clear exits: {}",
                    describe(&result)
                );
            } else {
                assert_eq!(
                    describe(&result),
                    format!("Refused({FAMILY})"),
                    "{form:?}: a fatal hook no relaunch clears refuses with the family name"
                );
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_hook_refuses_with_its_public_reason() {
    for form in [StartForm::Worker, StartForm::NoWorker] {
        let rig = Rig::new();
        let family = rig.family(|_ctx| {
            Err(HookError::Refused {
                message: "the private cause".into(),
                public_reason: PublicRefusal("the public reason".into()),
            })
        });

        let result = rig.start(form, RunnerMode::Rust, family).await;

        assert_eq!(
            describe(&result),
            "Refused(the public reason)",
            "{form:?}: the refusal is the public reason alone"
        );
    }
}

/// The form is in the context whatever the family's backend; a proxied family's hook never runs.
#[tokio::test(start_paused = true)]
async fn the_start_form_reaches_the_family_context() {
    for (form, other) in [
        (StartForm::Worker, StartForm::NoWorker),
        (StartForm::NoWorker, StartForm::Worker),
    ] {
        for backend in [
            RouteBackend::Native,
            RouteBackend::Compare,
            RouteBackend::Proxy,
        ] {
            let rig = Rig::new();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let hook_seen = Arc::clone(&seen);
            let family = rig.family(move |ctx| {
                hook_seen
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(ctx.extension::<StartForm>().as_deref().copied());
                Ok(())
            });
            let mut prepare = rig.inputs(family);
            prepare.routes = BTreeMap::from([(FAMILY.to_owned(), backend)]);
            prepare.extensions.insert(other);

            let result = rig
                .start_over(form, RunnerMode::Rust, prepare, &rig.content)
                .await;

            let in_context = match &result {
                Ok(StartOutcome::Admitted(families)) => {
                    families.ctx.extension::<StartForm>().as_deref().copied()
                }
                _ => None,
            };
            assert_eq!(
                in_context,
                Some(form),
                "{form:?} {backend:?}: the started form replaces the caller's: {}",
                describe(&result)
            );
            let expected = match backend {
                RouteBackend::Proxy => Vec::new(),
                RouteBackend::Native | RouteBackend::Compare => vec![Some(form)],
            };
            assert_eq!(
                *seen.lock().unwrap_or_else(PoisonError::into_inner),
                expected,
                "{form:?} {backend:?}: what the start hook saw"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn before_bind_runs_no_gate() {
    for form in [StartForm::Worker, StartForm::NoWorker] {
        let rig = Rig::new();
        let family = rig.family(passes);

        let result = rig.start(form, RunnerMode::Rust, family).await;

        assert!(
            matches!(result, Ok(StartOutcome::Admitted(_))),
            "{form:?}: the Rust start is admitted: {}",
            describe(&result)
        );
        let known = [
            "verify",
            "hub",
            "config",
            "readiness",
            "content",
            "epoch",
            "hook",
        ];
        let log = rig.log.entries();
        assert!(
            log.iter().all(|entry| known.contains(&entry.as_str())),
            "{form:?}: before_bind runs no gate; the gate runs on the held lease: {log:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn schema_refusal_leaves_predecessor_backends_alive() {
    let detail = "binary-embedded schema identity v1 does not match database schema v2";
    let mut rig = Rig::new();
    rig.hub.verify = Box::new(move || {
        HubOutcome::Refused(HubRefusal::Verify(VerifyRefusal::drift(detail.to_owned())))
    });
    let family = rig.family(passes);

    let result = rig.start(StartForm::Worker, RunnerMode::Rust, family).await;

    assert_eq!(
        describe(&result),
        format!("Refused({VERIFY_REFUSED})"),
        "a worker-form verify refusal refuses with its public reason, before any lease or gate"
    );
    assert_eq!(
        rig.log.entries(),
        entries(&["verify"]),
        "nothing runs after the refused verify, so the lifetime and its gate never start"
    );
}

#[tokio::test(start_paused = true)]
async fn python_mode_and_no_worker_form_run_no_worker_verify() {
    let rig = Rig::new();
    let family = rig.family(passes);
    let result = rig
        .start(StartForm::Worker, RunnerMode::Python, family)
        .await;
    assert!(
        !rig.log.entries().contains(&"verify".to_owned()),
        "a Python-mode worker start verifies nothing itself: {}",
        describe(&result)
    );

    let rig = Rig::new();
    let family = rig.family(passes);
    let result = rig
        .start(StartForm::NoWorker, RunnerMode::Rust, family)
        .await;
    assert!(
        !rig.log.entries().contains(&"verify".to_owned()),
        "the no-worker hub step verifies; no separate verify runs: {}",
        describe(&result)
    );
}

/// Whether `home` holds a break-glass credential file.
fn credential_written(home: &std::path::Path) -> bool {
    gobby_core::break_glass::path(home).exists()
}

#[tokio::test(start_paused = true)]
async fn break_glass_written_in_both_rust_arms() {
    for form in [StartForm::Worker, StartForm::NoWorker] {
        let rig = Rig::new();
        let family = rig.family(passes);

        let result = rig.start(form, RunnerMode::Rust, family).await;

        assert!(
            matches!(result, Ok(StartOutcome::Admitted(_))),
            "{form:?}: the Rust start is admitted: {}",
            describe(&result)
        );
        let credential = gobby_core::break_glass::path(rig.home.path());
        assert!(
            credential_written(rig.home.path()),
            "{form:?}: the Rust start wrote {}",
            credential.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&credential)
                .expect("the credential's metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "{form:?}: the credential is owner-only");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn break_glass_failure_refuses_start() {
    for form in [StartForm::Worker, StartForm::NoWorker] {
        let rig = Rig::new();
        let family = rig.family(passes);
        // A home under a regular file can hold no credential.
        let blocker = rig.home.path().join("not-a-directory");
        std::fs::write(&blocker, b"a file").expect("the blocking file");
        let home = blocker.join("home");

        let result = rig
            .start_over(
                form,
                RunnerMode::Rust,
                rig.inputs_at(family, home),
                &rig.content,
            )
            .await;

        assert_eq!(
            describe(&result),
            "Refused(break-glass credential unavailable)",
            "{form:?}: a credential write failure refuses the start"
        );
        assert_eq!(
            rig.log.entries(),
            Vec::<String>::new(),
            "{form:?}: the credential write is the first step, so nothing else ran"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn python_mode_writes_nothing() {
    for form in [StartForm::Worker, StartForm::NoWorker] {
        let rig = Rig::new();
        let family = rig.family(passes);

        let result = rig.start(form, RunnerMode::Python, family).await;

        assert!(
            matches!(result, Ok(StartOutcome::Admitted(_))),
            "{form:?}: the Python-mode start is admitted: {}",
            describe(&result)
        );
        assert!(
            !credential_written(rig.home.path()),
            "{form:?}: a Python-mode start writes no credential; Python writes its own"
        );
        assert!(
            !capability_signing_key_path(rig.home.path()).exists(),
            "{form:?}: a Python-mode start creates no signing key; Python creates its own"
        );
    }
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn signing_key_is_created_once_in_both_rust_arms() {
    use std::os::unix::fs::PermissionsExt as _;

    for form in [StartForm::Worker, StartForm::NoWorker] {
        let rig = Rig::new();
        let path = capability_signing_key_path(rig.home.path());
        let mut keys = Vec::new();
        for _ in 0..2 {
            let result = rig.start(form, RunnerMode::Rust, rig.family(passes)).await;
            assert!(
                matches!(result, Ok(StartOutcome::Admitted(_))),
                "{form:?}: the Rust start is admitted: {}",
                describe(&result)
            );
            keys.push(std::fs::read(&path).expect("the start created the signing key"));
        }

        assert_eq!(keys[0], keys[1], "{form:?}: a second start keeps the key");
        let mode = std::fs::metadata(&path)
            .expect("the key's metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{form:?}: the key is owner-only");
    }
}

#[tokio::test(start_paused = true)]
async fn unusable_signing_key_does_not_stop_the_start() {
    for form in [StartForm::Worker, StartForm::NoWorker] {
        let rig = Rig::new();
        let path = capability_signing_key_path(rig.home.path());
        std::fs::create_dir(&path).expect("a directory where the key belongs");

        let result = rig.start(form, RunnerMode::Rust, rig.family(passes)).await;

        assert!(
            matches!(result, Ok(StartOutcome::Admitted(_))),
            "{form:?}: the start is admitted without a signing key: {}",
            describe(&result)
        );
        assert!(path.is_dir(), "{form:?}: the start replaced nothing");
    }
}
