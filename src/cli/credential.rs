//! Credential diagnostics, reference reports, and local input for storage or rotation.

mod dialog;
mod terminal;

use std::io::{self, IsTerminal, Read};

use agentenv::config::write::lifecycle::SavePolicy;
use agentenv::config::{Config, CredentialDef, Provider};
use agentenv::credential::{provider_for, CapturedSecret, Secret};
use agentenv::error::AppError;

use super::{CredentialInput, Output};

pub(super) fn check(
    config: &Config,
    name: &str,
    minimum: Option<time::Duration>,
    json: bool,
) -> Result<Output, AppError> {
    use agentenv::credential::{timestamp, ResolutionSession};
    use serde_json::json;
    let result = credential_for(config, name)
        .and_then(|definition| ResolutionSession::default().check(definition, minimum, !json));
    match result {
        Ok(expiry) => {
            let expiry = expiry.map(timestamp);
            let stdout = if json {
                super::json_line(
                    json!({"version":1,"credential":name,"status":"available","expires_at":expiry}),
                )
            } else {
                let mut text = format!("Credential '{name}' is available.\n");
                if let Some(expiry) = expiry {
                    text.push_str(&format!("Expires at {expiry}.\n"));
                }
                text
            };
            Ok(Output::success(stdout, String::new()))
        }
        Err(error) if json => Ok(Output {
            stdout: super::json_line(
                json!({"version":1,"credential":name,"status":"unavailable","reason":failure_reason(&error),"message":error.to_string()}),
            ),
            stderr: String::new(),
            status: error.exit_code(),
        }),
        Err(error) => Err(error),
    }
}

pub(super) fn failure_reason(error: &AppError) -> serde_json::Value {
    use serde_json::json;
    match error {
        AppError::NotFound(_) => json!("undefined"),
        AppError::Lifetime(reason) => json!(reason),
        AppError::MissingCredential(_) => json!("missing"),
        AppError::Keychain(failure) => json!(failure.reason),
        AppError::Vault(reason) => json!(reason),
        _ => json!("provider-failed"),
    }
}

pub(super) fn refs(config: &Config, name: &str, json: bool) -> Result<Output, AppError> {
    let definition = credential_for(config, name)?;
    let references = config.references(definition);
    let shared = config.sharing_store(definition);
    let stdout = if json {
        super::json_line(
            serde_json::json!({"version":1,"credential":name,"provider":definition.provider.kind(),"references":references,"shared_store":shared}),
        )
    } else {
        let mut text = format!("Credential: {name} ({})\n", definition.provider.kind());
        if references.is_empty() {
            text.push_str("No profile entries reference this credential.\n");
        }
        for item in references {
            text.push_str(&format!(
                "  {} → {}\n",
                item.path,
                item.target.as_deref().unwrap_or(item.usage)
            ));
        }
        if !shared.is_empty() {
            text.push_str(&format!(
                "Shared {} item: {}\n",
                definition.provider.kind(),
                shared.join(", ")
            ));
        }
        text
    };
    Ok(Output::success(stdout, String::new()))
}

pub(super) fn set(
    config: &Config,
    name: &str,
    input: Option<CredentialInput>,
    json: bool,
    policy: SavePolicy,
) -> Result<Output, AppError> {
    if json && input != Some(CredentialInput::Dialog) {
        return Err(AppError::Usage(
            "this input mode does not support --json. Use --input dialog --json on a local desktop or omit --json".into(),
        ));
    }
    let credential = credential_for(config, name)?;
    if !matches!(
        &credential.provider,
        Provider::Keychain { .. } | Provider::Vault { .. }
    ) {
        return Err(AppError::Usage(format!(
            "credential '{}' uses the {} provider and is managed externally; use its provider's tooling, then run 'agentenv credential check {}'",
            name,
            credential.provider.kind(),
            name
        )));
    }
    if matches!(credential.provider, Provider::Vault { .. })
        && !agentenv::credential::vault::location()?.1
    {
        return Err(agentenv::credential::vault::VaultError::Uninitialized.into());
    }
    if input == Some(CredentialInput::Dialog) {
        return Ok(dialog::edit_and_store(credential, policy).output(name, json));
    }
    if io::stdin().is_terminal() {
        return terminal::edit_and_store(credential, policy);
    }
    if input == Some(CredentialInput::Terminal) {
        return Err(AppError::Usage("terminal input needs an interactive terminal; run the command at a terminal or use '--input dialog' on a local desktop".into()));
    }
    provider_for(credential).store(read_piped_secret(policy)?)?;
    Ok(Output {
        stdout: format!("Credential '{name}' stored.\n"),
        stderr: String::new(),
        status: 0,
    })
}

pub(super) fn credential_for<'a>(
    config: &'a Config,
    name: &str,
) -> Result<&'a CredentialDef, AppError> {
    config.credential(name).ok_or_else(|| {
        let defined = config
            .credentials
            .iter()
            .map(|credential| credential.name.as_str())
            .collect::<Vec<_>>();
        let names = if defined.is_empty() {
            "(none defined)".to_owned()
        } else {
            defined.join(", ")
        };
        AppError::NotFound(format!(
            "credential '{name}' is not defined; defined credentials: {names}; run 'agentenv credential list' to inspect them"
        ))
    })
}

fn read_piped_secret(policy: SavePolicy) -> Result<Secret, AppError> {
    let mut bytes = Vec::new();
    io::stdin().read_to_end(&mut bytes).map_err(|error| {
        AppError::Usage(format!(
            "could not read credential input: {error}. Check the input stream and retry the same command"
        ))
    })?;
    let candidate = CapturedSecret::new(bytes)
        .strip_one_trailing_newline()
        .into_secret();
    policy
        .validate(candidate)
        .map_err(|error| AppError::Usage(format!("credential value is invalid: {error}")))
}
