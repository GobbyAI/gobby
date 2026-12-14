use std::cell::Cell;
use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_skills::parser::{
    MAX_FRONTMATTER_BYTES, MAX_SKILL_MD_BYTES, MAX_YAML_ALIASES, ParseError, parse_skill,
};
use gobby_skills::scanner::{ScanError, ScanFile, Scanner, ServeMode, Severity};
use serde_json::{Value, json};

#[path = "content/registry_projections.rs"]
mod registry_projections;

const FRONTMATTER: &str = "name: synthetic-skill\ndescription: Synthetic skill\n";
const RULES: &str = r#"[
    {
        "id": "SYNTHETIC_HIGH",
        "severity": "HIGH",
        "pattern": "^synthetic marker$",
        "flags": "IGNORECASE|MULTILINE",
        "explanation": "Synthetic high finding",
        "category": "synthetic",
        "remediation": "Remove the synthetic marker"
    }
]"#;

fn document(frontmatter: &str, body: &str) -> String {
    format!("---\n{frontmatter}---\n{body}")
}

#[test]
fn parser_bounds_and_validation_match_python() -> Result<()> {
    let header = document(FRONTMATTER, "");
    let body = "b".repeat(MAX_SKILL_MD_BYTES - header.len());
    let mut boundary = format!("{header}{body}");
    boundary.push('b');
    assert_eq!(parse_skill(boundary.as_bytes()), Err(ParseError::SkillSize));
    boundary.pop();
    let parsed = parse_skill(boundary.as_bytes())?;
    assert_eq!(parsed.name, "synthetic-skill");
    assert_eq!(parsed.body, body);
    assert!(parsed.warnings.is_empty());

    let padding = MAX_FRONTMATTER_BYTES - FRONTMATTER.len() - 2;
    for extra in ["", "x"] {
        let comment = format!(
            "{}{}{extra}",
            "é".repeat(padding / 2),
            "x".repeat(padding % 2)
        );
        let input = document(&format!("{FRONTMATTER}#{comment}\n"), " Body \n");
        let parsed = parse_skill(input.as_bytes());
        if extra.is_empty() {
            assert_eq!(parsed?.body, "Body");
        } else {
            assert_eq!(parsed, Err(ParseError::FrontmatterSize));
        }
    }
    let mut multibyte = header.clone();
    multibyte.push_str(&"é".repeat((MAX_SKILL_MD_BYTES - header.len()) / 2 + 1));
    assert_eq!(
        parse_skill(multibyte.as_bytes()),
        Err(ParseError::SkillSize)
    );
    assert_eq!(parse_skill(&[0xff]), Err(ParseError::Utf8));

    let alias_prefix = format!("{FRONTMATTER}metadata:\n  seed: &seed ok\n  values:\n");
    let mut aliases = format!("{alias_prefix}{}", "    - *seed\n".repeat(MAX_YAML_ALIASES));
    let parsed = parse_skill(document(&aliases, "Body").as_bytes())?;
    let metadata = parsed.metadata.context("metadata retained")?;
    assert_eq!(metadata["values"], json!(vec!["ok"; MAX_YAML_ALIASES]));
    aliases.push_str("    - *seed\n");
    assert_eq!(
        parse_skill(document(&aliases, "Body").as_bytes()),
        Err(ParseError::Aliases)
    );

    let invalid = document("name: Invalid_Name\ndescription: Synthetic skill\n", "Body");
    assert!(matches!(
        parse_skill(invalid.as_bytes()),
        Err(ParseError::Validation(_))
    ));
    let invalid_version = document(
        "name: synthetic-skill\ndescription: Synthetic skill\nversion: unusual\n",
        "Body",
    );
    assert!(matches!(
        parse_skill(invalid_version.as_bytes()),
        Err(ParseError::Validation(message)) if message.contains("semver")
    ));
    Ok(())
}

#[test]
fn yaml_scalars_and_metadata_follow_python() -> Result<()> {
    let input = document(
        &format!(
            "{FRONTMATTER}version: 1.2.3\nalwaysApply: yes\nallowed-tools: [synthetic, echo]\n\
             metadata:\n  enabled: yes\n  disabled: off\n  octal: 012\n  explicit: 0o12\n\
             \x20 ratio: 1:30.25\n  literal: 1e3\n  quoted: \"yes\"\n\
             \x20 gobby:\n    levels: [lite, full]\n    default_level: lite\n    audience: reviewed\n"
        ),
        " Body ",
    )
    .replace('\n', "\r\n");
    let parsed = parse_skill(input.as_bytes())?;
    assert!(parsed.always_apply);
    assert_eq!(parsed.body, "Body");
    assert_eq!(parsed.version.as_deref(), Some("1.2.3"));
    assert_eq!(
        parsed.allowed_tools,
        Some(vec!["synthetic".into(), "echo".into()])
    );
    assert_eq!(parsed.audience.context("audience")?.audience, "reviewed");
    let metadata = parsed.metadata.context("metadata")?;
    assert_eq!(metadata["enabled"], true);
    assert_eq!(metadata["disabled"], false);
    assert_eq!(metadata["octal"], 10);
    assert_eq!(metadata["explicit"], "0o12");
    assert_eq!(metadata["ratio"], 90.25);
    assert_eq!(metadata["literal"], "1e3");
    assert_eq!(metadata["quoted"], "yes");
    assert_eq!(metadata["gobby"]["default_level"], "lite");
    Ok(())
}

#[test]
fn yaml_syntax_errors_take_precedence_over_alias_count() -> Result<()> {
    let references = vec!["*seed"; MAX_YAML_ALIASES + 1].join(", ");
    let prefix = format!("{FRONTMATTER}metadata:\n  seed: &seed ok\n  aliases: ");
    let literal = document(&format!("{prefix}\"{references}\"\n"), "Body");
    assert_eq!(
        parse_skill(literal.as_bytes())?
            .metadata
            .context("metadata")?["aliases"],
        references
    );
    let excessive = document(&format!("{prefix}[{references}]\n"), "Body");
    assert_eq!(parse_skill(excessive.as_bytes()), Err(ParseError::Aliases));
    let malformed = document(&format!("{prefix}[{references},\n"), "Body");
    let recursive = document(&format!("{prefix}&loop [*loop]\n"), "Body");
    let duplicate = document(&format!("{prefix}one\n  aliases: two\n"), "Body");
    for input in [malformed, recursive, duplicate] {
        assert!(matches!(
            parse_skill(input.as_bytes()),
            Err(ParseError::Frontmatter(message)) if message.starts_with("Invalid YAML in frontmatter: ")
        ));
    }
    Ok(())
}

#[test]
fn scan_refusal_preserves_reason_without_publishing() -> Result<()> {
    let scanner = Scanner::from_rules_json(RULES);
    let file = ScanFile {
        path: "references/guide.md",
        content: "A preface\nSYNTHETIC MARKER\n",
    };
    let report = scanner.scan("A benign body", std::slice::from_ref(&file))?;
    assert_eq!(report.max_severity, Severity::High);
    assert!(!report.is_safe);
    assert_eq!(report.findings_count, 1);
    let finding = &report.findings[0];
    assert_eq!(finding.title, "SYNTHETIC_HIGH");
    assert_eq!(finding.location, "references/guide.md:2");
    assert_eq!(finding.remediation, "Remove the synthetic marker");

    let published = Cell::new(false);
    let result = scanner
        .scan_for_publish("synthetic-skill", "A benign body", &[file])
        .map(|_| published.set(true));
    let error = result.err().context("scan must refuse publication")?;
    assert_eq!(error.status(), 422);
    assert_eq!(
        error.to_string(),
        "Skill 'synthetic-skill' failed security scan (max severity: HIGH)"
    );
    assert!(!published.get());
    Ok(())
}

#[test]
fn serve_scan_cache_follows_revision() -> Result<()> {
    let mut scanner = Scanner::from_rules_json(RULES);
    let file = |content| ScanFile {
        path: "references/guide.md",
        content,
    };
    let first = scanner.scan_served("r1", ServeMode::Companion, file("synthetic marker"))?;
    let warm = scanner.scan_served("r1", ServeMode::Companion, file("synthetic marker"))?;
    assert!(Arc::ptr_eq(&first, &warm));
    let changed_revision =
        scanner.scan_served("r2", ServeMode::Companion, file("synthetic marker"))?;
    assert!(!Arc::ptr_eq(&warm, &changed_revision));
    let changed_mode = scanner.scan_served("r2", ServeMode::Entry, file("synthetic marker"))?;
    assert!(!Arc::ptr_eq(&changed_revision, &changed_mode));
    let changed_body = scanner.scan_served("r2", ServeMode::Entry, file("benign"))?;
    assert!(!Arc::ptr_eq(&changed_mode, &changed_body));
    assert!(!first.is_safe);
    assert!(changed_body.is_safe);
    Ok(())
}

#[test]
fn scan_missing_dependency_record_and_native_unavailable_fail_closed() -> Result<()> {
    let python_corpus: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/catalog/catalog_skills/sources.json"
    ))?;
    let missing = python_corpus["cases"]
        .as_array()
        .and_then(|cases| {
            cases
                .iter()
                .find(|case| case["id"] == "catalog_skills_inproc_scanner_missing")
        })
        .context("Python scanner-missing case")?;
    assert_eq!(missing["expect"]["result"]["status"], 501);
    assert_eq!(
        missing["expect"]["result"]["body"],
        json!({"detail": "clawcare not installed. Install with: uv add clawcare"})
    );

    let scanner = Scanner::from_rules_json("invalid native fixture sentry");
    let published = Cell::new(false);
    let result = scanner
        .scan_for_publish("synthetic-skill", "A benign body", &[])
        .map(|_| published.set(true));
    assert_eq!(result, Err(ScanError::Unavailable));
    assert!(!published.get());
    let error = ScanError::Unavailable;
    assert_eq!(error.status(), 503);
    assert_eq!(
        json!({"detail": error.to_string()}),
        json!({"detail": "Security scanner unavailable"})
    );
    let unexpected = ScanError::Unexpected;
    assert_eq!(unexpected.status(), 500);
    assert_eq!(unexpected.to_string(), "Internal server error");
    Ok(())
}

#[test]
fn markdown_scan_respects_code_segments() -> Result<()> {
    let report = Scanner::embedded().scan(
        "A benign body",
        &[ScanFile {
            path: "references/guide.md",
            content: "Prose eval(1)\n\n```js\neval(1)\n```\n",
        }],
    )?;
    assert_eq!(report.findings_count, 1);
    let finding = &report.findings[0];
    assert_eq!(finding.title, "MED_JS_EVAL");
    assert_eq!(finding.severity, Severity::Medium);
    assert_eq!(finding.location, "references/guide.md:4");
    Ok(())
}

#[test]
fn python_scan_reports_a_structural_finding_beyond_regex() -> Result<()> {
    let report = Scanner::embedded().scan(
        "A benign body",
        &[ScanFile {
            path: "scripts/compile_only.py",
            content: "source = \"1\"\ncompile(source, \"<synthetic>\", \"eval\")\n",
        }],
    )?;
    assert_eq!(report.findings_count, 1);
    let finding = &report.findings[0];
    assert_eq!(finding.title, "PY_COMPILE");
    assert_eq!(finding.severity, Severity::Medium);
    assert_eq!(finding.location, "scripts/compile_only.py:2");
    Ok(())
}

#[test]
fn python_scan_suppresses_regex_duplicates_for_structural_rule_ids() -> Result<()> {
    let report = Scanner::embedded().scan(
        "A benign body",
        &[ScanFile {
            path: "scripts/deduplicate.py",
            content: "subprocess.run(\"true\", shell=True)\n# subprocess.run(\"true\", shell=True)\n",
        }],
    )?;
    assert_eq!(report.findings_count, 1);
    let finding = &report.findings[0];
    assert_eq!(finding.title, "MED_SUBPROCESS_SHELL");
    assert_eq!(finding.severity, Severity::Medium);
    assert_eq!(finding.location, "scripts/deduplicate.py:1");
    assert_eq!(finding.remediation, "Avoid this pattern in extension code.");
    Ok(())
}

#[test]
fn regex_matches_python_whitespace_word_and_end_semantics() -> Result<()> {
    let rules = r#"[
        {"id":"PY_SPACE","severity":"MEDIUM","pattern":"spaced\\smarker"},
        {"id":"PY_BOUNDARY","severity":"MEDIUM","pattern":"\\bbare\\b"},
        {"id":"PY_WORD","severity":"MEDIUM","pattern":"^word\\w$","flags":"IGNORECASE"},
        {"id":"PY_END","severity":"MEDIUM","pattern":"^final$","flags":"IGNORECASE"}
    ]"#;
    let report = Scanner::from_rules_json(rules).scan(
        "A benign body",
        &[
            ScanFile {
                path: "assets/space.txt",
                content: "spaced\u{1c}marker",
            },
            ScanFile {
                path: "assets/boundary.txt",
                content: "\u{301}bare",
            },
            ScanFile {
                path: "assets/word.txt",
                content: "word\u{301}",
            },
            ScanFile {
                path: "assets/end.txt",
                content: "final\n",
            },
        ],
    )?;
    let matches = report
        .findings
        .iter()
        .map(|finding| (finding.title.as_str(), finding.location.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        matches,
        [
            ("PY_BOUNDARY", "assets/boundary.txt:1"),
            ("PY_END", "assets/end.txt:1"),
            ("PY_SPACE", "assets/space.txt:1"),
        ]
    );
    Ok(())
}

#[test]
fn regex_matches_python_unicode_case_folding() -> Result<()> {
    let scanner = Scanner::from_rules_json(RULES);
    let report = scanner.scan(
        "A benign body",
        &[ScanFile {
            path: "assets/case.txt",
            content: "synthetİc marker\nsynthetıc marker\nſynthetic marker\nsynthetic marKer\n",
        }],
    )?;
    let locations = report
        .findings
        .iter()
        .map(|finding| finding.location.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        locations,
        [
            "assets/case.txt:1",
            "assets/case.txt:2",
            "assets/case.txt:3",
            "assets/case.txt:4",
        ]
    );
    Ok(())
}

#[test]
fn markdown_scan_uses_raw_inline_source() -> Result<()> {
    let rules = r#"[
        {"id":"PY_RAW","severity":"MEDIUM","pattern":"synthetic&#32;marker","scan_context":"prose"}
    ]"#;
    let report = Scanner::from_rules_json(rules).scan(
        "A benign body",
        &[ScanFile {
            path: "references/raw.md",
            content: "Heading\n\n> synthetic&#32;marker\n",
        }],
    )?;
    assert_eq!(report.findings_count, 1);
    assert_eq!(report.findings[0].location, "references/raw.md:3");
    Ok(())
}

#[test]
fn markdown_scan_keeps_paragraph_continuation_indentation() -> Result<()> {
    let rules = r#"[
        {"id":"RAW_INDENT","severity":"MEDIUM","pattern":"^  marker","flags":"MULTILINE"}
    ]"#;
    let report = Scanner::from_rules_json(rules).scan(
        "intro\n  marker",
        &[ScanFile {
            path: "references/quoted.md",
            content: "> intro\n>   marker",
        }],
    )?;
    let locations: Vec<_> = report
        .findings
        .iter()
        .map(|finding| finding.location.as_str())
        .collect();
    assert_eq!(locations, ["SKILL.md:2", "references/quoted.md:2"]);
    Ok(())
}

#[test]
fn markdown_scan_trims_python_control_whitespace_at_paragraph_edges() -> Result<()> {
    let rules = r#"[
        {"id":"TRIM_MARKER","severity":"MEDIUM","pattern":"^marker$","flags":"MULTILINE"}
    ]"#;
    let report = Scanner::from_rules_json(rules).scan(
        "\u{1c}marker\u{1f}",
        &[ScanFile {
            path: "references/quoted.md",
            content: "> \u{1f}marker\n> tail\u{1c}",
        }],
    )?;
    let locations: Vec<_> = report
        .findings
        .iter()
        .map(|finding| finding.location.as_str())
        .collect();
    assert_eq!(locations, ["SKILL.md:1", "references/quoted.md:1"]);
    Ok(())
}

#[test]
fn python_scan_matches_nfkc_identifiers_and_falls_back_on_syntax_error() -> Result<()> {
    let report = Scanner::embedded().scan(
        "A benign body",
        &[
            ScanFile {
                path: "scripts/normalized.py",
                content: "ｅｖａｌ(\"1\")\n",
            },
            ScanFile {
                path: "scripts/syntax_error.py",
                content: "subprocess.run(\"true\", shell=True\n",
            },
        ],
    )?;
    let matches = report
        .findings
        .iter()
        .map(|finding| (finding.title.as_str(), finding.location.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        matches,
        [
            ("PY_EVAL", "scripts/normalized.py:1"),
            ("MED_SUBPROCESS_SHELL", "scripts/syntax_error.py:1"),
        ]
    );
    Ok(())
}
