use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

pub fn launch<I>(args: I, config_path: Option<&Path>) -> !
where
    I: IntoIterator,
    I::Item: AsRef<OsStr>,
{
    let home = match gobby_core::gobby_home() {
        Ok(home) => home,
        Err(error) => {
            eprintln!("failed to locate gmcp: {error}");
            std::process::exit(1);
        }
    };
    let helper = home
        .join("bin")
        .join(if cfg!(windows) { "gmcp.exe" } else { "gmcp" });
    let mut command = Command::new(&helper);
    command.args(args);
    let name = gobby_core::bootstrap::BOOTSTRAP_PATH_ENV;
    match config_path {
        Some(path) => command.env(name, path),
        None => command.env_remove(name),
    };

    #[cfg(unix)]
    let error = {
        use std::os::unix::process::CommandExt;
        command.exec()
    };

    #[cfg(not(unix))]
    let error = match command.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => error,
    };

    eprintln!("failed to launch gmcp at {}: {error}", helper.display());
    std::process::exit(1);
}
