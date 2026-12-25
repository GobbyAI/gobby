use std::io::Write;
use std::process::ExitCode;

pub async fn run(
    _url: Option<&str>,
    output: &mut impl Write,
    _errors: &mut impl Write,
) -> ExitCode {
    match writeln!(output, r#"{{"total":0,"compiled":0,"refused":0}}"#) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(2),
    }
}

#[cfg(not(test))]
fn main() {}
