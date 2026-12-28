//! Chats on a generation endpoint: what the CLI gets, switches, and a stop during a load.
use super::port::REFUSED_MODEL;
use super::*;
use crate::hosts::claude::ports::PreparedEndpoint;

const LIMIT_OF_ENDPOINT: u64 = 4_096;
/// Well below the time a model server may take to load a model.
const PROMPT: Duration = Duration::from_secs(3);

impl Fake {
    /// `endpoint:<server>/<name>` runs `<name>` on that server. `elsewhere` is a model of a
    /// third one.
    fn selected<'a>(&self, model: &'a str) -> Option<(u64, &'a str)> {
        let selected = model.strip_prefix("endpoint:");
        let (server, name) = match selected.and_then(|selected| selected.split_once('/')) {
            Some(("one", name)) => (100, name),
            Some((_, name)) => (200, name),
            None if model == "elsewhere" => (300, model),
            None => return None,
        };
        Some((server + self.state().script.revision, name))
    }

    pub(super) fn current(&self, model: &str) -> Option<u64> {
        let withdrawn = {
            let script = &mut self.state().script;
            script.compared.push(model.into());
            script.withdrawn
        };
        let (identity, _) = self.selected(model)?;
        (!withdrawn).then_some(identity)
    }

    pub(super) async fn prepared(&self, model: &str) -> Result<PreparedModel, String> {
        let selected = self.selected(model);
        let (held, fails) = {
            let script = &mut self.state().script;
            script.prepared.push(model.into());
            let withdrawn = script.withdrawn && selected.is_some();
            (script.prepare_held, script.prepare_fails || withdrawn)
        };
        if held {
            self.release_prepare.notified().await;
        }
        if fails || model == REFUSED_MODEL {
            return Err(PROVIDER_TEXT.into());
        }
        let Some((identity, name)) = selected else {
            return Ok(PreparedModel {
                name: model.into(),
                endpoint: None,
            });
        };
        Ok(PreparedModel {
            name: name.into(),
            endpoint: Some(PreparedEndpoint {
                identity,
                is_local: true,
                limit: Some(LIMIT_OF_ENDPOINT),
            }),
        })
    }
}

impl Rig {
    /// A rig whose stored chat runs on `model`.
    fn on(model: &'static str, body: &str) -> Self {
        let rig = Self::new(body);
        rig.fake.state().script.stored_model = Some(model);
        rig
    }

    async fn switch(&self, model: &str) -> Result<(), String> {
        self.recorder.hosts.switch_model(&target(), model).await
    }

    /// The `--model` of every process, in order.
    fn models(&self) -> Vec<String> {
        self.logged("start")
            .iter()
            .map(|start| argument(start, "--model").unwrap_or_default().to_owned())
            .collect()
    }

    /// The models the running process was changed to.
    fn changes(&self) -> Vec<Value> {
        self.logged("control")
            .into_iter()
            .filter(|control| control["request"]["subtype"] == "set_model")
            .map(|control| control["request"]["model"].clone())
            .collect()
    }

    fn live_model(&self) -> Option<String> {
        self.recorder.hosts.live_model(&target())
    }

    /// Whether a preparation of `model` has begun.
    async fn prepares(&self, model: &str) -> bool {
        eventually(|| {
            let prepared = &self.fake.state().script.prepared;
            prepared.iter().any(|prepared| prepared == model)
        })
        .await
    }

    fn hides_provider_text(&self) -> bool {
        !json!(self.frames()).to_string().contains(PROVIDER_TEXT)
    }
}

#[tokio::test]
async fn the_cli_gets_the_resolved_model_and_the_chat_keeps_the_selector() {
    // The CLI reports a model name of its own in each answer.
    let body = "while True:\n    opening()\n    request()\n    assistant([])\n    done()\n";
    let rig = Rig::on("endpoint:one/a", body);
    rig.turn("first").await;
    assert_eq!(rig.results(), [None]);
    assert_eq!(rig.models(), ["a"]);
    assert_eq!(rig.live_model().as_deref(), Some("endpoint:one/a"));
    let chat = rig.host.chat(&target()).unwrap();
    assert_eq!(chat.state().model.as_deref(), Some("endpoint:one/a"));
    let asked = rig.fake.state().script.windows.clone();
    assert_eq!(asked, [("a".to_owned(), Some(LIMIT_OF_ENDPOINT))]);
}

#[tokio::test]
async fn a_failed_preparation_starts_no_process() {
    let rig = Rig::on("endpoint:one/a", TURNS);
    rig.fake.state().script.prepare_fails = true;
    let last = rig.turn("first").await;
    assert!(last["type"].is_string(), "the turn ends");
    assert!(rig.logged("start").is_empty());
    assert!(rig.hides_provider_text());
}

#[tokio::test]
async fn a_switch_on_the_same_endpoint_keeps_the_process() {
    let rig = Rig::on("endpoint:one/a", TURNS);
    rig.turn("first").await;
    assert_eq!(rig.switch("endpoint:one/b").await, Ok(()));
    rig.turn("second").await;
    assert_eq!(rig.results(), [None, None]);
    assert_eq!(rig.models(), ["a"]);
    assert_eq!(rig.changes(), ["b"]);
    assert_eq!(rig.live_model().as_deref(), Some("endpoint:one/b"));
}

#[tokio::test]
async fn a_switch_to_or_from_another_endpoint_starts_a_new_process() {
    for (from, to, models) in [
        ("endpoint:one/a", "endpoint:two/a", ["a", "a"]),
        ("old", "endpoint:one/a", ["old", "a"]),
        ("endpoint:one/a", "next", ["a", "next"]),
    ] {
        let rig = Rig::on(from, TURNS);
        rig.turn("first").await;
        assert_eq!(rig.switch(to).await, Ok(()));
        rig.turn("second").await;
        assert_eq!(rig.results(), [None, None], "{from} {to}");
        assert_eq!(rig.models(), models, "{from} {to}");
        assert!(rig.changes().is_empty(), "{from} {to}");
        let starts = rig.logged("start");
        assert_eq!(argument(&starts[1], "--resume"), Some("fixture"));
    }
}

/// The identity covers the address and the key, so either change looks like this to the host.
#[tokio::test]
async fn a_changed_endpoint_of_the_same_name_starts_a_new_process() {
    let rig = Rig::on("endpoint:one/a", TURNS);
    rig.turn("first").await;
    rig.fake.state().script.revision = 1;
    assert_eq!(rig.switch("endpoint:one/b").await, Ok(()));
    rig.turn("second").await;
    assert_eq!(rig.models(), ["a", "b"]);
    assert!(rig.changes().is_empty());

    // The new process belongs to the changed endpoint.
    assert_eq!(rig.switch("endpoint:one/c").await, Ok(()));
    rig.turn("third").await;
    assert_eq!(rig.models(), ["a", "b"]);
    assert_eq!(rig.changes(), ["c"]);
}

/// The operator changed the address, the key or the protocol, and nobody switched the model.
#[tokio::test]
async fn a_turn_after_a_configuration_change_runs_in_a_new_process() {
    let rig = Rig::on("endpoint:one/a", TURNS);
    rig.fake.state().script.key = "first-key";
    rig.turn("first").await;
    {
        let script = &mut rig.fake.state().script;
        script.revision = 1;
        script.key = "second-key";
    }
    rig.turn("second").await;
    rig.turn("third").await;
    assert_eq!(rig.results(), [None, None, None]);
    assert_eq!(rig.models(), ["a", "a"], "one new process");
    let starts = rig.logged("start");
    assert_eq!(starts[0]["key"], "first-key");
    assert_eq!(starts[1]["key"], "second-key");
    assert_eq!(argument(&starts[1], "--resume"), Some("fixture"));
    assert_eq!(rig.logged("eof").len(), 1, "the old process has ended");
}

#[tokio::test]
async fn a_withdrawn_endpoint_ends_the_process_and_a_restored_one_resumes() {
    let rig = Rig::on("endpoint:one/a", TURNS);
    rig.turn("first").await;
    rig.fake.state().script.withdrawn = true;
    let last = rig.turn("second").await;
    assert_eq!(last["type"], "chat_error");
    assert_eq!(rig.models(), ["a"], "no process starts");
    assert_eq!(rig.logged("eof").len(), 1, "the old process has ended");
    let chat = rig.host.chat(&target()).unwrap();
    assert!(chat.state().process.is_none());

    rig.fake.state().script.withdrawn = false;
    rig.turn("third").await;
    assert_eq!(rig.results(), [None, Some(TurnStreamError::Internal), None]);
    assert_eq!(rig.models(), ["a", "a"]);
    let starts = rig.logged("start");
    assert_eq!(argument(&starts[1], "--resume"), Some("fixture"));
}

#[tokio::test]
async fn an_unchanged_endpoint_keeps_its_process_and_a_plain_model_is_not_compared() {
    for (model, name, compared) in [("endpoint:one/a", "a", true), ("old", "old", false)] {
        let rig = Rig::on(model, TURNS);
        rig.turn("first").await;
        rig.turn("second").await;
        assert_eq!(rig.results(), [None, None], "{model}");
        assert_eq!(rig.models(), [name], "{model}");
        let asked = rig.fake.state().script.compared.clone();
        assert!(asked.iter().all(|asked| *asked == model), "{model}");
        assert_eq!(!asked.is_empty(), compared, "{model}");
    }
}

#[tokio::test]
async fn a_model_the_cli_refuses_runs_in_a_new_process() {
    let body = format!(
        "def reply(frame):\n    \
             refused = frame['request']['subtype'] == 'set_model'\n    \
             send({{'type': 'control_response', 'response': {{\n        \
                 'subtype': 'error' if refused else 'success', 'error': '{PROVIDER_TEXT}',\n        \
                 'request_id': frame['request_id'], 'response': {{}}}}}})\n\n{TURNS}"
    );
    let rig = Rig::on("endpoint:one/a", &body);
    rig.turn("first").await;
    assert_eq!(rig.switch("endpoint:one/b").await, Ok(()));
    rig.turn("second").await;
    assert_eq!(rig.changes(), ["b"]);
    assert_eq!(rig.models(), ["a", "b"]);
    assert_eq!(rig.results(), [None, None]);
    assert_eq!(rig.live_model().as_deref(), Some("endpoint:one/b"));
    assert!(rig.hides_provider_text());
}

#[tokio::test]
async fn a_failed_switch_keeps_the_old_model_and_process() {
    for to in ["endpoint:one/b", "endpoint:two/b", "next"] {
        let rig = Rig::on("endpoint:one/a", TURNS);
        rig.turn("first").await;
        rig.fake.state().script.prepare_fails = true;
        assert!(rig.switch(to).await.is_err(), "{to}");
        assert_eq!(rig.live_model().as_deref(), Some("endpoint:one/a"));
        rig.turn("second").await;
        assert_eq!(rig.results(), [None, None], "{to}");
        assert_eq!(rig.models(), ["a"], "{to}");
        assert!(rig.changes().is_empty(), "{to}");
        // The failed switch did not touch what the next one is compared with.
        rig.fake.state().script.prepare_fails = false;
        assert_eq!(rig.switch("endpoint:one/c").await, Ok(()));
        assert_eq!(rig.changes(), ["c"], "{to}");
    }
}

#[tokio::test]
async fn a_new_process_after_a_switch_is_prepared_again() {
    let rig = Rig::on("endpoint:one/a", TURNS);
    rig.fake.state().script.key = "first-key";
    rig.turn("first").await;
    assert_eq!(rig.switch("endpoint:two/b").await, Ok(()));
    {
        let script = &mut rig.fake.state().script;
        script.key = "second-key";
        script.revision = 1;
        script.prepare_fails = true;
    }
    let last = rig.turn("second").await;
    assert_eq!(last["type"], "chat_error");
    assert_eq!(rig.models(), ["a"], "no process starts");
    assert!(rig.hides_provider_text());

    rig.fake.state().script.prepare_fails = false;
    rig.turn("third").await;
    assert_eq!(rig.results(), [None, Some(TurnStreamError::Internal), None]);
    assert_eq!(rig.models(), ["a", "b"]);
    let starts = rig.logged("start");
    assert_eq!(starts[0]["key"], "first-key");
    assert_eq!(starts[1]["key"], "second-key");
    let two = "endpoint:two/b";
    let prepared = rig.fake.state().script.prepared.clone();
    assert_eq!(prepared, ["endpoint:one/a", two, two, two]);
}

#[tokio::test]
async fn a_stop_ends_a_start_that_loads_a_model() {
    let rig = Rig::on("endpoint:one/a", TURNS);
    rig.fake.state().script.prepare_held = true;
    let stop = async {
        assert!(rig.prepares("endpoint:one/a").await);
        let stopped = tokio::time::timeout(PROMPT, rig.host.stop(&target())).await;
        // Lets the turn end where the stop did not end the preparation.
        rig.fake.release_prepare.notify_one();
        stopped
    };
    let (_, stopped) = tokio::join!(rig.send("chat_message", "first"), stop);
    assert!(matches!(stopped, Ok(Ok(_))), "the stop does not wait");
    assert!(rig.host.chat(&target()).is_none());
    assert!(rig.logged("start").is_empty());
}

/// The provider host's own stop, called without the registry gate that a turn's preparation
/// holds.
#[tokio::test]
async fn a_stop_ends_a_switch_that_loads_a_model() {
    let rig = Rig::new(TURNS);
    rig.turn("first").await;
    rig.fake.state().script.prepare_held = true;
    let target = target();
    let switch = tokio::time::timeout(PROMPT, rig.host.switch_model(&target, "endpoint:one/a"));
    let stop = async {
        assert!(rig.prepares("endpoint:one/a").await);
        let end = rig.recorder.hosts.end(&target, TurnEnd::Reset);
        tokio::time::timeout(PROMPT, end).await
    };
    let (switched, stopped) = tokio::join!(switch, stop);
    assert_eq!(stopped, Ok(Ok(())));
    assert!(matches!(switched, Ok(Err(_))), "the switch does not wait");
    assert_eq!(rig.logged("eof").len(), 1);

    rig.fake.state().script.prepare_held = false;
    rig.turn("second").await;
    assert_eq!(rig.results(), [None, None]);
    assert_eq!(rig.models(), ["old", "old"]);
}

/// The user's own way: a message that selects the endpoint model, then the Stop button.
#[tokio::test]
async fn a_stop_from_the_browser_ends_a_message_that_loads_a_model() {
    let rig = Rig::new(TURNS);
    rig.turn("first").await;
    rig.fake.state().script.prepare_held = true;
    let message = json!({
        "type": "chat_message", "conversation_id": ID, "request_id": "switched",
        "content": "hello", "model": "endpoint:one/a",
    });
    let message = rig.runtime.handle(&rig.connection, "chat_message", message);
    let stop = async {
        assert!(rig.prepares("endpoint:one/a").await);
        let stopped = tokio::time::timeout(PROMPT, rig.send("stop_chat", "stop")).await;
        // A preparation that outlives the stop would go on from here.
        rig.fake.release_prepare.notify_one();
        stopped
    };
    let (sent, stopped) = tokio::join!(message, stop);
    sent.unwrap();
    assert_eq!(stopped, Ok(()), "the stop does not wait");
    assert_eq!(rig.live_model().as_deref(), Some("old"));

    rig.fake.state().script.prepare_held = false;
    let second = rig.turn("second").await;
    assert_eq!(second["done"], true);
    assert_ne!(second["interrupted"], true);
    let frames = rig.frames();
    let ends: Vec<_> = frames
        .iter()
        .filter(|frame| frame["request_id"] == "switched")
        .collect();
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(ends[0]["done"], true);
    assert_eq!(ends[0]["interrupted"], true);
    assert_eq!(rig.results(), [None, None]);
    // The stopped message reached no process.
    assert_eq!(rig.logged("prompt").len(), 2);
    // The switch had taken the first process, so the old model runs in a new one.
    assert_eq!(rig.models(), ["old", "old"]);
    assert!(rig.changes().is_empty());
    assert_eq!(rig.live_model().as_deref(), Some("old"));
}

#[tokio::test]
async fn a_caller_that_goes_away_ends_the_switch() {
    let rig = Rig::new(TURNS);
    rig.turn("first").await;
    rig.fake.state().script.prepare_held = true;
    let target = target();
    {
        let switch = rig.host.switch_model(&target, "endpoint:one/a");
        let prepares = rig.prepares("endpoint:one/a");
        tokio::select! {
            _ = switch => panic!("the preparation is held"),
            prepares = prepares => assert!(prepares),
        }
    }
    rig.fake.release_prepare.notify_one();
    rig.fake.state().script.prepare_held = false;
    rig.turn("second").await;
    assert_eq!(rig.results(), [None, None]);
    assert_eq!(rig.models(), ["old"]);
    let chat = rig.host.chat(&target).unwrap();
    assert_eq!(chat.state().model.as_deref(), Some("old"));
}
