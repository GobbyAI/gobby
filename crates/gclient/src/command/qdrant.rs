//! `gobby qdrant`: `install` and `status` of the managed vector store.

use super::install_assets;
use super::operator::{escape_terminal_text, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::postgres::{stdout, subcommand_help, unexpected, usage_error, yes_no};
use super::rollback::python_repr;

const HELP: &str = "\
Usage: gobby qdrant [OPTIONS] COMMAND [ARGS]...

  Manage Qdrant vector database service.

Options:
  --help  Show this message and exit.

Commands:
  install  Install or reinstall Qdrant via Docker Compose.
  status   Check Qdrant service status.
";

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let verb = match arguments.first().map(String::as_str) {
        None | Some("--help") => return stdout(HELP),
        Some(verb) => verb,
    };
    let options = &arguments[1..];
    match verb {
        "install" => install(options, context).await,
        "status" => match options {
            [] => match install_assets::status(context, "qdrant").await {
                Ok(value) => {
                    let url = value["url"].as_str();
                    let installed =
                        yes_no(value["installed"].as_bool().unwrap_or(false) && url.is_some());
                    let healthy = yes_no(value["healthy"].as_bool().unwrap_or(false));
                    let mut output = format!("Installed: {installed}\nHealthy:   {healthy}\n");
                    if let Some(url) = url {
                        output.push_str(&format!("URL:       {}\n", escape_terminal_text(url)));
                    }
                    stdout(output)
                }
                Err(output) => output,
            },
            [option] if option == "--help" => {
                subcommand_help("qdrant", verb, "Check Qdrant service status.", "")
            }
            [option, ..] => unexpected("qdrant", verb, option),
        },
        _ => usage_error(
            "qdrant",
            None,
            &format!("No such command {}.", python_repr(verb)),
        ),
    }
}
async fn install(options: &[String], context: &OperatorContext) -> OperatorOutput {
    let port = match options {
        [] => return install_assets::install(context, "qdrant", None).await,
        [option] if option == "--help" => {
            return subcommand_help(
                "qdrant",
                "install",
                "Install or reinstall Qdrant via Docker Compose.",
                "  --port INTEGER  Qdrant HTTP port.\n",
            )
        }
        [option] if option == "--port" => {
            return usage_error(
                "qdrant",
                Some("install"),
                "Option '--port' requires an argument.",
            )
        }
        [option] if option.starts_with("--port=") => &option[7..],
        [option, port] if option == "--port" => port,
        [option, ..] => return unexpected("qdrant", "install", option),
    };
    match port.parse::<i64>() {
        Ok(port) if (1..=65534).contains(&port) => {
            install_assets::install(context, "qdrant", Some(port as u16)).await
        }
        Ok(_) => usage_error(
            "qdrant",
            Some("install"),
            "Invalid value for '--port': must be between 1 and 65534.",
        ),
        Err(_) => usage_error(
            "qdrant",
            Some("install"),
            &format!(
                "Invalid value for '--port': {} is not a valid integer.",
                python_repr(port)
            ),
        ),
    }
}
