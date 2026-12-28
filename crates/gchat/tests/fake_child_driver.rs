//! The harness-free fake provider named by `GOBBY_TEST_FAKE_CHILD`.

use std::process::ExitCode;

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn main() -> ExitCode {
    gobby_core::child::fake::main()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn main() -> ExitCode {
    ExitCode::SUCCESS
}
