//! `Door::path_owner` over the compiled route families: the family a replay proxies for a case
//! that requests a path another family owns.

use std::collections::BTreeSet;

use super::backend::Door;

#[test]
fn the_compiled_door_resolves_the_family_that_owns_each_request_path() {
    let door = Door::compiled();
    for (path, owner) in [
        // A catalog_tpl case on the rules family's paths.
        ("/api/rules", Some("rules")),
        ("/api/rules/groups", Some("rules")),
        ("/api/variables/synthetic_tpl_delete", Some("rules")),
        // A family's own path.
        ("/api/skills", Some("skills")),
        // The query is not part of the path.
        ("/api/rules?enabled=false", Some("rules")),
        // The prefix lookup reads the decoded path: raw `/api/%72ules` decodes to `/api/rules`.
        ("/api/%72ules", Some("rules")),
        // A prefix owns whole segments only.
        ("/api/rulesx", None),
        // The longer of two owning prefixes wins.
        (
            "/api/agents/definitions/synthetic-tpl-agent",
            Some("templates"),
        ),
        // No prefix owns an MCP tool call.
        ("/api/mcp/gobby-tasks/tools/list_tasks", None),
    ] {
        assert_eq!(door.path_owner(path), owner, "{path}");
    }
}

/// Two families never tie on an owning path, and a whole-segment match is never misread: no
/// two compiled families share a prefix, and no prefix ends in `/`.
#[test]
fn compiled_prefixes_are_distinct_and_end_on_a_segment() {
    let mut seen = BTreeSet::new();
    for family in Door::compiled().families {
        for prefix in family.prefixes() {
            assert!(!prefix.ends_with('/'), "{} prefix {prefix}", family.name());
            assert!(
                seen.insert(*prefix),
                "{} repeats prefix {prefix}",
                family.name()
            );
        }
    }
}
