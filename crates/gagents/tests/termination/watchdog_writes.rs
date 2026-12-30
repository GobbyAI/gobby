use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{TimeDelta, Utc};
use gobby_agents::attention::{AttentionState, AttentionStore};
use gobby_agents::turn::{TurnEvidence, begin_turn};
use gobby_agents::watchdog_recovery::Applied;
use gobby_agents::watchdog_recovery::provider::{
    CapacityEpisode, block_interactive_capacity, interrupt_reasoning,
};
use gobby_core::postgres_pool::Pool;
use gobby_terminals::composer_ledger::{ComposerLedger, ComposerRead};
use gobby_terminals::leases::Registry;
use gobby_terminals::repository::Terminal;
use gobby_terminals::write::verified_submit::{VerifiedWrite, VerifiedWriteGuard};
use gobby_terminals::write::{
    BoxFuture, Coordinator, Delivery, Kind, Origin, Runtime, Runtimes, Step, WriteFailure,
};
use gobby_terminals::write_api::{Fence, TokenSlot};

use super::{Fixture, READ_ROW, RUN, ignore_transitions, seeded, session_for, terminal_for};

struct Pane {
    composer: Mutex<ComposerLedger>,
    writes: Mutex<Vec<&'static str>>,
    draft_after: Option<usize>,
}

impl Pane {
    fn type_draft(&self, terminal: &str) {
        self.composer.lock().unwrap().observe_write(
            terminal,
            Origin::Operator,
            &Step {
                kind: Kind::Input,
                payload: "operator draft".into(),
                submit: false,
            },
            true,
            0.0,
        );
    }
}

impl VerifiedWriteGuard for Pane {
    fn allows<'a>(&'a self, terminal: &'a Terminal, _: VerifiedWrite) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            !matches!(
                self.composer.lock().unwrap().read(&terminal.id.to_string()),
                ComposerRead::Draft { .. } | ComposerRead::Blocked(_)
            )
        })
    }
}

impl Runtime for Pane {
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            let write = match (step.kind, step.payload.as_str()) {
                (Kind::Key, "ctrl_c") => "ctrl_c",
                (Kind::Text | Kind::Paste, _) => "paste",
                (Kind::Key, "enter") => "enter",
                other => panic!("unexpected terminal write: {other:?}"),
            };
            let count = {
                let mut writes = self.writes.lock().unwrap();
                writes.push(write);
                writes.len()
            };
            let terminal = terminal.id.to_string();
            self.composer
                .lock()
                .unwrap()
                .observe_write(&terminal, Origin::Daemon, step, true, 0.0);
            if self.draft_after == Some(count) {
                self.type_draft(&terminal);
            }
            Ok(Delivery::Delivered)
        })
    }
}

#[test]
fn reasoning_rechecks_the_composer_before_control_paste_and_enter() {
    let expected = [
        (Some(1), &["ctrl_c"][..], false, true, true),
        (Some(2), &["ctrl_c", "paste"][..], false, true, true),
        (Some(0), &[][..], false, false, true),
        (None, &["ctrl_c", "paste", "enter"][..], true, false, false),
    ];
    let mut observed = Vec::new();
    for (draft_after, ..) in expected {
        let (fixture, _) = seeded("running", "live");
        let terminal = terminal_for(RUN);
        fixture.change_binding(&format!(
            "UPDATE terminals SET automatic_write_quarantined_at = NULL, \
             automatic_write_quarantine_action_key = NULL WHERE id = '{terminal}'"
        ));
        let pane = Arc::new(Pane {
            composer: Mutex::default(),
            writes: Mutex::default(),
            draft_after,
        });
        pane.composer
            .lock()
            .unwrap()
            .record_spawn(&terminal.to_string(), "synthetic-epoch");
        if draft_after == Some(0) {
            pane.type_draft(&terminal.to_string());
        }
        let (leases, _events) = Registry::new(16);
        let coordinator = Coordinator::new(
            Arc::new(fixture.armed_pool("gobby-gdaemon-watchdog-reasoning-writer")),
            Arc::new(leases),
            Runtimes {
                native: Some(pane.clone()),
            },
        );
        let slot = TokenSlot::default();
        let _lease = slot.install("synthetic-write-token".into());
        let fence = Fence::new(slot.clone(), slot.current().unwrap());
        let result = super::runtime().block_on(interrupt_reasoning(
            &coordinator,
            terminal,
            RUN,
            fence,
            Duration::from_millis(1),
            pane.as_ref(),
        ));
        let row = fixture.stored(READ_ROW, RUN);
        let unresolved = fixture.stored(
            "SELECT unresolved_writes::text FROM terminals WHERE id = $1",
            terminal,
        );
        drop(coordinator);
        fixture.teardown();

        assert_eq!(row["status"], "running");
        let writes = pane.writes.lock().unwrap().clone();
        let latched = unresolved
            .get(format!("reasoning-interrupt:{RUN}"))
            .is_some();
        let draft = matches!(
            pane.composer.lock().unwrap().read(&terminal.to_string()),
            ComposerRead::Draft { .. }
        );
        observed.push((
            draft_after,
            writes,
            result == Applied::Acknowledged,
            latched,
            draft,
        ));
    }
    let expected = expected.map(|(after, writes, delivered, latched, draft)| {
        (after, writes.to_vec(), delivered, latched, draft)
    });
    assert_eq!(
        observed, expected,
        "reasoning output, acknowledgement, latch and draft"
    );
}

async fn begin(pool: &Pool, turn: &str) -> i64 {
    let begun = begin_turn(
        pool,
        session_for(RUN),
        TurnEvidence {
            source: "synthetic-watchdog".into(),
            generation: None,
            provider_turn_key: Some(turn.into()),
            request_id: None,
            cursor: None,
            event_time: Utc::now(),
        },
        ignore_transitions(),
    )
    .await
    .unwrap();
    assert!(begun.applied);
    begun.generation
}

async fn active_card(attention: &AttentionStore) -> Option<AttentionState> {
    let entry = format!("session:{}", session_for(RUN));
    attention
        .snapshot()
        .await
        .unwrap()
        .states
        .into_iter()
        .find(|state| state.entry_id == entry && state.state.is_some())
}

#[test]
fn interactive_composer_attention_clears_only_the_matching_error_and_turn() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    super::runtime().block_on(async {
        let pool = Arc::new(fixture.armed_pool("gobby-gdaemon-watchdog-interactive-attention"));
        let attention = AttentionStore::new(
            pool.clone(),
            || (Utc::now(), Instant::now()),
            |_| Box::pin(async {}),
        );
        let generation = begin(&pool, "first-turn").await;
        let session = session_for(RUN);
        let sync = async |episode: CapacityEpisode, waiting| {
            episode
                .sync_composer_wait(&pool, &attention, session, waiting)
                .await
                .unwrap()
        };
        let first = CapacityEpisode {
            generation,
            error_line: 10,
            observed_at: Utc::now(),
        };
        assert!(sync(first, true).await);
        let first_card = active_card(&attention).await.unwrap();
        assert!(first_card.fingerprint.is_some());

        let newer = CapacityEpisode {
            error_line: first.error_line + 1,
            observed_at: first.observed_at + TimeDelta::milliseconds(1),
            ..first
        };
        assert!(sync(newer, true).await);
        let newer_card = active_card(&attention).await.unwrap();
        assert_ne!(first_card.fingerprint, newer_card.fingerprint);
        assert!(!sync(first, false).await);
        assert_eq!(active_card(&attention).await, Some(newer_card));
        assert!(sync(newer, false).await);
        assert_eq!(active_card(&attention).await, None);

        let next = begin(&pool, "next-turn").await;
        let current = CapacityEpisode {
            generation: next,
            observed_at: Utc::now(),
            ..newer
        };
        assert!(sync(current, true).await);
        let current_card = active_card(&attention).await.unwrap();
        assert!(!sync(newer, false).await);
        assert!(!sync(newer, true).await);
        assert_eq!(active_card(&attention).await, Some(current_card));
    });
    fixture.teardown();
}

#[test]
fn interactive_capacity_exhaustion_is_fenced_by_the_current_turn() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    super::runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-watchdog-interactive-exhaustion");
        let prior = begin(&pool, "first-turn").await;
        let current = begin(&pool, "next-turn").await;
        let session = session_for(RUN);
        assert_eq!(
            block_interactive_capacity(&pool, session, prior, ignore_transitions()).await,
            Applied::Refused
        );
        assert_eq!(
            block_interactive_capacity(&pool, session, current, ignore_transitions()).await,
            Applied::Acknowledged
        );
    });
    assert_eq!(fixture.stored(READ_ROW, RUN)["status"], "running");
    fixture.teardown();
}
