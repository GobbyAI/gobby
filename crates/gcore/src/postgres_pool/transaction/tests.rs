use super::*;

#[test]
fn commit_rejection_table() {
    let cases = [
        (Some(SqlState::UNIQUE_VIOLATION), Some("ERROR"), true),
        (Some(SqlState::UNIQUE_VIOLATION), Some("FATAL"), true),
        (
            Some(SqlState::T_R_SERIALIZATION_FAILURE),
            Some("ERROR"),
            true,
        ),
        (Some(SqlState::T_R_DEADLOCK_DETECTED), None, true),
        (
            Some(SqlState::T_R_STATEMENT_COMPLETION_UNKNOWN),
            Some("ERROR"),
            false,
        ),
        (Some(SqlState::QUERY_CANCELED), Some("ERROR"), false),
        (Some(SqlState::LOCK_NOT_AVAILABLE), Some("ERROR"), false),
        (Some(SqlState::DIVISION_BY_ZERO), Some("ERROR"), true),
        (Some(SqlState::ADMIN_SHUTDOWN), Some("FATAL"), false),
        (None, None, false),
    ];
    for (code, severity, definite) in cases {
        assert_eq!(
            is_definite_commit_rejection(code.as_ref(), severity),
            definite,
            "{:?} at {severity:?}",
            code.as_ref().map(SqlState::code)
        );
    }
}
