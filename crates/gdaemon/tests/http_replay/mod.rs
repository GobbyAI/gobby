//! Replay driver for the v2 and v3 corpus.
//!
//! Each corpus case is observed through its own transport in proxy mode, and the observation is
//! classified against the case's recording. The golden adapters that replay the existing
//! fixture files through this driver live in `adapters`.
//!
//! Proxy self-replay is the fixture-validity gate. The observation is the recording itself, with
//! each normalized token re-expanded to a raw value that the case's normalizers map back to the
//! same token; `@pattern@` inside a response string becomes its rule's sample. The transport (the
//! front door, the WS route) is real; a CLI case runs its process only against a daemon its replay
//! names (`cli_observe`), so its self-replay is the recording. The database and `pg_notify` are
//! not observed in-process, so their observed values come from the
//! recording (the full-daemon leg owns those observers, a found line).

mod adapters;
#[cfg(unix)]
mod admin_auth_binding;
#[cfg(unix)]
mod admin_lifecycle;
#[cfg(all(test, unix))]
mod ai_switch;
#[cfg(test)]
mod auth_bootstrap;
#[cfg(test)]
mod auth_keys;
#[cfg(test)]
mod auth_login;
#[cfg(all(test, unix))]
mod auth_sign_in;
#[cfg(test)]
mod auth_status;
mod b64_json;
mod backend;
pub(crate) mod body_placeholders;
#[cfg(test)]
mod catalog_format_tests;
mod cited_fixture;
#[cfg(test)]
mod cited_fixture_tests;
#[cfg(test)]
mod cli_files_tests;
#[cfg(test)]
mod cli_key_tests;
mod cli_native;
#[cfg(test)]
mod cli_native_tests;
mod cli_observe;
#[cfg(test)]
mod cli_replay_tests;
#[cfg(unix)]
mod cli_sandbox;
mod cli_send_policy;
#[cfg(test)]
mod comms;
pub(crate) mod compare;
pub(crate) mod corpus;
mod corpus_pilot;
pub(crate) mod db_delta;
mod differential;
#[cfg(test)]
mod driver_tests;
#[cfg(test)]
mod edge_capture_tests;
#[cfg(test)]
mod external_argv_tests;
mod large_body;
pub(crate) mod mcp_session;
#[cfg(test)]
mod mcp_session_tests;
mod mcp_stdio;
#[cfg(test)]
mod native_answer_tests;
pub(crate) mod normalize;
#[cfg(test)]
mod path_owner_tests;
#[cfg(test)]
mod pilot_format_tests;
mod platform_http;
mod post_answer_wait;
#[cfg(test)]
mod post_answer_wait_tests;
pub(crate) mod secret_places;
#[cfg(test)]
mod secret_places_tests;
pub(crate) mod side_effects;
mod signed_headers;
#[cfg(test)]
mod skill_reference_tests;
mod soak;
mod summary;
mod text_alias;
#[cfg(test)]
mod text_alias_tests;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(unix)]
pub(crate) use backend::AgentBearer;
pub(crate) use backend::{Backends, Door, Presents, start_door_task};
use backend::{Leg, WsHop, start_ws_hop};
use body_placeholders::{contract_body_placeholders, expand_body_placeholders};
use compare::{first_difference, normalized_document, recorded_document};
use corpus::{
    Case, CorpusError, Kind, parse_case, recorded_db_delta, recorded_side_effects, under_response,
};
use db_delta::{DeltaError, Row, table_delta};
use differential::{DifferentialError, Observation, Verdict, compare_legs};
use gobby_daemon::front_door::waivers::{CaseSurface, WaiverManifest, is_native_extension};
use normalize::{NormalizeError, PATTERN, PATTERN_TOKEN, Window, normalize_document};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

#[cfg(unix)]
use crate::common::gw2_harness::GmcpStdio;
use crate::common::{TIMEOUT, frame, read_exact_into, start_front_door, ws_backend, ws_client};
#[cfg(unix)]
use crate::mcp_gw2_stdio::{replay_bound_mutation, start_mux_stdio_harness, teardown};

/// A final, unmasked text frame: the frame header of one text payload.
const TEXT_FIN: u8 = 0x81;

/// The classification of one replay: the Rust names of `passed`, `diff`, `waived`
/// and `native-extension`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Replay {
    Match,
    Diff { pointer: String },
    Waived { waiver: String },
    NativeExtension { waiver: String },
}

/// The step that restores a checkout's `gobby` entry point and its interpreter.
const SYNC_HINT: &str = "run `uv sync --frozen`";

/// A replay that cannot give an outcome. Its Debug form is written out so that a missing entry
/// point carries [`SYNC_HINT`] where the replay loops print it with `{:?}` or `expect`.
pub enum DriverError {
    Corpus(CorpusError),
    Normalize(NormalizeError),
    Delta(DeltaError),
    Differential(DifferentialError),
    Waiver(String),
    Io(std::io::Error),
    Shape(String),
    #[cfg(not(unix))]
    UnsupportedSealedCli,
    /// The `gobby` entry point the CLI case `case` runs needs `path`, which does not exist.
    MissingCli {
        case: String,
        path: PathBuf,
    },
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Corpus(error) => write!(f, "corpus: {error}"),
            Self::Normalize(error) => write!(f, "normalize: {error}"),
            Self::Delta(error) => write!(f, "db_delta: {error:?}"),
            Self::Differential(error) => write!(f, "differential: {error:?}"),
            Self::Waiver(detail) => write!(f, "waiver: {detail}"),
            Self::Io(error) => write!(f, "io: {error}"),
            Self::Shape(detail) => write!(f, "shape: {detail}"),
            #[cfg(not(unix))]
            Self::UnsupportedSealedCli => f.write_str("sealed live CLI replay requires Unix"),
            Self::MissingCli { case, path } => write!(
                f,
                "cli: {case} needs {}, which does not exist; {SYNC_HINT}",
                path.display()
            ),
        }
    }
}

impl std::fmt::Debug for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Corpus(error) => f.debug_tuple("Corpus").field(error).finish(),
            Self::Normalize(error) => f.debug_tuple("Normalize").field(error).finish(),
            Self::Delta(error) => f.debug_tuple("Delta").field(error).finish(),
            Self::Differential(error) => f.debug_tuple("Differential").field(error).finish(),
            Self::Waiver(detail) => f.debug_tuple("Waiver").field(detail).finish(),
            Self::Io(error) => f.debug_tuple("Io").field(error).finish(),
            Self::Shape(detail) => f.debug_tuple("Shape").field(detail).finish(),
            #[cfg(not(unix))]
            Self::UnsupportedSealedCli => f.write_str("UnsupportedSealedCli"),
            Self::MissingCli { case, path } => f
                .debug_struct("MissingCli")
                .field("case", case)
                .field("path", path)
                .field("hint", &SYNC_HINT)
                .finish(),
        }
    }
}

/// The transports one observation runs through. [`Transports::recorded`] is the self-replay: the
/// repo's `gobby` entry point and the recording's own WS reply frames, with no hop.
#[derive(Debug, Clone)]
pub struct Transports {
    /// The `gobby` entry point a CLI case runs.
    pub gobby: PathBuf,
    /// The daemon a CLI case runs against. With none, a self-replay answers it from its recording.
    pub cli_daemon_url: Option<String>,
    /// The replay target's run database, which a CLI case's sealed bootstrap names. With none, a
    /// CLI case run against a named daemon is refused before its child starts.
    pub cli_database_url: Option<String>,
    /// The text frames the WS stub sends in place of the recording's reply, when set.
    pub ws_reply: Option<Vec<String>>,
    /// A relay between the front door and the WS stub, when set.
    pub ws_hop: Option<WsHop>,
    /// Bytes the WS client sends on the same connection after the stub's reply. Empty for the
    /// recording.
    pub ws_after_reply: Vec<u8>,
    /// The wait between reading the stub's reply and writing `ws_after_reply`. Zero for the
    /// recording.
    pub ws_after_reply_delay: Duration,
    /// The backend an HTTP or MCP case is proxied to in place of the recording's stub, when set.
    pub http_backend: Option<std::net::SocketAddr>,
    /// Drive stdio MCP cases against the harness daemon. When unset, the standalone
    /// gmcp driver handles the two recorded `gobby:list_tools` cases.
    #[cfg(unix)]
    pub gmcp: Option<GmcpStdio>,
}

impl Transports {
    /// The self-replay transports: the repo's `gobby` entry point, the recorded WS reply, no hop.
    pub fn recorded() -> Self {
        Self {
            gobby: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.venv/bin/gobby"),
            cli_daemon_url: None,
            cli_database_url: None,
            ws_reply: None,
            ws_hop: None,
            ws_after_reply: Vec::new(),
            ws_after_reply_delay: Duration::ZERO,
            http_backend: None,
            #[cfg(unix)]
            gmcp: None,
        }
    }
}

/// Observe one case through its own transport in proxy mode: the response, the observed
/// `db_delta` (each entry a `db_delta::table_delta` output) and the captured side effects.
pub async fn observe(
    case: &Case,
    home: &Path,
    window: &Window,
    transports: &Transports,
) -> Result<Observation, DriverError> {
    observe_on(case, home, window, transports, &Door::compiled()).await
}

/// [`observe`] with every front door an HTTP or MCP case enters through built as `door` says:
/// its route families and its family context. WS and CLI cases take their own transports.
pub async fn observe_on(
    case: &Case,
    home: &Path,
    window: &Window,
    transports: &Transports,
    door: &Door,
) -> Result<Observation, DriverError> {
    let backend = transports.http_backend;
    match case.kind {
        Kind::Http => {
            let request = case
                .request
                .clone()
                .ok_or_else(|| shape(format!("{} has no request", case.name)))?;
            let recording = with_pattern_samples(case, recorded_response(case)?);
            observe_request(case, &request, recording, home, window, backend, door).await
        }
        Kind::Mcp => match mcp_session::transport(case) {
            Some("http") => {
                mcp_session::mcp_session_observe(case, home, window, backend, door).await
            }
            Some("stdio") => {
                #[cfg(unix)]
                if transports.gmcp.is_some() {
                    return observe_stdio(case, window, transports).await;
                }
                mcp_stdio::observe(case, window, backend).await
            }
            _ => {
                let request = mcp_request(case)?;
                // The MCP recording is the JSON-RPC body alone, served with a 200 JSON answer.
                let recording = json!({
                    "status": 200,
                    "headers": {"content-type": "application/json"},
                    "body": with_pattern_samples(case, recorded_response(case)?),
                });
                observe_request(case, &request, recording, home, window, backend, door).await
            }
        },
        Kind::Ws => observe_ws(case, window, transports).await,
        Kind::Cli => cli_observe::observe_cli(case, window, transports),
    }
}

/// Observe a stdio MCP case over the stdio transport: the workspace-built gmcp, driven by
/// `transports.gmcp` against its harness daemon, answers the case's call, and that JSON-RPC
/// reply is the observation. The caller selects the standalone stdio driver when this harness
/// driver is absent.
#[cfg(unix)]
async fn observe_stdio(
    case: &Case,
    window: &Window,
    transports: &Transports,
) -> Result<Observation, DriverError> {
    let Some(gmcp) = transports.gmcp.clone() else {
        return Err(DriverError::Differential(mcp_session::unsupported(case)));
    };
    let path = v3_manifest().with_file_name(format!("{}.json", case.name));
    let raw: Value = serde_json::from_slice(&std::fs::read(&path).map_err(DriverError::Io)?)
        .map_err(|error| shape(format!("{}: {error}", path.display())))?;
    let bound_mutation = bound_mux_case(case) && case.name != "mux_stdio_list_mcp_servers";
    let response = tokio::task::spawn_blocking(move || {
        if bound_mutation {
            replay_bound_mutation(&gmcp, &raw)
        } else {
            gmcp.replay(&raw)
        }
    })
    .await
    .map_err(|error| shape(format!("{}: the gmcp driver panicked: {error}", case.name)))?
    .map_err(shape)?;
    Ok(Observation {
        response,
        db_delta: self_db_delta(case, window)?,
        side_effects: self_side_effects(case, window)?,
    })
}

/// Classify one observation of `case` against the case's recording. The recorded
/// side and the observed side both carry the case's masks, so a masked value is equal on both.
pub fn classify(
    case: &Case,
    waivers: &WaiverManifest,
    observed: &Observation,
    window: &Window,
) -> Result<Replay, DriverError> {
    let recorded_db = recorded_db_delta(case).map_err(DriverError::Corpus)?;
    let recorded_side = recorded_side_effects(case).map_err(DriverError::Corpus)?;
    let (mut expected_response, waiver) = match case.waiver.as_deref() {
        None => (recorded_response(case)?, None),
        Some(id) => {
            waivers
                .cite(id, surface_of(case)?)
                .map_err(|error| DriverError::Waiver(error.to_string()))?;
            let native = case.native_response.clone().ok_or_else(|| {
                shape(format!(
                    "{}: a waived case has no native_response",
                    case.name
                ))
            })?;
            (native, Some(id))
        }
    };
    mcp_stdio::comparison_recording(case, &mut expected_response);
    let expected = masked_recording(
        case,
        &decoded_frames(case, expected_response),
        &recorded_db,
        &recorded_side,
        window,
    )?;
    let actual = normalized_document(
        case,
        &decoded_frames(case, observed.response.clone()),
        &observed.db_delta,
        &observed.side_effects,
        window,
    )
    .map_err(DriverError::Normalize)?;
    Ok(match first_difference(&expected, &actual) {
        Some(pointer) => Replay::Diff { pointer },
        None => match waiver {
            None => Replay::Match,
            Some(id) if is_native_extension(id) => Replay::NativeExtension {
                waiver: id.to_owned(),
            },
            Some(id) => Replay::Waived {
                waiver: id.to_owned(),
            },
        },
    })
}

/// The WS frames of a response decoded as JSON, as the Python corpus compares them: a frame that is
/// JSON text becomes its value, and any other frame stays text. Other kinds are unchanged.
fn decoded_frames(case: &Case, response: Value) -> Value {
    if case.kind != Kind::Ws {
        return response;
    }
    match response {
        Value::Array(frames) => Value::Array(
            frames
                .into_iter()
                .map(|frame| match frame {
                    Value::String(text) => {
                        serde_json::from_str(&text).unwrap_or(Value::String(text))
                    }
                    other => other,
                })
                .collect(),
        ),
        other => other,
    }
}

fn shape(detail: impl Into<String>) -> DriverError {
    DriverError::Shape(detail.into())
}

fn recorded_response(case: &Case) -> Result<Value, DriverError> {
    case.response
        .clone()
        .ok_or_else(|| shape(format!("{}: no recorded response", case.name)))
}

/// The surface a case presents to the waiver matcher.
fn surface_of(case: &Case) -> Result<CaseSurface<'_>, DriverError> {
    match case.kind {
        Kind::Http => {
            let request = case
                .request
                .as_ref()
                .ok_or_else(|| shape(format!("{} has no request", case.name)))?;
            Ok(CaseSurface::Http {
                method: request["method"].as_str().unwrap_or_default(),
                path: request["path"].as_str().unwrap_or_default(),
            })
        }
        _ => Ok(CaseSurface::Keyed {
            key: case
                .ledger_key
                .as_deref()
                .ok_or_else(|| shape(format!("{} has no ledger key", case.name)))?,
        }),
    }
}

/// The comparison document of the recording, with the case's masks applied and no rules: the
/// recorded side is compared as stored, with masks on both sides (Python `_comparison`).
fn masked_recording(
    case: &Case,
    response: &Value,
    db_delta: &[Value],
    side_effects: &[Value],
    window: &Window,
) -> Result<Value, DriverError> {
    let document = recorded_document(case, response, db_delta, side_effects);
    normalize_document(&document, &case.mask, &[], window).map_err(DriverError::Normalize)
}

/// An HTTP-shaped observation: the request goes through a listener whose family is proxied to a
/// stub that answers the recording (or to a refused address for a `down` case), or to `backend`
/// when one is given.
async fn observe_request(
    case: &Case,
    request: &Value,
    recording: Value,
    home: &Path,
    window: &Window,
    backend: Option<std::net::SocketAddr>,
    door: &Door,
) -> Result<Observation, DriverError> {
    let (mut request, recording, lengths) = expand_body_placeholders(request, recording)
        .map_err(|error| shape(format!("{}: {}", case.name, error.0)))?;
    if case.target != "backend"
        && let Some(bearer) = door.bearer()
    {
        request["headers"]["authorization"] = Value::String(bearer);
        if let Presents::Agent(agent) = &door.presents {
            for (name, value) in &agent.identity {
                request["headers"][*name] = Value::String(value.clone());
            }
        }
    }
    let request = &request;
    let mut leg = Leg(Vec::new()); // Stops the case's listener, then its stub, at `stop`.
    let (target, recorded) = if let Some(backend) = backend {
        (backend, None)
    } else if case.backend == "up" {
        let recorded = platform_http::case_target(case, &expanded(recording, window)).await;
        (recorded.addr, Some(recorded))
    } else {
        (crate::common::refused_addr().await, None)
    };
    // A backend case is sent to the backend listener itself; every other case enters through
    // the front door, which proxies its family to the backend.
    let addr = if case.target == "backend" {
        target
    } else {
        let path = request["path"].as_str().unwrap_or_default();
        let backends = Backends::all_proxied(&case.family, door.path_owner(path));
        let (addr, task) = start_door_task(door, &backends, target, home).await;
        leg.0.push(task);
        addr
    };
    let sent = platform_http::send_case(addr, request, case).await;
    leg.stop(recorded).await.map_err(DriverError::Io)?; // A target's accept or serve error fails the leg.
    let mut answer = sent.map_err(DriverError::Differential)?;
    // An MCP recording is the JSON-RPC body alone, so its observation is that body; an HTTP
    // recording is the status, the allowlisted headers and the body.
    let response = match case.kind {
        Kind::Mcp => answer["body"].take(),
        _ => answer,
    };
    Ok(Observation {
        response: contract_body_placeholders(response, &lengths, &case.b64json_answers),
        db_delta: self_db_delta(case, window)?,
        side_effects: self_side_effects(case, window)?,
    })
}

/// The MCP request of a case: `POST /api/mcp/<server>/tools/<tool>` with the arguments as body.
fn mcp_request(case: &Case) -> Result<Value, DriverError> {
    let invocation = case
        .invocation
        .as_ref()
        .ok_or_else(|| shape(format!("{} has no invocation", case.name)))?;
    let server = invocation["server"].as_str().unwrap_or_default();
    let tool = invocation["tool"].as_str().unwrap_or_default();
    Ok(json!({
        "method": "POST",
        "path": format!("/api/mcp/{server}/tools/{tool}"),
        "query": {},
        "headers": {},
        "body": invocation["arguments"].clone(),
    }))
}

/// A WS observation: the invocation frames go through the front door's terminal route to a stub
/// that answers the recorded reply frames.
async fn observe_ws(
    case: &Case,
    window: &Window,
    transports: &Transports,
) -> Result<Observation, DriverError> {
    let invocation = case
        .invocation
        .as_ref()
        .ok_or_else(|| shape(format!("{} has no invocation", case.name)))?;
    let sent: Vec<String> = text_list(&invocation["frames"], &case.name)?;
    let replies: Vec<String> = match &transports.ws_reply {
        Some(frames) => frames.clone(),
        None => expanded_frames(recorded_response(case)?, window, &case.name)?,
    };
    let client: Vec<u8> = sent
        .iter()
        .flat_map(|payload| frame(TEXT_FIN, payload.as_bytes(), true))
        .collect();
    let reply: Vec<u8> = replies
        .iter()
        .flat_map(|payload| frame(TEXT_FIN, payload.as_bytes(), false))
        .collect();
    let (backend, captured) = ws_backend(client.len(), reply.clone()).await;
    let upstream = match &transports.ws_hop {
        Some(hop) => start_ws_hop(backend, hop).await,
        None => backend,
    };
    let door = start_front_door(upstream).await;
    let (mut stream, head, mut received) = ws_client(door, "/api/terminals/ws").await;
    if !head.starts_with("HTTP/1.1 101") {
        return Err(shape(format!("the upgrade was refused: {head}")));
    }
    tokio::io::AsyncWriteExt::write_all(&mut stream, &client)
        .await
        .map_err(DriverError::Io)?;
    tokio::time::timeout(
        TIMEOUT,
        read_exact_into(&mut stream, &mut received, reply.len()),
    )
    .await
    .map_err(|_| shape("the WS reply timed out"))?;
    if !transports.ws_after_reply.is_empty() {
        tokio::time::sleep(transports.ws_after_reply_delay).await;
        tokio::time::timeout(
            TIMEOUT,
            tokio::io::AsyncWriteExt::write_all(&mut stream, &transports.ws_after_reply),
        )
        .await
        .map_err(|_| shape("the client frame after the reply timed out"))?
        .map_err(DriverError::Io)?;
    }
    read_until_close(&mut stream, &mut received).await?;
    // Closing the client ends the client leg, which is what the backend's capture waits for.
    drop(stream);
    // Neither bound's error may read as the refusal below: each names its bound instead.
    let unfinished = format!("the WS backend's capture did not end within {TIMEOUT:?}");
    let dropped = format!(
        "the WS backend dropped its capture: the client's stream stayed open past {TIMEOUT:?} \
         or the read failed"
    );
    let capture = tokio::time::timeout(TIMEOUT, captured)
        .await
        .map_err(|_| shape(unfinished))?
        .map_err(|_| shape(dropped))?;
    // The backend's capture holds every client byte it read up to the end of the client leg. A
    // rewritten invocation, or a frame the client sent after the reply however late, is a failed
    // replay.
    if capture.received != client {
        return Err(shape("client leg changed the invocation frames"));
    }
    Ok(Observation {
        response: json!(decode_text_frames(&received)?),
        db_delta: self_db_delta(case, window)?,
        side_effects: self_side_effects(case, window)?,
    })
}

/// Reads what else arrives on `stream` after the expected bytes, until the peer closes. A surplus
/// frame the peer sends before its close is observed however late it comes, never dropped for a
/// silence before it. A peer that has not closed within [`TIMEOUT`] fails the observation.
async fn read_until_close<S: tokio::io::AsyncRead + Unpin>(
    stream: &mut S,
    buffer: &mut Vec<u8>,
) -> Result<(), DriverError> {
    let read_all = async {
        let mut chunk = [0_u8; 4096];
        loop {
            match tokio::io::AsyncReadExt::read(stream, &mut chunk).await {
                Ok(0) => return Ok(()),
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                Err(error) => return Err(DriverError::Io(error)),
            }
        }
    };
    tokio::time::timeout(TIMEOUT, read_all)
        .await
        .map_err(|_| shape(format!("the peer did not close within {TIMEOUT:?}")))?
}

fn text_list(value: &Value, case: &str) -> Result<Vec<String>, DriverError> {
    value
        .as_array()
        .ok_or_else(|| shape(format!("{case}: expected a list of text frames")))?
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .ok_or_else(|| shape(format!("{case}: a frame is not text")))
        })
        .collect()
}

/// The recorded WS frames with tokens expanded inside each JSON frame, as text again. A token inside
/// a frame sits in a JSON value (`"client_id":"@uuid:1@"`), so the frame is parsed, expanded and
/// serialized; a frame that is not JSON is expanded as a whole string.
fn expanded_frames(
    response: Value,
    window: &Window,
    case: &str,
) -> Result<Vec<String>, DriverError> {
    Ok(text_list(&response, case)?
        .into_iter()
        .map(|text| match serde_json::from_str::<Value>(&text) {
            Ok(value) => expanded(value, window).to_string(),
            Err(_) => expand_token(&text, window, &mut 0),
        })
        .collect())
}

/// The text payloads of the unmasked server frames in `bytes`.
fn decode_text_frames(mut bytes: &[u8]) -> Result<Vec<String>, DriverError> {
    let mut payloads = Vec::new();
    while !bytes.is_empty() {
        if bytes.len() < 2 || bytes[0] != TEXT_FIN {
            return Err(shape("a server frame is not a final text frame"));
        }
        let (length, header) = match bytes[1] & 0x7f {
            short @ 0..=125 => (usize::from(short), 2),
            126 if bytes.len() >= 4 => (usize::from(u16::from_be_bytes([bytes[2], bytes[3]])), 4),
            127 if bytes.len() >= 10 => {
                let length = u64::from_be_bytes(bytes[2..10].try_into().expect("8 bytes"));
                (
                    usize::try_from(length).map_err(|_| shape("frame too long"))?,
                    10,
                )
            }
            _ => return Err(shape("a server frame header is truncated")),
        };
        if bytes.len() < header + length {
            return Err(shape("a server frame payload is truncated"));
        }
        let text = std::str::from_utf8(&bytes[header..header + length])
            .map_err(|_| shape("a server frame payload is not UTF-8"))?;
        payloads.push(text.to_owned());
        bytes = &bytes[header + length..];
    }
    Ok(payloads)
}

/// The observed `db_delta` of a self-replay: each entry's recorded rows, rebuilt as the before and
/// after snapshots, run through `table_delta` with the entry's own normalizers.
fn self_db_delta(case: &Case, window: &Window) -> Result<Vec<Value>, DriverError> {
    let recorded = recorded_db_delta(case).map_err(DriverError::Corpus)?;
    case.db_delta
        .iter()
        .zip(recorded)
        .map(|(entry, recorded)| {
            let (before, after) = rows_of_recording(&expanded(recorded, window))?;
            table_delta(&before, &after, entry, window).map_err(DriverError::Delta)
        })
        .collect()
}

/// The before and after snapshots a recorded `{added, removed, changed}` value came from. A
/// changed column is set on both sides of its key's row; other columns are absent on both sides.
fn rows_of_recording(recorded: &Value) -> Result<(Vec<Row>, Vec<Row>), DriverError> {
    let row_of = |value: &Value| {
        value
            .as_object()
            .cloned()
            .ok_or_else(|| shape("a recorded row is not an object"))
    };
    let mut before = Vec::new();
    let mut after = Vec::new();
    for value in recorded["added"].as_array().into_iter().flatten() {
        after.push(row_of(value)?);
    }
    for value in recorded["removed"].as_array().into_iter().flatten() {
        before.push(row_of(value)?);
    }
    let mut pairs: BTreeMap<String, (Row, Row)> = BTreeMap::new();
    for change in recorded["changed"].as_array().into_iter().flatten() {
        let key = change["key"]
            .as_object()
            .ok_or_else(|| shape("a recorded change has no key object"))?;
        let column = change["column"]
            .as_str()
            .ok_or_else(|| shape("a recorded change has no column"))?;
        let identity = Value::Object(key.clone()).to_string();
        let (left, right) = pairs
            .entry(identity)
            .or_insert_with(|| (key.clone(), key.clone()));
        // A denied column's change carries no values: two distinct stand-ins re-derive it.
        let changed_only = change.get("change").is_some();
        let side = |name: &str| match change.get(name) {
            Some(value) => value.clone(),
            None if changed_only => json!(format!("@denied:{name}@")),
            None => Value::Null,
        };
        left.insert(column.to_owned(), side("before"));
        right.insert(column.to_owned(), side("after"));
    }
    for (left, right) in pairs.into_values() {
        before.push(left);
        after.push(right);
    }
    Ok((before, after))
}

/// The observed side effects of a self-replay: each entry's recorded captures, expanded.
fn self_side_effects(case: &Case, window: &Window) -> Result<Vec<Value>, DriverError> {
    let recorded = recorded_side_effects(case).map_err(DriverError::Corpus)?;
    Ok(recorded
        .into_iter()
        .map(|captures| expanded(captures, window))
        .collect())
}

/// The recording with each normalized token re-expanded to a raw value that the case's normalizers
/// map back to the same token: `@uuid:N@` to a canonical UUID, `@seq@` to the next integer text in
/// the value's order, `@seq:N@` to the integer text N, `@ts@` to the window start, and `@ts:N@` to
/// N seconds after it, so the ranks come back in order. Every other value, masks included, is kept.
/// `@pattern@` sits inside a string, not as the whole of it, and is expanded by
/// [`with_pattern_samples`] instead.
pub(crate) fn expanded(value: Value, window: &Window) -> Value {
    let mut sequence = 0_u64;
    expand_value(value, window, &mut sequence)
}

fn expand_value(value: Value, window: &Window, sequence: &mut u64) -> Value {
    match value {
        Value::String(text) => Value::String(expand_token(&text, window, sequence)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| expand_value(item, window, sequence))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| (key, expand_value(item, window, sequence)))
                .collect::<Map<String, Value>>(),
        ),
        other => other,
    }
}

/// The recorded response of an HTTP or MCP case, as the case stores it, with every `@pattern@` in
/// the string at a case-level pattern rule's pointer (under `/response`) replaced by that rule's
/// sample. The loader holds each sample to a full match of its regex, so the replay's rule finds
/// one match wherever the recording has the token. Both loaders admit a pattern rule only there,
/// so no other placement reaches the replay: a rule on a WS or CLI response, a db_delta column, a
/// side-effect pointer, or a case-level pointer outside `/response` is refused at load.
fn with_pattern_samples(case: &Case, mut recording: Value) -> Value {
    for (pointer, spec) in &case.normalizers {
        let rule = (
            spec.get("name").and_then(Value::as_str),
            spec.get("sample").and_then(Value::as_str),
            under_response(pointer),
        );
        let (Some(PATTERN), Some(sample), Some(at)) = rule else {
            continue;
        };
        if let Some(Value::String(text)) = recording.pointer_mut(at) {
            *text = text.replace(PATTERN_TOKEN, sample);
        }
    }
    recording
}

fn expand_token(text: &str, window: &Window, sequence: &mut u64) -> String {
    if text == "@seq@" {
        *sequence += 1;
        return sequence.to_string();
    }
    if text == "@ts@" {
        return window
            .start
            .format(&Rfc3339)
            .expect("the window start formats as RFC 3339");
    }
    let rank = text
        .strip_prefix("@ts:")
        .and_then(|rest| rest.strip_suffix('@'))
        .and_then(|digits| digits.parse::<i64>().ok());
    if let Some(rank) = rank {
        return (window.start + time::Duration::seconds(rank))
            .format(&Rfc3339)
            .expect("a ranked instant formats as RFC 3339");
    }
    let seq_rank = text
        .strip_prefix("@seq:")
        .and_then(|rest| rest.strip_suffix('@'))
        .and_then(|digits| digits.parse::<u64>().ok());
    if let Some(seq_rank) = seq_rank {
        return seq_rank.to_string();
    }
    let number = text
        .strip_prefix("@uuid:")
        .and_then(|rest| rest.strip_suffix('@'))
        .and_then(|digits| digits.parse::<u64>().ok());
    match number {
        Some(number) => format!("00000000-0000-4000-8000-{number:012x}"),
        None => text.to_owned(),
    }
}

/// A per-run harness database on the isolated test hub that a probe's sealed run names. The hub
/// holds no such database: only a probe whose case declares a `db_delta` dials it, and that
/// probe's live snapshot fails loudly.
const PROBE_RUN_DATABASE_URL: &str =
    "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_harness_4242_0123456789ab";

fn contracts_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts")
}

fn v2_manifest() -> PathBuf {
    contracts_dir().join("http/manifest.json")
}

pub(crate) fn v3_manifest() -> PathBuf {
    contracts_dir().join("v3/manifest.json")
}

fn read_value(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).expect("read json")).expect("parse json")
}

fn manifest_len(path: &Path) -> usize {
    read_value(path)["cases"]
        .as_array()
        .expect("manifest cases")
        .len()
}

/// A window that holds every timestamp of the recorded corpus.
pub(crate) fn open_window() -> Window {
    Window {
        start: OffsetDateTime::UNIX_EPOCH,
        end: OffsetDateTime::from_unix_timestamp(4_102_444_800).expect("year 2100"),
    }
}

pub(crate) fn no_waivers() -> WaiverManifest {
    WaiverManifest::embedded().expect("embedded waiver manifest")
}

/// A manifest's cases as a proxied leg replays them. A waiver covers only the native answer, so a
/// proxied leg must still answer the Python recording of a waived case.
pub(crate) fn proxied_cases(manifest: &Path) -> Vec<Case> {
    let mut cases = corpus::load_manifest(manifest).expect("manifest");
    for case in &mut cases {
        case.waiver = None;
        case.native_response = None;
    }
    cases
}

fn v3_case(file: &str) -> (Value, Case) {
    let value = read_value(&contracts_dir().join("v3").join(file));
    let case = parse_case(&value).expect("v3 case");
    (value, case)
}

async fn assert_v2_proxy_cases<'a>(cases: impl IntoIterator<Item = &'a Case>) {
    let manifest = read_value(&v2_manifest());
    let backend_down = parse_case(&read_value(
        &contracts_dir().join("http/front_door_backend_down.json"),
    ))
    .expect("backend-down contract");
    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    for case in cases {
        let observed = observe(case, home.path(), &window, &Transports::recorded())
            .await
            .expect("observe");
        // Native parity is checked in http_contracts. With an unreachable backend,
        // the forced-Proxy leg returns the front door's outage response instead.
        let expected = if case.backend == "down"
            && manifest["families"][&case.family]["parity"].as_str() == Some("native")
        {
            &backend_down
        } else {
            case
        };
        let replay = classify(expected, &no_waivers(), &observed, &window).expect("classify");
        assert_eq!(replay, Replay::Match, "{} (proxy mode)", case.name);
    }
}

#[tokio::test]
async fn v2_down_cases_in_process() {
    let cases = proxied_cases(&v2_manifest());
    let down: Vec<&Case> = cases.iter().filter(|case| case.backend == "down").collect();
    assert_eq!(
        down.len(),
        18,
        "the v2 corpus has eighteen backend-down cases"
    );
    assert_v2_proxy_cases(down).await;
}

#[tokio::test]
async fn v2_proxy_driver_replay() {
    let cases = proxied_cases(&v2_manifest());
    assert_eq!(cases.len(), manifest_len(&v2_manifest()));
    assert_eq!(cases.len(), 32, "the v2 corpus has thirty-two cases");
    assert_v2_proxy_cases(&cases).await;
}

#[tokio::test]
async fn a_backend_case_is_read_and_replays_against_the_backend_listener() {
    let (mut value, _) = v3_case("comms_channel_status.json");
    value["target"] = json!("backend");
    let ordered: serde_json::Map<String, Value> = corpus_pilot::V3_KEY_ORDER
        .iter()
        .filter_map(|key| {
            value
                .get(*key)
                .map(|item| ((*key).to_owned(), item.clone()))
        })
        .collect();
    let case = parse_case(&Value::Object(ordered)).expect("a backend case loads");
    assert_eq!(case.target, "backend");
    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    let observed = observe(&case, home.path(), &window, &Transports::recorded())
        .await
        .expect("observe");
    assert_eq!(
        classify(&case, &no_waivers(), &observed, &window).expect("classify"),
        Replay::Match
    );
}

fn bound_mux_case(case: &Case) -> bool {
    case.kind == Kind::Mcp
        && mcp_session::transport(case) == Some("stdio")
        && matches!(
            case.name.as_str(),
            "mux_stdio_list_mcp_servers"
                | "mux_stdio_add_mcp_server"
                | "mux_stdio_remove_mcp_server"
                | "mux_stdio_import_mcp_server"
        )
}

#[test]
fn every_mux_stdio_recording_is_admitted() {
    let manifest = v3_manifest();
    let cases = proxied_cases(&manifest);
    let mut recorded_names: Vec<_> = std::fs::read_dir(manifest.parent().expect("v3 directory"))
        .expect("read v3 recordings")
        .map(|entry| entry.expect("v3 recording entry").file_name())
        .filter_map(|name| {
            let name = name.to_str()?.strip_suffix(".json")?;
            name.starts_with("mux_stdio_").then(|| name.to_owned())
        })
        .collect();
    recorded_names.sort_unstable();
    assert!(
        !recorded_names.is_empty(),
        "mux stdio recordings are present"
    );

    let mut admitted: Vec<_> = cases
        .iter()
        .filter(|case| {
            case.name.starts_with("mux_stdio_") && (mcp_stdio::admits(case) || bound_mux_case(case))
        })
        .map(|case| case.name.as_str())
        .collect();
    admitted.sort_unstable();
    assert_eq!(
        admitted, recorded_names,
        "every mux stdio recording must replay"
    );
}

#[test]
fn mux_stdio_refusal_adapts_only_the_exact_recorded_python_answer() {
    let (raw, case) = v3_case("mux_stdio_add_mcp_server_unbound.json");
    let recorded = raw["response"].clone();
    let mut native = recorded.clone();
    mcp_stdio::comparison_recording(&case, &mut native);

    let full_text = recorded["result"]["structuredContent"]["error"]
        .as_str()
        .expect("recorded error text");
    let (short_text, _) = full_text
        .split_once(" A Codex TUI ")
        .expect("the documented Python-only guidance");
    assert_eq!(native["result"]["structuredContent"]["error"], short_text);
    assert_eq!(
        native["result"]["content"][0]["text"],
        serde_json::to_string_pretty(&native["result"]["structuredContent"])
            .expect("text encoding"),
    );

    let mut changed_word = recorded.clone();
    changed_word["result"]["content"][0]["text"] = json!(
        recorded["result"]["content"][0]["text"]
            .as_str()
            .expect("recorded text block")
            .replacen("SessionStart", "SessionEnd", 1)
    );
    let mut changed_code = recorded.clone();
    changed_code["result"]["structuredContent"]["error_code"] = json!("elsewhere");
    let mut extra_field = recorded;
    extra_field["result"]["structuredContent"]["extra"] = json!(true);
    for changed in [changed_word, changed_code, extra_field] {
        let mut compared = changed.clone();
        mcp_stdio::comparison_recording(&case, &mut compared);
        assert_eq!(
            compared, changed,
            "a different refusal is compared verbatim"
        );
        assert_ne!(compared, native, "a different refusal fails the comparison");
    }
}

#[cfg(unix)]
#[test]
fn v3_cases_proxy_self_replay() {
    let (harness, _) = start_mux_stdio_harness();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a test runtime");
    runtime.block_on(replay_v3_cases(&harness.gmcp_stdio()));
    teardown(harness);
}

#[cfg(not(unix))]
#[tokio::test]
async fn v3_cases_proxy_self_replay() {
    replay_v3_cases().await;
}

async fn replay_v3_cases(#[cfg(unix)] gmcp: &GmcpStdio) {
    let cases = proxied_cases(&v3_manifest());
    let listed = manifest_len(&v3_manifest());
    // Other families' cases and unsupported platform bindings keep their pinned refusal.
    const STDIO_NOT_YET_REPLAYED: &[&str] = &[
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        mcp_stdio::BOUND_CASE,
        "projects_stdio_init_project",
        "projects_stdio_init_project_named",
        "mux_stdio_add_mcp_server_unbound",
        "mux_stdio_remove_mcp_server_unbound",
        "mux_stdio_import_mcp_server_unbound",
    ];
    let home = tempfile::tempdir().expect("home");
    let recorded = Transports::recorded();
    #[cfg(unix)]
    let gateway = Transports {
        gmcp: Some(gmcp.clone()),
        ..recorded.clone()
    };
    let mut replayed = 0;
    let mut stdio = Vec::new();
    let mut platform_refused = 0;
    for case in &cases {
        let bound_mux = bound_mux_case(case);
        #[cfg(unix)]
        let transports = if bound_mux { &gateway } else { &recorded };
        #[cfg(not(unix))]
        let transports = &recorded;
        let observed = observe(case, home.path(), &open_window(), transports).await;
        let admitted = (bound_mux && cfg!(unix)) || mcp_stdio::admits(case);
        if case.kind == Kind::Mcp && mcp_session::transport(case) == Some("stdio") && !admitted {
            assert!(
                matches!(
                    &observed,
                    Err(DriverError::Differential(
                        DifferentialError::Unsupported { .. }
                    ))
                ),
                "{} is refused as unsupported: {observed:?}",
                case.name
            );
            if bound_mux {
                platform_refused += 1;
            } else {
                stdio.push(case.name.as_str());
            }
            continue;
        }
        let observed = observed.expect("observe");
        let replay = classify(case, &no_waivers(), &observed, &open_window()).expect("classify");
        assert_eq!(replay, Replay::Match, "{} (proxy self-replay)", case.name);
        replayed += 1;
    }
    assert_eq!(
        stdio.as_slice(),
        STDIO_NOT_YET_REPLAYED,
        "the stdio cases not yet replayed are the pinned set"
    );
    assert_eq!(
        replayed + stdio.len() + platform_refused,
        listed,
        "every manifest case replays through the driver or is a pinned stdio case"
    );
}

/// `file` with a pattern rule on the string at `pointer` (under `/response`), whose recorded value
/// becomes `recorded`: the recording carries the `@pattern@` token where the run had its matches.
fn with_pattern_rule(file: &str, pointer: &str, recorded: &str) -> Case {
    let (mut value, _) = v3_case(file);
    *value
        .pointer_mut(pointer)
        .expect("the pointer names a recorded string") = json!(recorded);
    value["normalizers"] = json!({pointer: {
        "name": "pattern",
        "pattern": "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
        "sample": "00000000-0000-4000-8000-000000000001"
    }});
    parse_case(&value).expect("a case with a pattern rule loads")
}

#[tokio::test]
async fn a_pattern_token_self_replays_through_its_rules_sample() {
    let cases = [
        with_pattern_rule(
            "comms_channel_status.json",
            "/response/body/name",
            "corpus-@pattern@ then @pattern@",
        ),
        with_pattern_rule(
            "voice_mcp_list_vocab.json",
            "/response/result/whisper_prompt",
            "Gobby @pattern@ and @pattern@",
        ),
    ];
    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    let mut problems = Vec::new();
    for case in &cases {
        let replay = match observe(case, home.path(), &window, &Transports::recorded()).await {
            Ok(observed) => classify(case, &no_waivers(), &observed, &window),
            Err(error) => Err(error),
        };
        if !matches!(replay, Ok(Replay::Match)) {
            problems.push(format!("{}: {replay:?}", case.name));
        }
    }
    assert!(
        problems.is_empty(),
        "a recorded @pattern@ does not self-replay: {problems:?}"
    );
}

/// `case` with the string at a case-level `pointer` set to a recorded `@pattern@` token, where the
/// pointer's parent is an object or the text of one (a WS frame); otherwise `case` unchanged.
fn with_recorded_token(mut case: Value, pointer: &str) -> Value {
    let Some((parent, field)) = pointer.rsplit_once('/') else {
        return case;
    };
    match case.pointer_mut(parent) {
        Some(Value::Object(map)) => {
            map.insert(field.to_owned(), json!("probe-@pattern@"));
        }
        Some(Value::String(text)) => {
            if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(text) {
                map.insert(field.to_owned(), json!("probe-@pattern@"));
                *text = Value::Object(map).to_string();
            }
        }
        _ => {}
    }
    case
}

/// `case` with a recorded `@pattern@` token where the placement `row` puts its rule: the string
/// at a case-level pointer, a database delta's added row and changed column named by the
/// pointer, or the field at the pointer of a side-effect capture. Without a recorded token a
/// self-replay of such a case has nothing to expand.
fn with_placed_token(mut case: Value, row: &Value) -> Value {
    let pointer = row["pointer"].as_str().expect("pointer");
    match row["at"].as_str() {
        Some("db_delta") => {
            case["db_delta"][0]["recorded"] = json!({
                "added": [{"id": "probe-added", pointer: "added-@pattern@"}],
                "removed": [],
                "changed": [{
                    "key": {"id": "probe-changed"},
                    "column": pointer,
                    "before": "before-@pattern@",
                    "after": "after-@pattern@"
                }]
            });
            case
        }
        Some("side_effect") => {
            let (_, field) = pointer.rsplit_once('/').expect("a side-effect pointer");
            let mut capture = json!({"channel": "probe_events"});
            capture[field] = json!("payload-@pattern@");
            case["side_effects"][0]["recorded"] = json!([capture]);
            case
        }
        _ => with_recorded_token(case, pointer),
    }
}

#[tokio::test]
async fn a_pattern_rule_the_self_replay_cannot_expand_is_refused() {
    let vectors = read_value(&contracts_dir().join("pattern_normalizer_vectors.json"));
    let rules = vectors["rules"].as_array().expect("rules");
    let refused: Vec<(String, String, Value)> = vectors["placements"]
        .as_array()
        .expect("placements")
        .iter()
        .filter(|row| row["expect"] == "fail")
        .map(|row| {
            let spec = rules
                .iter()
                .find(|rule| rule["id"] == row["rule"])
                .map(|rule| rule["spec"].clone())
                .expect("a placement names a declared rule");
            let value = with_placed_token(pilot_format_tests::placed_case(row, &spec), row);
            let label = row["id"].as_str().expect("id").to_owned();
            let error = row["error"]
                .as_str()
                .expect("a refused placement names its error");
            (label, error.to_owned(), value)
        })
        .collect();
    let kinds: std::collections::BTreeSet<&str> = vectors["placements"]
        .as_array()
        .expect("placements")
        .iter()
        .filter(|row| row["expect"] == "fail")
        .filter_map(|row| row["kind"].as_str())
        .collect();
    assert!(
        kinds.contains("cli") && kinds.contains("ws"),
        "the refused placements include a cli and a ws row: {kinds:?}"
    );
    let branches: std::collections::BTreeMap<&str, bool> = vectors["placements"]
        .as_array()
        .expect("placements")
        .iter()
        .filter(|row| row["expect"] == "fail")
        .filter_map(|row| {
            let at = row["at"].as_str().filter(|at| *at != "response")?;
            let id = row["id"].as_str().expect("id");
            let carries = refused
                .iter()
                .any(|(label, _, value)| label == id && value.to_string().contains(PATTERN_TOKEN));
            Some((at, carries))
        })
        .fold(
            std::collections::BTreeMap::new(),
            |mut seen, (at, carries)| {
                *seen.entry(at).or_insert(true) &= carries;
                seen
            },
        );
    assert_eq!(
        branches,
        std::collections::BTreeMap::from([("db_delta", true), ("side_effect", true)]),
        "each refused db_delta and side_effect row carries a recorded token to expand"
    );

    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    let mut problems = Vec::new();
    for (label, refusal, value) in refused {
        let case = match parse_case(&value) {
            Err(error) if error.to_string().contains(&refusal) => continue,
            Err(error) => {
                problems.push(format!("{label}: refused for another reason: {error}"));
                continue;
            }
            Ok(case) => case,
        };
        let replay = match observe(&case, home.path(), &window, &Transports::recorded()).await {
            Ok(observed) => classify(&case, &no_waivers(), &observed, &window),
            Err(error) => Err(error),
        };
        if !matches!(replay, Ok(Replay::Match)) {
            problems.push(format!("{label}: admitted, and self-replays as {replay:?}"));
        }
    }
    assert!(
        problems.is_empty(),
        "a pattern rule the loader admits does not self-replay: {problems:?}"
    );
}

#[test]
fn cited_kinds_replay_waived() {
    // One synthetic cited case per kind (rule 16: synthetic definitions for behaviour). Its
    // native answer is the observation that is Waived; the recorded Python answer is a Diff.
    let mcp_response = |text: &str| json!({"jsonrpc": "2.0", "id": 1, "result": {"text": text}});
    let kinds = [
        (
            "http",
            "HTTP GET /probe/shared",
            json!({"method": "GET", "path": "/probe/shared", "query": {}, "headers": {}, "body": null}),
            json!({"status": 200, "headers": {}, "body": "python"}),
            json!({"status": 200, "headers": {}, "body": "native"}),
        ),
        (
            "mcp",
            "MCP HTTP gobby:list_tools",
            json!(null),
            mcp_response("python"),
            mcp_response("native"),
        ),
        (
            "ws",
            "WS message terminal_list",
            json!(null),
            json!(["{\"type\":\"python\"}"]),
            json!(["{\"type\":\"native\"}"]),
        ),
        (
            "cli",
            "CLI gobby schema",
            json!(null),
            json!({"exit": 0, "stdout": "python", "stderr": ""}),
            json!({"exit": 0, "stdout": "native", "stderr": ""}),
        ),
    ];
    let mut entries = Vec::new();
    let mut cases = Vec::new();
    for (kind, surface, request, python, native) in kinds {
        let id = format!("probe.{kind}.waived");
        let invocation = match kind {
            "mcp" => json!({
                "transport": "http", "server": "gobby", "tool": "list_tools", "arguments": {}
            }),
            "ws" => json!({"frames": ["{\"type\":\"terminal_list\"}"]}),
            "cli" => json!({"argv": ["schema", "--help"]}),
            _ => json!(null),
        };
        entries.push(json!({
            "id": id, "surface": surface,
            "behaviour": "The case answers its native contract.", "decision": "#25938",
            "replacement": "The asserted native_response."
        }));
        // Keys in the order the loader requires: request or invocation, then
        // response, the declared entries, mask, waiver and native_response.
        let mut case = serde_json::Map::new();
        for (key, value) in [
            ("schema_version", json!(3)),
            ("name", json!(format!("cited_{kind}"))),
            ("kind", json!(kind)),
            ("family", json!("probe")),
            ("backend", json!("up")),
            ("credential", json!("none")),
            ("ledger_key", json!(surface)),
        ] {
            case.insert(key.to_owned(), value);
        }
        if !request.is_null() {
            case.insert("request".to_owned(), request);
        }
        if !invocation.is_null() {
            case.insert("invocation".to_owned(), invocation);
        }
        for (key, value) in [
            ("response", python.clone()),
            ("db_delta", json!([])),
            ("side_effects", json!([])),
            ("normalizers", json!({})),
            ("mask", json!([])),
            ("waiver", json!(id)),
            ("native_response", native.clone()),
        ] {
            case.insert(key.to_owned(), value);
        }
        cases.push(Value::Object(case));
    }
    let waivers =
        WaiverManifest::parse(&json!({"schema_version": 1, "waivers": entries}).to_string())
            .expect("synthetic waiver manifest");
    for value in cases {
        let case = parse_case(&value).expect("cited case");
        let native_observed = Observation {
            response: value["native_response"].clone(),
            db_delta: Vec::new(),
            side_effects: Vec::new(),
        };
        let python_observed = Observation {
            response: value["response"].clone(),
            db_delta: Vec::new(),
            side_effects: Vec::new(),
        };
        let waiver = value["waiver"].as_str().expect("waiver id").to_owned();
        assert_eq!(
            classify(&case, &waivers, &native_observed, &open_window()).expect("classify native"),
            Replay::Waived {
                waiver: waiver.clone()
            },
            "{} on its native answer",
            case.name
        );
        assert!(
            matches!(
                classify(&case, &waivers, &python_observed, &open_window())
                    .expect("classify python"),
                Replay::Diff { .. }
            ),
            "{} on the Python answer is a diff",
            case.name
        );
    }
}

#[tokio::test]
async fn one_changed_db_delta_column_is_a_diff_on_self_replay_and_differential() {
    let (value, case) = v3_case("config_values_patch.json");
    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    let observed = observe(&case, home.path(), &window, &Transports::recorded())
        .await
        .expect("observe");
    assert_eq!(
        classify(&case, &no_waivers(), &observed, &window).expect("classify"),
        Replay::Match,
        "the recording replays unchanged"
    );

    // Self-replay: the recording changes one column of one changed row.
    let mut changed = value.clone();
    changed["db_delta"][0]["recorded"]["changed"][0]["after"] = json!(3);
    let changed_case = parse_case(&changed).expect("changed case");
    assert_eq!(
        classify(&changed_case, &no_waivers(), &observed, &window).expect("classify"),
        Replay::Diff {
            pointer: "/db_delta/0/recorded/changed/0/after".to_owned()
        }
    );

    // Differential: the native leg observes the changed column.
    let mut native = observed.clone();
    native.db_delta[0]["changed"][0]["after"] = json!(3);
    let verdict = compare_legs(&case, &window, &observed, &native).expect("compare legs");
    assert!(
        matches!(
            &verdict,
            Verdict::Diff { pointer } if pointer == "/db_delta/0/recorded/changed/0/after"
        ),
        "{verdict:?}"
    );
}

#[tokio::test]
async fn one_changed_side_effect_is_a_diff_on_self_replay_and_differential() {
    let (value, case) = v3_case("config_values_patch.json");
    let home = tempfile::tempdir().expect("home");
    let window = open_window();
    let observed = observe(&case, home.path(), &window, &Transports::recorded())
        .await
        .expect("observe");

    // Self-replay: the recording names another channel for its one capture.
    let mut changed = value.clone();
    changed["side_effects"][0]["recorded"][0]["channel"] = json!("other_channel");
    let changed_case = parse_case(&changed).expect("changed case");
    assert_eq!(
        classify(&changed_case, &no_waivers(), &observed, &window).expect("classify"),
        Replay::Diff {
            pointer: "/side_effects/0/recorded/0/channel".to_owned()
        }
    );

    // Differential: the native leg captured the other channel.
    let mut native = observed.clone();
    native.side_effects[0][0]["channel"] = json!("other_channel");
    let verdict = compare_legs(&case, &window, &observed, &native).expect("compare legs");
    assert!(
        matches!(
            &verdict,
            Verdict::Diff { pointer } if pointer == "/side_effects/0/recorded/0/channel"
        ),
        "{verdict:?}"
    );
}
