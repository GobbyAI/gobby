//! Mailbox admission, send and acknowledgment parity with Python
//! `agents/team_communications.py`, `sessions/mailbox.py` and
//! `storage/inter_session_messages.py`, over the synthetic definitions of the v3 corpus.

use std::collections::HashSet;

use gobby_agents::messaging::admission::{
    DefinitionFacts, SeatFacts, Sender, admits_sender, withheld_recipients,
};
use serde_json::Value;
use uuid::Uuid;

/// The synthetic definitions the v3 `agents_mcp_refuse_*` cases install.
fn definition(name: &str) -> DefinitionFacts {
    let definitions: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/agents_mcp_definitions.json"
    ))
    .unwrap();
    let body = definitions
        .as_array()
        .unwrap()
        .iter()
        .find(|definition| definition["name"] == name)
        .unwrap_or_else(|| panic!("synthetic definition {name}"));
    let strings = |field: &str| -> Vec<String> {
        body[field]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_owned())
            .collect()
    };
    DefinitionFacts {
        capabilities: strings("capabilities"),
        message_sender_capabilities: strings("message_sender_capabilities"),
    }
}

/// A seat; `None` names an unresolved, undeclared or disabled definition.
fn seat(role: Option<&str>) -> SeatFacts {
    SeatFacts {
        session_id: Uuid::new_v4(),
        operator_terminal: false,
        definition: role.map(definition),
    }
}

fn operator() -> SeatFacts {
    SeatFacts {
        session_id: Uuid::new_v4(),
        operator_terminal: true,
        definition: None,
    }
}

fn capabilities(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[test]
fn admits_sender_matches_python() {
    let restricted = definition("synthetic-restricted-recipient");
    let open = definition("synthetic-open-recipient");
    let wildcard_recipient = DefinitionFacts {
        capabilities: Vec::new(),
        message_sender_capabilities: capabilities(&["*"]),
    };
    // (label, recipient definition, sender capabilities, admitted)
    let rows: [(&str, Option<&DefinitionFacts>, Vec<String>, bool); 7] = [
        (
            "no definition admits nobody",
            None,
            capabilities(&["*"]),
            false,
        ),
        ("open admits every sender", Some(&open), Vec::new(), true),
        (
            "restricted admits a capable sender",
            Some(&restricted),
            capabilities(&["synthetic_message_sender"]),
            true,
        ),
        (
            "restricted refuses an uncapable sender",
            Some(&restricted),
            capabilities(&["synthetic_other_capability"]),
            false,
        ),
        (
            "restricted refuses a sender with none",
            Some(&restricted),
            Vec::new(),
            false,
        ),
        (
            "a sender wildcard satisfies any requirement",
            Some(&restricted),
            capabilities(&["*"]),
            true,
        ),
        (
            "a recipient wildcard is a requirement, not an opening",
            Some(&wildcard_recipient),
            capabilities(&["synthetic_other_capability"]),
            false,
        ),
    ];
    for (label, recipient, sender, admitted) in rows {
        assert_eq!(admits_sender(recipient, &sender), admitted, "{label}");
    }
}

#[test]
fn recipient_policy_matches_python() {
    struct Row {
        label: &'static str,
        sender: Option<SeatFacts>,
        daemon: bool,
        recipient: Option<SeatFacts>,
        withheld: bool,
    }
    let row = |label, sender: Option<&str>, recipient: Option<&str>, withheld| Row {
        label,
        sender: Some(seat(sender)),
        daemon: false,
        recipient: Some(seat(recipient)),
        withheld,
    };
    let rows = [
        row(
            "agents_mcp_refuse_open_to_restricted",
            Some("synthetic-open-recipient"),
            Some("synthetic-restricted-recipient"),
            true,
        ),
        row(
            "agents_mcp_refuse_open_to_unresolved",
            Some("synthetic-open-recipient"),
            None,
            true,
        ),
        row(
            "agents_mcp_refuse_uncapable_to_restricted",
            Some("synthetic-uncapable-sender"),
            Some("synthetic-restricted-recipient"),
            true,
        ),
        row(
            "agents_mcp_refuse_uncapable_to_unresolved",
            Some("synthetic-uncapable-sender"),
            None,
            true,
        ),
        row(
            "a capable sender reaches a restricted recipient",
            Some("synthetic-capable-sender"),
            Some("synthetic-restricted-recipient"),
            false,
        ),
        row(
            "a wildcard sender reaches a restricted recipient",
            Some("synthetic-wildcard-sender"),
            Some("synthetic-restricted-recipient"),
            false,
        ),
        row(
            "a sender without a definition holds no capability",
            None,
            Some("synthetic-restricted-recipient"),
            true,
        ),
        row(
            "a sender without a definition reaches an open recipient",
            None,
            Some("synthetic-open-recipient"),
            false,
        ),
        Row {
            label: "the operator terminal admits every sender",
            sender: Some(seat(Some("synthetic-uncapable-sender"))),
            daemon: false,
            recipient: Some(operator()),
            withheld: false,
        },
        Row {
            label: "the operator terminal may address any seat",
            sender: Some(operator()),
            daemon: false,
            recipient: Some(seat(None)),
            withheld: false,
        },
        Row {
            label: "the daemon may address any seat",
            sender: None,
            daemon: true,
            recipient: Some(seat(None)),
            withheld: false,
        },
        Row {
            label: "an unknown sender is withheld from every recipient",
            sender: None,
            daemon: false,
            recipient: Some(seat(Some("synthetic-open-recipient"))),
            withheld: true,
        },
        Row {
            label: "a recipient without a seat is withheld",
            sender: Some(seat(Some("synthetic-wildcard-sender"))),
            daemon: false,
            recipient: None,
            withheld: true,
        },
    ];
    for Row {
        label,
        sender,
        daemon,
        recipient,
        withheld,
    } in rows
    {
        let sender_id = sender
            .as_ref()
            .map_or_else(Uuid::new_v4, |seat| seat.session_id);
        let recipient_id = recipient
            .as_ref()
            .map_or_else(Uuid::new_v4, |seat| seat.session_id);
        let seats: Vec<SeatFacts> = sender.into_iter().chain(recipient).collect();
        let who = if daemon {
            Sender::Daemon
        } else {
            Sender::Session(sender_id)
        };
        let expected: HashSet<Uuid> = if withheld {
            HashSet::from([recipient_id])
        } else {
            HashSet::new()
        };
        assert_eq!(
            withheld_recipients(who, &seats, &[recipient_id]),
            expected,
            "{label}"
        );
    }
}

#[test]
fn fanout_policy_withholds_per_recipient() {
    let sender = seat(Some("synthetic-uncapable-sender"));
    let open = seat(Some("synthetic-open-recipient"));
    let restricted = seat(Some("synthetic-restricted-recipient"));
    let unresolved = seat(None);
    let operator = operator();
    let recipients = [
        open.session_id,
        restricted.session_id,
        unresolved.session_id,
        operator.session_id,
    ];
    let withheld = withheld_recipients(
        Sender::Session(sender.session_id),
        &[
            sender,
            open,
            restricted.clone(),
            unresolved.clone(),
            operator,
        ],
        &recipients,
    );
    assert_eq!(
        withheld,
        HashSet::from([restricted.session_id, unresolved.session_id]),
        "agents_mcp_send_project_withholds: only refused recipients are withheld"
    );
}
