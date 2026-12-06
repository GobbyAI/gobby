//! The harness-free native child for `child_tree`. `--print-env` writes every variable the
//! process received as `key NUL value NUL`, raw, to stdout and exits 0.

use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    match std::env::args_os().nth(1).as_deref() {
        Some(mode) if mode == "--print-env" => print_env(),
        _ => ExitCode::from(2),
    }
}

fn print_env() -> ExitCode {
    let mut out = Vec::new();
    for (key, value) in std::env::vars_os() {
        out.extend_from_slice(key.as_encoded_bytes());
        out.push(0);
        out.extend_from_slice(value.as_encoded_bytes());
        out.push(0);
    }
    match std::io::stdout().lock().write_all(&out) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
