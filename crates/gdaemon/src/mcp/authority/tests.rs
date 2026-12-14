use gobby_core::admission::LauncherScope;

use super::{
    AuthorizedScope, DaemonOwnedAuthority, DispatchedPair, EffectAuthority, ScopeMismatch,
};

const SESSION: &str = "4e000000-0000-4000-8000-0000000000a1";
const OTHER_SESSION: &str = "4e000000-0000-4000-8000-0000000000a2";
const PROJECT: &str = "4e000000-0000-4000-8000-0000000000b1";
const DISPATCH_PROJECT: &str = "4e000000-0000-4000-8000-0000000000b2";
const OTHER_PROJECT: &str = "4e000000-0000-4000-8000-0000000000b3";

/// A scope whose authorized project and dispatch project differ, so a check against the
/// wrong one shows.
fn scope() -> AuthorizedScope {
    let authority = EffectAuthority::daemon_owned(DaemonOwnedAuthority {
        pipeline_execution_id: None,
        launcher: LauncherScope::unbound(),
    });
    AuthorizedScope::new(
        authority,
        Some(SESSION.to_owned()),
        Some(PROJECT.to_owned()),
        Some(DISPATCH_PROJECT.to_owned()),
    )
}

fn pair<'a>(session: Option<&'a str>, project: Option<&'a str>) -> DispatchedPair<'a> {
    DispatchedPair {
        session_id: session,
        project_id: project,
    }
}

#[test]
fn check_dispatched_accepts_exactly_the_authorized_session_and_dispatch_project() {
    let scope = scope();

    let outcomes = vec![
        (
            "exact pair",
            scope.check_dispatched(&pair(Some(SESSION), Some(DISPATCH_PROJECT))),
        ),
        (
            "another session",
            scope.check_dispatched(&pair(Some(OTHER_SESSION), Some(DISPATCH_PROJECT))),
        ),
        (
            "no session",
            scope.check_dispatched(&pair(None, Some(DISPATCH_PROJECT))),
        ),
        (
            "another project",
            scope.check_dispatched(&pair(Some(SESSION), Some(OTHER_PROJECT))),
        ),
        (
            "the authorized project instead of the dispatch project",
            scope.check_dispatched(&pair(Some(SESSION), Some(PROJECT))),
        ),
        (
            "no project",
            scope.check_dispatched(&pair(Some(SESSION), None)),
        ),
    ];

    assert_eq!(
        outcomes,
        vec![
            ("exact pair", Ok(())),
            ("another session", Err(ScopeMismatch)),
            ("no session", Err(ScopeMismatch)),
            ("another project", Err(ScopeMismatch)),
            (
                "the authorized project instead of the dispatch project",
                Err(ScopeMismatch)
            ),
            ("no project", Err(ScopeMismatch)),
        ]
    );
}

#[test]
fn check_dispatched_treats_an_absent_id_and_an_empty_id_as_equal() {
    let authority = || {
        EffectAuthority::daemon_owned(DaemonOwnedAuthority {
            pipeline_execution_id: None,
            launcher: LauncherScope::unbound(),
        })
    };
    let absent = AuthorizedScope::new(authority(), None, None, None);
    let empty = AuthorizedScope::new(
        authority(),
        Some(String::new()),
        Some(String::new()),
        Some(String::new()),
    );

    let outcomes = vec![
        (
            "absent scope, empty session",
            absent.check_dispatched(&pair(Some(""), None)),
        ),
        (
            "absent scope, empty project",
            absent.check_dispatched(&pair(None, Some(""))),
        ),
        (
            "empty scope, absent pair",
            empty.check_dispatched(&pair(None, None)),
        ),
        (
            "empty scope, empty pair",
            empty.check_dispatched(&pair(Some(""), Some(""))),
        ),
        (
            "absent scope, a session",
            absent.check_dispatched(&pair(Some(SESSION), None)),
        ),
        (
            "empty scope, a project",
            empty.check_dispatched(&pair(None, Some(DISPATCH_PROJECT))),
        ),
    ];

    assert_eq!(
        outcomes,
        vec![
            ("absent scope, empty session", Ok(())),
            ("absent scope, empty project", Ok(())),
            ("empty scope, absent pair", Ok(())),
            ("empty scope, empty pair", Ok(())),
            ("absent scope, a session", Err(ScopeMismatch)),
            ("empty scope, a project", Err(ScopeMismatch)),
        ]
    );
}

#[test]
fn a_scope_reads_back_the_pair_it_was_built_with() {
    let scope = scope();

    assert_eq!(
        (
            scope.session_id(),
            scope.project_id(),
            scope.dispatch_project_id()
        ),
        (Some(SESSION), Some(PROJECT), Some(DISPATCH_PROJECT))
    );
}
