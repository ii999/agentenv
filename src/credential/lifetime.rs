//! Time limits apply when a value is issued. They do not revoke a value
//! that a program or destination has already received.
use serde::Deserialize;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

use super::{provider_with_io, CapturedSecret, ConfidentialError, Secret, FILL_VALUE_LIMIT};
use crate::config::{CredentialDef, CredentialUsage};
use crate::error::AppError;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LifetimeError {
    #[error("the credential expired. Renew it before use")]
    Expired,
    #[error("the credential expires before the requested minimum lifetime")]
    TooShort,
    #[error(
        "the credential has no known expiration. Set expires_at or use a JSON command provider"
    )]
    Unknown,
    #[error("the provider must return a JSON object containing a nonempty value and an RFC 3339 expires_at")]
    InvalidLease,
}

pub fn parse_duration(input: &str) -> Result<Duration, String> {
    let invalid = || "use a positive duration such as 30s, 15m, 2h or 7d".to_owned();
    let factor = match input.as_bytes().last() {
        Some(b's') => 1,
        Some(b'm') => 60,
        Some(b'h') => 3600,
        Some(b'd') => 86400,
        _ => return Err(invalid()),
    };
    let seconds = input[..input.len() - 1]
        .parse::<i64>()
        .ok()
        .and_then(|n| n.checked_mul(factor))
        .filter(|n| *n > 0)
        .ok_or_else(invalid)?;
    let duration = Duration::seconds(seconds);
    OffsetDateTime::now_utc()
        .checked_add(duration)
        .ok_or_else(invalid)?;
    Ok(duration)
}

pub fn parse_expiry(input: &str) -> Result<OffsetDateTime, String> {
    OffsetDateTime::parse(input, &Rfc3339)
        .map_err(|_| "use a timestamp with a UTC offset, such as 2030-01-02T15:04:05Z".into())
}

pub fn timestamp(date: OffsetDateTime) -> String {
    date.format(&Rfc3339).expect("RFC 3339 or relative expiry")
}

pub fn check_lifetime(
    expires_at: Option<OffsetDateTime>,
    minimum: Option<Duration>,
) -> Result<(), LifetimeError> {
    let Some(expiry) = expires_at else {
        return if minimum.is_some() {
            Err(LifetimeError::Unknown)
        } else {
            Ok(())
        };
    };
    let remaining = expiry - OffsetDateTime::now_utc();
    if !remaining.is_positive() {
        return Err(LifetimeError::Expired);
    }
    if minimum.is_some_and(|minimum| remaining < minimum) {
        return Err(LifetimeError::TooShort);
    }
    Ok(())
}

/// Resolve once per operation, retaining the earlier of the configured
/// cutoff and the provider's lease. A minimum requires positive evidence.
pub fn issue(def: &CredentialDef, minimum: Option<Duration>) -> Result<Secret, AppError> {
    ResolutionSession::default().issue(def, minimum)
}

/// A machine-readable check or migration must never pipe arbitrary provider
/// diagnostics into the caller or consume input intended for another step.
pub fn inspect(def: &CredentialDef, minimum: Option<Duration>) -> Result<Secret, AppError> {
    ResolutionSession::default().inspect(def, minimum)
}

/// A bounded group of lookups. Drop it before launching another process.
/// External providers are still invoked on each issuance.
#[derive(Default)]
pub struct ResolutionSession {
    vault: super::vault::Snapshot,
}

impl ResolutionSession {
    /// Diagnostics for privileged entries never release a password to the
    /// calling CLI or establish a reusable authentication grant.
    pub fn check(
        &self,
        def: &CredentialDef,
        minimum: Option<Duration>,
        interactive: bool,
    ) -> Result<Option<OffsetDateTime>, AppError> {
        if let crate::config::Provider::Vault { slot } = &def.provider {
            if def.privileged() {
                check_lifetime(def.policy.expires_at, minimum).map_err(AppError::Lifetime)?;
                self.vault.check_privileged(slot)?;
                check_lifetime(def.policy.expires_at, minimum).map_err(AppError::Lifetime)?;
                return Ok(def.policy.expires_at);
            }
        }
        self.obtain(def, minimum, interactive)
            .map(|value| value.expires_at())
    }

    pub fn issue(
        &self,
        def: &CredentialDef,
        minimum: Option<Duration>,
    ) -> Result<Secret, AppError> {
        self.obtain(def, minimum, true)
    }

    pub fn inspect(
        &self,
        def: &CredentialDef,
        minimum: Option<Duration>,
    ) -> Result<Secret, AppError> {
        self.obtain(def, minimum, false)
    }

    fn obtain(
        &self,
        def: &CredentialDef,
        minimum: Option<Duration>,
        interactive: bool,
    ) -> Result<Secret, AppError> {
        let expiration = def.policy.expires_at;
        check_lifetime(
            expiration,
            if def.policy.lease && expiration.is_none() {
                None
            } else {
                minimum
            },
        )
        .map_err(AppError::Lifetime)?;
        let authentication = def.privileged();
        let value = if let crate::config::Provider::Vault { slot } = &def.provider {
            if authentication {
                return Err(super::vault::VaultError::DomainMismatch.into());
            }
            self.vault.resolve(slot)?
        } else if authentication {
            provider_with_io(def, interactive, 255)
                .resolve_confidential(false)
                .map_err(|e| match e {
                    ConfidentialError::Lifetime(reason) => AppError::Lifetime(reason),
                    ConfidentialError::Keychain(failure) => AppError::Keychain(failure),
                    ConfidentialError::Vault(reason) => AppError::Vault(reason),
                    ConfidentialError::Missing => {
                        AppError::MissingCredential(format!("credential '{}' is missing", def.name))
                    }
                    _ => AppError::Credential(format!(
                        "could not read the authentication credential '{}'",
                        def.name
                    )),
                })?
        } else {
            provider_with_io(def, interactive, 255).resolve()?
        }
        .with_cutoff(expiration);
        validate_uses(def, &value)?;
        check_lifetime(value.expires_at(), minimum).map_err(AppError::Lifetime)?;
        Ok(value)
    }
}

/// Shared items may serve multiple consumers, each with its own input limits.
pub(crate) fn validate_uses(def: &CredentialDef, value: &Secret) -> Result<(), AppError> {
    if def.usages.iter().any(|usage| usage.authentication()) {
        value.validate_authentication(255).map_err(|_| {
            AppError::Credential(format!(
                "credential '{}' is invalid for authentication",
                def.name
            ))
        })?;
    }
    if def.usages == [CredentialUsage::Fill] {
        value.validate_fill(FILL_VALUE_LIMIT).map_err(|_| {
            AppError::Credential(format!(
                "credential '{}' is invalid for single-line filling",
                def.name
            ))
        })?;
    }
    Ok(())
}

pub(super) fn decode_lease(bytes: &[u8]) -> Result<Secret, LifetimeError> {
    #[derive(Deserialize)]
    struct Lease {
        value: String,
        expires_at: String,
    }
    let lease: Lease = serde_json::from_slice(bytes).map_err(|_| LifetimeError::InvalidLease)?;
    let captured = CapturedSecret::new(lease.value.into_bytes());
    let expires_at = parse_expiry(&lease.expires_at).map_err(|_| LifetimeError::InvalidLease)?;
    check_lifetime(Some(expires_at), None)?;
    captured
        .into_secret()
        .map(|secret| secret.with_cutoff(Some(expires_at)))
        .map_err(|_| LifetimeError::InvalidLease)
}
