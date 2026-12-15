use chrono::{DateTime, Utc};

pub fn fixed_clock() -> DateTime<Utc> {
    // tests/contracts/vector_clock.py:27
    DateTime::from_timestamp(1_795_435_200, 0).expect("valid fixed corpus instant")
}
