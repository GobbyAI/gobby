//! The file browser's reads of this machine's checkouts: `GET /api/files/tree`, `read` and `image`.

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Request, Response, StatusCode};
use gobby_core::admission::{
    Admission, BROWSER_PROJECT_MISMATCH, Caller, Refusal, of, query_pairs,
};
use gobby_core::domain_error::DomainErrorClass;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::project::PERSONAL_PROJECT_ID;
use gobby_core::route_family::{PathMatch, RouteClaim};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::attachments::database;
use crate::errors::{no_checkout, refused};
use crate::services::ProjectServices;
use crate::user_document::{Refused, admitted, claim, reply};

/// The directory listing route.
pub const TREE_PATH: &str = "/api/files/tree";
/// The text route.
pub const READ_PATH: &str = "/api/files/read";
/// The image route.
pub const IMAGE_PATH: &str = "/api/files/image";

/// Reports the checkout's Git status.
pub const STATUS_PATH: &str = "/api/files/git-status";
/// Reports a literal path's diff against HEAD.
pub const DIFF_PATH: &str = "/api/files/git-diff";

/// The checkout GET rows, answered after the refusal gate and the credential check.
pub const CLAIMS: &[RouteClaim] = &[
    claim(Method::GET, PathMatch::Exact(TREE_PATH)),
    claim(Method::GET, PathMatch::Exact(READ_PATH)),
    claim(Method::GET, PathMatch::Exact(IMAGE_PATH)),
    claim(Method::GET, PathMatch::Exact(STATUS_PATH)),
    claim(Method::GET, PathMatch::Exact(DIFF_PATH)),
];

const DEFAULT_MAX_SIZE: u64 = 1_048_576;
const MAX_READ_SIZE: u64 = 16 * DEFAULT_MAX_SIZE;
/// Pydantic reads no longer number. A `-` counts.
const MAX_INT_LENGTH: usize = 4300;

/// The projects that own no checkout: orphaned, migrated, global and personal.
pub(crate) const CHECKOUT_FREE: [&str; 4] = [
    "00000000-0000-0000-0000-000000000000",
    "00000000-0000-0000-0000-000000000001",
    "00000000-0000-0000-0000-000000000002",
    PERSONAL_PROJECT_ID,
];

/// What a request asks of a checkout.
#[derive(Debug, PartialEq, Eq)]
enum Wanted {
    Tree,
    Text { max_size: u64 },
    Image,
    GitStatus,
    GitDiff,
}

#[derive(Debug, PartialEq, Eq)]
struct Query {
    project: String,
    path: String,
    wanted: Wanted,
}

/// Answers the claimed request. The caller's project, the query and the checkout are checked in
/// this order before any file is looked at.
pub async fn serve(services: Option<&ProjectServices>, request: Request<Body>) -> Response<Body> {
    let (parts, _) = request.into_parts();
    let answer = async {
        let services = admitted(services, &parts).map_err(|refusal| refusal.into_response())?;
        let pairs = query_pairs(parts.uri.query().unwrap_or_default());
        confine(&parts, &pairs).map_err(Refusal::into_response)?;
        let query = Query::read(parts.uri.path(), &pairs).map_err(|errors| {
            reply(
                StatusCode::UNPROCESSABLE_ENTITY,
                &json!({ "detail": errors }),
            )
        })?;
        let root = checkout_root(services, &query.project)
            .await
            .map_err(|response| *response)?;
        files::answer(root, query, &parts.headers)
            .await
            .map_err(Refused::into_response)
    };
    answer.await.unwrap_or_else(|refusal| refusal)
}

/// A file read on an explicitly enabled node. Parsing has no checkout effects.
#[cfg(unix)]
pub struct NodeRead {
    parts: Parts,
    body: axum::body::Bytes,
    query: Query,
}

#[cfg(unix)]
impl NodeRead {
    pub async fn parse(request: Request<Body>) -> Result<Self, Box<Response<Body>>> {
        let (parts, body) = request.into_parts();
        let pairs = query_pairs(parts.uri.query().unwrap_or_default());
        let query = Query::read(parts.uri.path(), &pairs).map_err(|errors| {
            Box::new(reply(
                StatusCode::UNPROCESSABLE_ENTITY,
                &json!({ "detail": errors }),
            ))
        })?;
        let body = axum::body::to_bytes(body, crate::admission_endpoint::BODY_LIMIT)
            .await
            .map_err(|_| {
                Box::new(reply(
                    StatusCode::BAD_REQUEST,
                    &json!({"detail": "Invalid read request body"}),
                ))
            })?;
        Ok(Self { parts, body, query })
    }

    pub fn project(&self) -> &str {
        &self.query.project
    }

    pub fn inbound(&self) -> crate::node_admission::NodeInbound<'_> {
        crate::node_admission::NodeInbound {
            headers: &self.parts.headers,
            query: self.parts.uri.query(),
            body: &self.body,
        }
    }

    /// Serve using the root identity already checked against node admission.
    pub async fn serve(
        self,
        root: std::path::PathBuf,
        held: std::os::fd::OwnedFd,
    ) -> Response<Body> {
        files::read(root, Some(held), self.query, &self.parts.headers)
            .await
            .unwrap_or_else(Refused::into_response)
    }
}

/// A missing or stale binding exposes no checkout metadata to the caller.
#[cfg(unix)]
pub fn node_checkout_missing() -> Response<Body> {
    no_checkout(
        "CheckoutNotFoundError",
        "no registered checkout on this node".into(),
    )
}

/// Refuses a confined caller any project but its own, as the front door does.
fn confine(parts: &Parts, pairs: &[(String, String)]) -> Result<(), Refusal> {
    if let Admission::Admitted(Caller::BrowserConfined(confinement)) = of(parts)
        && pairs
            .iter()
            .any(|(name, value)| name == "project_id" && *value != confinement.project_id)
    {
        return Err(Refusal {
            status: StatusCode::FORBIDDEN,
            code: None,
            message: BROWSER_PROJECT_MISMATCH.into(),
        });
    }
    Ok(())
}

impl Query {
    /// The query as FastAPI reads it, or its list of errors. A repeated name takes its last value.
    fn read(route: &str, pairs: &[(String, String)]) -> Result<Self, Vec<Value>> {
        let value = |wanted: &str| {
            pairs
                .iter()
                .rfind(|(name, _)| name == wanted)
                .map(|(_, value)| value.clone())
        };
        let mut errors = Vec::new();
        let mut required = |name: &str, found: Option<String>| {
            found.unwrap_or_else(|| {
                errors.push(json!({
                    "type": "missing", "loc": ["query", name], "msg": "Field required", "input": null,
                }));
                String::new()
            })
        };
        let project = required("project_id", value("project_id"));
        let path = match route {
            TREE_PATH => value("path").unwrap_or_default(),
            STATUS_PATH => String::new(),
            _ => required("path", value("path")),
        };
        let wanted = match route {
            TREE_PATH => Wanted::Tree,
            IMAGE_PATH => Wanted::Image,
            STATUS_PATH => Wanted::GitStatus,
            DIFF_PATH => Wanted::GitDiff,
            _ => {
                let max_size = value("max_size").map_or(Ok(DEFAULT_MAX_SIZE), |text| {
                    max_size(&text).map_err(|error| errors.push(error))
                });
                Wanted::Text {
                    max_size: max_size.unwrap_or_default(),
                }
            }
        };
        if errors.is_empty() {
            Ok(Self {
                project,
                path,
                wanted,
            })
        } else {
            Err(errors)
        }
    }
}

fn max_size(text: &str) -> Result<u64, Value> {
    let error = |kind: &str, message: &str| json!({"type": kind, "loc": ["query", "max_size"], "msg": message, "input": text});
    let bound = |kind: &str, message: String, name: &str, limit: u64| {
        let mut error = error(kind, &message);
        error["ctx"] = json!({ name: limit });
        error
    };
    let unparsed = || {
        error(
            "int_parsing",
            "Input should be a valid integer, unable to parse string as an integer",
        )
    };
    let number = integer(text).ok_or_else(unparsed)?;
    if number.len() > MAX_INT_LENGTH {
        // Pydantic names the size only when it dropped nothing in front of or between the digits.
        return Err(if text.starts_with(&number) {
            error(
                "int_parsing_size",
                "Unable to parse input string as an integer, exceeded maximum size",
            )
        } else {
            unparsed()
        });
    }
    if number.starts_with('-') && number != "-0" {
        let message = "Input should be greater than or equal to 0".to_owned();
        return Err(bound("greater_than_equal", message, "ge", 0));
    }
    // A number too large for `u64` is past the limit too.
    match number.trim_start_matches('-').parse() {
        Ok(size) if size <= MAX_READ_SIZE => Ok(size),
        _ => {
            let message = format!("Input should be less than or equal to {MAX_READ_SIZE}");
            Err(bound("less_than_equal", message, "le", MAX_READ_SIZE))
        }
    }
}

/// `text` as pydantic reads an integer: an optional `-` and its digits, without leading zeros.
/// Zero decimals, single underscores between digits and surrounding space are dropped. So are the
/// zeros and underscores after a leading zero, which may then be followed by the sign.
fn integer(text: &str) -> Option<String> {
    let text = text.trim();
    let text = match text.strip_prefix('+') {
        Some(rest) if rest.starts_with(['+', '-']) => return None,
        Some(rest) => rest,
        None => text,
    };
    let text = match text.split_once('.') {
        Some((_, zeros)) if zeros.is_empty() || zeros.bytes().any(|byte| byte != b'0') => {
            return None;
        }
        Some((whole, _)) => whole,
        None => text,
    };
    let (sign, text) = match text.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", text),
    };
    let text = if text.starts_with('0') {
        match text.trim_start_matches(['0', '_']) {
            "" => &text[text.len() - 1..],
            rest => rest,
        }
    } else {
        text
    };
    if text.starts_with('_') || text.ends_with('_') || text.contains("__") {
        return None;
    }
    let number = format!("{sign}{}", text.replace('_', ""));
    let digits = number.strip_prefix('-').unwrap_or(&number);
    let is_number = !digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && (digits.len() == 1 || !digits.starts_with('0'));
    is_number.then_some(number)
}

/// The root this machine's checkout of `project` is registered at. A deleted project keeps its
/// checkout, as in Python. Each message repeats the caller's spelling of the id.
pub(crate) async fn checkout_root(
    services: &ProjectServices,
    project: &str,
) -> Result<String, Box<Response<Body>>> {
    let pool = services.serve_pool().ok_or_else(|| {
        refused(
            DomainErrorClass::Unavailable,
            "Session manager not available",
        )
        .into_response()
    })?;
    let machine = services.hub_machine_id();
    let machine_id = machine.and_then(|id| Uuid::parse_str(id).ok());
    let found = match Uuid::parse_str(project) {
        Ok(id) => registered(pool, id, machine_id, false)
            .await
            .map_err(|error| database(error).into_response())?,
        Err(_) => None,
    };
    let Some(root) = found else {
        let message = format!("Project not found: {project}");
        return Err(Box::new(
            refused(DomainErrorClass::Missing, message).into_response(),
        ));
    };
    let Some(machine) = machine.filter(|_| machine_id.is_some()) else {
        return Err(Box::new(
            Refused::Internal("this machine's id is unknown".into()).into_response(),
        ));
    };
    if CHECKOUT_FREE.contains(&project) {
        return Err(Box::new(no_checkout(
            "CheckoutSentinelRejectedError",
            format!("checkout-free sentinel project {project} cannot own a checkout"),
        )));
    }
    root.ok_or_else(|| {
        Box::new(no_checkout(
            "CheckoutNotFoundError",
            format!("no checkout for machine {machine} project {project}"),
        ))
    })
}

/// `None` when there is no such project, and `Some(None)` when it has no checkout on `machine`.
pub(crate) async fn registered(
    pool: &Pool,
    project: Uuid,
    machine: Option<Uuid>,
    live_only: bool,
) -> Result<Option<Option<String>>, TransactionError> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT c.root_path FROM projects p LEFT JOIN project_checkouts c \
             ON c.project_id = p.id AND c.machine_id = $2 \
             WHERE p.id = $1 AND (NOT $3 OR p.deleted_at IS NULL)",
            &[&project, &machine, &live_only],
        )
        .await?;
    Ok(row.map(|row| row.try_get(0)).transpose()?)
}

#[cfg(not(unix))]
mod files {
    use axum::http::HeaderMap;

    use super::*;

    pub(super) async fn answer(
        _root: String,
        _query: Query,
        _headers: &HeaderMap,
    ) -> Result<Response<Body>, Refused> {
        Err(Refused::detail(
            StatusCode::NOT_IMPLEMENTED,
            "checkout files are not supported on this platform",
        ))
    }
}

#[cfg(unix)]
#[path = "checkout_content.rs"]
mod files;

#[cfg(test)]
mod tests {
    use super::*;

    const PARSING: &str = "Input should be a valid integer, unable to parse string as an integer";

    fn read(route: &str, query: &str) -> Result<Query, Value> {
        Query::read(route, &query_pairs(query)).map_err(Value::from)
    }

    /// Every expected body is what FastAPI 0.136.1 and pydantic 2.12.5 gave for these parameters.
    #[test]
    fn query_errors_match_python() {
        let missing = |name| json!({"type": "missing", "loc": ["query", name], "msg": "Field required", "input": null});
        assert_eq!(
            read(READ_PATH, "max_size=x"),
            Err(json!([
                missing("project_id"),
                missing("path"),
                {"type": "int_parsing", "loc": ["query", "max_size"], "msg": PARSING, "input": "x"},
            ]))
        );
        assert_eq!(
            read(IMAGE_PATH, "project_id=a&max_size=x"),
            Err(json!([missing("path")]))
        );
        assert_eq!(
            read(TREE_PATH, "path=b"),
            Err(json!([missing("project_id")]))
        );
        assert_eq!(
            read(READ_PATH, "project_id=a&project_id=c&path="),
            Ok(Query {
                project: "c".into(),
                path: String::new(),
                wanted: Wanted::Text {
                    max_size: DEFAULT_MAX_SIZE
                },
            })
        );
        assert_eq!(
            max_size("-1"),
            Err(
                json!({"type": "greater_than_equal", "loc": ["query", "max_size"],
                "msg": "Input should be greater than or equal to 0", "input": "-1", "ctx": {"ge": 0}})
            )
        );
        assert_eq!(
            max_size(&"1".repeat(4301)),
            Err(
                json!({"type": "int_parsing_size", "loc": ["query", "max_size"],
                "msg": "Unable to parse input string as an integer, exceeded maximum size",
                "input": "1".repeat(4301)})
            )
        );
    }

    /// Every expected value is what pydantic 2.12.5 gave.
    #[test]
    fn integers_match_pydantic() {
        let zeros = format!("{}1", "0".repeat(5000));
        for (text, expected) in [
            ("+5", 5),
            ("-0", 0),
            ("-0.0", 0),
            ("1.00", 1),
            ("\t1\n", 1),
            ("\u{a0}1", 1),
            ("\u{85}1", 1),
            ("1_0.0", 10),
            ("007", 7),
            ("0__1", 1),
            ("0-0", 0),
            ("0-_0", 0),
            (zeros.as_str(), 1),
            ("16777216", 16_777_216),
        ] {
            assert_eq!(max_size(text), Ok(expected), "{text:.10}");
        }
        for (text, kind) in [
            ("", "int_parsing"),
            ("++1", "int_parsing"),
            ("+-1", "int_parsing"),
            ("- 1", "int_parsing"),
            ("1.", "int_parsing"),
            (".0", "int_parsing"),
            ("1.5", "int_parsing"),
            ("1.0_0", "int_parsing"),
            ("1__0", "int_parsing"),
            ("_1", "int_parsing"),
            ("1_", "int_parsing"),
            ("0-01", "int_parsing"),
            ("1e3", "int_parsing"),
            ("\u{661}", "int_parsing"),
            ("\u{1c}1", "int_parsing"),
            ("0-1", "greater_than_equal"),
            ("-01", "greater_than_equal"),
            ("-99999999999999999999", "greater_than_equal"),
            ("16777217.0", "less_than_equal"),
            ("99999999999999999999", "less_than_equal"),
        ] {
            let error = max_size(text).unwrap_err();
            assert_eq!(error["type"], kind, "{text}");
            assert_eq!(error["input"], text);
        }
        for (before, digits, after, kind) in [
            ("", 4300, "", "less_than_equal"),
            ("+", 4300, ".0 ", "less_than_equal"),
            ("-", 4299, "", "greater_than_equal"),
            ("-", 4300, "", "int_parsing_size"),
            ("", 4301, ".0 ", "int_parsing_size"),
            ("+", 4301, "", "int_parsing"),
            (" ", 4301, "", "int_parsing"),
            ("0", 4301, "", "int_parsing"),
            ("-0", 4300, "", "int_parsing"),
            ("1_", 4300, "", "int_parsing"),
        ] {
            let text = format!("{before}{}{after}", "1".repeat(digits));
            let error = max_size(&text).unwrap_err();
            assert_eq!(error["type"], kind, "{before}, {digits} digits, {after}");
        }
    }
}
