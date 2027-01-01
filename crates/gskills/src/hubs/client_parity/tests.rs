use serde_json::Value;

use super::{
    claude_plugins_search_rows, clawdhub_search_rows, github_collection_directory_names,
    github_topic_item_id, skillsmp_search_rows,
};
use crate::hubs::HubSkill;

fn fixtures() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/hub_clients/replies.json"))
        .expect("the synthetic replies are valid JSON")
}

#[test]
fn clawdhub_search_ignores_status_and_preserves_version_and_fallback() {
    let fixture = fixtures();
    let body = fixture["clawdhub"]["search_stdout"].as_str().unwrap();

    let rows = clawdhub_search_rows(body);

    let fields: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.slug.as_str(),
                row.version.as_deref(),
                row.description.as_str(),
            )
        })
        .collect();
    assert_eq!(
        fields,
        [
            (
                "commit-message",
                Some("1.0.0"),
                "Generate conventional commits",
            ),
            ("fixture-line-audit", Some("2.1.0"), "Review code for issues"),
            ("plain-slug", None, "Fallback summary"),
        ]
    );
}

#[test]
fn skillsmp_search_projects_enveloped_and_legacy_replies() {
    let fixture = fixtures();
    let skillsmp = &fixture["skillsmp"];

    let current = skillsmp_search_rows(&skillsmp["search_reply"]);
    let legacy = skillsmp_search_rows(&skillsmp["legacy_reply"]);

    let fields = |rows: Vec<HubSkill>| {
        rows.into_iter()
            .map(|row| (row.slug, row.display_name, row.score, row.version))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        fields(current),
        [(
            "owner-react-tool".to_string(),
            "react-tool".to_string(),
            Some(27.0),
            None,
        )]
    );
    assert_eq!(
        fields(legacy),
        [("old-id".to_string(), "old-skill".to_string(), Some(2.5), None)]
    );
}

#[test]
fn github_collection_contents_keeps_skill_directories_in_reply_order() {
    let fixture = fixtures();
    let entries = &fixture["github_collection"]["contents_reply"];

    let names = github_collection_directory_names(entries);

    assert_eq!(names, ["commit-message", "fixture-line-audit"]);
}

#[test]
fn github_topic_item_id_preserves_repo_and_relative_path() {
    assert_eq!(
        github_topic_item_id("acme/tools:skills/fixture-line-audit"),
        Ok("acme/tools:skills/fixture-line-audit".to_string())
    );
    assert_eq!(
        github_topic_item_id("acme/tools:skills/../fixture-line-audit"),
        Err("invalid GitHub topic path")
    );
}

#[test]
fn claude_plugins_search_projects_name_and_score_without_version() {
    let fixture = fixtures();
    let reply = &fixture["claude_plugins"]["search_reply"];

    let rows = claude_plugins_search_rows(reply);

    let fields: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.slug.as_str(),
                row.display_name.as_str(),
                row.score,
                row.version.as_deref(),
            )
        })
        .collect();
    assert_eq!(fields, [("example-skill", "example-skill", Some(15.0), None)]);
}
