use super::*;

const FOLDER: &str = "synthetic-router";
const CATALOG: &str = r#"{
    "version": 1,
    "capabilities": [{
        "name": "synthetic-index",
        "description": "Index description",
        "when": "When inspecting an index",
        "overview": "references/synthetic/overview.md",
        "topics": [{
            "name": "layout",
            "description": "Layout description",
            "when": "When inspecting a layout",
            "path": "references/synthetic/layout.md"
        }]
    }],
    "folded_skills": {"synthetic-legacy": "gobby:references/synthetic/layout.md"}
}"#;
const CATALOG_KEY: &str = "skills/synthetic-router/catalog.json";
const OVERVIEW: (&str, &[u8]) = (
    "skills/synthetic-router/references/synthetic/overview.md",
    b"# Overview",
);
const TOPIC: (&str, &[u8]) = (
    "skills/synthetic-router/references/synthetic/layout.md",
    b"# Layout",
);

#[test]
fn a_complete_catalog_returns_its_text() {
    let files = [OVERVIEW, (CATALOG_KEY, CATALOG.as_bytes()), TOPIC];
    assert_eq!(load_catalog(files, FOLDER), Ok(CATALOG));
}

#[test]
fn a_missing_reference_file_is_refused() {
    let catalog = (CATALOG_KEY, CATALOG.as_bytes());
    let elsewhere: (&str, &[u8]) = (
        "skills/synthetic-other/references/synthetic/layout.md",
        b"# Layout",
    );
    for (case, files) in [
        ("overview", vec![catalog, TOPIC]),
        ("topic", vec![catalog, OVERVIEW]),
        (
            "topic in another folder",
            vec![catalog, OVERVIEW, elsewhere],
        ),
    ] {
        assert_eq!(
            load_catalog(files, FOLDER),
            Err(SkillInterceptionError::Unavailable),
            "{case}"
        );
    }
}

#[test]
fn invalid_catalogs_are_refused() {
    let edited = |from: &str, to: &str| {
        assert!(CATALOG.contains(from), "the fixture holds {from}");
        CATALOG.replacen(from, to, 1).into_bytes()
    };
    let capability = &CATALOG[CATALOG.find("[{").expect("capabilities open") + 1
        ..CATALOG
            .find("],\n    \"folded")
            .expect("capabilities close")];
    for (case, bytes) in [
        ("not UTF-8", vec![0xff]),
        ("version 2", edited(r#""version": 1"#, r#""version": 2"#)),
        (
            "text version",
            edited(r#""version": 1"#, r#""version": "1""#),
        ),
        (
            "boolean version",
            edited(r#""version": 1"#, r#""version": true"#),
        ),
        (
            "unknown key",
            edited(r#""version": 1"#, r#""version": 1, "extra": 1"#),
        ),
        (
            "duplicate top-level key",
            edited(r#""version": 1"#, r#""version": 1, "version": 1"#),
        ),
        (
            "duplicate capability key",
            edited(
                r#""name": "synthetic-index""#,
                r#""name": "synthetic-index", "name": "synthetic-index""#,
            ),
        ),
        (
            "duplicate topic key",
            edited(
                r#""name": "layout""#,
                r#""name": "layout", "name": "layout""#,
            ),
        ),
        (
            "duplicate capability",
            edited(capability, &format!("{capability}, {capability}")),
        ),
        (
            "duplicate reference",
            edited(
                r#""overview": "references/synthetic/overview.md""#,
                r#""overview": "references/synthetic/layout.md""#,
            ),
        ),
        (
            "parent path",
            edited(
                "references/synthetic/overview.md",
                "references/../overview.md",
            ),
        ),
        (
            "absolute path",
            edited(
                "references/synthetic/overview.md",
                "/references/synthetic/overview.md",
            ),
        ),
        (
            "unknown folded destination",
            edited(
                "gobby:references/synthetic/layout.md",
                "gobby:references/synthetic/other.md",
            ),
        ),
    ] {
        assert_eq!(
            load_catalog([(CATALOG_KEY, bytes.as_slice()), OVERVIEW, TOPIC], FOLDER),
            Err(SkillInterceptionError::Unavailable),
            "{case}"
        );
    }
    assert_eq!(
        load_catalog([OVERVIEW, TOPIC], FOLDER),
        Err(SkillInterceptionError::Unavailable),
        "absent catalog"
    );
}
