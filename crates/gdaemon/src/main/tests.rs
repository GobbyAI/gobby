use std::{ffi::OsString, path::Path};

use gobby_client::command::{start::managed_services_start_args, stop::managed_services_stop_args};

use super::{Cli, Parser};

#[test]
fn client_lifecycle_arguments_use_the_daemon_parser() {
    let home = Path::new("fixture Gobby home");
    let calls = [
        managed_services_start_args(home),
        managed_services_stop_args(home),
        vec!["status-read".into()],
        vec!["schema".into(), "apply".into()],
        vec!["schema".into(), "version".into(), "--json".into()],
    ];
    let errors: Vec<_> = calls
        .into_iter()
        .filter_map(|args| {
            let argv = std::iter::once(OsString::from("gdaemon")).chain(args.iter().cloned());
            Cli::try_parse_from(argv)
                .err()
                .map(|error| format!("{args:?}: {error}"))
        })
        .collect();
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}
