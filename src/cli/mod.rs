//! CLI command definitions and dispatch.
//!
//! This module owns the full clap grammar and the top-level dispatch in
//! [`execute`]. Read commands are thin glue over `query` and `query::render`
//! and stay inline; the config-write flow lives in [`write`], the credential
//! runtime commands in [`credential`], and whole-file validation in
//! [`validate`], and self-update in [`update`].

mod credential;
mod doctor;
mod fill;
mod keychain;
mod plan;
mod project;
mod signals;
mod sudo;
mod update;
mod validate;
mod vault;
mod write;

#[cfg(unix)]
pub use signals::latch_startup_signals;

use clap::{Args, Subcommand};

use agentenv::config::{is_valid_env_name, Config};
use agentenv::credential::parse_duration;
use agentenv::error::AppError;
use agentenv::path::{single_entry_name, Segments};
use agentenv::project::{model::ProjectPin, ProjectContext};
use agentenv::query::{self, render};

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Execute a command using a configured local or SSH sudo target.
    Sudo(sudo::SudoArgs),
    /// Run a command with the selected entries' injected environment.
    Run(RunArgs),
    /// List entries in the active profile.
    List(ListArgs),
    /// Show one entry and its values.
    Show { entry: String },
    /// Read one scalar field or raw JSON value.
    Get { path: String },
    /// Search entries and fields in the active profile.
    Find(FindArgs),
    /// Diagnose configuration, project requirements and credential availability.
    Doctor(doctor::DoctorArgs),
    /// Validate the configuration file.
    Validate,
    /// Inspect configured credential definitions.
    Credential(CredentialArgs),
    /// Inspect and manage the discovered project configuration file.
    Project(ProjectArgs),
    /// Write one value at a profile-scoped path.
    Set(SetArgs),
    /// Remove a field or table at a profile-scoped path.
    Unset { path: String },
    /// Create the config file at the resolved path.
    Init,
    /// Install the latest release over this binary and its agent skills.
    Update(update::UpdateArgs),
    /// Set up macOS credential access, inspect Keychain state, or unlock it.
    Keychain(keychain::KeychainArgs),
    /// Manage the encrypted local credential vault and portable backups.
    Vault(vault::VaultArgs),
}

#[derive(Debug, Args)]
pub struct SetArgs {
    /// Target path in the segment grammar (same as `get`).
    pub path: String,
    /// The value to write.
    pub value: String,
    /// The TOML type the value is written as.
    #[arg(
        long = "type",
        value_enum,
        value_name = "TYPE",
        default_value = "string"
    )]
    pub value_type: ValueType,
    /// Entry description, written to the entry named by the first path
    /// segment (overwrites an existing description).
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,
    /// Create the profile named by --profile, with this description.
    #[arg(long, value_name = "TEXT")]
    pub create_profile: Option<String>,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum ValueType {
    /// A TOML string (the default).
    String,
    /// A TOML integer.
    Int,
    /// A TOML float.
    Float,
    /// A TOML boolean (`true` or `false`).
    Bool,
    /// A JSON value converted to TOML (arrays and objects allowed).
    Json,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Entry to inject; repeat this option to combine entries.
    #[arg(long = "with", value_name = "ENTRY", num_args = 1)]
    pub entries: Vec<String>,
    /// Preview variable names, sources and conflicts without running anything.
    #[arg(long)]
    pub plan: bool,
    /// Inject this credential directly for this process only, without editing an entry.
    #[arg(long, value_name = "CREDENTIAL")]
    pub session: Vec<String>,
    /// Require this much lifetime on every issued credential at launch.
    #[arg(long, value_parser = parse_duration)]
    pub min_ttl: Option<time::Duration>,
    /// Send the credential to the target's standard input and close the pipe.
    #[arg(long, value_name = "CREDENTIAL")]
    pub stdin_from: Option<String>,
    /// Append one LF after the exact credential bytes.
    #[arg(long, requires = "stdin_from")]
    pub stdin_newline: bool,
    /// Launch with a curated minimal environment (base + --keep + injections)
    /// instead of the full parent environment.
    #[arg(long)]
    pub pure: bool,
    /// With --pure, carry this parent variable into the target; repeatable.
    #[arg(long = "keep", value_name = "NAME", num_args = 1)]
    pub keep: Vec<String>,
    /// The command to launch, after `--`.
    #[arg(last = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

/// Validates `--pure`/`--keep` combinations during argument handling, before
/// project discovery, configuration loading, or credential resolution
/// (SPEC-002). Diagnostics never reproduce an argument's text at or after its
/// first `=` (SPEC-004).
pub fn validate_run_environment_flags(args: &RunArgs) -> Result<(), AppError> {
    if args.entries.is_empty() && args.session.is_empty() && args.stdin_from.is_none() {
        return Err(AppError::Usage(
            "run requires --with <ENTRY>, --session <CREDENTIAL> or --stdin-from <CREDENTIAL>"
                .into(),
        ));
    }
    if !args.plan && args.command.first().is_none_or(|cmd| cmd.is_empty()) {
        return Err(AppError::Usage(
            "use 'agentenv run --with <entry> -- <command> [args...]' or specify --plan".into(),
        ));
    }
    if !args.pure && !args.keep.is_empty() {
        return Err(AppError::Usage(
            "--keep requires --pure; add --pure or drop --keep".to_owned(),
        ));
    }
    for name in &args.keep {
        if is_valid_env_name(name) {
            continue;
        }
        return Err(AppError::Usage(
            if let Some((shown, _)) = name.split_once('=') {
                format!(
                    "--keep '{shown}' includes '='; pass only the environment variable name \
                 ([A-Za-z_][A-Za-z0-9_]*)"
                )
            } else {
                format!(
                    "--keep '{name}' is not a valid environment variable name; use \
                 [A-Za-z_][A-Za-z0-9_]*"
                )
            },
        ));
    }
    Ok(())
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// List profiles without selecting one.
    #[arg(long)]
    pub profiles: bool,
    /// Show one entry; nested fields are included in text output.
    pub entry: Option<String>,
}

#[derive(Debug, Args)]
pub struct FindArgs {
    /// Search all profiles without selecting one.
    #[arg(long)]
    pub all_profiles: bool,
    /// Match entries injecting all requested environment names.
    #[arg(long, value_name = "ENV", conflicts_with = "needle")]
    pub provides: Vec<String>,
    #[arg(required_unless_present = "provides")]
    pub needle: Option<String>,
}

#[derive(Debug, Args)]
pub struct CredentialArgs {
    #[command(subcommand)]
    pub command: CredentialCommand,
}

#[derive(Debug, Args)]
pub struct ProjectArgs {
    #[command(subcommand)]
    pub command: ProjectCommand,
}

#[derive(Debug, Subcommand)]
pub enum ProjectCommand {
    /// Create a selection-only .agentenv.toml in the working directory.
    Init(project::InitArgs),
    /// Discover missing requirements and apply explicit local values or bindings.
    Setup(project::SetupArgs),
    /// Report the discovered project's trust state and requirements.
    Status,
    /// Approve the discovered project's current contents.
    Allow,
    /// Remove approval for the discovered project.
    Revoke,
}

#[derive(Debug, Subcommand)]
pub enum CredentialCommand {
    /// List credential definitions without resolving them.
    List {
        /// Only definitions without profile references.
        #[arg(long)]
        unused: bool,
        /// Only definitions sharing a keychain item or vault slot.
        #[arg(long)]
        shared: bool,
        /// Only expired credentials or those expiring in this interval (default 7d).
        #[arg(long, num_args = 0..=1, default_missing_value = "7d", value_parser = parse_duration)]
        expiring: Option<time::Duration>,
    },
    /// Show referencing paths and shared stored items across profiles.
    Refs { name: String },
    /// Resolve a credential without printing its value.
    Check {
        name: String,
        /// Require a known remaining lifetime, e.g. 30m.
        #[arg(long, value_parser = parse_duration)]
        min_ttl: Option<time::Duration>,
    },
    /// Store a keychain or vault credential through a local dialog, terminal, or stdin.
    Set {
        name: String,
        /// Select a local input interface; omitted keeps terminal/stdin detection.
        #[arg(long, value_enum, value_name = "MODE")]
        input: Option<CredentialInput>,
    },
    /// Rename a credential and its references in every profile.
    Rename { name: String, new_name: String },
    /// Copy a credential into the vault or platform keychain, retaining its source.
    Migrate {
        name: String,
        #[arg(long, value_enum)]
        to: StorageKind,
        /// Keychain service. Defaults to agentenv.
        #[arg(long)]
        service: Option<String>,
        /// Defaults to the credential name.
        #[arg(long)]
        account: Option<String>,
    },
    /// Store a replacement value and optionally renew its expiration.
    Rotate {
        name: String,
        #[arg(long, value_enum)]
        input: Option<CredentialInput>,
        /// Also replace the value read by other definitions sharing this item.
        #[arg(long)]
        shared: bool,
        #[command(flatten)]
        expiry: ExpiryArgs,
        /// Remove the local expiration after a successful save.
        #[arg(long, conflicts_with_all = ["ttl","expires_at"])]
        clear_expiry: bool,
    },
    /// Add a credential definition to the config file.
    Add(Box<CredentialAddArgs>),
    /// Edit credential usages, expiration or fill destinations without reading the value.
    Update(CredentialUpdateArgs),
    /// Remove a credential definition that no profile entry references.
    Remove(CredentialRemoveArgs),
    /// Deliver a credential into a browser or desktop destination without printing it.
    Fill(Box<fill::CredentialFillArgs>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CredentialInput {
    /// Open a local desktop window and wait for Save or Cancel.
    Dialog,
    /// Open the editable terminal interface; requires terminal stdin.
    Terminal,
}

#[derive(Debug, Args)]
pub struct CredentialUpdateArgs {
    pub name: String,
    #[command(flatten)]
    pub policy: PolicyArgs,
    /// Drop destination restrictions from this definition.
    #[arg(long, conflicts_with_all = ["allow_origin","allow_bundle_id","allow_executable"])]
    pub clear_fill_policy: bool,
    /// Remove the local expiration from this definition.
    #[arg(long, conflicts_with_all = ["ttl","expires_at"])]
    pub clear_expiry: bool,
    /// Permitted credential consumer. Repeat for additional compatible usages.
    #[arg(long = "usage", value_enum, num_args = 1)]
    pub usages: Vec<CredentialUsageArg>,
    /// Required when selecting environment usage; forbidden otherwise.
    #[arg(long = "inject-as", value_name = "ENV")]
    pub inject_as: Option<String>,
}

#[derive(Debug, Args)]
pub struct CredentialRemoveArgs {
    pub name: String,
    /// Also delete the stored value this definition reads. Cannot be undone.
    #[arg(long)]
    pub delete_stored: bool,
    /// Confirm --delete-stored without a terminal prompt.
    #[arg(long, requires = "delete_stored")]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct ExpiryArgs {
    /// Expire after this interval, e.g. 30m or 1d.
    #[arg(long, value_parser = parse_duration, conflicts_with = "expires_at")]
    pub ttl: Option<time::Duration>,
    /// Absolute RFC 3339 expiration time with UTC offset.
    #[arg(long, value_parser = agentenv::credential::parse_expiry)]
    pub expires_at: Option<time::OffsetDateTime>,
}

#[derive(Debug, Args)]
pub struct PolicyArgs {
    #[command(flatten)]
    pub expiry: ExpiryArgs,
    /// Allow filling this exact HTTP(S) origin. Repeat to permit more origins.
    #[arg(long)]
    pub allow_origin: Vec<String>,
    /// Allow filling this macOS application. Repeat to permit more applications.
    #[arg(long)]
    pub allow_bundle_id: Vec<String>,
    /// Allow filling this Windows application by absolute executable path.
    #[arg(long)]
    pub allow_executable: Vec<String>,
}

#[derive(Debug, Args)]
pub struct CredentialAddArgs {
    #[command(flatten)]
    pub policy: PolicyArgs,
    /// The command returns a fresh JSON object with value and expires_at.
    #[arg(long, value_parser = ["json"])]
    pub output: Option<String>,
    /// The credential name ([A-Za-z0-9_-]+).
    pub name: String,
    /// The credential's description.
    #[arg(long, value_name = "TEXT")]
    pub description: String,
    /// The provider holding the credential value.
    #[arg(long, value_enum, value_name = "PROVIDER")]
    pub provider: ProviderKind,
    /// The environment variable this credential injects by default.
    #[arg(long = "inject-as", value_name = "ENV")]
    pub inject_as: Option<String>,
    /// Permitted credential consumer; omitted defaults to environment.
    #[arg(long = "usage", value_enum, num_args = 1)]
    pub usages: Vec<CredentialUsageArg>,
    /// env provider: the environment variable holding the value.
    #[arg(long = "env-var", value_name = "NAME")]
    pub env_var: Option<String>,
    /// keychain provider: the credential-store service.
    #[arg(long, value_name = "SERVICE")]
    pub service: Option<String>,
    /// keychain provider: the credential-store account.
    #[arg(long, value_name = "ACCOUNT")]
    pub account: Option<String>,
    /// Vault slot. Defaults to the credential name.
    #[arg(long)]
    pub slot: Option<String>,
    /// command provider: one argv element per flag, in order.
    #[arg(long = "argv", value_name = "ARG")]
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum StorageKind {
    Keychain,
    Vault,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum ProviderKind {
    /// Read an environment variable.
    Env,
    /// Read the platform credential store.
    Keychain,
    /// Read an item from the local encrypted vault.
    Vault,
    /// Run an external command; its stdout supplies the value.
    Command,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum CredentialUsageArg {
    Environment,
    Fill,
    Stdin,
    Sudo,
    SshPassword,
}

pub struct Invocation {
    pub profile: Option<String>,
    pub json: bool,
    pub command: Command,
    pub project: ProjectContext,
}

pub struct Output {
    pub stdout: String,
    pub stderr: String,
    pub status: i32,
}

impl Output {
    pub fn success(stdout: String, stderr: String) -> Self {
        Self {
            stdout,
            stderr,
            status: 0,
        }
    }
}

pub fn execute(invocation: Invocation) -> Result<Output, AppError> {
    let env = |name: &str| std::env::var(name).ok();
    if let Command::Project(args) = &invocation.command {
        return project::execute(args, invocation.profile.as_deref(), invocation.json, &env);
    }
    if let Command::Update(args) = invocation.command {
        return update::execute(args, invocation.json, &env);
    }
    if let Command::Vault(args) = invocation.command {
        return vault::execute(args, invocation.json, &env);
    }
    if let Command::Keychain(args) = invocation.command {
        return keychain::execute(args, invocation.json);
    }
    if let Command::Doctor(args) = invocation.command {
        return doctor::execute(
            args,
            invocation.profile.as_deref(),
            &invocation.project,
            invocation.json,
            &env,
        );
    }
    if matches!(&invocation.command, Command::Validate) {
        if invocation.json {
            return Err(AppError::Usage(
                "validate does not support --json".to_owned(),
            ));
        }
        return validate::validate_config(&env)
            .map(|_| Output::success("Configuration is valid.\n".to_owned(), String::new()));
    }
    if matches!(
        &invocation.command,
        Command::Set(_)
            | Command::Unset { .. }
            | Command::Init
            | Command::Credential(CredentialArgs {
                command: CredentialCommand::Add(_)
                    | CredentialCommand::Update(_)
                    | CredentialCommand::Rename { .. }
                    | CredentialCommand::Migrate { .. }
                    | CredentialCommand::Rotate { .. }
                    | CredentialCommand::Remove(_),
            })
    ) {
        return write::execute(invocation, &env);
    }
    let config = Config::load(None, &env)?;
    match invocation.command {
        Command::Sudo(args) => {
            let profile = select_profile(
                &config,
                invocation.profile.as_deref(),
                &env,
                &invocation.project,
            )?;
            sudo::execute(&config, profile, args, invocation.json)
        }
        Command::Validate | Command::Doctor(_) => {
            unreachable!("validate returns before loading the configuration")
        }
        Command::Set(_)
        | Command::Unset { .. }
        | Command::Init
        | Command::Credential(CredentialArgs {
            command:
                CredentialCommand::Add(_)
                | CredentialCommand::Update(_)
                | CredentialCommand::Rename { .. }
                | CredentialCommand::Migrate { .. }
                | CredentialCommand::Rotate { .. }
                | CredentialCommand::Remove(_),
        }) => {
            unreachable!("write commands return before loading the configuration")
        }
        Command::Run(args) => plan::run(
            &config,
            args,
            invocation.profile.as_deref(),
            &invocation.project,
            invocation.json,
            &env,
        ),
        Command::List(args) if args.profiles => {
            if args.entry.is_some() {
                return Err(AppError::Usage(
                    "list accepts either --profiles or an entry name".to_owned(),
                ));
            }
            let profiles = query::profiles(&config);
            let stdout = if invocation.json {
                json_line(render::profiles_json(config.version, &profiles))
            } else {
                render::profiles_text(&profiles)
            };
            Ok(Output {
                stdout,
                stderr: String::new(),
                status: 0,
            })
        }
        Command::List(args) => {
            let profile = select_profile(
                &config,
                invocation.profile.as_deref(),
                &env,
                &invocation.project,
            )?;
            if let Some(entry_argument) = args.entry {
                let entry_name = single_entry_name(&entry_argument)?;
                let entry = query::entry(&config, profile, &entry_name, &env)?;
                let stdout = if invocation.json {
                    json_line(render::entry_json(config.version, &entry))
                } else {
                    render::entry_text(&entry, false)
                };
                Ok(Output {
                    stdout,
                    stderr: String::new(),
                    status: 0,
                })
            } else {
                let listing = query::list(&config, profile, &env);
                let stdout = if invocation.json {
                    json_line(render::list_json(config.version, &listing))
                } else {
                    render::list_text(&listing)
                };
                Ok(Output {
                    stdout,
                    stderr: String::new(),
                    status: 0,
                })
            }
        }
        Command::Show {
            entry: entry_argument,
        } => {
            let profile = select_profile(
                &config,
                invocation.profile.as_deref(),
                &env,
                &invocation.project,
            )?;
            let entry_name = single_entry_name(&entry_argument)?;
            let entry = query::entry(&config, profile, &entry_name, &env)?;
            let stdout = if invocation.json {
                json_line(render::entry_json(config.version, &entry))
            } else {
                render::entry_text(&entry, true)
            };
            Ok(Output {
                stdout,
                stderr: String::new(),
                status: 0,
            })
        }
        Command::Get { path } => {
            let profile = select_profile(
                &config,
                invocation.profile.as_deref(),
                &env,
                &invocation.project,
            )?;
            let path = Segments::parse(&path)?;
            let value = query::get(profile, &path)?;
            if invocation.json {
                Ok(Output {
                    stdout: json_line(render::raw_get_json(value)),
                    stderr: String::new(),
                    status: 0,
                })
            } else if let Some(stdout) = render::get_text(value) {
                Ok(Output {
                    stdout,
                    stderr: String::new(),
                    status: 0,
                })
            } else {
                Err(AppError::Usage(format!(
                    "'{}' is {} {}; use --json to retrieve it{}",
                    path.render(),
                    if value.type_str() == "array" {
                        "an"
                    } else {
                        "a"
                    },
                    value.type_str(),
                    if value.as_table().is_some() {
                        "; use 'agentenv show <entry>' for a readable entry view"
                    } else {
                        ""
                    }
                )))
            }
        }
        Command::Find(args) => {
            let selected = if args.all_profiles {
                config.profiles.iter().collect::<Vec<_>>()
            } else {
                vec![select_profile(
                    &config,
                    invocation.profile.as_deref(),
                    &env,
                    &invocation.project,
                )?]
            };
            let Some(needle) = args.needle else {
                return plan::find(&config, selected, &args.provides, invocation.json, &env);
            };
            let matches = query::find(&config, selected, &needle, &env)?;
            let stderr = if matches.is_empty() && !invocation.json {
                format!("No matches for '{needle}'.\n")
            } else {
                String::new()
            };
            let stdout = if invocation.json {
                json_line(render::find_json(config.version, &matches))
            } else {
                render::find_text(&matches)
            };
            Ok(Output {
                stdout,
                stderr,
                status: 0,
            })
        }
        Command::Credential(CredentialArgs {
            command:
                CredentialCommand::List {
                    unused,
                    shared,
                    expiring,
                },
        }) => {
            let now = time::OffsetDateTime::now_utc();
            let credentials = query::credentials(&config, &env)
                .into_iter()
                .filter(|view| {
                    let def = config
                        .credential(&view.summary.name)
                        .expect("known definition");
                    (!unused || config.references(def).is_empty())
                        && (!shared || !config.sharing_store(def).is_empty())
                        && expiring.is_none_or(|period| {
                            def.policy
                                .expires_at
                                .is_some_and(|time| time - now <= period)
                        })
                })
                .collect::<Vec<_>>();
            let stdout = if invocation.json {
                json_line(render::credentials_json(config.version, &credentials))
            } else {
                render::credentials_text(&credentials)
            };
            Ok(Output {
                stdout,
                stderr: String::new(),
                status: 0,
            })
        }
        Command::Credential(CredentialArgs {
            command: CredentialCommand::Check { name, min_ttl },
        }) => credential::check(&config, &name, min_ttl, invocation.json),
        Command::Credential(CredentialArgs {
            command: CredentialCommand::Refs { name },
        }) => credential::refs(&config, &name, invocation.json),
        Command::Credential(CredentialArgs {
            command: CredentialCommand::Set { name, input },
        }) => credential::set(&config, &name, input, invocation.json, Default::default()),
        Command::Credential(CredentialArgs {
            command: CredentialCommand::Fill(args),
        }) => {
            let profile = if args.with.is_some() {
                Some(select_profile(
                    &config,
                    invocation.profile.as_deref(),
                    &env,
                    &invocation.project,
                )?)
            } else {
                None
            };
            fill::execute(&config, profile, *args, invocation.json)
        }
        Command::Project(_) | Command::Update(_) | Command::Keychain(_) | Command::Vault(_) => {
            unreachable!("project and update commands return before loading the configuration")
        }
    }
}

fn select_profile<'a>(
    config: &'a Config,
    flag: Option<&str>,
    env: &impl Fn(&str) -> Option<String>,
    project: &ProjectContext,
) -> Result<&'a agentenv::config::Profile, AppError> {
    let env_profile = env("AGENTENV_PROFILE");
    config.select_profile(flag, env_profile.as_deref(), trusted_project_pin(project))
}

pub(super) fn trusted_project_pin(project: &ProjectContext) -> Option<&ProjectPin> {
    match project {
        ProjectContext::Trusted { meta, .. } => meta.pin.as_ref(),
        ProjectContext::None | ProjectContext::Untrusted { .. } => None,
    }
}

/// Renders one JSON document as a single stdout line. A `Value` always
/// serializes: its object keys are strings.
pub(super) fn json_line(value: serde_json::Value) -> String {
    serde_json::to_string(&value).expect("JSON values are serializable") + "\n"
}

/// Renders an entry name as the `--with` argument the path grammar accepts
/// (`agentenv::path`): a name containing `.` or whitespace must be a quoted
/// segment, and the result is then quoted for the shell.
pub(crate) fn entry_word(entry: &str) -> String {
    if entry.contains('.') || entry.chars().any(char::is_whitespace) {
        shell_word(&format!("\"{entry}\""))
    } else {
        shell_word(entry)
    }
}

/// Quotes `text` for a command line shown to the user, leaving plain words
/// as they are so the usual case stays readable.
pub(crate) fn shell_word(text: &str) -> String {
    let plain = !text.is_empty()
        && text.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'_' | b'.' | b'/' | b':' | b'@' | b'%' | b'+' | b'=' | b'-'
                )
        });
    if plain {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod printed_command_tests {
    use super::{entry_word, shell_word};

    #[test]
    fn printed_names_survive_the_shell_and_the_path_grammar() {
        assert_eq!(shell_word("work"), "work");
        assert_eq!(shell_word("two words"), "'two words'");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
        assert_eq!(entry_word("prod_admin"), "prod_admin");
        assert_eq!(entry_word("prod.admin"), "'\"prod.admin\"'");
        assert_eq!(entry_word("two words"), "'\"two words\"'");
    }
}
