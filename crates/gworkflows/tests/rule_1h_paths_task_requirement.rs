#![cfg(unix)]

use std::fs;
use std::ops::Range;
use std::os::unix::fs::symlink;

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::condition::helpers::{call_path_helper, paths::PathHost};
use gobby_workflows::condition::regex_specs::{
    NativeCompiler, PatternCompiler, RegexRefusal, RegexSpec,
};
use gobby_workflows::condition::value::Value;
use gobby_workflows::condition::{Args, HelperError};
use gobby_workflows::seams::{CheckoutReads, LocalCheckout, memory::ScriptedCheckout};
use serde::Deserialize;
use serde_json::{Map, Value as Json};

const CASES: &str = include_str!("rule_1h_support/task_requirement_cases.json");
const HELPER: &str = "requires_task_for_any_touched_file";

#[derive(Deserialize)]
struct Case {
    group: String,
    label: String,
    args: Vec<Json>,
    #[serde(default)]
    kwargs: Map<String, Json>,
    expected: Option<bool>,
    compiles: Option<usize>,
}

#[derive(Default)]
struct CountingCompiler {
    compiles: usize,
}

impl PatternCompiler for CountingCompiler {
    type Prepared = <NativeCompiler as PatternCompiler>::Prepared;

    fn compile(&mut self, spec: &RegexSpec) -> Result<Self::Prepared, RegexRefusal> {
        self.compiles += 1;
        NativeCompiler.compile(spec)
    }

    fn group0(
        &mut self,
        prepared: &Self::Prepared,
        subject: &str,
    ) -> Result<Option<Range<usize>>, RegexRefusal> {
        NativeCompiler.group0(prepared, subject)
    }
}

fn check_group(group: &str) {
    let fixture = tempfile::tempdir().expect("isolated test tree");
    let base = fixture.path().canonicalize().expect("canonical test root");
    let root = base.join("project");
    let plans = root.join(".gobby/plans");
    fs::create_dir_all(&plans).expect("plans directory");
    fs::create_dir(root.join("elsewhere")).expect("tool working directory");
    let outside = base.join("outside.md");
    fs::write(&outside, "").expect("outside target");
    symlink(outside, plans.join("outside.md")).expect("outside symlink");

    let root = root.to_str().expect("UTF-8 fixture path");
    let escaped_root = serde_json::to_string(root).expect("quoted fixture path");
    let cases: Vec<Case> =
        serde_json::from_str(&CASES.replace("$ROOT", escaped_root.trim_matches('"')))
            .expect("test vectors");

    let local = LocalCheckout::default();
    let host = PathHost::default();
    let mut failures = Vec::new();
    let mut count = 0;
    for case in cases.into_iter().filter(|case| case.group == group) {
        count += 1;
        let args = Args {
            positional: case.args.iter().map(value).collect(),
            keywords: case
                .kwargs
                .iter()
                .map(|(key, item)| (key.as_str().into(), value(item)))
                .collect(),
        };
        let mut node = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, root, &local, &mut node);
        let mut compiler = CountingCompiler::default();
        let actual = call_path_helper(&mut reads, &host, &mut compiler, HELPER, &args);
        let matched = match (&actual, case.expected) {
            (Some(Ok(Value::Bool(actual))), Some(expected)) => *actual == expected,
            (Some(Err(HelperError::Exception)), None) => true,
            _ => false,
        };
        if !matched
            || case
                .compiles
                .is_some_and(|count| count != compiler.compiles)
        {
            failures.push(format!(
                "{}: expected {:?} / {:?} compiles, got {actual:?} / {} compiles",
                case.label, case.expected, case.compiles, compiler.compiles
            ));
        }
    }
    assert!(count > 0, "missing fixture group {group}");
    assert!(failures.is_empty(), "{failures:#?}");
}

fn value(item: &Json) -> Value {
    Value::from_json(item).expect("synthetic argument fits native value")
}

#[test]
fn task_requirement_selects_paths_and_binds_arguments() {
    check_group("paths");
}

#[test]
fn task_requirement_applies_patterns_per_resolved_path() {
    check_group("patterns");
}

#[test]
fn task_requirement_confines_plan_artifact_grants() {
    check_group("grants");
}
