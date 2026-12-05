mod mcp_server;

fn main() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("mcp-server")) {
        mcp_server::launch(args);
    }

    if let Err(err) = gobby_client::startup::run() {
        eprintln!("{err}");
        std::process::exit(1);
    }
}
