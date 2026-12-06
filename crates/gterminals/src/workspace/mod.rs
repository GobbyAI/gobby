#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "unbound until S9 commit 5 adds the in-flight guard (coordinator ruling 1c492db0)"
    )
)]

mod layout;
mod model;
mod repository;

#[cfg(test)]
#[path = "tests/mod.rs"]
mod tests;
