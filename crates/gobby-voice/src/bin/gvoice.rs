use std::process::ExitCode;

fn main() -> ExitCode {
    eprintln!("local speech engine unavailable");
    ExitCode::FAILURE
}
