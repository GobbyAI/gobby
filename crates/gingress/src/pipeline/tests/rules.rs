use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;

use gobby_workflows::event::HookDecision;
use serde_json::json;

use crate::pipeline::{
    DispatchError,
    rules::{CapturedResult, DiscoveryResults, process_dispatch_results},
};

#[derive(Debug, PartialEq)]
enum Call {
    Known(String),
    Stage(String, Vec<String>),
    Format(String, String, serde_json::Value),
}

struct Discovery(Mutex<VecDeque<Call>>);
impl Discovery {
    fn call(&self, call: Call) {
        let mut calls = self.0.lock().unwrap();
        assert_eq!(calls.front(), Some(&call));
        calls.pop_front();
    }
}
impl DiscoveryResults for Discovery {
    fn format(&self, result: &CapturedResult) -> Result<String, DispatchError> {
        self.call(Call::Format(
            result.server.clone(),
            result.tool.clone(),
            result.result.clone(),
        ));
        Ok(format!("formatted {}", result.tool))
    }
    fn suggested_names(&self, session: &str) -> Result<HashSet<String>, DispatchError> {
        self.call(Call::Known(session.into()));
        Ok(HashSet::from(["already".into()]))
    }
    fn stage_suggested_names(&self, session: &str, names: &[String]) -> Result<(), DispatchError> {
        self.call(Call::Stage(session.into(), names.to_vec()));
        Ok(())
    }
}

fn result(tool: &str, data: serde_json::Value) -> CapturedResult {
    CapturedResult {
        server: "synthetic".into(),
        tool: tool.into(),
        result: data,
        success: true,
        inject_result: true,
        block_on_failure: false,
        block_on_success: false,
    }
}

#[test]
fn rule_bridge_formats_and_dedups_discovery() {
    let filtered = json!({"results":[{"skill_name":"new","score":0.65},{"score":0.70}], "count":2});
    let bridge = Discovery(Mutex::new(VecDeque::from([
        Call::Known("verified-session".into()),
        Call::Stage("verified-session".into(), vec!["new".into()]),
        Call::Format("synthetic".into(), "search_skills".into(), filtered.clone()),
        Call::Format(
            "synthetic".into(),
            "other".into(),
            json!({"error":"outage"}),
        ),
    ])));
    let mut rows = [
        result(
            "search_skills",
            json!({"results":[{"skill_name":"already","score":0.9},{"skill_name":"low","score":0.64},{"skill_name":"new","score":0.65},{"score":0.70}],"count":4}),
        ),
        CapturedResult {
            success: false,
            block_on_failure: true,
            ..result("other", json!({"error":"outage"}))
        },
        result("never_called", json!({"value":1})),
    ];
    let mut context = vec![("prior".into(), "prior context".into())];
    let response =
        process_dispatch_results(Some("verified-session"), &mut rows, &mut context, &bridge)
            .unwrap()
            .unwrap();
    assert_eq!(rows[0].result, filtered);
    assert_eq!(response.decision, HookDecision::Block);
    assert_eq!(
        response.reason.as_deref(),
        Some("Auto-heal prerequisite failed: synthetic/other: outage")
    );
    assert_eq!(
        response.context.as_deref(),
        Some("prior context\n\nformatted search_skills\n\nformatted other")
    );
    assert_eq!(
        context
            .iter()
            .map(|(source, _)| source.as_str())
            .collect::<Vec<_>>(),
        vec![
            "prior",
            "mcp:synthetic/search_skills",
            "mcp:synthetic/other"
        ]
    );
    assert!(bridge.0.lock().unwrap().is_empty());
}
