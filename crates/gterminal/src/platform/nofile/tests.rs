use super::*;

#[test]
fn nofile_target_raises_low_soft_limit_to_cap_when_hard_is_unlimited() {
    assert_eq!(
        target_nofile_soft_limit(256, libc::RLIM_INFINITY, SERVER_NOFILE_LIMIT_TARGET),
        Some(10240)
    );
}

#[test]
fn nofile_target_respects_finite_hard_limit() {
    assert_eq!(
        target_nofile_soft_limit(256, 4096, SERVER_NOFILE_LIMIT_TARGET),
        Some(4096)
    );
}

#[test]
fn nofile_target_does_not_lower_existing_soft_limit() {
    assert_eq!(
        target_nofile_soft_limit(16_384, libc::RLIM_INFINITY, SERVER_NOFILE_LIMIT_TARGET),
        None
    );
}

#[test]
fn nofile_target_is_none_when_soft_already_equals_the_cap() {
    assert_eq!(
        target_nofile_soft_limit(4096, 4096, SERVER_NOFILE_LIMIT_TARGET),
        None
    );
}
