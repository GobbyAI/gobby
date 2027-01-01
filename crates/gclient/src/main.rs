mod node_dispatch;

fn main() {
    let mut args = std::env::args_os().skip(1);
    match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("mcp-server") => gobby_client::mcp_server::launch(args, None),
        Some("node") => {
            if let Some(status) = node_dispatch::dispatch(args) {
                std::process::exit(status);
            }
        }
        _ => {}
    }

    if let Err(err) = gobby_client::startup::run() {
        eprintln!("{err}");
        std::process::exit(1);
    }
}
