//! The prompt that a printed code answered, in the composer ledger of the native terminal host.
//!
//! The prompt was entered in TERMINAL one second before its hook, while no session held the pane.

use gobby_agents::attention::AttentionStore;
use gobby_terminals::composer_ledger::{ComposerLedger, ComposerRead};
use gobby_terminals::write::{Kind, Origin, Step};

use super::*;
use crate::codex_window_code::LinkedSubmit;
use crate::front_door::hook_execution::lanes::linked_submit;
use crate::wake_host::NativeComposerLedger;

const ENTERED: f64 = SUBMITTED as f64 - 1.0;
const LATER: f64 = SUBMITTED as f64 + 1.0;
const DRAFT: ComposerRead = ComposerRead::Draft { cursor_only: false };

/// The real port. It records which pane it was called for, and runs `first` before it settles:
/// that is after the link has committed.
struct Port {
    pool: Arc<Pool>,
    real: Arc<dyn LinkedSubmit>,
    first: Option<String>,
    calls: Mutex<Vec<(Uuid, Uuid)>>,
}

impl LinkedSubmit for Port {
    fn settle<'a>(&'a self, owner: &'a CodeOwner, terminal: Uuid) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let call = (owner.session, terminal);
            self.calls.lock().expect("calls").push(call);
            if let Some(sql) = &self.first {
                let client = self.pool.get().await.expect("a connection");
                client.batch_execute(sql).await.expect("the changed link");
            }
            self.real.settle(owner, terminal).await;
        })
    }
}

struct Composer {
    scene: Scene,
    ledger: Arc<NativeComposerLedger>,
    port: Arc<Port>,
}

impl Composer {
    /// `scene` with a ledger that tracks `panes`.
    async fn new(mut scene: Scene, panes: &[Uuid], first: Option<String>) -> Self {
        let pool = Arc::clone(&scene.fixture.pool);
        let ledger = Arc::new(NativeComposerLedger::default());
        for pane in panes {
            let mut open = ledger.0.lock().await;
            open.record_spawn(&pane.to_string(), EPOCH);
        }
        let attention = AttentionStore::new(
            Arc::clone(&pool),
            || (Utc::now(), std::time::Instant::now()),
            |_| Box::pin(async {}),
        );
        let ports = (Arc::clone(&pool), Arc::clone(&ledger), Arc::new(attention));
        let port = Arc::new(Port {
            real: linked_submit(ports.0, MACHINE, ports.1, ports.2),
            pool,
            first,
            calls: Mutex::default(),
        });
        let linker = Arc::into_inner(scene.linker).expect("the only linker");
        scene.linker = Arc::new(linker.with_linked_submit(port.clone()));
        Self {
            scene,
            ledger,
            port,
        }
    }

    async fn types(&self, pane: Uuid, kind: Kind, payload: &str, at: f64) {
        let step = Step {
            kind,
            payload: payload.into(),
            submit: false,
        };
        let mut ledger: tokio::sync::MutexGuard<'_, ComposerLedger> = self.ledger.0.lock().await;
        let _ = ledger.observe_write(&pane.to_string(), Origin::Operator, &step, true, at);
    }

    /// The operator types a prompt in `pane` and enters it.
    async fn enters_prompt(&self, pane: Uuid) {
        self.types(pane, Kind::Text, "prompt", ENTERED).await;
        self.types(pane, Kind::Key, "enter", ENTERED).await;
        assert_eq!(self.read(pane).await, Some(DRAFT), "an unsettled prompt");
    }

    async fn read(&self, pane: Uuid) -> Option<ComposerRead> {
        let ledger = self.ledger.0.lock().await;
        ledger.tracked_read_for_delivery(&pane.to_string())
    }

    fn calls(&self) -> Vec<(Uuid, Uuid)> {
        self.port.calls.lock().expect("calls").clone()
    }
}

/// FAIL at RED: the prompt stays a draft, which holds every wake of the seat.
#[test]
fn a_linked_code_settles_its_prompt() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let composer = Composer::new(scene, &[TERMINAL], None).await;
        composer.enters_prompt(TERMINAL).await;
        assert_eq!(composer.scene.prove(SESSION).await, BOUND);
        assert_eq!(composer.read(TERMINAL).await, Some(ComposerRead::Empty));
        assert_eq!(composer.calls(), [(SESSION, TERMINAL)]);
        Ok(())
    })
}

/// FAIL at RED: nothing is asked to settle. The session moves to another pane after the link has
/// committed and before the ledger changes. Both panes hold an Enter that is old enough, and
/// neither is settled.
#[test]
fn a_link_that_moved_settles_neither_pane() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let other = format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                    project_id, locator, locator_key, host_epoch)
             VALUES ('{OTHER_TERMINAL}', 'native', 'gobby', 'live', 'other', '{MACHINE}',
                     '{PROJECT}', '{{\"host_terminal_id\": \"slot-2\"}}',
                     'native:{EPOCH}:slot-2', '{EPOCH}')"
        );
        scene.sql(&other).await?;
        let moved = format!(
            "UPDATE terminals SET session_id = NULL WHERE id = '{TERMINAL}';
             UPDATE terminals SET session_id = '{SESSION}', last_bound_session_id = '{SESSION}'
             WHERE id = '{OTHER_TERMINAL}'"
        );
        let panes = [TERMINAL, OTHER_TERMINAL];
        let composer = Composer::new(scene, &panes, Some(moved)).await;
        for pane in panes {
            composer.enters_prompt(pane).await;
        }
        assert_eq!(composer.scene.prove(SESSION).await, BOUND);
        assert_eq!(composer.calls(), [(SESSION, TERMINAL)]);
        for pane in panes {
            assert_eq!(composer.read(pane).await, Some(DRAFT), "{pane}");
        }
        Ok(())
    })
}

/// Control: words typed after the prompt stay a draft.
#[test]
fn words_typed_after_the_prompt_stay_a_draft() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let composer = Composer::new(scene, &[TERMINAL], None).await;
        composer.enters_prompt(TERMINAL).await;
        composer.types(TERMINAL, Kind::Text, "draft", LATER).await;
        assert_eq!(composer.scene.prove(SESSION).await, BOUND);
        assert_eq!(composer.read(TERMINAL).await, Some(DRAFT));
        Ok(())
    })
}

/// Control: an Enter after the prompt's hook is another submit, which this code does not cover.
#[test]
fn an_enter_after_the_prompt_stays_unsettled() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let composer = Composer::new(scene, &[TERMINAL], None).await;
        composer.types(TERMINAL, Kind::Text, "next", LATER).await;
        composer.types(TERMINAL, Kind::Key, "enter", LATER).await;
        assert_eq!(composer.scene.prove(SESSION).await, BOUND);
        assert_eq!(composer.read(TERMINAL).await, Some(DRAFT));
        Ok(())
    })
}

/// Control: a pane that the ledger does not track stays untracked.
#[test]
fn an_untracked_pane_is_not_adopted() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let composer = Composer::new(scene, &[OTHER_TERMINAL], None).await;
        assert_eq!(composer.scene.prove(SESSION).await, BOUND);
        assert_eq!(composer.read(TERMINAL).await, None);
        Ok(())
    })
}

/// Control: a code that links no pane settles nothing.
#[test]
fn a_refused_code_settles_nothing() -> anyhow::Result<()> {
    with_scene(async |scene| {
        let composer = Composer::new(scene, &[TERMINAL], None).await;
        composer.enters_prompt(TERMINAL).await;
        composer.scene.fail().await;
        assert!(composer.calls().is_empty(), "{:?}", composer.calls());
        assert_eq!(composer.read(TERMINAL).await, Some(DRAFT));
        Ok(())
    })
}
