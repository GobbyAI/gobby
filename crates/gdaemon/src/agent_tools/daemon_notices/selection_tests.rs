use super::{DaemonNoticeEvent, DaemonNoticeMode, DaemonNoticeRoute, select_daemon_notice};

const WORKER_HOLD: DaemonNoticeEvent = DaemonNoticeEvent::Hold {
    worker_stopping: true,
};
const NO_WORKER_HOLD: DaemonNoticeEvent = DaemonNoticeEvent::Hold {
    worker_stopping: false,
};
const BACK: DaemonNoticeEvent = DaemonNoticeEvent::BackAfterHealthyAdmission;

#[test]
fn legacy_selection_preserves_the_existing_routes() {
    let mode = DaemonNoticeMode::Legacy;
    assert_eq!(
        select_daemon_notice(mode, WORKER_HOLD),
        DaemonNoticeRoute::PythonShutdown,
    );
    for event in [NO_WORKER_HOLD, BACK] {
        assert_eq!(
            select_daemon_notice(mode, event),
            DaemonNoticeRoute::WorkerOperation,
        );
    }
}

#[test]
fn worker_stop_selects_only_python_hold_before_native_wake() {
    assert_eq!(
        select_daemon_notice(DaemonNoticeMode::MailboxWithWorkerWake, WORKER_HOLD),
        DaemonNoticeRoute::PythonShutdown,
    );
}

#[test]
fn restart_without_worker_selects_native_mailbox_hold() {
    assert_eq!(
        select_daemon_notice(DaemonNoticeMode::MailboxWithWorkerWake, NO_WORKER_HOLD),
        DaemonNoticeRoute::MailboxWithWorkerWake,
    );
}

#[test]
fn healthy_worker_admission_selects_native_mailbox_back() {
    assert_eq!(
        select_daemon_notice(DaemonNoticeMode::MailboxWithWorkerWake, BACK),
        DaemonNoticeRoute::MailboxWithWorkerWake,
    );
}

#[test]
fn native_wake_selects_native_hold_with_a_stopping_worker() {
    assert_eq!(
        select_daemon_notice(DaemonNoticeMode::MailboxWithNativeWake, WORKER_HOLD),
        DaemonNoticeRoute::MailboxWithNativeWake,
    );
}

#[test]
fn native_wake_selects_native_hold_without_a_worker() {
    assert_eq!(
        select_daemon_notice(DaemonNoticeMode::MailboxWithNativeWake, NO_WORKER_HOLD),
        DaemonNoticeRoute::MailboxWithNativeWake,
    );
}

#[test]
fn native_wake_selects_native_back() {
    assert_eq!(
        select_daemon_notice(DaemonNoticeMode::MailboxWithNativeWake, BACK),
        DaemonNoticeRoute::MailboxWithNativeWake,
    );
}
