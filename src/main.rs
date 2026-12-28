mod cli;

use std::io::{self, Write};
use std::process;

use agentenv::error::AppError;
use agentenv::project::{self, ProjectContext, UntrustedReason};
use clap::{error::ErrorKind, CommandFactory, Parser};

use crate::cli::{execute, Command, Invocation};

#[derive(Debug, Parser)]
#[command(
    name = "agentenv",
    version,
    about = "Inspect agent context without exposing credentials"
)]
struct Cli {
    #[arg(long, global = true, value_name = "NAME")]
    profile: Option<String>,

    #[arg(long, global = true)]
    json: bool,

    /// Skip project-file discovery for this invocation.
    #[arg(long, global = true)]
    no_project: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

fn main() {
    #[cfg(target_os = "macos")]
    agentenv::macos::responsibility::take_reexec_guard();
    if let Some(status) = agentenv::credential::resolver::internal_entry() {
        process::exit(status);
    }
    let cli = parse_cli();
    let Some(command) = cli.command else {
        print_help_and_exit();
    };
    #[cfg(unix)]
    if let Err(error) = cli::latch_startup_signals(&command) {
        let _ = write_error(&error);
        process::exit(error.exit_code());
    }
    if let Command::Run(args) = &command {
        if let Err(error) = cli::validate_run_environment_flags(args) {
            let _ = write_error(&error);
            process::exit(error.exit_code());
        }
    }
    let project = if matches!(
        &command,
        Command::Project(_) | Command::Update(_) | Command::Keychain(_) | Command::Vault(_)
    ) {
        ProjectContext::None
    } else {
        match resolve_project_context(cli.no_project) {
            Ok(project) => project,
            Err(error) => {
                let _ = write_error(&error);
                process::exit(error.exit_code());
            }
        }
    };
    match execute(Invocation {
        profile: cli.profile,
        json: cli.json,
        command,
        project,
    }) {
        Ok(output) => {
            if let Err(error) = write_outputs(&output.stdout, &output.stderr) {
                let _ = writeln!(io::stderr(), "failed to write command output: {error}");
                process::exit(1);
            }
            if output.status != 0 {
                process::exit(output.status);
            }
        }
        Err(error) => {
            let _ = write_error(&error);
            process::exit(error.exit_code());
        }
    }
}

fn resolve_project_context(no_project: bool) -> Result<ProjectContext, AppError> {
    if no_project || std::env::var_os("AGENTENV_NO_PROJECT").is_some_and(|value| !value.is_empty())
    {
        return Ok(ProjectContext::None);
    }

    let cwd = std::env::current_dir().map_err(|error| {
        AppError::Config(vec![agentenv::error::Violation {
            path: "working directory".to_owned(),
            message: format!(
                "could not determine the working directory ({error}); change to an accessible directory and retry"
            ),
        }])
    })?;
    let env = |name: &str| std::env::var(name).ok();
    let project = project::resolve(&cwd, &env)?;
    write_untrusted_project_notice(&project).map_err(|error| {
        AppError::Usage(format!(
            "could not write the project trust notice: {error}; retry in a terminal with writable standard error"
        ))
    })?;
    Ok(project)
}

fn write_untrusted_project_notice(project: &ProjectContext) -> io::Result<()> {
    let ProjectContext::Untrusted { path, reason, .. } = project else {
        return Ok(());
    };
    let mut stderr = io::stderr();
    match reason {
        UntrustedReason::StateUnavailable(detail) => writeln!(
            stderr,
            "project file {} cannot use project trust state ({detail}); run `agentenv project status`, set the required state-location variables, and retry",
            path.display()
        )?,
        _ => writeln!(
            stderr,
            "project file {} is untrusted; run `agentenv project status` to inspect it, then run `agentenv project allow` to approve it",
            path.display()
        )?,
    }
    stderr.flush()
}

fn parse_cli() -> Cli {
    match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            let is_display_request = matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            );
            let is_unknown_subcommand = matches!(error.kind(), ErrorKind::InvalidSubcommand);
            let mut output = error.to_string();
            if is_unknown_subcommand {
                output.push('\n');
                output.push_str(&Cli::command().render_help().to_string());
            }
            let result = if is_display_request {
                io::stdout().write_all(output.as_bytes())
            } else {
                io::stderr().write_all(output.as_bytes())
            };
            if let Err(write_error) = result {
                let _ = writeln!(
                    io::stderr(),
                    "failed to write CLI diagnostic: {write_error}"
                );
            }
            process::exit(if is_display_request { 0 } else { 1 });
        }
    }
}

fn write_outputs(stdout: &str, stderr: &str) -> io::Result<()> {
    io::stdout().write_all(stdout.as_bytes())?;
    io::stderr().write_all(stderr.as_bytes())
}

fn write_error(error: &AppError) -> io::Result<()> {
    let mut stderr = io::stderr();
    match error {
        AppError::Config(violations) => {
            let env = |name: &str| std::env::var(name).ok();
            if let Ok(path) = agentenv::config::locate::resolve_path(None, &env) {
                writeln!(stderr, "configuration file: {}", path.display())?;
            }
            for violation in violations {
                writeln!(stderr, "configuration error: {violation}")?;
            }
            Ok(())
        }
        _ => writeln!(stderr, "{error}"),
    }
}

fn print_help_and_exit() -> ! {
    let mut command = Cli::command();
    if let Err(error) = command.print_help() {
        let _ = writeln!(io::stderr(), "failed to write help: {error}");
    }
    let _ = writeln!(io::stdout());
    process::exit(AppError::Usage("a subcommand is required".to_owned()).exit_code());
}
