//! Synchronous checkout reads inside one authenticated remote hook delivery.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use gobby_agents::effects::{
    CheckoutQuery, CheckoutRead, CheckoutReadReply, EntryKind, FileEntry, MachineEffects,
};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_ingress::adapter_execution::AdapterExecutionError;
use gobby_ingress::envelope::Envelope;
use gobby_sessions::{hook_rows::HookRows, model::SessionRow};
use gobby_tasks::git::lexical_normal;
use gobby_workflows::event::SessionSource;
use gobby_workflows::seams::{
    CheckoutFacts, CheckoutReadCode as Code, NodeCheckoutBackend, NodeGitResult, NodeReadError,
    NodeReply, NodeRequest, PathFact, PathKind,
};
use tokio::runtime::Handle;
use uuid::Uuid;

use super::binding_reads::bound_session;
use crate::hook_inbox_drain::{PROVIDER_SESSION_KEYS, provider_session_id};

const FILES_TIMEOUT_MS: u64 = 5_000;
const BRIDGE_MARGIN_MS: u64 = 10_000;

tokio::task_local! {
    pub(super) static DELIVERY: NodeCheckout;
}

/// Each worker gets a clone of the same delivery, including its first failure.
#[derive(Clone, Default)]
pub(crate) struct NodeCheckout {
    delivery: Option<Arc<Delivery>>,
    cutoff: Option<Instant>,
}

struct Delivery {
    machine: Uuid,
    checkout: Result<RegisteredCheckout, Code>,
    session_project: OnceLock<Uuid>,
    pool: Arc<Pool>,
    effects: Arc<dyn MachineEffects>,
    runtime: Handle,
    deadline: Instant,
    failure: Mutex<Option<Code>>,
}

#[derive(Clone, PartialEq, Eq)]
struct RegisteredCheckout {
    root: PathBuf,
    project: Uuid,
}

impl NodeCheckout {
    pub(crate) fn current() -> Self {
        let mut checkout = DELIVERY.try_with(Clone::clone).unwrap_or_default();
        checkout.cutoff = FenceCapture::cutoff().map(|cutoff| cutoff.into_std());
        checkout
    }

    pub(super) async fn admit(
        pool: Arc<Pool>,
        effects: Arc<dyn MachineEffects>,
        machine: Uuid,
        cwd: &str,
        deadline: Instant,
    ) -> Self {
        let checkout =
            match tokio::time::timeout_at(deadline.into(), roots_for_machine(&pool, machine)).await
            {
                Ok(Ok(roots)) => registered_checkout(Path::new(cwd), &roots).cloned(),
                Ok(Err(code)) => Err(code),
                Err(_) => Err(Code::NodeTimeout),
            };
        Self {
            delivery: Some(Arc::new(Delivery {
                machine,
                checkout,
                session_project: OnceLock::new(),
                pool,
                effects,
                runtime: Handle::current(),
                deadline,
                failure: Mutex::new(None),
            })),
            cutoff: None,
        }
    }

    /// A bound session or rule pass must agree with the admitted checkout's project.
    pub(crate) fn require_project(&self, project: Uuid) {
        if let Some(delivery) = &self.delivery
            && let Ok(checkout) = &delivery.checkout
            && checkout.project != project
        {
            delivery.latch(Code::Other("checkout_project_mismatch".into()));
        }
    }
}

/// Translation can read shell path facts before the hook resolves its rule project.
/// Bind those reads to a machine-owned session row or an already verified replay row.
pub(super) async fn bind_session_project(
    rows: &HookRows<'_>,
    scope: EpochScope,
    header: Option<&str>,
    envelope: &Envelope,
    replay: Option<&SessionRow>,
) -> Result<(), AdapterExecutionError> {
    let (EpochScope::Remote(machine), Some(delivery)) = (scope, NodeCheckout::current().delivery)
    else {
        return Ok(());
    };
    let body = &envelope.input_data;
    let project = if let Some(row) = replay {
        (row.machine_id == machine && row.source == envelope.source).then_some(row.project_id)
    } else if let Some(source) = SessionSource::from_wire(&envelope.source)
        && let Some(external) = provider_session_id(Some(body))
        && PROVIDER_SESSION_KEYS.iter().all(|key| {
            body.get(*key)
                .and_then(serde_json::Value::as_str)
                .is_none_or(|other| other.trim().is_empty() || other.trim() == external)
        })
    {
        bound_session(rows, header, machine, external, source)
            .await?
            .map(|row| row.project_id)
    } else {
        None
    };
    if let Some(project) = project
        && delivery.session_project.get_or_init(|| project) != &project
    {
        delivery.latch(Code::Other("checkout_project_mismatch".into()));
    }
    Ok(())
}

async fn roots_for_machine(pool: &Pool, machine: Uuid) -> Result<Vec<RegisteredCheckout>, Code> {
    let registry_unavailable = || Code::Other("checkout_registry_unavailable".into());
    let client = pool.get().await.map_err(|_| registry_unavailable())?;
    let rows = client
        .query(
            "SELECT project_id, root_path FROM project_checkouts WHERE machine_id = $1
             UNION ALL
             SELECT project_id, worktree_path FROM worktrees
                 WHERE machine_id = $1 AND status = 'active'
             UNION ALL
             SELECT project_id, clone_path FROM clones
                 WHERE machine_id = $1 AND status = 'active'",
            &[&machine],
        )
        .await
        .map_err(|_| registry_unavailable())?;
    let mut roots = Vec::with_capacity(rows.len());
    for row in rows {
        let path: &str = row.try_get(1).map_err(|_| invalid_reply())?;
        let path = Path::new(path);
        if path.is_absolute() {
            roots.push(RegisteredCheckout {
                root: lexical_normal(path),
                project: row.try_get(0).map_err(|_| invalid_reply())?,
            });
        }
    }
    Ok(roots)
}

fn registered_checkout<'a>(
    cwd: &Path,
    roots: &'a [RegisteredCheckout],
) -> Result<&'a RegisteredCheckout, Code> {
    if !cwd.is_absolute() {
        return Err(Code::NoProjectRoot);
    }
    let cwd = lexical_normal(cwd);
    let mut selected = None;
    let mut depth = 0;
    let mut conflict = false;
    for checkout in roots
        .iter()
        .filter(|checkout| cwd.starts_with(&checkout.root))
    {
        let components = checkout.root.components().count();
        if components > depth {
            depth = components;
            selected = Some(checkout);
            conflict = false;
        } else if components == depth && selected != Some(checkout) {
            conflict = true;
        }
    }
    if conflict {
        return Err(Code::Other("checkout_project_mismatch".into()));
    }
    selected.ok_or(Code::NoProjectRoot)
}

impl NodeCheckoutBackend for NodeCheckout {
    fn read(&mut self, machine: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        let delivery = self
            .delivery
            .as_ref()
            .ok_or(NodeReadError::TransportClosed)?;
        let mut failure = delivery
            .failure
            .lock()
            .map_err(|_| NodeReadError::TransportClosed)?;
        if let Some(code) = &*failure {
            return Err(NodeReadError::Command(code.clone()));
        }
        let answer = delivery.read(machine, request, self.cutoff);
        if let Err(code) = &answer
            && !code.is_per_request()
        {
            *failure = Some(code.clone());
        }
        answer.map_err(NodeReadError::Command)
    }

    fn delivery_failure(&self) -> Option<Code> {
        self.delivery
            .as_ref()
            .and_then(|delivery| match delivery.failure.lock() {
                Ok(failure) => failure.clone(),
                Err(_) => Some(Code::ChannelClosed),
            })
    }

    fn latch_delivery_failure(&mut self, code: &Code) {
        if let Some(delivery) = &self.delivery {
            delivery.latch(code.clone());
        }
    }
}

impl Delivery {
    fn latch(&self, code: Code) {
        if let Ok(mut first) = self.failure.lock() {
            first.get_or_insert(code);
        }
    }

    fn read(
        &self,
        machine: Uuid,
        request: NodeRequest,
        cutoff: Option<Instant>,
    ) -> Result<NodeReply, Code> {
        if self.machine != machine {
            return Err(Code::Other("wrong_machine".into()));
        }
        let checkout = self.checkout.as_ref().map_err(Clone::clone)?;
        let project = self
            .session_project
            .get()
            .ok_or_else(|| Code::Other("checkout_session_unbound".into()))?;
        if checkout.project != *project {
            return Err(Code::Other("checkout_project_mismatch".into()));
        }
        let (request, timeout_ms) = wire_request(request)?;
        let cwd = Path::new(&request.cwd);
        if !cwd.is_absolute() || !lexical_normal(cwd).starts_with(&checkout.root) {
            return Err(Code::Outside);
        }
        let files = matches!(request.query, CheckoutQuery::Files { .. });
        let deadline = cutoff.map_or(self.deadline, |cutoff| cutoff.min(self.deadline));
        let wait = Duration::from_millis(timeout_ms.saturating_add(BRIDGE_MARGIN_MS))
            .min(deadline.saturating_duration_since(Instant::now()));
        if wait.is_zero() {
            return Err(Code::NodeTimeout);
        }
        let effects = Arc::clone(&self.effects);
        let pool = Arc::clone(&self.pool);
        let checkout = checkout.clone();
        let (send, receive) = mpsc::sync_channel(1);
        let call = self.runtime.spawn(FenceCapture::carry(async move {
            let reply = async {
                let roots = roots_for_machine(&pool, machine).await?;
                if registered_checkout(Path::new(&request.cwd), &roots)? != &checkout {
                    return Err(Code::Other("checkout_registration_changed".into()));
                }
                let reply = effects
                    .checkout_read(machine, request)
                    .await
                    .map_err(|failure| effect_code(failure.code))?;
                parse_reply(&checkout, &roots, files, reply)
            }
            .await;
            let _ = send.send(reply);
        }));
        match receive.recv_timeout(wait) {
            Ok(reply) => reply,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                call.abort();
                Err(Code::NodeTimeout)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(Code::NodeReplyLost),
        }
    }
}

fn effect_code(code: String) -> Code {
    match code.as_str() {
        "invalid_payload" => Code::InvalidPayload,
        "no_project_root" => Code::NoProjectRoot,
        "outside" => Code::Outside,
        "node_timeout" => Code::NodeTimeout,
        "node_reply_lost" => Code::NodeReplyLost,
        "channel_closed" => Code::ChannelClosed,
        _ => Code::Other(code),
    }
}

fn wire_request(request: NodeRequest) -> Result<(CheckoutRead, u64), Code> {
    let (cwd, query, timeout_ms) = match request {
        NodeRequest::Files {
            cwd,
            paths,
            read_limit,
        } => (
            cwd,
            CheckoutQuery::Files {
                paths,
                read_limit: read_limit
                    .map(u64::try_from)
                    .transpose()
                    .map_err(|_| Code::InvalidPayload)?,
            },
            FILES_TIMEOUT_MS,
        ),
        NodeRequest::Git {
            cwd,
            args,
            stdin,
            timeout_ms,
        } => (
            cwd,
            CheckoutQuery::Git {
                args: args
                    .into_iter()
                    .map(|arg| arg.into_string().map_err(|_| Code::InvalidPayload))
                    .collect::<Result<_, _>>()?,
                stdin: stdin.map(|bytes| STANDARD.encode(bytes)),
                timeout_ms,
            },
            timeout_ms,
        ),
    };
    Ok((CheckoutRead { cwd, query }, timeout_ms))
}

fn parse_reply(
    checkout: &RegisteredCheckout,
    roots: &[RegisteredCheckout],
    files: bool,
    reply: CheckoutReadReply,
) -> Result<NodeReply, Code> {
    if !Path::new(&reply.root).is_absolute()
        || lexical_normal(Path::new(&reply.root)) != checkout.root
        || reply.project_id.parse::<Uuid>().ok() != Some(checkout.project)
        || !Path::new(&reply.home).is_absolute()
        || !Path::new(&reply.temp_dir).is_absolute()
    {
        return Err(invalid_reply());
    }
    match (files, reply.files, reply.git) {
        (true, Some(files), None) => Ok(NodeReply::Files(CheckoutFacts {
            root: reply.root,
            project_id: reply.project_id,
            home: reply.home,
            temp_dir: reply.temp_dir,
            files: files
                .into_iter()
                .map(|entry| path_fact(checkout, roots, entry))
                .collect::<Result<_, _>>()?,
        })),
        (false, None, Some(git)) => Ok(NodeReply::Git(NodeGitResult {
            exit_code: git
                .exit_code
                .map(i32::try_from)
                .transpose()
                .map_err(|_| invalid_reply())?,
            timed_out: git.timed_out,
            stdout: STANDARD.decode(git.stdout).map_err(|_| invalid_reply())?,
            stderr: git.stderr,
            truncated: git.truncated,
        })),
        _ => Err(invalid_reply()),
    }
}

fn path_fact(
    checkout: &RegisteredCheckout,
    roots: &[RegisteredCheckout],
    entry: FileEntry,
) -> Result<PathFact, Code> {
    let kind = match entry.kind {
        EntryKind::File => PathKind::File,
        EntryKind::Dir => PathKind::Dir,
        EntryKind::Other => PathKind::Other,
        EntryKind::Missing => PathKind::Missing,
        EntryKind::Outside => PathKind::Outside,
    };
    let resolved = Path::new(&entry.resolved);
    let normalized = lexical_normal(resolved);
    if kind != PathKind::Outside && !resolved.is_absolute() {
        return Err(invalid_reply());
    }
    if kind == PathKind::Outside
        && (entry.data.is_some()
            || entry.checkout_root.is_some()
            || entry.git_common_dir.is_some()
            || entry.project_root.is_some()
            || entry.project_id.is_some())
    {
        return Err(invalid_reply());
    }
    let mut fact_root = &checkout.root;
    if kind != PathKind::Outside {
        let registered = registered_checkout(resolved, roots).ok();
        let same_project = registered.filter(|root| root.project == checkout.project);
        if !normalized.starts_with(&checkout.root) {
            let Some(linked) = same_project.filter(|root| {
                entry
                    .checkout_root
                    .as_deref()
                    .map(Path::new)
                    .is_some_and(|reported| {
                        reported.is_absolute() && lexical_normal(reported) == root.root
                    })
            }) else {
                return Ok(outside_fact(entry.path));
            };
            fact_root = &linked.root;
        } else if same_project.is_none() {
            return Ok(outside_fact(entry.path));
        }
    }
    if let Some(root) = entry.checkout_root.as_deref().map(Path::new) {
        let normalized_root = lexical_normal(root);
        if !root.is_absolute()
            || !normalized_root.starts_with(fact_root)
            || !normalized.starts_with(normalized_root)
        {
            return Err(invalid_reply());
        }
    }
    let mut nested_project = false;
    if let Some(root) = entry.project_root.as_deref().map(Path::new) {
        let normalized_root = lexical_normal(root);
        if !root.is_absolute()
            || !normalized_root.starts_with(fact_root)
            || !normalized.starts_with(&normalized_root)
        {
            return Err(invalid_reply());
        }
        nested_project = &normalized_root != fact_root;
    }
    // Linked worktrees can share a common dir outside the admitted root. Hooks compare
    // this path as a repository fact; every read still goes through the registered checkout.
    if entry
        .git_common_dir
        .as_deref()
        .is_some_and(|dir| entry.checkout_root.is_none() || !Path::new(dir).is_absolute())
        || entry.project_id.as_deref().is_some_and(|id| {
            !id.parse::<Uuid>()
                .is_ok_and(|id| nested_project || id == checkout.project)
        })
    {
        return Err(invalid_reply());
    }
    Ok(PathFact {
        path: entry.path,
        resolved: entry.resolved,
        kind,
        checkout_root: entry.checkout_root,
        git_common_dir: entry.git_common_dir,
        project_root: entry.project_root,
        project_id: entry.project_id,
        data: entry
            .data
            .map(|data| STANDARD.decode(data))
            .transpose()
            .map_err(|_| invalid_reply())?,
        truncated: entry.truncated,
    })
}

fn outside_fact(path: String) -> PathFact {
    PathFact {
        resolved: path.clone(),
        path,
        kind: PathKind::Outside,
        checkout_root: None,
        git_common_dir: None,
        project_root: None,
        project_id: None,
        data: None,
        truncated: false,
    }
}

fn invalid_reply() -> Code {
    Code::Other("invalid_reply".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_path_facts_expose_content_only_for_a_registered_checkout() {
        let project = Uuid::from_u128(1);
        let checkout = RegisteredCheckout {
            root: "/repo/main".into(),
            project,
        };
        let linked = RegisteredCheckout {
            root: "/repo/linked".into(),
            project,
        };
        let entry = || FileEntry {
            path: "../linked/fixture.sh".into(),
            resolved: "/repo/linked/fixture.sh".into(),
            kind: EntryKind::File,
            checkout_root: Some("/repo/linked".into()),
            git_common_dir: Some("/repo/main/.git".into()),
            project_root: Some("/repo/linked".into()),
            project_id: Some(project.to_string()),
            data: Some(STANDARD.encode(b"fixture")),
            truncated: true,
        };
        let fact = path_fact(&checkout, &[checkout.clone(), linked], entry()).unwrap();
        assert_eq!(fact.kind, PathKind::File);
        assert_eq!(fact.data.as_deref(), Some(b"fixture".as_slice()));
        assert_eq!(fact.checkout_root.as_deref(), Some("/repo/linked"));

        let fact = path_fact(&checkout, std::slice::from_ref(&checkout), entry()).unwrap();
        assert_eq!(fact.kind, PathKind::Outside);
        assert_eq!(fact.resolved, fact.path);
        assert!(fact.data.is_none());
        assert!(fact.checkout_root.is_none());
        assert!(fact.git_common_dir.is_none());
        assert!(fact.project_root.is_none());
        assert!(fact.project_id.is_none());
        assert!(!fact.truncated);
    }
}
