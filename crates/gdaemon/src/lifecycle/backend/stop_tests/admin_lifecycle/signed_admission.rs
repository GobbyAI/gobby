//! Signed restarts through the real managed binding and Python's real verifier, over a seeded
//! run database. The fixture worker mints each request with Python's own helpers.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use axum::body::{Body, to_bytes};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use gobby_core::postgres::connect_readwrite_without_grant;
use serde_json::{Value, json};
use uuid::Uuid;

use super::super::*;
use super::guard_hub::{MACHINE, PROJECT, run_database};
use crate::admin_lifecycle::admission::{Caller, admit};
use crate::admin_lifecycle::bindings::WorkerManagedActivation;
use crate::admin_lifecycle::bodies::MANAGED_ACTIVATION_REFUSED;
use crate::admin_lifecycle::ports::AdminLifecyclePorts;
use crate::admin_lifecycle::tests::support::context;

const ADMIT: &str = "admit_managed_activation";
const HOLDER: &str = "fixture-restart-holder";
const PLAIN: &str = "fixture-plain-seat";
const QUERY: &str = "reason=a%20b";
const BODY: &str = "{\"reason\":\"fixture\"}";

/// One seeded seat: its session and its agent run.
#[derive(Clone, Copy)]
struct Seat {
    session: Uuid,
    run: Uuid,
}

/// The signed header values, as the fixture worker minted them.
#[derive(Clone)]
struct Minted {
    payload: String,
    nonce: String,
    mac: String,
}

struct Seats {
    holder: Seat,
    plain: Seat,
    ended: Seat,
}

/// A holder of `activate_daemon`, a seat without it, and a holder whose run has ended.
async fn seed(url: &str) -> Result<Seats> {
    let url = url.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut client = connect_readwrite_without_grant(&url)?;
        let mut transaction = client.transaction()?;
        for (name, capabilities) in [(HOLDER, json!(["activate_daemon"])), (PLAIN, json!([]))] {
            let definition = json!({
                "capabilities": capabilities,
                "prompts": {"agent": "fixture"},
                "workflows": {"rule_selectors": {"include": []}},
            });
            transaction.execute(
                "INSERT INTO agent_definitions (id, name, definition_json) \
                 VALUES ($1, $2, $3::text::jsonb)",
                &[&Uuid::new_v4(), &name, &definition.to_string()],
            )?;
        }
        let mut seat = |name: &str, status: &str, seq: i32| -> Result<Seat> {
            let seat = Seat {
                session: Uuid::new_v4(),
                run: Uuid::new_v4(),
            };
            transaction.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, \
                 status) VALUES ($1, $2, $3, 'codex', $4, $5, 'active')",
                &[
                    &seat.session,
                    &seat.session.to_string(),
                    &MACHINE,
                    &PROJECT,
                    &seq,
                ],
            )?;
            transaction.execute(
                "INSERT INTO session_variables (session_id, variables) \
                 VALUES ($1, $2::text::jsonb)",
                &[&seat.session, &json!({"_agent_type": name}).to_string()],
            )?;
            transaction.execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, \
                 status) VALUES ($1, $2, $3, 'codex', 'fixture', $4)",
                &[&seat.run, &MACHINE, &seat.session, &status],
            )?;
            Ok(seat)
        };
        let seats = Seats {
            holder: seat(HOLDER, "running", 1)?,
            plain: seat(PLAIN, "running", 2)?,
            ended: seat(HOLDER, "completed", 3)?,
        };
        transaction.commit()?;
        Ok(seats)
    })
    .await?
}

async fn mint(client: &WorkerOpClient, seat: Seat) -> Result<Minted> {
    let reply = client
        .invoke(
            "fixture.mint_signed",
            json!({
                "agent_run_id": seat.run.to_string(),
                "session_id": seat.session.to_string(),
                "project_id": PROJECT.to_string(),
                "machine_id": MACHINE.to_string(),
                "query": QUERY,
                "body": BASE64.encode(BODY),
            }),
            Instant::now() + OP_DEADLINE,
        )
        .await
        .map_err(|error| anyhow!("mint: {error:?}"))?;
    let text = |name: &str| {
        reply[name]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("mint answered {reply}"))
    };
    Ok(Minted {
        payload: text("payload")?,
        nonce: text("nonce")?,
        mac: text("mac")?,
    })
}

async fn advance_nonce_clock(client: &WorkerOpClient, seconds: u64) -> Result<()> {
    client
        .invoke(
            "fixture.advance_nonce_clock",
            json!({"seconds": seconds}),
            Instant::now() + OP_DEADLINE,
        )
        .await
        .map(drop)
        .map_err(|error| anyhow!("advance the nonce clock: {error:?}"))
}

/// The native admission's answer: `admitted`, or the refusal's status and body.
async fn answer(ports: &AdminLifecyclePorts, minted: &Minted, query: &str, body: &str) -> Value {
    let state = state(peer(), context(Path::new(""), RunnerMode::Rust, None));
    let (parts, body) = request(&format!("{RESTART_PATH}?{query}"))
        .header("x-gobby-signed-payload", &minted.payload)
        .header("x-gobby-signed-nonce", &minted.nonce)
        .header("x-gobby-signed-mac", &minted.mac)
        .body(Body::from(body.to_owned()))
        .unwrap()
        .into_parts();
    match admit(&state, ports, &parts, peer(), body).await {
        Ok(Caller::Signed) => json!("admitted"),
        Ok(other) => json!(format!("{other:?}")),
        Err(response) => {
            let status = response.status().as_u16();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            json!([status, body])
        }
    }
}

/// Python's op itself admits a request the fixture minted, so a refusal below is the case's own.
async fn raw_control(client: &WorkerOpClient, minted: &Minted) -> Result<Value, OpError> {
    let headers = json!([
        ["x-gobby-signed-payload", minted.payload],
        ["x-gobby-signed-nonce", minted.nonce],
        ["x-gobby-signed-mac", minted.mac],
    ]);
    client
        .invoke(
            ADMIT,
            json!({
                "method": "POST",
                "raw_path": RESTART_PATH,
                "query_string": QUERY,
                "body": BASE64.encode(BODY),
                "headers": headers.to_string(),
                "budget_ms": 4500,
            }),
            Instant::now() + OP_DEADLINE,
        )
        .await
}

type Observed = Vec<(&'static str, Value)>;

async fn cases(
    client: &WorkerOpClient,
    ports: &AdminLifecyclePorts,
    seats: &Seats,
) -> Result<(Result<Value, OpError>, Observed)> {
    let control = raw_control(client, &mint(client, seats.holder).await?).await;
    let mut seen = Observed::new();

    // A bad MAC is refused before the nonce is spent, so the genuine request is then admitted
    // once, and its replay is refused.
    let genuine = mint(client, seats.holder).await?;
    let forged = Minted {
        mac: "0".repeat(genuine.mac.len()),
        ..genuine.clone()
    };
    seen.push(("bad MAC", answer(ports, &forged, QUERY, BODY).await));
    seen.push((
        "tampered query",
        answer(ports, &genuine, "reason=other", BODY).await,
    ));
    seen.push(("tampered body", answer(ports, &genuine, QUERY, "{}").await));
    seen.push(("genuine", answer(ports, &genuine, QUERY, BODY).await));
    seen.push(("replayed nonce", answer(ports, &genuine, QUERY, BODY).await));

    // Another seat's payload with this seat's nonce and MAC.
    let first = mint(client, seats.holder).await?;
    let second = mint(client, seats.plain).await?;
    let crossed = Minted {
        payload: second.payload.clone(),
        ..first.clone()
    };
    seen.push((
        "crossed payload",
        answer(ports, &crossed, QUERY, BODY).await,
    ));
    seen.push((
        "seat without the capability",
        answer(ports, &second, QUERY, BODY).await,
    ));
    let ended = mint(client, seats.ended).await?;
    seen.push(("ended run", answer(ports, &ended, QUERY, BODY).await));

    // A nonce lives 30 s.
    let live = mint(client, seats.holder).await?;
    advance_nonce_clock(client, 20).await?;
    seen.push(("nonce at 20 s", answer(ports, &live, QUERY, BODY).await));
    let stale = mint(client, seats.holder).await?;
    advance_nonce_clock(client, 30).await?;
    seen.push(("stale nonce", answer(ports, &stale, QUERY, BODY).await));
    Ok((control, seen))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_restart_is_decided_by_pythons_verifier() -> Result<()> {
    let Some(run) = run_database().await? else {
        return Ok(());
    };
    let seats = seed(run.url()).await?;
    let home = tempfile::tempdir()?;
    let (writer, admission) = AdmissionWriter::new();
    let driver = Arc::try_unwrap(recovery_driver(Vec::new()))
        .ok()
        .expect("fresh recovery driver")
        .with_admission(writer);
    let mut config = stop_config(home.path(), &json!({"periodic_groups": [FREE_A, FREE_B]}));
    config.command[1] = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/managed_admission_worker.py")
        .into_os_string();
    config
        .environment
        .insert("DATABASE_URL".into(), run.url().into());
    let startup = Arc::new(Mutex::new(Vec::new()));
    let reports = startup.clone();
    config.reporter = Arc::new(move |line| lock(&reports).push(line.to_owned()));
    let probe = LeaseProbe::new(free_groups());
    let mut supervisor =
        BackendSupervisor::with_runner(None, claim(home.path()), config, RunnerMode::Rust)
            .with_periodic(probe.builder(), HUB)
            .with_recovery(Arc::new(driver));
    let status = supervisor.subscribe();
    let ops = supervisor.worker_ops();
    let mut lifecycle_ports = ports(Arc::new(Script::default()), supervisor.stop_control());
    lifecycle_ports.managed = Arc::new(WorkerManagedActivation::new(supervisor.worker_ops()));
    let life = Lifetime::new();
    let (exit, observed) = life
        .run(&mut supervisor, async {
            let (_pid, client) =
                serving_generation(&life, home.path(), 1, &status, &admission, &ops, None)
                    .await
                    .map_err(|state| anyhow!("the worker did not open {state}"))?;
            cases(&client, &lifecycle_ports, &seats).await
        })
        .await;
    assert!(exit.is_ok(), "supervisor failed: {exit:?}");
    let (control, seen) =
        observed.unwrap_or_else(|error| panic!("{error:#}; worker output: {:?}", *lock(&startup)));
    assert_eq!(control, Ok(json!({"admitted": true})), "the raw op control");
    let rejected = json!([
        401,
        {"error": "Request rejected", "code": "signed_request_rejected"}
    ]);
    assert_eq!(
        seen,
        vec![
            ("bad MAC", rejected.clone()),
            ("tampered query", rejected.clone()),
            ("tampered body", rejected.clone()),
            ("genuine", json!("admitted")),
            ("replayed nonce", rejected.clone()),
            ("crossed payload", rejected.clone()),
            (
                "seat without the capability",
                json!([403, {"detail": MANAGED_ACTIVATION_REFUSED}])
            ),
            (
                "ended run",
                json!([401, {"error": "Request rejected", "code": "run_inactive"}])
            ),
            ("nonce at 20 s", json!("admitted")),
            ("stale nonce", rejected),
        ]
    );
    Ok(())
}
