//! Test-side adapters for the RULE-N2 tool probes that need a real checkout.

use std::fs;
use std::path::Path;
use std::process::Command;

use gobby_workflows::normalize::scope_probes::replace_text;
use gobby_workflows::normalize::tool_probes::tool_call;
use serde_json::{Value, json};

const REPO_TOKEN: &str = "{repo}";

/// `{entry, input, setup}`: build the row's checkout the way the Python recorder does
/// (`tests/contracts/rules_vectors.py::materialize`), read `{repo}` as its root, and
/// answer `{value, requests}` with the root read back as `{repo}`. A row without a
/// setup has no checkout, so it runs from a node origin, where every read is recorded.
pub(super) fn tool_fields_and_outcomes(row: &Value) -> Value {
    let temp = tempfile::tempdir().expect("checkout directory");
    let root = fs::canonicalize(temp.path()).expect("canonical checkout root");
    let root_text = root.to_str().expect("UTF-8 checkout root").to_owned();
    let setup = row.get("setup").filter(|setup| !setup.is_null());
    if let Some(setup) = setup {
        materialize(setup, &root);
    }
    let origin = if setup.is_some() { "hub" } else { "node" };
    let call = json!({"entry": row["entry"], "input": row["input"], "origin": origin});
    let observed = tool_call(&replace_text(&call, REPO_TOKEN, &root_text));
    replace_text(&observed, &root_text, REPO_TOKEN)
}

fn materialize(setup: &Value, root: &Path) {
    let keys: Vec<&str> = setup
        .as_object()
        .expect("setup object")
        .keys()
        .map(String::as_str)
        .collect();
    assert!(
        keys.iter().all(|key| ["git_repo", "files"].contains(key)),
        "unsupported setup keys {keys:?}"
    );
    if setup["git_repo"] == true {
        let status = Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(root)
            .status()
            .expect("run git init");
        assert!(status.success(), "git init failed");
    }
    for (relative, content) in setup["files"].as_object().into_iter().flatten() {
        let text = match content {
            Value::String(text) => text.clone(),
            Value::Object(spec) => {
                let unit = spec["repeat"].as_str().expect("repeat unit");
                let count = spec["count"].as_u64().expect("repeat count");
                let suffix = spec.get("suffix").and_then(Value::as_str).unwrap_or("");
                unit.repeat(usize::try_from(count).expect("count fits")) + suffix
            }
            other => panic!("unsupported setup file {relative}: {other}"),
        };
        let target = root.join(relative);
        fs::create_dir_all(target.parent().expect("file parent")).expect("file parent");
        fs::write(&target, text).expect("write setup file");
    }
}
