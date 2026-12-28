//! Windows vault items keep their existing Credential Manager target names.
//! Only the ordinary key uses the keyring crate's UTF-16 password encoding.
use std::collections::HashMap;

use data_encoding::HEXLOWER;
use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::ERROR_NOT_FOUND;
use windows::Win32::Security::Credentials::{
    CredDeleteW, CredFree, CredGetSessionTypes, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST,
    CRED_PERSIST_LOCAL_MACHINE, CRED_PERSIST_SESSION, CRED_TYPE_GENERIC, CRED_TYPE_MAXIMUM,
};
use zeroize::{Zeroize, Zeroizing};

use super::{Id, Item, VaultError};
use crate::credential::{vault::SERVICE, CapturedSecret, Secret};
use crate::error::AppError;

pub(crate) fn native_store() -> bool {
    #[cfg(all(feature = "test-support", debug_assertions))]
    {
        crate::credential::test_store::TestStore::from_environment().is_none()
    }
    #[cfg(not(all(feature = "test-support", debug_assertions)))]
    {
        true
    }
}

pub(super) fn supports_local_keys() -> bool {
    let mut levels = [0; CRED_TYPE_MAXIMUM.0 as usize];
    // SAFETY: the slice has room for every credential type. No item is read.
    unsafe { CredGetSessionTypes(&mut levels) }.is_ok()
        && levels[CRED_TYPE_GENERIC.0 as usize] >= CRED_PERSIST_LOCAL_MACHINE.0
}

fn ordinary_entry(id: &Id) -> Result<keyring_core::Entry, VaultError> {
    // Initialize the same store used by KeychainProvider before selecting
    // the per-entry persistence modifier. Direct credentials keep their defaults.
    keyring::Entry::store_status()
        .as_ref()
        .map_err(|_| VaultError::LocalStorageUnavailable)?;
    keyring_core::Entry::new_with_modifiers(
        SERVICE,
        &HEXLOWER.encode(id),
        &HashMap::from([("persistence", "Local")]),
    )
    .map_err(|_| VaultError::LocalStorageUnavailable)
}

pub(crate) fn ordinary_persistence(id: &Id) -> Result<&'static str, AppError> {
    if !native_store() {
        return Ok("test-store");
    }
    let attributes = ordinary_entry(id)?
        .get_attributes()
        .map_err(|_| VaultError::Storage)?;
    match attributes.get("persistence").map(String::as_str) {
        Some("Local") => Ok("local-machine"),
        Some("Enterprise") => Ok("enterprise"),
        Some("Session") => Ok("session"),
        _ => Err(VaultError::LocalStorageUnavailable.into()),
    }
}

pub(crate) fn enroll_ordinary(id: &Id, value: &Secret) -> Result<(), AppError> {
    let entry = ordinary_entry(id)?;
    // The vault writer lock serializes generation enrollment. Never reuse
    // an occupied account or silently shorten its persistence in place.
    match entry.get_attributes() {
        Err(keyring::Error::NoEntry) => {}
        Ok(_) => {
            return Err(AppError::Credential(
                "the new vault key account is occupied. Retry to choose a fresh generation".into(),
            ))
        }
        Err(_) => return Err(VaultError::Storage.into()),
    }
    entry
        .set_password(value.as_str())
        .map_err(|_| VaultError::LocalStorageUnavailable)?;
    if ordinary_persistence(id)? != "local-machine" {
        return Err(VaultError::LocalStorageUnavailable.into());
    }
    Ok(())
}

fn target(id: Id, item: Item) -> String {
    let label = match item {
        Item::Grant => "grant",
        Item::Key => "privileged",
    };
    format!("{}.{label}.{SERVICE}", HEXLOWER.encode(&id))
}

fn persistence(item: Item) -> CRED_PERSIST {
    match item {
        Item::Grant => CRED_PERSIST_SESSION,
        Item::Key => CRED_PERSIST_LOCAL_MACHINE,
    }
}

pub(super) fn read(id: Id, item: Item) -> Result<Option<Secret>, AppError> {
    let name = HSTRING::from(target(id, item));
    let mut ptr = std::ptr::null_mut();
    // SAFETY: CredReadW gives us the allocation only on success. Copy its
    // secret into a zeroizing buffer and clear the returned blob before free.
    unsafe {
        if let Err(error) = CredReadW(&name, CRED_TYPE_GENERIC, None, &mut ptr) {
            return if error.code() == ERROR_NOT_FOUND.to_hresult() {
                Ok(None)
            } else {
                Err(VaultError::Storage.into())
            };
        }
        let row = &*ptr;
        let result = if row.CredentialBlobSize == 0 || row.CredentialBlob.is_null() {
            Err(item.invalid().into())
        } else {
            let blob =
                std::slice::from_raw_parts_mut(row.CredentialBlob, row.CredentialBlobSize as usize);
            let result = if row.Persist != persistence(item) {
                Err(item.invalid().into())
            } else {
                CapturedSecret::new(blob.to_vec())
                    .into_secret()
                    .map(Some)
                    .map_err(|_| item.invalid().into())
            };
            blob.zeroize();
            result
        };
        CredFree(ptr.cast());
        result
    }
}

pub(super) fn save(id: Id, item: Item, data: &Secret) -> Result<(), AppError> {
    let mut name: Vec<u16> = target(id, item)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut blob = Zeroizing::new(data.as_str().as_bytes().to_vec());
    let entry = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(name.as_mut_ptr()),
        CredentialBlobSize: u32::try_from(blob.len()).map_err(|_| VaultError::Storage)?,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: persistence(item),
        ..Default::default()
    };
    // SAFETY: the terminated target and byte buffer live through CredWriteW.
    unsafe { CredWriteW(&entry, 0) }.map_err(|_| VaultError::Storage.into())
}

pub(super) fn remove(id: Id, item: Item) -> Result<(), AppError> {
    let name = HSTRING::from(target(id, item));
    // SAFETY: the target is a valid string for the duration of the call.
    match unsafe { CredDeleteW(&name, CRED_TYPE_GENERIC, None) } {
        Ok(()) => Ok(()),
        Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => Ok(()),
        Err(_) => Err(VaultError::Storage.into()),
    }
}
