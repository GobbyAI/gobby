use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_daemon::lifecycle::worker_handshake::{
    ChannelError, ContentSteps, GenerationSource, WorkerCallError, WorkerChannel, WorkerSession,
};
use gobby_daemon::lifecycle::worker_phases::{
    WorkerStartError, initialize_phases, initialize_phases_with_native_content,
    initialize_phases_with_native_templates,
};
use gobby_daemon::startup::progress::StartupProgress;
use gobby_daemon::startup::sequence::{ContentStep, NativeContentSteps};
use serde_json::{Value, json};

const PHASES: [&str; 5] = [
    "storage_and_config",
    "content_refusal",
    "startup_content",
    "config_runtime",
    "runtime_services",
];

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Request { generation: u64, phase: String },
    NativePublication,
    NativeLandedImport,
}

type Events = Arc<Mutex<Vec<Event>>>;

#[derive(Default)]
struct Peer {
    requests: Vec<Vec<u8>>,
    events: Events,
    rejects_native_flag: bool,
}

impl WorkerChannel for Peer {
    async fn exchange(&mut self, request: &[u8], _limit: usize) -> Result<Vec<u8>, ChannelError> {
        let request_json: Value = serde_json::from_slice(request).expect("worker request JSON");
        let body = &request_json["body"];
        let index = self.requests.len();
        let phase = body["phase"].as_str().expect("phase name");
        let generation = request_json["generation"].as_u64().expect("generation");
        assert_eq!(phase, PHASES[index]);
        self.requests.push(request.to_vec());
        self.events.lock().unwrap().push(Event::Request {
            generation,
            phase: phase.to_owned(),
        });
        let mut response = json!({
            "protocol_version": request_json["protocol_version"],
            "generation": generation,
            "operation_id": request_json["operation_id"],
        });
        if self.rejects_native_flag && body.get("check_bundled_content").is_some() {
            response["error"] = json!({"code": "invalid_request", "message": "invalid request"});
        } else {
            response["result"] = json!({
                "phase": phase,
                "status": "ready",
                "next_phase": PHASES.get(index + 1),
                "message": null,
                "error_type": null,
            });
        }
        Ok(serde_json::to_vec(&response).expect("worker response JSON"))
    }
}

impl Peer {
    fn body(&self, index: usize) -> Value {
        serde_json::from_slice::<Value>(&self.requests[index]).expect("worker request JSON")["body"]
            .clone()
    }
}

fn native_publisher(events: Events) -> NativeContentSteps {
    let publish: ContentStep = Box::new(move || {
        let events = events.clone();
        Box::pin(async move {
            events.lock().unwrap().push(Event::NativePublication);
            Ok(())
        })
    });
    NativeContentSteps(vec![publish])
}

fn request(generation: u64, phase: &str) -> Event {
    Event::Request {
        generation,
        phase: phase.to_owned(),
    }
}

fn progress() -> StartupProgress {
    StartupProgress::with_clock(|| Duration::ZERO)
}

#[tokio::test]
async fn native_landed_import_skips_only_the_workers_landed_import() {
    let mut peer = Peer::default();
    let events = peer.events.clone();
    let importer: ContentStep = Box::new(move || {
        let events = events.clone();
        Box::pin(async move {
            events.lock().unwrap().push(Event::NativeLandedImport);
            Ok(())
        })
    });
    let mut session = WorkerSession::new(7).unwrap();

    initialize_phases_with_native_content(
        &mut peer,
        &mut session,
        ContentSteps::ALL,
        &progress(),
        None,
        Some(&importer),
    )
    .await
    .expect("initialize with a native landed importer");

    assert_eq!(
        peer.body(2),
        json!({"phase": "startup_content", "import_landed": false})
    );
    assert_eq!(peer.body(1), json!({"phase": "content_refusal"}));
    assert_eq!(
        *peer.events.lock().unwrap(),
        [
            request(7, "storage_and_config"),
            request(7, "content_refusal"),
            Event::NativeLandedImport,
            request(7, "startup_content"),
            request(7, "config_runtime"),
            request(7, "runtime_services"),
        ],
    );
}

#[tokio::test]
async fn failed_native_landed_import_stops_before_worker_startup_content() {
    let mut peer = Peer::default();
    let importer: ContentStep =
        Box::new(|| Box::pin(async { anyhow::bail!("synthetic private importer detail") }));
    let mut session = WorkerSession::new(7).unwrap();

    let error = initialize_phases_with_native_content(
        &mut peer,
        &mut session,
        ContentSteps::ALL,
        &progress(),
        None,
        Some(&importer),
    )
    .await
    .expect_err("a failed native landed import must stop startup");

    let WorkerStartError::PhaseFailed { phase, message, .. } = error else {
        panic!("expected startup content phase failure, got {error:?}");
    };
    assert_eq!(phase, "startup_content");
    assert_eq!(message, "Native landed workflow import failed");
    assert_eq!(
        *peer.events.lock().unwrap(),
        [
            request(7, "storage_and_config"),
            request(7, "content_refusal")
        ]
    );
}

#[tokio::test]
async fn native_content_runs_on_every_generation_before_worker_startup_content() {
    let generations = GenerationSource::default();
    let events = Events::default();
    let publisher = native_publisher(events.clone());
    for mut session in [
        WorkerSession::spawn(&generations).unwrap(),
        WorkerSession::spawn(&generations).unwrap(),
    ] {
        let generation = session.generation();
        let mut peer = Peer {
            events: events.clone(),
            ..Peer::default()
        };
        initialize_phases_with_native_templates(
            &mut peer,
            &mut session,
            ContentSteps::ALL,
            &progress(),
            Some(&publisher),
        )
        .await
        .expect("initialize generation");

        assert_eq!(
            *events.lock().unwrap(),
            [
                request(generation, "storage_and_config"),
                request(generation, "content_refusal"),
                Event::NativePublication,
                request(generation, "startup_content"),
                request(generation, "config_runtime"),
                request(generation, "runtime_services"),
            ],
        );
        assert_eq!(
            peer.body(1),
            json!({"phase": "content_refusal", "check_bundled_content": false})
        );
        assert_eq!(
            peer.body(2),
            json!({"phase": "startup_content", "sync_bundled": false})
        );
        events.lock().unwrap().clear();
    }
}

#[tokio::test]
async fn old_worker_refuses_before_native_publication_or_next_phase() {
    let mut peer = Peer {
        rejects_native_flag: true,
        ..Peer::default()
    };
    let publisher = native_publisher(peer.events.clone());
    let mut session = WorkerSession::new(7).unwrap();
    let result = initialize_phases_with_native_templates(
        &mut peer,
        &mut session,
        ContentSteps::ALL,
        &progress(),
        Some(&publisher),
    )
    .await;

    assert!(
        matches!(
            result,
            Err(WorkerStartError::Initialize(WorkerCallError::Refused(ref error)))
                if error.code == "invalid_request",
        ),
        "old worker must reject the new request: {result:?}"
    );
    assert_eq!(
        *peer.events.lock().unwrap(),
        [
            request(7, "storage_and_config"),
            request(7, "content_refusal")
        ]
    );
}

#[tokio::test]
async fn native_publication_failure_never_falls_back_to_the_worker() {
    let mut peer = Peer::default();
    let publisher = NativeContentSteps(vec![Box::new(|| {
        Box::pin(async { anyhow::bail!("synthetic native publisher failure") })
    })]);
    let mut session = WorkerSession::new(7).unwrap();
    let steps = ContentSteps {
        import_landed: false,
        ..ContentSteps::ALL
    };

    initialize_phases_with_native_templates(
        &mut peer,
        &mut session,
        steps,
        &progress(),
        Some(&publisher),
    )
    .await
    .expect("a native publication failure must not refuse worker startup");

    assert_eq!(peer.requests.len(), PHASES.len());
    assert_eq!(
        peer.body(2),
        json!({"phase": "startup_content", "sync_bundled": false, "import_landed": false}),
    );
}

#[tokio::test]
async fn inactive_native_owner_preserves_request_bytes() {
    let mut legacy = Peer::default();
    let mut inactive = Peer::default();
    let mut legacy_session = WorkerSession::new(7).unwrap();
    let mut inactive_session = WorkerSession::new(7).unwrap();
    initialize_phases(
        &mut legacy,
        &mut legacy_session,
        ContentSteps::ALL,
        &progress(),
    )
    .await
    .unwrap();
    initialize_phases_with_native_templates(
        &mut inactive,
        &mut inactive_session,
        ContentSteps::ALL,
        &progress(),
        None,
    )
    .await
    .unwrap();

    assert_eq!(inactive.requests, legacy.requests);
    assert_eq!(inactive.body(1), json!({"phase": "content_refusal"}));
    assert_eq!(inactive.body(2), json!({"phase": "startup_content"}));
}
