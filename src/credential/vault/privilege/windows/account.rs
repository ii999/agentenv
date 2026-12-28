//! Verify a fresh Windows sign-in without asking the application for a
//! plaintext password. A successful prompt by itself proves no identity.
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;

use windows::core::{w, HSTRING, PCWSTR, PSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, HANDLE, LUID};
use windows::Win32::Security::Authentication::Identity::{
    LsaConnectUntrusted, LsaDeregisterLogonProcess, LsaFreeReturnBuffer, LsaLogonUser, LSA_STRING,
    SECURITY_LOGON_TYPE,
};
use windows::Win32::Security::Credentials::{
    CredUIPromptForWindowsCredentialsW, CREDUIWIN_ENUMERATE_CURRENT_USER, CREDUIWIN_SECURE_PROMPT,
    CREDUI_INFOW,
};
use windows::Win32::Security::{
    AllocateLocallyUniqueId, EqualSid, GetTokenInformation, TokenUser, QUOTA_LIMITS,
    SECURITY_MAX_SID_SIZE, TOKEN_SOURCE, TOKEN_USER,
};
use windows::Win32::System::Com::CoTaskMemFree;
use zeroize::Zeroize;

use super::{desktop, process_token, VaultError};

struct Authority(HANDLE);

impl Authority {
    fn connect() -> Result<Self, VaultError> {
        let mut handle = HANDLE::default();
        // SAFETY: the untrusted connection returns one owned LSA handle.
        unsafe { LsaConnectUntrusted(&mut handle) }
            .ok()
            .map_err(|_| VaultError::AccountUnavailable)?;
        Ok(Self(handle))
    }
}

impl Drop for Authority {
    fn drop(&mut self) {
        // SAFETY: this is the single release of the connection above.
        unsafe {
            let _ = LsaDeregisterLogonProcess(self.0);
        }
    }
}

/// Keep the system-provided serialization opaque and live only through
/// the authentication call. Do not expose it to the resolver transport.
#[derive(Default)]
struct Serialization {
    package: u32,
    data: *mut c_void,
    size: u32,
}

impl Drop for Serialization {
    fn drop(&mut self) {
        if !self.data.is_null() {
            // SAFETY: CredUI transfers a CoTaskMem allocation of exactly
            // size bytes. No other code retains this buffer or a slice of it.
            unsafe {
                std::slice::from_raw_parts_mut(self.data.cast::<u8>(), self.size as usize)
                    .zeroize();
                CoTaskMemFree(Some(self.data));
            }
        }
    }
}

#[repr(C)]
struct User {
    token: TOKEN_USER,
    sid_space: [u8; SECURITY_MAX_SID_SIZE as usize],
}

impl User {
    fn read(token: HANDLE) -> Result<Box<Self>, VaultError> {
        // TokenUser contains a pointer into the same allocation. Keep the
        // allocation stable until after comparing the two SIDs.
        let mut user = Box::new(Self {
            token: TOKEN_USER::default(),
            sid_space: [0; SECURITY_MAX_SID_SIZE as usize],
        });
        let mut length = 0;
        // SAFETY: the aligned allocation includes space for the largest
        // Windows SID and the supplied handle is open for TOKEN_QUERY.
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(std::ptr::from_mut(&mut *user).cast()),
                size_of::<Self>() as u32,
                &mut length,
            )
        }
        .map_err(|_| VaultError::AccountUnavailable)?;
        Ok(user)
    }

    fn require_same(&self, other: &Self) -> Result<(), VaultError> {
        // SAFETY: both SIDs belong to the still-live token information buffers.
        unsafe { EqualSid(self.token.User.Sid, other.token.User.Sid) }
            .map_err(|_| VaultError::AccountMismatch)
    }
}

fn current_user() -> Result<Box<User>, VaultError> {
    let token = process_token().map_err(|_| VaultError::AccountUnavailable)?;
    User::read(token.0)
}

pub(super) fn available() -> bool {
    Authority::connect().is_ok() && current_user().is_ok()
}

pub(super) fn verify(owner: &desktop::Owner, reason: &str) -> Result<(), VaultError> {
    let expected = current_user()?;
    let authority = Authority::connect()?;
    let message = HSTRING::from(reason);
    let info = CREDUI_INFOW {
        cbSize: size_of::<CREDUI_INFOW>() as u32,
        hwndParent: owner.hwnd(),
        pszCaptionText: w!("Verify with Windows sign-in for agentenv"),
        pszMessageText: PCWSTR(message.as_ptr()),
        ..Default::default()
    };
    let mut request = Serialization::default();
    // SAFETY: the application window and strings remain valid for the
    // modal call. No save control, generic credentials or input buffer.
    let outcome = unsafe {
        CredUIPromptForWindowsCredentialsW(
            Some(&info),
            0,
            &mut request.package,
            None,
            0,
            &mut request.data,
            &mut request.size,
            None,
            CREDUIWIN_SECURE_PROMPT | CREDUIWIN_ENUMERATE_CURRENT_USER,
        )
    };
    if outcome == ERROR_CANCELLED.0 {
        return Err(VaultError::Cancelled);
    }
    if outcome != 0 || request.data.is_null() || request.size == 0 {
        return Err(VaultError::AccountUnavailable);
    }
    // A late response may only be discarded and wiped.
    owner.check()?;
    let user = authenticate(&authority, request)?;
    expected.require_same(&user)
}

fn authenticate(authority: &Authority, request: Serialization) -> Result<Box<User>, VaultError> {
    let mut label = *b"agentenv\0";
    let origin = LSA_STRING {
        Length: (label.len() - 1) as u16,
        MaximumLength: label.len() as u16,
        Buffer: PSTR(label.as_mut_ptr()),
    };
    let mut source = TOKEN_SOURCE {
        SourceName: (*b"agentenv").map(|c| c as i8),
        ..Default::default()
    };
    // SAFETY: SourceIdentifier is an initialized, writable LUID.
    unsafe { AllocateLocallyUniqueId(&mut source.SourceIdentifier) }
        .map_err(|_| VaultError::AccountUnavailable)?;
    let mut profile = null_mut();
    let mut profile_size = 0;
    let mut token = HANDLE::default();
    let mut logon = LUID::default();
    let mut quotas = QUOTA_LIMITS::default();
    let mut substatus = 0;
    // SAFETY: pass the matched package and serialization directly to the
    // system once, with no local groups and no impersonation or elevation.
    // All input buffers live through this call and each output has its ABI type.
    let status = unsafe {
        LsaLogonUser(
            authority.0,
            &origin,
            SECURITY_LOGON_TYPE::Interactive,
            request.package,
            request.data,
            request.size,
            None,
            &source,
            &mut profile,
            &mut profile_size,
            &mut logon,
            &mut token,
            &mut quotas,
            &mut substatus,
        )
    };
    drop(request);
    if !profile.is_null() {
        // SAFETY: this buffer was returned by the authentication package.
        unsafe {
            let _ = LsaFreeReturnBuffer(profile);
        }
    }
    if token.is_invalid() {
        return Err(VaultError::IdentityFailed);
    }
    let user = if status.is_ok() {
        User::read(token)
    } else {
        Err(VaultError::IdentityFailed)
    };
    // SAFETY: only the SID is needed. Discard this owned token immediately.
    unsafe { CloseHandle(token) }.map_err(|_| VaultError::AccountUnavailable)?;
    user
}

#[cfg(test)]
mod hosted;

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Security::{CreateWellKnownSid, WinNullSid, PSID};

    #[test]
    fn sign_in_must_match_the_process_user() {
        let owner = current_user().unwrap();
        let mut candidate = current_user().unwrap();
        owner.require_same(&candidate).unwrap();
        let mut size = SECURITY_MAX_SID_SIZE;
        let other = PSID(candidate.sid_space.as_mut_ptr().cast());
        // SAFETY: the dedicated SID buffer is aligned after TOKEN_USER
        // and has the documented maximum length.
        unsafe { CreateWellKnownSid(WinNullSid, None, Some(other), &mut size) }.unwrap();
        candidate.token.User.Sid = other;
        assert_eq!(
            owner.require_same(&candidate),
            Err(VaultError::AccountMismatch)
        );
    }
}
