//! The method is chosen from readiness, before any challenge. A result
//! from a challenge is final and never feeds the selector again.
use super::VaultError;
use serde::Serialize;
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::time::Instant;

/// CredUI is a synchronous system dialog. The caller owns the vault lock
/// and the only receiver. The worker gets no vault data and cannot grant
/// access or keep the lock alive if a provider outlasts the deadline.
pub(super) fn run_until<T: Send + 'static>(
    deadline: Instant,
    verify: impl FnOnce() -> Result<T, VaultError> + Send + 'static,
) -> Result<T, VaultError> {
    let (send, receive) = sync_channel(1);
    std::thread::Builder::new()
        .name("agentenv-vault-verification".into())
        .spawn(move || {
            // The caller may already have timed out and dropped the channel.
            let _ = send.send(verify());
        })
        .map_err(|_| VaultError::IdentityUnavailable)?;
    match receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(result) if Instant::now() < deadline => result,
        Err(RecvTimeoutError::Disconnected) => Err(VaultError::IdentityFailed),
        _ => Err(VaultError::IdentityTimeout),
    }
}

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
    fn an_unanswered_system_prompt_cannot_authorize_after_timeout() {
        use std::time::Duration;
        let (resume, waiting) = sync_channel(1);
        let (finished, completion) = sync_channel(1);
        let limit = Duration::from_secs(5);
        let result = run_until(Instant::now() + Duration::from_millis(100), move || {
            waiting.recv_timeout(limit).unwrap();
            finished.send(()).unwrap();
            Ok(())
        });
        assert_eq!(result, Err(VaultError::IdentityTimeout));
        resume.send(()).unwrap();
        completion.recv_timeout(limit).unwrap();
        // Each request must get its own response, even after a late success.
        assert_eq!(
            run_until(Instant::now() + limit, || Err::<(), _>(
                VaultError::Cancelled
            )),
            Err(VaultError::Cancelled)
        );
    }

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
