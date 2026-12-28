//! The operator gate answers as Python's `operator_destination`
//! (`src/gobby/mcp_proxy/tools/communications.py`) and `resolve_operator_conversation`
//! (`src/gobby/communications/manager.py`) do, over a directory the test fills.
//!
//! The grant comes only from the installed definition the caller's `_agent_type` names, in
//! the caller's project; every lookup failure answers fixed text.

use std::sync::Mutex;

use gobby_comms::attachment_send::operator::{
    ACTIVE_TELEGRAM_REQUIRED, DIRECTORY_UNAVAILABLE, DirectoryCall, DirectoryError, InstalledAgent,
    NO_LINKED_IDENTITY, NO_RECORDED_DM, NOT_PERMITTED, NOT_PERMITTED_ON_CHANNEL,
    ONE_ENROLLED_OPERATOR_REQUIRED, ONE_PROJECT_CHANNEL_REQUIRED, OperatorDirectory,
    OperatorIdentity, REGISTERED_CALLER_REQUIRED, operator_destination,
};
use gobby_comms::model::ChannelConfig;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const CALLER: &str = "5e55e55e-0000-4000-8000-000000000001";
const PROJECT: &str = "7c1d2e3f-0000-4000-8000-0000000000c3";
const OTHER_PROJECT: &str = "7c1d2e3f-0000-4000-8000-0000000000d3";
const AGENT: &str = "synthetic-operator-agent";
const CHANNEL: &str = "synthetic-telegram";
const CHANNEL_ID: Uuid = Uuid::from_u128(0x5b0c7a1e_3f2d_4c8a_9e61_0c0a0c0a0002);

/// The lookups that can fail, by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lookup {
    CallerProject,
    AgentType,
    InstalledAgent,
    Channels,
    ActiveChannel,
    Identity,
}

struct Directory {
    project: Option<String>,
    agent_type: Option<Value>,
    agent: Option<InstalledAgent>,
    channels: Vec<ChannelConfig>,
    active: Vec<ChannelConfig>,
    identity: Option<Map<String, Value>>,
    failing: Option<Lookup>,
    calls: Mutex<Vec<(Lookup, String)>>,
}

impl Directory {
    /// A caller the gate admits: an enabled definition with the grant, one project-bound
    /// Telegram channel whose only enrolled operator has a recorded DM.
    fn granted() -> Self {
        let channel = telegram(CHANNEL, PROJECT, json!(["700001"]));
        Self {
            project: Some(PROJECT.to_owned()),
            agent_type: Some(json!(AGENT)),
            agent: Some(InstalledAgent {
                enabled: true,
                operator_messaging: true,
                communications_admin: false,
            }),
            channels: vec![channel.clone()],
            active: vec![channel],
            identity: Some(object(json!({"telegram_dm_conversation_id": "700001"}))),
            failing: None,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(Lookup, String)> {
        self.calls
            .lock()
            .map(|calls| calls.clone())
            .unwrap_or_default()
    }

    fn answer<T: Send + 'static>(
        &self,
        lookup: Lookup,
        key: String,
        value: T,
    ) -> DirectoryCall<'_, T> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push((lookup, key));
        }
        let failed = self.failing == Some(lookup);
        Box::pin(async move {
            if failed {
                Err(DirectoryError)
            } else {
                Ok(value)
            }
        })
    }
}

impl OperatorDirectory for Directory {
    fn caller_project<'a>(&'a self, session_id: &'a str) -> DirectoryCall<'a, Option<String>> {
        self.answer(
            Lookup::CallerProject,
            session_id.to_owned(),
            self.project.clone(),
        )
    }

    fn agent_type<'a>(&'a self, session_id: &'a str) -> DirectoryCall<'a, Option<Value>> {
        self.answer(
            Lookup::AgentType,
            session_id.to_owned(),
            self.agent_type.clone(),
        )
    }

    fn installed_agent<'a>(
        &'a self,
        name: &'a str,
        project_id: &'a str,
    ) -> DirectoryCall<'a, Option<InstalledAgent>> {
        self.answer(
            Lookup::InstalledAgent,
            format!("{name}@{project_id}"),
            self.agent,
        )
    }

    fn channels<'a>(&'a self) -> DirectoryCall<'a, Vec<ChannelConfig>> {
        self.answer(Lookup::Channels, String::new(), self.channels.clone())
    }

    fn active_channel<'a>(&'a self, name: &'a str) -> DirectoryCall<'a, Option<ChannelConfig>> {
        let channel = self
            .active
            .iter()
            .find(|channel| channel.name == name)
            .cloned();
        self.answer(Lookup::ActiveChannel, name.to_owned(), channel)
    }

    fn identity<'a>(
        &'a self,
        channel_id: Uuid,
        external_user_id: &'a str,
    ) -> DirectoryCall<'a, Option<OperatorIdentity>> {
        self.answer(
            Lookup::Identity,
            format!("{channel_id}/{external_user_id}"),
            self.identity.clone().map(|metadata| OperatorIdentity {
                id: Uuid::from_u128(1),
                metadata,
            }),
        )
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn telegram(name: &str, project: &str, allow_from: Value) -> ChannelConfig {
    ChannelConfig {
        id: CHANNEL_ID,
        channel_type: "telegram".to_owned(),
        name: name.to_owned(),
        enabled: true,
        config_json: object(json!({"allow_from": allow_from, "operator_project_id": project})),
        webhook_secret: None,
    }
}

async fn gate(directory: &Directory) -> Result<String, String> {
    operator_destination(directory, Some(CALLER), CHANNEL).await
}

/// The admitted caller gets the operator's DM chat id, without `dm:`, and the gate looked
/// the definition up by the caller's `_agent_type` in the caller's project, and the identity
/// by the channel's only enrolled sender.
#[tokio::test]
async fn a_granted_caller_gets_the_operator_dm() {
    let directory = Directory::granted();
    assert_eq!(gate(&directory).await, Ok("700001".to_owned()));
    let calls = directory.calls();
    assert!(
        calls.contains(&(Lookup::CallerProject, CALLER.to_owned())),
        "{calls:?}"
    );
    assert!(
        calls.contains(&(Lookup::InstalledAgent, format!("{AGENT}@{PROJECT}"))),
        "{calls:?}"
    );
    assert!(
        calls.contains(&(Lookup::Identity, format!("{CHANNEL_ID}/700001"))),
        "{calls:?}"
    );
}

/// No calling session, or one no row has, answers the registered-caller refusal; with no
/// session nothing is looked up.
#[tokio::test]
async fn a_caller_must_be_registered() {
    let directory = Directory::granted();
    assert_eq!(
        operator_destination(&directory, None, CHANNEL).await,
        Err(REGISTERED_CALLER_REQUIRED.to_owned())
    );
    assert!(directory.calls().is_empty());
    let directory = Directory {
        project: None,
        ..Directory::granted()
    };
    assert_eq!(
        gate(&directory).await,
        Err(REGISTERED_CALLER_REQUIRED.to_owned())
    );
    assert_eq!(
        REGISTERED_CALLER_REQUIRED,
        "Operator messaging requires a registered caller"
    );
}

/// No `_agent_type`, one that is not a non-empty string, no installed definition, or a
/// disabled one answers the not-permitted refusal; a definition without the grant answers
/// the channel refusal.
#[tokio::test]
async fn the_grant_comes_only_from_the_installed_definition() {
    for agent_type in [None, Some(json!("")), Some(json!(7)), Some(json!([AGENT]))] {
        let directory = Directory {
            agent_type: agent_type.clone(),
            ..Directory::granted()
        };
        assert_eq!(
            gate(&directory).await,
            Err(NOT_PERMITTED.to_owned()),
            "{agent_type:?}"
        );
    }
    let missing = Directory {
        agent: None,
        ..Directory::granted()
    };
    assert_eq!(gate(&missing).await, Err(NOT_PERMITTED.to_owned()));
    let disabled = Directory {
        agent: Some(InstalledAgent {
            enabled: false,
            operator_messaging: true,
            communications_admin: false,
        }),
        ..Directory::granted()
    };
    assert_eq!(gate(&disabled).await, Err(NOT_PERMITTED.to_owned()));
    let ungranted = Directory {
        agent: Some(InstalledAgent {
            enabled: true,
            operator_messaging: false,
            communications_admin: false,
        }),
        ..Directory::granted()
    };
    assert_eq!(
        gate(&ungranted).await,
        Err(NOT_PERMITTED_ON_CHANNEL.to_owned())
    );
    assert_eq!(
        NOT_PERMITTED,
        "Caller is not permitted to message the operator"
    );
    assert_eq!(
        NOT_PERMITTED_ON_CHANNEL,
        "Caller is not permitted to message the operator on this channel"
    );
}

/// Only enabled Telegram channels bound to the caller's project count, and exactly one must;
/// a call naming another channel is refused.
#[tokio::test]
async fn exactly_one_project_bound_telegram_channel_is_permitted() {
    let mut disabled = telegram(CHANNEL, PROJECT, json!(["700001"]));
    disabled.enabled = false;
    let mut slack = telegram("synthetic-slack", PROJECT, json!(["700001"]));
    slack.channel_type = "slack".to_owned();
    let other = telegram("synthetic-other", OTHER_PROJECT, json!(["700001"]));
    let mut numeric = telegram("synthetic-numeric", PROJECT, json!(["700001"]));
    numeric
        .config_json
        .insert("operator_project_id".to_owned(), json!(7));
    for channels in [
        vec![],
        vec![disabled, slack, other, numeric],
        vec![
            telegram(CHANNEL, PROJECT, json!(["700001"])),
            telegram("synthetic-second", PROJECT, json!(["700001"])),
        ],
    ] {
        let names: Vec<String> = channels
            .iter()
            .map(|channel| channel.name.clone())
            .collect();
        let directory = Directory {
            channels,
            ..Directory::granted()
        };
        assert_eq!(
            gate(&directory).await,
            Err(ONE_PROJECT_CHANNEL_REQUIRED.to_owned()),
            "{names:?}"
        );
    }
    let directory = Directory::granted();
    assert_eq!(
        operator_destination(&directory, Some(CALLER), "synthetic-elsewhere").await,
        Err(NOT_PERMITTED_ON_CHANNEL.to_owned())
    );
    assert_eq!(
        ONE_PROJECT_CHANNEL_REQUIRED,
        "Operator messaging requires exactly one project-bound Telegram channel"
    );
}

/// `resolve_operator_conversation`'s refusals: no active Telegram channel, not exactly one
/// enrolled operator, no identity.
#[tokio::test]
async fn the_operator_conversation_refusals_match_python() {
    let inactive = Directory {
        active: vec![],
        ..Directory::granted()
    };
    assert_eq!(
        gate(&inactive).await,
        Err(ACTIVE_TELEGRAM_REQUIRED.to_owned())
    );
    for allow_from in [json!([]), json!(["700001", "700002"]), json!(null)] {
        let channel = telegram(CHANNEL, PROJECT, allow_from.clone());
        let directory = Directory {
            channels: vec![channel.clone()],
            active: vec![channel],
            ..Directory::granted()
        };
        assert_eq!(
            gate(&directory).await,
            Err(ONE_ENROLLED_OPERATOR_REQUIRED.to_owned()),
            "{allow_from}"
        );
    }
    let unlinked = Directory {
        identity: None,
        ..Directory::granted()
    };
    assert_eq!(gate(&unlinked).await, Err(NO_LINKED_IDENTITY.to_owned()));
    assert_eq!(
        ACTIVE_TELEGRAM_REQUIRED,
        "An active Telegram channel is required"
    );
    assert_eq!(
        ONE_ENROLLED_OPERATOR_REQUIRED,
        "Telegram must have exactly one enrolled operator in allow_from"
    );
    assert_eq!(
        NO_LINKED_IDENTITY,
        "Operator has no linked Telegram identity; send /start to the bot"
    );
}

/// The DM chat id: `telegram_dm_conversation_id`, else (when that key is absent or null)
/// `conversation_reference.conversation_id`; it must be an ASCII decimal string above zero,
/// kept as written.
#[tokio::test]
async fn the_dm_chat_id_is_read_as_python_reads_it() {
    let cases = [
        (
            json!({"telegram_dm_conversation_id": "700001"}),
            Ok("700001"),
        ),
        (
            json!({"conversation_reference": {"conversation_id": "42"}}),
            Ok("42"),
        ),
        (
            json!({"telegram_dm_conversation_id": null,
                   "conversation_reference": {"conversation_id": "43"}}),
            Ok("43"),
        ),
        (json!({"telegram_dm_conversation_id": "007"}), Ok("007")),
        (
            json!({"telegram_dm_conversation_id": 700001}),
            Err(NO_RECORDED_DM),
        ),
        (
            json!({"telegram_dm_conversation_id": "0"}),
            Err(NO_RECORDED_DM),
        ),
        (
            json!({"telegram_dm_conversation_id": "-5"}),
            Err(NO_RECORDED_DM),
        ),
        (
            json!({"telegram_dm_conversation_id": "12a"}),
            Err(NO_RECORDED_DM),
        ),
        (
            json!({"telegram_dm_conversation_id": "\u{0663}"}),
            Err(NO_RECORDED_DM),
        ),
        (
            json!({"telegram_dm_conversation_id": "",
                   "conversation_reference": {"conversation_id": "44"}}),
            Err(NO_RECORDED_DM),
        ),
        (json!({"conversation_reference": "45"}), Err(NO_RECORDED_DM)),
        (json!({}), Err(NO_RECORDED_DM)),
    ];
    for (metadata, expected) in cases {
        let directory = Directory {
            identity: Some(object(metadata.clone())),
            ..Directory::granted()
        };
        assert_eq!(
            gate(&directory).await,
            expected.map(str::to_owned).map_err(str::to_owned),
            "{metadata}"
        );
    }
    assert_eq!(
        NO_RECORDED_DM,
        "Operator has no recorded Telegram DM; send /start to the bot"
    );
}

/// Any failed lookup answers the fixed text, whatever the store said.
#[tokio::test]
async fn a_failed_lookup_answers_fixed_text() {
    for lookup in [
        Lookup::CallerProject,
        Lookup::AgentType,
        Lookup::InstalledAgent,
        Lookup::Channels,
        Lookup::ActiveChannel,
        Lookup::Identity,
    ] {
        let directory = Directory {
            failing: Some(lookup),
            ..Directory::granted()
        };
        assert_eq!(
            gate(&directory).await,
            Err(DIRECTORY_UNAVAILABLE.to_owned()),
            "{lookup:?}"
        );
    }
}
