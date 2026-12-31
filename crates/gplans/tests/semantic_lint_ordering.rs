//! Plan-wide semantic lint fixtures for dependency resolution, shared-target ordering,
//! derived carriers and the delete-lines proof grammar. The config carrier fixtures
//! cover the additional native registry requirements.

use gobby_plans::{
    document::{PlanKind, PlanSectionKind, collect_section_outline, decode_plan},
    semantic_lint::{
        SemanticLintDetails, SemanticLintIssue, lint_dependency_resolution, lint_derived_carriers,
        lint_shared_target_ordering, parse_delete_lines_proof,
    },
};

fn owned(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn issue(
    code: &'static str,
    section_id: &str,
    line: usize,
    message: &str,
    details: SemanticLintDetails,
) -> SemanticLintIssue {
    SemanticLintIssue {
        code,
        section_id: section_id.to_owned(),
        message: message.to_owned(),
        line: Some(line),
        details,
    }
}

type Section = (&'static str, Option<&'static str>, PlanSectionKind, usize);

struct Case {
    name: &'static str,
    text: &'static str,
    sections: Vec<Section>,
    dependency: Vec<SemanticLintIssue>,
    shared: Vec<SemanticLintIssue>,
    derived: Vec<SemanticLintIssue>,
}

#[allow(clippy::too_many_lines)]
fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "unresolved-refs",
            text: "> **Plan ID:** unresolved-refs\n\n# Pair 21 unresolved-refs\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code] (depends: 9.9, P7)\n`kind: deliverable`\n\nTarget: `src/shared.py::first`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
            ],
            dependency: vec![
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference '9.9' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "9.9".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference 'P7' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "P7".to_owned(),
                    },
                ),
            ],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "resolved-refs",
            text: "> **Plan ID:** resolved-refs\n\n# Pair 21 resolved-refs\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/a.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code] (depends: 1.1)\n`kind: deliverable`\n\nTarget: `src/b.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n## P2: Next\n`kind: framing`\n\n### 2.1 Owner [category: code] (depends: P1, 1.2)\n`kind: deliverable`\n\nTarget: `src/c.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 2.1.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 18),
                ("P2", None, PlanSectionKind::Framing, 28),
                ("2.1", Some("P2"), PlanSectionKind::Deliverable, 31),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "phase-without-deliverables",
            text: "> **Plan ID:** phase-without-deliverables\n\n# Pair 21 phase-without-deliverables\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code] (depends: P2, P3)\n`kind: deliverable`\n\nTarget: `src/a.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n## P2: Empty\n`kind: framing`\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("P2", None, PlanSectionKind::Framing, 18),
            ],
            dependency: vec![
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference 'P2' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "P2".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference 'P3' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "P3".to_owned(),
                    },
                ),
            ],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "external-and-near-external-refs",
            text: "> **Plan ID:** external-and-near-external-refs\n\n# Pair 21 external-and-near-external-refs\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/a.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code] (depends: #123, 1.1, #12a, # 7, p1, P1x)\n`kind: deliverable`\n\nTarget: `src/b.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 18),
            ],
            dependency: vec![
                issue(
                    "unresolved-dependency",
                    "1.2",
                    18,
                    "dependency reference '#12a' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "#12a".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.2",
                    18,
                    "dependency reference '# 7' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "# 7".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.2",
                    18,
                    "dependency reference 'p1' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "p1".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.2",
                    18,
                    "dependency reference 'P1x' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "P1x".to_owned(),
                    },
                ),
            ],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "inherited-phase-refs",
            text: "> **Plan ID:** inherited-phase-refs\n\n# Pair 21 inherited-phase-refs\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/a.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n## P2: Next (depends: P1, 4.4)\n`kind: framing`\n\n### 2.1 Owner [category: code] (depends: 4.4, 5.5)\n`kind: deliverable`\n\nTarget: `src/b.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 2.1.1 - Owner is complete. behavior: owner works.\n\n### 2.2 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/c.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 2.2.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("P2", None, PlanSectionKind::Framing, 18),
                ("2.1", Some("P2"), PlanSectionKind::Deliverable, 21),
                ("2.2", Some("P2"), PlanSectionKind::Deliverable, 31),
            ],
            dependency: vec![
                issue(
                    "unresolved-dependency",
                    "2.1",
                    21,
                    "dependency reference '4.4' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "4.4".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "2.1",
                    21,
                    "dependency reference '5.5' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "5.5".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "2.2",
                    31,
                    "dependency reference '4.4' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "4.4".to_owned(),
                    },
                ),
            ],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "annotation-casing-and-spacing",
            text: "> **Plan ID:** annotation-casing-and-spacing\n\n# Pair 21 annotation-casing-and-spacing\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/a.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code] (DEPENDS:   1.1 ,  , 9.9\u{1f})\n`kind: deliverable`\n\nTarget: `src/b.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n### 1.3 Owner [category: code] (Depend\u{17f}:\u{2003}1.1,8.8)\n`kind: deliverable`\n\nTarget: `src/c.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.3.1 - Owner is complete. behavior: owner works.\n\n### 1.4 Owner [category: code] (depends: 9.1) (depends: 9.2)\n`kind: deliverable`\n\nTarget: `src/d.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.4.1 - Owner is complete. behavior: owner works.\n\n### 1.5 Owner [category: code] (depends:)\n`kind: deliverable`\n\nTarget: `src/e.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.5.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 18),
                ("1.3", Some("P1"), PlanSectionKind::Deliverable, 28),
                ("1.4", Some("P1"), PlanSectionKind::Deliverable, 38),
                ("1.5", Some("P1"), PlanSectionKind::Deliverable, 48),
            ],
            dependency: vec![
                issue(
                    "unresolved-dependency",
                    "1.2",
                    18,
                    "dependency reference '9.9' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "9.9".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.3",
                    28,
                    "dependency reference '8.8' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "8.8".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.4",
                    38,
                    "dependency reference '9.1' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "9.1".to_owned(),
                    },
                ),
            ],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "reference-repr",
            text: "> **Plan ID:** reference-repr\n\n# Pair 21 reference-repr\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code] (depends: it's, a\"b, a\"b'c, x\u{200b}y, c\\d, n\u{a0}m, z\u{202f}w, \u{1f}u\u{1f}, \u{e9}t\u{e9}, q\u{1f600})\n`kind: deliverable`\n\nTarget: `src/a.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
            ],
            dependency: vec![
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference \"it's\" does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "it's".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference 'a\"b' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "a\"b".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference 'a\"b\\'c' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "a\"b'c".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference 'x\\u200by' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "x\u{200b}y".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference 'c\\\\d' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "c\\d".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference 'n\\xa0m' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "n\u{a0}m".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference 'z\\u202fw' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "z\u{202f}w".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference 'u' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "u".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference '\u{e9}t\u{e9}' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "\u{e9}t\u{e9}".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference 'q\u{1f600}' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "q\u{1f600}".to_owned(),
                    },
                ),
            ],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "deferred-refs",
            text: "> **Plan ID:** deferred-refs\n\n# Pair 21 deferred-refs\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/a.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code] (depends: A1)\n`kind: deliverable`\n\nTarget: `src/b.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n## A1 (depends: 1.1, 7.7, P1, P4)\n`kind: deferred`\n\n```yaml\ndeferral:\n  task_ref: \"#999\"\n  reason: \"covered by follow-up\"\n  owner: \"agent\"\n  original_acceptance_items:\n    - A1.1\n```\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 18),
                ("A1", None, PlanSectionKind::Deferred, 28),
            ],
            dependency: vec![
                issue(
                    "unresolved-dependency",
                    "1.2",
                    18,
                    "dependency reference 'A1' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "A1".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "A1",
                    28,
                    "dependency reference '7.7' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "7.7".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "A1",
                    28,
                    "dependency reference 'P4' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "P4".to_owned(),
                    },
                ),
            ],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "self-and-cycle-refs",
            text: "> **Plan ID:** self-and-cycle-refs\n\n# Pair 21 self-and-cycle-refs\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code] (depends: 1.1, 1.2)\n`kind: deliverable`\n\nTarget: `src/a.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code] (depends: 1.1)\n`kind: deliverable`\n\nTarget: `src/a.py::other`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 18),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "unicode-digit-phase-ref",
            text: "> **Plan ID:** unicode-digit-phase-ref\n\n# Pair 21 unicode-digit-phase-ref\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code] (depends: P\u{661}, P\u{ff11})\n`kind: deliverable`\n\nTarget: `src/a.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
            ],
            dependency: vec![
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference 'P\u{661}' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "P\u{661}".to_owned(),
                    },
                ),
                issue(
                    "unresolved-dependency",
                    "1.1",
                    8,
                    "dependency reference 'P\u{ff11}' does not resolve to a deliverable section or a phase with deliverables",
                    SemanticLintDetails::UnresolvedDependency {
                        reference: "P\u{ff11}".to_owned(),
                    },
                ),
            ],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "shared-unordered-pair",
            text: "> **Plan ID:** shared-unordered-pair\n\n# Pair 21 shared-unordered-pair\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/shared.py::first`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/shared.py::second`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 18),
            ],
            dependency: vec![],
            shared: vec![issue(
                "shared-target-ordering",
                "1.2",
                18,
                "sections 1.1 and 1.2 both target src/shared.py but have no dependency path between them",
                SemanticLintDetails::SharedTargetOrdering {
                    file_path: "src/shared.py".to_owned(),
                    sections: ["1.1".to_owned(), "1.2".to_owned()],
                },
            )],
            derived: vec![],
        },
        Case {
            name: "shared-phase-dependency",
            text: "> **Plan ID:** shared-phase-dependency\n\n# Pair 21 shared-phase-dependency\n\n## P1: Foundation\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/shared.py::first`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n## P2: Follow-up\n`kind: framing`\n\n### 2.1 Owner [category: code] (depends: P1)\n`kind: deliverable`\n\nTarget: `src/shared.py::second`\n\nImplement the owner.\n\n**Acceptance:**\n- 2.1.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("P2", None, PlanSectionKind::Framing, 18),
                ("2.1", Some("P2"), PlanSectionKind::Deliverable, 21),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "shared-three-owners-transitive",
            text: "> **Plan ID:** shared-three-owners-transitive\n\n# Pair 21 shared-three-owners-transitive\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/shared.py::a`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/shared.py::b`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n### 1.3 Owner [category: code] (depends: 1.2)\n`kind: deliverable`\n\nTarget: `src/shared.py::c`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.3.1 - Owner is complete. behavior: owner works.\n\n### 1.4 Owner [category: code] (depends: 1.3)\n`kind: deliverable`\n\nTarget: `src/other.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.4.1 - Owner is complete. behavior: owner works.\n\n### 1.5 Owner [category: code] (depends: 1.1)\n`kind: deliverable`\n\nTarget: `src/other.py::b`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.5.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 18),
                ("1.3", Some("P1"), PlanSectionKind::Deliverable, 28),
                ("1.4", Some("P1"), PlanSectionKind::Deliverable, 38),
                ("1.5", Some("P1"), PlanSectionKind::Deliverable, 48),
            ],
            dependency: vec![],
            shared: vec![
                issue(
                    "shared-target-ordering",
                    "1.5",
                    48,
                    "sections 1.4 and 1.5 both target src/other.py but have no dependency path between them",
                    SemanticLintDetails::SharedTargetOrdering {
                        file_path: "src/other.py".to_owned(),
                        sections: ["1.4".to_owned(), "1.5".to_owned()],
                    },
                ),
                issue(
                    "shared-target-ordering",
                    "1.2",
                    18,
                    "sections 1.1 and 1.2 both target src/shared.py but have no dependency path between them",
                    SemanticLintDetails::SharedTargetOrdering {
                        file_path: "src/shared.py".to_owned(),
                        sections: ["1.1".to_owned(), "1.2".to_owned()],
                    },
                ),
                issue(
                    "shared-target-ordering",
                    "1.3",
                    28,
                    "sections 1.1 and 1.3 both target src/shared.py but have no dependency path between them",
                    SemanticLintDetails::SharedTargetOrdering {
                        file_path: "src/shared.py".to_owned(),
                        sections: ["1.1".to_owned(), "1.3".to_owned()],
                    },
                ),
            ],
            derived: vec![],
        },
        Case {
            name: "shared-files-sorted",
            text: "> **Plan ID:** shared-files-sorted\n\n# Pair 21 shared-files-sorted\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/zeta.py::item`\n- `src/alpha.py::item`\n- `src/Beta.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/alpha.py::b`\n- `src/zeta.py::b`\n- `src/Beta.py::b`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 21),
            ],
            dependency: vec![],
            shared: vec![
                issue(
                    "shared-target-ordering",
                    "1.2",
                    21,
                    "sections 1.1 and 1.2 both target src/Beta.py but have no dependency path between them",
                    SemanticLintDetails::SharedTargetOrdering {
                        file_path: "src/Beta.py".to_owned(),
                        sections: ["1.1".to_owned(), "1.2".to_owned()],
                    },
                ),
                issue(
                    "shared-target-ordering",
                    "1.2",
                    21,
                    "sections 1.1 and 1.2 both target src/alpha.py but have no dependency path between them",
                    SemanticLintDetails::SharedTargetOrdering {
                        file_path: "src/alpha.py".to_owned(),
                        sections: ["1.1".to_owned(), "1.2".to_owned()],
                    },
                ),
                issue(
                    "shared-target-ordering",
                    "1.2",
                    21,
                    "sections 1.1 and 1.2 both target src/zeta.py but have no dependency path between them",
                    SemanticLintDetails::SharedTargetOrdering {
                        file_path: "src/zeta.py".to_owned(),
                        sections: ["1.1".to_owned(), "1.2".to_owned()],
                    },
                ),
            ],
            derived: vec![],
        },
        Case {
            name: "shared-proof-owner-first",
            text: "> **Plan ID:** shared-proof-owner-first\n\n# Pair 21 shared-proof-owner-first\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/big.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code] (depends: 1.1)\n`kind: deliverable`\n\nTarget: `src/big.py::keep`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 19),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "shared-proof-owner-late",
            text: "> **Plan ID:** shared-proof-owner-late\n\n# Pair 21 shared-proof-owner-late\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/big.py::keep`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code] (depends: 1.1)\n`kind: deliverable`\n\nTargets:\n- `src/big.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 18),
            ],
            dependency: vec![],
            shared: vec![issue(
                "shared-target-ordering",
                "1.2",
                18,
                "section 1.1 targets src/big.py before the delete-lines proof in section 1.2 binds its base",
                SemanticLintDetails::SharedTargetOrdering {
                    file_path: "src/big.py".to_owned(),
                    sections: ["1.1".to_owned(), "1.2".to_owned()],
                },
            )],
            derived: vec![],
        },
        Case {
            name: "shared-proof-both-owners",
            text: "> **Plan ID:** shared-proof-both-owners\n\n# Pair 21 shared-proof-both-owners\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/big.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code] (depends: 1.1)\n`kind: deliverable`\n\nTargets:\n- `src/big.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 20-30 \u{2014} scope-reason: drop dead code\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n### 1.3 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/big.py::keep`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.3.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 19),
                ("1.3", Some("P1"), PlanSectionKind::Deliverable, 30),
            ],
            dependency: vec![],
            shared: vec![
                issue(
                    "shared-target-ordering",
                    "1.2",
                    19,
                    "section 1.1 targets src/big.py before the delete-lines proof in section 1.2 binds its base",
                    SemanticLintDetails::SharedTargetOrdering {
                        file_path: "src/big.py".to_owned(),
                        sections: ["1.1".to_owned(), "1.2".to_owned()],
                    },
                ),
                issue(
                    "shared-target-ordering",
                    "1.3",
                    30,
                    "section 1.3 targets src/big.py before the delete-lines proof in section 1.1 binds its base",
                    SemanticLintDetails::SharedTargetOrdering {
                        file_path: "src/big.py".to_owned(),
                        sections: ["1.1".to_owned(), "1.3".to_owned()],
                    },
                ),
                issue(
                    "shared-target-ordering",
                    "1.3",
                    30,
                    "section 1.3 targets src/big.py before the delete-lines proof in section 1.2 binds its base",
                    SemanticLintDetails::SharedTargetOrdering {
                        file_path: "src/big.py".to_owned(),
                        sections: ["1.2".to_owned(), "1.3".to_owned()],
                    },
                ),
            ],
            derived: vec![],
        },
        Case {
            name: "shared-invalid-proof-ignored",
            text: "> **Plan ID:** shared-invalid-proof-ignored\n\n# Pair 21 shared-invalid-proof-ignored\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/big.py::keep`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code] (depends: 1.1)\n`kind: deliverable`\n\nTargets:\n- `src/big.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 03 \u{2014} scope-reason: drop dead code\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n### 1.3 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/two.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 4 \u{2014} scope-reason: drop dead code\n\nImplement the owner.\n\n**Acceptance:**\n- 1.3.1 - Owner is complete. behavior: owner works.\n\n### 1.4 Owner [category: code] (depends: 1.3)\n`kind: deliverable`\n\nTarget: `src/two.py::x`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.4.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 18),
                ("1.3", Some("P1"), PlanSectionKind::Deliverable, 29),
                ("1.4", Some("P1"), PlanSectionKind::Deliverable, 40),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "shared-scope-reason-paths",
            text: "> **Plan ID:** shared-scope-reason-paths\n\n# Pair 21 shared-scope-reason-paths\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/helpers.py::*` \u{2014} scope-reason: mirror `src/shared.py` helpers\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/shared.py::second`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 18),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "shared-cycle",
            text: "> **Plan ID:** shared-cycle\n\n# Pair 21 shared-cycle\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code] (depends: 1.2)\n`kind: deliverable`\n\nTarget: `src/shared.py::a`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code] (depends: 1.1)\n`kind: deliverable`\n\nTarget: `src/shared.py::b`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n### 1.3 Owner [category: code] (depends: 1.4)\n`kind: deliverable`\n\nTarget: `src/shared.py::c`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.3.1 - Owner is complete. behavior: owner works.\n\n### 1.4 Owner [category: code] (depends: 1.3)\n`kind: deliverable`\n\nTarget: `src/x.py::item`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.4.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 18),
                ("1.3", Some("P1"), PlanSectionKind::Deliverable, 28),
                ("1.4", Some("P1"), PlanSectionKind::Deliverable, 38),
            ],
            dependency: vec![],
            shared: vec![
                issue(
                    "shared-target-ordering",
                    "1.3",
                    28,
                    "sections 1.1 and 1.3 both target src/shared.py but have no dependency path between them",
                    SemanticLintDetails::SharedTargetOrdering {
                        file_path: "src/shared.py".to_owned(),
                        sections: ["1.1".to_owned(), "1.3".to_owned()],
                    },
                ),
                issue(
                    "shared-target-ordering",
                    "1.3",
                    28,
                    "sections 1.2 and 1.3 both target src/shared.py but have no dependency path between them",
                    SemanticLintDetails::SharedTargetOrdering {
                        file_path: "src/shared.py".to_owned(),
                        sections: ["1.2".to_owned(), "1.3".to_owned()],
                    },
                ),
            ],
            derived: vec![],
        },
        Case {
            name: "shared-same-section-twice",
            text: "> **Plan ID:** shared-same-section-twice\n\n# Pair 21 shared-same-section-twice\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/shared.py::a`\n- `src/shared.py::b`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n## A1\n`kind: deferred`\n\nTarget: `src/shared.py::c`\n```yaml\ndeferral:\n  task_ref: \"#999\"\n  reason: \"covered by follow-up\"\n  owner: \"agent\"\n  original_acceptance_items:\n    - A1.1\n```\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("A1", None, PlanSectionKind::Deferred, 20),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "shared-proof-with-unrelated-owner",
            text: "> **Plan ID:** shared-proof-with-unrelated-owner\n\n# Pair 21 shared-proof-with-unrelated-owner\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/big.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/big.py::keep`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 19),
            ],
            dependency: vec![],
            shared: vec![issue(
                "shared-target-ordering",
                "1.2",
                19,
                "section 1.2 targets src/big.py before the delete-lines proof in section 1.1 binds its base",
                SemanticLintDetails::SharedTargetOrdering {
                    file_path: "src/big.py".to_owned(),
                    sections: ["1.1".to_owned(), "1.2".to_owned()],
                },
            )],
            derived: vec![],
        },
        Case {
            name: "carriers-missing-migration",
            text: "> **Plan ID:** carriers-missing-migration\n\n# Pair 21 carriers-missing-migration\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `crates/gcore/assets/schema/migrations/0042_add.sql::*`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![issue(
                "derived-carriers",
                "1.1",
                8,
                "targets crates/gcore/assets/schema/migrations/0042_add.sql require derived carrier Targets in the same or a dependent deliverable: crates/gcore/assets/schema/catalog.manifest.json, crates/gcore/src/grant/bundle.rs, crates/gcore/tests/schema_contract.rs, crates/gdaemon/tests/cli_contract.rs, src/gobby/storage/schema_expected_identity.json",
                SemanticLintDetails::DerivedCarriers {
                    triggers: owned(&["crates/gcore/assets/schema/migrations/0042_add.sql"]),
                    missing_carriers: owned(&[
                        "crates/gcore/assets/schema/catalog.manifest.json",
                        "crates/gcore/src/grant/bundle.rs",
                        "crates/gcore/tests/schema_contract.rs",
                        "crates/gdaemon/tests/cli_contract.rs",
                        "src/gobby/storage/schema_expected_identity.json",
                    ]),
                },
            )],
        },
        Case {
            name: "carriers-present-same-section",
            text: "> **Plan ID:** carriers-present-same-section\n\n# Pair 21 carriers-present-same-section\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `crates/gcore/assets/schema/baseline.sql::*`\n- `crates/gcore/assets/schema/catalog.manifest.json::*`\n- `crates/gcore/src/grant/bundle.rs::*`\n- `crates/gcore/tests/schema_contract.rs::*`\n- `crates/gdaemon/tests/cli_contract.rs::*`\n- `src/gobby/storage/schema_expected_identity.json::*`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "carriers-in-dependent-section",
            text: "> **Plan ID:** carriers-in-dependent-section\n\n# Pair 21 carriers-in-dependent-section\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `crates/gcore/src/schema/assets.rs::load`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code] (depends: 1.1)\n`kind: deliverable`\n\nTargets:\n- `crates/gcore/assets/schema/catalog.manifest.json::*`\n- `crates/gcore/src/grant/bundle.rs::*`\n- `crates/gcore/tests/schema_contract.rs::*`\n- `crates/gdaemon/tests/cli_contract.rs::*`\n- `src/gobby/storage/schema_expected_identity.json::*`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 18),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![],
        },
        Case {
            name: "carriers-in-prerequisite-section",
            text: "> **Plan ID:** carriers-in-prerequisite-section\n\n# Pair 21 carriers-in-prerequisite-section\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `crates/gcore/assets/schema/catalog.manifest.json::*`\n- `crates/gcore/src/grant/bundle.rs::*`\n- `crates/gcore/tests/schema_contract.rs::*`\n- `crates/gdaemon/tests/cli_contract.rs::*`\n- `src/gobby/storage/schema_expected_identity.json::*`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code] (depends: 1.1)\n`kind: deliverable`\n\nTarget: `crates/gcore/src/schema/assets.rs::load`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 23),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![issue(
                "derived-carriers",
                "1.2",
                23,
                "targets crates/gcore/src/schema/assets.rs require derived carrier Targets in the same or a dependent deliverable: crates/gcore/assets/schema/catalog.manifest.json, crates/gcore/src/grant/bundle.rs, crates/gcore/tests/schema_contract.rs, crates/gdaemon/tests/cli_contract.rs, src/gobby/storage/schema_expected_identity.json",
                SemanticLintDetails::DerivedCarriers {
                    triggers: owned(&["crates/gcore/src/schema/assets.rs"]),
                    missing_carriers: owned(&[
                        "crates/gcore/assets/schema/catalog.manifest.json",
                        "crates/gcore/src/grant/bundle.rs",
                        "crates/gcore/tests/schema_contract.rs",
                        "crates/gdaemon/tests/cli_contract.rs",
                        "src/gobby/storage/schema_expected_identity.json",
                    ]),
                },
            )],
        },
        Case {
            name: "carriers-partial",
            text: "> **Plan ID:** carriers-partial\n\n# Pair 21 carriers-partial\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `crates/gcore/assets/schema/migrations/a.sql::*`\n- `crates/gcore/assets/schema/migrations/b.sql::*`\n- `crates/gcore/src/grant/bundle.rs::*`\n- `crates/gdaemon/tests/cli_contract.rs::*`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![issue(
                "derived-carriers",
                "1.1",
                8,
                "targets crates/gcore/assets/schema/migrations/a.sql, crates/gcore/assets/schema/migrations/b.sql require derived carrier Targets in the same or a dependent deliverable: crates/gcore/assets/schema/catalog.manifest.json, crates/gcore/tests/schema_contract.rs, src/gobby/storage/schema_expected_identity.json",
                SemanticLintDetails::DerivedCarriers {
                    triggers: owned(&[
                        "crates/gcore/assets/schema/migrations/a.sql",
                        "crates/gcore/assets/schema/migrations/b.sql",
                    ]),
                    missing_carriers: owned(&[
                        "crates/gcore/assets/schema/catalog.manifest.json",
                        "crates/gcore/tests/schema_contract.rs",
                        "src/gobby/storage/schema_expected_identity.json",
                    ]),
                },
            )],
        },
        Case {
            name: "carriers-config-triggers",
            text: "> **Plan ID:** carriers-config-triggers\n\n# Pair 21 carriers-config-triggers\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/gobby/config/app.py::Settings`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n### 1.2 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/gobby/config/sub/x.PY::x`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.2.1 - Owner is complete. behavior: owner works.\n\n### 1.3 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/gobby/configx/a.py::x`\n- `src/gobby/config/data.json::x`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.3.1 - Owner is complete. behavior: owner works.\n\n### 1.4 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/gobby/config/b.py::x`\n- `crates/gcore/assets/config/runtime_config_contract.json::*`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.4.1 - Owner is complete. behavior: owner works.\n\n### 1.5 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/gobby/config/c.py::x`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.5.1 - Owner is complete. behavior: owner works.\n\n### 1.6 Owner [category: code] (depends: 1.5)\n`kind: deliverable`\n\nTarget: `crates/gcore/assets/config/runtime_config_contract.json::*`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.6.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("1.2", Some("P1"), PlanSectionKind::Deliverable, 18),
                ("1.3", Some("P1"), PlanSectionKind::Deliverable, 28),
                ("1.4", Some("P1"), PlanSectionKind::Deliverable, 40),
                ("1.5", Some("P1"), PlanSectionKind::Deliverable, 52),
                ("1.6", Some("P1"), PlanSectionKind::Deliverable, 62),
            ],
            dependency: vec![],
            shared: vec![issue(
                "shared-target-ordering",
                "1.6",
                62,
                "sections 1.4 and 1.6 both target crates/gcore/assets/config/runtime_config_contract.json but have no dependency path between them",
                SemanticLintDetails::SharedTargetOrdering {
                    file_path: "crates/gcore/assets/config/runtime_config_contract.json".to_owned(),
                    sections: ["1.4".to_owned(), "1.6".to_owned()],
                },
            )],
            derived: vec![
                issue(
                    "derived-carriers",
                    "1.1",
                    8,
                    "targets src/gobby/config/app.py require derived carrier Targets in the same or a dependent deliverable: crates/gcore/assets/config/runtime_config_contract.json, crates/gcore/assets/config/runtime_config_registry.json",
                    SemanticLintDetails::DerivedCarriers {
                        triggers: owned(&["src/gobby/config/app.py"]),
                        missing_carriers: owned(&[
                            "crates/gcore/assets/config/runtime_config_contract.json",
                            "crates/gcore/assets/config/runtime_config_registry.json",
                        ]),
                    },
                ),
                issue(
                    "derived-carriers",
                    "1.2",
                    18,
                    "targets src/gobby/config/sub/x.PY require derived carrier Targets in the same or a dependent deliverable: crates/gcore/assets/config/runtime_config_contract.json, crates/gcore/assets/config/runtime_config_registry.json",
                    SemanticLintDetails::DerivedCarriers {
                        triggers: owned(&["src/gobby/config/sub/x.PY"]),
                        missing_carriers: owned(&[
                            "crates/gcore/assets/config/runtime_config_contract.json",
                            "crates/gcore/assets/config/runtime_config_registry.json",
                        ]),
                    },
                ),
                missing_config_registry("1.4", 40, "src/gobby/config/b.py"),
                missing_config_registry("1.5", 52, "src/gobby/config/c.py"),
            ],
        },
        Case {
            name: "carriers-transitive-dependent",
            text: "> **Plan ID:** carriers-transitive-dependent\n\n# Pair 21 carriers-transitive-dependent\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/gobby/config/c.py::x`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n## P2: Next (depends: P1)\n`kind: framing`\n\n### 2.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/other.py::x`\n\nImplement the owner.\n\n**Acceptance:**\n- 2.1.1 - Owner is complete. behavior: owner works.\n\n### 2.2 Owner [category: code] (depends: 2.1)\n`kind: deliverable`\n\nTarget: `crates/gcore/assets/config/runtime_config_contract.json::*`\n\nImplement the owner.\n\n**Acceptance:**\n- 2.2.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
                ("P2", None, PlanSectionKind::Framing, 18),
                ("2.1", Some("P2"), PlanSectionKind::Deliverable, 21),
                ("2.2", Some("P2"), PlanSectionKind::Deliverable, 31),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![missing_config_registry("1.1", 8, "src/gobby/config/c.py")],
        },
        Case {
            name: "carriers-both-groups-one-section",
            text: "> **Plan ID:** carriers-both-groups-one-section\n\n# Pair 21 carriers-both-groups-one-section\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTargets:\n- `src/gobby/config/app.py::x`\n- `crates/gcore/assets/schema/migrations/0001.sql::*`\n- `src/gobby/config/b.py::x`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![
                issue(
                    "derived-carriers",
                    "1.1",
                    8,
                    "targets crates/gcore/assets/schema/migrations/0001.sql require derived carrier Targets in the same or a dependent deliverable: crates/gcore/assets/schema/catalog.manifest.json, crates/gcore/src/grant/bundle.rs, crates/gcore/tests/schema_contract.rs, crates/gdaemon/tests/cli_contract.rs, src/gobby/storage/schema_expected_identity.json",
                    SemanticLintDetails::DerivedCarriers {
                        triggers: owned(&["crates/gcore/assets/schema/migrations/0001.sql"]),
                        missing_carriers: owned(&[
                            "crates/gcore/assets/schema/catalog.manifest.json",
                            "crates/gcore/src/grant/bundle.rs",
                            "crates/gcore/tests/schema_contract.rs",
                            "crates/gdaemon/tests/cli_contract.rs",
                            "src/gobby/storage/schema_expected_identity.json",
                        ]),
                    },
                ),
                issue(
                    "derived-carriers",
                    "1.1",
                    8,
                    "targets src/gobby/config/app.py, src/gobby/config/b.py require derived carrier Targets in the same or a dependent deliverable: crates/gcore/assets/config/runtime_config_contract.json, crates/gcore/assets/config/runtime_config_registry.json",
                    SemanticLintDetails::DerivedCarriers {
                        triggers: owned(&["src/gobby/config/app.py", "src/gobby/config/b.py"]),
                        missing_carriers: owned(&[
                            "crates/gcore/assets/config/runtime_config_contract.json",
                            "crates/gcore/assets/config/runtime_config_registry.json",
                        ]),
                    },
                ),
            ],
        },
        Case {
            name: "carriers-scope-reason-paths",
            text: "> **Plan ID:** carriers-scope-reason-paths\n\n# Pair 21 carriers-scope-reason-paths\n\n## P1: Work\n`kind: framing`\n\n### 1.1 Owner [category: code]\n`kind: deliverable`\n\nTarget: `src/helpers.py::*` \u{2014} scope-reason: mirror `crates/gcore/assets/schema/baseline.sql`\n\nImplement the owner.\n\n**Acceptance:**\n- 1.1.1 - Owner is complete. behavior: owner works.\n\n",
            sections: vec![
                ("P1", None, PlanSectionKind::Framing, 5),
                ("1.1", Some("P1"), PlanSectionKind::Deliverable, 8),
            ],
            dependency: vec![],
            shared: vec![],
            derived: vec![],
        },
    ]
}

#[test]
fn plan_wide_lints_match_expected_fixtures() {
    for case in cases() {
        let source = decode_plan(case.text.as_bytes()).expect("fixture is UTF-8");
        let lines = &source.lines;
        let outline = collect_section_outline(lines, PlanKind::Implementation);
        let sections: Vec<Section> = outline
            .sections
            .iter()
            .map(|section| {
                (
                    section.section_id,
                    section.parent_id,
                    section.kind,
                    section.source_span.0,
                )
            })
            .collect();
        assert_eq!(sections, case.sections, "sections of {}", case.name);
        assert_eq!(
            lint_dependency_resolution(&outline.sections),
            case.dependency,
            "unresolved-dependency of {}",
            case.name
        );
        assert_eq!(
            lint_shared_target_ordering(lines, &outline.sections),
            case.shared,
            "shared-target-ordering of {}",
            case.name
        );
        assert_eq!(
            lint_derived_carriers(lines, &outline.sections),
            case.derived,
            "derived-carriers of {}",
            case.name
        );
    }
}

const CONFIG_REGISTRY: &str = "crates/gcore/assets/config/runtime_config_registry.json";
const CONFIG_CONTRACT: &str = "crates/gcore/assets/config/runtime_config_contract.json";
const CONFIG_VALIDATION: &str = "crates/gruntime/assets/runtime_config_validation.json";
const CONFIG_KEY_GUIDE: &str = "docs/guides/configuration-keys.md";

fn missing_config_registry(section: &str, line: usize, trigger: &str) -> SemanticLintIssue {
    let message = format!(
        "targets {trigger} require derived carrier Targets in the same or a dependent deliverable: {CONFIG_REGISTRY}"
    );
    issue(
        "derived-carriers",
        section,
        line,
        &message,
        SemanticLintDetails::DerivedCarriers {
            triggers: owned(&[trigger]),
            missing_carriers: owned(&[CONFIG_REGISTRY]),
        },
    )
}

fn config_carrier_issues(targets: &[&str]) -> Vec<SemanticLintIssue> {
    let inventory = targets
        .iter()
        .map(|path| format!("- `{path}::*`\n"))
        .collect::<String>();
    let text = format!(
        "# Config carriers\n\n## 1 Owner\n`kind: deliverable`\n\nTargets:\n{inventory}\n\
         **Acceptance:**\n- 1.1 - Owner is complete. behavior: owner works.\n"
    );
    let source = decode_plan(text.as_bytes()).expect("fixture is UTF-8");
    let outline = collect_section_outline(&source.lines, PlanKind::Implementation);
    lint_derived_carriers(&source.lines, &outline.sections)
}

#[test]
fn carriers_config_triggers() {
    let python = "src/gobby/config/tasks.py";
    assert_eq!(
        config_carrier_issues(&[python, CONFIG_CONTRACT]),
        [missing_config_registry("1", 3, python)]
    );
    assert!(
        config_carrier_issues(&[
            python,
            CONFIG_REGISTRY,
            CONFIG_CONTRACT,
            CONFIG_VALIDATION,
            CONFIG_KEY_GUIDE,
        ])
        .is_empty()
    );
}

#[test]
fn carriers_registry_triggers() {
    let carriers = [CONFIG_CONTRACT, CONFIG_VALIDATION, CONFIG_KEY_GUIDE];
    let all_targets = [
        CONFIG_REGISTRY,
        CONFIG_CONTRACT,
        CONFIG_VALIDATION,
        CONFIG_KEY_GUIDE,
    ];
    for missing in carriers {
        let targets = all_targets
            .into_iter()
            .filter(|path| *path != missing)
            .collect::<Vec<_>>();
        let issues = config_carrier_issues(&targets);
        assert_eq!(issues.len(), 1, "missing {missing}");
        assert_eq!(
            issues[0].details,
            SemanticLintDetails::DerivedCarriers {
                triggers: owned(&[CONFIG_REGISTRY]),
                missing_carriers: owned(&[missing]),
            }
        );
    }
    assert!(config_carrier_issues(&all_targets).is_empty());
}

type ProofOutcome = Result<(String, String, Vec<(String, String)>), String>;

fn pairs(ranges: &[(&str, &str)]) -> Vec<(String, String)> {
    ranges
        .iter()
        .map(|(start, end)| ((*start).to_owned(), (*end).to_owned()))
        .collect()
}

#[test]
fn delete_lines_proof_grammar_matches_python() {
    let cases: Vec<(&str, ProofOutcome)> = vec![
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "3"), ("5", "9")])))),
        ("`src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "3"), ("5", "9")])))),
        ("* `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "3"), ("5", "9")])))),
        ("+ `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "3"), ("5", "9")])))),
        ("1. `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("entry does not match `<path>::*` \u{2014} operation: delete-lines \u{2014} base-blob: <40 hex> \u{2014} lines: <ranges> \u{2014} scope-reason: <text>".to_owned())),
        ("  - `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "3"), ("5", "9")])))),
        ("\u{1c}- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "3"), ("5", "9")])))),
        ("\u{3000}- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "3"), ("5", "9")])))),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 1 \u{2014} scope-reason: drop dead code", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("1", "1")])))),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 1-2, 4, 6-99 \u{2014} scope-reason: drop dead code", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("1", "2"), ("4", "4"), ("6", "99")])))),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 0 \u{2014} scope-reason: drop dead code", Err("lines item '0' has a zero or a leading zero".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 03 \u{2014} scope-reason: drop dead code", Err("lines item '03' has a zero or a leading zero".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3-05 \u{2014} scope-reason: drop dead code", Err("lines item '3-05' has a zero or a leading zero".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 5-5 \u{2014} scope-reason: drop dead code", Err("lines item '5-5' must be N or A-B with A < B".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 6-3 \u{2014} scope-reason: drop dead code", Err("lines item '6-3' must be N or A-B with A < B".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 3 \u{2014} scope-reason: drop dead code", Err("lines item '3' must ascend and keep a line after 3".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3-5, 6 \u{2014} scope-reason: drop dead code", Err("lines item '6' must ascend and keep a line after 5".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3-5, 7 \u{2014} scope-reason: drop dead code", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "5"), ("7", "7")])))),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 7, 3 \u{2014} scope-reason: drop dead code", Err("lines item '3' must ascend and keep a line after 7".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3,5 \u{2014} scope-reason: drop dead code", Err("entry does not match `<path>::*` \u{2014} operation: delete-lines \u{2014} base-blob: <40 hex> \u{2014} lines: <ranges> \u{2014} scope-reason: <text>".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3-5-7 \u{2014} scope-reason: drop dead code", Err("entry does not match `<path>::*` \u{2014} operation: delete-lines \u{2014} base-blob: <40 hex> \u{2014} lines: <ranges> \u{2014} scope-reason: <text>".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 99999999999999999999999 \u{2014} scope-reason: drop dead code", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("99999999999999999999999", "99999999999999999999999")])))),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 1-99999999999999999999, 100000000000000000000 \u{2014} scope-reason: drop dead code", Err("lines item '100000000000000000000' must ascend and keep a line after 99999999999999999999".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 1-99999999999999999999, 100000000000000000001 \u{2014} scope-reason: drop dead code", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("1", "99999999999999999999"), ("100000000000000000001", "100000000000000000001")])))),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 18446744073709551615, 18446744073709551617 \u{2014} scope-reason: drop dead code", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("18446744073709551615", "18446744073709551615"), ("18446744073709551617", "18446744073709551617")])))),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: \u{661} \u{2014} scope-reason: drop dead code", Err("entry does not match `<path>::*` \u{2014} operation: delete-lines \u{2014} base-blob: <40 hex> \u{2014} lines: <ranges> \u{2014} scope-reason: <text>".to_owned())),
        ("- `::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("path '' is not a canonical repository-relative path".to_owned())),
        ("- `a//b::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("path 'a//b' is not a canonical repository-relative path".to_owned())),
        ("- `./a::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("path './a' is not a canonical repository-relative path".to_owned())),
        ("- `a/../b::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("path 'a/../b' is not a canonical repository-relative path".to_owned())),
        ("- `/abs::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("path '/abs' is not a canonical repository-relative path".to_owned())),
        ("- `a/::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("path 'a/' is not a canonical repository-relative path".to_owned())),
        ("- `a b::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("path 'a b' has whitespace, a backslash or a colon".to_owned())),
        ("- `a\\b::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("path 'a\\\\b' has whitespace, a backslash or a colon".to_owned())),
        ("- `a:b::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("path 'a:b' has whitespace, a backslash or a colon".to_owned())),
        ("- `a\u{1c}b::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("path 'a\\x1cb' has whitespace, a backslash or a colon".to_owned())),
        ("- `a\u{2028}b::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("path 'a\\u2028b' has whitespace, a backslash or a colon".to_owned())),
        ("- `a\u{85}b::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("path 'a\\x85b' has whitespace, a backslash or a colon".to_owned())),
        ("- `a\u{200b}b::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Ok(("a\u{200b}b".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "3"), ("5", "9")])))),
        ("- `it's::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Ok(("it's".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "3"), ("5", "9")])))),
        ("- `\u{e9}t\u{e9}/\u{1f600}.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Ok(("\u{e9}t\u{e9}/\u{1f600}.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "3"), ("5", "9")])))),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason:    ", Err("scope-reason must be non-empty, with no backtick and no further reserved field".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: ", Err("scope-reason must be non-empty, with no backtick and no further reserved field".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: has `tick`", Err("scope-reason must be non-empty, with no backtick and no further reserved field".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: x \u{2014} lines: 4", Err("scope-reason must be non-empty, with no backtick and no further reserved field".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: \u{2014} base-blob: x", Err("scope-reason must be non-empty, with no backtick and no further reserved field".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: operation: x", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "3"), ("5", "9")])))),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: ok \u{2014} extra: field", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "3"), ("5", "9")])))),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: \u{1c}", Err("scope-reason must be non-empty, with no backtick and no further reserved field".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: trailing  ", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "3"), ("5", "9")])))),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789ABCDEF0123456789ABCDEF01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("entry does not match `<path>::*` \u{2014} operation: delete-lines \u{2014} base-blob: <40 hex> \u{2014} lines: <ranges> \u{2014} scope-reason: <text>".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef0123456 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("entry does not match `<path>::*` \u{2014} operation: delete-lines \u{2014} base-blob: <40 hex> \u{2014} lines: <ranges> \u{2014} scope-reason: <text>".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-line \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("entry does not match `<path>::*` \u{2014} operation: delete-lines \u{2014} base-blob: <40 hex> \u{2014} lines: <ranges> \u{2014} scope-reason: <text>".to_owned())),
        ("- `src/a.py::*` - operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code", Err("entry does not match `<path>::*` \u{2014} operation: delete-lines \u{2014} base-blob: <40 hex> \u{2014} lines: <ranges> \u{2014} scope-reason: <text>".to_owned())),
        ("- `src/a.py::*` \u{2014} operation: delete-lines \u{2014} base-blob: 0123456789abcdef0123456789abcdef01234567 \u{2014} lines: 3, 5-9 \u{2014} scope-reason: drop dead code\n", Ok(("src/a.py".to_owned(), "0123456789abcdef0123456789abcdef01234567".to_owned(), pairs(&[("3", "3"), ("5", "9")])))),
        ("", Err("entry does not match `<path>::*` \u{2014} operation: delete-lines \u{2014} base-blob: <40 hex> \u{2014} lines: <ranges> \u{2014} scope-reason: <text>".to_owned())),
    ];
    for (line, expected) in cases {
        let actual = parse_delete_lines_proof(line)
            .map(|proof| (proof.path, proof.base_blob, proof.ranges))
            .map_err(|error| error.to_string());
        assert_eq!(actual, expected, "{line:?}");
    }
}
