//! Execution of the config-write commands (`set`, `unset`, `init`, and the
//! `credential add`, `credential update`, and `credential remove` definition
//! edits).

use std::io::{self, BufRead, IsTerminal, Write};

use super::{ExpiryArgs, PolicyArgs};
use agentenv::config::write as config_write;
use agentenv::config::write::{
    CredentialAddRequest, CredentialUpdateRequest, ProviderSpec, SetRequest, ValueSpec,
};
use agentenv::config::{CredentialUsage, Provider};
use agentenv::credential::{self, KeychainReason, StoredDeletion};
use agentenv::error::AppError;
use config_write::lifecycle::{self, ExpiryEdit, PolicyEdit};

use super::{
    trusted_project_pin, Command, CredentialAddArgs, CredentialArgs, CredentialCommand,
    CredentialRemoveArgs, CredentialUsageArg, Invocation, Output, ProviderKind, StorageKind,
    ValueType,
};

/// Runs a config-write command (`set`, `unset`, `init`, `credential add`).
/// Write commands load and validate through `config::write` themselves, so
/// they run before the read-side `Config::load`.
pub(super) fn execute(
    invocation: Invocation,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Output, AppError> {
    let project_pin = trusted_project_pin(&invocation.project).cloned();
    let command_name = match &invocation.command {
        Command::Set(_) => "set",
        Command::Unset { .. } => "unset",
        Command::Init => "init",
        Command::Credential(CredentialArgs {
            command: CredentialCommand::Add(_),
        }) => "credential add",
        Command::Credential(CredentialArgs {
            command: CredentialCommand::Update(_),
        }) => "credential update",
        Command::Credential(CredentialArgs {
            command: CredentialCommand::Remove(_),
        }) => "credential remove",
        Command::Credential(CredentialArgs {
            command: CredentialCommand::Rename { .. },
        }) => "credential rename",
        Command::Credential(CredentialArgs {
            command: CredentialCommand::Migrate { .. },
        }) => "credential migrate",
        Command::Credential(CredentialArgs {
            command:
                CredentialCommand::Rotate {
                    name,
                    input,
                    expiry,
                    clear_expiry,
                    shared,
                },
        }) => {
            let rotation =
                lifecycle::Rotation::prepare(name, expiry.edit(*clear_expiry)?, *shared, env)?;
            let result = super::credential::set(
                rotation.config(),
                name,
                *input,
                invocation.json,
                rotation.save_policy,
            )?;
            if result.status == 0 {
                rotation.finish()?;
            }
            return Ok(result);
        }
        Command::Credential(_) => unreachable!("read credential command routed to writer"),
        _ => unreachable!("write::execute handles only write commands"),
    };
    if invocation.json {
        return Err(AppError::Usage(format!(
            "{command_name} does not support --json. Omit the flag for this operation"
        )));
    }
    let stdout = match invocation.command {
        Command::Set(args) => config_write::set(
            SetRequest {
                profile_flag: invocation.profile,
                path: args.path,
                value: match args.value_type {
                    ValueType::String => ValueSpec::String(args.value),
                    ValueType::Int => ValueSpec::Int(args.value),
                    ValueType::Float => ValueSpec::Float(args.value),
                    ValueType::Bool => ValueSpec::Bool(args.value),
                    ValueType::Json => ValueSpec::Json(args.value),
                },
                description: args.description,
                create_profile: args.create_profile,
            },
            env,
            project_pin.as_ref(),
        )?,
        Command::Unset { path } => config_write::unset(
            invocation.profile.as_deref(),
            &path,
            env,
            project_pin.as_ref(),
        )?,
        Command::Init => config_write::init(env)?,
        Command::Credential(CredentialArgs {
            command: CredentialCommand::Add(args),
        }) => config_write::credential_add(credential_add_request(*args)?, env)?,
        Command::Credential(CredentialArgs {
            command: CredentialCommand::Update(args),
        }) => config_write::credential_update(
            CredentialUpdateRequest {
                name: args.name,
                policy: args.policy.edit(
                    args.clear_expiry,
                    args.clear_fill_policy,
                    !args.usages.is_empty(),
                )?,
                usages: if args.usages.is_empty() {
                    Vec::new()
                } else {
                    normalize_usages(args.usages)
                },
                inject_as: args.inject_as,
            },
            env,
        )?,
        Command::Credential(CredentialArgs {
            command: CredentialCommand::Remove(args),
        }) => credential_remove(args, env)?,
        Command::Credential(CredentialArgs {
            command: CredentialCommand::Rename { name, new_name },
        }) => lifecycle::rename(&name, &new_name, env)?,
        Command::Credential(CredentialArgs {
            command:
                CredentialCommand::Migrate {
                    name,
                    service,
                    account,
                    to,
                },
        }) => match to {
            StorageKind::Keychain => lifecycle::migrate(
                &name,
                service.as_deref().unwrap_or("agentenv"),
                account.as_deref().unwrap_or(&name),
                env,
            )?,
            StorageKind::Vault => {
                if service.is_some() || account.is_some() {
                    return Err(AppError::Usage(
                        "--service and --account apply only to --to keychain".into(),
                    ));
                }
                config_write::vault::migrate(
                    &config_write::vault::Selection::single(name.clone()),
                    false,
                    false,
                    env,
                )?;
                format!("Credential '{name}' now uses the encrypted vault. The original source was retained.\n")
            }
        },
        _ => unreachable!("write::execute handles only write commands"),
    };
    Ok(Output {
        stdout,
        stderr: String::new(),
        status: 0,
    })
}

/// Removes a credential definition and, with `--delete-stored`, its keychain
/// value. The config file is written first and the value deleted second, so
/// no failure can leave a definition whose value is gone. A deletion the
/// provider refuses puts the definition back; an unconfirmed deletion leaves
/// it removed and says so.
fn credential_remove(
    args: CredentialRemoveArgs,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<String, AppError> {
    let prepared = config_write::prepare_credential_remove(&args.name, env)?;
    let definition = prepared.definition().clone();
    let name = &definition.name;
    let (kind, selector) = match &definition.provider {
        Provider::Keychain { service, account } => (
            "keychain",
            format!("service '{service}' and account '{account}'"),
        ),
        Provider::Vault { slot } => ("vault", format!("slot '{slot}'")),
        _ => {
            if args.delete_stored {
                credential::delete_stored(&definition)?;
            }
            return prepared.commit();
        }
    };
    let kept = format!("The {kind} value for {selector} was kept.");
    if !args.delete_stored {
        return Ok(format!("{}{kept}\n", prepared.commit()?));
    }
    let sharing = prepared.credentials_sharing_store();
    if !sharing.is_empty() {
        return Err(AppError::Usage(format!(
            "credential '{name}' shares its {kind} item ({selector}) with {}. Drop --delete-stored to remove only the definition",
            sharing.iter().map(|other| format!("'{other}'")).collect::<Vec<_>>().join(", ")
        )));
    }
    if !args.yes {
        confirm_stored_deletion(name, kind, &selector)?;
    }
    let published = prepared.publish()?;
    let removed = published.message();
    // Another writer may have added a definition for the same item after the
    // removal was written; its value must survive.
    if !published.is_current()? {
        eprint!("{removed}");
        return Err(AppError::Usage(format!(
            "the config file changed after the definition was removed, so the value was not \
             deleted. {kept}"
        )));
    }
    match credential::delete_stored(&definition) {
        Ok(deletion) => {
            let stored = match deletion {
                StoredDeletion::Deleted => format!("Deleted the {kind} value for {selector}.\n"),
                StoredDeletion::Absent => format!("No {kind} value was stored for {selector}.\n"),
            };
            Ok(format!("{stored}{removed}"))
        }
        Err(error) if deletion_unconfirmed(&error) => {
            eprint!("{removed}");
            Err(error)
        }
        Err(error) => {
            match published.restore() {
                Ok(()) => eprintln!(
                    "The value was not deleted, so the definition of '{name}' was restored."
                ),
                Err(restore) => eprintln!("{removed}{restore}. {kept}"),
            }
            Err(error)
        }
    }
}

/// A deletion whose outcome is unknown: the item may already be gone, so the
/// definition must not be restored to point at it.
fn deletion_unconfirmed(error: &AppError) -> bool {
    matches!(error, AppError::Keychain(failure) if failure.reason == KeychainReason::DeleteUnconfirmed)
}

/// Asks at the terminal before an irreversible deletion. Without a terminal
/// the caller must pass `--yes`.
fn confirm_stored_deletion(name: &str, kind: &str, selector: &str) -> Result<(), AppError> {
    if !io::stdin().is_terminal() {
        return Err(AppError::Usage(format!(
            "--delete-stored permanently deletes the {kind} value of credential '{name}'; \
             run the command at a terminal to confirm, or add --yes"
        )));
    }
    let mut stderr = io::stderr();
    let _ = write!(
        stderr,
        "Delete the {kind} value of credential '{name}' ({selector})? This cannot be undone. Type 'yes' to continue: "
    );
    let _ = stderr.flush();
    let mut answer = String::new();
    io::stdin()
        .lock()
        .read_line(&mut answer)
        .map_err(|error| AppError::Usage(format!("could not read the confirmation: {error}")))?;
    if answer.trim() != "yes" {
        return Err(AppError::Usage(
            "credential removal was not confirmed; nothing was changed".to_owned(),
        ));
    }
    Ok(())
}

/// Maps `credential add` flags onto the provider schema, refusing missing or
/// mismatched provider-specific flags (AC-005.4).
fn credential_add_request(args: CredentialAddArgs) -> Result<CredentialAddRequest, AppError> {
    let CredentialAddArgs {
        policy,
        output,
        name,
        description,
        provider,
        inject_as,
        usages,
        env_var,
        service,
        account,
        slot,
        argv,
    } = args;
    let missing = |flag: &str, provider: &str| {
        AppError::Usage(format!(
            "--{flag} is required for the {provider} provider; add --{flag} and retry"
        ))
    };
    let mismatched = |flag: &str, provider: &str| {
        AppError::Usage(format!(
            "--{flag} does not apply to the {provider} provider; drop --{flag} and retry"
        ))
    };
    if slot.is_some() && !matches!(provider, ProviderKind::Vault) {
        return Err(AppError::Usage("--slot requires --provider vault".into()));
    }
    let spec = match provider {
        ProviderKind::Vault => {
            if env_var.is_some() || service.is_some() || account.is_some() || !argv.is_empty() {
                return Err(AppError::Usage(
                    "vault credentials use --slot instead of external provider options".into(),
                ));
            }
            ProviderSpec::Vault { slot }
        }
        ProviderKind::Env => {
            if service.is_some() {
                return Err(mismatched("service", "env"));
            }
            if account.is_some() {
                return Err(mismatched("account", "env"));
            }
            if !argv.is_empty() {
                return Err(mismatched("argv", "env"));
            }
            ProviderSpec::Env {
                var: env_var.ok_or_else(|| missing("env-var", "env"))?,
            }
        }
        ProviderKind::Keychain => {
            if env_var.is_some() {
                return Err(mismatched("env-var", "keychain"));
            }
            if !argv.is_empty() {
                return Err(mismatched("argv", "keychain"));
            }
            ProviderSpec::Keychain {
                service: service.ok_or_else(|| missing("service", "keychain"))?,
                account: account.ok_or_else(|| missing("account", "keychain"))?,
            }
        }
        ProviderKind::Command => {
            if env_var.is_some() {
                return Err(mismatched("env-var", "command"));
            }
            if service.is_some() {
                return Err(mismatched("service", "command"));
            }
            if account.is_some() {
                return Err(mismatched("account", "command"));
            }
            if argv.is_empty() {
                return Err(missing("argv", "command"));
            }
            ProviderSpec::Command { argv }
        }
    };
    let explicit_usages = !usages.is_empty();
    Ok(CredentialAddRequest {
        name,
        description,
        provider: spec,
        policy: policy.edit(false, false, true)?,
        lease: output.is_some(),
        inject_as,
        usages: normalize_usages(usages),
        explicit_usages,
    })
}

fn normalize_usages(values: Vec<CredentialUsageArg>) -> Vec<CredentialUsage> {
    if values.is_empty() {
        return vec![CredentialUsage::Environment];
    }
    values
        .into_iter()
        .map(|value| match value {
            CredentialUsageArg::Environment => CredentialUsage::Environment,
            CredentialUsageArg::Fill => CredentialUsage::Fill,
            CredentialUsageArg::Stdin => CredentialUsage::Stdin,
            CredentialUsageArg::Sudo => CredentialUsage::Sudo,
            CredentialUsageArg::SshPassword => CredentialUsage::SshPassword,
        })
        .collect()
}

impl ExpiryArgs {
    fn edit(&self, clear: bool) -> Result<ExpiryEdit, AppError> {
        let date = match self.ttl {
            Some(duration) => Some(
                time::OffsetDateTime::now_utc()
                    .checked_add(duration)
                    .ok_or_else(|| AppError::Usage("--ttl is too large".into()))?,
            ),
            None => self.expires_at,
        };
        if let Some(expiry) = date {
            if expiry <= time::OffsetDateTime::now_utc() {
                return Err(AppError::Usage("supply a future expiration time".into()));
            }
            Ok(ExpiryEdit::Set(expiry))
        } else if clear {
            Ok(ExpiryEdit::Clear)
        } else {
            Ok(ExpiryEdit::Preserve)
        }
    }
}

impl PolicyArgs {
    fn edit(
        self,
        clear_expiry: bool,
        clear_fill: bool,
        has_usage: bool,
    ) -> Result<PolicyEdit, AppError> {
        let expiry = self.expiry.edit(clear_expiry)?;
        let destinations = (clear_fill
            || !self.allow_origin.is_empty()
            || !self.allow_bundle_id.is_empty()
            || !self.allow_executable.is_empty())
        .then_some(agentenv::config::FillPolicy {
            origins: self.allow_origin,
            bundle_ids: self.allow_bundle_id,
            executables: self.allow_executable,
        });
        if !has_usage && destinations.is_none() && matches!(expiry, ExpiryEdit::Preserve) {
            return Err(AppError::Usage(
                "specify --usage, an expiry change or a fill policy".into(),
            ));
        }
        Ok(PolicyEdit {
            expiry,
            destinations,
        })
    }
}
