use std::{
    future::ready,
    sync::{Arc, Mutex},
    time::Duration,
};

use super::*;

struct Held {
    events: Arc<Mutex<Vec<&'static str>>>,
    exact: bool,
    wipe_succeeds: bool,
    slow: bool,
    renewal: Renewal,
}

impl Held {
    fn note(&self, event: &'static str) {
        self.events.lock().unwrap().push(event);
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.note("release");
    }
}

impl CompactComposer for Held {
    fn renew(&self) -> BoxFut<'_, Renewal> {
        self.note("renew");
        Box::pin(ready(self.renewal))
    }

    fn has_exact_command<'a>(&'a self, command: &'a str) -> BoxFut<'a, bool> {
        self.note("read");
        assert_eq!(command, "/compact");
        Box::pin(ready(self.exact))
    }

    fn prepare<'a>(&'a self, _command: &'a str) -> BoxFut<'a, bool> {
        self.note("prepare");
        Box::pin(async move {
            if self.slow {
                tokio::time::sleep(Duration::from_secs(11)).await;
            }
            true
        })
    }

    fn wipe(&self) -> BoxFut<'_, bool> {
        self.note("wipe");
        Box::pin(ready(self.wipe_succeeds))
    }

    fn submit<'a>(&'a self, command: &'a str, enter_only: bool) -> BoxFut<'a, Submission> {
        assert_eq!(command, "/compact");
        self.note(if enter_only {
            "enter"
        } else {
            "type and enter"
        });
        Box::pin(ready(Submission::Submitted))
    }
}

#[tokio::test(start_paused = true)]
async fn command_ladder_renews_one_hold_and_releases_before_boundary_wait() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let held = Held {
        events: events.clone(),
        exact: false,
        wipe_succeeds: true,
        slow: true,
        renewal: Renewal::Renewed,
    };
    let submitted = submit_compact_command(held, "/compact", || {
        events.lock().unwrap().push("arm");
        ready(true)
    })
    .await;
    assert_eq!(submitted, Submission::Submitted);
    let events = events.lock().unwrap();
    assert!(events.starts_with(&["read", "prepare"]));
    assert!(events.ends_with(&["read", "wipe", "arm", "type and enter", "release"]));
    assert!(events.contains(&"renew"));
    assert_eq!(
        events.iter().filter(|event| **event == "release").count(),
        1
    );
}

#[tokio::test]
async fn command_ladder_uses_enter_only_for_exact_text_and_never_types_after_failed_wipe() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let held = Held {
        events: events.clone(),
        exact: true,
        wipe_succeeds: false,
        slow: false,
        renewal: Renewal::Renewed,
    };
    assert_eq!(
        submit_compact_command(held, "/compact", || {
            events.lock().unwrap().push("arm");
            ready(true)
        })
        .await,
        Submission::Submitted
    );
    assert_eq!(*events.lock().unwrap(), ["read", "arm", "enter", "release"]);
    events.lock().unwrap().clear();
    let held = Held {
        events: events.clone(),
        exact: false,
        wipe_succeeds: false,
        slow: false,
        renewal: Renewal::Renewed,
    };
    assert_eq!(
        submit_compact_command(held, "/compact", || async {
            panic!("failed wipe cannot arm the waiter")
        })
        .await,
        Submission::Refused
    );
    assert_eq!(
        *events.lock().unwrap(),
        ["read", "prepare", "read", "wipe", "release"]
    );
}

#[tokio::test]
async fn cancelling_command_ladder_drops_its_hold() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let held = Held {
        events: events.clone(),
        exact: false,
        wipe_succeeds: true,
        slow: true,
        renewal: Renewal::Renewed,
    };
    {
        let work = submit_compact_command(held, "/compact", || ready(true));
        tokio::pin!(work);
        tokio::select! {
            biased;
            _ = &mut work => panic!("slow preparation should still own the hold"),
            _ = ready(()) => {}
        }
    }
    assert_eq!(*events.lock().unwrap(), ["read", "prepare", "release"]);
}

#[tokio::test(start_paused = true)]
async fn lost_hold_before_command_refuses_without_wipe_or_arm() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let held = Held {
        events: events.clone(),
        exact: false,
        wipe_succeeds: true,
        slow: true,
        renewal: Renewal::Lost,
    };
    assert_eq!(
        submit_compact_command(held, "/compact", || async {
            panic!("lost hold must not arm")
        })
        .await,
        Submission::Refused
    );
    assert_eq!(
        *events.lock().unwrap(),
        ["read", "prepare", "renew", "release"]
    );
}

#[tokio::test]
async fn rejected_waiter_arm_refuses_even_with_exact_pending_command() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let held = Held {
        events: events.clone(),
        exact: true,
        wipe_succeeds: true,
        slow: false,
        renewal: Renewal::Renewed,
    };
    assert_eq!(
        submit_compact_command(held, "/compact", || {
            events.lock().unwrap().push("arm refused");
            ready(false)
        })
        .await,
        Submission::Refused
    );
    assert_eq!(*events.lock().unwrap(), ["read", "arm refused", "release"]);
}
