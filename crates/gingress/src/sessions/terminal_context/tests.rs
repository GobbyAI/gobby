use std::path::PathBuf;

use gobby_core::process_identity::ProcessBirthIdentity;
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::json;

use super::*;
use crate::sessions::test_support::{event, ready};

fn fixture_facts() -> ProcessFacts {
    ProcessFacts {
        birth: ProcessBirthIdentity {
            name: "fixture-seat".into(),
            created_at: 42.5,
        },
        argv: vec!["fixture-seat".into()],
        cwd: PathBuf::from("/seat"),
        parent_pid: 13,
    }
}

#[test]
fn site_row_27_node_event_skips_process_inspection() {
    let context = json!({
        "parent_pid": 51,
        "parent_create_time": 9.0,
        "parent_name": "unverified",
        "cwd": "",
        "terminal_type": "native",
        "terminal_label": "kept",
    });
    let context = context.as_object().expect("fixture context");
    let node = "00000000-0000-0000-0000-000000000001"
        .parse()
        .expect("fixture machine UUID");
    let rows = [
        Some(EpochScope::Remote(node)),
        Some(EpochScope::Local),
        None,
    ];
    let observed: Vec<_> = rows
        .into_iter()
        .map(|scope| {
            let mut reads = Vec::new();
            let output = enrich_terminal_context(Some(context), Some(" /seat "), scope, |pid| {
                reads.push(pid);
                Some(fixture_facts())
            });
            (output.map(Value::Object), reads)
        })
        .collect();
    let remote = json!({
        "parent_pid": 51, "cwd": "/seat", "terminal_type": "native", "terminal_label": "kept",
    });
    let local = json!({
        "parent_pid": 51, "parent_create_time": 42.5, "parent_name": "fixture-seat",
        "cwd": "/seat", "terminal_type": "native", "terminal_label": "kept",
    });
    assert_eq!(
        observed,
        vec![
            (Some(remote), vec![]),
            (Some(local.clone()), vec![51]),
            (Some(local), vec![51])
        ]
    );
}

#[test]
fn replaced_or_unreadable_process_never_proves_seat_ownership() {
    let rows = [
        (42.5, true),
        (42.0, true),
        (41.5, true),
        (12.5, true),
        (42.5, false),
    ];
    let observed: Vec<_> = rows
        .into_iter()
        .map(|(recorded_birth, readable)| {
            let mut reads = Vec::new();
            let matched = matching_process_facts(51, recorded_birth, |pid| {
                reads.push(pid);
                readable.then(fixture_facts)
            });
            (matched.map(|facts| facts.birth.created_at), reads)
        })
        .collect();
    assert_eq!(
        observed,
        vec![
            (Some(42.5), vec![51]),
            (Some(42.5), vec![51]),
            (None, vec![51]),
            (None, vec![51]),
            (None, vec![51])
        ]
    );
}

#[test]
fn uninspectable_local_codex_hook_drops_unverified_pane_hints() {
    let node = "00000000-0000-0000-0000-000000000001"
        .parse()
        .expect("fixture machine UUID");
    let context = json!({
        "parent_pid": 51,
        "parent_create_time": 9.0,
        "parent_name": "unverified",
        "gobby_terminal_id": "fixture-terminal",
        "gobby_pane_ref": "fixture-pane",
        "tty": "fixture-tty",
        "terminal_label": "kept",
    });
    let rows = [
        (SessionSource::Codex, EpochScope::Local),
        (SessionSource::Codex, EpochScope::Remote(node)),
        (SessionSource::Claude, EpochScope::Local),
    ];
    let observed: Vec<_> = rows
        .into_iter()
        .map(|(source, scope)| {
            let mut hook = event(HookEventType::SessionStart, source);
            hook.cwd = Some("/seat".into());
            hook.data.insert("terminal_context".into(), context.clone());
            // The isolated synchronous driver supplies no runtime process reader.
            ready(Box::pin(enrich_admitted_context(&mut hook, scope)));
            hook.data.remove("terminal_context")
        })
        .collect();
    assert_eq!(
        observed,
        vec![
            Some(json!({"terminal_label": "kept", "cwd": "/seat"})),
            Some(json!({
                "parent_pid": 51, "gobby_terminal_id": "fixture-terminal",
                "gobby_pane_ref": "fixture-pane", "tty": "fixture-tty",
                "terminal_label": "kept", "cwd": "/seat",
            })),
            Some(json!({
                "gobby_terminal_id": "fixture-terminal", "gobby_pane_ref": "fixture-pane",
                "tty": "fixture-tty", "terminal_label": "kept", "cwd": "/seat",
            })),
        ]
    );
}

/// Q2 of plan 27203 (FAIL at RED on the first refusal). A proven seat is recorded only when the
/// process ingress reads still has the proven birth. If it differs, or the process is gone, no
/// process identity is recorded. A birth the sender supplies changes nothing.
#[test]
fn a_proven_seat_is_recorded_only_with_its_proven_birth() {
    for supplied in [42.5, 9.0] {
        let context = json!({
            "parent_pid": 51, "parent_create_time": supplied, "tty": "seat-tty",
            "gobby_terminal_id": "seat-terminal", "terminal_label": "kept",
        });
        let enrich = |proven_birth, running: bool| {
            let context = context.as_object().cloned();
            let scope = Some(EpochScope::Local);
            enrich_owned_terminal_context(context, None, scope, proven_birth, |_| {
                running.then(fixture_facts)
            })
            .map(Value::Object)
        };
        let recorded = json!({
            "parent_pid": 51, "parent_create_time": 42.5, "parent_name": "fixture-seat",
            "tty": "seat-tty", "gobby_terminal_id": "seat-terminal", "terminal_label": "kept",
        });
        for proven_birth in [None, Some(42.5)] {
            let output = enrich(proven_birth, true);
            assert_eq!(output, Some(recorded.clone()), "{proven_birth:?}");
        }
        let refused = Some(json!({"terminal_label": "kept"}));
        assert_eq!(enrich(Some(40.5), true), refused, "another birth");
        assert_eq!(enrich(Some(42.5), false), refused, "a process that is gone");
    }
}

/// T1 (RED 5376, PASS guard). A local parent that is Codex's shared app-server worker names no
/// single session, so the whole process identity is cleared and nothing else is
/// (`record_local_parent`). No other test reached this branch.
#[test]
fn a_codex_shared_host_parent_clears_the_whole_process_identity() {
    let mut context: Map<String, Value> = PROCESS_IDENTITY_KEYS
        .iter()
        .map(|key| ((*key).to_owned(), json!(51)))
        .collect();
    context.insert("terminal_label".into(), json!("kept"));
    let mut reads = Vec::new();
    let output = enrich_terminal_context(Some(&context), None, Some(EpochScope::Local), |pid| {
        reads.push(pid);
        Some(ProcessFacts {
            birth: ProcessBirthIdentity {
                name: "codex".into(),
                created_at: 42.5,
            },
            argv: vec!["codex".into(), "--managed-daemon".into()],
            ..fixture_facts()
        })
    });
    assert_eq!(
        output.map(Value::Object),
        Some(json!({"terminal_label": "kept"}))
    );
    assert_eq!(reads, vec![51]);
}

/// A `codex` whose arguments read empty may be a shared host, so its identity goes too. With
/// readable arguments it stays the session's own CLI.
#[test]
fn a_codex_parent_without_arguments_clears_the_whole_process_identity() {
    let recorded = |argv: &[&str]| {
        let context: Map<String, Value> = PROCESS_IDENTITY_KEYS
            .iter()
            .map(|key| ((*key).to_owned(), json!(51)))
            .chain([("terminal_label".to_owned(), json!("kept"))])
            .collect();
        enrich_terminal_context(Some(&context), None, Some(EpochScope::Local), |_| {
            Some(ProcessFacts {
                birth: ProcessBirthIdentity {
                    name: "codex".into(),
                    created_at: 42.5,
                },
                argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
                ..fixture_facts()
            })
        })
        .expect("a terminal context")
    };
    let own = recorded(&["codex", "resume"]);
    assert_eq!(
        [&own["parent_pid"], &own["parent_name"]],
        [&json!(51), &json!("codex")],
        "a session's own CLI"
    );
    assert_eq!(
        Value::Object(recorded(&[])),
        json!({"terminal_label": "kept"}),
        "empty arguments"
    );
}
