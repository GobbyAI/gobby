//! The runtime-grant adapter: admission on a grant route that a family binds through
//! `RouteFamily::grant_requirements`, in the order of Python's `AuthService.authenticate`
//! grant branch (auth_service.py:362-411).
//!
//! After the class B decision and the session-selector refusal, a bound route reads the
//! bearer as `_accepted_bearer` does (break-glass and a verified front-door identity are the
//! operator, a `Bearer` must be a live agent token, then the class A cookie), then requires
//! the `X-Gobby-Runtime-Grant` header and a grant service, presents the grant with no
//! requirement, holds its principal to the bearer and the identity headers, and presents it
//! again against the row's requirement. Every refusal is a 401 except stale_epoch (409). An
//! authority the adapter cannot read (the signing key file, agent liveness, session-selector
//! resolution for an agent bearer, the revocation lookup) answers 503
//! `runtime_grant_authority_unavailable`.
//!
//! The grant table binds a row only for the family that declares it, and only when that
//! family's most specific prefix owns the row, so the routing table attaches admission to a
//! bound row only while its own family is Native or Compare. A grant route no family binds
//! keeps the legacy refusal and is proxied.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;
use std::io::ErrorKind;
use std::sync::{Arc, OnceLock};

use axum::http::{HeaderMap, Method, StatusCode};
use gobby_core::admission::grant::{
    GrantBearer, GrantRequirement, RUNTIME_GRANT_AUTHORITY_UNAVAILABLE, RequiredCapability,
    RuntimeGrantCaller, capability_matches, row_matches,
};
use gobby_core::admission::{Admission, AgentClaims, Caller, Refusal, is_py_space};
use gobby_core::capability_signing_key::{
    capability_signing_key_path, read_capability_signing_key,
};
use gobby_core::capability_token::{SESSION_TOKEN_KIND, classify_agent_token};
use gobby_core::grant::presentation::{
    PresentationContext, Rejection, decode_grant_header, verify_static,
};
use gobby_core::grant::{
    AGENT_RUN_HEADER, CALLER_PROJECT_HEADER, GRANT_HEADER, GrantBundle, GrantPrincipal,
    MACHINE_HEADER, MANAGED_EXECUTION_HEADER, PrincipalKind, SESSION_HEADER, TARGET_PROJECT_HEADER,
};
use gobby_core::route_family::{BoxFut, RouteFamily};

use super::super::FrontDoorState;
use super::super::auth::ResolvedKey;
use super::super::registry::{FAMILIES, surfaces};
use super::agent::{LookupError, agent_claims, identity_matches_checked};
use super::cookie::{bearer_token, class_a_candidate, latin1, verify_cookie};
use super::grant_route::GRANT_ROUTES;
use super::matrix::capability_allows;
use super::{AdmissionRequest, unix_now};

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
    fn context(&self) -> BoxFut<'_, Result<Option<GrantContext>, LookupError>>;

    /// Python's durable principal revocation callback (`_grant_principal_revoked`): whether
    /// the grant's credential generation is revoked. A grant with no generation, and a
    /// principal kind the callback does not cover, is not revoked. A pool that cannot be
    /// acquired and a failed query are both errors, never "not revoked".
    fn principal_revoked<'a>(
        &'a self,
        grant: &'a GrantBundle,
    ) -> BoxFut<'a, Result<bool, LookupError>>;
}

/// A production authority installed for one route family.
pub struct FamilyGrantService {
    pub family: &'static str,
    pub service: Arc<dyn GrantService>,
}

/// One row the table binds, with the family that declared it.
#[derive(Clone, Copy, Debug)]
struct BoundRow {
    family: &'static str,
    requirement: &'static GrantRequirement,
}

/// The grant rows families bind. The front door reads it from the family context when one is
/// present there, and otherwise builds it once from the registry.
#[derive(Debug, Default)]
pub struct GrantTable {
    rows: Vec<BoundRow>,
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
    /// The table `families` declare, refused when a row names no grant route, is declared
    /// twice, lies outside its family's prefixes, lies under another family's prefix that is
    /// at least as specific, or is covered by a claim row of any family or of `surfaces`.
    pub fn build(
        families: &[&'static dyn RouteFamily<FrontDoorState>],
        surfaces: &[&'static dyn RouteFamily<FrontDoorState>],
    ) -> Result<Self, GrantTableError> {
        // Each declaration keeps its family's slot in `families`: the slot, never the trait
        // object's address, tells the declaring family from every other, because distinct
        // stateless families can share one data address.
        let declared: Vec<_> = families
            .iter()
            .enumerate()
            .flat_map(|(slot, &family)| {
                family
                    .grant_requirements()
                    .iter()
                    .map(move |requirement| (slot, family, requirement))
            })
            .collect();
        // Every declaration names a grant route, and none names one twice, before any
        // declaration is placed under a prefix.
        let mut seen = BTreeSet::new();
        for &(_, family, requirement) in &declared {
            let family = family.name();
            let row = format!("{} {}", requirement.method, requirement.path);
            let known = GRANT_ROUTES.iter().any(|route| {
                route.route == requirement.path
                    && route
                        .method
                        .eq_ignore_ascii_case(requirement.method.as_str())
            });
            if !known {
                return Err(GrantTableError::UnknownRoute { family, row });
            }
            if !seen.insert(row.clone()) {
                return Err(GrantTableError::Duplicate { family, row });
            }
        }
        let mut rows = Vec::new();
        for (slot, family, requirement) in declared {
            let name = family.name();
            let row = format!("{} {}", requirement.method, requirement.path);
            let Some(own) = covering_prefix(family, requirement.path) else {
                return Err(GrantTableError::OutsidePrefix { family: name, row });
            };
            let others = families
                .iter()
                .enumerate()
                .filter(|&(other_slot, _)| other_slot != slot)
                .map(|(_, other)| other)
                .chain(surfaces);
            for &other in others {
                if covering_prefix(other, requirement.path).is_some_and(|len| len >= own) {
                    return Err(GrantTableError::ForeignPrefix {
                        family: name,
                        row,
                        other: other.name(),
                    });
                }
            }
            for &claimant in families.iter().chain(surfaces) {
                // A row's path always has its declaring family's route table entry, and
                // dispatch never lets a claim that yields to the route table answer such a
                // path, so only a claim that does not yield can shadow the row.
                if !claimant.claims_yield_to_route_table()
                    && claims_path(claimant, &requirement.method, requirement.path)
                {
                    return Err(GrantTableError::SurfaceOverlap {
                        family: name,
                        row,
                        claimant: claimant.name(),
                    });
                }
            }
            rows.push(BoundRow {
                family: name,
                requirement,
            });
        }
        Ok(Self { rows })
    }

    /// The registry's table, built once. A refused build fails closed: it binds no row and
    /// logs the refusal, so every grant route keeps the legacy refusal.
    pub fn production() -> &'static Self {
        static TABLE: OnceLock<GrantTable> = OnceLock::new();
        TABLE.get_or_init(|| {
            Self::build(FAMILIES, &surfaces()).unwrap_or_else(|error| {
                tracing::error!(%error, "runtime-grant table refused; no grant route is bound");
                Self::default()
            })
        })
    }

    /// Whether the table binds no row.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The family and requirement of the bound row `method` and the decoded `path` name.
    pub fn bound(
        &self,
        method: &Method,
        path: &str,
    ) -> Option<(&'static str, &'static GrantRequirement)> {
        self.rows
            .iter()
            .find(|row| row_matches(row.requirement, method, path))
            .map(|row| (row.family, row.requirement))
    }
}

/// The length of `family`'s longest prefix covering `path` on a segment boundary.
fn covering_prefix(family: &dyn RouteFamily<FrontDoorState>, path: &str) -> Option<usize> {
    family
        .prefixes()
        .iter()
        .filter(|prefix| {
            path.strip_prefix(**prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
        .map(|prefix| prefix.len())
        .max()
}

/// Whether one of `family`'s claim rows answers `method` on `path`. A row that names no path
/// takes every upgrade, which a grant route never is, so only a row naming a path is read for
/// upgrades.
fn claims_path(family: &dyn RouteFamily<FrontDoorState>, method: &Method, path: &str) -> bool {
    family.route_claims().iter().any(|claim| {
        claim.matches(method, path, false)
            || (claim.path.names_path() && claim.matches(method, path, true))
    })
}

/// The requirement of the bound row this request names, from the context's table when one is
/// installed there and the registry's otherwise.
pub(super) fn bound_row(
    state: &FrontDoorState,
    method: &Method,
    path: &str,
) -> Option<(&'static str, &'static GrantRequirement)> {
    match state.context.extension::<GrantTable>() {
        Some(table) => table.bound(method, path),
        None => GrantTable::production().bound(method, path),
    }
}

/// The admission of a request on the bound row `row`, after the class B decision and the
/// session-selector refusal.
pub(super) async fn admit(
    state: &FrontDoorState,
    request: &AdmissionRequest<'_>,
    key: Option<&ResolvedKey>,
    break_glass: bool,
    bound: (&str, &GrantRequirement),
) -> Admission {
    match admitted(state, request, key, break_glass, bound).await {
        Ok(caller) => Admission::Admitted(Caller::RuntimeGrant(Box::new(caller))),
        Err(refusal) => Admission::Rejected(refusal),
    }
}

async fn admitted(
    state: &FrontDoorState,
    request: &AdmissionRequest<'_>,
    key: Option<&ResolvedKey>,
    break_glass: bool,
    bound: (&str, &GrantRequirement),
) -> Result<RuntimeGrantCaller, Refusal> {
    let (family, row) = bound;
    let bearer = accepted_bearer(state, request, key, break_glass)
        .await?
        .ok_or_else(|| refused("missing_auth"))?;
    let raw = request
        .headers
        .get(GRANT_HEADER)
        .map(latin1)
        .filter(|raw| !raw.trim_matches(is_py_space).is_empty())
        .ok_or_else(|| refused("missing_grant"))?;
    let scoped = state
        .context
        .extension::<FamilyGrantService>()
        .filter(|binding| binding.family == family);
    let fallback = state.context.extension::<Arc<dyn GrantService>>();
    let service = scoped
        .as_ref()
        .map(|binding| binding.service.as_ref())
        .or_else(|| fallback.as_deref().map(Arc::as_ref))
        .ok_or_else(|| refused("missing_grant"))?;
    let context = service
        .context()
        .await
        .map_err(|_| authority_unavailable())?
        .ok_or_else(|| refused("missing_grant"))?;
    let grant = decode_grant_header(&raw).map_err(|_| invalid_grant())?;
    let now = unix_now();
    present(service, &context, &grant, now, None).await?;
    let claims = match &bearer {
        GrantBearer::Agent(claims) => Some(claims),
        GrantBearer::Operator { .. } | GrantBearer::BreakGlass => None,
    };
    let local_machine_id = match key {
        Some(ResolvedKey(identity)) => Some(identity.machine_id.as_str()),
        None => context.local_machine_id.as_deref(),
    };
    if !bearer_matches_grant(&grant.principal, claims, local_machine_id)
        || !identity_headers_match(request.headers, &grant.principal)
    {
        return Err(refused("forged_identity"));
    }
    present(service, &context, &grant, now, Some(&row.required)).await?;
    Ok(RuntimeGrantCaller {
        principal: grant.principal.clone(),
        grant,
        bearer,
    })
}

/// Python's `_accepted_bearer`: the operator for break-glass or a verified front-door
/// identity, a live agent token for a `Bearer`, the operator for a valid class A cookie, and
/// `None` (refused `missing_auth`) for anything else. An authority that cannot be read is the
/// refusal.
async fn accepted_bearer(
    state: &FrontDoorState,
    request: &AdmissionRequest<'_>,
    key: Option<&ResolvedKey>,
    break_glass: bool,
) -> Result<Option<GrantBearer>, Refusal> {
    if let Some(ResolvedKey(identity)) = key {
        return Ok(Some(GrantBearer::Operator {
            user_id: Some(identity.user_id.clone()),
            machine_id: Some(identity.machine_id.clone()),
            key_id: Some(identity.key_id.clone()),
        }));
    }
    if break_glass {
        return Ok(Some(GrantBearer::BreakGlass));
    }
    // `authorization.split(maxsplit=1)`: only a scheme with a credential after it is read as
    // a bearer; the scheme alone falls through to the cookie.
    if let Some(Some(token)) = bearer_token(request.headers) {
        return Ok(agent_bearer(state, request, &token)
            .await?
            .map(GrantBearer::Agent));
    }
    let Some(token) = class_a_candidate(request.headers) else {
        return Ok(None);
    };
    match verify_cookie(state.session_cookies.as_deref(), &token).await {
        Admission::Admitted(Caller::Browser { user_id }) => Ok(Some(GrantBearer::Operator {
            user_id: Some(user_id),
            machine_id: None,
            key_id: None,
        })),
        // A cookie lookup that cannot be made keeps its own answer, as the legacy grant
        // refusal keeps it.
        Admission::Rejected(refusal) if refusal.status == StatusCode::SERVICE_UNAVAILABLE => {
            Err(refusal)
        }
        _ => Ok(None),
    }
}

/// Python's `_verified_agent_claims_for_token`: the claims of a verified token on a matrix
/// route whose capability is live and whose identity headers match, or `None`. A signing key
/// file that exists but cannot be read, a liveness lookup and a session-selector lookup that
/// fail are the typed 503; a missing key file leaves the token unverifiable.
async fn agent_bearer(
    state: &FrontDoorState,
    request: &AdmissionRequest<'_>,
    token: &str,
) -> Result<Option<AgentClaims>, Refusal> {
    let (Some(authority), Some(home)) = (
        state.agent_authority.as_deref(),
        state.credential_home.as_deref(),
    ) else {
        return Ok(None);
    };
    let key = match read_capability_signing_key(home) {
        Ok(key) => Some(key),
        Err(_) => match std::fs::symlink_metadata(capability_signing_key_path(home)) {
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            _ => return Err(authority_unavailable()),
        },
    };
    let Ok(verified) = classify_agent_token(token, key.as_ref(), unix_now()) else {
        return Ok(None);
    };
    let Some(entry) = capability_allows(request.method, request.path) else {
        return Ok(None);
    };
    let claims = agent_claims(verified);
    if !authority
        .liveness(&claims)
        .await
        .map_err(|_| authority_unavailable())?
    {
        return Ok(None);
    }
    let matches =
        identity_matches_checked(authority, &claims, request.headers, entry.bind_identity)
            .await
            .map_err(|_| authority_unavailable())?;
    Ok(matches.then_some(claims))
}

/// Python's `GrantService.present`: the static checks, the revocation lookup, then the
/// requirement when there is one.
async fn present(
    service: &dyn GrantService,
    context: &GrantContext,
    grant: &GrantBundle,
    now: i64,
    required: Option<&RequiredCapability>,
) -> Result<(), Refusal> {
    let presentation = PresentationContext {
        token: &context.deployment_token,
        fencing_epoch: context.fencing_epoch,
        signing_secret: context.signing_secret.as_bytes(),
    };
    verify_static(grant, &presentation, now).map_err(rejected)?;
    if service
        .principal_revoked(grant)
        .await
        .map_err(|_| authority_unavailable())?
    {
        return Err(rejected(Rejection::Revoked));
    }
    if required.is_some_and(|required| !capability_matches(grant, required)) {
        return Err(rejected(Rejection::WrongCapability));
    }
    Ok(())
}

/// Python's `bearer_matches_grant` (grant_auth.py:228-269).
pub fn bearer_matches_grant(
    principal: &GrantPrincipal,
    claims: Option<&AgentClaims>,
    local_machine_id: Option<&str>,
) -> bool {
    let Some(claims) = claims else {
        // The machine key presents only session-less interactive grants.
        return principal.kind == PrincipalKind::Interactive
            && principal.session_id.is_none()
            && local_machine_id.is_none_or(|machine| principal.machine_id == machine);
    };
    if principal.project_id != claims.project_id || principal.machine_id != claims.machine_id {
        return false;
    }
    if principal
        .session_id
        .as_deref()
        .is_some_and(|session| session != claims.session_id)
    {
        return false;
    }
    // `claims.agent_run_id or claims.managed_execution_id`.
    let owner = claims
        .agent_run_id
        .as_deref()
        .filter(|owner| !owner.is_empty())
        .or(claims.managed_execution_id.as_deref());
    if principal
        .execution_id
        .as_deref()
        .is_some_and(|execution| Some(execution) != owner)
    {
        return false;
    }
    if claims.agent_run_id.is_some() {
        return principal.kind == PrincipalKind::AgentRun;
    }
    if claims.managed_execution_id.is_some() {
        // tool_chat and maintenance share the owner claim; the token's kind says which, and
        // an absent kind means tool_chat.
        return match claims.kind.as_str() {
            "" | "tool_chat" => principal.kind == PrincipalKind::ToolChat,
            "maintenance" => principal.kind == PrincipalKind::Maintenance,
            _ => false,
        };
    }
    // An unspawned session's own credential admits only its own session's interactive grant.
    claims.kind == SESSION_TOKEN_KIND
        && principal.kind == PrincipalKind::Interactive
        && principal.session_id.as_deref() == Some(claims.session_id.as_str())
}

/// Python's `identity_headers_match` (grant_auth.py:272-292): each identity header present
/// and non-blank must name the principal's value.
pub fn identity_headers_match(headers: &HeaderMap, principal: &GrantPrincipal) -> bool {
    let header = |name: &str| {
        headers
            .get(name)
            .map(latin1)
            .map(|value| value.trim_matches(is_py_space).to_owned())
            .filter(|value| !value.is_empty())
    };
    let differs = |name: &str, expected: Option<&str>| {
        header(name).is_some_and(|value| Some(value.as_str()) != expected)
    };
    let project = Some(principal.project_id.as_str());
    let execution = principal.execution_id.as_deref();
    !(differs(CALLER_PROJECT_HEADER, project)
        || differs(TARGET_PROJECT_HEADER, project)
        || differs(SESSION_HEADER, principal.session_id.as_deref())
        || differs(MACHINE_HEADER, Some(principal.machine_id.as_str()))
        || differs(AGENT_RUN_HEADER, execution)
        || differs(MANAGED_EXECUTION_HEADER, execution))
}

fn refused(code: &'static str) -> Refusal {
    Refusal::new(StatusCode::UNAUTHORIZED, Some(code))
}

/// Python's answer to a grant header that does not decode.
fn invalid_grant() -> Refusal {
    Refusal {
        status: StatusCode::UNAUTHORIZED,
        code: Some("invalid_signature"),
        message: Cow::Borrowed("invalid grant"),
    }
}

/// Python's `present_or_reject` refusal: 409 for a stale epoch and 401 otherwise, with the
/// rejection's own message.
fn rejected(rejection: Rejection) -> Refusal {
    let status = if rejection == Rejection::StaleEpoch {
        StatusCode::CONFLICT
    } else {
        StatusCode::UNAUTHORIZED
    };
    Refusal {
        status,
        code: Some(rejection.code()),
        message: Cow::Borrowed(rejection.message()),
    }
}

fn authority_unavailable() -> Refusal {
    Refusal::new(
        StatusCode::SERVICE_UNAVAILABLE,
        Some(RUNTIME_GRANT_AUTHORITY_UNAVAILABLE),
    )
}
