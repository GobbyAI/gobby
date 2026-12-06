use std::sync::Arc;

use futures_util::FutureExt as _;

use super::*;
use crate::front_door::tests::{hold_blocking_thread, one_blocking_thread};

/// A compare record is written on the blocking pool: with that pool held, the write waits,
/// and once it is released the line is in the log before the write returns.
#[test]
fn a_compare_record_is_written_on_the_blocking_pool() {
    one_blocking_thread().block_on(async {
        let home = tempfile::tempdir().expect("log home");
        let log = Arc::new(CompareLog::open(home.path()).expect("open the compare log"));
        let record = Record {
            ts: 1,
            family: "health".to_owned(),
            method: "GET".to_owned(),
            path: "/api/health".to_owned(),
            outcome: Outcome::Match,
            native_status: Some(200),
            proxied_status: Some(200),
            detail: None,
            waiver: None,
            ledger_key: None,
        };

        let release = hold_blocking_thread().await;
        let mut write = std::pin::pin!(log.write(record.clone()));
        assert!(
            write.as_mut().now_or_never().is_none(),
            "the compare record was written on the async worker"
        );
        release.send(()).expect("release the blocking thread");
        write.await;
        let text = std::fs::read_to_string(log_path(home.path())).expect("the compare log");
        let lines: Vec<Record> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("a compare record"))
            .collect();
        assert_eq!(lines, [record]);
    });
}
