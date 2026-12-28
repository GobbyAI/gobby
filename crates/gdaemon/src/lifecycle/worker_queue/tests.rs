use gobby_core::config::exact_key_default;
use serde_json::json;

use super::*;

const REFUSED: &str =
    "Invalid worker setting python_worker.queue_capacity: use a whole number from 1 to 64";

#[test]
fn an_absent_value_is_the_registry_default_of_four() {
    let capacity = QueueCapacity::default();
    assert_eq!(capacity.store(None), Ok(()));
    assert_eq!(capacity.get(), 4);
    assert_eq!(exact_key_default(CAPACITY_KEY), Some(&json!(4)));
}

#[test]
fn both_ends_of_the_range_are_taken() {
    for (raw, size) in [("1", 1), ("64", 64)] {
        let capacity = QueueCapacity::default();
        assert_eq!(capacity.store(Some(raw)), Ok(()));
        assert_eq!(capacity.get(), size);
    }
}

#[test]
fn any_other_value_is_refused_with_the_key_and_the_range() {
    for raw in ["0", "65", "-1", "4.0", "true", "null", "\"4\"", "four"] {
        let capacity = QueueCapacity::default();
        assert_eq!(capacity.store(Some(raw)), Err(REFUSED.to_owned()), "{raw}");
    }
}

#[test]
fn the_first_stored_value_stands_for_the_process() {
    let capacity = QueueCapacity::default();
    let worker_side = capacity.clone();
    assert_eq!(capacity.store(Some("6")), Ok(()));
    assert_eq!(capacity.store(Some("9")), Ok(()));
    assert_eq!(worker_side.get(), 6);
}
