//! The cancel boundary: per-namespace tombstones and the one admission step every call
//! entry takes before it reaches a backend.
//!
//! A namespace is the caller's verified bound session, which only an agent bearer carries.
//! A call with no namespace, as every `/mcp` call is, is never registered and never
//! refused. Within a namespace, a call id is admitted once:
//! - a cancel naming an id the namespace does not know leaves a tombstone in that namespace
//!   only and answers `{cancelled: true}`, and a call that later meets it answers the
//!   ordinary failure payload with `CANCELLED` and reaches no backend. No lookup crosses
//!   namespaces, so a cancel from another session never touches a call running elsewhere,
//!   which completes, and tombstones the id in the canceller's own namespace;
//! - an admitted id is Running until its call ends by any path, and Completed after;
//! - a second admission of a Running or Completed id answers `DUPLICATE_CALL_ID`;
//! - a cancel naming a Running or Completed id changes nothing and answers
//!   `{cancelled: false}`.
//!
//! Tombstones and Completed markers live [`RETENTION`] and share a bound of [`PER_SCOPE`]
//! per namespace, the oldest evicted first. Expired entries are dropped whenever their
//! namespace is touched, and [`Registry::sweeper`] drops them, with every emptied
//! namespace, every [`SWEEP_EVERY`].
//!
//! A namespace never keeps a call id itself. Every id it retains, Running, tombstoned or
//! Completed, is held as the SHA-256 digest of the id, so what a namespace retains depends
//! on how many ids it holds and never on their length.
//!
//! [`CallEntry`] is the call entry a scoped route binds: it resolves the caller context,
//! runs the policy pass of a Native call, admits the call, and only then invokes the Native
//! handler or sends the call upstream. An admitted Native call, and a REST call sent through
//! the Proxy backend, runs in its own task, so a request that goes away stops neither its
//! dispatch nor the steps after it.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use axum::http::request::Parts;
use gobby_core::admission::{Admission, Caller};
use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::tool_results::envelope::ResultForm;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time::{Instant, MissedTickBehavior};

use super::authority::{AuthorizedScope, DaemonOwnedAuthority, DispatchedPair, EffectAuthority};
use super::compat_client::CompatError;
use super::completion::{self, Finish};
use super::dispatch::{CallContext, CanonicalCall};
use super::intercept::{self, Invoked, NativeTools, Target};
use super::preflight::Served;
use super::proxy_backend::{self, ProxyCall, RestAnswer, Surface};
use super::routing::{Backend, Dispatch};

/// The request header naming a call's client-chosen id.
pub const CALL_ID_HEADER: &str = "x-gobby-call-id";

/// How long a tombstone or a Completed marker lives.
pub const RETENTION: Duration = Duration::from_secs(600);

/// How many tombstones and Completed markers one namespace keeps.
pub const PER_SCOPE: usize = 4096;

/// How often expired entries and empty namespaces are swept.
pub const SWEEP_EVERY: Duration = Duration::from_secs(60);

/// A cancel namespace: the caller's verified bound session.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Scope(String);

impl Scope {
    /// The namespace of the bound session `session_id`.
    pub fn new(session_id: impl Into<String>) -> Self {
        Self(session_id.into())
    }

    /// The namespace of an admitted caller: an agent bearer's bound session. Every other
    /// class, and a request with no admission, has none.
    pub fn of(admission: Option<&Admission>) -> Option<Self> {
        match admission {
            Some(Admission::Admitted(Caller::Agent(claims))) if !claims.session_id.is_empty() => {
                Some(Self::new(claims.session_id.clone()))
            }
            _ => None,
        }
    }
}

/// Why a call was not admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The namespace holds a tombstone for the call id.
    Cancelled,
    /// The call id is Running or Completed in the namespace.
    DuplicateCallId,
}

impl Refused {
    /// The ordinary failure payload a refused call to `server:tool` answers, in the shape of
    /// Python's except path (tool_execution.py:756-807).
    pub fn payload(self, server: &str, tool: &str) -> Value {
        let (code, error) = match self {
            Self::Cancelled => ("CANCELLED", "Tool call was cancelled before it ran"),
            Self::DuplicateCallId => ("DUPLICATE_CALL_ID", "Tool call id is already in use"),
        };
        json!({
            "success": false,
            "error": error,
            "error_code": code,
            "server_name": server,
            "tool_name": tool,
            "fallback_suggestions": [],
        })
    }
}

/// The fixed-size identity a namespace keeps for a call id: the id's SHA-256 digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CallKey([u8; 32]);

impl CallKey {
    /// The identity of `call_id`.
    fn of(call_id: &str) -> Self {
        Self(Sha256::digest(call_id.as_bytes()).into())
    }
}

/// The registration of one admitted call. Dropping it, on any exit, retires the call id to
/// a Completed marker.
pub struct Running {
    registration: Option<(Arc<Registry>, Scope, CallKey)>,
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some((registry, scope, key)) = self.registration.take() {
            registry.retire(&scope, key);
        }
    }
}

/// What a namespace remembers of an id that is not running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    Tombstone,
    Completed,
}

/// One namespace: its Running ids, and its tombstones and Completed markers in the order
/// they were made, which is also the order they expire in, each id held by its
/// [`CallKey`].
#[derive(Default)]
struct Bucket {
    running: HashSet<CallKey>,
    marks: HashMap<CallKey, (Mark, Instant)>,
    order: VecDeque<CallKey>,
}

impl Bucket {
    /// Drops every mark that has lived [`RETENTION`] by `now`.
    fn expire(&mut self, now: Instant) {
        while let Some(oldest) = self.order.front() {
            let expired = self
                .marks
                .get(oldest)
                .is_none_or(|(_, made)| now.duration_since(*made) >= RETENTION);
            if !expired {
                break;
            }
            if let Some(oldest) = self.order.pop_front() {
                self.marks.remove(&oldest);
            }
        }
    }

    /// The live mark of `key` at `now`, read without changing anything.
    fn live(&self, key: &CallKey, now: Instant) -> Option<Mark> {
        self.marks
            .get(key)
            .filter(|(_, made)| now.duration_since(*made) < RETENTION)
            .map(|(mark, _)| *mark)
    }

    /// Marks `key`, which holds no mark, at `now`, evicting the oldest marks past the
    /// bound.
    fn mark(&mut self, key: CallKey, mark: Mark, now: Instant) {
        if self.marks.contains_key(&key) {
            return;
        }
        self.marks.insert(key, (mark, now));
        self.order.push_back(key);
        while self.marks.len() > PER_SCOPE {
            match self.order.pop_front() {
                Some(oldest) => {
                    self.marks.remove(&oldest);
                }
                None => break,
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.running.is_empty() && self.marks.is_empty()
    }
}

/// Every namespace's tombstones, Running ids and Completed markers.
#[derive(Default)]
pub struct Registry {
    namespaces: Mutex<BTreeMap<Scope, Bucket>>,
}

impl Registry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    fn namespaces(&self) -> MutexGuard<'_, BTreeMap<Scope, Bucket>> {
        self.namespaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `step` on the bucket of `scope`, created when absent, after expiring it at
    /// `now`, and removes the bucket when it is left empty: one step under the mutex.
    fn with_bucket<T>(&self, scope: &Scope, step: impl FnOnce(&mut Bucket, Instant) -> T) -> T {
        let now = Instant::now();
        let mut namespaces = self.namespaces();
        let bucket = namespaces.entry(scope.clone()).or_default();
        bucket.expire(now);
        let answer = step(bucket, now);
        if bucket.is_empty() {
            namespaces.remove(scope);
        }
        answer
    }

    /// Admits call `call_id` in `scope`, in one step. A call with no scope or no id is
    /// admitted unregistered.
    pub fn admit(
        self: &Arc<Self>,
        scope: Option<&Scope>,
        call_id: Option<&str>,
    ) -> Result<Running, Refused> {
        let (Some(scope), Some(call_id)) = (scope, call_id) else {
            return Ok(Running { registration: None });
        };
        let key = CallKey::of(call_id);
        self.with_bucket(scope, |bucket, _| {
            if bucket.running.contains(&key) {
                return Err(Refused::DuplicateCallId);
            }
            match bucket.marks.get(&key).map(|(mark, _)| *mark) {
                Some(Mark::Tombstone) => Err(Refused::Cancelled),
                Some(Mark::Completed) => Err(Refused::DuplicateCallId),
                None => {
                    bucket.running.insert(key);
                    Ok(())
                }
            }
        })?;
        Ok(Running {
            registration: Some((Arc::clone(self), scope.clone(), key)),
        })
    }

    /// Retires the Running id `key` of `scope` to a Completed marker.
    fn retire(&self, scope: &Scope, key: CallKey) {
        self.with_bucket(scope, |bucket, now| {
            if bucket.running.remove(&key) {
                bucket.mark(key, Mark::Completed, now);
            }
        });
    }

    /// Cancels `call_id` in `scope`, and answers whether the call will never run there. An
    /// id the namespace does not know is tombstoned in that namespace only, and answers
    /// true. A Running id is never interrupted and a Completed id leaves no tombstone; both
    /// answer false and are left as they are.
    pub fn cancel(&self, scope: &Scope, call_id: &str) -> bool {
        let key = CallKey::of(call_id);
        self.with_bucket(scope, |bucket, now| {
            if bucket.running.contains(&key) {
                return false;
            }
            match bucket.marks.get(&key).map(|(mark, _)| *mark) {
                Some(Mark::Tombstone) => true,
                Some(Mark::Completed) => false,
                None => {
                    bucket.mark(key, Mark::Tombstone, now);
                    true
                }
            }
        })
    }

    /// Whether `scope` holds a live tombstone for `call_id`: a read-only lookup under the
    /// mutex that changes nothing. A call with no scope has none. [`Registry::admit`] stays
    /// the authoritative check.
    pub fn is_tombstoned(&self, scope: Option<&Scope>, call_id: &str) -> bool {
        let Some(scope) = scope else {
            return false;
        };
        let key = CallKey::of(call_id);
        let now = Instant::now();
        self.namespaces().get(scope).is_some_and(|bucket| {
            !bucket.running.contains(&key) && bucket.live(&key, now) == Some(Mark::Tombstone)
        })
    }

    /// How many live tombstones and Completed markers `scope` holds.
    pub fn held(&self, scope: &Scope) -> usize {
        let now = Instant::now();
        self.namespaces().get(scope).map_or(0, |bucket| {
            bucket
                .marks
                .keys()
                .filter(|key| bucket.live(key, now).is_some())
                .count()
        })
    }

    /// How many bytes `scope` retains for the call ids it remembers: one digest for each
    /// of its Running ids, its tombstones and Completed markers, and their expiry order,
    /// expired or not.
    #[cfg(test)]
    pub fn retained_id_bytes(&self, scope: &Scope) -> usize {
        self.namespaces().get(scope).map_or(0, |bucket| {
            let held = bucket.running.len() + bucket.marks.len() + bucket.order.len();
            held * std::mem::size_of::<CallKey>()
        })
    }

    /// How many namespaces hold any entry, expired or not, until a touch or a sweep drops
    /// them.
    pub fn buckets(&self) -> usize {
        self.namespaces().len()
    }

    /// Drops every expired entry, and every namespace left empty.
    fn sweep(&self) {
        let now = Instant::now();
        self.namespaces().retain(|_, bucket| {
            bucket.expire(now);
            !bucket.is_empty()
        });
    }

    /// Sweeps expired entries and empty namespaces every [`SWEEP_EVERY`], until dropped or
    /// until the registry is gone.
    pub async fn sweeper(self: Arc<Self>) {
        let registry = Arc::downgrade(&self);
        drop(self);
        let mut ticks = tokio::time::interval(SWEEP_EVERY);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let Some(registry) = Weak::upgrade(&registry) else {
                return;
            };
            registry.sweep();
        }
    }
}

/// The upstream leg of a call entry: sends a call whose backend is not Native.
pub trait Upstream: Send + Sync {
    /// Sends `call` in `context` for the caller of `inbound`, and answers its result.
    fn send<'a>(
        &'a self,
        inbound: &'a Parts,
        context: &'a CallContext,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Value>;
}

/// One call presented to a [`CallEntry`].
pub struct EntryCall<'a> {
    /// The inbound request the call arrived on.
    pub inbound: &'a Parts,
    /// The caller's cancel namespace.
    pub scope: Option<&'a Scope>,
    /// The call's client-chosen id.
    pub call_id: Option<&'a str>,
    /// The caller session the call names.
    pub session_ref: &'a str,
    /// The project the call names.
    pub project: Option<&'a str>,
    /// The call.
    pub call: CanonicalCall,
}

/// The call entry every backend is reached through.
pub struct CallEntry {
    tools: Arc<NativeTools>,
    cancel: Arc<Registry>,
    upstream: Arc<dyn Upstream>,
    metrics_pool: Option<Arc<Pool>>,
}

impl CallEntry {
    /// A call entry dispatching Native calls to `tools` and every other call to `upstream`,
    /// with each call admitted in `cancel`, and no metrics recorded.
    pub fn new(
        tools: Arc<NativeTools>,
        cancel: Arc<Registry>,
        upstream: Arc<dyn Upstream>,
    ) -> Self {
        Self {
            tools,
            cancel,
            upstream,
            metrics_pool: None,
        }
    }

    /// This call entry with each Native dispatch's metrics recorded in `pool`.
    pub fn with_metrics_pool(mut self, pool: Arc<Pool>) -> Self {
        self.metrics_pool = Some(pool);
        self
    }

    /// The result of `call`, or `None` when its caller session does not resolve.
    ///
    /// The caller context is resolved first, and a Native call then takes its one policy
    /// pass. Only after both is the call admitted in its namespace, immediately before the
    /// Native handler is invoked or the call is sent upstream, so a cancel that lands before
    /// that step keeps the call from reaching any backend.
    ///
    /// A Native call then answers as the `/mcp` call does: the post-dispatch hook runs only
    /// for a call past Python's own argument check, and an `INVALID_ARGUMENTS` result
    /// carrying a schema records the tool's schema lease for the caller session after it.
    pub async fn call(&self, call: EntryCall<'_>) -> Option<Value> {
        let context = self
            .tools
            .sessions()
            .resolve(call.inbound, call.session_ref, call.project)
            .await?;
        let canonical = call.call;
        let caller = canonical.clone();
        let policy = match self
            .tools
            .table()
            .dispatch(&canonical.server, &canonical.tool)
        {
            Dispatch::Native(policy) => Some(policy),
            Dispatch::Proxy => None,
        };
        let canonical = match &policy {
            Some(policy) => {
                let (server, tool) = (canonical.server.clone(), canonical.tool.clone());
                match intercept::policy_pass(self.tools.table(), &**policy, &context, canonical)
                    .await
                {
                    Ok(canonical) => canonical,
                    Err(payload) => {
                        // An invalid-call answer's lease derives from the policy's reply, so
                        // it is written only while that decision's generation stands.
                        if let Some(leases) = self.tools.leases()
                            && intercept::latches_schema_lease(&payload)
                        {
                            if intercept::admits_effect(&**policy, &context) {
                                leases.record(&context.session_id, &server, &tool).await;
                            } else {
                                leases.skip(&server, &tool);
                            }
                        }
                        return Some(payload);
                    }
                }
            }
            None => canonical,
        };
        let running = match self.cancel.admit(call.scope, call.call_id) {
            Ok(running) => running,
            Err(refused) => return Some(refused.payload(&canonical.server, &canonical.tool)),
        };
        // A decision made under a generation since replaced authorizes no effect.
        if policy
            .as_ref()
            .is_some_and(|policy| !intercept::admits_effect(&**policy, &context))
        {
            return Some(super::call_tool::failure("policy evaluation unavailable"));
        }
        if policy.is_none() {
            return Some(self.upstream.send(call.inbound, &context, &canonical).await);
        }
        let leg = NativeLeg {
            served: Served::RestCall,
            caller,
            call: canonical,
            enforce: true,
            offload: true,
            cli_internal: false,
            intent: None,
        };
        Some(self.native(context, leg, running).await)
    }

    /// The result of `call`, made in process by daemon-owned execution.
    ///
    /// The call carries its authority, so its authorized scope is built here from that
    /// authority and the step's session and project; no policy pass runs, nothing is
    /// registered for cancel, the result is never offloaded and no schema lease is written.
    /// Only a Native tool is served in process.
    pub async fn call_in_process(&self, call: InProcessCall<'_>) -> Value {
        let canonical = call.call;
        if !matches!(
            self.tools
                .table()
                .dispatch(&canonical.server, &canonical.tool),
            Dispatch::Native(_)
        ) {
            return super::call_tool::failure(format!(
                "{}:{} is not served in process",
                canonical.server, canonical.tool
            ));
        }
        let (session, project) = (
            call.session_id.map(str::to_owned),
            call.project_id.map(str::to_owned),
        );
        let authority = EffectAuthority::daemon_owned(call.authority);
        let context = CallContext::new(session.clone().unwrap_or_default(), project.clone())
            .with_authority(authority.clone());
        // The authorized scope of an in-process call: the step's pair, and the step's
        // project as the dispatch project of the Native handler.
        let scope = AuthorizedScope::new(authority, session, project.clone(), project);
        if context.authorized_scope.set(scope).is_err() {
            return super::call_tool::failure("the in-process call has no single scope");
        }
        let running = match self.cancel.admit(None, None) {
            Ok(running) => running,
            Err(refused) => return refused.payload(&canonical.server, &canonical.tool),
        };
        let leg = NativeLeg {
            served: Served::InProcess,
            caller: canonical.clone(),
            call: canonical,
            enforce: false,
            offload: false,
            cli_internal: false,
            intent: None,
        };
        self.native(context, leg, running).await
    }

    /// The result of a REST route's `call`, in the context the route built.
    ///
    /// The policy pass runs first when the route says it runs: the table's policy for a
    /// Native tool, the Proxy backend's resolving policy for any other. Then the call is
    /// admitted, a decision under a replaced generation authorizes nothing, and the call is
    /// dispatched natively or through the Proxy backend. A Proxy call with no pass is sent
    /// undecided, and its scope is the pair the endpoint dispatched in. Under the pass, an
    /// `INVALID_ARGUMENTS` result carrying a schema records the tool's schema lease. From the
    /// dispatch to the lease the call runs in its own task, which holds its registration.
    pub async fn call_rest(&self, call: RestEntryCall<'_>) -> RestAnswer {
        let RestEntryCall {
            inbound,
            scope,
            call_id,
            context,
            served,
            pass_runs,
            offload,
            cli_internal,
            intent,
            timeout,
            body,
            call: canonical,
        } = call;
        let caller = canonical.clone();
        let table = self.tools.table();
        let proxy = self.tools.proxy();
        let (policy, native) = match table.backend(&canonical.server, &canonical.tool) {
            Backend::Native => match table.dispatch(&canonical.server, &canonical.tool) {
                Dispatch::Native(policy) => (Some(policy), true),
                Dispatch::Proxy => (None, true),
            },
            Backend::Compare | Backend::Proxy => {
                (proxy.map(|proxy| Arc::clone(proxy.policy())), false)
            }
        };
        let Some(policy) = policy else {
            return RestAnswer::plain(proxy_backend::error_answer(
                &canonical,
                &CompatError::Unavailable,
            ));
        };
        let (canonical, target) = if pass_runs {
            let (server, tool) = (canonical.server.clone(), canonical.tool.clone());
            match intercept::policy_route(table, &*policy, &context, canonical, proxy.is_some())
                .await
            {
                Ok(routed) => routed,
                Err(payload) => {
                    // An invalid-call answer's lease derives from the policy's reply, so it
                    // is written only while that decision's generation stands.
                    if let Some(leases) = self.tools.leases()
                        && intercept::latches_schema_lease(&payload)
                    {
                        if intercept::admits_effect(&*policy, &context) {
                            leases.record(&context.session_id, &server, &tool).await;
                        } else {
                            leases.skip(&server, &tool);
                        }
                    }
                    return RestAnswer::plain(payload);
                }
            }
        } else if native {
            (canonical, Target::Native)
        } else {
            (canonical, Target::Proxy)
        };
        let running = match self.cancel.admit(scope, call_id) {
            Ok(running) => running,
            Err(refused) => {
                return RestAnswer::plain(refused.payload(&canonical.server, &canonical.tool));
            }
        };
        // A decision made under a generation since replaced authorizes no effect.
        if !intercept::admits_effect(&*policy, &context) {
            return RestAnswer::plain(super::call_tool::failure("policy evaluation unavailable"));
        }
        match (target, proxy) {
            (Target::Proxy, Some(proxy)) => {
                let (tools, proxy) = (Arc::clone(&self.tools), Arc::clone(proxy));
                let (inbound, body) = (inbound.clone(), body.clone());
                let intent = intent.map(str::to_owned);
                let (server, tool) = (canonical.server.clone(), canonical.tool.clone());
                let work = async move {
                    let _running = running;
                    let leg = proxy_backend::RestLeg {
                        proxy: ProxyCall {
                            inbound: &inbound,
                            context: &context,
                            call: &canonical,
                            session_ref: "",
                            project_ref: None,
                            timeout,
                            surface: Surface::Rest {
                                body: &body,
                                cli_internal,
                            },
                        },
                        caller: &caller,
                        served,
                        enforce: pass_runs,
                        offload,
                        intent: intent.as_deref(),
                    };
                    let compared = tools.table().backend(&canonical.server, &canonical.tool)
                        == Backend::Compare;
                    let answer = match tools.compare.as_ref().filter(|_| compared) {
                        Some(compare) => compare.rest(&tools, &proxy, leg).await,
                        None => {
                            proxy_backend::dispatch_rest(&proxy, &**tools.post_dispatch(), leg)
                                .await
                        }
                    };
                    if pass_runs
                        && let Some(leases) = tools.leases()
                        && intercept::latches_schema_lease(&answer.result)
                    {
                        leases
                            .record(&context.session_id, &canonical.server, &canonical.tool)
                            .await;
                    }
                    answer
                };
                intercept::detached(&server, &tool, work)
                    .await
                    .unwrap_or_else(RestAnswer::plain)
            }
            (Target::Proxy, None) => RestAnswer::plain(proxy_backend::error_answer(
                &canonical,
                &CompatError::Unavailable,
            )),
            (Target::Native, _) => {
                let leg = NativeLeg {
                    served,
                    caller,
                    call: canonical,
                    enforce: pass_runs,
                    offload,
                    cli_internal,
                    intent: intent.map(str::to_owned),
                };
                let mut result = self.native(context, leg, running).await;
                if served == Served::RestPerTool
                    && let Some(object) = result.as_object_mut()
                    && object.get("success") == Some(&Value::Bool(true))
                {
                    object.remove("success");
                }
                RestAnswer::plain(result)
            }
        }
    }

    /// Invokes the Native handler of `leg.call` in `context` and completes its result. The
    /// handler is given the authorized scope's session and dispatch project when the call
    /// carries a scope, else the context's pair, and that pair is what completion checks.
    /// Its principal is the one the `/mcp` intercept gives for the same authority. The
    /// post-dispatch hook runs only for a call past Python's own argument check.
    ///
    /// The call runs in its own task, which holds `running` until the call has completed and
    /// its schema lease is recorded.
    async fn native(&self, context: CallContext, leg: NativeLeg, running: Running) -> Value {
        let (tools, metrics_pool) = (Arc::clone(&self.tools), self.metrics_pool.clone());
        let (server, tool) = (leg.call.server.clone(), leg.call.tool.clone());
        let work = async move {
            let _running = running;
            let (session_id, project_id) = intercept::handler_pair(&context);
            let tool_context = ToolContext {
                session_id: session_id.clone(),
                project_id: project_id.clone(),
                principal: intercept::handler_principal(&context),
                caller: intercept::handler_caller(&context),
                intent: leg.intent.clone(),
                ..ToolContext::default()
            };
            let invoked = intercept::invoke(
                tools.registry(),
                &leg.call.server,
                &leg.call.tool,
                tool_context,
                Value::Object(leg.call.arguments.clone()),
                metrics_pool.as_deref(),
            );
            let result = match invoked.await {
                Invoked::Dispatched(result) => {
                    let finish = Finish {
                        served: leg.served,
                        context: &context,
                        caller: &leg.caller,
                        fin: &leg.call,
                        dispatched_pair: DispatchedPair {
                            session_id: session_id.as_deref(),
                            project_id: project_id.as_deref(),
                        },
                        enforce: leg.enforce,
                        offload: leg.offload,
                        cli_internal: leg.cli_internal,
                        intent: leg.intent.as_deref(),
                        form: ResultForm::Plain,
                    };
                    completion::finish(&**tools.post_dispatch(), finish, result).await
                }
                Invoked::Refused(refusal) => refusal,
            };
            if leg.enforce
                && let Some(leases) = tools.leases()
                && intercept::latches_schema_lease(&result)
            {
                leases
                    .record(&context.session_id, &leg.call.server, &leg.call.tool)
                    .await;
            }
            result
        };
        intercept::detached(&server, &tool, work)
            .await
            .unwrap_or_else(|failure| failure)
    }
}

/// One call daemon-owned execution makes in process.
pub struct InProcessCall<'a> {
    /// The daemon-owned authority the call runs under.
    pub authority: DaemonOwnedAuthority,
    /// The step's session.
    pub session_id: Option<&'a str>,
    /// The step's project.
    pub project_id: Option<&'a str>,
    /// The call.
    pub call: CanonicalCall,
}

/// One call a REST route presents to a [`CallEntry`].
pub struct RestEntryCall<'a> {
    /// The inbound request the call arrived on.
    pub inbound: &'a Parts,
    /// The caller's cancel namespace.
    pub scope: Option<&'a Scope>,
    /// The call's client-chosen id.
    pub call_id: Option<&'a str>,
    /// The call's context: its authority, and the scope when no pass runs on a Native call.
    pub context: CallContext,
    /// The route the call arrived on.
    pub served: Served,
    /// Whether the policy pass runs.
    pub pass_runs: bool,
    /// Whether a large result is offloaded.
    pub offload: bool,
    /// Whether the call is a CLI's internal call.
    pub cli_internal: bool,
    /// The intent the call names.
    pub intent: Option<&'a str>,
    /// The tool timeout a Proxy call is sent with, in seconds.
    pub timeout: Option<f64>,
    /// The route's request body.
    pub body: &'a Value,
    /// The call.
    pub call: CanonicalCall,
}

/// How a call entry dispatches one Native call.
struct NativeLeg {
    served: Served,
    caller: CanonicalCall,
    call: CanonicalCall,
    enforce: bool,
    offload: bool,
    cli_internal: bool,
    intent: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn is_tombstoned_reads_only_a_live_tombstone_in_its_own_namespace() {
        let registry = Arc::new(Registry::new());
        let (a, b) = (Scope::new("session-a"), Scope::new("session-b"));
        registry.cancel(&a, "stone");
        let running = registry.admit(Some(&a), Some("running"));
        registry.admit(Some(&a), Some("done")).map(drop).ok();
        let shape =
            |registry: &Registry| (registry.held(&a), registry.held(&b), registry.buckets());
        let before = shape(&registry);
        let reads = [
            registry.is_tombstoned(Some(&a), "stone"),
            registry.is_tombstoned(None, "stone"),
            registry.is_tombstoned(Some(&b), "stone"),
            registry.is_tombstoned(Some(&a), "running"),
            registry.is_tombstoned(Some(&a), "done"),
            registry.is_tombstoned(Some(&a), "unknown"),
            registry.is_tombstoned(Some(&b), "unknown"),
        ];
        let after = shape(&registry);
        let still_refused = registry.admit(Some(&a), Some("stone")).map(drop);
        tokio::time::advance(RETENTION - Duration::from_secs(1)).await;
        let before_expiry = registry.is_tombstoned(Some(&a), "stone");
        tokio::time::advance(Duration::from_secs(1)).await;
        let at_expiry = registry.is_tombstoned(Some(&a), "stone");
        let unpruned = registry.buckets();
        drop(running);
        assert_eq!(
            (
                reads,
                before,
                after,
                still_refused,
                before_expiry,
                at_expiry,
                unpruned
            ),
            (
                [true, false, false, false, false, false, false],
                (2, 0, 1),
                (2, 0, 1),
                Err(Refused::Cancelled),
                true,
                false,
                1,
            )
        );
    }

    /// A call id of `len` bytes that differs from every other `index` only in its last
    /// eight bytes.
    fn sized_id(index: usize, len: usize) -> String {
        let suffix = format!("{index:08}");
        let mut id = "p".repeat(len.saturating_sub(suffix.len()));
        id.push_str(&suffix);
        id
    }

    /// Fills `scope` with `marks` tombstones of ids `len` bytes long, retires one call to a
    /// Completed marker and leaves one Running, then answers how many marks the namespace
    /// holds and the bytes it retains for its call ids.
    fn filled(registry: &Arc<Registry>, scope: &Scope, marks: usize, len: usize) -> (usize, usize) {
        for index in 0..marks {
            registry.cancel(scope, &sized_id(index, len));
        }
        registry
            .admit(Some(scope), Some(&sized_id(marks, len)))
            .map(drop)
            .ok();
        let running = registry.admit(Some(scope), Some(&sized_id(marks + 1, len)));
        let shape = (registry.held(scope), registry.retained_id_bytes(scope));
        drop(running);
        shape
    }

    #[tokio::test(start_paused = true)]
    async fn a_namespaces_retained_call_ids_hold_a_fixed_size_whatever_the_ids_length() {
        const MIB: usize = 1 << 20;
        let registry = Arc::new(Registry::new());
        let few =
            [16, 1024, MIB].map(|len| filled(&registry, &Scope::new(format!("few-{len}")), 4, len));
        let full = [16, 4096].map(|len| {
            filled(
                &registry,
                &Scope::new(format!("full-{len}")),
                PER_SCOPE + 16,
                len,
            )
        });
        let (few_short, full_short) = (few[0], full[0]);
        assert_eq!(
            (few, full),
            ([few_short; 3], [full_short; 2]),
            "a namespace's retained call-id bytes depend only on how many ids it holds"
        );
        assert_eq!(
            (few_short.0, full_short.0),
            (5, PER_SCOPE),
            "every live tombstone and Completed marker is held up to the bound"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn long_call_ids_keep_their_namespace_and_duplicate_answers_at_a_fixed_size() {
        let answers = |len: usize| {
            let registry = Arc::new(Registry::new());
            let (a, b) = (Scope::new("session-a"), Scope::new("session-b"));
            let (stone, twin, done) = (sized_id(0, len), sized_id(1, len), sized_id(2, len));
            let cancelled_unknown = registry.cancel(&a, &stone);
            let twin_running = registry.admit(Some(&a), Some(&twin));
            let twin_admitted = twin_running.is_ok();
            let stone_admit = registry.admit(Some(&a), Some(&stone)).map(drop);
            let running_again = registry.admit(Some(&a), Some(&twin)).map(drop);
            let cancel_running = registry.cancel(&a, &twin);
            registry.admit(Some(&a), Some(&done)).map(drop).ok();
            let completed_again = registry.admit(Some(&a), Some(&done)).map(drop);
            let cancel_completed = registry.cancel(&a, &done);
            let other_namespace = registry.admit(Some(&b), Some(&stone)).map(drop);
            let other_cancel = registry.cancel(&b, &twin);
            let tombstones = (
                registry.is_tombstoned(Some(&a), &stone),
                registry.is_tombstoned(Some(&a), &twin),
                registry.is_tombstoned(Some(&b), &twin),
            );
            let retained = (
                registry.retained_id_bytes(&a),
                registry.retained_id_bytes(&b),
            );
            drop(twin_running);
            (
                (
                    cancelled_unknown,
                    twin_admitted,
                    stone_admit,
                    running_again,
                    cancel_running,
                    completed_again,
                    cancel_completed,
                    other_namespace,
                    other_cancel,
                ),
                tombstones,
                (registry.held(&a), registry.held(&b)),
                retained,
            )
        };
        let short = answers(16);
        assert_eq!(
            (answers(1 << 20), short.0, short.1, short.2),
            (
                short,
                (
                    true,
                    true,
                    Err(Refused::Cancelled),
                    Err(Refused::DuplicateCallId),
                    false,
                    Err(Refused::DuplicateCallId),
                    false,
                    Ok(()),
                    true,
                ),
                (true, false, true),
                (3, 2),
            ),
            "ids sharing all but their last bytes keep their answers, and only their count \
             sets the bytes retained"
        );
    }
}
