use std::path::Path;

use super::{
    CLAUDE_PROJECT_ESCAPE, DROID_PARENT_ID, DiscoveryContext, DiscoveryOptions,
    find_transcript_on_disk,
};

#[test]
fn claude_escape_replaces_each_non_ascii_alphanumeric_character() {
    assert_eq!(
        CLAUDE_PROJECT_ESCAPE.replace_all("/Work/a_b-élan 2", "-"),
        "-Work-a-b--lan-2"
    );
}

#[test]
fn droid_parent_id_matches_the_complete_ascii_identifier() {
    for id in ["a", "7", "a-B_2"] {
        assert!(DROID_PARENT_ID.is_match(id), "{id:?}");
    }
    for id in ["", "-a", "_a", "a.b", "../b", "a/b", "a\nb", "a\n", "é"] {
        assert!(!DROID_PARENT_ID.is_match(id), "{id:?}");
    }
}

#[test]
fn discovery_rejects_external_ids_that_are_dot_components() -> std::io::Result<()> {
    for source in ["claude", "codex", "droid", "grok", "agy"] {
        for id in [".", ".."] {
            for context in [DiscoveryContext::Hook, DiscoveryContext::Recovery] {
                assert_eq!(
                    find_transcript_on_disk(
                        Path::new("unused"),
                        source,
                        id,
                        DiscoveryOptions {
                            context,
                            cwd: None,
                            // An unrefused ID would fail before any filesystem lookup.
                            max_age_days: 0,
                        },
                    )?,
                    None,
                    "{source} {id} {context:?}",
                );
            }
        }
    }
    Ok(())
}
