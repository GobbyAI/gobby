use std::ffi::OsString;
use std::process::Command;

pub(crate) fn launch(args: impl IntoIterator<Item = OsString>) -> ! {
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
