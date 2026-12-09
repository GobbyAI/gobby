use std::collections::VecDeque;

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Unavailable,
}

type Outcome = Result<Value, Failure>;
type Read = (&'static str, Value, Outcome);
type Seam<'a> = &'a mut dyn FnMut(&str, Value) -> Outcome;

// Green binds the production helper and synthetic path/source readers. No
// fixture names a real credential or reads or writes a repository file.
#[path = "rule_1h_support/paths_native.rs"]
mod native;

fn run(helper: &str, input: Value, seam: Seam<'_>) -> Outcome {
    use gobby_workflows::condition::helpers::definition_pins::projection::{
        ProjectionFailure, SourceFiles, projected_definition_pins,
    };
    use gobby_workflows::condition::value::Value as Native;

    struct Scripted<'s>(Seam<'s>);
    impl SourceFiles for Scripted<'_> {
        fn read(&mut self, path: &str, limit: usize) -> Result<Option<Vec<u8>>, ProjectionFailure> {
            match (self.0)("read_source", json!({"path": path, "limit": limit})) {
                Ok(Value::String(text)) => Ok(Some(text.into_bytes())),
                Ok(Value::Null) => Ok(None),
                _ => Err(ProjectionFailure::Unavailable),
            }
        }
    }
    if helper == "projected_definition_pins" {
        let names = input["names"]
            .as_array()
            .expect("synthetic names")
            .iter()
            .map(|name| name.as_str().expect("synthetic name").to_owned())
            .collect();
        let native = |value: &Value| Native::from_json(value).expect("fixture JSON is shallow");
        let pins = projected_definition_pins(
            &mut Scripted(seam),
            input["checkout"].as_str(),
            &native(&input["tool_input"]),
            &native(&input["event_data"]),
            || Some(std::sync::Arc::new(names)),
        );
        return Ok(json!(pins));
    }
    match native::run(helper, &input, None) {
        Some(Ok(value)) => Ok(value),
        Some(Err(_)) | None => Err(Failure::Unavailable),
    }
}

fn check(helper: &str, input: Value, reads: impl IntoIterator<Item = Read>, expected: Value) {
    let mut remaining: VecDeque<_> = reads.into_iter().collect();
    let mut unexpected = Vec::new();
    let mut seam = |kind: &str, args: Value| match remaining.pop_front() {
        Some((name, expected_args, reply)) if kind == name && args == expected_args => reply,
        other => {
            unexpected.push((kind.to_owned(), args, other));
            Err(Failure::Unavailable)
        }
    };
    let actual = run(helper, input.clone(), &mut seam);
    assert_eq!(actual, Ok(expected), "{helper}: {input}");
    assert!(
        unexpected.is_empty(),
        "{helper}: unexpected reads {unexpected:?}"
    );
    assert!(remaining.is_empty(), "{helper}: unused reads {remaining:?}");
}

#[test]
fn credential_classification_uses_configured_and_default_roots() {
    // credential_file_policy.py:16-18,177-245. Synthetic operands only;
    // classification does not open any credential content.
    for (tool, path, protected) in [
        ("Read", "/synthetic/config/bootstrap.yaml", true),
        ("Read", "/synthetic/config/help.md", false),
        ("Read", "/synthetic/home/.gobby/local_cli_token", true),
        ("Read", "/synthetic/config/subdir/.secret_kek", true),
        ("Read", "/synthetic/project/bootstrap.yaml", false),
        ("SyntheticTool", "/synthetic/config/bootstrap.yaml", false),
    ] {
        check(
            "credential_file_access",
            json!({"home": "/synthetic/home", "gobby_home": "/synthetic/config",
                "event_data": {"tool_name": tool}, "tool_input": {"file_path": path}}),
            [],
            json!(protected),
        );
    }
    check(
        "credential_file_access",
        json!({"home": "/synthetic/home", "gobby_home": "/synthetic/config",
            "event_data": {"tool_name": "Grep"},
            "tool_input": {"path": "/synthetic/config", "pattern": "synthetic"}}),
        [],
        json!(true),
    );
}

const MAX_BYTES: usize = 2 * 1024 * 1024;
const ROOT: &str = "/synthetic/project";
const TEST_PATH: &str = "tests/test_synthetic.py";

fn source_read(root: &str, source: &str) -> Read {
    (
        "read_source",
        json!({"path": format!("{root}/{TEST_PATH}"), "limit": MAX_BYTES + 1}),
        Ok(json!(source)),
    )
}

#[test]
fn projected_definition_pins_reports_only_new_semantic_pins() {
    // condition_helpers_definition_pins.py:434-530 compares before/after
    // pin counters. The catalog uses only synthetic identifiers.
    for (before, after, expected) in [
        (
            "agent = 'synthetic-other'\n",
            "agent = 'quartz'\n",
            json!(["tests/test_synthetic.py: definition:quartz"]),
        ),
        (
            "agent = 'quartz'\n",
            "agent = 'quartz'\n# ordinary note\n",
            json!([]),
        ),
        (
            "agent = 'quartz'\n",
            "agent = 'synthetic-other'\n",
            json!([]),
        ),
    ] {
        check(
            "projected_definition_pins",
            json!({"project_path": ROOT, "checkout": ROOT, "names": ["quartz"],
                "tool_input": {"file_path": TEST_PATH, "content": after}, "event_data": {}}),
            [source_read(ROOT, before)],
            expected,
        );
    }
}

#[test]
fn projection_distinguishes_refused_read_from_missing_source() {
    // condition_helpers_definition_pins.py:347-379,434-530; coordinator C.
    // A typed refusal stands for a confined reader's denied/failed path fact;
    // no real symlink or special file is constructed by these scripted tests.
    for (reply, content, expected) in [
        (Err(Failure::Unavailable), "value = 1\n", Value::Null),
        (
            Ok(Value::Null),
            "agent = 'quartz'\n",
            json!(["tests/test_synthetic.py: definition:quartz"]),
        ),
    ] {
        let (kind, args, _) = source_read(ROOT, "");
        check(
            "projected_definition_pins",
            json!({"project_path": ROOT, "checkout": ROOT, "names": ["quartz"],
                "tool_input": {"file_path": TEST_PATH, "content": content}, "event_data": {}}),
            [(kind, args, reply)],
            expected,
        );
    }
}

#[test]
fn patch_projection_preserves_bare_empty_context_lines() {
    // condition_helpers_definition_pins.py:390-431; PORT NEED 0e9d7529:
    // inside a hunk, an empty context line denotes the empty source line.
    let before = "def synthetic_case():\n    value = 1\n\n    return value\n";
    let patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: tests/test_synthetic.py\n",
        "@@\n",
        " def synthetic_case():\n",
        "     value = 1\n",
        "\n",
        "-    return value\n",
        "+    return value + 1\n",
        "*** End Patch\n",
    );
    check(
        "projected_definition_pins",
        json!({"project_path": ROOT, "checkout": ROOT, "names": ["quartz"],
            "tool_input": {"patch": patch}, "event_data": {}}),
        [source_read(ROOT, before)],
        json!([]),
    );
}

#[test]
fn patch_projection_reads_the_checkout_targeted_by_the_tool() {
    // condition_helpers_definition_pins.py:347-359,434-468; PORT NEED 0e9d7529:
    // projection uses the checkout targeted by this call, not the project root.
    let checkout = "/synthetic/target-checkout";
    let patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: tests/test_synthetic.py\n",
        "@@\n",
        "-value = 1\n",
        "+value = 2\n",
        "*** End Patch\n",
    );
    check(
        "projected_definition_pins",
        json!({"project_path": ROOT, "checkout": checkout, "names": ["quartz"],
            "tool_input": {"patch": patch, "workdir": checkout},
            "event_data": {"cwd": checkout}}),
        // Only this target checkout is scripted; a main-root read is unexpected.
        [source_read(checkout, "value = 1\n")],
        json!([]),
    );
}

// Each green driver counts calls to its own scripted cache loader. Keys are
// synthetic catalog snapshot identities or synthetic distinctive-name sets.
fn catalog_misses(keys: &[usize]) -> Option<usize> {
    use gobby_workflows::condition::helpers::definition_pins::CatalogCache;
    let mut cache = CatalogCache::default();
    let mut loads = 0;
    for key in keys {
        let snapshot = [(format!("/synthetic/catalog/{key}.yaml"), 0, 0)];
        let load = || {
            loads += 1;
            Ok::<_, ()>(std::collections::BTreeSet::new())
        };
        cache.names(&snapshot, load).ok()?;
    }
    Some(loads)
}

fn distinctive_pattern_misses(keys: &[usize]) -> Option<usize> {
    use gobby_workflows::condition::helpers::definition_pins::PatternCache;
    let mut cache = PatternCache::default();
    for key in keys {
        cache.pattern(&[format!("name-{key}")].into()).ok()?;
    }
    Some(cache.compiled())
}

#[test]
fn catalog_cache_keeps_four_snapshot_keys() {
    // condition_helpers_definition_pins.py:47-71: maxsize=4.
    for (keys, misses) in [(&[0, 1, 2, 3, 0][..], 4), (&[0, 1, 2, 3, 4, 0][..], 6)] {
        assert_eq!(catalog_misses(keys), Some(misses), "catalog keys {keys:?}");
    }
}

#[test]
fn distinctive_pattern_cache_keeps_four_name_sets() {
    // condition_helpers_definition_pins.py:169-172: maxsize=4.
    for (keys, misses) in [(&[0, 1, 2, 3, 0][..], 4), (&[0, 1, 2, 3, 4, 0][..], 6)] {
        assert_eq!(
            distinctive_pattern_misses(keys),
            Some(misses),
            "pattern keys {keys:?}"
        );
    }
}
