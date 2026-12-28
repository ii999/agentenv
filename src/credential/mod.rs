//! Credential resolution and storage behind a secret-safe provider seam.

#[cfg(unix)]
pub(crate) mod channel;
mod command;
mod env;
mod keychain;
mod keychain_error;
mod lifetime;
pub(crate) use lifetime::validate_uses;
pub use lifetime::{
    check_lifetime, inspect, issue, parse_duration, parse_expiry, timestamp, LifetimeError,
    ResolutionSession,
};
pub mod resolver;
mod secret;
mod shallow;
#[cfg(all(feature = "test-support", debug_assertions))]
mod test_store;
pub mod vault;

#[cfg(all(feature = "test-support", not(debug_assertions)))]
compile_error!("the test-support feature is restricted to debug builds");

pub(crate) use keychain::copy_to_keychain;
pub use keychain_error::{KeychainFailure, KeychainOperation, KeychainReason};
pub use secret::{CapturedSecret, Secret, SecretDomainError};
pub use shallow::{shallow_status, Status};

use crate::config::{CredentialDef, Provider as ProviderDef};
use crate::error::AppError;

/// The largest value the fill resolution stage accepts, in UTF-8 bytes.
/// Tokens and keys routinely exceed the 255-byte authentication limit.
pub const FILL_VALUE_LIMIT: usize = 8192;

/// Why a confidential resolution produced no value. Variants carry no bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfidentialError {
    /// The provider could not run or complete, or produced no usable value:
    /// spawn failure, read failure, unsuccessful exit, a store that could
    /// not be read, or output that is empty, contains NUL, or is not UTF-8.
    Execution,
    Missing,
    Lifetime(LifetimeError),
    /// The provider produced a value larger than the confidential capture
    /// bound for the requested stage.
    Value,
    /// A native Keychain failure with structured, secret-free diagnostics.
    Keychain(KeychainFailure),
    Vault(vault::VaultError),
}

/// The common interface for a configured credential provider.
///
/// Ordinary resolution keeps the historical terminal and line-oriented
/// provider behavior that `run` and `credential check` rely on. Confidential
/// resolution serves the sudo, SSH, and fill stages: a provider gets no
/// terminal input, its stderr is discarded, its output is captured into a
/// fixed buffer of at most [`FILL_VALUE_LIMIT`] + 2 bytes for plain values
/// or 64 KiB for JSON leases. Failures carry no candidate bytes.
pub trait Provider {
    fn shallow_status(&self) -> Status;
    fn resolve(&self) -> Result<Secret, AppError>;
    fn store(&self, value: Secret) -> Result<(), AppError>;
    /// Resolves for a confidential consumer. `line_oriented` removes exactly
    /// one trailing line ending from a captured line, as ordinary resolution
    /// does for environment credentials; authentication stages keep the raw
    /// bytes and reject line endings.
    fn resolve_confidential(&self, line_oriented: bool) -> Result<Secret, ConfidentialError>;
}

/// Selects the provider adapter for a validated credential definition.
pub fn provider_for(definition: &CredentialDef) -> Box<dyn Provider> {
    provider_with_io(definition, true, 255)
}

fn provider_with_io(
    definition: &CredentialDef,
    interactive: bool,
    limit: usize,
) -> Box<dyn Provider> {
    match &definition.provider {
        ProviderDef::Env { name } => {
            Box::new(env::EnvProvider::new(definition.name.clone(), name.clone()))
        }
        ProviderDef::Keychain { service, account } => Box::new(keychain::KeychainProvider::new(
            definition.name.clone(),
            service.clone(),
            account.clone(),
        )),
        ProviderDef::Vault { slot } => Box::new(vault::VaultProvider {
            slot: slot.clone(),
            auth_limit: definition.privileged().then_some(limit),
        }),
        ProviderDef::Command { argv } => Box::new(command::CommandProvider::new(
            definition.name.clone(),
            argv.clone(),
            definition.policy.lease,
            interactive,
        )),
    }
}

/// The result of deleting a credential's stored value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoredDeletion {
    /// The credential store held a value and it was deleted.
    Deleted,
    /// The credential store held no value for the definition.
    Absent,
}

/// Whether two keychain `(service, account)` selectors name the same platform
/// credential store item. Windows Credential Manager stores both as one
/// case-insensitive target `<account>.<service>`, so distinct selectors can
/// collide there; macOS Keychain and the Secret Service keep the two fields
/// apart.
pub fn same_keychain_item(left: (&str, &str), right: (&str, &str)) -> bool {
    if cfg!(windows) {
        windows_target(left) == windows_target(right)
    } else {
        left == right
    }
}

/// The case-folded target name the Windows keyring store derives from a
/// selector (an empty prefix and suffix around a `.` divider).
fn windows_target((service, account): (&str, &str)) -> String {
    format!("{account}.{service}").to_lowercase()
}

/// Deletes the stored value of a keychain or vault definition. Environment
/// and command credentials are managed externally.
pub fn delete_stored(definition: &CredentialDef) -> Result<StoredDeletion, AppError> {
    match &definition.provider {
        ProviderDef::Vault { slot } => vault::delete(slot, definition.privileged()),
        ProviderDef::Keychain { service, account } => keychain::KeychainProvider::new(
            definition.name.clone(),
            service.clone(),
            account.clone(),
        )
        .delete(),
        other => Err(AppError::Usage(format!(
            "credential '{}' uses the {} provider, whose value agentenv does not store; drop \
             --delete-stored and remove the value with that provider's own tooling",
            definition.name,
            other.kind()
        ))),
    }
}

#[cfg(test)]
mod storage_identity_tests {
    use super::windows_target;

    #[test]
    fn distinct_selectors_can_share_a_windows_target() {
        assert_eq!(
            windows_target(("corp.api", "deploy")),
            windows_target(("api", "deploy.corp"))
        );
        assert_eq!(
            windows_target(("Service", "Account")),
            windows_target(("service", "account"))
        );
        assert_ne!(
            windows_target(("service", "a")),
            windows_target(("service", "b"))
        );
    }
}
