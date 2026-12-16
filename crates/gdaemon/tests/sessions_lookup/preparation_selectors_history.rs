use std::sync::Arc;

use gobby_daemon::hook_preparation_reads::read_preparation_selection;
use gobby_ingress::sessions::preparation::{SelectedSession, Selection};
use gobby_sessions::{hook_rows::HookRows, mutate::StatusSink};
use gobby_workflows::engine::driver::PassProject;
use serde_json::json;

use super::{AWAY, MACHINE, PROJECT, preparation_event, seeded};

#[test]
fn compact_search_bounds_newest_rows_inside_the_admitted_scope() {
    const IN_WINDOW: &str = "52000000-0000-4000-8000-000000000250";
    const OUTSIDE_WINDOW: &str = "52000000-0000-4000-8000-000000000251";
    let in_window = json!({"parent_pid": 424242, "parent_create_time": 1700000000.25});
    let outside_window = json!({"parent_pid": 424243, "parent_create_time": 1700000001.25});
    seeded(
        &format!(
            "UPDATE sessions SET created_at = '2000-01-01';
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, created_at, terminal_context)
             VALUES ('{IN_WINDOW}', 'compact-boundary-in', '{MACHINE}', 'claude', '{PROJECT}', 'awaiting_handoff', '2020-01-02', '{in_window}'),
                    ('{OUTSIDE_WINDOW}', 'compact-boundary-out', '{MACHINE}', 'claude', '{PROJECT}', 'awaiting_handoff', '2020-01-01', '{outside_window}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, created_at)
             SELECT gen_random_uuid(), 'compact-history-' || n, '{MACHINE}'::uuid, 'claude', '{PROJECT}'::uuid, 'expired', '2020-01-03'::timestamptz
             FROM generate_series(1, 249) AS n;
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, created_at)
             VALUES (gen_random_uuid(), 'compact-away-newer', '{MACHINE}', 'claude', '{AWAY}', 'active', '2020-01-04');"
        ),
        async move |pool| {
            let machine = MACHINE.parse().unwrap();
            let project = PassProject::Project(PROJECT.parse().unwrap());
            let sink: StatusSink = Arc::new(|_| panic!("a selector must not dispatch session effects"));
            let rows = HookRows::new(&pool, &sink, None, machine);
            let mut event = preparation_event("compact-boundary");
            event.data.insert("terminal_context".into(), in_window);
            let hit = read_preparation_selection(&rows, machine, project, &event, Selection::Compact).await;
            event.data.insert("terminal_context".into(), outside_window);
            let miss = read_preparation_selection(&rows, machine, project, &event, Selection::Compact).await;
            assert!(matches!(hit, Ok(SelectedSession::Candidate(candidate)) if candidate.row.id == IN_WINDOW));
            assert_eq!(miss, Ok(SelectedSession::Miss));
        },
    );
}
