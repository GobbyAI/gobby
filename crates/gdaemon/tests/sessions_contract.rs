use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::{FrontDoorState, registry};
use gobby_sessions::SessionsFamily;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{expected_response, replay, start_front_door, stub_backend};

#[derive(Default, Deserialize)]
struct SessionsInventory {
    rows: Vec<InventoryRow>,
    policy_exceptions: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(tag = "transport", rename_all = "lowercase")]
enum Surface {
    Http { method: String, path: String },
    Mcp { server: String, tool: String },
}

impl Surface {
    fn key(&self) -> String {
        match self {
            Self::Http { method, path } => format!("HTTP {method} {path}"),
            Self::Mcp { server, tool } => format!("MCP {server}:{tool}"),
        }
    }
}

#[derive(Deserialize)]
struct InventoryRow {
    #[serde(flatten)]
    surface: Surface,
    owner: String,
    activation: String,
    request_cases: BTreeSet<String>,
    response_cases: BTreeSet<String>,
    admission_cases: BTreeSet<String>,
    schema_sha256: Option<String>,
    #[serde(default)]
    schema_only: bool,
    evidence_gap: Option<String>,
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read_json(path: &Path) -> Value {
    let data = fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_slice(&data).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn read_inventory(path: &Path) -> SessionsInventory {
    let contract = match fs::read_to_string(path) {
        Ok(contract) => contract,
        Err(error) if error.kind() == ErrorKind::NotFound => return SessionsInventory::default(),
        Err(error) => panic!("{}: {error}", path.display()),
    };
    for heading in [
        "HTTP",
        "MCP",
        "Admission",
        "Exports and ports",
        "Activation",
    ] {
        let heading = format!("## {heading}");
        assert!(
            contract.lines().any(|line| line == heading),
            "missing Sessions contract section {heading}"
        );
    }
    let contract = contract.replace("\r\n", "\n");
    let json = contract
        .split_once("```json\n")
        .and_then(|(_, body)| body.split_once("\n```"))
        .map(|(body, _)| body)
        .expect("the contract must contain a fenced JSON inventory");
    serde_json::from_str(json).expect("parse Sessions contract inventory")
}

fn expected_surfaces(http: &Value, mcp: &Value, digests: &Value) -> BTreeSet<String> {
    let mut surfaces = BTreeSet::new();
    for group in ["http", "operator_only", "preflight"] {
        for row in http["routes"][group].as_array().expect("HTTP policy rows") {
            let method = row["method"].as_str().expect("HTTP method");
            let route = row["route"].as_str().expect("HTTP route");
            surfaces.insert(format!("HTTP {method} {route}"));
        }
    }
    for row in mcp["tools"]["sessions"]
        .as_array()
        .expect("MCP policy tools")
    {
        let server = row["server"].as_str().expect("MCP server");
        let tool = row["tool"].as_str().expect("MCP tool");
        surfaces.insert(format!("MCP {server}:{tool}"));
    }
    // Schema-only tools also belong in the public Sessions inventory.
    for row in digests.as_array().expect("MCP schema digests") {
        surfaces.insert(format!(
            "MCP {}",
            row["tool"].as_str().expect("schema tool")
        ));
    }
    surfaces
}

fn recorded_surfaces(corpus: &Path) -> BTreeMap<String, RecordedCases> {
    let mut surfaces = BTreeMap::<String, RecordedCases>::new();
    let manifest = read_json(&corpus.join("manifest.json"));
    for case in manifest["cases"].as_array().expect("recorded case list") {
        let file = case.as_str().expect("case path");
        if !file.starts_with("sessions_http_") && !file.starts_with("sessions_mcp_") {
            continue;
        }
        let case = read_json(&corpus.join(file));
        let name = case["name"].as_str().expect("recorded case name");
        let invocation = &case["invocation"];
        if invocation["server"] == "gobby" && invocation["tool"] == "get_tool_schema" {
            // The hashes are compared directly. Schema fetches are not
            // request/response examples of the tool being documented.
            continue;
        }
        let key = case["ledger_key"].as_str().expect("recorded ledger key");
        let cases = surfaces.entry(key.to_owned()).or_default();
        cases.shapes.insert(name.to_owned());
        if name.contains("_admission_") {
            cases.admission.insert(name.to_owned());
        }
    }
    surfaces
}

#[derive(Default)]
struct RecordedCases {
    shapes: BTreeSet<String>,
    admission: BTreeSet<String>,
}

#[test]
fn sessions_contract_covers_policy_and_schema() {
    let root = repo_root();
    let contracts = root.join("tests/contracts");
    let http = read_json(&contracts.join("family_policy/sessions_http.json"));
    let mcp = read_json(&contracts.join("family_policy/sessions_mcp.json"));
    let digests = read_json(&contracts.join("sessions_mcp_schema_hashes.json"));
    let corpus = recorded_surfaces(&contracts.join("v3"));
    let mut expected = expected_surfaces(&http, &mcp, &digests);
    // Variable POST cases are recorded in the matrix but lack policy route entries.
    expected.extend(corpus.keys().cloned());
    let inventory = read_inventory(&root.join("docs/contracts/sessions-native.md"));
    let actual = inventory
        .rows
        .iter()
        .map(|row| row.surface.key())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        actual, expected,
        "Sessions contract inventory differs from the recorded policies and cases"
    );
    assert_eq!(actual.len(), inventory.rows.len(), "duplicate Sessions row");
    assert_eq!(
        inventory.policy_exceptions,
        BTreeMap::from([
            (
                "http".into(),
                json!({"admits": http["admits"], "cannot_record": http["cannot_record"]}),
            ),
            (
                "mcp".into(),
                json!({"admits": mcp["admits"], "cannot_record": mcp["cannot_record"]}),
            ),
        ]),
        "Sessions contract policy exceptions"
    );

    let schema_digests = digests
        .as_array()
        .expect("MCP schema digests")
        .iter()
        .map(|entry| {
            let tool = entry["tool"].as_str().expect("digest tool");
            let sha = entry["sha256"].as_str().expect("schema SHA-256");
            (format!("MCP {tool}"), sha)
        })
        .collect::<BTreeMap<_, _>>();
    for row in inventory.rows {
        let key = row.surface.key();
        assert!(!row.owner.trim().is_empty(), "{key}: missing owner");
        assert!(
            !row.activation.trim().is_empty(),
            "{key}: missing activation"
        );
        assert_eq!(
            row.schema_sha256.as_deref(),
            schema_digests.get(&key).copied(),
            "{key}: MCP schema SHA-256"
        );
        if let Some(cases) = corpus.get(&key) {
            assert!(!row.schema_only, "{key}: recorded behavior exists");
            assert_eq!(row.request_cases, cases.shapes, "{key}: request evidence");
            assert_eq!(row.response_cases, cases.shapes, "{key}: response evidence");
            assert_eq!(
                row.admission_cases, cases.admission,
                "{key}: admission evidence"
            );
        } else {
            assert!(
                row.schema_only
                    || row
                        .evidence_gap
                        .as_deref()
                        .is_some_and(|gap| !gap.is_empty()),
                "{key}: missing behavior evidence requires a reason"
            );
            assert!(
                row.request_cases.is_empty()
                    && row.response_cases.is_empty()
                    && row.admission_cases.is_empty(),
                "{key}: claimed evidence is absent from the corpus"
            );
        }
    }
}

#[tokio::test]
async fn sessions_defaults_preserve_proxy() {
    let family = registry::FAMILIES
        .iter()
        .find(|family| family.name() == "sessions")
        .expect("Sessions is registered");
    assert_eq!(family.default_backend(), RouteBackend::Proxy);
    assert!(!family.router().has_routes());
    assert!(family.route_claims().is_empty());

    let no_pool = FamilyContext::unconfigured();
    let isolated_family = SessionsFamily::default();
    RouteFamily::<FrontDoorState>::start(&isolated_family, &no_pool)
        .await
        .expect("Sessions starts without a pool");
    assert!(isolated_family.services().is_none());

    let case = json!({
        "request": {
            "method": "GET",
            "path": "/api/sessions",
            "query": {},
            "headers": {"authorization": "Bearer test-secret"},
            "body": null,
        },
        "response": {
            "status": 200,
            "headers": {"content-type": "application/json"},
            "body": {"served_by": "python-fixture"},
        },
        "mask": [],
    });
    let (backend, seen) = stub_backend(&case).await;
    let front_door = start_front_door(backend, BTreeMap::new()).await;
    let (reply, _) = replay(front_door, &case).await;
    assert_eq!(reply, expected_response(&case));
    let seen = seen.lock().expect("backend log");
    assert_eq!(seen.len(), 1, "the proxy sends exactly one Python request");
    assert_eq!(seen[0].method, "GET");
    assert_eq!(seen[0].target, "/api/sessions");
}
