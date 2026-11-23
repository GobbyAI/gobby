//! Pins the compiled recovery order to its contract copy and to the runner lifecycle census.
//!
//! `tests/contracts/recovery_order.json` mirrors `RECOVERY_ORDER` entry by entry, in array
//! order and keyed by slot name. The census tests read the contract, which the first test
//! pins to the compiled table.

use std::collections::BTreeSet;
use std::path::PathBuf;

use gobby_core::recovery_step::RecoverySlot;
use gobby_daemon::lifecycle::recovery::{RECOVERY_ORDER, SlotOwner};
use serde_json::Value;

const CENSUS_KINDS: [(&str, &str); 3] = [
    ("phases", "phase"),
    ("tasks", "task"),
    ("services", "service"),
];

fn contract_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts")
        .join(name)
}

fn read_json(name: &str) -> Value {
    let path = contract_path(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("parse {}: {err}", path.display()))
}

fn order_contract() -> Value {
    read_json("recovery_order.json")
}

fn order_entries(contract: &Value) -> &[Value] {
    contract["order"].as_array().expect("order is an array")
}

fn str_field<'a>(entry: &'a Value, key: &str) -> &'a str {
    entry[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} is a string in {entry}"))
}

fn bool_field(entry: &Value, key: &str) -> bool {
    entry[key]
        .as_bool()
        .unwrap_or_else(|| panic!("{key} is a bool in {entry}"))
}

fn refs(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("census is an array: {value}"))
        .iter()
        .map(|item| {
            item.as_str()
                .unwrap_or_else(|| panic!("census ref is a string: {item}"))
                .to_owned()
        })
        .collect()
}

/// Every census entry as `"<kind>:<id>"`, with its `next_owner`.
fn census_entries() -> Vec<(String, String)> {
    let census = read_json("runner_lifecycle.json");
    let mut entries = Vec::new();
    for (section, kind) in CENSUS_KINDS {
        for entry in census[section]
            .as_array()
            .unwrap_or_else(|| panic!("{section} is an array"))
        {
            entries.push((
                format!("{kind}:{}", str_field(entry, "id")),
                str_field(entry, "next_owner").to_owned(),
            ));
        }
    }
    entries
}

fn owner_name(owner: SlotOwner) -> &'static str {
    match owner {
        SlotOwner::R3 => "R3",
        SlotOwner::Reserved(name) => name,
    }
}

#[test]
fn compiled_order_matches_the_order_contract() {
    let contract = order_contract();
    let entries = order_entries(&contract);
    assert_eq!(
        RECOVERY_ORDER.len(),
        entries.len(),
        "compiled order length differs from the contract"
    );
    for (spec, entry) in RECOVERY_ORDER.iter().zip(entries) {
        let slot = str_field(entry, "slot");
        assert_eq!(spec.slot.name(), slot, "slot at this position");
        let phase = if spec.slot.pre_spawn() {
            "pre_spawn"
        } else {
            "worker"
        };
        assert_eq!(phase, str_field(entry, "phase"), "phase of {slot}");
        let expected_op = if bool_field(entry, "filled") {
            Some(str_field(entry, "op"))
        } else {
            None
        };
        assert_eq!(spec.python_op, expected_op, "python_op of {slot}");
        assert_eq!(
            owner_name(spec.owner),
            str_field(entry, "owner"),
            "owner of {slot}"
        );
        let census: Vec<String> = spec.census.iter().map(|item| (*item).to_owned()).collect();
        assert_eq!(census, refs(&entry["census"]), "census of {slot}");
        assert_eq!(
            spec.hub_only,
            bool_field(entry, "hub_only"),
            "hub_only of {slot}"
        );
        assert_eq!(
            spec.node_only,
            bool_field(entry, "node_only"),
            "node_only of {slot}"
        );
    }
}

#[test]
fn the_order_is_sorted_by_slot() {
    for pair in RECOVERY_ORDER.windows(2) {
        assert!(
            pair[0].slot < pair[1].slot,
            "{} does not precede {} in RecoverySlot's declaration order",
            pair[0].slot.name(),
            pair[1].slot.name(),
        );
    }
}

#[test]
fn census_r3_entries_map_to_slots_both_ways() {
    let contract = order_contract();
    let mut named: BTreeSet<String> = refs(&contract["census"]).into_iter().collect();
    for entry in order_entries(&contract) {
        named.extend(refs(&entry["census"]));
    }
    let census = census_entries();
    let existing: BTreeSet<&str> = census.iter().map(|(name, _)| name.as_str()).collect();
    let unnamed: Vec<&str> = census
        .iter()
        .filter(|(name, owner)| owner == "R3" && !named.contains(name))
        .map(|(name, _)| name.as_str())
        .collect();
    assert!(
        unnamed.is_empty(),
        "R3 census entries no slot names: {unnamed:?}"
    );
    let dangling: Vec<&String> = named
        .iter()
        .filter(|name| !existing.contains(name.as_str()))
        .collect();
    assert!(
        dangling.is_empty(),
        "census refs naming no census entry: {dangling:?}"
    );
}

#[test]
fn slot_census_owners_match_the_order() {
    let contract = order_contract();
    let census = census_entries();
    let owner_of = |name: &str| {
        census
            .iter()
            .find(|(entry, _)| entry == name)
            .map(|(_, owner)| owner.clone())
            .unwrap_or_else(|| panic!("census has no entry {name}"))
    };
    let mut mismatched = Vec::new();
    for name in refs(&contract["census"]) {
        let owner = owner_of(&name);
        if owner != "R3" {
            mismatched.push(format!("order {name}: census {owner}, order R3"));
        }
    }
    for entry in order_entries(&contract) {
        let slot = str_field(entry, "slot");
        let slot_owner = str_field(entry, "owner");
        for name in refs(&entry["census"]) {
            let owner = owner_of(&name);
            if owner != slot_owner {
                mismatched.push(format!("{slot} {name}: census {owner}, order {slot_owner}"));
            }
        }
    }
    assert!(
        mismatched.is_empty(),
        "census owners differ from the order: {mismatched:?}"
    );
}

#[test]
fn hub_only_slots_equal_the_census_hub_only_phases() {
    let contract = order_contract();
    let slots: BTreeSet<String> = order_entries(&contract)
        .iter()
        .filter(|entry| bool_field(entry, "hub_only"))
        .map(|entry| str_field(entry, "slot").to_owned())
        .collect();
    let census = read_json("runner_lifecycle.json");
    let phases: BTreeSet<String> = census["phases"]
        .as_array()
        .expect("phases is an array")
        .iter()
        .filter(|phase| str_field(phase, "stage") == "recovery" && bool_field(phase, "hub_only"))
        .map(|phase| str_field(phase, "id").to_owned())
        .collect();
    assert_eq!(
        slots, phases,
        "hub-only slots differ from the census's hub-only recovery phases"
    );
}

#[test]
fn construction_recovery_steps_are_slots() {
    let contract = order_contract();
    let entries = order_entries(&contract);
    let position = |name: &str| {
        entries
            .iter()
            .position(|entry| str_field(entry, "slot") == name)
            .unwrap_or_else(|| panic!("the order has no slot {name}"))
    };
    let communications = position(RecoverySlot::CommunicationsStart.name());
    for slot in [
        RecoverySlot::FeedbackOrphanMark,
        RecoverySlot::MemoryDreamReconcile,
    ] {
        let at = position(slot.name());
        assert_eq!(
            str_field(&entries[at], "phase"),
            "worker",
            "{} runs in the worker phase",
            slot.name()
        );
        assert!(!slot.pre_spawn(), "{} is no pre-spawn slot", slot.name());
        assert!(
            at < communications,
            "{} precedes communications_start",
            slot.name()
        );
        assert!(
            slot < RecoverySlot::CommunicationsStart,
            "{} is declared before CommunicationsStart",
            slot.name()
        );
    }
}
