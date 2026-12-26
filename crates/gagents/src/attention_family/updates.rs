use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use axum::body::{Body, to_bytes};
use axum::http::request::Parts;
use axum::http::{Method, Response, StatusCode};
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::route_family::{Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim};
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use super::json_response;
use crate::attention::{
    AttentionEpisodeResult, AttentionState, AttentionStore, AttentionSubject, metadata_text,
    metadata_ttl,
};
use crate::host::{
    AttentionAnswer, AttentionHost, AttentionKey, ResponseTargetError, ResponseWrite,
};

type Reply = Response<Body>;

enum Reject {
    Admission(Refusal),
    Detail(StatusCode, Value),
}

impl Reject {
    fn into_response(self) -> Reply {
        match self {
            Self::Admission(refusal) => refusal.into_response(),
            Self::Detail(status, body) => json_response(status, json!({"detail": body})),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum UpdateRoute {
    Metadata,
    Seen,
    Respond,
}

impl UpdateRoute {
    pub(super) const fn claim(self) -> RouteClaim {
        RouteClaim {
            method: Some(Method::POST),
            path: PathMatch::Template(match self {
                Self::Metadata => "/api/attention/{}/metadata",
                Self::Seen => "/api/attention/{}/seen",
                Self::Respond => "/api/attention/{}/respond",
            }),
            gate: Gate::AfterRefusal,
            credential: Credential::AfterAuthenticate,
            peer: PeerRule::Any,
            kind: Kind::Any,
        }
    }

    pub(super) fn matched(parts: &Parts) -> Option<(Self, &str)> {
        let (entry, action) = parts
            .uri
            .path()
            .strip_prefix("/api/attention/")?
            .split_once('/')?;
        let route = match action {
            "metadata" => Self::Metadata,
            "seen" => Self::Seen,
            "respond" => Self::Respond,
            _ => return None,
        };
        route
            .claim()
            .matches(&parts.method, parts.uri.path(), false)
            .then_some((route, entry))
    }
}

/// One answer at a time for each entry.
pub(super) struct AttentionUpdates {
    entries: Mutex<BTreeMap<String, Weak<AsyncMutex<()>>>>,
}

impl AttentionUpdates {
    pub(super) const fn new() -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
        }
    }

    pub(super) async fn serve(
        &self,
        store: Option<&Arc<AttentionStore>>,
        host: Option<&Arc<dyn AttentionHost>>,
        route: UpdateRoute,
        raw_entry: &str,
        parts: &Parts,
        body: Body,
    ) -> Reply {
        match self
            .update(store, host, route, raw_entry, parts, body)
            .await
        {
            Ok(reply) => reply,
            Err(refusal) => refusal.into_response(),
        }
    }

    async fn update(
        &self,
        store: Option<&Arc<AttentionStore>>,
        host: Option<&Arc<dyn AttentionHost>>,
        route: UpdateRoute,
        raw_entry: &str,
        parts: &Parts,
        body: Body,
    ) -> Result<Reply, Reject> {
        let caller = writer(parts)?;
        // A payload contains at most 2,048 decoded text bytes. Allow for JSON escapes.
        let bytes = to_bytes(body, 64 * 1024)
            .await
            .map_err(|_| invalid("body"))?;
        let payload: Map<String, Value> =
            serde_json::from_slice(&bytes).map_err(|_| invalid("body"))?;
        let update = Update::parse(route, &payload)?;
        let store = store.ok_or_else(unavailable)?;
        let entry = decode_entry(raw_entry).ok_or_else(missing)?;
        match update {
            Update::Metadata { text, ttl_ms } => {
                // A producer can publish metadata before its durable subject exists.
                let metadata = store
                    .set_metadata(&entry, text, ttl_ms)
                    .await
                    .map_err(store_refusal)?;
                Ok(json_response(
                    StatusCode::OK,
                    json!({
                        "status": "updated", "entry_id": entry,
                        "metadata": {"text": metadata.text, "expires_at": metadata.expires_at},
                    }),
                ))
            }
            Update::Seen(attention_id) => {
                let subject = AttentionSubject::parse(&entry).ok_or_else(missing)?;
                let result = store
                    .mark_seen_for_subject(&entry, subject, attention_id)
                    .await
                    .map_err(store_refusal)?;
                require_applied(result)?;
                Ok(success("seen", &entry))
            }
            Update::Respond {
                attention_id,
                fingerprint,
                answer,
            } => {
                let subject = AttentionSubject::parse(&entry).ok_or_else(missing)?;
                let guard = self.lock_entry(&entry).await;
                let store = Arc::clone(store);
                let caller = caller.clone();
                let host = host.cloned();
                let probe = ResponseProbe {
                    entry,
                    subject,
                    attention_id: attention_id.to_owned(),
                    fingerprint: fingerprint.to_owned(),
                    answer,
                };
                // Accepted work keeps the entry guard if the HTTP requester disconnects, and the
                // lease it was admitted under.
                tokio::spawn(FenceCapture::carry(async move {
                    let _guard = guard;
                    respond(&store, host.as_deref(), &caller, probe).await
                }))
                .await
                .map_err(|_| unavailable())?
            }
        }
    }

    async fn lock_entry(&self, entry: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            entries.retain(|_, lock| lock.strong_count() > 0);
            entries
                .get(entry)
                .and_then(Weak::upgrade)
                .unwrap_or_else(|| {
                    let lock = Arc::new(AsyncMutex::new(()));
                    entries.insert(entry.to_owned(), Arc::downgrade(&lock));
                    lock
                })
        };
        lock.lock_owned().await
    }
}

fn decode_entry(raw: &str) -> Option<String> {
    // Decode one path segment without interpreting form delimiters or '+' as syntax.
    let escaped;
    let raw = if raw.contains(['+', '=', '&']) {
        escaped = raw
            .replace('+', "%2B")
            .replace('=', "%3D")
            .replace('&', "%26");
        &escaped
    } else {
        raw
    };
    form_urlencoded::parse(raw.as_bytes())
        .next()
        .filter(|(entry, _)| !entry.contains('/'))
        .map(|(entry, _)| entry.into_owned())
}

fn writer(parts: &Parts) -> Result<&Caller, Reject> {
    let refusal = |status, code| Reject::Admission(Refusal::new(status, Some(code)));
    match admission::of(parts) {
        Admission::Rejected(original) => Err(Reject::Admission(original.clone())),
        Admission::Unauthenticated => Err(refusal(StatusCode::UNAUTHORIZED, "missing_auth")),
        Admission::Admitted(caller) => match caller {
            Caller::ApiKey { .. } | Caller::Browser { .. } | Caller::BreakGlass => Ok(caller),
            Caller::BrowserConfined(_) => {
                Err(refusal(StatusCode::FORBIDDEN, "browser_route_forbidden"))
            }
            Caller::AgentRenewal(_) => Err(refusal(StatusCode::UNAUTHORIZED, "capability_expired")),
            _ => Err(refusal(StatusCode::UNAUTHORIZED, "route_not_permitted")),
        },
    }
}

enum Update<'a> {
    Metadata {
        text: &'a Value,
        ttl_ms: &'a Value,
    },
    Seen(&'a str),
    Respond {
        attention_id: &'a str,
        fingerprint: &'a str,
        answer: AttentionAnswer,
    },
}

impl<'a> Update<'a> {
    fn parse(route: UpdateRoute, body: &'a Map<String, Value>) -> Result<Self, Reject> {
        match route {
            UpdateRoute::Metadata if body.len() == 2 => Ok(Self::Metadata {
                text: body
                    .get("text")
                    .filter(|text| metadata_text(text).is_ok())
                    .ok_or_else(|| invalid("text"))?,
                ttl_ms: body
                    .get("ttl_ms")
                    .filter(|ttl| metadata_ttl(ttl).is_ok())
                    .ok_or_else(|| invalid("ttl_ms"))?,
            }),
            UpdateRoute::Seen if body.len() == 1 => {
                Ok(Self::Seen(required_text(body, "attention_id")?))
            }
            UpdateRoute::Respond if body.len() == 3 => Ok(Self::Respond {
                attention_id: required_text(body, "attention_id")?,
                fingerprint: required_text(body, "fingerprint").and_then(|fingerprint| {
                    (fingerprint.len() == 64
                        && fingerprint
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
                    .then_some(fingerprint)
                    .ok_or_else(|| invalid("fingerprint"))
                })?,
                answer: parse_answer(body.get("answer").ok_or_else(|| invalid("answer"))?)?,
            }),
            _ => Err(invalid("body")),
        }
    }
}

fn required_text<'a>(body: &'a Map<String, Value>, key: &str) -> Result<&'a str, Reject> {
    body.get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| invalid(key))
}

fn parse_answer(answer: &Value) -> Result<AttentionAnswer, Reject> {
    let fields = answer
        .as_object()
        .filter(|fields| {
            fields
                .keys()
                .all(|key| matches!(key.as_str(), "option" | "text" | "key"))
                && fields.values().filter(|value| !value.is_null()).count() == 1
        })
        .ok_or_else(|| invalid("answer"))?;
    if let Some(option) = fields.get("option").and_then(Value::as_i64) {
        return Ok(AttentionAnswer::Option(option));
    }
    if let Some(text) = fields.get("text").and_then(Value::as_str)
        && text.len() <= 2048
        && text
            .bytes()
            .all(|byte| byte == b'\n' || !byte.is_ascii_control())
    {
        return Ok(AttentionAnswer::Text(text.to_owned()));
    }
    let key = match fields.get("key").and_then(Value::as_str) {
        Some("enter") => AttentionKey::Enter,
        Some("escape") => AttentionKey::Escape,
        Some("tab") => AttentionKey::Tab,
        Some("up") => AttentionKey::Up,
        Some("down") => AttentionKey::Down,
        _ => return Err(invalid("answer")),
    };
    Ok(AttentionAnswer::Key(key))
}

struct ResponseProbe {
    entry: String,
    subject: AttentionSubject,
    attention_id: String,
    fingerprint: String,
    answer: AttentionAnswer,
}

async fn respond(
    store: &AttentionStore,
    host: Option<&dyn AttentionHost>,
    caller: &Caller,
    probe: ResponseProbe,
) -> Result<Reply, Reject> {
    let ResponseProbe {
        entry,
        subject,
        attention_id,
        fingerprint,
        answer,
    } = probe;
    let current = store
        .response_episode(&entry, subject)
        .await
        .map_err(store_refusal)?
        .ok_or_else(missing)?;
    if current.state.as_deref() != Some("blocked")
        || current.attention_id != attention_id
        || current.fingerprint.as_deref() != Some(fingerprint.as_str())
    {
        return Err(stale(&current.attention_id, current.fingerprint.as_deref()));
    }
    validate_answer(&current, &answer)?;
    let terminal = host
        .ok_or_else(|| target_refusal(ResponseTargetError::NoTerminal))?
        .response_terminal(&current, caller)
        .await
        .map_err(target_refusal)?;
    let remote = terminal.is_remote();
    if remote {
        let latest = store
            .response_episode(&entry, subject)
            .await
            .map_err(store_refusal)?
            .ok_or_else(missing)?;
        if !latest.same_response(&current) {
            return Err(stale(&latest.attention_id, latest.fingerprint.as_deref()));
        }
    } else {
        let observed = terminal.fingerprint().await.map_err(target_refusal)?;
        require_applied(
            store
                .clear_response_episode(subject, &current)
                .await
                .map_err(store_refusal)?,
        )?;
        if observed != fingerprint {
            terminal.redetect().await;
            let moved = store
                .response_episode(&entry, subject)
                .await
                .map_err(store_refusal)?;
            let moved = moved.as_ref().unwrap_or(&current);
            return Err(detail(
                StatusCode::CONFLICT,
                json!({
                    "code": "prompt_changed", "attention_id": moved.attention_id,
                    "fingerprint": moved.fingerprint,
                }),
            ));
        }
    }

    let action_key = format!("attention-respond:{attention_id}");
    let outcome = terminal.write(&action_key, &fingerprint, &answer).await;
    if remote
        && matches!(
            &outcome,
            ResponseWrite::Delivered | ResponseWrite::Indeterminate
        )
    {
        let cleared = store.clear_response_episode(subject, &current).await;
        if !matches!(cleared, Ok(AttentionEpisodeResult::Applied)) {
            return Err(injection_indeterminate());
        }
    }
    if !remote && !matches!(&outcome, ResponseWrite::Delivered) {
        terminal.redetect().await;
    }
    match outcome {
        ResponseWrite::Delivered => Ok(success("accepted", &entry)),
        ResponseWrite::Unavailable => Err(unavailable()),
        ResponseWrite::Indeterminate => Err(injection_indeterminate()),
        ResponseWrite::Refused {
            node_code: Some(code),
        } if remote => Err(detail(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"code": code, "stage": "none"}),
        )),
        ResponseWrite::Refused { .. } => Err(injection_failed()),
    }
}

fn validate_answer(state: &AttentionState, answer: &AttentionAnswer) -> Result<(), Reject> {
    if state.kind.as_deref() != Some("actionable")
        || state.reason.as_deref() == Some("composer_blocked")
    {
        return Err(detail(
            StatusCode::CONFLICT,
            json!({"code": "not_actionable"}),
        ));
    }
    if let AttentionAnswer::Option(option) = answer {
        let allowed: BTreeSet<_> = state.payload["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("option").and_then(Value::as_i64))
            .collect();
        if !allowed.contains(option) {
            return Err(detail(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"code": "invalid_option", "options": allowed}),
            ));
        }
    }
    Ok(())
}

fn require_applied(result: AttentionEpisodeResult) -> Result<(), Reject> {
    match result {
        AttentionEpisodeResult::Applied | AttentionEpisodeResult::AlreadySeen => Ok(()),
        AttentionEpisodeResult::Missing => Err(missing()),
        AttentionEpisodeResult::Stale {
            attention_id,
            fingerprint,
        } => Err(stale(&attention_id, fingerprint.as_deref())),
    }
}

fn store_refusal(error: DomainError) -> Reject {
    match error.class() {
        DomainErrorClass::Missing => missing(),
        DomainErrorClass::Validation => invalid("metadata"),
        _ => unavailable(),
    }
}

fn target_refusal(error: ResponseTargetError) -> Reject {
    match error {
        ResponseTargetError::NoTerminal => injection_failed(),
        ResponseTargetError::MachineNotFound => {
            detail(StatusCode::FORBIDDEN, json!({"code": "machine_not_found"}))
        }
        ResponseTargetError::MachineNotOwned => {
            detail(StatusCode::FORBIDDEN, json!({"code": "machine_not_owned"}))
        }
        ResponseTargetError::Unavailable => unavailable(),
    }
}

fn success(status: &str, entry_id: &str) -> Reply {
    json_response(
        StatusCode::OK,
        json!({"status": status, "entry_id": entry_id}),
    )
}

fn detail(status: StatusCode, body: Value) -> Reject {
    Reject::Detail(status, body)
}

fn invalid(field: &str) -> Reject {
    detail(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!([{"loc": ["body", field], "type": "value_error", "msg": "Invalid attention request"}]),
    )
}

fn stale(attention_id: &str, fingerprint: Option<&str>) -> Reject {
    detail(
        StatusCode::CONFLICT,
        json!({"code": "stale_episode", "attention_id": attention_id, "fingerprint": fingerprint}),
    )
}

fn injection_failed() -> Reject {
    detail(
        StatusCode::BAD_GATEWAY,
        json!({"code": "injection_failed", "stage": "none"}),
    )
}

fn injection_indeterminate() -> Reject {
    detail(
        StatusCode::BAD_GATEWAY,
        json!({"code": "injection_indeterminate", "stage": "partial"}),
    )
}

fn missing() -> Reject {
    detail(
        StatusCode::NOT_FOUND,
        json!({"code": "attention_not_found"}),
    )
}

fn unavailable() -> Reject {
    detail(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"code": "attention_unavailable"}),
    )
}
