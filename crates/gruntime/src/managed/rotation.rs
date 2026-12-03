//! Managed credential rotation: Python's `ManagedCredentialManager.rotate`,
//! `_rotate_if_generation`, `reuse_current_during_drain` and `_rotation_owner_is_live`
//! (src/gobby/storage/managed_credentials.py:433-555, :612-759), the launch-grant rewriter binding
//! (runner_init/servers.py:631-652) and one attempt of the retry caller
//! (`_issue_managed_with_retry`'s `attempt`, runner_init/servers.py:447-464).
//!
//! STUB (plan commit 10): every entry point answers an inert value so the reds in
//! `tests/managed_rotation.rs` fail by assertion. Commit 11 fills it.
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
//! The fault seam: [`RotationProbe`] is awaited at each named [`RotationPoint`]. Production
//! passes [`NoProbe`], which always answers `Ok`. A probe error at a point is that step's own
//! failure; a probe may also change state (the tests' between-reads rows). No file state reaches
//! these points faithfully: `_ensure_private_directory` re-chmods the execution directory to
//! 0700, and `revoke` writes in the same directory, so a read-only directory would break the
//! compensation path itself. Python's own tests inject at the same call granularity
//! (tests/storage/test_managed_credentials.py:500-599).

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::time::SystemTime;

use uuid::Uuid;

use super::credential::{CredentialError, ManagedCredential, ManagedCredentials, OwnerKind};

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
    /// A refusal of `issue` inside the retry attempt.
    #[error(transparent)]
    Credential(#[from] CredentialError),
}

impl RotationError {
    /// `_transient_rotation_failure` (runner_init/servers.py:425-429) for the errors this module
    /// raises: only the lost race is retried.
    pub fn is_transient(&self) -> bool {
        // STUB: commit 11 answers Python's predicate.
        true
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

impl ManagedCredentials {
    /// `rotate` (:433-454): the expiry check and the heartbeat, the live generation (none
    /// refuses as `Authorization`), then `_rotate_if_generation`, whose `None` is `LostRace`.
    pub async fn rotate(
        &self,
        managed_execution_id: Uuid,
        expires_at: SystemTime,
        context: &RotationContext<'_>,
    ) -> Result<ManagedCredential, RotationError> {
        let _ = (managed_execution_id, expires_at, context);
        Err(RotationError::LostRace)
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
        let _ = (
            managed_execution_id,
            predecessor_generation,
            issued_at,
            expires_at,
            context,
        );
        Ok(None)
    }

    /// `reuse_current_during_drain` (:456-555).
    pub async fn reuse_current_during_drain(
        &self,
        request: &ReuseRequest,
        probe: &dyn RotationProbe,
    ) -> Result<Option<ManagedCredential>, RotationError> {
        let _ = (request, probe);
        Ok(None)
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
        let _ = (request, expires_at, context);
        Err(RotationError::LostRace)
    }
}
