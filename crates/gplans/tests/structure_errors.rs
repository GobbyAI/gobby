//! The text of structural plan errors. Each row holds the `errors` list Python's
//! `validate_plan_file` gives for the same plan and path. Rows whose name starts with E1 to E5
//! are the named differences: hidden characters escaped outside quotes, no YAML parser text, a
//! fixed label order, structured deferral fields, which Python accepts, and the contract
//! document named for a plan without phases.

use std::path::Path;

use gobby_plans::{
    semantic_lint::parse_delete_lines_proof, structure_errors::structural_errors,
    validation::validate_implementation_structure,
};

/// Name, plan path, plan bytes, expected errors.
type Case = (
    &'static str,
    &'static str,
    &'static [u8],
    &'static [&'static str],
);

fn answer(path: &str, plan: &[u8]) -> Vec<String> {
    let path = Path::new(path);
    match validate_implementation_structure(path, plan, None) {
        Ok(_) => Vec::new(),
        Err(errors) => structural_errors(path, &errors),
    }
}

#[test]
fn structural_errors_read_as_python_writes_them() {
    let failures: Vec<String> = CASES
        .iter()
        .filter_map(|&(name, path, plan, expected)| {
            let actual = answer(path, plan);
            (actual != expected)
                .then(|| format!("{name}:\n  expected {expected:?}\n  actual   {actual:?}"))
        })
        .collect();
    assert!(
        failures.is_empty(),
        "{} of {} cases differ\n{}",
        failures.len(),
        CASES.len(),
        failures.join("\n")
    );
}

#[test]
fn escaping_an_answer_again_changes_nothing() {
    // The second pass gets each answer as the plan path, which is printed unquoted.
    for &(name, path, plan, _) in CASES.iter().filter(|case| case.0.starts_with("E1")) {
        let once = answer(path, plan);
        let [first] = once.as_slice() else {
            panic!("{name}: one error expected, got {once:?}");
        };
        // A slash or a dot segment would be normalized as a path, which is not under test here.
        assert!(!first.contains('/'), "{name}: {first:?}");
        let twice = answer(first, NO_DELIVERABLES);
        assert_eq!(
            twice,
            [format!(
                "Plan file has no kind: deliverable sections: {first}"
            )],
            "{name}"
        );
    }
}

#[test]
fn invalid_yaml_text_stays_out_of_the_answer() {
    for &(name, path, plan, _) in CASES.iter().filter(|case| case.0.starts_with("E2")) {
        let errors = answer(path, plan).join("\n");
        assert!(errors.contains("YAML"), "{name}: {errors:?}");
        assert!(!errors.contains(MARKER), "{name}: {errors:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_path_byte_that_is_not_utf8_is_escaped() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let path = Path::new(OsStr::from_bytes(NOT_UTF8_PATH));
    let errors = validate_implementation_structure(path, NO_DELIVERABLES, None)
        .expect_err("the plan has no deliverables");
    assert_eq!(structural_errors(path, &errors), NOT_UTF8_EXPECTED);
}

#[test]
fn lint_messages_quote_text_as_python_does() {
    for &(line, expected) in QUOTED_IN_LINT {
        let error = parse_delete_lines_proof(line).expect_err("the path is refused");
        assert_eq!(error.to_string(), expected, "{line:?}");
    }
}

const MARKER: &str = "marker-text-7731";
const NO_DELIVERABLES: &[u8] = b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n";

/// Python holds each stray byte as a lone surrogate, shown here as its repr escape.
#[cfg(unix)]
const NOT_UTF8_PATH: &[u8] = b"a\xff\xe2\x82/b\xc3.md";
#[cfg(unix)]
const NOT_UTF8_EXPECTED: &[&str] =
    &["Plan file has no kind: deliverable sections: a\\udcff\\udce2\\udc82/b\\udcc3.md"];

const CASES: &[Case] = &[
    (
        "a valid plan",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n",
        &[],
    ),
    (
        "a valid plan with a manifest",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &[],
    ),
    (
        "invalid start byte",
        "plan.md",
        b"\xff**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n",
        &["Plan file is not contract-conforming: plan.md: line 1: invalid UTF-8: 'utf-8' codec can't decode byte 0xff in position 0: invalid start byte"],
    ),
    (
        "invalid continuation byte",
        "plan.md",
        b"abc \xe2(\xa1 def",
        &["Plan file is not contract-conforming: plan.md: line 1: invalid UTF-8: 'utf-8' codec can't decode byte 0xe2 in position 4: invalid continuation byte"],
    ),
    (
        "truncated at the end",
        "plan.md",
        b"abc \xe2\x82",
        &["Plan file is not contract-conforming: plan.md: line 1: invalid UTF-8: 'utf-8' codec can't decode bytes in position 4-5: unexpected end of data"],
    ),
    (
        "one byte at the end",
        "plan.md",
        b"abc \xc3",
        &["Plan file is not contract-conforming: plan.md: line 1: invalid UTF-8: 'utf-8' codec can't decode byte 0xc3 in position 4: unexpected end of data"],
    ),
    (
        "bad byte after a byte order mark",
        "plan.md",
        b"\xef\xbb\xbfab\xff",
        &["Plan file is not contract-conforming: plan.md: line 1: invalid UTF-8: 'utf-8' codec can't decode byte 0xff in position 2: invalid start byte"],
    ),
    (
        "surrogate bytes",
        "plan.md",
        b"x\xed\xa0\x80",
        &["Plan file is not contract-conforming: plan.md: line 1: invalid UTF-8: 'utf-8' codec can't decode byte 0xed in position 1: invalid continuation byte"],
    ),
    (
        "missing plan id",
        "plan.md",
        b"## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n",
        &["implementation plans must declare a real **Plan ID:**; missing or literal 'unknown' Plan IDs would produce covers:unknown:* labels"],
    ),
    (
        "literal unknown plan id",
        "plan.md",
        b"**Plan ID:** unknown\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n",
        &["implementation plans must declare a real **Plan ID:**; missing or literal 'unknown' Plan IDs would produce covers:unknown:* labels"],
    ),
    (
        "missing plan id and no deliverables",
        "plan.md",
        b"## P1 Setup\nkind: framing\n",
        &["implementation plans must declare a real **Plan ID:**; missing or literal 'unknown' Plan IDs would produce covers:unknown:* labels"],
    ),
    (
        "plan id from the file name",
        "plans/task-12-x.md",
        b"## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n",
        &[],
    ),
    (
        "no deliverables",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: plan.md"],
    ),
    (
        "no deliverables in an empty plan with an id",
        "plan.md",
        b"**Plan ID:** task-1\n",
        &["Plan file has no kind: deliverable sections: plan.md"],
    ),
    (
        "E5: no phases",
        "plan.md",
        b"**Plan ID:** task-1\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n",
        &["Plan has deliverable sections but no phase sections. Phases must use canonical IDs matching ^P\\d+$ (e.g. `## P1: Setup`). Headings like `## Phase 1: Setup` or `## 1: Setup` are silently dropped by the parser and cannot anchor expansion. See docs/contracts/plan-coverage.md."],
    ),
    (
        "E5: phase id with a letter",
        "plan.md",
        b"**Plan ID:** task-1\n## P1a Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n",
        &["Plan has deliverable sections but no phase sections. Phases must use canonical IDs matching ^P\\d+$ (e.g. `## P1: Setup`). Headings like `## Phase 1: Setup` or `## 1: Setup` are silently dropped by the parser and cannot anchor expansion. See docs/contracts/plan-coverage.md."],
    ),
    (
        "test artifact 'tests/a.py'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - test: tests/a.py\n",
        &["acceptance item 'A1.1' test artifact 'tests/a.py' must use path::test_symbol"],
    ),
    (
        "test artifact '::case'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - test: ::case\n",
        &["acceptance item 'A1.1' test artifact '::case' must use path::test_symbol"],
    ),
    (
        "test artifact 'tests/a.py::'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - test: tests/a.py::\n",
        &["acceptance item 'A1.1' test artifact 'tests/a.py::' must use path::test_symbol"],
    ),
    (
        "test artifact \"it's.py\"",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - test: it's.py\n",
        &["acceptance item 'A1.1' test artifact \"it's.py\" must use path::test_symbol"],
    ),
    (
        "test artifact 'a\"b.py'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - test: a\"b.py\n",
        &["acceptance item 'A1.1' test artifact 'a\"b.py' must use path::test_symbol"],
    ),
    (
        "test artifact 'a\\'b\"c.py'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - test: a'b\"c.py\n",
        &["acceptance item 'A1.1' test artifact 'a\\'b\"c.py' must use path::test_symbol"],
    ),
    (
        "test artifact 'a\\\\b.py'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - test: a\\b.py\n",
        &["acceptance item 'A1.1' test artifact 'a\\\\b.py' must use path::test_symbol"],
    ),
    (
        "test artifact 'caf\\xe9.py'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - test: caf\xc3\xa9.py\n",
        &["acceptance item 'A1.1' test artifact 'café.py' must use path::test_symbol"],
    ),
    (
        "test artifact 'a\\u202eb.py'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - test: a\xe2\x80\xaeb.py\n",
        &["acceptance item 'A1.1' test artifact 'a\\u202eb.py' must use path::test_symbol"],
    ),
    (
        "test artifact 'a\\xa0b.py'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - test: a\xc2\xa0b.py\n",
        &["acceptance item 'A1.1' test artifact 'a\\xa0b.py' must use path::test_symbol"],
    ),
    (
        "two bad test artifacts",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - test: one\n- A1.2 - test: two\n",
        &["acceptance item 'A1.1' test artifact 'one' must use path::test_symbol"],
    ),
    (
        "unclosed fence",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n```text\nopen\n",
        &["Plan file is not contract-conforming: plan.md: line 8: unclosed fence opened at line 8"],
    ),
    (
        "missing kind",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\ntext\n### A2 Work\nkind: deliverable\n**Acceptance:**\n- A2.1 - file: a\n",
        &["Plan file is not contract-conforming: plan.md: line 4: missing kind: front-matter"],
    ),
    (
        "unknown kind",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: other\n",
        &["Plan file is not contract-conforming: plan.md: line 4: missing kind: front-matter"],
    ),
    (
        "non-canonical heading",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## Notes here\ntext\n",
        &["Plan file is not contract-conforming: plan.md: line 8: non-canonical heading missing kind: framing"],
    ),
    (
        "duplicate section id",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n",
        &["Plan file is not contract-conforming: plan.md: line 8: duplicate section ID 'A1'"],
    ),
    (
        "missing acceptance",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\ntext\n",
        &["Plan file is not contract-conforming: plan.md: line 4: deliverable section 'A1' missing **Acceptance:** block"],
    ),
    (
        "empty acceptance",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: plan.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "malformed item",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n- A1.2 : file: b\n",
        &["Plan file is not contract-conforming: plan.md: line 8: malformed acceptance item 'A1.2'; expected separator ' - ' or ' — '"],
    ),
    (
        "only a malformed item",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 : file: b\n",
        &["Plan file is not contract-conforming: plan.md: line 7: malformed acceptance item 'A1.1'; expected separator ' - ' or ' — '; line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "duplicate item",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n- A1.1 - file: src/a.py\n",
        &["Plan file is not contract-conforming: plan.md: line 8: duplicate acceptance item ID 'A1.1'"],
    ),
    (
        "item id off the grammar",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n- A1.ab - file: b\n",
        &["Plan file is not contract-conforming: plan.md: line 8: acceptance item ID 'A1.ab' does not match the dotted-ID grammar"],
    ),
    (
        "foreign item",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n- A2.1 - file: b\n",
        &["Plan file is not contract-conforming: plan.md: line 8: acceptance item 'A2.1' does not belong to section 'A1'"],
    ),
    (
        "item without an artifact",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n- A1.2 \xe2\x80\x94 prose only\n",
        &["Plan file is not contract-conforming: plan.md: line 8: acceptance item 'A1.2' has no artifact reference"],
    ),
    (
        "acceptance in a framing section",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### V1 Check\nkind: framing\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: plan.md: line 10: section 'V1' with kind 'framing' must not contain an **Acceptance:** block"],
    ),
    (
        "acceptance in a verification section",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### V1 Check\nkind: verification\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: plan.md: line 10: section 'V1' with kind 'verification' must not contain an **Acceptance:** block"],
    ),
    (
        "acceptance in a deferred section",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: [A7.3]}\n```\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: plan.md: line 13: section 'D1' with kind 'deferred' must not contain an **Acceptance:** block"],
    ),
    (
        "acceptance in a manifest section",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: plan.md: line 20: section 'M1' with kind 'manifest' must not contain an **Acceptance:** block"],
    ),
    (
        "a valid deferral",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: [A7.3]}\n```\n",
        &[],
    ),
    (
        "deferral without yaml",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\ntext\n",
        &["Plan file is not contract-conforming: plan.md: line 8: deferred section missing YAML deferral object"],
    ),
    (
        "deferral yaml not a mapping",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\n- a\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML must be a mapping"],
    ),
    (
        "deferral yaml empty",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\n\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML must be a mapping"],
    ),
    (
        "deferral wrapper missing",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\nreason: x\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML is missing the required top-level 'deferral:' wrapper"],
    ),
    (
        "deferral wrapper with a second key",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: [A7.3]}\nother: 1\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML is missing the required top-level 'deferral:' wrapper"],
    ),
    (
        "deferral wrapper not a mapping",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: [team]\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML is missing the required top-level 'deferral:' wrapper"],
    ),
    (
        "deferral with no fields",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML missing fields: task_ref, reason, owner, original_acceptance_items"],
    ),
    (
        "deferral without task_ref",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {reason: Later, owner: team, original_acceptance_items: [A7.3]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML missing fields: task_ref"],
    ),
    (
        "deferral without reason",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', owner: team, original_acceptance_items: [A7.3]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML missing fields: reason"],
    ),
    (
        "deferral without owner",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, original_acceptance_items: [A7.3]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML missing fields: owner"],
    ),
    (
        "deferral without items",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML missing fields: original_acceptance_items"],
    ),
    (
        "deferral without two fields",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', owner: team}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML missing fields: reason, original_acceptance_items"],
    ),
    (
        "deferral with falsy fields",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: 0, reason: false, owner: '', original_acceptance_items: []}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML missing fields: task_ref, reason, owner, original_acceptance_items"],
    ),
    (
        "deferral with null fields",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: null, reason: ~, owner: 0.0, original_acceptance_items: null}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML missing fields: task_ref, reason, owner, original_acceptance_items"],
    ),
    (
        "deferral with falsy items",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: ''}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML missing fields: original_acceptance_items"],
    ),
    (
        "deferral with scalar fields",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: 12, reason: true, owner: 1.5, original_acceptance_items: [A7.3]}\n```\n",
        &[],
    ),
    (
        "deferral items A7.3",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: A7.3}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: original_acceptance_items must be a non-empty list"],
    ),
    (
        "deferral items {a: 1}",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: {a: 1}}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: original_acceptance_items must be a non-empty list"],
    ),
    (
        "deferral items 7",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: 7}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: original_acceptance_items must be a non-empty list"],
    ),
    (
        "deferral items true",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: true}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: original_acceptance_items must be a non-empty list"],
    ),
    (
        "deferral item list [1.2]",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: [1.2]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: original_acceptance_items[1] must be a scalar acceptance-item ID"],
    ),
    (
        "deferral item list [A7.3, 4]",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: [A7.3, 4]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: original_acceptance_items[2] must be a scalar acceptance-item ID"],
    ),
    (
        "deferral item list [A7.3, [A7.4]]",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: [A7.3, [A7.4]]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: original_acceptance_items[2] must be a scalar acceptance-item ID"],
    ),
    (
        "deferral item list [null]",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: [null]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: original_acceptance_items[1] must be a scalar acceptance-item ID"],
    ),
    (
        "deferral item list [true]",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: [true]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: original_acceptance_items[1] must be a scalar acceptance-item ID"],
    ),
    (
        "deferral item id '[nope]'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: [nope]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: acceptance item ID 'nope' does not match the dotted-ID grammar"],
    ),
    (
        "deferral item id '[\\' A7.3 \\', \"it\\'s\"]'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: [' A7.3 ', \"it's\"]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: acceptance item ID \"it's\" does not match the dotted-ID grammar"],
    ),
    (
        "deferral item id \"['']\"",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: ['']}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: acceptance item ID '' does not match the dotted-ID grammar"],
    ),
    (
        "deferral item id '[\"a\\\\e[2J\"]'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: [\"a\\e[2J\"]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: acceptance item ID 'a\\x1b[2J' does not match the dotted-ID grammar"],
    ),
    (
        "deferral item id '[\"\\\\u202Ea\"]'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: [\"\\u202Ea\"]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: acceptance item ID '\\u202ea' does not match the dotted-ID grammar"],
    ),
    (
        "two manifests",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n## M2 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 20: more than one kind: manifest section is not allowed"],
    ),
    (
        "three manifests",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n## M2 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n## M3 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 20: more than one kind: manifest section is not allowed; line 32: more than one kind: manifest section is not allowed"],
    ),
    (
        "manifest not last",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n",
        &["Plan file is not contract-conforming: plan.md: line 4: manifest section must be last"],
    ),
    (
        "manifest without yaml",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\ntext\n",
        &["Plan file is not contract-conforming: plan.md: line 8: manifest section missing YAML block"],
    ),
    (
        "manifest yaml '[]'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n[]\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest YAML must be a non-empty list"],
    ),
    (
        "manifest yaml 'a: 1'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\na: 1\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest YAML must be a non-empty list"],
    ),
    (
        "manifest yaml ''",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest YAML must be a non-empty list"],
    ),
    (
        "manifest yaml 'text'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\ntext\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest YAML must be a non-empty list"],
    ),
    (
        "manifest entry not a mapping",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- x\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 2 must be a mapping"],
    ),
    (
        "manifest entry empty",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- {}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 2 missing fields: title, category, task_type, validation_criteria, source_section"],
    ),
    (
        "manifest without title",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 missing fields: title"],
    ),
    (
        "manifest without category",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 missing fields: category"],
    ),
    (
        "manifest without task_type",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 missing fields: task_type"],
    ),
    (
        "manifest without validation_criteria",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 missing fields: validation_criteria"],
    ),
    (
        "manifest without source_section",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 missing fields: source_section"],
    ),
    (
        "manifest fields of the wrong type",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: ''\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: null\n  task_type: task\n  tdd: false\n  title: 7\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 missing fields: title, category, source_section"],
    ),
    (
        "manifest tdd Ellipsis",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 field 'tdd' must be a bool"],
    ),
    (
        "manifest tdd None",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: null\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 field 'tdd' must be a bool"],
    ),
    (
        "manifest tdd 1",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: 1\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 field 'tdd' must be a bool"],
    ),
    (
        "manifest tdd 'maybe'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: maybe\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 field 'tdd' must be a bool"],
    ),
    (
        "manifest task type 'story'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: story\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 has Invalid task_type 'story'. Expected one of: task, bug, feature, epic, chore, refactor, simple_fix, research_spike, architecture_doc, prd_doc."],
    ),
    (
        "manifest task type \"it's\"",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: it's\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 has Invalid task_type 'it's'. Expected one of: task, bug, feature, epic, chore, refactor, simple_fix, research_spike, architecture_doc, prd_doc."],
    ),
    (
        "E1: manifest task type 'a\\x1bb'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: \"a\\eb\"\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 has Invalid task_type 'a\\x1bb'. Expected one of: task, bug, feature, epic, chore, refactor, simple_fix, research_spike, architecture_doc, prd_doc."],
    ),
    (
        "manifest task type 'Story '",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: 'Story '\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 has Invalid task_type 'Story '. Expected one of: task, bug, feature, epic, chore, refactor, simple_fix, research_spike, architecture_doc, prd_doc."],
    ),
    (
        "E1: manifest task type 'a\\u2028b'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: \"a\\Lb\"\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 has Invalid task_type 'a\\u2028b'. Expected one of: task, bug, feature, epic, chore, refactor, simple_fix, research_spike, architecture_doc, prd_doc."],
    ),
    (
        "manifest category 'planning'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: planning\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 has unsupported category 'planning'; expansion manifests only support development-forward categories: code, config, docs, refactor, test"],
    ),
    (
        "manifest category \"it's\"",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: it's\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 has unsupported category \"it's\"; expansion manifests only support development-forward categories: code, config, docs, refactor, test"],
    ),
    (
        "manifest category 'Docs'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: Docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 has unsupported category 'Docs'; expansion manifests only support development-forward categories: code, config, docs, refactor, test"],
    ),
    (
        "manifest category 'a\\u200bb'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: \"a\\u200Bb\"\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 has unsupported category 'a\\u200bb'; expansion manifests only support development-forward categories: code, config, docs, refactor, test"],
    ),
    (
        "manifest tdd on docs",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: true\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 has tdd: true for category 'docs'; TDD is only allowed for: code, config"],
    ),
    (
        "manifest tdd on test",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: test\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: true\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 has tdd: true for category 'test'; TDD is only allowed for: code, config"],
    ),
    (
        "manifest tdd on refactor",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: refactor\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: true\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 has tdd: true for category 'refactor'; TDD is only allowed for: code, config"],
    ),
    (
        "manifest code without a domain",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: code\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 category 'code' requires implementation_domain"],
    ),
    (
        "manifest domain ''",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: code\n  implementation_domain: ''\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 field 'implementation_domain' must be a string"],
    ),
    (
        "manifest domain 5",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: code\n  implementation_domain: 5\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 field 'implementation_domain' must be a string"],
    ),
    (
        "manifest domain 'ops'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: code\n  implementation_domain: ops\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 has unsupported implementation_domain 'ops'; expected one of: backend, frontend, fullstack"],
    ),
    (
        "manifest domain \"it's\"",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: code\n  implementation_domain: it's\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 has unsupported implementation_domain \"it's\"; expected one of: backend, frontend, fullstack"],
    ),
    (
        "manifest agent ''",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- assigned_agent: ''\n  category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 field 'assigned_agent' must be a non-empty string when provided"],
    ),
    (
        "manifest agent 5",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- assigned_agent: 5\n  category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 field 'assigned_agent' must be a non-empty string when provided"],
    ),
    (
        "manifest depends_on 'x'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  depends_on: x\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 field 'depends_on' must be a list of strings"],
    ),
    (
        "manifest depends_on [1]",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  depends_on:\n  - 1\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 field 'depends_on' must be a list of strings"],
    ),
    (
        "manifest depends_on {'a': 1}",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  depends_on:\n    a: 1\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 field 'depends_on' must be a list of strings"],
    ),
    (
        "manifest labels 'x'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - x\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry for section 'A1' missing covers label 'covers:task-1:A1:A1.1'"],
    ),
    (
        "manifest labels [1]",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - 1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 1 field 'labels' must be a list of strings"],
    ),
    (
        "manifest labels {'a': 1}",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - a\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry for section 'A1' missing covers label 'covers:task-1:A1:A1.1'"],
    ),
    (
        "orphan entry",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A9\n  task_type: task\n  tdd: false\n  title: it's\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry \"it's\" references unknown deliverable section 'A9' (orphan)"],
    ),
    (
        "self dependency",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  depends_on:\n  - A1\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry source_section='A1' cannot depend on itself"],
    ),
    (
        "unknown dependency",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  depends_on:\n  - A7\n  - it's\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry source_section='A1' depends on 'A7', which has no manifest entry; line 10: manifest entry source_section='A1' depends on \"it's\", which has no manifest entry"],
    ),
    (
        "section without an entry",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### A2 Work\nkind: deliverable\n**Acceptance:**\n- A2.1 - file: b\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 8: deliverable section 'A2' has no manifest entry"],
    ),
    (
        "section with two entries",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deliverable section 'A1' has multiple manifest entries (2)"],
    ),
    (
        "section with three entries",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deliverable section 'A1' has multiple manifest entries (3)"],
    ),
    (
        "unexpected label",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  - covers:task-1:A1:A9.9\n  - other\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: say \"hi\"\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 'say \"hi\"' covers label 'covers:task-1:A1:A9.9' does not match any acceptance item in section 'A1'"],
    ),
    (
        "missing label",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels: []\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry for section 'A1' missing covers label 'covers:task-1:A1:A1.1'"],
    ),
    (
        "label for another plan",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-2:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 'Do it' covers label 'covers:task-2:A1:A1.1' does not match any acceptance item in section 'A1'; line 10: manifest entry for section 'A1' missing covers label 'covers:task-1:A1:A1.1'"],
    ),
    (
        "cycle",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  depends_on:\n  - y\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: x\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  depends_on:\n  - x\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: y\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 'Do it' references unknown deliverable section 'x' (orphan); line 10: manifest entry 'Do it' references unknown deliverable section 'y' (orphan); line 10: manifest dependency cycle detected: x -> y -> x"],
    ),
    (
        "E3: three missing labels keep the item order",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n- A1.2 - file: b\n- A1.3 - file: c\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels: []\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 12: manifest entry for section 'A1' missing covers label 'covers:task-1:A1:A1.1'; line 12: manifest entry for section 'A1' missing covers label 'covers:task-1:A1:A1.2'; line 12: manifest entry for section 'A1' missing covers label 'covers:task-1:A1:A1.3'"],
    ),
    (
        "errors of every stage in one plan",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n## Notes\ntext\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 : file: a\n### A2 Work\ntext\n### D1 Later\nkind: deferred\ntext\n**Acceptance:**\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### A3 Work\nkind: deliverable\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- x\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  validation_criteria: Check it\n```\n## Tail\n```text\n",
        &["Plan file is not contract-conforming: plan.md: line 43: unclosed fence opened at line 43; line 4: non-canonical heading missing kind: framing; line 9: malformed acceptance item 'A1.1'; expected separator ' - ' or ' — '; line 8: deliverable section 'A1' has no acceptance items; line 10: missing kind: front-matter; line 12: deferred section missing YAML deferral object; line 15: section 'D1' with kind 'deferred' must not contain an **Acceptance:** block; line 16: duplicate section ID 'A1'; line 20: deliverable section 'A3' missing **Acceptance:** block; line 42: non-canonical heading missing kind: framing; line 24: manifest entry 2 must be a mapping; line 24: manifest entry 3 missing fields: title; line 20: deliverable section 'A3' has no manifest entry; line 24: manifest entry 'Do it' covers label 'covers:task-1:A1:A1.1' does not match any acceptance item in section 'A1'"],
    ),
    (
        "outline error after a section error",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n### A2 Work\n### A3 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: plan.md: line 6: deliverable section 'A1' has no acceptance items; line 7: missing kind: front-matter; line 10: deliverable section 'A3' has no acceptance items"],
    ),
    (
        "path '/abs/plans/x.md'",
        "/abs/plans/x.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: /abs/plans/x.md"],
    ),
    (
        "path '/abs/plans/x.md' in a parse error",
        "/abs/plans/x.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: /abs/plans/x.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "path './a//b/./c.md'",
        "./a//b/./c.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: a/b/c.md"],
    ),
    (
        "path './a//b/./c.md' in a parse error",
        "./a//b/./c.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: a/b/c.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "path 'a/../b.md'",
        "a/../b.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: a/../b.md"],
    ),
    (
        "path 'a/../b.md' in a parse error",
        "a/../b.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: a/../b.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "path 'a/b/'",
        "a/b/",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: a/b"],
    ),
    (
        "path 'a/b/' in a parse error",
        "a/b/",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: a/b: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "path '//net/x.md'",
        "//net/x.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: //net/x.md"],
    ),
    (
        "path '//net/x.md' in a parse error",
        "//net/x.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: //net/x.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "path '///three/x.md'",
        "///three/x.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: /three/x.md"],
    ),
    (
        "path '///three/x.md' in a parse error",
        "///three/x.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: /three/x.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "path 'with space.md'",
        "with space.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: with space.md"],
    ),
    (
        "path 'with space.md' in a parse error",
        "with space.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: with space.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "path \"it's.md\"",
        "it's.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: it's.md"],
    ),
    (
        "path \"it's.md\" in a parse error",
        "it's.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: it's.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "path ''",
        "",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: ."],
    ),
    (
        "path '' in a parse error",
        "",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: .: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "path '.'",
        ".",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: ."],
    ),
    (
        "path '.' in a parse error",
        ".",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: .: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "path '/'",
        "/",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: /"],
    ),
    (
        "path '/' in a parse error",
        "/",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: /: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "path '\\xe9.md'",
        "é.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: é.md"],
    ),
    (
        "path '\\xe9.md' in a parse error",
        "é.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: é.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "E1: path with '\\x1b'",
        "a\u{1b}b.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: a\\x1bb.md"],
    ),
    (
        "E1: parse error path with '\\x1b'",
        "a\u{1b}b.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: a\\x1bb.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "E1: cycle with '\\x1b'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  depends_on:\n  - y\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: \"x\\e\"\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  depends_on:\n  - \"x\\e\"\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: y\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 'Do it' references unknown deliverable section 'x\\x1b' (orphan); line 10: manifest entry 'Do it' references unknown deliverable section 'y' (orphan); line 10: manifest dependency cycle detected: x\\x1b -> y -> x\\x1b"],
    ),
    (
        "E1: path with '\\x85'",
        "a\u{85}b.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: a\\x85b.md"],
    ),
    (
        "E1: parse error path with '\\x85'",
        "a\u{85}b.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: a\\x85b.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "E1: cycle with '\\x85'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  depends_on:\n  - y\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: \"x\\N\"\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  depends_on:\n  - \"x\\N\"\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: y\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 'Do it' references unknown deliverable section 'x\\x85' (orphan); line 10: manifest entry 'Do it' references unknown deliverable section 'y' (orphan); line 10: manifest dependency cycle detected: x\\x85 -> y -> x\\x85"],
    ),
    (
        "E1: path with '\\u202e'",
        "a\u{202e}b.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: a\\u202eb.md"],
    ),
    (
        "E1: parse error path with '\\u202e'",
        "a\u{202e}b.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: a\\u202eb.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "E1: cycle with '\\u202e'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  depends_on:\n  - y\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: \"x\\u202E\"\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  depends_on:\n  - \"x\\u202E\"\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: y\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 'Do it' references unknown deliverable section 'x\\u202e' (orphan); line 10: manifest entry 'Do it' references unknown deliverable section 'y' (orphan); line 10: manifest dependency cycle detected: x\\u202e -> y -> x\\u202e"],
    ),
    (
        "E1: path with '\\u200b'",
        "a\u{200b}b.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: a\\u200bb.md"],
    ),
    (
        "E1: parse error path with '\\u200b'",
        "a\u{200b}b.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: a\\u200bb.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "E1: cycle with '\\u200b'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  depends_on:\n  - y\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: \"x\\u200B\"\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  depends_on:\n  - \"x\\u200B\"\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: y\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 'Do it' references unknown deliverable section 'x\\u200b' (orphan); line 10: manifest entry 'Do it' references unknown deliverable section 'y' (orphan); line 10: manifest dependency cycle detected: x\\u200b -> y -> x\\u200b"],
    ),
    (
        "E1: path with '\\u2028'",
        "a\u{2028}b.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: a\\u2028b.md"],
    ),
    (
        "E1: parse error path with '\\u2028'",
        "a\u{2028}b.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: a\\u2028b.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "E1: cycle with '\\u2028'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  depends_on:\n  - y\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: \"x\\L\"\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  depends_on:\n  - \"x\\L\"\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: y\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 'Do it' references unknown deliverable section 'x\\u2028' (orphan); line 10: manifest entry 'Do it' references unknown deliverable section 'y' (orphan); line 10: manifest dependency cycle detected: x\\u2028 -> y -> x\\u2028"],
    ),
    (
        "E1: path with '\\U000e0041'",
        "a\u{e0041}b.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: a\\U000e0041b.md"],
    ),
    (
        "E1: parse error path with '\\U000e0041'",
        "a\u{e0041}b.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n",
        &["Plan file is not contract-conforming: a\\U000e0041b.md: line 6: deliverable section 'A1' has no acceptance items"],
    ),
    (
        "E1: cycle with '\\U000e0041'",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\n- category: docs\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: A1\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  depends_on:\n  - y\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: \"x\\U000E0041\"\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n- category: docs\n  depends_on:\n  - \"x\\U000E0041\"\n  labels:\n  - covers:task-1:A1:A1.1\n  source_section: y\n  task_type: task\n  tdd: false\n  title: Do it\n  validation_criteria: Check it\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: manifest entry 'Do it' references unknown deliverable section 'x\\U000e0041' (orphan); line 10: manifest entry 'Do it' references unknown deliverable section 'y' (orphan); line 10: manifest dependency cycle detected: x\\U000e0041 -> y -> x\\U000e0041"],
    ),
    (
        "E1: path with a tab and a line feed",
        "a\u{9}b\nc.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: a\\tb\\nc.md"],
    ),
    (
        "E1: path with a soft hyphen and a no-break space",
        "a\u{ad}b\u{a0}c.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: a\\xadb\\xa0c.md"],
    ),
    (
        "E1: path with a backslash and an escape",
        "a\\x1b\u{1b}.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n",
        &["Plan file has no kind: deliverable sections: a\\x1b\\x1b.md"],
    ),
    (
        "E2: invalid manifest yaml",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n## M1 Manifest\nkind: manifest\n```yaml\nkey: [marker-text-7731\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: invalid manifest YAML"],
    ),
    (
        "E2: invalid deferred yaml",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\nkey: [marker-text-7731\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: invalid deferred YAML"],
    ),
    (
        "E4: list owner",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: [team], original_acceptance_items: [A7.3]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML field 'owner' must be a scalar"],
    ),
    (
        "E4: mapping reason",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: {a: 1}, owner: team, original_acceptance_items: [A7.3]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML field 'reason' must be a scalar"],
    ),
    (
        "deferral with an empty list owner",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: [], original_acceptance_items: [A7.3]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML missing fields: owner"],
    ),
    (
        "deferral with an empty mapping for the items",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: {}}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML missing fields: original_acceptance_items"],
    ),
    (
        "deferral with empty collections",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: {}, reason: [], owner: {}, original_acceptance_items: []}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML missing fields: task_ref, reason, owner, original_acceptance_items"],
    ),
    (
        "deferral with a mapping reason and bad items",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', reason: {a: 1}, owner: team, original_acceptance_items: [nope]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: acceptance item ID 'nope' does not match the dotted-ID grammar"],
    ),
    (
        "deferral with a list owner and a missing reason",
        "plan.md",
        b"**Plan ID:** task-1\n## P1 Setup\nkind: framing\n### A1 Work\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/a.py\n### D1 Later\nkind: deferred\n```yaml\ndeferral: {task_ref: '#12', owner: [team], original_acceptance_items: [A7.3]}\n```\n",
        &["Plan file is not contract-conforming: plan.md: line 10: deferred YAML missing fields: reason"],
    ),
];

/// Refused `delete-lines` entries and Python's message for each.
const QUOTED_IN_LINT: &[(&str, &str)] = &[
    (
        "- `../\\ \u{9}\n\u{d}\u{1b}\u{7f}\u{85}\u{a0}\u{ad}\u{200b}\u{202e}\u{2028}\u{3000}\u{e000}\u{e0041}é😀::*` — operation: delete-lines — base-blob: 0000000000000000000000000000000000000000 — lines: 3 — scope-reason: x",
        "path '../\\\\ \\t\\n\\r\\x1b\\x7f\\x85\\xa0\\xad\\u200b\\u202e\\u2028\\u3000\\ue000\\U000e0041é😀' is not a canonical repository-relative path",
    ),
    (
        "- `../'\\ \u{9}\n\u{d}\u{1b}\u{7f}\u{85}\u{a0}\u{ad}\u{200b}\u{202e}\u{2028}\u{3000}\u{e000}\u{e0041}é😀::*` — operation: delete-lines — base-blob: 0000000000000000000000000000000000000000 — lines: 3 — scope-reason: x",
        "path \"../'\\\\ \\t\\n\\r\\x1b\\x7f\\x85\\xa0\\xad\\u200b\\u202e\\u2028\\u3000\\ue000\\U000e0041é😀\" is not a canonical repository-relative path",
    ),
    (
        "- `../\"\\ \u{9}\n\u{d}\u{1b}\u{7f}\u{85}\u{a0}\u{ad}\u{200b}\u{202e}\u{2028}\u{3000}\u{e000}\u{e0041}é😀::*` — operation: delete-lines — base-blob: 0000000000000000000000000000000000000000 — lines: 3 — scope-reason: x",
        "path '../\"\\\\ \\t\\n\\r\\x1b\\x7f\\x85\\xa0\\xad\\u200b\\u202e\\u2028\\u3000\\ue000\\U000e0041é😀' is not a canonical repository-relative path",
    ),
    (
        "- `../'\"\\ \u{9}\n\u{d}\u{1b}\u{7f}\u{85}\u{a0}\u{ad}\u{200b}\u{202e}\u{2028}\u{3000}\u{e000}\u{e0041}é😀::*` — operation: delete-lines — base-blob: 0000000000000000000000000000000000000000 — lines: 3 — scope-reason: x",
        "path '../\\'\"\\\\ \\t\\n\\r\\x1b\\x7f\\x85\\xa0\\xad\\u200b\\u202e\\u2028\\u3000\\ue000\\U000e0041é😀' is not a canonical repository-relative path",
    ),
];
