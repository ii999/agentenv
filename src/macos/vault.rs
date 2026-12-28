//! Privileged material lives in non-synchronizing Internet password items
//! in the selected file keychain. The generic-password protocol (including
//! older installed helpers) cannot address this item class.
use std::os::unix::net::UnixStream;
use std::time::Duration;

use block2::RcBlock;
use core_foundation::base::TCFType;
use data_encoding::HEXLOWER;
use objc2::runtime::Bool;
use objc2_foundation::{NSError, NSString};
use objc2_local_authentication::{LABiometryType, LAContext, LAError, LAPolicy};
use security_framework::base::Error;
use security_framework::os::macos::{
    keychain::SecKeychain,
    keychain_item::SecKeychainItem,
    passwords::{SecAuthenticationType, SecProtocolType},
};

use super::native::{self, ERR_NO_ENTRY};
use super::protocol::{self, Reply, ReplyFrame, Request, RequestFrame};
use crate::credential::vault::privilege::{
    reason, Command, Engine, Item, Moment, Platform, Purpose, Response, Transport,
};
use crate::credential::vault::VaultError;
use crate::credential::{CapturedSecret, KeychainOperation, Secret};
use crate::error::AppError;

const SERVER: &str = "vault.agentenv.invalid";
// SecKeychain normalizes the path on SSH items. Keep it empty for
// creation and lookup. The random account and server identify the item.

fn failure(code: isize) -> VaultError {
    match LAError(code) {
        LAError::UserCancel | LAError::SystemCancel | LAError::AppCancel => VaultError::Cancelled,
        LAError::BiometryLockout => VaultError::TouchIdLocked,
        LAError::BiometryNotAvailable
        | LAError::BiometryNotEnrolled
        | LAError::BiometryDisconnected
        | LAError::BiometryNotPaired => VaultError::TouchIdUnavailable,
        LAError::NotInteractive | LAError::PasscodeNotSet => VaultError::IdentityUnavailable,
        _ => VaultError::IdentityFailed,
    }
}

fn authenticate(purpose: Purpose) -> Result<(), AppError> {
    #[cfg(all(feature = "test-support", debug_assertions))]
    if std::env::var_os("AGENTENV_TEST_KEYCHAIN_NO_UI").is_some() {
        if std::env::var_os("AGENTENV_TEST_NATIVE_KEYCHAIN").is_some()
            && std::env::var("AGENTENV_TEST_VAULT_AUTH").as_deref() == Ok("allow")
        {
            return Ok(());
        }
        return Err(VaultError::IdentityUnavailable.into());
    }
    let biometric = purpose == Purpose::Sudo;
    let policy = if biometric {
        LAPolicy::DeviceOwnerAuthenticationWithBiometrics
    } else {
        LAPolicy::DeviceOwnerAuthentication
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let callback = RcBlock::new(move |ok: Bool, error: *mut NSError| {
        let result = if ok.as_bool() {
            Ok(())
        } else {
            // SAFETY: LocalAuthentication supplies a nullable NSError that
            // remains live for the duration of this callback.
            Err(unsafe { error.as_ref() }.map_or(VaultError::IdentityFailed, |e| failure(e.code())))
        };
        let _ = tx.send(result);
    });
    let prompt = NSString::from_str(reason(purpose));
    // SAFETY: Each request owns one context. The callback captures only a
    // Send channel endpoint and uses NSError only on the callback queue.
    // Keep the context and block alive through completion or invalidation.
    let context = unsafe { LAContext::new() };
    unsafe {
        context.setTouchIDAuthenticationAllowableReuseDuration(0.0);
        context
            .canEvaluatePolicy_error(policy)
            .map_err(|e| failure(e.code()))?;
        if biometric {
            if context.biometryType() != LABiometryType::TouchID {
                return Err(VaultError::TouchIdUnavailable.into());
            }
            context.setLocalizedFallbackTitle(Some(&NSString::from_str("")));
        }
        context.evaluatePolicy_localizedReason_reply(policy, &prompt, &callback);
    }
    let result = rx.recv_timeout(Duration::from_secs(285));
    // SAFETY: This operation owns the context and makes no later evaluations.
    unsafe { context.invalidate() };
    result.map_err(|_| VaultError::IdentityFailed)??;
    Ok(())
}

fn moment() -> Result<Moment, AppError> {
    let mut raw = [0u8; 64];
    let mut length = raw.len();
    let mut time = std::mem::MaybeUninit::uninit();
    // SAFETY: sysctl receives the exact writable buffer and size. Both
    // calls are read-only and the timespec is used only on success.
    let time = unsafe {
        if libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            raw.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        ) != 0
            || libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, time.as_mut_ptr()) != 0
        {
            return Err(VaultError::Clock.into());
        }
        time.assume_init()
    };
    let text = std::str::from_utf8(raw.get(..length).ok_or(VaultError::Clock)?)
        .map_err(|_| VaultError::Clock)?;
    let hex = text
        .trim_end_matches('\0')
        .replace('-', "")
        .to_ascii_lowercase();
    let boot = HEXLOWER
        .decode(hex.as_bytes())
        .map_err(|_| VaultError::Clock)?
        .try_into()
        .map_err(|_| VaultError::Clock)?;
    let nanos = u64::try_from(time.tv_sec)
        .ok()
        .and_then(|s| s.checked_mul(1_000_000_000))
        .and_then(|s| s.checked_add(u64::try_from(time.tv_nsec).ok()?))
        .ok_or(VaultError::Clock)?;
    // SAFETY: geteuid takes no arguments.
    Ok(Moment {
        boot,
        user: unsafe { libc::geteuid() },
        nanos,
    })
}

fn account(id: [u8; 16], item: Item) -> String {
    let prefix = match item {
        Item::Key => "privileged",
        Item::Grant => "grant",
    };
    format!("{prefix}-{}", HEXLOWER.encode(&id))
}

fn find(
    keychain: &SecKeychain,
    account: &str,
) -> Result<Option<(CapturedSecret, SecKeychainItem)>, Error> {
    match keychain.find_internet_password(
        SERVER,
        None,
        account,
        "",
        Some(22),
        SecProtocolType::SSH,
        SecAuthenticationType::Default,
    ) {
        Ok((bytes, item)) => Ok(Some((CapturedSecret::new(bytes.to_owned()), item))),
        Err(error) if error.code() == ERR_NO_ENTRY => Ok(None),
        Err(error) => Err(error),
    }
}

struct Native(SecKeychain);

impl Platform for Native {
    fn authenticate(&mut self, purpose: Purpose) -> Result<(), AppError> {
        authenticate(purpose)
    }

    fn moment(&self) -> Result<Moment, AppError> {
        moment()
    }

    fn read(&mut self, id: [u8; 16], item: Item) -> Result<Option<Secret>, AppError> {
        let account = account(id, item);
        let found = native::with_unlock(&mut self.0, KeychainOperation::Read, |keychain| {
            find(keychain, &account)
        })
        .map_err(AppError::Keychain)?;
        found
            .map(|(data, _)| data.into_secret().map_err(|_| item.invalid().into()))
            .transpose()
    }

    fn save(&mut self, id: [u8; 16], item: Item, value: &Secret) -> Result<(), AppError> {
        let account = account(id, item);
        native::with_unlock(&mut self.0, KeychainOperation::Store, |keychain| {
            let bytes = value.as_str().as_bytes();
            if item == Item::Grant {
                if let Some((_, mut entry)) = find(keychain, &account)? {
                    return entry.set_password(bytes);
                }
            }
            keychain.add_internet_password(
                SERVER,
                None,
                &account,
                "",
                Some(22),
                SecProtocolType::SSH,
                SecAuthenticationType::Default,
                bytes,
            )
        })
        .map_err(AppError::Keychain)
    }

    fn remove(&mut self, id: [u8; 16], item: Item) -> Result<(), AppError> {
        let account = account(id, item);
        native::with_unlock(&mut self.0, KeychainOperation::Delete, |keychain| {
            let Some((_, entry)) = find(keychain, &account)? else {
                return Ok(());
            };
            // SAFETY: the retained item owns a valid reference until this call returns.
            let code = unsafe {
                security_framework_sys::keychain_item::SecKeychainItemDelete(
                    entry.as_concrete_TypeRef(),
                )
            };
            if code == 0 || code == ERR_NO_ENTRY {
                Ok(())
            } else {
                Err(Error::from_code(code))
            }
        })
        .map_err(AppError::Keychain)
    }
}

fn response(result: Result<Response, AppError>) -> ReplyFrame {
    let metadata = match result {
        Ok(Response::Value(value)) => {
            return ReplyFrame {
                metadata: Reply::Read,
                secret: Some(value),
            }
        }
        Ok(Response::Done) => Reply::VaultDone,
        Ok(Response::Compared(same)) => Reply::VaultCompared { same },
        Ok(Response::Remaining(seconds)) => Reply::VaultRemaining { seconds },
        Err(AppError::Keychain(error)) => Reply::Failed { error },
        Err(AppError::Vault(error)) => Reply::VaultFailed { error },
        Err(_) => Reply::VaultFailed {
            error: VaultError::Denied,
        },
    };
    ReplyFrame {
        metadata,
        secret: None,
    }
}

pub(super) fn serve(mut channel: UnixStream, first: RequestFrame) -> std::io::Result<()> {
    let keychain = match native::open_keychain() {
        Ok(keychain) => keychain,
        Err(error) => {
            return protocol::write_reply(&mut channel, &response(Err(AppError::Keychain(error))))
        }
    };
    let mut engine = Engine::new(Native(keychain));
    let mut frame = first;
    loop {
        let Request::Vault { request } = frame.metadata else {
            return Ok(());
        };
        let persistent = matches!(
            request,
            Command::Begin { .. }
                | Command::Open { .. }
                | Command::Seal { .. }
                | Command::Check { .. }
                | Command::Compare { .. }
                | Command::Rekey { .. }
        );
        let result = engine.call(request, frame.secret.as_ref());
        let finished = result.is_err() || !persistent;
        protocol::write_reply(&mut channel, &response(result))?;
        if finished {
            return Ok(());
        }
        frame = match protocol::read_request(&mut channel) {
            Ok(frame) => frame,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        };
    }
}
