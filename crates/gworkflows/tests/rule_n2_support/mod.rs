use serde_json::Value;

pub(super) type Handler = fn(&Value) -> Value;

fn handler(entry: &str) -> Option<Handler> {
    super::patterns::HANDLERS
        .iter()
        .chain(super::python_source::HANDLERS)
        .chain(super::interpreters::HANDLERS)
        .find_map(|&(name, run)| (entry == name).then_some(run))
}

pub(super) fn require_handler(entry: &str) -> Handler {
    let run = handler(entry);
    assert!(run.is_some(), "missing RULE-N2 handler for {entry}");
    run.expect("handler presence was just asserted")
}
