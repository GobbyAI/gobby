//! Parity cases for the consumers-unchanged lint. Every expected value is the output of
//! Python's `gobby.plans.semantic_lint.collect_unchanged_consumers` for the same plan and the
//! same consumer tree. The one Rust-only case is named difference 1 (a NUL byte in a path).
#![cfg(unix)]

use std::path::Path;

use gobby_plans::{
    document::{PlanKind, PlanSection, collect_section_outline, decode_plan},
    semantic_lint::{SemanticLintDetails, SemanticLintIssue, collect_unchanged_consumers},
};

enum Node {
    File,
    Dir,
    Link(&'static str),
}

/// The consumer tree, relative to the repository root; `../outside.py` exists beside it.
const TREE: &[(&str, Node)] = &[
    ("src/caller.py", Node::File),
    ("src/other.py", Node::File),
    ("src/\u{fc}n\u{ef}.py", Node::File),
    ("docs/guide.md", Node::File),
    ("src/dir", Node::Dir),
    ("inner.py", Node::Link("src/caller.py")),
    ("escape.py", Node::Link("../outside.py")),
    ("loop_a", Node::Link("loop_b")),
    ("loop_b", Node::Link("loop_a")),
];

fn build_tree(base: &Path) -> std::path::PathBuf {
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).expect("repo dir");
    std::fs::write(base.join("outside.py"), "x\n").expect("outside file");
    for (rel, node) in TREE {
        let path = repo.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("parent dir");
        match node {
            Node::File => std::fs::write(&path, "x\n").expect("file"),
            Node::Dir => std::fs::create_dir(&path).expect("dir"),
            Node::Link(target) => std::os::unix::fs::symlink(target, &path).expect("link"),
        }
    }
    repo
}

fn issue(section_id: &str, message: &str) -> SemanticLintIssue {
    SemanticLintIssue {
        code: "consumers-unchanged",
        section_id: section_id.to_owned(),
        message: message.to_owned(),
        line: None,
        details: SemanticLintDetails::ConsumersUnchanged,
    }
}

type Inventories = Vec<(String, Vec<String>)>;

fn inventories(rows: &[(&str, &[&str])]) -> Inventories {
    rows.iter()
        .map(|(id, paths)| {
            (
                (*id).to_owned(),
                paths.iter().map(|p| (*p).to_owned()).collect(),
            )
        })
        .collect()
}

struct Case {
    name: &'static str,
    text: String,
    root: bool,
    inventories: Inventories,
    issues: Vec<SemanticLintIssue>,
}

#[allow(clippy::too_many_lines)]
fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "valid_dash",
            text: "> **Plan ID:** valid_dash\n\n# Pair 22 valid_dash\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n- `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &["src/caller.py"])]),
            issues: vec![
            ],
        },
        Case {
            name: "valid_star_unicode_separators",
            text: "> **Plan ID:** valid_star_unicode_separators\n\n# Pair 22 valid_star_unicode_separators\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n*\u{3000}`src/caller.py`\u{1f}\u{2014}\u{a0}no-edit-reason: fine\n- `src/\u{fc}n\u{ef}.py` \u{2014} no-edit-reason: \u{e9}t\u{e9}\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &["src/caller.py", "src/\u{fc}n\u{ef}.py"])]),
            issues: vec![
            ],
        },
        Case {
            name: "several_entries_and_continuation",
            text: "> **Plan ID:** several_entries_and_continuation\n\n# Pair 22 several_entries_and_continuation\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n- `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n- `src/other.py` \u{2014} no-edit-reason: the existing call already fits\n  a wrapped continuation\n- `docs/guide.md` \u{2014} no-edit-reason: the existing call already fits\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &["src/caller.py", "src/other.py"])]),
            issues: vec![
            ],
        },
        Case {
            name: "declared_without_entries",
            text: "> **Plan ID:** declared_without_entries\n\n# Pair 22 declared_without_entries\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &[])]),
            issues: vec![
                issue("1.1", "Use - `path/to/file` \u{2014} no-edit-reason: <nonempty reason>"),
            ],
        },
        Case {
            name: "header_content_on_same_line",
            text: "> **Plan ID:** header_content_on_same_line\n\n# Pair 22 header_content_on_same_line\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged: - `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n- `src/other.py` \u{2014} no-edit-reason: x\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged: see below\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &["src/caller.py", "src/other.py"]), ("1.2", &[])]),
            issues: vec![
                issue("1.2", "Use - `path/to/file` \u{2014} no-edit-reason: <nonempty reason>"),
            ],
        },
        Case {
            name: "format_errors",
            text: "> **Plan ID:** format_errors\n\n# Pair 22 format_errors\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n- `src/caller.py` - no-edit-reason: hyphen\n- `src/caller.py` \u{2014} no-edit-reason:\n- `src/caller.py` \u{2014} no-edit-reason:  \u{2003}\n- `src/caller.py`\u{2014}no-edit-reason: tight\n- `` \u{2014} no-edit-reason: empty\n+ `src/caller.py` \u{2014} no-edit-reason: plus bullet\n-`src/caller.py` \u{2014} no-edit-reason: no space\n- src/caller.py \u{2014} no-edit-reason: no backticks\n- `src/caller.py` \u{2014} No-Edit-Reason: case\n- `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &["src/caller.py"])]),
            issues: vec![
                issue("1.1", "Use - `path/to/file` \u{2014} no-edit-reason: <nonempty reason>"),
                issue("1.1", "Use - `path/to/file` \u{2014} no-edit-reason: <nonempty reason>"),
                issue("1.1", "Use - `path/to/file` \u{2014} no-edit-reason: <nonempty reason>"),
                issue("1.1", "Use - `path/to/file` \u{2014} no-edit-reason: <nonempty reason>"),
                issue("1.1", "Use - `path/to/file` \u{2014} no-edit-reason: <nonempty reason>"),
                issue("1.1", "Use - `path/to/file` \u{2014} no-edit-reason: <nonempty reason>"),
                issue("1.1", "Use - `path/to/file` \u{2014} no-edit-reason: <nonempty reason>"),
                issue("1.1", "Use - `path/to/file` \u{2014} no-edit-reason: <nonempty reason>"),
                issue("1.1", "Use - `path/to/file` \u{2014} no-edit-reason: <nonempty reason>"),
            ],
        },
        Case {
            name: "invalid_paths",
            text: "> **Plan ID:** invalid_paths\n\n# Pair 22 invalid_paths\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n- ` src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n- `src/caller.py ` \u{2014} no-edit-reason: the existing call already fits\n- `src/caller.py\u{2003}` \u{2014} no-edit-reason: the existing call already fits\n- `src\\caller.py` \u{2014} no-edit-reason: the existing call already fits\n- `src:caller.py` \u{2014} no-edit-reason: the existing call already fits\n- `src/*.py` \u{2014} no-edit-reason: the existing call already fits\n- `src/?.py` \u{2014} no-edit-reason: the existing call already fits\n- `src/[a].py` \u{2014} no-edit-reason: the existing call already fits\n- `src/a].py` \u{2014} no-edit-reason: the existing call already fits\n- `src/a#b.py` \u{2014} no-edit-reason: the existing call already fits\n- `./src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n- `src/../src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n- `src//caller.py` \u{2014} no-edit-reason: the existing call already fits\n- `/src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n- `src/` \u{2014} no-edit-reason: the existing call already fits\n- `~/caller.py` \u{2014} no-edit-reason: the existing call already fits\n- `.` \u{2014} no-edit-reason: the existing call already fits\n- `..` \u{2014} no-edit-reason: the existing call already fits\n- `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &["src/caller.py"])]),
            issues: vec![
                issue("1.1", "Invalid repository-relative file path ` src/caller.py`"),
                issue("1.1", "Invalid repository-relative file path `src/caller.py `"),
                issue("1.1", "Invalid repository-relative file path `src/caller.py\u{2003}`"),
                issue("1.1", "Invalid repository-relative file path `src\\caller.py`"),
                issue("1.1", "Invalid repository-relative file path `src:caller.py`"),
                issue("1.1", "Invalid repository-relative file path `src/*.py`"),
                issue("1.1", "Invalid repository-relative file path `src/?.py`"),
                issue("1.1", "Invalid repository-relative file path `src/[a].py`"),
                issue("1.1", "Invalid repository-relative file path `src/a].py`"),
                issue("1.1", "Invalid repository-relative file path `src/a#b.py`"),
                issue("1.1", "Invalid repository-relative file path `./src/caller.py`"),
                issue("1.1", "Invalid repository-relative file path `src/../src/caller.py`"),
                issue("1.1", "Invalid repository-relative file path `src//caller.py`"),
                issue("1.1", "Invalid repository-relative file path `/src/caller.py`"),
                issue("1.1", "Invalid repository-relative file path `src/`"),
                issue("1.1", "Invalid repository-relative file path `~/caller.py`"),
                issue("1.1", "Invalid repository-relative file path `.`"),
                issue("1.1", "Invalid repository-relative file path `..`"),
            ],
        },
        Case {
            name: "edit_target_conflicts",
            text: "> **Plan ID:** edit_target_conflicts\n\n# Pair 22 edit_target_conflicts\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n- `src/edited.py` \u{2014} no-edit-reason: the existing call already fits\n- `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/other.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n- `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n### 1.3 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/third.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n- `src/other.py` \u{2014} no-edit-reason: the existing call already fits\n\n**Acceptance:**\n- 1.3.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &["src/caller.py"]), ("1.2", &["src/caller.py"]), ("1.3", &[])]),
            issues: vec![
                issue("1.1", "`src/edited.py` conflicts with an edit Target in this plan"),
                issue("1.3", "`src/other.py` conflicts with an edit Target in this plan"),
            ],
        },
        Case {
            name: "no_project_root",
            text: "> **Plan ID:** no_project_root\n\n# Pair 22 no_project_root\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n- `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n- `src/missing.py` \u{2014} no-edit-reason: the existing call already fits\n- `../x.py` \u{2014} no-edit-reason: the existing call already fits\n- `src/edited.py` \u{2014} no-edit-reason: the existing call already fits\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: false,
            inventories: inventories(&[("1.1", &[])]),
            issues: vec![
                issue("1.1", "Cannot verify existing consumer `src/caller.py` without a project root"),
                issue("1.1", "Cannot verify existing consumer `src/missing.py` without a project root"),
                issue("1.1", "Invalid repository-relative file path `../x.py`"),
                issue("1.1", "`src/edited.py` conflicts with an edit Target in this plan"),
            ],
        },
        Case {
            name: "filesystem_checks",
            text: "> **Plan ID:** filesystem_checks\n\n# Pair 22 filesystem_checks\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n- `src/missing.py` \u{2014} no-edit-reason: the existing call already fits\n- `src/dir` \u{2014} no-edit-reason: the existing call already fits\n- `escape.py` \u{2014} no-edit-reason: the existing call already fits\n- `inner.py` \u{2014} no-edit-reason: the existing call already fits\n- `loop_a` \u{2014} no-edit-reason: the existing call already fits\n- `llllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllll.py` \u{2014} no-edit-reason: the existing call already fits\n- `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &["inner.py", "src/caller.py"])]),
            issues: vec![
                issue("1.1", "Consumer `src/missing.py` must be an existing file inside the repository"),
                issue("1.1", "Consumer `src/dir` must be an existing file inside the repository"),
                issue("1.1", "Consumer `escape.py` must be an existing file inside the repository"),
                issue("1.1", "Consumer `loop_a` must be an existing file inside the repository"),
                issue("1.1", "Consumer `llllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllllll.py` must be an existing file inside the repository"),
            ],
        },
        Case {
            name: "fenced_block_ignored",
            text: "> **Plan ID:** fenced_block_ignored\n\n# Pair 22 fenced_block_ignored\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\n```text\nConsumers unchanged:\n- `nope` \u{2014} bad\n```\n\nConsumers unchanged:\n- `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &["src/caller.py"])]),
            issues: vec![
            ],
        },
        Case {
            name: "after_acceptance_ignored",
            text: "> **Plan ID:** after_acceptance_ignored\n\n# Pair 22 after_acceptance_ignored\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n- `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\nConsumers unchanged:\n- `src/missing.py` \u{2014} no-edit-reason: x\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &["src/caller.py"])]),
            issues: vec![
            ],
        },
        Case {
            name: "blank_line_ends_block",
            text: "> **Plan ID:** blank_line_ends_block\n\n# Pair 22 blank_line_ends_block\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n- `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n\n- `src/missing.py` \u{2014} no-edit-reason: x\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &["src/caller.py"])]),
            issues: vec![
            ],
        },
        Case {
            name: "two_blocks_one_section",
            text: "> **Plan ID:** two_blocks_one_section\n\n# Pair 22 two_blocks_one_section\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n- `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n\nMore prose.\n\nConsumers unchanged:\n- `src/other.py` \u{2014} no-edit-reason: the existing call already fits\n- `bad` x\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &["src/caller.py", "src/other.py"])]),
            issues: vec![
                issue("1.1", "Use - `path/to/file` \u{2014} no-edit-reason: <nonempty reason>"),
            ],
        },
        Case {
            name: "non_deliverable_skipped",
            text: "> **Plan ID:** non_deliverable_skipped\n\n# Pair 22 non_deliverable_skipped\n\n## P1: Work\n`kind: framing`\n\nConsumers unchanged:\n- `src/missing.py` \u{2014} no-edit-reason: x\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n- `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &["src/caller.py"]), ("1.2", &[])]),
            issues: vec![
            ],
        },
        Case {
            name: "indented_header_and_entries",
            text: "> **Plan ID:** indented_header_and_entries\n\n# Pair 22 indented_header_and_entries\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/edited.py::item`\n\nImplement the owner.\n\n  Consumers unchanged:\n   - `src/caller.py` \u{2014} no-edit-reason: the existing call already fits\n\t- `src/other.py` \u{2014} no-edit-reason: the existing call already fits\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n".to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &["src/caller.py", "src/other.py"])]),
            issues: vec![
            ],
        },
        // Named difference 1: Python's resolve() raises ValueError on a NUL byte and the lint
        // crashes; Rust reports the entry as not an existing file. Both fail closed.
        Case {
            name: "nul_byte_rust_only",
            text: "> **Plan ID:** nul\n\n# Pair 22 nul\n\n## P1: Work\n`kind: framing`\n\n\
                   ### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n\
                   - `src/edited.py::item`\n\nConsumers unchanged:\n\
                   - `src/caller.py\u{0}` \u{2014} no-edit-reason: nul\n\n**Acceptance:**\n\
                   - 1.1.1 - Owner is complete. behavior: owner works.\n"
                .to_owned(),
            root: true,
            inventories: inventories(&[("1.1", &[])]),
            issues: vec![issue(
                "1.1",
                "Consumer `src/caller.py\u{0}` must be an existing file inside the repository",
            )],
        },
    ]
}

/// 17 cases; every failing case is reported by name.
#[test]
fn consumers_unchanged_matches_python() {
    let base = tempfile::tempdir().expect("tempdir");
    let repo = build_tree(base.path());
    let mut failures = Vec::new();
    let mut failed_cases = Vec::new();
    let all = cases();
    let count = all.len();
    for case in all {
        let source = decode_plan(case.text.as_bytes()).expect("fixture is UTF-8");
        let outline = collect_section_outline(&source.lines, PlanKind::Implementation);
        let root = case.root.then_some(repo.as_path());
        let (actual_inventories, actual_issues) =
            collect_unchanged_consumers(&source.lines, &outline.sections, root);
        let actual_inventories: Inventories = actual_inventories
            .into_iter()
            .map(|(id, paths)| (id, paths.into_iter().collect()))
            .collect();
        if actual_inventories != case.inventories || actual_issues != case.issues {
            failed_cases.push(case.name);
        }
        if actual_inventories != case.inventories {
            failures.push(format!(
                "{}: inventories\n  expected {:?}\n  actual   {:?}",
                case.name, case.inventories, actual_inventories
            ));
        }
        if actual_issues != case.issues {
            failures.push(format!(
                "{}: issues\n  expected {:#?}\n  actual   {:#?}",
                case.name, case.issues, actual_issues
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {count} cases failed ({}):\n{}",
        failed_cases.len(),
        failed_cases.join(", "),
        failures.join("\n")
    );
}

/// Python's `Path("")` is the current directory; the nextest cwd is the package root.
#[test]
fn empty_root_is_the_current_directory() {
    let text = "> **Plan ID:** cwd\n\n# Pair 22 cwd\n\n## P1: Work\n`kind: framing`\n\n\
                ### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n\
                - `src/edited.py::item`\n\nConsumers unchanged:\n\
                - `Cargo.toml` \u{2014} no-edit-reason: manifest\n\n**Acceptance:**\n\
                - 1.1.1 - Owner is complete. behavior: owner works.\n";
    let source = decode_plan(text.as_bytes()).expect("fixture is UTF-8");
    let outline = collect_section_outline(&source.lines, PlanKind::Implementation);
    let (inventories, issues) =
        collect_unchanged_consumers(&source.lines, &outline.sections, Some(Path::new("")));
    assert_eq!(issues, vec![]);
    assert_eq!(
        inventories
            .get("1.1")
            .map(|paths| paths.iter().cloned().collect::<Vec<_>>()),
        Some(vec!["Cargo.toml".to_owned()])
    );
}

/// Two deliverables sharing an id, which neither parser emits (Python refuses the plan; the Rust
/// outline drops the second heading), so the second section's id is rewritten after parsing.
/// Python's dict keeps the last inventory and its issues accumulate in order; the expected
/// values are Python's output for the same rewrite (session-23387/pair22_dup.py).
#[test]
fn duplicate_section_id_keeps_last_inventory() {
    fn deliverable(section_id: &str, paths: [&str; 2]) -> String {
        let entries: String = paths
            .iter()
            .map(|path| {
                format!("- `{path}` \u{2014} no-edit-reason: the existing call already fits\n")
            })
            .collect();
        format!(
            "### {section_id} Owner [category: code]\n`kind: deliverable`\n\nTargets:\n\
             - `src/edited.py::item`\n\nImplement the owner.\n\nConsumers unchanged:\n{entries}\n\
             **Acceptance:**\n- {section_id}.1 - Owner is complete. behavior: owner works.\n\n"
        )
    }
    let base = tempfile::tempdir().expect("tempdir");
    let repo = base.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).expect("src dir");
    for name in ["caller.py", "other.py"] {
        std::fs::write(repo.join("src").join(name), "x\n").expect("file");
    }
    let text = format!(
        "> **Plan ID:** dup\n\n# Pair 22 dup\n\n## P1: Work\n`kind: framing`\n\n{}{}",
        deliverable("1.1", ["src/caller.py", "src/missing.py"]),
        deliverable("1.2", ["src/other.py", "src/gone.py"]),
    );
    let source = decode_plan(text.as_bytes()).expect("fixture is UTF-8");
    let outline = collect_section_outline(&source.lines, PlanKind::Implementation);
    let sections: Vec<PlanSection<'_>> = outline
        .sections
        .iter()
        .map(|section| PlanSection {
            section_id: if section.section_id == "1.2" {
                "1.1"
            } else {
                section.section_id
            },
            parent_id: section.parent_id,
            heading_level: section.heading_level,
            title: section.title,
            kind: section.kind,
            source_span: section.source_span,
        })
        .collect();
    let (inventories, issues) = collect_unchanged_consumers(&source.lines, &sections, Some(&repo));
    let inventories: Inventories = inventories
        .into_iter()
        .map(|(id, paths)| (id, paths.into_iter().collect()))
        .collect();
    assert_eq!(
        inventories,
        vec![("1.1".to_owned(), vec!["src/other.py".to_owned()])]
    );
    assert_eq!(
        issues,
        vec![
            issue(
                "1.1",
                "Consumer `src/missing.py` must be an existing file inside the repository"
            ),
            issue(
                "1.1",
                "Consumer `src/gone.py` must be an existing file inside the repository"
            ),
        ]
    );
}
