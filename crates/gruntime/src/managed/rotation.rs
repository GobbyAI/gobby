//! Managed credential rotation: Python's `ManagedCredentialManager.rotate`,
//! `_rotate_if_generation`, `reuse_current_during_drain` and `_rotation_owner_is_live`
//! (src/gobby/storage/managed_credentials.py:433-555, :612-759), the launch-grant rewriter binding
//! (runner_init/servers.py:631-652) and one attempt of the retry caller
//! (`_issue_managed_with_retry`'s `attempt`, runner_init/servers.py:447-464).
//!
//! Outcomes (rulings R18, R28, R36.4 and R36.5):
//! - Reuse answers `None` only when the execution has no draining binding. A binding that is not
//!   live, or is ambiguous, refuses as `Authorization`; an unsafe or mismatched bootstrap as
//!   `Issuance`; authority that changed between the two reads as `Authorization`. Every refusal
//!   writes nothing.
//! - Rotation's zero-write cases (owner not live, lost race) answer `None`, and a predecessor
//!   bootstrap read failure answers `Issuance`, with nothing written.
//! - A failure after the successor exists restores the predecessor bootstrap (only when
//!   `grant.json` existed at the start), revokes the successor with `rotation-rollback`, runs
//!   `cancel_principal_rotation(execution, g, s)` and answers `Issuance`. A failed restore is
//!   logged and revoke and cancel still run. `s` is always the generation the SQL returned.
//! - The directory sync added after the grant rename (R4 item 4) is logged on failure and the
//!   rotation counts as done.
//!
//! A hub read or write that fails where Python lets the driver's error escape (the reuse and
//! liveness reads, `cancel_principal_rotation`) answers `Credential(Issuance)`, or
//! `Credential(IssuanceOutage)` for a hub pool outage: native has no counterpart of a raw driver
//! error, and the variant carries none of its text. A rotation whose `try` failed on an outage
//! answers `IssuanceOutage`, so the retry reads it as transient, as Python's cause chain does.
//!
//! The fault seam: [`RotationProbe`] is awaited at each named [`RotationPoint`]. Production
//! passes [`NoProbe`], which always answers `Ok`. A probe error at a point is that step's own
//! failure; a probe may also change state (the tests' between-reads rows). No file state reaches
//! these points faithfully: `_ensure_private_directory` re-chmods the execution directory to
//! 0700, and `revoke` writes in the same directory, so a read-only directory would break the
//! compensation path itself. Python's own tests inject at the same call granularity
//! (tests/storage/test_managed_credentials.py:500-599).

use std::fs::File;
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use tokio_postgres::Client;
use uuid::Uuid;

use super::bootstrap::{
    Bootstrap, execution_root, materialize_bootstrap, python_equals_int, replace_private_file,
    require_private_files,
};
use super::credential::{
    CredentialError, Failure, HubOutage, IssueRequest, ManagedCredential, ManagedCredentials,
    OwnerKind, auth_schema, is_pool_unavailable, scoped_dsn, validate_expiry,
};
use super::fromisoformat::fromisoformat_instant;
use super::launch::{GrantRewrite, rewrite_managed_grant_file};
use super::maintenance::MAINTENANCE;
use crate::conninfo::Conninfo;
use crate::handshake::random_password;

const BOOTSTRAP_FILE: &str = "bootstrap.json";
pub(super) const GRANT_FILE: &str = "grant.json";
const ROTATION_ROLLBACK: &str = "rotation-rollback";
/// The drain window `_rotation_owner_is_live` accepts (:725), Python's constant.
const DRAIN_WINDOW: Duration = Duration::from_secs(5 * 60);
/// `ACTIVE_AGENT_RUN_STATUSES` (storage/agents/_constants.py:44-48).
const ACTIVE_AGENT_RUN_STATUSES: [&str; 3] = ["queued", "pending", "running"];

const NO_BINDING: &str = "managed principal binding does not exist";
const NOT_LIVE: &str = "managed rotation binding is not live";
const AMBIGUOUS: &str = "managed rotation binding is ambiguous";
const DOES_NOT_MATCH: &str = "managed rotation authority does not match";
const BOOTSTRAP_UNAVAILABLE: &str = "managed current bootstrap is unavailable";
const CHANGED: &str = "managed rotation authority changed";
const ROTATION_FAILED: &str = "managed credential rotation failed";

/// Python's rotation and reuse refusals. The messages are Python's; none carries a value from the
/// hub, a path or a DSN.
#[derive(Debug, thiserror::Error)]
pub enum RotationError {
    /// `CredentialAuthorizationError` with Python's message.
    #[error("{0}")]
    Authorization(&'static str),
    /// `CredentialIssuanceError` with Python's message.
    #[error("{0}")]
    Issuance(&'static str),
    /// `CredentialRotationLostRaceError`, a `CredentialIssuanceError` subclass
    /// (storage/managed_credential_types.py:74).
    #[error("managed credential rotation lost binding race")]
    LostRace,
    /// A refusal of `issue`, `revoke` or the expiry check, or a hub failure Python lets escape.
    #[error(transparent)]
    Credential(#[from] CredentialError),
    /// `Issuance` with Python's message, raised from a hub pool outage
    /// (`raise CredentialIssuanceError(...) from error`, managed_credentials.py:682).
    #[error("{0}")]
    IssuanceOutage(&'static str, #[source] HubOutage),
}

impl RotationError {
    /// `_transient_rotation_failure` (runner_init/servers.py:426-430): the lost race, or a hub
    /// pool outage anywhere in the error's source chain (`is_pool_unavailable`). Python's
    /// `TimeoutError` arm has no producer on this path (R47.3).
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::LostRace) || is_pool_unavailable(self)
    }
}

/// `_rotate_if_generation`'s `raise CredentialIssuanceError(...) from error` (:682) for the
/// failure that ended its `try`.
pub(super) fn rotation_failure(failure: Failure) -> RotationError {
    match failure {
        Failure::Outage => RotationError::IssuanceOutage(ROTATION_FAILED, HubOutage),
        Failure::Hub(_) | Failure::Issuance => RotationError::Issuance(ROTATION_FAILED),
    }
}

/// A named point of rotation or reuse where the probe is awaited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationPoint {
    /// Before the successor bootstrap is materialized (`_materialize_bootstrap`).
    Materialize,
    /// Before the launch grant is rewritten (`rewrite_managed_grant_file`); an error stands for
    /// any failure inside it, the grant temp write, sync and rename included.
    Rewrite,
    /// Before the predecessor bootstrap bytes are restored (`_restore_bootstrap`).
    Restore,
    /// The native directory sync after the grant rename (R4 item 4).
    GrantDirectorySync,
    /// Reuse, after the bootstrap was read and checked and before the bindings are re-read.
    ReuseReread,
}

/// The future a probe answers.
pub type ProbeFuture<'a> = Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;

/// The fault-injection seam. Production passes [`NoProbe`].
pub trait RotationProbe: Sync {
    fn reached(&self, point: RotationPoint) -> ProbeFuture<'_>;
}

/// The production probe: every point passes.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProbe;

impl RotationProbe for NoProbe {
    fn reached(&self, _point: RotationPoint) -> ProbeFuture<'_> {
        Box::pin(std::future::ready(Ok(())))
    }
}

/// The active lease's grant signing context Python's `_rewrite_launch_grant` reads, and the
/// managed capability signing key (`read_managed_signing_key`). The secret and the key sign, so
/// the type has no `Debug`.
#[derive(Clone, Copy)]
pub struct GrantSigning<'a> {
    pub deployment_token: &'a str,
    pub fencing_epoch: i64,
    pub signing_secret: &'a str,
    pub signing_key: Option<&'a [u8]>,
}

/// What a rotation needs beyond the manager: the launch-grant signing context (`None` is
/// Python's unbound rewriter or a lease without a signing context) and the probe.
#[derive(Clone, Copy)]
pub struct RotationContext<'a> {
    pub signing: Option<GrantSigning<'a>>,
    pub probe: &'a dyn RotationProbe,
}

/// The owner identity `reuse_current_during_drain` checks the current binding against.
#[derive(Debug, Clone, Copy)]
pub struct ReuseRequest {
    pub managed_execution_id: Uuid,
    pub owner_kind: OwnerKind,
    pub session_id: Uuid,
    pub project_id: Uuid,
}

/// The owner columns a reused binding must carry.
pub(super) struct Owner {
    pub(super) kind: &'static str,
    pub(super) agent_run_id: Option<Uuid>,
    pub(super) session_id: Uuid,
    pub(super) project_id: Uuid,
}

/// One row of `managed_binding_states(machine)` (migration 466), every column, so two reads
/// compare as Python compares its row lists.
#[derive(Debug, PartialEq)]
pub(super) struct BindingState {
    pub(super) managed_execution_id: Uuid,
    role_name: String,
    pub(super) credential_generation: i32,
    pub(super) owner_kind: String,
    pub(super) agent_run_id: Option<Uuid>,
    pub(super) session_id: Option<Uuid>,
    pub(super) project_id: Option<Uuid>,
    pub(super) issuing_machine_id: Option<Uuid>,
    pub(super) expires_at: Option<SystemTime>,
    revocation_requested_at: Option<SystemTime>,
    predecessor_drain_deadline: Option<SystemTime>,
    pub(super) login_capable: Option<bool>,
    pub(super) code_overlay_project_id: Option<Uuid>,
}

impl BindingState {
    /// Neither a revocation request nor a drain deadline: current authority.
    pub(super) fn is_current(&self) -> bool {
        self.revocation_requested_at.is_none() && self.predecessor_drain_deadline.is_none()
    }

    /// The same owner, project, machine and overlay: what a rotation must copy.
    pub(super) fn same_authority(&self, other: &Self) -> bool {
        self.owner_kind == other.owner_kind
            && self.agent_run_id == other.agent_run_id
            && self.session_id == other.session_id
            && self.project_id == other.project_id
            && self.issuing_machine_id == other.issuing_machine_id
            && self.code_overlay_project_id == other.code_overlay_project_id
    }

    /// `_rotation_owner_is_live`'s predecessor check (:719-742) against `current`.
    pub(super) fn drains_into(&self, current: &Self) -> bool {
        let window = match (
            self.revocation_requested_at,
            self.predecessor_drain_deadline,
        ) {
            (Some(requested), Some(deadline)) => {
                requested < deadline
                    && requested
                        .checked_add(DRAIN_WINDOW)
                        .is_some_and(|limit| deadline <= limit)
            }
            _ => false,
        };
        window
            && current.credential_generation.checked_sub(1) == Some(self.credential_generation)
            && self.same_authority(current)
    }
}

/// The hub failure Python lets escape as the driver's error; an outage stays an outage.
pub(super) fn hub_failure(failure: impl Into<Failure>) -> RotationError {
    RotationError::Credential(failure.into().into_issuance())
}

/// The machine's `managed_binding_states` rows for the execution, in the function's order.
async fn binding_states(
    pool: &Pool,
    machine_id: Uuid,
    managed_execution_id: Uuid,
) -> Result<Vec<BindingState>, RotationError> {
    let client = pool.get().await.map_err(hub_failure)?;
    let auth = auth_schema(&client).await.map_err(hub_failure)?;
    let rows = client
        .query(
            &format!(
                "SELECT managed_execution_id, role_name::text, credential_generation, \
                 owner_kind, agent_run_id, session_id, project_id, issuing_machine_id, \
                 expires_at, revocation_requested_at, predecessor_drain_deadline, \
                 login_capable, code_overlay_project_id \
                 FROM {auth}.managed_binding_states($1) WHERE managed_execution_id = $2"
            ),
            &[&machine_id, &managed_execution_id],
        )
        .await
        .map_err(hub_failure)?;
    rows.iter()
        .map(|row| {
            Ok(BindingState {
                managed_execution_id: row.try_get(0)?,
                role_name: row.try_get(1)?,
                credential_generation: row.try_get(2)?,
                owner_kind: row.try_get(3)?,
                agent_run_id: row.try_get(4)?,
                session_id: row.try_get(5)?,
                project_id: row.try_get(6)?,
                issuing_machine_id: row.try_get(7)?,
                expires_at: row.try_get(8)?,
                revocation_requested_at: row.try_get(9)?,
                predecessor_drain_deadline: row.try_get(10)?,
                login_capable: row.try_get(11)?,
                code_overlay_project_id: row.try_get(12)?,
            })
        })
        .collect::<Result<_, tokio_postgres::Error>>()
        .map_err(hub_failure)
}

/// What a grant takes from its execution's current binding.
pub(crate) struct CurrentBinding {
    pub(crate) credential_generation: i32,
    pub(crate) code_overlay_project_id: Option<Uuid>,
}

/// The execution's one current binding, or `None` when it has none or several. Reads only.
pub(crate) async fn current_binding(
    pool: &Pool,
    machine_id: Uuid,
    managed_execution_id: Uuid,
) -> Result<Option<CurrentBinding>, RotationError> {
    let bindings = binding_states(pool, machine_id, managed_execution_id).await?;
    let mut current = bindings.iter().filter(|binding| binding.is_current());
    Ok(match (current.next(), current.next()) {
        (Some(binding), None) => Some(CurrentBinding {
            credential_generation: binding.credential_generation,
            code_overlay_project_id: binding.code_overlay_project_id,
        }),
        _ => None,
    })
}

fn owner_kind_text(kind: OwnerKind) -> &'static str {
    match kind {
        OwnerKind::AgentRun => "agent_run",
        OwnerKind::ToolChat => "tool_chat",
    }
}

impl ManagedCredentials {
    /// `rotate` (:433-454): the expiry check and the heartbeat, the live generation (none
    /// refuses as `Authorization`), then `_rotate_if_generation`, whose `None` is `LostRace`.
    pub async fn rotate(
        &self,
        managed_execution_id: Uuid,
        expires_at: SystemTime,
        context: &RotationContext<'_>,
    ) -> Result<ManagedCredential, RotationError> {
        require_private_files()?;
        let issued_at = SystemTime::now();
        let expires_at = validate_expiry(issued_at, expires_at)?;
        self.heartbeat().await?;
        let Some(predecessor_generation) =
            self.live_binding_generation(managed_execution_id).await?
        else {
            return Err(RotationError::Authorization(NO_BINDING));
        };
        self.rotate_if_generation(
            managed_execution_id,
            predecessor_generation,
            issued_at,
            expires_at,
            context,
        )
        .await?
        .ok_or(RotationError::LostRace)
    }

    /// `_rotate_if_generation` (:612-689).
    pub async fn rotate_if_generation(
        &self,
        managed_execution_id: Uuid,
        predecessor_generation: i32,
        issued_at: SystemTime,
        expires_at: SystemTime,
        context: &RotationContext<'_>,
    ) -> Result<Option<ManagedCredential>, RotationError> {
        self.rotate_generation(
            managed_execution_id,
            predecessor_generation,
            (issued_at, expires_at),
            None,
            context,
        )
        .await
    }

    /// [`Self::rotate_if_generation`]. With `confirm`, the predecessor a maintenance renewal
    /// matched, the rotation is also confirmed against it before anything uses the successor
    /// (R35.3), and a failed check is a failure after the successor exists.
    pub(super) async fn rotate_generation(
        &self,
        managed_execution_id: Uuid,
        predecessor_generation: i32,
        (issued_at, expires_at): (SystemTime, SystemTime),
        confirm: Option<&BindingState>,
        context: &RotationContext<'_>,
    ) -> Result<Option<ManagedCredential>, RotationError> {
        require_private_files()?;
        if !self.rotation_owner_is_live(managed_execution_id).await? {
            return Ok(None);
        }
        let bootstrap_path =
            execution_root(&self.runtime_root, managed_execution_id).join(BOOTSTRAP_FILE);
        let password = random_password();
        let mut successor = None;
        let mut predecessor_bootstrap = None;
        let rotated = self
            .rotate_minting(
                &Minting {
                    managed_execution_id,
                    predecessor_generation,
                    issued_at,
                    expires_at,
                    password: &password,
                    bootstrap_path: &bootstrap_path,
                    confirm,
                    context,
                },
                &mut successor,
                &mut predecessor_bootstrap,
            )
            .await;
        drop(password);
        let failure = match rotated {
            Ok(credential) => return Ok(credential),
            Err(failure) => failure,
        };
        if let Some(successor_generation) = successor {
            if let Some(payload) = predecessor_bootstrap {
                let restored = match context.probe.reached(RotationPoint::Restore).await {
                    Ok(()) => {
                        replace_private_file(&bootstrap_path, ".bootstrap-rollback-", &payload)
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = restored {
                    tracing::error!(
                        target: "gobby.runtime",
                        "Failed to restore managed bootstrap for {managed_execution_id}: {}",
                        error.kind()
                    );
                }
            }
            let mut revoked = self
                .revoke(
                    managed_execution_id,
                    Some(successor_generation),
                    ROTATION_ROLLBACK,
                )
                .await
                .map(drop)
                .map_err(RotationError::from);
            // Python's `revoke` raising ends the `except` arm before the cancel. A maintenance
            // renewal still cancels (R35.3): the successor can be revoked by then, and the
            // predecessor is the execution's only other binding.
            if revoked.is_ok() || confirm.is_some() {
                revoked = revoked.and(
                    self.cancel_rotation(
                        managed_execution_id,
                        predecessor_generation,
                        successor_generation,
                    )
                    .await,
                );
            }
            revoked?;
        }
        Err(rotation_failure(failure))
    }

    /// The body of `_rotate_if_generation`'s `try`: `Ok(None)` when the SQL returns no row.
    /// `successor` names the generation the SQL returned once it exists, and
    /// `predecessor_bootstrap` the bytes read when `grant.json` existed.
    async fn rotate_minting(
        &self,
        minting: &Minting<'_>,
        successor: &mut Option<i32>,
        predecessor_bootstrap: &mut Option<Vec<u8>>,
    ) -> Result<Option<ManagedCredential>, Failure> {
        let execution = minting.managed_execution_id;
        let grant_path = minting.bootstrap_path.with_file_name(GRANT_FILE);
        if grant_path.exists() {
            *predecessor_bootstrap =
                Some(std::fs::read(minting.bootstrap_path).map_err(|_| Failure::Issuance)?);
        }
        let (role_name, generation) = {
            let auth = self.auth_schema().await?;
            let Some(row) = self
                .write(
                    &format!(
                        "SELECT role_name::text, credential_generation \
                         FROM {auth}.rotate_principal_if_generation($1, $2, $3, $4)"
                    ),
                    &[
                        &execution,
                        &minting.predecessor_generation,
                        &minting.expires_at,
                        &minting.password,
                    ],
                )
                .await?
            else {
                return Ok(None);
            };
            let role_name: String = row.try_get(0).map_err(|_| Failure::Issuance)?;
            let generation: i32 = row.try_get(1).map_err(|_| Failure::Issuance)?;
            (role_name, generation)
        };
        *successor = Some(generation);
        if let Some(matched) = minting.confirm
            && !self.maintenance_rotation_holds(matched, generation).await?
        {
            return Err(Failure::Issuance);
        }
        let scoped = scoped_dsn(&self.hub_conninfo, &role_name, minting.password, execution)
            .map_err(|_| Failure::Issuance)?;
        minting
            .context
            .probe
            .reached(RotationPoint::Materialize)
            .await
            .map_err(|_| Failure::Issuance)?;
        let bootstrap_path = materialize_bootstrap(
            &self.runtime_root,
            &Bootstrap {
                managed_execution_id: execution,
                role_name: &role_name,
                credential_generation: generation,
                expires_at: minting.expires_at,
                scoped_dsn: &scoped,
            },
        )
        .map_err(|_| Failure::Issuance)?;
        let credential = ManagedCredential {
            managed_execution_id: execution,
            role_name,
            credential_generation: generation,
            issued_at: minting.issued_at,
            expires_at: minting.expires_at,
            bootstrap_path,
        };
        if predecessor_bootstrap.is_some() {
            rewrite_launch_grant(&credential, &scoped, minting.context)
                .await
                .map_err(|()| Failure::Issuance)?;
        }
        Ok(Some(credential))
    }

    /// `cancel_principal_rotation(execution, g, s)` (baseline.sql:87-111).
    async fn cancel_rotation(
        &self,
        managed_execution_id: Uuid,
        predecessor_generation: i32,
        successor_generation: i32,
    ) -> Result<(), RotationError> {
        let auth = self.auth_schema().await.map_err(hub_failure)?;
        self.write(
            &format!("SELECT {auth}.cancel_principal_rotation($1, $2, $3)"),
            &[
                &managed_execution_id,
                &predecessor_generation,
                &successor_generation,
            ],
        )
        .await
        .map_err(hub_failure)?;
        Ok(())
    }

    /// `reuse_current_during_drain` (:456-555).
    pub async fn reuse_current_during_drain(
        &self,
        request: &ReuseRequest,
        probe: &dyn RotationProbe,
    ) -> Result<Option<ManagedCredential>, RotationError> {
        let execution = request.managed_execution_id;
        let owner = Owner {
            kind: owner_kind_text(request.owner_kind),
            agent_run_id: match request.owner_kind {
                OwnerKind::AgentRun => Some(execution),
                OwnerKind::ToolChat => None,
            },
            session_id: request.session_id,
            project_id: request.project_id,
        };
        self.reuse_owned_during_drain(execution, &owner, probe)
            .await
    }

    /// [`Self::reuse_current_during_drain`] for any owner, a maintenance execution included.
    pub(super) async fn reuse_owned_during_drain(
        &self,
        execution: Uuid,
        owner: &Owner,
        probe: &dyn RotationProbe,
    ) -> Result<Option<ManagedCredential>, RotationError> {
        require_private_files()?;
        let now = SystemTime::now();
        let bindings = self.binding_states(execution).await?;
        let draining = bindings.iter().any(|binding| {
            binding
                .predecessor_drain_deadline
                .is_some_and(|deadline| deadline > now)
        });
        if !draining {
            return Ok(None);
        }
        if bindings.len() != 2 || !self.rotation_owner_is_live(execution).await? {
            return Err(RotationError::Authorization(NOT_LIVE));
        }
        let mut current = bindings.iter().filter(|binding| binding.is_current());
        let (Some(binding), None) = (current.next(), current.next()) else {
            return Err(RotationError::Authorization(AMBIGUOUS));
        };
        let Some(expiry) = binding.expires_at.filter(|expiry| *expiry > now) else {
            return Err(RotationError::Authorization(DOES_NOT_MATCH));
        };
        if binding.owner_kind != owner.kind
            || binding.session_id != Some(owner.session_id)
            || binding.project_id != Some(owner.project_id)
            || binding.agent_run_id != owner.agent_run_id
            || binding.login_capable != Some(true)
        {
            return Err(RotationError::Authorization(DOES_NOT_MATCH));
        }
        let bootstrap_path = execution_root(&self.runtime_root, execution).join(BOOTSTRAP_FILE);
        let matches = read_private_bootstrap(&bootstrap_path)
            .is_ok_and(|bytes| self.bootstrap_names(&bytes, execution, binding, expiry));
        if !matches {
            return Err(RotationError::Issuance(BOOTSTRAP_UNAVAILABLE));
        }
        // A concurrent publication or revocation must never turn stale file data into a grant.
        probe
            .reached(RotationPoint::ReuseReread)
            .await
            .map_err(|_| hub_failure(Failure::Issuance))?;
        let latest = self.binding_states(execution).await?;
        if latest != bindings || !self.rotation_owner_is_live(execution).await? {
            return Err(RotationError::Authorization(CHANGED));
        }
        Ok(Some(ManagedCredential {
            managed_execution_id: execution,
            role_name: binding.role_name.clone(),
            credential_generation: binding.credential_generation,
            issued_at: now,
            expires_at: expiry,
            bootstrap_path,
        }))
    }

    /// Whether the bootstrap bytes name `binding` exactly (:519-532): the execution, generation,
    /// role and expiry, and a DSN whose `conninfo_to_dict` equals the scoped DSN rebuilt from the
    /// hub conninfo with the bootstrap's own non-empty password.
    ///
    /// The expiry is compared as an instant, as Python's `datetime.fromisoformat(...) != expiry`
    /// does (R46): any spelling of the binding's instant matches, and a naive or unparseable value
    /// does not.
    fn bootstrap_names(
        &self,
        bytes: &[u8],
        execution: Uuid,
        binding: &BindingState,
        expiry: SystemTime,
    ) -> bool {
        let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(bytes) else {
            return false;
        };
        let text = |key: &str| payload.get(key).and_then(Value::as_str);
        let Some(dsn) = text("database_url").and_then(|url| Conninfo::from_url(url).ok()) else {
            return false;
        };
        let Some(password) = dsn.get("password").filter(|password| !password.is_empty()) else {
            return false;
        };
        text("managed_execution_id") == Some(execution.to_string().as_str())
            && payload
                .get("credential_generation")
                .is_some_and(|value| python_equals_int(value, binding.credential_generation))
            && text("role_name") == Some(binding.role_name.as_str())
            && text("expires_at").and_then(fromisoformat_instant) == Some(expiry)
            && scoped_dsn(&self.hub_conninfo, &binding.role_name, password, execution)
                .ok()
                .and_then(|scoped| Conninfo::from_url(&scoped).ok())
                .is_some_and(|scoped| scoped.dict_eq(&dsn))
    }

    /// One attempt of `_issue_managed_with_retry` (runner_init/servers.py:447-464): issue when
    /// there is no live generation, else reuse during drain, else rotate. A refusal is returned
    /// as raised; the retry loop retries only [`RotationError::is_transient`] errors.
    pub async fn issue_or_rotate(
        &self,
        request: &ReuseRequest,
        expires_at: SystemTime,
        context: &RotationContext<'_>,
    ) -> Result<ManagedCredential, RotationError> {
        require_private_files()?;
        let execution = request.managed_execution_id;
        if self.live_binding_generation(execution).await?.is_none() {
            return Ok(self
                .issue_rewriting(
                    IssueRequest {
                        managed_execution_id: execution,
                        owner_kind: request.owner_kind,
                        session_id: request.session_id,
                        agent_run_id: match request.owner_kind {
                            OwnerKind::AgentRun => Some(execution),
                            OwnerKind::ToolChat => None,
                        },
                        expires_at,
                        requested_project_path: None,
                    },
                    Some(context),
                )
                .await?);
        }
        if let Some(reused) = self
            .reuse_current_during_drain(request, context.probe)
            .await?
        {
            return Ok(reused);
        }
        self.rotate(execution, expires_at, context).await
    }

    /// [`binding_states`] of this machine.
    pub(super) async fn binding_states(
        &self,
        managed_execution_id: Uuid,
    ) -> Result<Vec<BindingState>, RotationError> {
        binding_states(&self.pool, self.machine_id, managed_execution_id).await
    }

    /// `_rotation_owner_is_live` (:691-759): exactly one current binding among at most two with
    /// an expiry, an adjacent predecessor draining within five minutes under the same owner, and
    /// a live owner: a maintenance role that logs in, a live session, and for an agent run an
    /// active run.
    async fn rotation_owner_is_live(&self, execution_id: Uuid) -> Result<bool, RotationError> {
        let bindings: Vec<BindingState> = self
            .binding_states(execution_id)
            .await?
            .into_iter()
            .filter(|binding| binding.expires_at.is_some())
            .collect();
        let mut current = bindings.iter().filter(|binding| binding.is_current());
        let (Some(binding), None) = (current.next(), current.next()) else {
            return Ok(false);
        };
        if bindings.len() > 2
            || bindings
                .iter()
                .filter(|other| !std::ptr::eq(*other, binding))
                .any(|predecessor| !predecessor.drains_into(binding))
        {
            return Ok(false);
        }
        if binding.owner_kind == MAINTENANCE {
            return Ok(binding.login_capable == Some(true));
        }
        let client = self.pool.get().await.map_err(hub_failure)?;
        let session = status(
            &client,
            "SELECT status::text FROM sessions WHERE id = $1 AND machine_id = $2",
            binding.session_id,
            self.machine_id,
        )
        .await?;
        match session {
            None => return Ok(false),
            Some(Some(status)) if status == "expired" || status == "deleted" => return Ok(false),
            Some(_) => {}
        }
        match binding.owner_kind.as_str() {
            "tool_chat" => return Ok(true),
            "agent_run" => {}
            _ => return Ok(false),
        }
        let run = status(
            &client,
            "SELECT status::text FROM agent_runs WHERE id = $1 AND machine_id = $2",
            binding.agent_run_id,
            self.machine_id,
        )
        .await?;
        Ok(
            matches!(run, Some(Some(status)) if ACTIVE_AGENT_RUN_STATUSES.contains(&status.as_str())),
        )
    }
}

/// The arguments `_rotate_if_generation`'s `try` reads.
struct Minting<'a> {
    managed_execution_id: Uuid,
    predecessor_generation: i32,
    issued_at: SystemTime,
    expires_at: SystemTime,
    password: &'a str,
    bootstrap_path: &'a Path,
    confirm: Option<&'a BindingState>,
    context: &'a RotationContext<'a>,
}

/// The owner's `status` row: `None` when no row, else its (nullable) status.
async fn status(
    client: &Client,
    sql: &str,
    id: Option<Uuid>,
    machine_id: Uuid,
) -> Result<Option<Option<String>>, RotationError> {
    let row = client
        .query_opt(sql, &[&id, &machine_id])
        .await
        .map_err(hub_failure)?;
    row.map(|row| row.try_get(0).map_err(hub_failure))
        .transpose()
}

/// The launch grant rewriter Python binds (runner_init/servers.py:631-652): a lease without a
/// signing context refuses, else `rewrite_managed_grant_file` at the bootstrap's `grant.json`.
/// The native directory sync after its rename follows (R4 item 4): its failure is logged and the
/// rewrite counts as done.
pub(super) async fn rewrite_launch_grant(
    credential: &ManagedCredential,
    scoped_dsn: &str,
    context: &RotationContext<'_>,
) -> Result<(), ()> {
    let Some(signing) = context
        .signing
        .filter(|signing| !signing.signing_secret.is_empty())
    else {
        return Err(());
    };
    let directory = credential.bootstrap_path.parent().ok_or(())?;
    context
        .probe
        .reached(RotationPoint::Rewrite)
        .await
        .map_err(drop)?;
    rewrite_managed_grant_file(
        &directory.join(GRANT_FILE),
        &GrantRewrite {
            managed_execution_id: credential.managed_execution_id,
            scoped_dsn,
            role_name: &credential.role_name,
            credential_generation: credential.credential_generation,
            issued_at: credential.issued_at,
            expires_at: credential.expires_at,
            deployment_token: signing.deployment_token,
            fencing_epoch: signing.fencing_epoch,
            signing_secret: signing.signing_secret,
        },
        signing.signing_key,
        SystemTime::now(),
    )
    .map_err(drop)?;
    let synced = match context
        .probe
        .reached(RotationPoint::GrantDirectorySync)
        .await
    {
        Ok(()) => File::open(directory).and_then(|directory| directory.sync_all()),
        Err(error) => Err(error),
    };
    if let Err(error) = synced {
        tracing::warn!(
            target: "gobby.runtime",
            "managed launch grant directory sync failed after the rename: {}",
            error.kind()
        );
    }
    Ok(())
}

/// The bootstrap opened as Python opens it (:509-518): `O_RDONLY | O_NOFOLLOW | O_NONBLOCK`, so a
/// symlink refuses and a FIFO does not block, then `fstat` before any read: a regular file owned
/// by the real uid (`os.getuid()`, R28) with mode exactly 0600.
#[cfg(unix)]
fn read_private_bootstrap(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;

    use rustix::fs::{Mode, OFlags};

    let descriptor = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut file = File::from(descriptor);
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file()
        || metadata.mode() & 0o7777 != 0o600
        || metadata.uid() != rustix::process::getuid().as_raw()
    {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Python's `os.O_NOFOLLOW` does not exist off unix, so reuse raises before the open (R28).
#[cfg(not(unix))]
fn read_private_bootstrap(_path: &Path) -> io::Result<Vec<u8>> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}
