//! Dormant entry point for named installer components.

use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use gobby_core::installed_set::native_bin_name;
use gobby_core::provider_hook_config::ProviderHookSettings;

use super::gdaemon_exec::Gdaemon;
use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

mod files;
mod ocr;
mod srt;
mod toml_config;

const INSTALL_INPUT_ERROR: &str =
    "Error: `gobby install` requires interactive input, but stdin is not a TTY or reached EOF. \
    Run `gobby install --no-interactive` for automation. To limit work to selected components, \
    run `gobby install claude codex git-hooks`.";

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
    ocr_count: usize,
    srt_count: usize,
    project: PathBuf,
    yes: bool,
    requires_unported_work: bool,
}

fn parse(
    arguments: &[String],
    cwd: &Path,
    operation: Operation,
) -> Result<Request, OperatorOutput> {
    let mut request = Request {
        providers: Vec::new(),
        ocr_count: 0,
        srt_count: 0,
        project: cwd.to_owned(),
        yes: false,
        requires_unported_work: false,
    };
    let mut no_interactive = false;
    let mut embedding_provider = None;
    let mut embedding_url = None;
    let mut words = arguments.iter();
    while let Some(argument) = words.next() {
        let (option, inline_value) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(option, value)| {
                (option, Some(value))
            });
        match (option, inline_value) {
            ("--no-interactive", None) if operation == Operation::Install => no_interactive = true,
            ("--yes", None) if operation == Operation::Uninstall => request.yes = true,
            ("--embedding-provider" | "--embedding-url", value)
                if operation == Operation::Install =>
            {
                let value = value
                    .or_else(|| words.next().map(String::as_str))
                    .ok_or_else(|| {
                        operation.usage(&format!("Option '{option}' requires an argument."))
                    })?;
                if option == "--embedding-provider" {
                    embedding_provider = Some(value);
                } else {
                    embedding_url = Some(value);
                }
            }
            ("--path" | "-C", None) => {
                let path = words
                    .next()
                    .ok_or_else(|| operation.usage("Option '--path' requires an argument."))?;
                request.project = cwd.join(path);
            }
            ("--path", Some(path)) => {
                request.project = cwd.join(path);
            }
            ("ocr", None) if operation == Operation::Install => request.ocr_count += 1,
            ("srt", None) if operation == Operation::Install => request.srt_count += 1,
            ("git-hooks" | "rtk" | "impeccable", None) if operation == Operation::Uninstall => {
                request.requires_unported_work = true;
            }
            _ => {
                let provider =
                    Provider::named(argument).ok_or_else(|| not_ported(operation.name()))?;
                request.providers.push(provider);
            }
        }
    }
    if !request.project.is_dir() {
        return Err(operation.usage("The target directory does not exist."));
    }
    if operation == Operation::Install {
        if let Some(provider) = embedding_provider {
            if !matches!(
                provider,
                "lmstudio" | "ollama" | "openai-compatible" | "vllm"
            ) {
                return Err(operation.usage("Invalid value for '--embedding-provider'."));
            }
            if embedding_url.is_none_or(str::is_empty) {
                return Err(operation.usage("--embedding-provider requires --embedding-url."));
            }
        }
        let no_components =
            request.providers.is_empty() && request.ocr_count == 0 && request.srt_count == 0;
        if no_components && !no_interactive && !io::stdin().is_terminal() {
            return Err(failure(INSTALL_INPUT_ERROR));
        }
        if no_components || embedding_provider.is_some() || embedding_url.is_some() {
            return Err(not_ported(operation.name()));
        }
    } else if request.providers.is_empty() {
        request.requires_unported_work = true;
    }
    Ok(request)
}

pub(super) async fn install(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let operation = Operation::Install;
    let request = match parse(arguments, &context.cwd, operation) {
        Ok(request) => request,
        Err(output) => return output,
    };
    if request.ocr_count != 0 || request.srt_count != 0 {
        // Mixed requests stay dormant until installer component composition is available.
        if !request.providers.is_empty() || (request.ocr_count != 0 && request.srt_count != 0) {
            return not_ported(operation.name());
        }
        if let Err(output) = require_installed(context) {
            return output;
        }
        return if request.srt_count != 0 {
            srt::install(context, request.srt_count).await
        } else {
            ocr::install(context, request.ocr_count).await
        };
    }
    let settings = match load_settings(context).await {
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
    tokio::task::spawn_blocking(move || {
        if operation == Operation::Uninstall && !request.yes && !confirm_removal() {
            return failure("Aborted!");
        }
        if request.requires_unported_work {
            return not_ported(operation.name());
        }
        let Some(home) = std::env::home_dir().filter(|path| path.is_absolute() && path.is_dir())
        else {
            return failure("Cannot determine the provider settings directory.");
        };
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

fn require_installed(context: &OperatorContext) -> Result<(), OperatorOutput> {
    let installed = context
        .gobby_home
        .join("bin")
        .join(native_bin_name("gdaemon"))
        .exists();
    let bootstrap = context.bootstrap_path();
    let operation = Operation::Install;
    match File::open(&bootstrap) {
        Ok(_) if installed => Ok(()),
        Ok(_) => Err(operation.usage("Gobby is not installed; run `gobby install` first.")),
        Err(error) if error.kind() == io::ErrorKind::NotFound && !installed => {
            Err(operation.usage("Gobby is not installed; run `gobby install` first."))
        }
        Err(_) => Err(operation.usage(&format!(
            "This process cannot read {}. Run from an unsandboxed host shell; if the file is truly gone, run `gobby install` to restore it.",
            bootstrap.display()
        ))),
    }
}

async fn load_settings(context: &OperatorContext) -> Result<ProviderHookSettings, OperatorOutput> {
    require_installed(context)?;
    let bin = context.gobby_home.join("bin");
    let daemon = Gdaemon::find(&bin, None)
        .map_err(OperatorOutput::from_error)?
        .with_config_path(context.config_path.clone());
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
