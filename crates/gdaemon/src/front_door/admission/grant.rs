//! The runtime-grant adapter: admission on a grant route that a family binds through
//! `RouteFamily::grant_requirements`.
//!
//! Stub surface: the table binds no row and refuses no declaration, so no request reaches a
//! grant decision and every grant route keeps the legacy refusal.

use std::fmt;

use axum::http::{HeaderMap, Method};
use gobby_core::admission::AgentClaims;
use gobby_core::admission::grant::GrantRequirement;
use gobby_core::grant::{GrantBundle, GrantPrincipal};
use gobby_core::route_family::{BoxFut, RouteFamily};

use super::super::FrontDoorState;
use super::agent::LookupError;

/// The deployment's live signing context, as Python's grant service holds it, with the
/// machine id it was bound with. It has no `Debug`: the signing secret is sensitive.
pub struct GrantContext {
    /// The deployment token a grant must name.
    pub deployment_token: String,
    /// The fencing epoch a grant must name.
    pub fencing_epoch: i64,
    /// The grant-signing secret.
    pub signing_secret: String,
    /// This machine's id: the machine an operator grant must name when no front-door identity
    /// names one. `None` skips that check, as Python skips it.
    pub local_machine_id: Option<String>,
}

/// The grant service a bound route presents grants to. The front door reads it from the
/// family context as an `Arc<dyn GrantService>`; without one, or without a context, a bound
/// route answers 401 `missing_grant`, as Python answers with no grant service.
pub trait GrantService: Send + Sync {
    /// The live signing context, or `None` when there is none.
    fn context(&self) -> Option<GrantContext>;

    /// Python's durable principal revocation callback (`_grant_principal_revoked`): whether
    /// the grant's credential generation is revoked. A grant with no generation, and a
    /// principal kind the callback does not cover, is not revoked. A pool that cannot be
    /// acquired and a failed query are both errors, never "not revoked".
    fn principal_revoked<'a>(
        &'a self,
        grant: &'a GrantBundle,
    ) -> BoxFut<'a, Result<bool, LookupError>>;
}

/// The grant rows families bind. The front door reads it from the family context when one is
/// present there, and otherwise builds it once from the registry.
#[derive(Debug, Default)]
pub struct GrantTable {
    _rows: (),
}

/// Why a grant table was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantTableError {
    /// The row's method and path name no runtime-grant route.
    UnknownRoute { family: &'static str, row: String },
    /// Two declarations name the same row.
    Duplicate { family: &'static str, row: String },
    /// The row lies under none of its family's prefixes.
    OutsidePrefix { family: &'static str, row: String },
    /// Another family's prefix covering the row is at least as specific as its own.
    ForeignPrefix {
        family: &'static str,
        row: String,
        other: &'static str,
    },
    /// A claim row answers the row's requests before the routing table does.
    SurfaceOverlap {
        family: &'static str,
        row: String,
        claimant: &'static str,
    },
}

impl fmt::Display for GrantTableError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownRoute { family, row } => {
                write!(formatter, "{family} binds {row}, which is no grant route")
            }
            Self::Duplicate { family, row } => {
                write!(formatter, "{family} binds {row}, which is already bound")
            }
            Self::OutsidePrefix { family, row } => {
                write!(formatter, "{family} binds {row} outside its prefixes")
            }
            Self::ForeignPrefix { family, row, other } => {
                write!(
                    formatter,
                    "{family} binds {row}, which {other}'s prefix owns"
                )
            }
            Self::SurfaceOverlap {
                family,
                row,
                claimant,
            } => write!(formatter, "{family} binds {row}, which {claimant} claims"),
        }
    }
}

impl std::error::Error for GrantTableError {}

impl GrantTable {
    /// Stub: binds no row and refuses nothing.
    pub fn build(
        _families: &[&'static dyn RouteFamily<FrontDoorState>],
        _surfaces: &[&'static dyn RouteFamily<FrontDoorState>],
    ) -> Result<Self, GrantTableError> {
        Ok(Self::default())
    }

    /// Stub: the empty table.
    pub fn production() -> &'static Self {
        static TABLE: GrantTable = GrantTable { _rows: () };
        &TABLE
    }

    /// Whether the table binds no row.
    pub fn is_empty(&self) -> bool {
        true
    }

    /// Stub: no row is bound.
    pub fn bound(
        &self,
        _method: &Method,
        _path: &str,
    ) -> Option<(&'static str, &'static GrantRequirement)> {
        None
    }
}

/// Stub: no bearer matches a grant.
pub fn bearer_matches_grant(
    _principal: &GrantPrincipal,
    _claims: Option<&AgentClaims>,
    _local_machine_id: Option<&str>,
) -> bool {
    false
}

/// Stub: no identity header set matches a principal.
pub fn identity_headers_match(_headers: &HeaderMap, _principal: &GrantPrincipal) -> bool {
    false
}
