//! Desktop verification is independent of the console. Only successful
//! password delivery can start a reusable grant for the current logon.
mod account;
mod desktop;
mod store;
#[cfg(test)]
mod tests;

use std::mem::size_of;
use std::time::{Duration, Instant};

use serde::Serialize;
use windows::core::{factory, HSTRING};
use windows::Security::Credentials::UI::{
    UserConsentVerificationResult as Verification, UserConsentVerifier,
    UserConsentVerifierAvailability as Availability,
};
use windows::Win32::Foundation::{CloseHandle, E_NOINTERFACE, HANDLE, REGDB_E_CLASSNOTREG};
use windows::Win32::Security::{
    GetTokenInformation, TokenStatistics, TOKEN_QUERY, TOKEN_STATISTICS,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, OpenProcessToken};
use windows::Win32::System::WinRT::{
    IUserConsentVerifierInterop, RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED,
};
use windows::Win32::System::WindowsProgramming::QueryInterruptTime;
use windows_future::{AsyncStatus, IAsyncOperation};
use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;

use super::engine::{Item, Moment, Platform};
use super::windows_policy::{readiness, HelloStatus, VerificationMethod};
use super::{Id, Purpose, VaultError};
use crate::credential::Secret;
use crate::error::AppError;

pub(crate) use store::{enroll_ordinary, native_store, ordinary_persistence};

pub(super) struct Native;
struct Token(HANDLE);

impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: this is the one owned handle returned by OpenProcessToken.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn process_token() -> windows::core::Result<Token> {
    let mut token = HANDLE::default();
    // SAFETY: the process pseudo-handle stays valid. The output token is
    // query-only, owned and closed by Token.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
    }
    Ok(Token(token))
}

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances a successful initialization on this worker thread.
        unsafe { RoUninitialize() };
    }
}

fn worker<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, VaultError> + Send + 'static,
) -> Result<T, VaultError> {
    std::thread::Builder::new()
        .name("agentenv-vault-verification".into())
        .spawn(move || {
            // SAFETY: this fresh thread owns the apartment until all of its
            // verification operations and UI objects have been released.
            unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
                .map_err(|_| VaultError::IdentityUnavailable)?;
            let _apartment = Apartment;
            task()
        })
        .map_err(|_| VaultError::IdentityUnavailable)?
        .join()
        .map_err(|_| VaultError::IdentityFailed)?
}

fn windows_build() -> Result<u32, VaultError> {
    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: RtlGetVersion writes an OSVERSIONINFOW with the specified size.
    if unsafe { RtlGetVersion(&mut version) } < 0 || version.dwMajorVersion < 10 {
        return Err(VaultError::IdentityUnavailable);
    }
    Ok(version.dwBuildNumber)
}

fn availability(build: u32) -> HelloStatus {
    if build < 22000 {
        return HelloStatus::UnsupportedBuild;
    }
    if let Err(error) = factory::<UserConsentVerifier, IUserConsentVerifierInterop>() {
        return match error.code() {
            E_NOINTERFACE | REGDB_E_CLASSNOTREG => HelloStatus::MissingInterface,
            _ => HelloStatus::Unavailable,
        };
    }
    let Ok(operation) = UserConsentVerifier::CheckAvailabilityAsync() else {
        return HelloStatus::Unavailable;
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match operation.Status() {
            Ok(AsyncStatus::Completed) => break,
            Ok(AsyncStatus::Started) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(15))
            }
            Ok(AsyncStatus::Started) => {
                let _ = operation.Cancel();
                return HelloStatus::TimedOut;
            }
            _ => return HelloStatus::Unavailable,
        }
    }
    match operation.GetResults() {
        Ok(Availability::Available) => HelloStatus::Available,
        Ok(Availability::DeviceNotPresent) => HelloStatus::NoDevice,
        Ok(Availability::NotConfiguredForUser) => HelloStatus::NotEnrolled,
        Ok(Availability::DisabledByPolicy) => HelloStatus::DisabledByPolicy,
        Ok(Availability::DeviceBusy) => HelloStatus::Busy,
        _ => HelloStatus::Unavailable,
    }
}

#[derive(Serialize)]
pub struct WindowsReadiness {
    pub windows_build: u32,
    pub interactive_desktop: bool,
    pub local_key_storage: bool,
    pub hello: HelloStatus,
    pub method: Option<VerificationMethod>,
    pub verified: bool,
    pub reason: Option<VaultError>,
}

impl WindowsReadiness {
    fn inspect() -> Result<Self, VaultError> {
        let windows_build = windows_build()?;
        let interactive_desktop = desktop::interactive();
        let local_key_storage = store::supports_local_keys();
        let hello = if interactive_desktop {
            availability(windows_build)
        } else {
            HelloStatus::NoDesktop
        };
        let selected = readiness(local_key_storage, hello, account::available);
        Ok(Self {
            windows_build,
            interactive_desktop,
            local_key_storage,
            hello,
            method: selected.ok(),
            reason: selected.err(),
            verified: false,
        })
    }

    fn confirm(&self, reason: &str) -> Result<(), VaultError> {
        let Some(method) = self.method else {
            return Err(self.reason.unwrap_or(VaultError::IdentityUnavailable));
        };
        let sign_in = method == VerificationMethod::WindowsSignIn;
        let text = prompt_text(reason, self.hello, method);
        let window = desktop::Owner::show(&text, sign_in)?;
        window.wait_until_active(sign_in)?;
        match method {
            VerificationMethod::WindowsHello => verify_hello(&window, reason)?,
            VerificationMethod::WindowsSignIn => account::verify(window.hwnd(), reason)?,
        }
        window.check()
    }
}

/// Probe system capabilities without opening a vault or starting a grant.
/// The optional challenge exercises the same UI used for real operations.
pub fn windows_preflight(verify: bool) -> Result<WindowsReadiness, VaultError> {
    worker(move || {
        let mut state = WindowsReadiness::inspect()?;
        if verify && state.reason.is_none() {
            match state.confirm(
                "Test agentenv vault identity verification. No credentials will be released.",
            ) {
                Ok(()) => state.verified = true,
                Err(reason) => state.reason = Some(reason),
            }
        }
        Ok(state)
    })
}

fn prompt_text(reason: &str, hello: HelloStatus, method: VerificationMethod) -> String {
    match method {
        VerificationMethod::WindowsSignIn => format!(
            "{reason}\r\n\r\n{} Confirm with the current Windows account.",
            hello.description()
        ),
        VerificationMethod::WindowsHello => {
            format!("{reason}\r\n\r\nConfirm in Windows Hello to continue.")
        }
    }
}

fn verify_hello(owner: &desktop::Owner, reason: &str) -> Result<(), VaultError> {
    let verifier = factory::<UserConsentVerifier, IUserConsentVerifierInterop>()
        .map_err(|_| VaultError::HelloUnavailable)?;
    // SAFETY: this thread owns the active top-level dialog until the WinRT
    // operation completes or is cancelled. The result type matches the API.
    let pending: IAsyncOperation<Verification> =
        unsafe { verifier.RequestVerificationForWindowAsync(owner.hwnd(), &HSTRING::from(reason)) }
            .map_err(|_| VaultError::HelloUnavailable)?;
    loop {
        match pending.Status() {
            Ok(AsyncStatus::Started) => {
                if let Err(error) = owner.pump() {
                    let _ = pending.Cancel();
                    return Err(error);
                }
            }
            Ok(AsyncStatus::Completed) => break,
            Ok(AsyncStatus::Canceled) => return Err(VaultError::Cancelled),
            _ => return Err(VaultError::IdentityFailed),
        }
    }
    match pending
        .GetResults()
        .map_err(|_| VaultError::IdentityFailed)?
    {
        Verification::Verified => Ok(()),
        Verification::Canceled => Err(VaultError::Cancelled),
        Verification::DeviceBusy => Err(VaultError::HelloBusy),
        Verification::DisabledByPolicy => Err(VaultError::IdentityPolicy),
        Verification::DeviceNotPresent | Verification::NotConfiguredForUser => {
            Err(VaultError::HelloUnavailable)
        }
        _ => Err(VaultError::IdentityFailed),
    }
}

impl Platform for Native {
    fn authenticate(&mut self, purpose: Purpose) -> Result<(), AppError> {
        #[cfg(test)]
        if let Some(outcome) = tests::consent(purpose) {
            return outcome;
        }
        worker(move || WindowsReadiness::inspect()?.confirm(super::reason(purpose)))?;
        Ok(())
    }

    fn moment(&self) -> Result<Moment, AppError> {
        let mut session = 0;
        let token = process_token().map_err(|_| VaultError::Clock)?;
        let mut stats = TOKEN_STATISTICS::default();
        let mut length = 0u32;
        // SAFETY: both outputs have their specified sizes and the token
        // is open for query. QueryInterruptTime includes time asleep.
        let ticks = unsafe {
            ProcessIdToSessionId(GetCurrentProcessId(), &mut session)
                .map_err(|_| VaultError::Clock)?;
            GetTokenInformation(
                token.0,
                TokenStatistics,
                Some(std::ptr::from_mut(&mut stats).cast()),
                size_of::<TOKEN_STATISTICS>() as u32,
                &mut length,
            )
            .map_err(|_| VaultError::Clock)?;
            QueryInterruptTime()
        };
        let login = (u64::from(stats.AuthenticationId.HighPart as u32) << 32)
            | u64::from(stats.AuthenticationId.LowPart);
        Ok(Moment {
            boot: u128::from(login).to_le_bytes(),
            user: session,
            nanos: ticks.checked_mul(100).ok_or(VaultError::Clock)?,
        })
    }

    fn read(&mut self, id: Id, item: Item) -> Result<Option<Secret>, AppError> {
        store::read(id, item)
    }

    fn save(&mut self, id: Id, item: Item, data: &Secret) -> Result<(), AppError> {
        store::save(id, item, data)
    }

    fn remove(&mut self, id: Id, item: Item) -> Result<(), AppError> {
        store::remove(id, item)
    }
}
