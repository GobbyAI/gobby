use super::{is_spawned, refusal_with};

const UNPROVEN: &str = "spawned_agent_refused: no spawn marker and no readable operator credential; daemon activation follows the configured owner";
const UNPROVEN_HOLD: &str = "spawned_agent_refused: no spawn marker and no readable operator credential; the operator clears the generation hold and landing freeze";
const MARKED_DAEMON: &str = "spawned_agent_refused: spawned agents may not stop or start the daemon; activation follows the configured owner";

#[test]
fn refusals_match_python() {
    let cases = [
        ("start", MARKED_DAEMON, UNPROVEN),
        ("stop", MARKED_DAEMON, UNPROVEN),
        ("restore", MARKED_DAEMON, UNPROVEN),
        ("hub-backup", MARKED_DAEMON, UNPROVEN),
        (
            "restart",
            "spawned_agent_refused: a spawned seat's restart is decided by the daemon route, not locally",
            UNPROVEN,
        ),
        (
            "cutover",
            "spawned_agent_refused: spawned agents may not cut over the daemon; activation follows the configured owner",
            UNPROVEN,
        ),
        (
            "hold clear",
            "spawned_agent_refused: spawned agents may not clear the generation hold or a landing freeze; the operator clears them",
            UNPROVEN_HOLD,
        ),
    ];
    for (operation, marked, unproven) in cases {
        assert_eq!(
            refusal_with(operation, true, || panic!(
                "a seat cannot consult the credential"
            )),
            Some(marked),
            "{operation}"
        );
        assert_eq!(
            refusal_with(operation, false, || None),
            Some(unproven),
            "{operation}"
        );
    }
}

#[test]
fn a_cleared_environment_still_refuses() -> std::io::Result<()> {
    let account = tempfile::tempdir()?;
    let redirect = tempfile::tempdir()?;
    let account_home = || Some(account.path().to_path_buf());
    let redirected_home = |name: &str| match name {
        "HOME" | "USERPROFILE" | "GOBBY_HOME" => Some(redirect.path().as_os_str().to_owned()),
        _ => None,
    };
    let markers_cleared = is_spawned(false, redirected_home);
    assert!(!markers_cleared, "the fixture has no spawn markers");
    std::fs::create_dir(redirect.path().join(".gobby"))?;
    std::fs::write(redirect.path().join(".gobby/bootstrap.yaml"), "decoy")?;
    std::fs::write(redirect.path().join("bootstrap.yaml"), "decoy")?;
    assert_eq!(
        refusal_with("stop", markers_cleared, account_home),
        Some(UNPROVEN)
    );

    let account_gobby = account.path().join(".gobby");
    std::fs::create_dir(&account_gobby)?;
    std::fs::create_dir(account_gobby.join("bootstrap.yaml"))?;
    assert_eq!(
        refusal_with("stop", markers_cleared, account_home),
        Some(UNPROVEN)
    );
    std::fs::remove_dir(account_gobby.join("bootstrap.yaml"))?;
    std::fs::write(account_gobby.join("bootstrap.yaml"), "not: [valid")?;
    assert_eq!(refusal_with("stop", markers_cleared, account_home), None);
    Ok(())
}

#[test]
fn each_marker_is_sufficient_including_the_inherited_token_flag() {
    for marker in [
        "GOBBY_AGENT_RUN_ID",
        "GOBBY_MANAGED_EXECUTION_ID",
        "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
        "GOBBY_AGENT_API_TOKEN",
    ] {
        assert!(
            is_spawned(false, |name| (name == marker).then(|| "fixture".into())),
            "{marker} must mark the caller"
        );
        assert!(!is_spawned(false, |name| (name == marker).then(|| " \t".into())));
    }
    assert!(is_spawned(true, |_| None), "gdaemon strips the agent token");
}
