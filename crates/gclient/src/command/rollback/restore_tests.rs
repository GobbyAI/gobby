use serde::Deserialize;

use super::{bin, now, run};

#[derive(Deserialize)]
struct Golden {
    invocation: Invocation,
    response: Response,
}

#[derive(Deserialize)]
struct Invocation {
    argv: Vec<String>,
}

#[derive(Deserialize)]
struct Response {
    exit: i32,
    stdout: String,
    stderr: String,
}

#[test]
fn goldens_replay() {
    let bin = bin();
    for text in [
        include_str!(
            "../../../../../tests/contracts/v3/cli_v1a_rollback_restore_absent_generation.json"
        ),
        include_str!(
            "../../../../../tests/contracts/v3/cli_v1a_rollback_restore_bin_and_all.json"
        ),
    ] {
        let golden: Golden = serde_json::from_str(text).expect("parse a rollback restore golden");
        let argv = &golden.invocation.argv;
        let output = run(&argv[1..], bin.path(), None, now());
        assert_eq!(output.stderr, golden.response.stderr, "{argv:?}");
        assert_eq!(output.exit, golden.response.exit, "{argv:?}");
        assert_eq!(output.stdout, golden.response.stdout, "{argv:?}");
    }
}
