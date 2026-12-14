//! The harness-free shared fake child driver (`gobby_core::child::fake`), named to tests by
//! `GOBBY_TEST_FAKE_CHILD`. Elsewhere than macOS and Linux it exits 0 and does nothing.

use std::process::ExitCode;

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn main() -> ExitCode {
    gobby_core::child::fake::main()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn main() -> ExitCode {
    ExitCode::SUCCESS
}
