//! The method is chosen from readiness, before any challenge. A result
//! from a challenge is final and never feeds the selector again.
use super::VaultError;
use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum HelloStatus {
    Available,
    UnsupportedBuild,
    MissingInterface,
    NoDevice,
    NotEnrolled,
    DisabledByPolicy,
    Busy,
    Unavailable,
    TimedOut,
    NoDesktop,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum VerificationMethod {
    WindowsHello,
    WindowsSignIn,
}

impl HelloStatus {
    pub(super) fn select(self) -> Result<VerificationMethod, VaultError> {
        match self {
            Self::Available => Ok(VerificationMethod::WindowsHello),
            Self::UnsupportedBuild
            | Self::MissingInterface
            | Self::NoDevice
            | Self::NotEnrolled
            | Self::DisabledByPolicy => Ok(VerificationMethod::WindowsSignIn),
            Self::NoDesktop => Err(VaultError::DesktopUnavailable),
            Self::Busy => Err(VaultError::HelloBusy),
            Self::Unavailable => Err(VaultError::HelloUnavailable),
            Self::TimedOut => Err(VaultError::IdentityTimeout),
        }
    }

    #[cfg(windows)]
    pub fn description(self) -> &'static str {
        match self {
            Self::Available => "Windows Hello is available.",
            Self::UnsupportedBuild => {
                "This Windows build does not support desktop Windows Hello verification."
            }
            Self::MissingInterface => {
                "This Windows installation lacks the desktop Windows Hello interface."
            }
            Self::NoDevice => "Windows Hello found no verification device.",
            Self::NotEnrolled => "Windows Hello is not configured for this account.",
            Self::NoDesktop => "No active, unlocked Windows desktop is accessible.",
            Self::DisabledByPolicy => "Windows policy has disabled the Windows Hello device.",
            Self::Busy => "Windows Hello is busy.",
            Self::Unavailable => "The Windows Hello availability check failed.",
            Self::TimedOut => "The Windows Hello availability check timed out.",
        }
    }
}

pub(super) fn readiness(
    local_storage: bool,
    hello: HelloStatus,
    check_account: impl FnOnce() -> bool,
) -> Result<VerificationMethod, VaultError> {
    if !local_storage {
        return Err(VaultError::LocalStorageUnavailable);
    }
    let method = hello.select()?;
    if method == VerificationMethod::WindowsSignIn && !check_account() {
        return Err(VaultError::AccountUnavailable);
    }
    Ok(method)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_is_offered_only_when_hello_is_unavailable_before_a_challenge() {
        use HelloStatus::*;
        let never = || panic!("unexpected Windows account request");
        assert_eq!(
            readiness(true, Available, never),
            Ok(VerificationMethod::WindowsHello)
        );
        for condition in [
            UnsupportedBuild,
            MissingInterface,
            NoDevice,
            NotEnrolled,
            DisabledByPolicy,
        ] {
            assert_eq!(
                readiness(true, condition, || true),
                Ok(VerificationMethod::WindowsSignIn)
            );
            assert_eq!(
                readiness(true, condition, || false),
                Err(VaultError::AccountUnavailable)
            );
        }
        for (state, error) in [
            (Busy, VaultError::HelloBusy),
            (TimedOut, VaultError::IdentityTimeout),
            (Unavailable, VaultError::HelloUnavailable),
            (NoDesktop, VaultError::DesktopUnavailable),
        ] {
            assert_eq!(readiness(true, state, never), Err(error));
        }
        assert_eq!(
            readiness(false, NotEnrolled, never),
            Err(VaultError::LocalStorageUnavailable)
        );
    }
}
