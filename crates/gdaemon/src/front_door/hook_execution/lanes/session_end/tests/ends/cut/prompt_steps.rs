//! Which keys the agent monitor's prompt steps type into a run's pane, and when they type
//! none (#27256). Every row that expects no key also runs a pass that must type one.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use gobby_core::family::ConfigEpoch;
use gobby_core::periodic::NativeStop;
use gobby_terminals::control::{ControlError, Inventory, Snapshot};
use gobby_terminals::leases::Registry;
use gobby_terminals::repository::Terminal;
use gobby_terminals::write::{
    Coordinator, Delivery, Kind, Runtime, Runtimes, Stage, Step, WriteFailure,
};
use tokio::sync::watch;

use super::run_cleanup::{OTHER_RUN, build, build_with, held, installed, seed_runs};
use super::*;
use crate::periodic::NativeStep;
use crate::periodic::natives::NativeContext;
use crate::periodic::prompt_steps::{
    PromptHost, approval_prompts, periodic_enters, queued_continuation_prompts, trust_prompts,
};
use crate::run_terminal::{RunHost, RunHostControl};
use crate::wake_host::{ResolvedRoute, TerminalRoute};

#[path = "stuck_steps.rs"]
mod stuck_steps;

const OTHER_PANE: &str = "5e5d0000-0000-4000-8000-0000000000b3";

const TRUST: &str = "fixture-trust\n\n\u{276f} 1. Yes, I trust this folder\n  2. No, exit\n";
/// The trusting row is two rows below the selected one, so two equal keys must both land.
const TRUST_BELOW: &str =
    "fixture-trust\n\n\u{276f} 1. No, exit\n  2. No, ask later\n  3. Yes, I trust this folder\n";
const APPROVAL: &str = "fixture-approval\nfirst command\n";
const NEXT_APPROVAL: &str = "fixture-approval\nsecond command\n";
const LOOP: &str = "fixture-loop\n";
const QUESTION: &str = "Which one?\n\n\u{276f} 1. Red\n  2. Blue\n";
const QUEUED: &str = "fixture-queued\nfixture-continuation\n";
const EMPTY_COMPOSER: &str = "fixture-empty\n";
const DRAFT: &str = "fixture-draft\n";
/// Neither composer rule matches it.
const ORDINARY: &str = "working on it\n";

/// The rules the fixture's provider is read with: rule id and the text it matches.
const RULES: [(&str, &str); 7] = [
    ("trust_prompt", "fixture-trust"),
    ("loop_prompt", "fixture-loop"),
    ("approval_prompt", "fixture-approval"),
    ("queued_message", "fixture-queued"),
    ("queued_continuation", "fixture-continuation"),
    ("composer_empty", "fixture-empty"),
    ("composer_draft", "fixture-draft"),
];

const PERIODIC: &str = "terminals.auto_enter_agent_terminals";
const INTERVAL: &str = "terminals.auto_enter_agent_interval_seconds";
const APPROVALS: &str = "terminals.auto_enter_approval_prompts";

/// The panes by host terminal id, with a record of every read and key.
struct Pane {
    /// A pane without a screen fails its read.
    screens: Mutex<BTreeMap<String, String>>,
    /// The host's refusals of the next reads.
    refusals: Mutex<VecDeque<&'static str>>,
    /// Host terminal id, mode and line limit of each read.
    reads: Mutex<Vec<(String, String, usize)>>,
    typed: Mutex<Vec<(Uuid, Step)>>,
    /// The answers of the next writes. Later writes are delivered.
    deliveries: Mutex<VecDeque<Result<Delivery, WriteFailure>>>,
    now: Mutex<Instant>,
}

struct Host(Arc<Pane>);

impl RunHost for Host {
    fn open(&self) -> BoxFut<'_, Result<Box<dyn RunHostControl>, ControlError>> {
        Box::pin(async { Ok(Box::new(Host(Arc::clone(&self.0))) as Box<dyn RunHostControl>) })
    }

    fn pid(&self) -> Option<u32> {
        None
    }
}

impl RunHostControl for Host {
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>> {
        panic!("a prompt step lists no terminals")
    }

    fn snapshot<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        mode: &'a str,
        _: usize,
        max_lines: usize,
    ) -> BoxFut<'a, Result<Snapshot, ControlError>> {
        Box::pin(async move {
            self.0
                .reads
                .lock()
                .unwrap()
                .push((host_terminal_id.into(), mode.into(), max_lines));
            if let Some(error) = self.0.refusals.lock().unwrap().pop_front() {
                return Err(ControlError::Host {
                    error: error.into(),
                    code: None,
                    detail: None,
                });
            }
            let screens = self.0.screens.lock().unwrap();
            let text = screens
                .get(host_terminal_id)
                .ok_or(ControlError::Closed)?
                .clone();
            Ok(Snapshot {
                mode: mode.into(),
                text,
                ..Snapshot::default()
            })
        })
    }

    fn kill_reporting<'a>(
        &'a mut self,
        _: &'a str,
        _: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>> {
        panic!("a prompt step kills no terminal")
    }
}

impl Runtime for Pane {
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFut<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            self.typed.lock().unwrap().push((terminal.id, step.clone()));
            let answer = self.deliveries.lock().unwrap().pop_front();
            answer.unwrap_or(Ok(Delivery::Delivered))
        })
    }

    fn write_with_input_revision<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
        ledger: Arc<tokio::sync::Mutex<gobby_terminals::composer_ledger::ComposerLedger>>,
        revision: u64,
    ) -> BoxFut<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            let current = ledger.lock().await.input_revision(
                &terminal.id.to_string(),
                terminal.host_epoch.as_deref().unwrap_or_default(),
            );
            if current != Some(revision) {
                return Err(WriteFailure {
                    stage: gobby_terminals::write::Stage::None,
                    code: "composer_input_changed".into(),
                    detail: "fixture input revision changed".into(),
                });
            }
            self.write(terminal, step).await
        })
    }
}

struct Route(ResolvedRoute);

impl TerminalRoute for Route {
    fn resolve(&self) -> Option<ResolvedRoute> {
        Some(self.0.clone())
    }
}

/// The steps of one daemon: they share the pane, the clock and what they remember of a run.
struct Rig {
    pane: Arc<Pane>,
    extensions: Extensions,
    settings: Vec<(&'static str, Value)>,
}

type Construct = fn(&NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>>;

impl Rig {
    /// Two running runs with a blocked attention entry each, `RUN` first. Only `RUN` has a
    /// pane, and it shows `screen`.
    async fn new(fixture: &Fixture, screen: &str) -> anyhow::Result<Self> {
        seed_runs(fixture).await?;
        let mut manifest = String::from("id = \"fixture\"\nversion = \"1\"\nengine = 1\n");
        for (rule, text) in RULES {
            manifest.push_str(&format!(
                "\n[[rules]]\nid = \"{rule}\"\nstate = \"idle\"\npriority = 10\n\
                 region = \"whole_recent\"\ncontains = [\"{text}\"]\n"
            ));
        }
        fixture
            .sql(&format!(
                "INSERT INTO detection_manifests (provider_id, version, engine, content, source)
                 VALUES ('fixture', '1', 1, $manifest${manifest}$manifest$, 'user')"
            ))
            .await?;
        let pane = Arc::new(Pane {
            screens: Mutex::default(),
            refusals: Mutex::default(),
            reads: Mutex::default(),
            typed: Mutex::default(),
            deliveries: Mutex::default(),
            now: Mutex::new(Instant::now()),
        });
        let (leases, _lifecycle) = Registry::new(16);
        let leases = Arc::new(leases);
        let runtime: Arc<dyn Runtime> = pane.clone();
        let coordinator = Arc::new(Coordinator::new(
            Arc::clone(&fixture.pool),
            Arc::clone(&leases),
            Runtimes {
                native: Some(runtime),
            },
        ));
        let clock = Arc::clone(&pane);
        let mut extensions = installed(
            handles(Arc::clone(&fixture.pool), &fixture.homes),
            Arc::new(Deliveries::default()),
        );
        extensions.insert(PromptHost {
            route: Arc::new(Route(ResolvedRoute {
                coordinator,
                leases,
            })),
            screen: Arc::new(Host(Arc::clone(&pane))),
            clock: Arc::new(move || *clock.now.lock().unwrap()),
            memory: Default::default(),
        });
        let rig = Self {
            pane,
            extensions,
            settings: vec![
                (PERIODIC, json!(true)),
                (INTERVAL, json!(30)),
                (APPROVALS, json!(true)),
            ],
        };
        bind_pane(fixture, RUN, PANE).await?;
        rig.show(PANE, screen);
        Ok(rig)
    }

    fn show(&self, pane: &str, screen: &str) {
        let mut screens = self.pane.screens.lock().unwrap();
        screens.insert(pane.into(), screen.into());
    }

    fn set(&mut self, key: &str, value: Value) {
        for (name, current) in &mut self.settings {
            if *name == key {
                *current = value.clone();
            }
        }
    }

    fn later(&self, seconds: u64) {
        *self.pane.now.lock().unwrap() += Duration::from_secs(seconds);
    }

    fn answer_next_writes(
        &self,
        answers: impl IntoIterator<Item = Result<Delivery, WriteFailure>>,
    ) {
        self.pane.deliveries.lock().unwrap().extend(answers);
    }

    /// Runs one pass of a step under the current settings and returns its count.
    async fn pass(&self, fixture: &Fixture, step: Construct) -> anyhow::Result<Option<u64>> {
        let config = ConfigEpoch {
            revision: 1,
            active_values: Arc::new(
                self.settings
                    .iter()
                    .map(|(key, value)| ((*key).to_owned(), value.clone()))
                    .collect(),
            ),
        };
        let step = build_with(fixture, self.extensions.clone(), config, step)?;
        let (_stop, stopped) = watch::channel(false);
        let outcome = step.run(NativeStop(stopped)).await;
        anyhow::ensure!(outcome.ok, "the step failed: {:?}", outcome.error);
        Ok(outcome.count)
    }

    /// Takes the keys typed since the last call, each with its terminal.
    fn typed(&self) -> Vec<(Uuid, String)> {
        let typed = std::mem::take(&mut *self.pane.typed.lock().unwrap());
        typed
            .into_iter()
            .map(|(terminal, step)| {
                assert_eq!(
                    (step.kind, step.submit),
                    (Kind::Key, false),
                    "only keys are typed"
                );
                (terminal, step.payload)
            })
            .collect()
    }

    /// Takes the reads made since the last call.
    fn reads(&self) -> Vec<(String, String, usize)> {
        std::mem::take(&mut *self.pane.reads.lock().unwrap())
    }
}

async fn bind_pane(fixture: &Fixture, run: &str, pane: &str) -> anyhow::Result<()> {
    fixture
        .sql(&format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                 project_id, agent_run_id, locator, locator_key, host_epoch)
             VALUES ('{pane}', 'native', 'gobby', 'live', 'spawn-{pane}', '{HUB}',
                 '{PROJECT}', '{run}', '{{\"host_terminal_id\": \"{pane}\"}}'::jsonb,
                 'pane-{pane}', 'fixture-epoch');
             UPDATE agent_runs SET terminal_id = '{pane}' WHERE id = '{run}'"
        ))
        .await
}

fn keys(pane: &str, keys: &[&str]) -> Vec<(Uuid, String)> {
    keys.iter()
        .map(|key| (uuid(pane), (*key).to_owned()))
        .collect()
}

fn read(mode: &str, lines: usize) -> Vec<(String, String, usize)> {
    vec![(PANE.into(), mode.into(), lines)]
}

fn refused() -> Result<Delivery, WriteFailure> {
    Err(WriteFailure {
        stage: Stage::None,
        code: "fixture".into(),
        detail: "fixture".into(),
    })
}

async fn attention(fixture: &Fixture, run: &str) -> anyhow::Result<Value> {
    Ok(held(fixture, run).await?["attention"].clone())
}

#[test]
fn a_loop_prompt_submits_y_once_and_preserves_resume_metadata_and_attention() -> anyhow::Result<()>
{
    run(async |fixture| {
        let rig = Rig::new(&fixture, LOOP).await?;
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET resume_metadata_json = '{{\"fixture\": true}}' WHERE id = '{RUN}'"
            ))
            .await?;
        let entry = crate::periodic::natives::registered()
            .find(|entry| entry.group == "agent-monitor" && entry.step == "loop-prompts")
            .expect("missing native loop-prompt entry");

        assert_eq!(rig.pass(&fixture, entry.construct).await?, Some(1));
        let typed = std::mem::take(&mut *rig.pane.typed.lock().unwrap());
        let [(terminal, step)] = typed.as_slice() else {
            panic!("expected one loop prompt submission, found {}", typed.len());
        };
        assert_eq!(*terminal, uuid(PANE));
        assert_eq!(
            (step.kind, step.payload.as_str(), step.submit),
            (Kind::Text, "y", true)
        );
        assert_eq!(attention(&fixture, RUN).await?, "blocked");

        rig.later(61);
        assert_eq!(rig.pass(&fixture, entry.construct).await?, Some(0));
        assert!(rig.pane.typed.lock().unwrap().is_empty());
        let metadata = fixture
            .json(
                "SELECT resume_metadata_json FROM agent_runs WHERE id = $1",
                RUN,
            )
            .await?;
        assert_eq!(
            metadata,
            json!({"fixture": true, "loop_dismissal_count": 1})
        );
        Ok(())
    })
}

/// T1, T3
#[test]
fn a_trust_prompt_is_answered_once_per_run() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = Rig::new(&fixture, TRUST).await?;

        assert_eq!(rig.pass(&fixture, trust_prompts).await?, Some(1));

        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        assert_eq!(rig.reads(), read("text", 15));
        assert_eq!(attention(&fixture, RUN).await?, Value::Null);
        assert_eq!(attention(&fixture, OTHER_RUN).await?, "blocked");

        assert_eq!(rig.pass(&fixture, trust_prompts).await?, Some(0));
        assert_eq!(rig.typed(), []);
        Ok(())
    })
}

/// T2
#[test]
fn the_trusting_row_is_selected_before_enter() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = Rig::new(&fixture, TRUST_BELOW).await?;

        assert_eq!(rig.pass(&fixture, trust_prompts).await?, Some(1));

        assert_eq!(rig.typed(), keys(PANE, &["down", "down", "enter"]));
        assert_eq!(attention(&fixture, RUN).await?, Value::Null);
        Ok(())
    })
}

/// T4
#[test]
fn a_key_sequence_that_breaks_off_is_tried_again() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = Rig::new(&fixture, TRUST_BELOW).await?;
        rig.answer_next_writes([Ok(Delivery::Delivered), refused()]);

        assert_eq!(rig.pass(&fixture, trust_prompts).await?, Some(0));

        assert_eq!(rig.typed(), keys(PANE, &["down", "down"]));
        assert_eq!(attention(&fixture, RUN).await?, "blocked");

        rig.show(PANE, TRUST);
        assert_eq!(rig.pass(&fixture, trust_prompts).await?, Some(1));
        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        Ok(())
    })
}

/// T5
#[test]
fn a_pane_without_a_trust_prompt_takes_no_key() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = Rig::new(&fixture, ORDINARY).await?;

        assert_eq!(rig.pass(&fixture, trust_prompts).await?, Some(0));

        assert_eq!(rig.typed(), []);
        assert_eq!(rig.reads(), read("text", 15));
        assert_eq!(attention(&fixture, RUN).await?, "blocked");

        rig.show(PANE, TRUST);
        assert_eq!(rig.pass(&fixture, trust_prompts).await?, Some(1));
        Ok(())
    })
}

/// A1, A3, A4
#[test]
fn an_approval_prompt_is_answered_once_until_the_pane_changes() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = Rig::new(&fixture, APPROVAL).await?;

        assert_eq!(rig.pass(&fixture, approval_prompts).await?, Some(1));

        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        assert_eq!(rig.reads(), read("text", 15));
        assert_eq!(attention(&fixture, RUN).await?, Value::Null);

        assert_eq!(rig.pass(&fixture, approval_prompts).await?, Some(0));
        assert_eq!(rig.typed(), []);

        rig.show(PANE, NEXT_APPROVAL);
        assert_eq!(rig.pass(&fixture, approval_prompts).await?, Some(1));
        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        Ok(())
    })
}

/// A2
#[test]
fn approval_prompts_are_left_alone_when_the_setting_is_off() -> anyhow::Result<()> {
    run(async |fixture| {
        let mut rig = Rig::new(&fixture, APPROVAL).await?;
        rig.set(APPROVALS, json!(false));

        assert_eq!(rig.pass(&fixture, approval_prompts).await?, Some(0));
        assert_eq!(rig.typed(), []);
        assert_eq!(rig.reads(), [], "no pane is read");

        rig.set(APPROVALS, json!(true));
        assert_eq!(rig.pass(&fixture, approval_prompts).await?, Some(1));
        Ok(())
    })
}

/// A5
#[test]
fn an_approval_whose_key_failed_is_answered_on_the_next_pass() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = Rig::new(&fixture, APPROVAL).await?;
        rig.answer_next_writes([refused()]);

        assert_eq!(rig.pass(&fixture, approval_prompts).await?, Some(0));
        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        assert_eq!(attention(&fixture, RUN).await?, "blocked");

        assert_eq!(rig.pass(&fixture, approval_prompts).await?, Some(1));
        assert_eq!(attention(&fixture, RUN).await?, Value::Null);
        Ok(())
    })
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Q1, Q2
#[test]
fn a_queued_continuation_is_logged_and_never_typed_into() -> anyhow::Result<()> {
    run(async |fixture| {
        let mut rig = Rig::new(&fixture, QUEUED).await?;
        let logs = Logs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _logging = tracing::subscriber::set_default(subscriber);

        rig.set(PERIODIC, json!(false));
        assert_eq!(
            rig.pass(&fixture, queued_continuation_prompts).await?,
            Some(0)
        );
        assert_eq!(rig.reads(), [], "no pane is read when the setting is off");

        rig.set(PERIODIC, json!(true));
        assert_eq!(
            rig.pass(&fixture, queued_continuation_prompts).await?,
            Some(0)
        );
        assert_eq!(rig.typed(), []);
        assert_eq!(rig.reads(), read("text", 30));
        let written = String::from_utf8(logs.0.lock().unwrap().clone())?;
        let lines: Vec<_> = written.lines().filter(|line| line.contains(RUN)).collect();
        assert_eq!(lines.len(), 1, "one line names the run: {written}");
        assert!(
            !written.contains("fixture-queued"),
            "no pane text is logged"
        );
        Ok(())
    })
}

/// E1, E2
#[test]
fn an_empty_composer_takes_one_enter_per_interval() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = Rig::new(&fixture, EMPTY_COMPOSER).await?;

        assert_eq!(rig.pass(&fixture, periodic_enters).await?, Some(1));
        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        assert_eq!(rig.reads(), read("ansi", 40));
        assert_eq!(
            attention(&fixture, RUN).await?,
            "blocked",
            "a periodic Enter answers no prompt"
        );

        rig.later(29);
        assert_eq!(rig.pass(&fixture, periodic_enters).await?, Some(0));
        assert_eq!(rig.typed(), []);
        assert_eq!(rig.reads(), [], "no pane is read before the interval ends");

        rig.later(1);
        assert_eq!(rig.pass(&fixture, periodic_enters).await?, Some(1));
        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        Ok(())
    })
}

/// E3
#[test]
fn an_answered_prompt_delays_the_periodic_enter() -> anyhow::Result<()> {
    for (screen, step) in [
        (TRUST, trust_prompts as Construct),
        (APPROVAL, approval_prompts as Construct),
    ] {
        run(async |fixture| {
            let rig = Rig::new(&fixture, screen).await?;
            assert_eq!(rig.pass(&fixture, step).await?, Some(1));
            rig.typed();
            rig.show(PANE, EMPTY_COMPOSER);

            assert_eq!(rig.pass(&fixture, periodic_enters).await?, Some(0));
            assert_eq!(rig.typed(), []);

            rig.later(30);
            assert_eq!(rig.pass(&fixture, periodic_enters).await?, Some(1));
            Ok(())
        })?;
    }
    Ok(())
}

/// E4, E5, E6
#[test]
fn the_periodic_enter_submits_no_draft_and_answers_no_dialog() -> anyhow::Result<()> {
    run(async |fixture| {
        let mut rig = Rig::new(&fixture, DRAFT).await?;
        rig.set(APPROVALS, json!(false));
        for screen in [DRAFT, TRUST, LOOP, QUESTION, APPROVAL] {
            rig.show(PANE, screen);
            assert_eq!(
                rig.pass(&fixture, periodic_enters).await?,
                Some(0),
                "{screen}"
            );
            assert_eq!(rig.typed(), [], "{screen}");
        }

        rig.set(APPROVALS, json!(true));
        assert_eq!(
            rig.pass(&fixture, periodic_enters).await?,
            Some(1),
            "an approval prompt that Gobby may answer holds nothing back"
        );
        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        Ok(())
    })
}

/// E7
#[test]
fn the_periodic_enter_can_be_switched_off() -> anyhow::Result<()> {
    run(async |fixture| {
        let mut rig = Rig::new(&fixture, EMPTY_COMPOSER).await?;
        rig.set(PERIODIC, json!(false));

        assert_eq!(rig.pass(&fixture, periodic_enters).await?, Some(0));
        assert_eq!(rig.typed(), []);
        assert_eq!(rig.reads(), [], "no pane is read");

        rig.set(PERIODIC, json!(true));
        assert_eq!(rig.pass(&fixture, periodic_enters).await?, Some(1));
        Ok(())
    })
}

/// E8a, E8b: a pane without text, one whose composer no rule knows and one the host no longer
/// has take the Enter; Python reads the last as empty text (`native_runtime.py:514-515`). Any
/// other failed read gives none: it raises before the key is sent.
#[test]
fn an_unknown_composer_takes_the_enter_unless_its_read_fails() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = Rig::new(&fixture, ORDINARY).await?;
        for screen in [ORDINARY, ""] {
            rig.show(PANE, screen);
            assert_eq!(
                rig.pass(&fixture, periodic_enters).await?,
                Some(1),
                "{screen:?}"
            );
            assert_eq!(rig.typed(), keys(PANE, &["enter"]), "{screen:?}");
            rig.later(30);
        }

        rig.pane.refusals.lock().unwrap().push_back("not_found");
        assert_eq!(rig.pass(&fixture, periodic_enters).await?, Some(1));
        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        rig.later(30);

        rig.pane.screens.lock().unwrap().clear();
        assert_eq!(rig.pass(&fixture, periodic_enters).await?, Some(0));
        assert_eq!(rig.typed(), []);
        Ok(())
    })
}

/// S1
#[test]
fn a_run_with_an_unresolved_recovery_is_not_read() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = Rig::new(&fixture, TRUST).await?;
        bind_pane(&fixture, OTHER_RUN, OTHER_PANE).await?;
        rig.show(OTHER_PANE, TRUST);
        fixture
            .sql(&format!(
                "UPDATE agent_runs SET resume_metadata_json =
                     resume_metadata_json || '{{\"reconciliation_pending\": true}}'::jsonb
                 WHERE id = '{RUN}'"
            ))
            .await?;

        assert_eq!(rig.pass(&fixture, trust_prompts).await?, Some(1));

        assert_eq!(rig.typed(), keys(OTHER_PANE, &["enter"]));
        assert_eq!(
            rig.reads(),
            [(OTHER_PANE.to_owned(), "text".to_owned(), 15)]
        );
        Ok(())
    })
}

/// S2
#[test]
fn a_pane_that_cannot_be_read_does_not_keep_the_next_one_back() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = Rig::new(&fixture, TRUST).await?;
        bind_pane(&fixture, OTHER_RUN, OTHER_PANE).await?;
        rig.pane.screens.lock().unwrap().clear();
        rig.show(OTHER_PANE, TRUST);

        assert_eq!(rig.pass(&fixture, trust_prompts).await?, Some(1));

        assert_eq!(rig.typed(), keys(OTHER_PANE, &["enter"]));
        assert_eq!(attention(&fixture, RUN).await?, "blocked");
        assert_eq!(attention(&fixture, OTHER_RUN).await?, Value::Null);
        Ok(())
    })
}

/// S3
#[test]
fn a_quarantined_terminal_is_answered_once_it_is_released() -> anyhow::Result<()> {
    run(async |fixture| {
        let rig = Rig::new(&fixture, TRUST).await?;
        fixture
            .sql(
                "UPDATE terminals SET automatic_write_quarantined_at = now(),
                     automatic_write_quarantine_action_key = 'fixture'",
            )
            .await?;

        assert_eq!(rig.pass(&fixture, trust_prompts).await?, Some(0));
        assert_eq!(rig.typed(), []);
        assert_eq!(attention(&fixture, RUN).await?, "blocked");

        fixture
            .sql(
                "UPDATE terminals SET automatic_write_quarantined_at = NULL,
                     automatic_write_quarantine_action_key = NULL",
            )
            .await?;
        assert_eq!(rig.pass(&fixture, trust_prompts).await?, Some(1));
        assert_eq!(rig.typed(), keys(PANE, &["enter"]));
        Ok(())
    })
}

/// S4
#[test]
fn no_prompt_step_is_built_without_the_daemons_host() -> anyhow::Result<()> {
    run(async |fixture| {
        for step in [
            trust_prompts as Construct,
            approval_prompts,
            queued_continuation_prompts,
            periodic_enters,
        ] {
            let without = installed(
                handles(Arc::clone(&fixture.pool), &fixture.homes),
                Arc::new(Deliveries::default()),
            );
            assert!(build(&fixture, without, step).is_err());
        }
        Ok(())
    })
}
