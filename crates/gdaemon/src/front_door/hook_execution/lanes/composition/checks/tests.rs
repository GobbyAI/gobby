//! Rows T5, T6 and H of plan 5147/5148: how the door parses a terminal context, whether a
//! recorded seat still runs, and the health gate. Hub-free.

use std::cell::RefCell;
use std::process::Command;

use gobby_core::process_identity::table;
use serde_json::json;

use super::*;

type Asked = (u32, Option<f64>, u32, f64);

/// `sender_in_seat` over two contexts, with a walk that records what it is asked and answers
/// `answer`. Returns the verdict and the walk's question, if it was asked one.
fn ask(sender: &Value, seat: &Value, answer: bool) -> (bool, Option<Asked>) {
    let asked = RefCell::new(None);
    let verdict = sender_in_seat(Some(sender), Some(seat), |a, b, c, d| {
        *asked.borrow_mut() = Some((a, b, c, d));
        answer
    });
    (verdict, asked.into_inner())
}

fn seat() -> Value {
    json!({"parent_pid": 4242, "parent_create_time": 1_766_998_000.5})
}

/// T5 (FAIL at RED on the accepted forms). Pids and start times parse as Python's
/// `hook_sender_belongs_to_seat`: a number or text holding an integer for a pid; a number or
/// text holding a number for a start time.
#[test]
fn t5_accepted_forms_reach_the_walk() {
    for (sender, seat, expected) in [
        (
            json!({"parent_pid": 31, "parent_create_time": 1_766_998_100}),
            seat(),
            (31, Some(1_766_998_100.0), 4242, 1_766_998_000.5),
        ),
        (
            json!({"parent_pid": "31", "parent_create_time": "1766998100.25"}),
            json!({"parent_pid": " 4242 ", "parent_create_time": "1766998000"}),
            (31, Some(1_766_998_100.25), 4242, 1_766_998_000.0),
        ),
        (
            json!({"parent_pid": "+31"}),
            seat(),
            (31, None, 4242, 1_766_998_000.5),
        ),
        (
            json!({"parent_pid": 31, "parent_create_time": null}),
            seat(),
            (31, None, 4242, 1_766_998_000.5),
        ),
    ] {
        let (verdict, asked) = ask(&sender, &seat, true);
        assert_eq!(asked, Some(expected), "{sender} in {seat}");
        assert!(verdict, "the walk's answer stands: {sender}");
    }
    let (verdict, asked) = ask(&json!({"parent_pid": 31}), &seat(), false);
    assert!(asked.is_some() && !verdict, "a refusing walk refuses");
}

/// T5 (guard). Every other form is refused before any walk: a bool, zero, negative, fractional
/// or missing pid; a sender start time that is a bool, unparsable, NaN or infinite; a seat with
/// no start time, or one that does not parse; a context that is not an object.
#[test]
fn t5_refused_forms_never_walk() {
    let sender = |pid: Value| json!({"parent_pid": pid, "parent_create_time": 1_766_998_100});
    let mut cases = vec![
        (sender(json!(true)), seat()),
        (sender(json!(0)), seat()),
        (sender(json!(-31)), seat()),
        (sender(json!("-31")), seat()),
        (sender(json!(31.0)), seat()),
        (sender(json!("31.5")), seat()),
        (sender(json!("")), seat()),
        (sender(json!(null)), seat()),
        (sender(json!(u64::MAX)), seat()),
        (json!({"parent_create_time": 1_766_998_100}), seat()),
        (
            sender(json!(31)),
            json!({"parent_pid": false, "parent_create_time": 1.0}),
        ),
        (
            sender(json!(31)),
            json!({"parent_pid": 0, "parent_create_time": 1.0}),
        ),
        (sender(json!(31)), json!({"parent_pid": 4242})),
        (
            sender(json!(31)),
            json!({"parent_pid": 4242, "parent_create_time": true}),
        ),
        (
            sender(json!(31)),
            json!({"parent_pid": 4242, "parent_create_time": "soon"}),
        ),
        (
            sender(json!(31)),
            json!({"parent_pid": 4242, "parent_create_time": "nan"}),
        ),
        (
            sender(json!(31)),
            json!({"parent_pid": 4242, "parent_create_time": "inf"}),
        ),
        (
            sender(json!(31)),
            json!({"parent_pid": 4242, "parent_create_time": [1]}),
        ),
        (json!("31"), seat()),
        (sender(json!(31)), json!([4242])),
    ];
    for start in [
        json!(true),
        json!("soon"),
        json!("nan"),
        json!("inf"),
        json!("-infinity"),
        json!({}),
    ] {
        cases.push((
            json!({"parent_pid": 31, "parent_create_time": start}),
            seat(),
        ));
    }
    for (sender, seat) in cases {
        let (verdict, asked) = ask(&sender, &seat, true);
        assert_eq!(asked, None, "{sender} in {seat} walks nothing");
        assert!(!verdict, "{sender} in {seat}");
    }
    assert!(
        !sender_in_seat(None, Some(&seat()), |_, _, _, _| true),
        "no sender context"
    );
    assert!(
        !sender_in_seat(Some(&json!({"parent_pid": 31})), None, |_, _, _, _| true),
        "no seat context"
    );
}

fn row(terminal_context: Option<Value>) -> BindingRow {
    BindingRow {
        id: "11111111-2222-4333-8444-555555555555".to_owned(),
        machine_id: None,
        project_id: "5d0c0e4e-1f2a-4b3c-8d4e-5f6a7b8c9d0e".to_owned(),
        source: "claude".to_owned(),
        external_id: "claude-external-1".to_owned(),
        session_type: "terminal".to_owned(),
        terminal_context,
    }
}

/// T6 (FAIL at RED on the live row). A row whose recorded CLI runs is alive; one whose process
/// has exited and been reaped, or that records no pid or no start time, is not.
#[tokio::test]
async fn t6_a_live_seat_row_is_alive_and_a_dead_one_is_not() -> std::io::Result<()> {
    let own = std::process::id();
    let started = table::start_time(own).ok_or_else(|| std::io::Error::other("no start"))?;
    let live = row(Some(
        json!({"parent_pid": own, "parent_create_time": started}),
    ));
    assert!(DoorTerminal.recorded_process_is_alive(&live).await, "live");

    let mut child = Command::new("true").spawn()?;
    let pid = child.id();
    let child_started = table::start_time(pid);
    child.wait()?;
    let dead = row(Some(
        json!({"parent_pid": pid, "parent_create_time": child_started.unwrap_or(1.0)}),
    ));
    assert!(
        !DoorTerminal.recorded_process_is_alive(&dead).await,
        "reaped"
    );

    for context in [
        None,
        Some(json!({})),
        Some(json!({"parent_pid": own})),
        Some(json!({"parent_create_time": started})),
    ] {
        assert!(
            !DoorTerminal
                .recorded_process_is_alive(&row(context.clone()))
                .await,
            "{context:?}"
        );
    }
    Ok(())
}

/// H (guard). The health gate lets every hook through and names no restart.
#[tokio::test]
async fn h_the_gate_lets_a_hook_through() {
    let status = DoorHealth.cached_status();
    assert!(matches!(status, Ok(HealthStatus { ready: true, .. })));
    assert!(matches!(DoorHealth.check_now().await, Ok(true)));
    assert!(matches!(
        DoorHealth.restart_source(Duration::from_secs(60)),
        Ok(None)
    ));
}
