//! Blocking HTTP dialer, shared across blocking-pool requests.

use crate::{contract::WRAPPER_CONTRACT, handshake_bound, session_binding, terminal_context};
use anyhow::Context;
use gobby_core::grant::{DEFAULT_HANDSHAKE_BOUND, RUNTIME_CONFIG_PATH};
use gobby_core::session_credential::{self, SESSION_ID_HEADER, SessionCredential};
use gobby_core::{daemon_url::daemon_url_for_runtime, local_token, project};
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

#[cfg(test)]
#[path = "daemon/tests.rs"]
mod tests;

type Headers = BTreeMap<String, String>;

const RESTART_RETRY_PAUSE: Duration = Duration::from_millis(500);

/// The header naming a cancellable call's client-chosen id.
const CALL_ID_HEADER: &str = "X-Gobby-Call-Id";

/// The daemon route that cancels a call by its id in the caller's namespace.
const CANCEL_PATH: &str = "/api/mcp/tools/cancel";

/// The daemon route that rotates an expired managed capability for this execution.
const HANDSHAKE_PATH: &str = "/api/runtime/handshake";

/// The typed daemon error for a managed capability past its expiry.
const CAPABILITY_EXPIRED: &str = "capability_expired";

/// A daemon answer, or an unavailable answer for a request the daemon never received.
enum Answer {
    Final(Value),
    Undelivered(Value),
}

/// An HTTP answer proves the endpoint is running even when it is not ready.
#[derive(Debug, PartialEq, Eq)]
pub enum HealthProbe {
    Healthy,
    Answered(u16),
    Unreachable,
}

struct CachedState {
    auth: Headers,
    caller_project: Option<String>,
    last_preflight: Option<(String, Instant)>,
}

/// One process's identity and caches. Identity locks never span HTTP or preflight I/O.
pub struct Dialer {
    cwd: PathBuf,
    environment_session: Option<String>,
    terminal_context: String,
    agent: ureq::Agent,
    state: Mutex<CachedState>,
    tool_timeouts: Mutex<Option<BTreeMap<String, Duration>>>,
    /// The bound on one re-handshake, read once with the first tool lookup.
    handshake_bound: OnceLock<Duration>,
    /// Credentials the daemon handed out for Codex threads under the shared worker.
    thread_credentials: Mutex<BTreeMap<String, SessionCredential>>,
    /// Serializes re-handshakes so concurrent expiries never rotate the same execution
    /// at once. Unlike the identity locks, it is held across the handshake request.
    rehandshake: Mutex<()>,
}

thread_local! {
    /// The Codex thread the tool call running on this OS thread was made for.
    static CALL_THREAD: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Restores the previous call thread when a `for_thread` scope ends, even on panic.
struct CallThreadScope(Option<String>);

impl Drop for CallThreadScope {
    fn drop(&mut self) {
        let previous = self.0.take();
        CALL_THREAD.with(|thread| *thread.borrow_mut() = previous);
    }
}

/// Run `body` as a tool call Codex made for `thread`, so its requests bind to that thread.
///
/// The thread is scoped to the call, not kept on the dialer: one client under the shared
/// worker can serve concurrent calls from different threads.
pub fn for_thread<R>(thread: Option<String>, body: impl FnOnce() -> R) -> R {
    let _scope = CallThreadScope(CALL_THREAD.with(|current| current.replace(thread)));
    body()
}

pub(crate) fn call_thread() -> Option<String> {
    CALL_THREAD.with(|thread| thread.borrow().clone())
}

pub struct RequestOptions<'a> {
    pub project_id: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub timeout: Duration,
    pub preflight: bool,
    pub params: &'a [(&'a str, &'a str)],
    /// The client-chosen id of a call the client can cancel, sent as its call-id header.
    pub call_id: Option<&'a str>,
    /// The cancellation state of that call; every send is admitted through it.
    pub dispatch: Option<&'a CallDispatch>,
    /// A lookup made on the call's behalf: its sends stop once the call is cancelled, but
    /// never record or replace the call's cancel binding.
    pub observe_only: bool,
}

impl Default for RequestOptions<'_> {
    fn default() -> Self {
        Self {
            project_id: None,
            session_id: None,
            timeout: Duration::from_secs(30),
            preflight: false,
            params: &[],
            call_id: None,
            dispatch: None,
            observe_only: false,
        }
    }
}

/// The context one attempt of a cancellable call was sent with: its endpoint, caller
/// headers and the credential it presented. A cancel reuses exactly this context.
/// Deliberately not `Debug`: it holds the caller's bearer.
pub(crate) struct CancelBinding {
    base: String,
    headers: Headers,
    auth: Headers,
    /// The shared-host thread binding the attempt presented, if any.
    thread_binding: Option<(String, SessionCredential)>,
}

enum DispatchPhase {
    /// Nothing has been sent yet.
    Pending,
    /// An attempt was admitted with this context.
    Sent(CancelBinding),
    Cancelled,
}

/// The per-call cancellation state shared by the call, its blocking worker and its
/// cancel. Once cancelled, no further attempt of the call is admitted.
pub struct CallDispatch {
    call_id: String,
    phase: Mutex<DispatchPhase>,
}

impl Default for CallDispatch {
    fn default() -> Self {
        Self::new()
    }
}

impl CallDispatch {
    pub fn new() -> Self {
        Self {
            call_id: uuid::Uuid::new_v4().to_string(),
            phase: Mutex::new(DispatchPhase::Pending),
        }
    }

    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    fn phase(&self) -> MutexGuard<'_, DispatchPhase> {
        self.phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn is_cancelled(&self) -> bool {
        matches!(*self.phase(), DispatchPhase::Cancelled)
    }

    /// Mark an attempt in flight with `binding`, unless the call was cancelled.
    fn admit(&self, binding: CancelBinding) -> bool {
        let mut phase = self.phase();
        if matches!(*phase, DispatchPhase::Cancelled) {
            return false;
        }
        *phase = DispatchPhase::Sent(binding);
        true
    }

    /// Cancel the call. Returns the context of the attempt in flight the first time
    /// only, and nothing when no attempt was ever sent.
    pub(crate) fn cancel(&self) -> Option<CancelBinding> {
        match std::mem::replace(&mut *self.phase(), DispatchPhase::Cancelled) {
            DispatchPhase::Sent(binding) => Some(binding),
            DispatchPhase::Pending | DispatchPhase::Cancelled => None,
        }
    }
}

/// The local answer for a call the client cancelled before it was sent. rmcp drops it.
pub(crate) fn cancelled_call() -> Value {
    json!({"success": false, "error": "the client cancelled this call"})
}

/// A caller's id as a header value. HTTP would drop padding and name another session or
/// project, so a padded id is refused with the text of Python's client.
fn unpadded(id: &str) -> anyhow::Result<&str> {
    anyhow::ensure!(
        id.trim_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']) == id,
        "Illegal header value b'{}'",
        id.as_bytes().escape_ascii()
    );
    Ok(id)
}

impl Dialer {
    /// Probe the current endpoint without authentication, retries, or starting anything.
    pub fn probe_health(&self) -> anyhow::Result<HealthProbe> {
        let base = daemon_url_for_runtime()?;
        let answer = self
            .agent
            .get(&format!("{}/api/health", base.trim_end_matches('/')))
            .timeout(Duration::from_secs(2))
            .call();
        Ok(match answer {
            Ok(response) if response.status() == 200 => HealthProbe::Healthy,
            Ok(response) | Err(ureq::Error::Status(_, response)) => {
                HealthProbe::Answered(response.status())
            }
            Err(ureq::Error::Transport(_)) => HealthProbe::Unreachable,
        })
    }

    pub fn new() -> anyhow::Result<Self> {
        Self::with_context(&std::env::current_dir()?, terminal_context::capture())
    }

    /// Capture identity for an explicit working directory and terminal context.
    pub fn with_context(cwd: &Path, terminal: Map<String, Value>) -> anyhow::Result<Self> {
        Ok(Self {
            cwd: cwd.to_owned(),
            environment_session: env_value("GOBBY_SESSION_ID"),
            terminal_context: terminal_context::serialize(&terminal),
            // No idle pool: a kept-alive socket can outlive its daemon process, and a
            // request sent on it after a restart fails (ureq 2's pool liveness peek even
            // surfaces the reset as an error). Loopback connects are cheap.
            agent: ureq::AgentBuilder::new()
                .redirects(0)
                .max_idle_connections(0)
                .build(),
            tool_timeouts: Mutex::new(None),
            handshake_bound: OnceLock::new(),
            thread_credentials: Mutex::new(BTreeMap::new()),
            rehandshake: Mutex::new(()),
            state: Mutex::new(CachedState {
                // Only a managed run carries the machine key; an unspawned client never
                // reads it.
                auth: if session_credential::is_managed_environment() {
                    auth_headers()?
                } else {
                    Headers::new()
                },
                caller_project: caller_project(cwd),
                last_preflight: None,
            }),
        })
    }

    /// The directory the dialer was created in.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Capture the daemon's active tool budgets once, without locking target I/O. A lookup
    /// for a call observes that call's cancellation, including after waiting for the
    /// lookup lock, and carries neither its call id nor its cancel binding.
    pub(crate) fn tool_timeout(
        &self,
        tool: &str,
        dispatch: Option<&CallDispatch>,
    ) -> Option<Duration> {
        let cancelled = || dispatch.is_some_and(CallDispatch::is_cancelled);
        if cancelled() {
            return None;
        }
        let mut cached = self.tool_timeouts.lock().ok()?;
        if cached.is_none() {
            if cancelled() {
                return None;
            }
            self.read_handshake_bound(dispatch);
            let answer = self.request(
                "GET",
                "/api/mcp/bridge/tool-timeouts",
                None,
                RequestOptions {
                    timeout: Duration::from_secs(2),
                    dispatch,
                    observe_only: true,
                    ..RequestOptions::default()
                },
            );
            if answer["success"] != true {
                return None;
            }
            let inventory = answer["tool_timeouts"].as_object()?;
            *cached = Some(
                inventory
                    .iter()
                    .filter_map(|(name, value)| {
                        let seconds = value.as_f64().or_else(|| value.as_str()?.parse().ok())?;
                        let duration = Duration::try_from_secs_f64(seconds).ok()?;
                        Some((name.clone(), duration))
                    })
                    .collect(),
            );
        }
        cached.as_ref()?.get(tool).copied()
    }

    /// Read the re-handshake bound once per dialer, while the held credential still works.
    /// A call cancelled during the read records nothing, so a later lookup reads again.
    fn read_handshake_bound(&self, dispatch: Option<&CallDispatch>) {
        if self.handshake_bound.get().is_some() {
            return;
        }
        let answer = self.request(
            "GET",
            RUNTIME_CONFIG_PATH,
            None,
            RequestOptions {
                timeout: handshake_bound::CONFIG_READ_TIMEOUT,
                dispatch,
                observe_only: true,
                ..RequestOptions::default()
            },
        );
        if dispatch.is_some_and(CallDispatch::is_cancelled) {
            return;
        }
        let _ = self
            .handshake_bound
            .set(handshake_bound::from_config_answer(&answer));
    }

    /// The caller's project: the cached id, or the one `.gobby/project.json` names under the cwd.
    pub fn caller_project_id(&self) -> Option<String> {
        let cached = self
            .cached()
            .ok()
            .and_then(|state| state.caller_project.clone());
        cached.or_else(|| caller_project(&self.cwd))
    }

    pub fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        options: RequestOptions<'_>,
    ) -> Value {
        // A hold call that never reached the daemon waits out a planned restart.
        let deadline = Instant::now() + crate::restart_hold::retry_budget(path, options.timeout);
        loop {
            match self.request_inner(method, path, body, &options) {
                Ok(Answer::Final(value)) => return value,
                Ok(Answer::Undelivered(value)) => {
                    if Instant::now() + RESTART_RETRY_PAUSE >= deadline
                        || !crate::restart_hold::retries(path)
                    {
                        return value;
                    }
                    std::thread::sleep(RESTART_RETRY_PAUSE);
                }
                Err(error) => return json!({"success": false, "error": error.to_string()}),
            }
        }
    }

    fn cached(&self) -> anyhow::Result<MutexGuard<'_, CachedState>> {
        self.state
            .lock()
            .map_err(|_| anyhow::anyhow!("dialer cache lock poisoned"))
    }

    /// Reread the managed credential and publish it to other calls once `admit` accepts an
    /// attempt that presents it. None for a cancelled call, which publishes nothing. The
    /// cache lock spans the read and the publication, so an older read never replaces a
    /// newer credential; no request is sent under it.
    fn refresh_auth(
        &self,
        dispatch: Option<&CallDispatch>,
        admit: impl FnOnce(&Headers) -> bool,
    ) -> anyhow::Result<Option<Headers>> {
        let mut state = self.cached()?;
        if dispatch.is_some_and(CallDispatch::is_cancelled) {
            return Ok(None);
        }
        let fresh = auth_headers()?;
        if !admit(&fresh) {
            return Ok(None);
        }
        state.auth = fresh.clone();
        Ok(Some(fresh))
    }

    /// The credential for `thread`, cached or exchanged from the daemon. None until the
    /// thread's start has registered it to this worker and its session row exists, and for
    /// a call cancelled before the exchange.
    fn thread_binding(
        &self,
        base: &str,
        thread: &str,
        dispatch: Option<&CallDispatch>,
    ) -> Option<SessionCredential> {
        if let Some(credential) = self.thread_credentials.lock().ok()?.get(thread) {
            return Some(credential.clone());
        }
        let machine_key = local_token::read_api_key_for_runtime().ok()?;
        if dispatch.is_some_and(CallDispatch::is_cancelled) {
            return None;
        }
        let credential = exchange_thread_credential(&self.agent, base, &machine_key, thread)?;
        self.thread_credentials
            .lock()
            .ok()?
            .insert(thread.to_owned(), credential.clone());
        Some(credential)
    }

    fn request_inner(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        options: &RequestOptions<'_>,
    ) -> anyhow::Result<Answer> {
        // A cancelled call resolves no binding, exchanges nothing and sends nothing more.
        if options.dispatch.is_some_and(CallDispatch::is_cancelled) {
            return Ok(Answer::Final(cancelled_call()));
        }
        // An unspawned client sends only its own session's credential. Without one it
        // refuses locally, before any connection, so the machine key never travels for it.
        let managed = session_credential::is_managed_environment();
        // A restart may change the port; resolve the endpoint on every request.
        let base = daemon_url_for_runtime()?.trim_end_matches('/').to_owned();
        let mut binding = session_binding::cli_binding();
        let mut bound_thread = None;
        if binding.is_none() && session_binding::under_shared_host() {
            bound_thread = call_thread();
            binding = bound_thread
                .as_deref()
                .and_then(|thread| self.thread_binding(&base, thread, options.dispatch));
        }
        if !managed && binding.is_none() {
            if options.dispatch.is_some_and(CallDispatch::is_cancelled) {
                return Ok(Answer::Final(cancelled_call()));
            }
            return Ok(Answer::Final(unbound_refusal()));
        }
        if options.preflight {
            let recent = self
                .cached()?
                .last_preflight
                .as_ref()
                .is_some_and(|(url, when)| url == &base && when.elapsed() < Duration::from_secs(5));
            if !recent {
                let response = self
                    .agent
                    .get(&format!("{base}/api/health"))
                    .timeout(Duration::from_secs(2))
                    .call();
                match response {
                    Ok(response) if response.status() == 200 => {
                        self.cached()?.last_preflight = Some((base.clone(), Instant::now()));
                    }
                    Err(ureq::Error::Status(503, response)) => {
                        let text = response.into_string()?;
                        if let Some(detail) = backend_unavailable(&text) {
                            return Ok(Answer::Undelivered(unavailable(&base, &detail)));
                        }
                        return Ok(Answer::Undelivered(unavailable(
                            &base,
                            "health check could not connect within 2s or got an unhealthy answer",
                        )));
                    }
                    // Busy read timeouts are tolerated but never cached as success.
                    Err(ureq::Error::Transport(error)) if is_timeout(&error) => {}
                    _ => {
                        return Ok(Answer::Undelivered(unavailable(
                            &base,
                            "health check could not connect within 2s or got an unhealthy answer",
                        )));
                    }
                }
            }
        }
        let caller = self
            .cached()?
            .caller_project
            .clone()
            .or_else(|| caller_project(&self.cwd));
        if caller.is_some() {
            self.cached()?.caller_project = caller.clone();
        }
        let mut headers = Headers::from([(
            WRAPPER_CONTRACT.protocol_version_header.clone(),
            WRAPPER_CONTRACT.protocol_version.clone(),
        )]);
        if let Some(project) = options
            .project_id
            .filter(|id| !id.is_empty())
            .map(unpadded)
            .transpose()?
            .or(caller.as_deref())
        {
            headers.insert("X-Gobby-Project-Id".into(), project.into());
        }
        if let Some(caller) = caller {
            headers.insert("X-Gobby-Caller-Project-Id".into(), caller);
        }
        // An unspawned client presents its CLI's session credential and names the
        // session; it sends no terminal context.
        let session = self
            .environment_session
            .as_deref()
            .or_else(|| options.session_id.filter(|id| !id.is_empty()));
        if let Some(record) = &binding {
            headers.insert(SESSION_ID_HEADER.into(), record.session_id.clone());
        } else if let Some(session) = session {
            let session = match self.environment_session {
                Some(_) => session,
                None => unpadded(session)?,
            };
            headers.insert("X-Gobby-Session-Id".into(), session.into());
        } else {
            headers.insert(
                "X-Gobby-Terminal-Context".into(),
                self.terminal_context.clone(),
            );
        }
        if let Some(run) = env_value("GOBBY_AGENT_RUN_ID") {
            headers.insert("X-Gobby-Agent-Run-Id".into(), run);
        }
        // Publish the context of the attempt being dispatched; a cancelled call sends nothing.
        // The cancel carries the caller headers without the call's own id header.
        let cancel_headers = headers.clone();
        let admit = |auth: &Headers| {
            options.dispatch.is_none_or(|dispatch| {
                if options.observe_only {
                    return !dispatch.is_cancelled();
                }
                dispatch.admit(CancelBinding {
                    base: base.clone(),
                    headers: cancel_headers.clone(),
                    auth: auth.clone(),
                    thread_binding: bound_thread.clone().zip(binding.clone()),
                })
            })
        };
        let admitted = match &binding {
            Some(record) => {
                let bearer = local_token::authorization_bearer(&record.token);
                let auth = Headers::from([("Authorization".into(), bearer)]);
                admit(&auth).then_some(auth)
            }
            None if std::env::var_os("GOBBY_MANAGED_EXECUTION_BOOTSTRAP").is_some() => {
                self.refresh_auth(options.dispatch, admit)?
            }
            None => {
                let auth = self.cached()?.auth.clone();
                admit(&auth).then_some(auth)
            }
        };
        let Some(auth) = admitted else {
            return Ok(Answer::Final(cancelled_call()));
        };
        if let Some(call_id) = options.call_id {
            headers.insert(CALL_ID_HEADER.into(), call_id.into());
        }
        let url = format!("{base}{path}");
        let attempt = |auth: &Headers| {
            let response = self.send(method, &url, body, options, &headers, auth);
            self.read_reply(response, &base, path, options, bound_thread.as_ref())
        };
        let first = self.send(method, &url, body, options, &headers, &auth);
        // Only a managed run falls back to the machine key on rejection; a bound session
        // never does.
        let (reply, recovered) = if managed
            && matches!(&first, Ok(response) if response.status() == 401)
        {
            // A cancelled call neither rereads the credential nor publishes it to other calls.
            let Some(auth) = self.refresh_auth(options.dispatch, admit)? else {
                return Ok(Answer::Final(cancelled_call()));
            };
            match attempt(&auth)? {
                // An expired capability gets one re-handshake and one resend.
                Ok((_, text)) if error_code(&text).as_deref() == Some(CAPABILITY_EXPIRED) => {
                    let renewed = match self.rehandshake(&base, &auth, options.dispatch)? {
                        Ok(renewed) => renewed,
                        Err(answer) => return Ok(Answer::Final(answer)),
                    };
                    if !admit(&renewed) {
                        return Ok(Answer::Final(cancelled_call()));
                    }
                    let reply = attempt(&renewed)?;
                    if matches!(&reply, Ok((_, text)) if error_code(text).as_deref() == Some(CAPABILITY_EXPIRED))
                    {
                        return Ok(Answer::Final(capability_expired(
                            "handshake succeeded but still expired",
                        )));
                    }
                    (reply, true)
                }
                reply => (reply, false),
            }
        } else {
            (
                self.read_reply(first, &base, path, options, bound_thread.as_ref())?,
                false,
            )
        };
        // A finished recovery is terminal: the restart hold never replays it, so the
        // logical call makes at most one handshake and one resend.
        let settle = |answer: Answer| match answer {
            Answer::Undelivered(value) if recovered => Answer::Final(value),
            answer => answer,
        };
        let (status, text) = match reply {
            Ok(reply) => reply,
            Err(answer) => return Ok(settle(answer)),
        };
        if status == 200 {
            return serde_json::from_str(&text)
                .map(Answer::Final)
                .context("invalid daemon JSON response");
        }
        if status == 503
            && let Some(detail) = backend_unavailable(&text)
        {
            return Ok(settle(Answer::Undelivered(unavailable(&base, &detail))));
        }
        if status == 409
            && let Ok(value) = serde_json::from_str::<Value>(&text)
            && value["detail"].is_object()
            && value["detail"]["error_code"] == "SESSION_REQUIRED"
        {
            return Ok(Answer::Final(value["detail"].clone()));
        }
        Ok(Answer::Final(
            json!({"success": false, "error": format!("HTTP {status}: {text}")}),
        ))
    }

    /// Read one attempt's status and body, or the final answer when its transport failed.
    fn read_reply(
        &self,
        response: Result<ureq::Response, Box<ureq::Transport>>,
        base: &str,
        path: &str,
        options: &RequestOptions<'_>,
        bound_thread: Option<&String>,
    ) -> anyhow::Result<Result<(u16, String), Answer>> {
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                self.cached()?.last_preflight = None;
                return Ok(Err(if is_timeout(error.as_ref()) {
                    Answer::Final(request_timeout(path, options.timeout))
                } else if error.kind() == ureq::ErrorKind::ConnectionFailed {
                    // Nothing accepted the connection, so nothing ran.
                    Answer::Undelivered(unavailable(base, "connection failed"))
                } else {
                    Answer::Final(unavailable(base, "connection failed"))
                }));
            }
        };
        let status = response.status();
        if status == 401
            && let Some(thread) = bound_thread
            && let Ok(mut credentials) = self.thread_credentials.lock()
        {
            // The session ended or the key rotated; the next call exchanges again.
            credentials.remove(thread);
        }
        match response.into_string() {
            Ok(text) => Ok(Ok((status, text))),
            Err(error) if is_timeout(&error) => {
                Ok(Err(Answer::Final(request_timeout(path, options.timeout))))
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Re-handshake once after the managed capability expired, serialized across this
    /// process's calls (stdio_proxy.py:245-280). A call that waited behind a recovery
    /// which already renewed the credential reuses it without another handshake. Returns
    /// the renewed credential headers for one resend, or the final answer: the typed
    /// blocker (including a renewed credential that cannot be reloaded), or the
    /// cancelled answer.
    fn rehandshake(
        &self,
        base: &str,
        auth: &Headers,
        dispatch: Option<&CallDispatch>,
    ) -> anyhow::Result<Result<Headers, Value>> {
        let cancelled = || dispatch.is_some_and(CallDispatch::is_cancelled);
        if cancelled() {
            return Ok(Err(cancelled_call()));
        }
        let _serialized = self
            .rehandshake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cancelled() {
            return Ok(Err(cancelled_call()));
        }
        // A recovery that finished while this call waited already replaced the credential
        // this call's resend was refused with; its one resend reuses that credential.
        let current = self.cached()?.auth.clone();
        if current != *auth {
            return Ok(Ok(current));
        }
        let packet = json!({
            "machine_id": gobby_core::machine::read_local_machine_id().unwrap_or_default(),
            "project_id": std::env::var("GOBBY_PROJECT_ID").unwrap_or_default(),
            "session_id": env_value("GOBBY_SESSION_ID"),
        });
        let options = RequestOptions {
            timeout: self
                .handshake_bound
                .get()
                .copied()
                .unwrap_or(DEFAULT_HANDSHAKE_BOUND),
            ..RequestOptions::default()
        };
        // The handshake presents only the current credential, never the call's headers.
        let response = self.send(
            "POST",
            &format!("{base}{HANDSHAKE_PATH}"),
            Some(&packet),
            &options,
            &Headers::new(),
            auth,
        );
        let failure = match response {
            Err(error) => transport_failure(error.kind(), is_timeout(error.as_ref())).to_owned(),
            Ok(response) => {
                let status = response.status();
                match response.into_string() {
                    Err(error) => {
                        transport_failure(ureq::ErrorKind::Io, is_timeout(&error)).to_owned()
                    }
                    // A failed reload is typed and bounded: the answer names no cause or path,
                    // and no credential falls back for the resend.
                    // The handshake was admitted, so a later cancel does not withhold its result.
                    Ok(_) if status == 200 => match self.refresh_auth(None, |_| true) {
                        Ok(Some(renewed)) => return Ok(Ok(renewed)),
                        _ => "CredentialReloadError".to_owned(),
                    },
                    Ok(text) => error_code(&text).unwrap_or_else(|| format!("HTTP {status}")),
                }
            }
        };
        Ok(Err(capability_expired(&format!(
            "re-handshake failed ({failure})"
        ))))
    }

    /// Send at most one cancel for a call, with the exact context its attempt in flight
    /// used. It never exchanges, refreshes, re-handshakes, preflights or retries. Under the
    /// shared worker it sends nothing unless the call's thread binding is still the cached
    /// one. The answer is discarded.
    pub(crate) fn cancel_call(&self, call_id: &str, binding: CancelBinding) {
        if let Some((thread, credential)) = &binding.thread_binding {
            let current = self
                .thread_credentials
                .lock()
                .ok()
                .and_then(|credentials| credentials.get(thread).cloned());
            if call_thread().as_ref() != Some(thread) || current.as_ref() != Some(credential) {
                return;
            }
        }
        let _ = self.send(
            "POST",
            &format!("{}{CANCEL_PATH}", binding.base),
            Some(&json!({"call_id": call_id})),
            &RequestOptions::default(),
            &binding.headers,
            &binding.auth,
        );
    }

    fn send(
        &self,
        method: &str,
        url: &str,
        body: Option<&Value>,
        options: &RequestOptions<'_>,
        headers: &Headers,
        auth: &Headers,
    ) -> Result<ureq::Response, Box<ureq::Transport>> {
        let mut request = self.agent.request(method, url).timeout(options.timeout);
        for (name, value) in headers.iter().chain(auth) {
            request = request.set(name, value);
        }
        for (name, value) in options.params {
            request = request.query(name, value);
        }
        let response = match body {
            Some(body) => request.send_json(body),
            None => request.call(),
        };
        // HTTP error statuses still carry responses for the wrapper to interpret.
        match response {
            Ok(response) | Err(ureq::Error::Status(_, response)) => Ok(response),
            Err(ureq::Error::Transport(error)) => Err(Box::new(error)),
        }
    }
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn caller_project(cwd: &Path) -> Option<String> {
    project::find_project_root(cwd).and_then(|root| project::read_project_id(&root).ok())
}

fn auth_headers() -> anyhow::Result<Headers> {
    let token = local_token::read_api_key_for_runtime()?;
    let mut headers = Headers::from([(
        "Authorization".into(),
        local_token::authorization_bearer(&token),
    )]);
    let agent_token = std::env::var_os("GOBBY_MANAGED_EXECUTION_BOOTSTRAP").is_some()
        || env_value(local_token::AGENT_API_TOKEN_ENV)
            .is_some_and(|value| !value.trim().is_empty());
    if agent_token {
        for (env_name, header) in &WRAPPER_CONTRACT.agent_identity_env_headers {
            if let Some(value) = env_value(env_name)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
            {
                headers.insert(header.clone(), value);
            }
        }
    }
    Ok(headers)
}

/// The daemon route that binds a client under Codex's shared worker to one thread.
pub const CODEX_THREAD_CREDENTIAL_PATH: &str = "/api/hooks/codex-thread-credential";

/// Exchange `thread` for its session credential. The daemon checks, from the kernel
/// socket table, that this client's parent is the live worker the thread registered
/// from. The machine key travels only on this exchange, never on a tool call.
pub fn exchange_thread_credential(
    agent: &ureq::Agent,
    base: &str,
    machine_key: &str,
    thread: &str,
) -> Option<SessionCredential> {
    let response = agent
        .post(&format!("{base}{CODEX_THREAD_CREDENTIAL_PATH}"))
        .timeout(Duration::from_secs(5))
        .set(
            "Authorization",
            &local_token::authorization_bearer(machine_key),
        )
        .send_json(json!({"thread_id": thread}))
        .ok()?;
    let answer: Value = response.into_json().ok()?;
    if answer["success"] != true {
        return None;
    }
    let field = |name: &str| {
        answer[name]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    Some(SessionCredential {
        token: field("token")?,
        session_id: field("session_id")?,
        project_id: field("project_id")?,
        provider_session_id: thread.to_owned(),
    })
}

/// The local answer for an unspawned client with no session-bound credential. Nothing
/// was sent, so nothing ran. Python's text also says a Codex TUI on the shared app-server
/// cannot be bound; gmcp binds those threads, so that sentence is left out.
fn unbound_refusal() -> Value {
    json!({
        "success": false,
        "error_code": "session_credential_unbound",
        "error": "no session credential is bound to this CLI process; the session's SessionStart hook must run from this CLI before its MCP tools can act.",
    })
}

/// A typed daemon error from a JSON body: `error_code`, else the authentication
/// middleware's `code` (stdio_proxy.py:116-123). Python's falsy values select nothing.
fn error_code(text: &str) -> Option<String> {
    let body: Value = serde_json::from_str(text).ok()?;
    let truthy = |value: &&Value| match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    };
    [&body["error_code"], &body["code"]]
        .into_iter()
        .find(truthy)?
        .as_str()
        .map(str::to_owned)
}

/// The typed blocker for a seat whose managed capability can no longer be refreshed.
fn capability_expired(detail: &str) -> Value {
    json!({
        "success": false,
        "error_code": CAPABILITY_EXPIRED,
        "error": format!("managed capability expired; {detail}; this seat cannot refresh its Gobby access"),
    })
}

/// The name Python's httpx gives a handshake transport failure. A timeout while writing
/// the request reads `ReadTimeout` here, where httpx names it `WriteTimeout`.
fn transport_failure(kind: ureq::ErrorKind, timed_out: bool) -> &'static str {
    match kind {
        ureq::ErrorKind::Dns => "ConnectError",
        ureq::ErrorKind::ConnectionFailed if timed_out => "ConnectTimeout",
        ureq::ErrorKind::ConnectionFailed => "ConnectError",
        _ if timed_out => "ReadTimeout",
        _ => "TransportError",
    }
}

fn backend_unavailable(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    (value["status"] == "unavailable").then(|| {
        format!(
            "backend {}",
            value["backend"]["state"].as_str().unwrap_or("unknown")
        )
    })
}

/// The unavailable answer, worded and addressed the way the Python wrapper words it: `localhost` and the port.
fn unavailable(base: &str, detail: &str) -> Value {
    let port = base.rsplit(':').next().unwrap_or(base);
    json!({"success":false, "error_code":"DAEMON_UNAVAILABLE", "error":format!("Gobby daemon HTTP control plane is unavailable at localhost:{port}: {detail}. Check `gobby status` or restart with `gobby restart --verbose`.")})
}

fn request_timeout(path: &str, timeout: Duration) -> Value {
    let hint = if path.trim_end_matches('/').ends_with("/tools/spawn_agent") {
        " Retry spawn_agent with the same task_id to recover the accepted run, or call list_running_agents with that task_id."
    } else {
        ""
    };
    json!({"success":false, "error_code":"REQUEST_TIMEOUT", "error":format!("Gobby daemon request timed out after {}s while calling {path}.{hint}", timeout.as_secs_f64())})
}

fn is_timeout(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if let Some(error) = error.downcast_ref::<io::Error>()
            && matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            )
        {
            return true;
        }
        current = error.source();
    }
    false
}
