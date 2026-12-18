//! Parity cases for the pure-text semantic lint rules. Every expected value is the output
//! of Python's `gobby.plans.semantic_lint` for the same input.

use std::collections::BTreeSet;

use gobby_plans::{
    document::{
        PlanKind, PlanSectionKind, collect_section_details, collect_section_outline, decode_plan,
    },
    semantic_lint::{
        SemanticLintDetails, SemanticLintIssue, SemanticLintResult,
        collect_description_target_inventory, collect_strict_target_inventory,
        collect_target_inventory, description_target_lines, find_file_paths_in_text,
        find_target_paths_in_text, lint_table_row_decomposition, lint_target_coverage,
        normalize_file_path, normalize_target_path, section_body_lines, target_block_lines,
        unchanged_block_lines,
    },
};

struct Case {
    name: &'static str,
    text: &'static str,
    inventory: &'static [&'static str],
    strict: &'static [&'static str],
    block: &'static [&'static str],
    unchanged: &'static [&'static str],
    body_all: &'static [&'static str],
    body_default: &'static [&'static str],
    issues: Vec<(&'static str, SemanticLintDetails)>,
}

fn coverage(missing: &[&str], targets: &[&str]) -> SemanticLintDetails {
    SemanticLintDetails::TargetCoverage {
        missing_paths: missing.iter().map(|path| (*path).to_owned()).collect(),
        targets: targets.iter().map(|path| (*path).to_owned()).collect(),
    }
}

fn table(
    table_data_rows: usize,
    acceptance_items: usize,
    missing_rows: usize,
) -> SemanticLintDetails {
    SemanticLintDetails::TableRowDecomposition {
        table_data_rows,
        acceptance_items,
        missing_rows,
    }
}

fn set(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "complete_inventory",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/app.py`\n- `tests/test_app.py`\n\nUpdate `src/app.py`.\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n- 1.1.2 - Regression is covered. test: `tests/test_app.py::test_app`.\n",
            inventory: &["src/app.py", "tests/test_app.py"],
            strict: &["src/app.py", "tests/test_app.py"],
            block: &["- `src/app.py`", "- `tests/test_app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Targets:",
                "- `src/app.py`",
                "- `tests/test_app.py`",
                "",
                "Update `src/app.py`.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
                "- 1.1.2 - Regression is covered. test: `tests/test_app.py::test_app`.",
            ],
            body_default: &[
                "",
                "Targets:",
                "- `src/app.py`",
                "- `tests/test_app.py`",
                "",
                "Update `src/app.py`.",
                "",
            ],
            issues: vec![],
        },
        Case {
            name: "missing_body_path",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\nUpdate `src/other.py` from the same section.\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "Update `src/other.py` from the same section.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "Update `src/other.py` from the same section.",
                "",
            ],
            issues: vec![(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/other.py. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                coverage(&["src/other.py"], &["src/app.py"]),
            )],
        },
        Case {
            name: "acceptance_file_path",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\nUpdate app behavior.\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n- 1.1.2 - Helper exists. file: `src/helper.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "Update app behavior.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
                "- 1.1.2 - Helper exists. file: `src/helper.py`.",
            ],
            body_default: &["", "Target: `src/app.py`", "", "Update app behavior.", ""],
            issues: vec![(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/helper.py. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                coverage(&["src/helper.py"], &["src/app.py"]),
            )],
        },
        Case {
            name: "context_path",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\nRead `src/context.py` for the current schema shape, then update the target file.\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "Read `src/context.py` for the current schema shape, then update the target file.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "Read `src/context.py` for the current schema shape, then update the target file.",
                "",
            ],
            issues: vec![],
        },
        Case {
            name: "basename_mention",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/pkg/registry/stages.yaml`\n\nUpdate `stages.yaml` with the new stage row.\n\n**Acceptance:**\n- 1.1.1 - Registry changes. file: `src/pkg/registry/stages.yaml`.\n",
            inventory: &["src/pkg/registry/stages.yaml"],
            strict: &["src/pkg/registry/stages.yaml"],
            block: &["`src/pkg/registry/stages.yaml`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/pkg/registry/stages.yaml`",
                "",
                "Update `stages.yaml` with the new stage row.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - Registry changes. file: `src/pkg/registry/stages.yaml`.",
            ],
            body_default: &[
                "",
                "Target: `src/pkg/registry/stages.yaml`",
                "",
                "Update `stages.yaml` with the new stage row.",
                "",
            ],
            issues: vec![],
        },
        Case {
            name: "dotted_symbol",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\nUpdate hashing via hashlib.sha256 without changing imports.\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "Update hashing via hashlib.sha256 without changing imports.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "Update hashing via hashlib.sha256 without changing imports.",
                "",
            ],
            issues: vec![],
        },
        Case {
            name: "blank_line_block",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTargets:\n\n- `src/app.py`\n\nUpdate `src/app.py`.\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n",
            inventory: &[],
            strict: &[],
            block: &[],
            unchanged: &[],
            body_all: &[
                "",
                "Targets:",
                "",
                "- `src/app.py`",
                "",
                "Update `src/app.py`.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Targets:",
                "",
                "- `src/app.py`",
                "",
                "Update `src/app.py`.",
                "",
            ],
            issues: vec![(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/app.py. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                coverage(&["src/app.py"], &[]),
            )],
        },
        Case {
            name: "bare_extensions",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\nUpdate `src/app.py`; non-test `.ts`, `.tsx`, and `.css` files stay\nunder 1,000 lines, and `web/src/.tsx` is not a file either.\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "Update `src/app.py`; non-test `.ts`, `.tsx`, and `.css` files stay",
                "under 1,000 lines, and `web/src/.tsx` is not a file either.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "Update `src/app.py`; non-test `.ts`, `.tsx`, and `.css` files stay",
                "under 1,000 lines, and `web/src/.tsx` is not a file either.",
                "",
            ],
            issues: vec![],
        },
        Case {
            name: "dotfile",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\nUpdate `.impeccable.md` alongside `src/app.py`.\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "Update `.impeccable.md` alongside `src/app.py`.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "Update `.impeccable.md` alongside `src/app.py`.",
                "",
            ],
            issues: vec![(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: .impeccable.md. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                coverage(&[".impeccable.md"], &["src/app.py"]),
            )],
        },
        Case {
            name: "multiple_blocks",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/app.py`\n- `tests/test_app.py`\n\nAlso keep `docs/app.md` synced.\nTarget: `docs/app.md`\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n- 1.1.2 - Regression is covered. test: `tests/test_app.py::test_app`.\n- 1.1.3 - Docs are updated. file: `docs/app.md`.\n",
            inventory: &["docs/app.md", "src/app.py", "tests/test_app.py"],
            strict: &["docs/app.md", "src/app.py", "tests/test_app.py"],
            block: &["- `src/app.py`", "- `tests/test_app.py`", "`docs/app.md`"],
            unchanged: &[],
            body_all: &[
                "",
                "Targets:",
                "- `src/app.py`",
                "- `tests/test_app.py`",
                "",
                "Also keep `docs/app.md` synced.",
                "Target: `docs/app.md`",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
                "- 1.1.2 - Regression is covered. test: `tests/test_app.py::test_app`.",
                "- 1.1.3 - Docs are updated. file: `docs/app.md`.",
            ],
            body_default: &[
                "",
                "Targets:",
                "- `src/app.py`",
                "- `tests/test_app.py`",
                "",
                "Also keep `docs/app.md` synced.",
                "Target: `docs/app.md`",
                "",
            ],
            issues: vec![],
        },
        Case {
            name: "header_rest_and_bullets",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTargets: `src/app.py`\n- `docs/app.md`\n\nUpdate `src/app.py` and `docs/app.md` together.\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n- 1.1.2 - Docs are updated. file: `docs/app.md`.\n",
            inventory: &["docs/app.md", "src/app.py"],
            strict: &["docs/app.md", "src/app.py"],
            block: &["`src/app.py`", "- `docs/app.md`"],
            unchanged: &[],
            body_all: &[
                "",
                "Targets: `src/app.py`",
                "- `docs/app.md`",
                "",
                "Update `src/app.py` and `docs/app.md` together.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
                "- 1.1.2 - Docs are updated. file: `docs/app.md`.",
            ],
            body_default: &[
                "",
                "Targets: `src/app.py`",
                "- `docs/app.md`",
                "",
                "Update `src/app.py` and `docs/app.md` together.",
                "",
            ],
            issues: vec![],
        },
        Case {
            name: "work_table",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\n| Work |\n| --- |\n| parser |\n| manifest |\n| cli |\n\n**Acceptance:**\n- 1.1.1 - Parser exists. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "| Work |",
                "| --- |",
                "| parser |",
                "| manifest |",
                "| cli |",
                "",
                "**Acceptance:**",
                "- 1.1.1 - Parser exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "| Work |",
                "| --- |",
                "| parser |",
                "| manifest |",
                "| cli |",
                "",
            ],
            issues: vec![(
                "table-row-decomposition: section 1.1: line 8: work-item table data-row count exceeds acceptance-item count (3 rows, 1 acceptance items, missing rows: 2)",
                table(3, 1, 2),
            )],
        },
        Case {
            name: "schema_table",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\n| Column | Type | Description |\n| --- | --- | --- |\n| id | text | Identifier |\n| status | text | Current state |\n\n**Acceptance:**\n- 1.1.1 - Model exists. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "| Column | Type | Description |",
                "| --- | --- | --- |",
                "| id | text | Identifier |",
                "| status | text | Current state |",
                "",
                "**Acceptance:**",
                "- 1.1.1 - Model exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "| Column | Type | Description |",
                "| --- | --- | --- |",
                "| id | text | Identifier |",
                "| status | text | Current state |",
                "",
            ],
            issues: vec![],
        },
        Case {
            name: "line_anchored",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\nUpdate `src/app.py:10-12` for the new behavior.\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py:10`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "Update `src/app.py:10-12` for the new behavior.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py:10`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "Update `src/app.py:10-12` for the new behavior.",
                "",
            ],
            issues: vec![],
        },
        Case {
            name: "wire_verb",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\nWire `src/wiring.py` into the app startup path.\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "Wire `src/wiring.py` into the app startup path.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "Wire `src/wiring.py` into the app startup path.",
                "",
            ],
            issues: vec![(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/wiring.py. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                coverage(&["src/wiring.py"], &["src/app.py"]),
            )],
        },
        Case {
            name: "file_header_table",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\n| File | Change |\n| --- | --- |\n| src/app.py | parser |\n| src/cli.py | command |\n\n**Acceptance:**\n- 1.1.1 - Parser exists. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "| File | Change |",
                "| --- | --- |",
                "| src/app.py | parser |",
                "| src/cli.py | command |",
                "",
                "**Acceptance:**",
                "- 1.1.1 - Parser exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "| File | Change |",
                "| --- | --- |",
                "| src/app.py | parser |",
                "| src/cli.py | command |",
                "",
            ],
            issues: vec![(
                "table-row-decomposition: section 1.1: line 8: work-item table data-row count exceeds acceptance-item count (2 rows, 1 acceptance items, missing rows: 1)",
                table(2, 1, 1),
            )],
        },
        Case {
            name: "mjs_cjs",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/scripts/detect.mjs`\n- `src/scripts/runner.cjs`\n\nUpdate `src/scripts/detect.mjs` and `src/scripts/runner.cjs`.\n\n**Acceptance:**\n- 1.1.1 - Detector behavior exists. file: `src/scripts/detect.mjs`.\n",
            inventory: &["src/scripts/detect.mjs", "src/scripts/runner.cjs"],
            strict: &["src/scripts/detect.mjs", "src/scripts/runner.cjs"],
            block: &["- `src/scripts/detect.mjs`", "- `src/scripts/runner.cjs`"],
            unchanged: &[],
            body_all: &[
                "",
                "Targets:",
                "- `src/scripts/detect.mjs`",
                "- `src/scripts/runner.cjs`",
                "",
                "Update `src/scripts/detect.mjs` and `src/scripts/runner.cjs`.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - Detector behavior exists. file: `src/scripts/detect.mjs`.",
            ],
            body_default: &[
                "",
                "Targets:",
                "- `src/scripts/detect.mjs`",
                "- `src/scripts/runner.cjs`",
                "",
                "Update `src/scripts/detect.mjs` and `src/scripts/runner.cjs`.",
                "",
            ],
            issues: vec![],
        },
        Case {
            name: "mjs_missing",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\nUpdate `src/scripts/detect.mjs` alongside the app.\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "Update `src/scripts/detect.mjs` alongside the app.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "Update `src/scripts/detect.mjs` alongside the app.",
                "",
            ],
            issues: vec![(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/scripts/detect.mjs. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                coverage(&["src/scripts/detect.mjs"], &["src/app.py"]),
            )],
        },
        Case {
            name: "fenced_and_unchanged",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/app.py` \u{2014} scope reason names `src/reason.py`\n- src/plain.rs, src/second.rs\nConsumers unchanged:\n- `src/consumer.py` \u{2014} no-edit-reason: reads only\n\n```text\nTargets:\n- `src/fenced.py`\nUpdate `src/fenced_body.py`.\n```\n\nUpdate src/app.py, then modify lib/tool.ts and refactor `pkg/mod.rs::Thing`.\nSee https://example.com/a.py and edit `#anchor.md`.\n\n**Acceptance:**\n- 1.1.1 - Uses behavior: `src/behave.py` and file: src/bare.go, done.\n- 1.1.2 - Symbol kept. symbol: `src/app.py::run`.\n",
            inventory: &["src/app.py", "src/plain.rs", "src/second.rs"],
            strict: &["src/app.py", "src/plain.rs"],
            block: &[
                "- `src/app.py` \u{2014} scope reason names `src/reason.py`",
                "- src/plain.rs, src/second.rs",
            ],
            unchanged: &["- `src/consumer.py` \u{2014} no-edit-reason: reads only"],
            body_all: &[
                "",
                "Targets:",
                "- `src/app.py` \u{2014} scope reason names `src/reason.py`",
                "- src/plain.rs, src/second.rs",
                "Consumers unchanged:",
                "- `src/consumer.py` \u{2014} no-edit-reason: reads only",
                "",
                "```text",
                "Targets:",
                "- `src/fenced.py`",
                "Update `src/fenced_body.py`.",
                "```",
                "",
                "Update src/app.py, then modify lib/tool.ts and refactor `pkg/mod.rs::Thing`.",
                "See https://example.com/a.py and edit `#anchor.md`.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - Uses behavior: `src/behave.py` and file: src/bare.go, done.",
                "- 1.1.2 - Symbol kept. symbol: `src/app.py::run`.",
            ],
            body_default: &[
                "",
                "Targets:",
                "- `src/app.py` \u{2014} scope reason names `src/reason.py`",
                "- src/plain.rs, src/second.rs",
                "Consumers unchanged:",
                "- `src/consumer.py` \u{2014} no-edit-reason: reads only",
                "",
                "",
                "Update src/app.py, then modify lib/tool.ts and refactor `pkg/mod.rs::Thing`.",
                "See https://example.com/a.py and edit `#anchor.md`.",
                "",
            ],
            issues: vec![(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: anchor.md, lib/tool.ts, pkg/mod.rs, src/behave.py. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                coverage(
                    &["anchor.md", "lib/tool.ts", "pkg/mod.rs", "src/behave.py"],
                    &["src/app.py", "src/plain.rs", "src/second.rs"],
                ),
            )],
        },
        Case {
            name: "unbolded_acceptance_ends_block",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/app.py`\nAcceptance: later\n- `src/after.py`\n\n#not-a-heading line\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["- `src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Targets:",
                "- `src/app.py`",
                "Acceptance: later",
                "- `src/after.py`",
                "",
                "#not-a-heading line",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Targets:",
                "- `src/app.py`",
                "Acceptance: later",
                "- `src/after.py`",
                "",
                "#not-a-heading line",
                "",
            ],
            issues: vec![],
        },
        Case {
            name: "two_tables_and_edges",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\n|| Steps ||\n|:---:|\n| one |\n| two |\n\n| Items | Notes |\n| --- | -- |\n| a | b |\n\n| Task |\n| --- |\n\n| Components |\n|---|\n| x |\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "|| Steps ||",
                "|:---:|",
                "| one |",
                "| two |",
                "",
                "| Items | Notes |",
                "| --- | -- |",
                "| a | b |",
                "",
                "| Task |",
                "| --- |",
                "",
                "| Components |",
                "|---|",
                "| x |",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "|| Steps ||",
                "|:---:|",
                "| one |",
                "| two |",
                "",
                "| Items | Notes |",
                "| --- | -- |",
                "| a | b |",
                "",
                "| Task |",
                "| --- |",
                "",
                "| Components |",
                "|---|",
                "| x |",
                "",
            ],
            issues: vec![(
                "table-row-decomposition: section 1.1: line 8: work-item table data-row count exceeds acceptance-item count (3 rows, 1 acceptance items, missing rows: 2)",
                table(3, 1, 2),
            )],
        },
        Case {
            name: "lookaround_edges",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/app.py`\n\nUpdate a/b@x. and xsrc/b.py and foo.py.bak and v1.2/notes.md then edit -dir/c.py and .hidden/d.rs.\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["- `src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Targets:",
                "- `src/app.py`",
                "",
                "Update a/b@x. and xsrc/b.py and foo.py.bak and v1.2/notes.md then edit -dir/c.py and .hidden/d.rs.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Targets:",
                "- `src/app.py`",
                "",
                "Update a/b@x. and xsrc/b.py and foo.py.bak and v1.2/notes.md then edit -dir/c.py and .hidden/d.rs.",
                "",
            ],
            issues: vec![(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: -dir/c.py, .hidden/d.rs, notes.md, xsrc/b.py. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                coverage(
                    &["-dir/c.py", ".hidden/d.rs", "notes.md", "xsrc/b.py"],
                    &["src/app.py"],
                ),
            )],
        },
        Case {
            name: "dotless_i_verb",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\nW\u{131}re `src/dotless.py` and \u{130}mplement src/dotted.rs then FILE: src/upper.sql.\n\n**Acceptance:**\n- 1.1.1 - Reads f\u{131}le: `src/fold.py`. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "W\u{131}re `src/dotless.py` and \u{130}mplement src/dotted.rs then FILE: src/upper.sql.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - Reads f\u{131}le: `src/fold.py`. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "W\u{131}re `src/dotless.py` and \u{130}mplement src/dotted.rs then FILE: src/upper.sql.",
                "",
            ],
            issues: vec![(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/dotless.py, src/dotted.rs, src/fold.py, src/upper.sql. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                coverage(
                    &[
                        "src/dotless.py",
                        "src/dotted.rs",
                        "src/fold.py",
                        "src/upper.sql",
                    ],
                    &["src/app.py"],
                ),
            )],
        },
        Case {
            name: "unit_separator_space",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTargets:\u{1f}\u{1f}- `src/app.py`\n\u{1f}- `src/sep.py`\u{1f}\n\nUpdate `src/app.py`.\n\n**Acceptance:**\n- 1.1.1 - App behavior exists. file: `src/app.py`.\n",
            inventory: &["src/app.py", "src/sep.py"],
            strict: &["src/app.py", "src/sep.py"],
            block: &["- `src/app.py`", "\u{1f}- `src/sep.py`\u{1f}"],
            unchanged: &[],
            body_all: &[
                "",
                "Targets:\u{1f}\u{1f}- `src/app.py`",
                "\u{1f}- `src/sep.py`\u{1f}",
                "",
                "Update `src/app.py`.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - App behavior exists. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Targets:\u{1f}\u{1f}- `src/app.py`",
                "\u{1f}- `src/sep.py`\u{1f}",
                "",
                "Update `src/app.py`.",
                "",
            ],
            issues: vec![],
        },
        Case {
            name: "combining_mark_boundaries",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\nEdit\u{301} `src/mark.py` now.\nxedit `src/no.py` and xfile: `a file: b/c.py`.\nRead src/after.py\u{301} too.\n\n**Acceptance:**\n- 1.1.1 - Uses xfile: `skip/one.py` and file:`src/tick.py`. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "Edit\u{301} `src/mark.py` now.",
                "xedit `src/no.py` and xfile: `a file: b/c.py`.",
                "Read src/after.py\u{301} too.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - Uses xfile: `skip/one.py` and file:`src/tick.py`. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "Edit\u{301} `src/mark.py` now.",
                "xedit `src/no.py` and xfile: `a file: b/c.py`.",
                "Read src/after.py\u{301} too.",
                "",
            ],
            issues: vec![(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/mark.py, src/tick.py. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                coverage(&["src/mark.py", "src/tick.py"], &["src/app.py"]),
            )],
        },
        Case {
            name: "other_alphabetic_marks",
            text: "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\nTarget: `src/app.py`\n\nEdit\u{93e} `src/deva.py` now.\n\u{345}edit `src/ypo.py` and update\u{345} src/after.rs too.\n\n**Acceptance:**\n- 1.1.1 - Reads \u{93e}file: `src/ref.py`. file: `src/app.py`.\n",
            inventory: &["src/app.py"],
            strict: &["src/app.py"],
            block: &["`src/app.py`"],
            unchanged: &[],
            body_all: &[
                "",
                "Target: `src/app.py`",
                "",
                "Edit\u{93e} `src/deva.py` now.",
                "\u{345}edit `src/ypo.py` and update\u{345} src/after.rs too.",
                "",
                "**Acceptance:**",
                "- 1.1.1 - Reads \u{93e}file: `src/ref.py`. file: `src/app.py`.",
            ],
            body_default: &[
                "",
                "Target: `src/app.py`",
                "",
                "Edit\u{93e} `src/deva.py` now.",
                "\u{345}edit `src/ypo.py` and update\u{345} src/after.rs too.",
                "",
            ],
            issues: vec![(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/after.rs, src/deva.py, src/ref.py, src/ypo.py. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                coverage(
                    &["src/after.rs", "src/deva.py", "src/ref.py", "src/ypo.py"],
                    &["src/app.py"],
                ),
            )],
        },
    ]
}

/// Every lint output for the plan's one deliverable section, `1.1` at line 8.
struct Linted {
    inventory: Vec<String>,
    strict: Vec<String>,
    block: Vec<String>,
    unchanged: Vec<String>,
    body_all: Vec<String>,
    body_default: Vec<String>,
    issues: Vec<SemanticLintIssue>,
}

fn lint(case: &Case) -> Linted {
    let source = decode_plan(case.text.as_bytes()).expect("fixture is UTF-8");
    let lines = &source.lines;
    let outline = collect_section_outline(lines, PlanKind::Implementation);
    let details = collect_section_details(lines, PlanKind::Implementation);
    let section = outline
        .sections
        .iter()
        .find(|section| section.kind == PlanSectionKind::Deliverable)
        .expect("fixture has one deliverable");
    assert_eq!(
        (section.section_id, section.source_span.0),
        ("1.1", 8),
        "{}",
        case.name
    );
    let items = details
        .sections
        .iter()
        .find(|detail| detail.section_id == section.section_id)
        .map_or(&[][..], |detail| detail.acceptance_items.as_slice());
    let issues = lint_target_coverage(lines, section, items)
        .into_iter()
        .chain(lint_table_row_decomposition(lines, section, items))
        .collect();
    Linted {
        inventory: collect_target_inventory(lines, section)
            .into_iter()
            .collect(),
        strict: collect_strict_target_inventory(lines, section)
            .into_iter()
            .collect(),
        block: owned(&target_block_lines(lines, section)),
        unchanged: owned(&unchanged_block_lines(lines, section)),
        body_all: owned(&section_body_lines(lines, section, false, false)),
        body_default: owned(&section_body_lines(lines, section, true, true)),
        issues,
    }
}

#[test]
fn section_lints_and_inventories_match_python() {
    for case in cases() {
        let Linted {
            inventory,
            strict,
            block,
            unchanged,
            body_all,
            body_default,
            issues,
        } = lint(&case);
        assert_eq!(
            (inventory, strict, block, unchanged),
            (
                owned(case.inventory),
                owned(case.strict),
                owned(case.block),
                owned(case.unchanged)
            ),
            "inventories of {}",
            case.name
        );
        assert_eq!(
            (body_all, body_default),
            (owned(case.body_all), owned(case.body_default)),
            "body lines of {}",
            case.name
        );
        let found = issues
            .iter()
            .map(|issue| (issue.to_error(), issue.details.clone()))
            .collect::<Vec<_>>();
        let expected = case
            .issues
            .iter()
            .map(|(error, details)| ((*error).to_owned(), details.clone()))
            .collect::<Vec<_>>();
        assert_eq!(found, expected, "issues of {}", case.name);
        for issue in &issues {
            assert_eq!(
                (issue.section_id.as_str(), issue.line),
                ("1.1", Some(8)),
                "{}",
                case.name
            );
        }
    }
}

fn owned(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[test]
fn normalize_target_path_matches_python() {
    let cases: &[(&str, Option<&str>)] = &[
        ("src/app.py", Some("src/app.py")),
        (" `src/app.py`, ", Some("src/app.py`")),
        ("src//a/./b.rs", Some("src/a/b.rs")),
        ("./src/a.rs", Some("src/a.rs")),
        ("src/dir/", Some("src/dir/")),
        ("/abs.py", None),
        ("../x.py", None),
        ("a/../b.py", None),
        (".py", None),
        ("Makefile", Some("Makefile")),
        ("src/app.py:10-12", Some("src/app.py")),
        ("src/app.py::Sym", Some("src/app.py")),
        ("C:\\x.py", None),
        ("a b.py", None),
        ("src\\win\\x.py", Some("src/win/x.py")),
        ("", None),
        (".", None),
        ("a/.", Some("a/")),
        ("'quoted.py'\"", Some("quoted.py")),
        ("x.PY", Some("x.PY")),
        (".PY", Some(".PY")),
        ("a.b/c", Some("a.b/c")),
        ("dir/.rs", None),
        ("src/app.py)", Some("src/app.py")),
        ("src/x.py:7:", Some("src/x.py")),
        ("a/b\u{a0}c.py", None),
        ("\u{1f}src/ws.py\u{1f}", Some("src/ws.py")),
        (
            "src/\u{661}\u{662}.py:\u{663}",
            Some("src/\u{661}\u{662}.py"),
        ),
    ];
    for &(input, expected) in cases {
        assert_eq!(
            normalize_target_path(input).as_deref(),
            expected,
            "{input:?}"
        );
    }
}

#[test]
fn normalize_file_path_matches_python() {
    let cases: &[(&str, Option<&str>)] = &[
        ("src/app.py", Some("src/app.py")),
        ("src/app.py:10", Some("src/app.py")),
        ("https://x/y.py", None),
        ("#anchor.py", None),
        ("mod::sym", None),
        ("pkg/mod.rs::Thing", Some("pkg/mod.rs")),
        ("a:b", None),
        ("a/b:c.py", Some("a/b:c.py")),
        ("src/x.unknown", None),
        ("src/dir/", None),
        (".tsx", None),
        ("web/src/.tsx", None),
        ("README.md", Some("README.md")),
        ("Makefile", None),
        ("x.json\"", Some("x.json")),
        ("a.b/c", None),
        ("SRC/APP.PY", Some("SRC/APP.PY")),
        ("\"'q.py'\"", None),
        ("a/b c.py", None),
        ("a/b\tc.py", Some("a/b\tc.py")),
    ];
    for &(input, expected) in cases {
        assert_eq!(normalize_file_path(input).as_deref(), expected, "{input:?}");
    }
}

#[test]
fn find_target_paths_in_text_matches_python() {
    let cases: &[(&str, &[&str])] = &[
        (
            "- `src/a.py`, `src/b.py` \u{2014} reason `src/c.py`",
            &["src/a.py", "src/b.py"],
        ),
        ("src/a.py, src/b.rs", &["src/a.py", "src/b.rs"]),
        ("1. `x/y.md`", &["x/y.md"]),
        (
            "2) plain/path, other.py \u{2014} tail.py",
            &["other.py", "plain/path"],
        ),
        ("* `bad/../x.py`, ok/z.rs", &["ok/z.rs"]),
    ];
    for &(input, expected) in cases {
        assert_eq!(find_target_paths_in_text(input), set(expected), "{input:?}");
    }
}

#[test]
fn find_file_paths_in_text_matches_python() {
    let cases: &[(&str, &[&str])] = &[
        (
            "Update src/a.py and `b.rs`; see a/b@x. and hashlib.sha256 and x.y/z.py",
            &["b.rs", "src/a.py", "z.py"],
        ),
        ("a/b@x.", &[]),
        ("a/b@x", &[]),
        ("xsrc/a.py", &["xsrc/a.py"]),
        ("foo.py.bak", &[]),
        ("(src/p.py)", &["src/p.py"]),
        ("caf\u{e9}src/u.py", &["u.py"]),
        ("src/a.py-x", &[]),
        ("v1/a+b@c.md", &["v1/a+b@c.md"]),
        ("_x/y.py", &["_x/y.py"]),
        ("Edit\u{1f}src/sep.py", &["src/sep.py"]),
        ("mod\u{301}/x.py", &["x.py"]),
        ("src/a.py\u{301}", &["src/a.py"]),
        ("a\u{301}src/b.py", &["src/b.py"]),
    ];
    for &(input, expected) in cases {
        assert_eq!(find_file_paths_in_text(input), set(expected), "{input:?}");
    }
}

/// Long single lines: the scan stays linear per match and agrees with Python.
#[test]
fn find_file_paths_on_long_lines_matches_python() {
    let cases: &[(&str, usize, &str, &[&str])] = &[
        ("src/x.py ", 2000, "", &["src/x.py"]),
        ("a/b.py+", 3000, "", &["b.py"]),
        ("a+", 100000, " src/late.py", &["src/late.py"]),
        ("a.+", 5000, " src/late.py", &["src/late.py"]),
        ("+", 20000, " src/late.py", &["src/late.py"]),
        ("a@", 10000, " src/late.py", &["src/late.py"]),
        ("a/+", 3000, " src/late.py", &["src/late.py"]),
    ];
    for &(unit, count, suffix, expected) in cases {
        let input = unit.repeat(count) + suffix;
        assert_eq!(
            find_file_paths_in_text(&input),
            set(expected),
            "{unit:?} x {count}"
        );
    }
}

/// Long body and acceptance lines through the complete target-coverage lint.
#[test]
fn target_coverage_on_long_lines_matches_python() {
    const HEADER: &str = "> **Plan ID:** semantic-lint\n\n# Semantic Lint\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Implement Work [category: code]\n`kind: deliverable`\n\n";
    #[allow(clippy::type_complexity)]
    let cases: &[(
        &str,
        &str,
        usize,
        &str,
        &str,
        &str,
        usize,
        &str,
        &[(&str, &[&str])],
    )] = &[
        ("see ", "src/a.py ", 8000, "end", "", "ok ", 1, "", &[]),
        (
            "see ",
            "src/a.py ",
            8000,
            "edit src/z.py",
            "",
            "ok ",
            1,
            "",
            &[(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/z.py. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                &["src/z.py"],
            )],
        ),
        (
            "edit ",
            "src/a.py ",
            8000,
            "end",
            "",
            "ok ",
            1,
            "",
            &[(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/a.py. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                &["src/a.py"],
            )],
        ),
        (
            "see ",
            "`src/b.py` ",
            8000,
            "then update `src/y.py`",
            "",
            "ok ",
            1,
            "",
            &[(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/y.py. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                &["src/y.py"],
            )],
        ),
        (
            "see",
            "",
            0,
            "",
            "",
            "xfile:",
            20000,
            " file: src/late.py",
            &[(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/late.py. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                &["src/late.py"],
            )],
        ),
        (
            "see",
            "",
            0,
            "",
            "",
            "xfile:",
            19999,
            " behavior: `src/late.py`",
            &[(
                "target-coverage: section 1.1: line 8: concrete file paths are mentioned in the deliverable body or acceptance refs but missing from Target/Targets: src/late.py. Inventory entries must directly follow the Target/Targets line with no blank line between them \u{2014} a blank line ends the block, so bullets after it are not read as targets. A mentioned path containing '/' must match a target entry exactly; a bare filename matches any target sharing that basename. See docs/contracts/plan-coverage.md, 'Target Inventory'.",
                &["src/late.py"],
            )],
        ),
        (
            "see",
            "",
            0,
            "",
            "Reads ",
            "file: `x ",
            10000,
            " file: src/late.py",
            &[],
        ),
        ("see", "", 0, "", "Reads file: `", "a", 100000, "", &[]),
    ];
    for &(prefix, unit, count, suffix, acc_prefix, acc_unit, acc_count, acc_suffix, expected) in
        cases
    {
        let text = format!(
            "{HEADER}Target: `src/app.py`\n\n{prefix}{}{suffix}\n\n**Acceptance:**\n- 1.1.1 - {acc_prefix}{}{acc_suffix} file: `src/app.py`.\n",
            unit.repeat(count),
            acc_unit.repeat(acc_count),
        );
        let case = Case {
            name: "long",
            text: Box::leak(text.into_boxed_str()),
            inventory: &[],
            strict: &[],
            block: &[],
            unchanged: &[],
            body_all: &[],
            body_default: &[],
            issues: Vec::new(),
        };
        let found = lint(&case)
            .issues
            .iter()
            .map(|issue| (issue.to_error(), issue.details.clone()))
            .collect::<Vec<_>>();
        let expected = expected
            .iter()
            .map(|&(error, missing)| (error.to_owned(), coverage(missing, &["src/app.py"])))
            .collect::<Vec<_>>();
        assert_eq!(
            found, expected,
            "{prefix:?} {unit:?} x {count} / {acc_prefix:?} {acc_unit:?} x {acc_count}"
        );
    }
}

#[test]
fn description_targets_match_python() {
    let cases: &[(&str, &[&str], &[&str])] = &[
        (
            "Targets:\n- `src/app/big.py`\n\nExample:\n```text\nTargets:\n- `src/app/example.py`\n```\n",
            &["- `src/app/big.py`"],
            &["src/app/big.py", "src/app/example.py"],
        ),
        (
            "Intro\nTarget: `a/b.py`, c/d.rs\n- e/f.md \u{2014} why\n",
            &["`a/b.py`, c/d.rs", "- e/f.md \u{2014} why"],
            &["a/b.py", "c/d.rs", "e/f.md"],
        ),
        ("", &[], &[]),
    ];
    for &(input, lines, inventory) in cases {
        assert_eq!(
            (
                description_target_lines(input),
                collect_description_target_inventory(input)
            ),
            (lines.to_vec(), set(inventory)),
            "{input:?}"
        );
    }
}

#[test]
fn issue_error_text_and_result_match_python() {
    let located = SemanticLintIssue {
        code: "table-row-decomposition",
        section_id: "2.3".to_owned(),
        message: "too many rows".to_owned(),
        line: Some(41),
        details: table(2, 1, 1),
    };
    let unlocated = SemanticLintIssue {
        line: None,
        ..located.clone()
    };
    let result = SemanticLintResult {
        issues: vec![located, unlocated],
        warnings: vec!["production-size-growth skipped: no project root".to_owned()],
    };
    assert!(!result.valid());
    assert_eq!(
        result.errors(),
        [
            "table-row-decomposition: section 2.3: line 41: too many rows",
            "table-row-decomposition: section 2.3: too many rows",
        ]
    );
    assert!(SemanticLintResult::default().valid());
}
