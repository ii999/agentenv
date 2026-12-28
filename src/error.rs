use std::fmt;

use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub path: String,
    pub message: String,
}

impl fmt::Display for Violation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.path, self.message)
    }
}

#[derive(Debug, Error)]
pub enum AppError {
    #[error("usage error: {0}")]
    Usage(String),

    #[error("configuration error: {0:?}")]
    Config(Vec<Violation>),

    #[error("name resolution error: {0}")]
    NotFound(String),

    #[error("credential error: {0}")]
    Credential(String),

    #[error("credential error: {0}")]
    MissingCredential(String),

    #[error("credential error: {0}")]
    Lifetime(crate::credential::LifetimeError),

    #[error("credential error: {0}")]
    Keychain(crate::credential::KeychainFailure),

    #[error("credential error: {0}")]
    Vault(#[from] crate::credential::vault::VaultError),

    #[error("injection error: {0}")]
    Injection(String),

    #[error("project trust error: {0}")]
    ProjectTrust(String),

    #[error("target is not executable: {0}")]
    TargetNotExecutable(String),

    #[error("update error: {0}")]
    Update(String),

    /// A sudo execution failure; its completion decides the exit status.
    #[error("sudo-execution: {0}")]
    Sudo(crate::sudo::SudoError),

    /// A filling failure before any mutation was attempted.
    #[error("credential-fill: {0}")]
    Fill(String),

    /// A filling failure after mutation may have started or completed.
    #[error("credential-fill: {0}")]
    FillUncertain(String),
}

impl AppError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) => 1,
            Self::Config(_) => 2,
            Self::NotFound(_) => 3,
            Self::Credential(_) | Self::MissingCredential(_) | Self::Lifetime(_) => 4,
            Self::Keychain(_) | Self::Vault(_) => 4,
            Self::Injection(_) => 4,
            Self::ProjectTrust(_) => 5,
            Self::Update(_) => 7,
            Self::Sudo(error) => match error.completion() {
                crate::sudo::Completion::Known => 9,
                crate::sudo::Completion::Unconfirmed => 10,
            },
            Self::Fill(_) => 8,
            Self::FillUncertain(_) => 11,
            Self::TargetNotExecutable(_) => 127,
        }
    }
}
