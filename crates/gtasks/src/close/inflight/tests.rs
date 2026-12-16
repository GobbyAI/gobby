use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use super::*;

const POOL: usize = 1;
const OTHER_POOL: usize = 2;
const TASK: Uuid = Uuid::from_u128(1);
const OTHER_TASK: Uuid = Uuid::from_u128(2);

#[test]
fn a_second_claim_of_a_task_refuses_until_the_first_drops() {
    let registry = Inflight::new();
    let first = registry.claim(POOL, TASK);
    assert!(first.is_some());
    assert!(registry.claim(POOL, TASK).is_none());
    drop(first);
    assert_eq!(registry.len(), 0);
    assert!(registry.claim(POOL, TASK).is_some());
}

#[test]
fn claims_of_other_tasks_or_other_pools_are_independent() {
    let registry = Inflight::new();
    let claims = [
        registry.claim(POOL, TASK),
        registry.claim(POOL, OTHER_TASK),
        registry.claim(OTHER_POOL, TASK),
    ];
    assert!(claims.iter().all(Option::is_some));
    assert_eq!(registry.len(), 3);
    drop(claims);
    assert_eq!(registry.len(), 0);
}

#[test]
fn a_cancelled_close_releases_its_claim() {
    let registry = Inflight::new();
    {
        let mut close = pin!(async {
            let _claim = registry.claim(POOL, TASK);
            std::future::pending::<()>().await;
        });
        let polled = close.as_mut().poll(&mut Context::from_waker(Waker::noop()));
        assert_eq!(polled, Poll::Pending);
        assert_eq!(registry.len(), 1, "the pending close holds its claim");
    }
    assert_eq!(registry.len(), 0, "dropping the pending close released it");
    assert!(registry.claim(POOL, TASK).is_some());
}

#[test]
fn a_panicking_close_releases_its_claim() {
    let registry = Inflight::new();
    let unwound = std::panic::catch_unwind(|| {
        let _claim = registry.claim(POOL, TASK);
        panic!("synthetic close panic");
    });
    assert!(unwound.is_err());
    assert_eq!(registry.len(), 0);
    assert!(registry.claim(POOL, TASK).is_some());
}
