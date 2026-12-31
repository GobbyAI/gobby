use std::ffi::{OsStr, OsString};

/// Setup verbs must work with only the bundle and an empty home.
pub(crate) fn dispatch(mut arguments: impl Iterator<Item = OsString>) -> Option<i32> {
    let verb = arguments.next();
    match verb.as_deref().and_then(OsStr::to_str) {
        Some(verb @ ("install" | "enroll")) => Some(exec_sibling(verb, arguments)),
        Some("help" | "-h" | "--help") => {
            println!("Usage: gobby node <install|enroll> [options]");
            Some(0)
        }
        _ => None,
    }
}

#[cfg(unix)]
fn exec_sibling(verb: &str, arguments: impl Iterator<Item = OsString>) -> i32 {
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    let executable = match std::env::current_exe().and_then(|path| path.canonicalize()) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("gobby node: cannot resolve the client executable: {error}");
            return 2;
        }
    };
    let daemon = executable.with_file_name("gdaemon");
    let error = Command::new(&daemon)
        .arg("node")
        .arg(verb)
        .args(arguments)
        .exec();
    eprintln!("gobby node: cannot execute {}: {error}", daemon.display());
    2
}

#[cfg(not(unix))]
fn exec_sibling(_verb: &str, _arguments: impl Iterator<Item = OsString>) -> i32 {
    eprintln!("gobby node runs on macOS and Linux");
    2
}
