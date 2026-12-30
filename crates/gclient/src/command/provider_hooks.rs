//! Offline install and removal of named provider hook components.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use gobby_core::installed_set::native_bin_name;
use gobby_core::provider_hook_config::ProviderHookSettings;

use super::gdaemon_exec::Gdaemon;
use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

mod files;
mod toml_config;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider {
    Claude,
    Codex,
    Droid,
    Grok,
    Agy,
}

impl Provider {
    fn named(name: &str) -> Option<Self> {
        match name {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "droid" => Some(Self::Droid),
            "grok" => Some(Self::Grok),
            "agy" => Some(Self::Agy),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Droid => "droid",
            Self::Grok => "grok",
            Self::Agy => "agy",
        }
    }

    fn hook_file(self, home: &Path) -> PathBuf {
        match self {
            Self::Claude => home.join(".claude/settings.json"),
            Self::Codex => home.join(".codex/hooks.json"),
            Self::Droid => {
                if let Some(path) = env_path("GOBBY_DROID_HOOKS_FILE", home) {
                    path
                } else if let Some(directory) = env_path("GOBBY_HOOKS_DIR", home) {
                    directory.join("hooks.json")
                } else {
                    home.join(".factory/hooks.json")
                }
            }
            Self::Grok => home.join(".grok/hooks/gobby.json"),
            Self::Agy => env_path("GOBBY_AGY_HOOKS_FILE", home)
                .unwrap_or_else(|| home.join(".gemini/config/hooks.json")),
        }
    }
}

fn env_path(name: &str, home: &Path) -> Option<PathBuf> {
    let path = std::env::var_os(name).filter(|value| !value.is_empty())?;
    let path = PathBuf::from(path);
    Some(match path.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => path,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Install,
    Uninstall,
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Uninstall => "uninstall",
        }
    }

    fn usage(self, message: &str) -> OperatorOutput {
        let name = self.name();
        OperatorOutput {
            exit: 2,
            stderr: format!(
                "Usage: gobby {name} [OPTIONS] [COMPONENT]...\nTry 'gobby {name} --help' for help.\n\nError: {message}\n"
            ),
            ..OperatorOutput::default()
        }
    }
}

struct Request {
    providers: Vec<Provider>,
    project: PathBuf,
    yes: bool,
}

fn parse(
    arguments: &[String],
    cwd: &Path,
    operation: Operation,
) -> Result<Request, OperatorOutput> {
    let mut request = Request {
        providers: Vec::new(),
        project: cwd.to_owned(),
        yes: false,
    };
    let mut words = arguments.iter();
    while let Some(argument) = words.next() {
        match argument.as_str() {
            "--no-interactive" if operation == Operation::Install => {}
            "--yes" if operation == Operation::Uninstall => request.yes = true,
            "--path" | "-C" => {
                let path = words
                    .next()
                    .ok_or_else(|| operation.usage("Option '--path' requires an argument."))?;
                request.project = cwd.join(path);
            }
            argument if argument.starts_with("--path=") => {
                request.project = cwd.join(&argument[7..]);
            }
            name => {
                let provider = Provider::named(name).ok_or_else(|| not_ported(operation.name()))?;
                request.providers.push(provider);
            }
        }
    }
    if request.providers.is_empty() {
        return Err(not_ported(operation.name()));
    }
    if !request.project.is_dir() {
        return Err(operation.usage("The target directory does not exist."));
    }
    Ok(request)
}

pub(super) async fn install(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let operation = Operation::Install;
    let request = match parse(arguments, &context.cwd, operation) {
        Ok(request) => request,
        Err(output) => return output,
    };
    let settings = match load_settings(&context.gobby_home).await {
        Ok(settings) => settings,
        Err(output) => return output,
    };
    let ghook = context.bin_dir.join(native_bin_name("ghook"));
    run(request, operation, move |home, project, provider| {
        files::install(provider, home, project, &ghook, &settings)
    })
    .await
}

pub(super) async fn uninstall(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let operation = Operation::Uninstall;
    let request = match parse(arguments, &context.cwd, operation) {
        Ok(request) => request,
        Err(output) => return output,
    };
    run(request, operation, |home, _, provider| {
        files::uninstall(provider, home)
    })
    .await
}

async fn run(
    request: Request,
    operation: Operation,
    apply: impl Fn(&Path, &Path, Provider) -> anyhow::Result<()> + Send + 'static,
) -> OperatorOutput {
    let Some(home) = std::env::home_dir().filter(|path| path.is_absolute() && path.is_dir()) else {
        return failure("Cannot determine the provider settings directory.");
    };
    tokio::task::spawn_blocking(move || {
        if operation == Operation::Uninstall && !request.yes && !confirm_removal() {
            return failure("Aborted!");
        }
        let mut output = OperatorOutput::default();
        for provider in request.providers {
            use std::fmt::Write as _;
            if apply(&home, &request.project, provider).is_ok() {
                let _ = writeln!(output.stdout, "{} component complete.", provider.name());
            } else {
                output.exit = 1;
                let _ = writeln!(
                    output.stderr,
                    "Error: Could not {} {} hooks.",
                    operation.name(),
                    provider.name()
                );
            }
        }
        output
    })
    .await
    .unwrap_or_else(|_| failure("Provider hook operation stopped."))
}

fn confirm_removal() -> bool {
    loop {
        print!("Are you sure you want to uninstall Gobby hooks? [y/N]: ");
        if io::stdout().flush().is_err() {
            return false;
        }
        let mut answer = String::new();
        match io::stdin().read_line(&mut answer) {
            Ok(0) | Err(_) => return false,
            Ok(_) => match answer.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => return true,
                "" | "n" | "no" => return false,
                _ => println!("Error: invalid input"),
            },
        }
    }
}

async fn load_settings(home: &Path) -> Result<ProviderHookSettings, OperatorOutput> {
    let bin = home.join("bin");
    let installed = bin.join(native_bin_name("gdaemon")).exists();
    let bootstrap = home.join("bootstrap.yaml");
    let operation = Operation::Install;
    match File::open(&bootstrap) {
        Ok(_) if installed => {}
        Ok(_) => return Err(operation.usage("Gobby is not installed; run `gobby install` first.")),
        Err(error) if error.kind() == io::ErrorKind::NotFound && !installed => {
            return Err(operation.usage("Gobby is not installed; run `gobby install` first."));
        }
        Err(_) => {
            return Err(operation.usage(&format!(
                "This process cannot read {}. Run from an unsandboxed host shell; if the file is truly gone, run `gobby install` to restore it.",
                bootstrap.display()
            )));
        }
    }
    let daemon = Gdaemon::find(&bin, None).map_err(OperatorOutput::from_error)?;
    let reply = daemon
        .read(["provider-hook-settings"], &[])
        .await
        .map_err(OperatorOutput::from_error)?;
    if reply.exit != 0 {
        return Err(failure("Error: Could not load provider hook settings."));
    }
    let invalid = |_| failure("Error: Invalid provider hook settings.");
    let settings: ProviderHookSettings = serde_json::from_slice(&reply.stdout).map_err(invalid)?;
    if settings.provider_timeout == 0
        || !(0.0 < settings.hold_answer_margin_seconds
            && settings.hold_answer_margin_seconds <= 300.0)
    {
        return Err(failure("Error: Invalid provider hook settings."));
    }
    Ok(settings)
}

fn failure(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("{message}\n"),
        ..OperatorOutput::default()
    }
}
