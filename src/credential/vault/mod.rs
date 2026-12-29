//! An authenticated local file with an independent key for privileged slots.
//! Ordinary readers see only ciphertext for those slots.
mod files;
mod format;
mod maintenance;
pub(crate) mod privilege;
pub use maintenance::{backup, restore, retire, rotate, upgrade, Change, Classification};
#[cfg(windows)]
pub use privilege::windows::{windows_preflight, WindowsReadiness};
#[cfg(windows)]
pub use privilege::{HelloStatus, VerificationMethod};

pub use privilege::Authorization;
use privilege::{Admin, Purpose};
use std::collections::BTreeMap;
use std::path::PathBuf;

use data_encoding::HEXLOWER;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::keychain::KeychainProvider;
use super::{CapturedSecret, ConfidentialError, Provider, Secret, Status, StoredDeletion};
use crate::error::AppError;
use files::{Access, Storage};
use format::{Envelope, Id, Key, Kind};

const SERVICE: &str = "io.github.ii999.agentenv.vault.v2";
const LEGACY_SERVICE: &str = "io.github.ii999.agentenv.vault.v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VaultError {
    #[error("this vault needs an authenticated upgrade. Run 'agentenv vault upgrade' with the configuration that owns its slots")]
    UpgradeRequired,
    #[error("the stored slot and the requested usage belong to different security domains. Check the binding with 'agentenv vault status --verify'")]
    DomainMismatch,
    #[error(
        "the privileged vault key is missing. Restore the original keychain or a portable backup"
    )]
    PrivilegedKeyMissing,
    #[error("the privileged credential must be one line of at most 255 UTF-8 bytes")]
    InvalidAuthentication,
    #[error("Touch ID is unavailable or not enrolled. Set up Touch ID on this Mac and retry in a local graphical session")]
    TouchIdUnavailable,
    #[error("Touch ID is locked. Unlock it in macOS before retrying")]
    TouchIdLocked,
    #[error("identity confirmation was cancelled. Retry when ready")]
    Cancelled,
    #[error("the system could not verify your identity. Retry in a local interactive session")]
    IdentityFailed,
    #[error("system identity confirmation is unavailable on this platform. Use a supported interactive desktop")]
    IdentityUnavailable,
    #[error("an interactive Windows desktop is required. Sign in, unlock the session and retry on that desktop")]
    DesktopUnavailable,
    #[error("Windows Hello is busy. Finish the other request and retry")]
    HelloBusy,
    #[error(
        "Windows policy prevents this verification. Check account sign-in policy before retrying"
    )]
    IdentityPolicy,
    #[error(
        "Windows Hello could not start. Run 'agentenv vault preflight' on the interactive desktop"
    )]
    HelloUnavailable,
    #[error("Windows sign-in could not verify this account. Use a supported sign-in method for the current Windows user")]
    AccountUnavailable,
    #[error("the verified Windows account does not match the user running agentenv. Sign in as that user")]
    AccountMismatch,
    #[error("the identity request timed out. Retry on the interactive desktop")]
    IdentityTimeout,
    #[error("Windows Credential Manager cannot persist local vault keys in this session. Check the sign-in session and credential storage policy")]
    LocalStorageUnavailable,
    #[error("the saved privileged authorization is invalid. Run 'agentenv vault lock' to clear it, then confirm the next privileged use")]
    GrantInvalid,
    #[error(
        "privileged access is locked. Run 'agentenv vault unlock' to start a new authorization"
    )]
    GrantExpired,
    #[error("this vault has no privileged slots. Check the sudo or SSH credential provider with 'agentenv credential list'")]
    NoPrivilegedSlots,
    #[error("the authorization clock is unavailable. Check the system clock and retry")]
    Clock,
    #[error(
        "the privileged vault helper refused the operation. Check the installed helper and retry"
    )]
    Denied,
    #[error("the macOS credential helper is outdated. Vault unlock and renew need revision 5 and other privileged vault operations need revision 4. Run 'agentenv keychain setup --replace-helper' with the complete build")]
    HelperOutdated,
    #[error("the vault has not been initialized. Run 'agentenv vault init' or restore an encrypted backup")]
    Uninitialized,
    #[error("the vault's keychain item is missing. Restore the original keychain or a portable vault backup")]
    KeyMissing,
    #[error("the keychain item does not contain a valid vault key. Restore the original keychain or a portable backup")]
    KeyInvalid,
    #[error("the vault could not be authenticated. Check the vault file and its keychain item before restoring a backup")]
    Integrity,
    #[error(
        "the backup passphrase is incorrect or the backup is damaged. The vault was not changed"
    )]
    Backup,
    #[error(
        "this is not a supported agentenv file for this operation. Check the file type and version"
    )]
    Format,
    #[error("vault storage must be a private directory containing regular files owned by the current user. Check links and permissions")]
    Permissions,
    #[error("cannot locate vault storage. Select an absolute user data directory")]
    Location,
    #[error("the system could not generate random bytes for the vault")]
    Random,
    #[error("the vault could not encrypt the supplied data")]
    Seal,
    #[error("the backup encryption key could not be derived")]
    Derive,
    #[error("the vault item is missing. Run 'agentenv vault status --verify' to inspect the configured slots")]
    MissingSlot,
    #[error("could not access vault storage. Run 'agentenv vault status --verify' for details")]
    Storage,
}

pub(crate) fn reserved(service: &str, account: &str) -> bool {
    if cfg!(windows) {
        // Credential Manager derives a single case-insensitive target from
        // both selectors, so changing the position of the dot is an alias.
        let target = super::windows_target((service, account));
        return [SERVICE, LEGACY_SERVICE]
            .iter()
            .any(|s| target.ends_with(&format!(".{s}")));
    }
    service.eq_ignore_ascii_case(SERVICE) || service.eq_ignore_ascii_case(LEGACY_SERVICE)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Origin {
    pub service: String,
    pub account: String,
}

impl Origin {
    fn is_valid(&self) -> bool {
        !self.service.is_empty()
            && !self.account.is_empty()
            && !reserved(&self.service, &self.account)
    }

    pub fn same_item(&self, other: &Self) -> bool {
        super::same_keychain_item(
            (&self.service, &self.account),
            (&other.service, &other.account),
        )
    }
}

enum Stored {
    Ordinary(Secret),
    Protected(Secret),
}

impl Stored {
    fn encoded(&self) -> &Secret {
        match self {
            Self::Ordinary(s) | Self::Protected(s) => s,
        }
    }
    fn privileged(&self) -> bool {
        matches!(self, Self::Protected(_))
    }
}

pub(crate) struct Entry {
    value: Stored,
    pub source: Option<Origin>,
}

type Records = BTreeMap<String, Entry>;

fn key_item(id: &Id, legacy: bool) -> KeychainProvider {
    KeychainProvider::new(
        "vault master key".into(),
        if legacy { LEGACY_SERVICE } else { SERVICE }.into(),
        HEXLOWER.encode(id),
    )
}

fn load_key(id: &Id, legacy: bool) -> Result<Key, AppError> {
    let stored = key_item(id, legacy).resolve().map_err(|err| match err {
        AppError::MissingCredential(_) => AppError::Vault(VaultError::KeyMissing),
        other => other,
    })?;
    let mut key = Zeroizing::new([0; 32]);
    let encoded = stored.as_str().as_bytes();
    if encoded.len() != key.len() * 2 || HEXLOWER.decode_mut(encoded, &mut key[..]).is_err() {
        return Err(VaultError::KeyInvalid.into());
    }
    Ok(key)
}

fn store_master(id: &Id, value: Secret) -> Result<(), AppError> {
    #[cfg(windows)]
    if privilege::windows::native_store() {
        return privilege::windows::enroll_ordinary(id, &value);
    }
    super::copy_to_keychain("vault master key", SERVICE, &HEXLOWER.encode(id), value)
}

fn enroll() -> Result<(Id, Key), AppError> {
    let id = format::random()?;
    let mut key = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut key[..]).map_err(|_| VaultError::Random)?;
    let encoded = CapturedSecret::new(HEXLOWER.encode(&key[..]).into_bytes());
    store_master(
        &id,
        encoded.into_secret().map_err(|_| VaultError::KeyInvalid)?,
    )?;
    if load_key(&id, false)? != key {
        return Err(VaultError::KeyInvalid.into());
    }
    Ok((id, key))
}

pub(crate) struct RetainedSource {
    pub source: Origin,
    pub slots: Vec<String>,
}

pub struct Inventory {
    pub slots: std::collections::BTreeSet<String>,
    pub retained_sources: usize,
    pub privileged_slots: std::collections::BTreeSet<String>,
    pub authorization_remaining_seconds: u64,
    #[cfg(windows)]
    pub ordinary_key_persistence: &'static str,
}

pub(crate) struct Vault {
    storage: Storage,
    id: Id,
    key: Key,
    pub records: Records,
}

impl Vault {
    fn load(storage: Storage) -> Result<Self, AppError> {
        if Envelope::classify(storage.contents()?)? == Kind::Legacy {
            return Err(VaultError::UpgradeRequired.into());
        }
        let envelope = Envelope::parse(storage.contents()?, Kind::Live)?;
        let id = envelope.id();
        let key = load_key(&id, false)?;
        storage.verify_current()?;
        let records = envelope.open(&key)?;
        Ok(Self {
            storage,
            id,
            key,
            records,
        })
    }

    fn new(storage: Storage, records: Records) -> Result<Self, AppError> {
        let (id, key) = enroll()?;
        Ok(Self {
            storage,
            id,
            key,
            records,
        })
    }

    /// Aliases may have been copied into separate slots in different batches.
    pub fn retained_sources(&self) -> Vec<RetainedSource> {
        let mut sources = Vec::<RetainedSource>::new();
        for (slot, entry) in &self.records {
            let Some(origin) = &entry.source else {
                continue;
            };
            if let Some(group) = sources
                .iter_mut()
                .find(|group| group.source.same_item(origin))
            {
                group.slots.push(slot.clone());
            } else {
                sources.push(RetainedSource {
                    source: origin.clone(),
                    slots: vec![slot.clone()],
                });
            }
        }
        sources
    }

    pub fn read() -> Result<Self, AppError> {
        Self::load(Storage::acquire(Access::Read)?)
    }

    pub fn for_migration(has_existing_bindings: bool) -> Result<Self, AppError> {
        if has_existing_bindings {
            return Self::edit();
        }
        let storage = Storage::acquire(Access::Create)?;
        if !storage.present() {
            return Self::new(storage, Records::new());
        }
        Self::load(storage)
    }

    pub fn edit() -> Result<Self, AppError> {
        Self::load(Storage::acquire(Access::Edit)?)
    }

    pub fn verify_current(&self) -> Result<(), AppError> {
        self.storage.verify_current()
    }

    pub fn save(&mut self) -> Result<(), AppError> {
        self.storage
            .publish(format::seal(&self.records, self.id, &self.key, Kind::Live)?)
    }

    pub fn save_verified(&mut self) -> Result<(), AppError> {
        self.save()?;
        self.verify_current()?;
        let saved = Envelope::parse(self.storage.contents()?, Kind::Live)?;
        if saved.id() != self.id {
            return Err(VaultError::Integrity.into());
        }
        let verified = saved.open(&self.key)?;
        compare_records(&self.records, &verified)
    }
}

fn compare_records(expected: &Records, verified: &Records) -> Result<(), AppError> {
    if verified.len() != expected.len()
        || expected.iter().any(|(slot, expected)| {
            verified.get(slot).is_none_or(|actual| {
                expected.value.privileged() != actual.value.privileged()
                    || expected.value.encoded().as_str() != actual.value.encoded().as_str()
                    || expected.source != actual.source
            })
        })
    {
        return Err(VaultError::Integrity.into());
    }
    Ok(())
}

/// Create an empty vault without replacing an existing file or its key.
pub fn initialize() -> Result<bool, AppError> {
    let storage = Storage::acquire(Access::Create)?;
    if storage.present() {
        Vault::load(storage)?;
        return Ok(false);
    }
    #[cfg(windows)]
    Admin::confirm(Purpose::Initialize)?;
    Vault::new(storage, Records::new())?.save_verified()?;
    Ok(true)
}

/// Fail before collecting archive passphrases if system confirmation
/// cannot work. Actual operations still confirm identity independently.
#[cfg(windows)]
pub fn check_windows_recovery() -> Result<(), AppError> {
    if privilege::windows::native_store() {
        if let Some(reason) = windows_preflight(false)?.reason {
            return Err(reason.into());
        }
    }
    Ok(())
}

pub fn location() -> Result<(PathBuf, bool), AppError> {
    files::location()
}

/// Read the public marker only. No keychain access or file authentication.
pub fn format_hint() -> Result<Option<u8>, AppError> {
    Ok(match Envelope::classify(&files::header()?) {
        Ok(Kind::Live) => Some(2),
        Ok(Kind::Legacy) => Some(1),
        _ => None,
    })
}

impl Entry {
    pub(crate) fn privileged(&self) -> bool {
        self.value.privileged()
    }

    fn ordinary(&self) -> Result<Secret, AppError> {
        match &self.value {
            Stored::Ordinary(value) => Ok(value.duplicate()),
            Stored::Protected(_) => Err(VaultError::DomainMismatch.into()),
        }
    }

    fn validate_domain(&self, privileged: bool) -> Result<(), AppError> {
        if self.privileged() != privileged {
            return Err(VaultError::DomainMismatch.into());
        }
        Ok(())
    }
}

impl Vault {
    fn has_privileged(&self) -> bool {
        self.records.values().any(Entry::privileged)
    }

    fn entry(&self, slot: &str, privileged: bool) -> Result<&Entry, AppError> {
        let entry = self.records.get(slot).ok_or(VaultError::MissingSlot)?;
        entry.validate_domain(privileged)?;
        Ok(entry)
    }

    pub(crate) fn matches(
        &self,
        slot: &str,
        expected: &Secret,
        admin: Option<&mut Admin>,
    ) -> Result<bool, AppError> {
        let entry = self.records.get(slot).ok_or(VaultError::MissingSlot)?;
        match &entry.value {
            Stored::Ordinary(value) => Ok(value.as_str() == expected.as_str()),
            Stored::Protected(ciphertext) => admin
                .ok_or(VaultError::Denied)?
                .matches(self.id, slot, ciphertext, expected),
        }
    }

    fn store_value(
        &mut self,
        slot: &str,
        value: Secret,
        source: Option<Origin>,
        admin: Option<&mut Admin>,
    ) -> Result<(), AppError> {
        if let Some(prior) = self.records.get(slot) {
            prior.validate_domain(admin.is_some())?;
        }
        let value = match admin {
            Some(admin) => {
                Stored::Protected(admin.seal(self.id, slot, &value, !self.has_privileged())?)
            }
            None => Stored::Ordinary(value),
        };
        self.records
            .insert(slot.to_owned(), Entry { value, source });
        Ok(())
    }

    pub(crate) fn import(
        &mut self,
        slot: &str,
        value: Secret,
        source: Option<Origin>,
        admin: Option<&mut Admin>,
    ) -> Result<(), AppError> {
        if let Some(item) = &source {
            if self.records.values().any(|e| {
                e.privileged() != admin.is_some()
                    && e.source.as_ref().is_some_and(|prior| prior.same_item(item))
            }) {
                return Err(VaultError::DomainMismatch.into());
            }
        }
        if let Some(prior) = self.records.get(slot) {
            prior.validate_domain(admin.is_some())?;
            if prior.source != source || !self.matches(slot, &value, admin)? {
                return Err(AppError::Usage(format!(
                    "vault slot '{slot}' is occupied. Existing values and definitions were kept"
                )));
            }
            return Ok(());
        }
        self.store_value(slot, value, source, admin)
    }
}

/// Vault-to-keychain migration is an export, even for an ordinary slot.
pub(crate) fn export(slot: &str, privileged: bool) -> Result<Secret, AppError> {
    let vault = Vault::read()?;
    let entry = vault.entry(slot, privileged)?;
    let mut admin = Admin::confirm(Purpose::Export)?;
    vault.verify_current()?;
    match &entry.value {
        Stored::Ordinary(value) => Ok(value.duplicate()),
        Stored::Protected(sealed) => admin.open(vault.id, slot, sealed),
    }
}

/// Authenticate the outer file, then validate sealed slots inside the helper.
/// No privileged value or reusable sudo authorization is returned to diagnostics.
pub fn inventory() -> Result<Inventory, AppError> {
    let vault = Vault::read()?;
    let mut verifier = privilege::Verifier::default();
    let mut privileged_slots = std::collections::BTreeSet::new();
    for (slot, entry) in &vault.records {
        if let Stored::Protected(sealed) = &entry.value {
            verifier.check(vault.id, slot, sealed)?;
            privileged_slots.insert(slot.clone());
        }
    }
    let authorization_remaining_seconds = verifier.remaining(vault.id)?;
    Ok(Inventory {
        #[cfg(windows)]
        ordinary_key_persistence: privilege::windows::ordinary_persistence(&vault.id)?,
        retained_sources: vault.retained_sources().len(),
        slots: vault.records.into_keys().collect(),
        privileged_slots,
        authorization_remaining_seconds,
    })
}

/// Serialize explicit confirmation with password delivery and revocation.
/// One authenticated slot establishes the generation for the shared grant.
pub fn authorize(action: Authorization) -> Result<u64, AppError> {
    let vault = Vault::edit()?;
    let (slot, sealed) = vault
        .records
        .iter()
        .find_map(|(slot, entry)| match &entry.value {
            Stored::Protected(sealed) => Some((slot, sealed)),
            Stored::Ordinary(_) => None,
        })
        .ok_or(VaultError::NoPrivilegedSlots)?;
    privilege::authorize(vault.id, slot, sealed, action)
}

pub fn lock() -> Result<(), AppError> {
    let vault = Vault::edit()?;
    if vault.has_privileged() {
        privilege::lock(vault.id)?;
    }
    Ok(())
}

/// One operation retains ordinary values and privileged ciphertext only.
/// A refused lookup stays refused throughout this operation.
#[derive(Default)]
pub(super) struct Snapshot {
    records: std::cell::OnceCell<Result<(Id, Records), AppError>>,
    verifier: std::cell::RefCell<privilege::Verifier>,
}

impl Snapshot {
    fn data(&self) -> Result<&(Id, Records), AppError> {
        let snapshot = self.records.get_or_init(|| {
            let vault = Vault::read()?;
            Ok((vault.id, vault.records))
        });
        match snapshot {
            Ok(data) => Ok(data),
            Err(AppError::Vault(reason)) => Err(AppError::Vault(*reason)),
            Err(AppError::Keychain(failure)) => Err(AppError::Keychain(*failure)),
            Err(AppError::Credential(message)) => Err(AppError::Credential(message.clone())),
            Err(error) => Err(AppError::Credential(error.to_string())),
        }
    }

    pub fn resolve(&self, slot: &str) -> Result<Secret, AppError> {
        self.data()?
            .1
            .get(slot)
            .ok_or(VaultError::MissingSlot)?
            .ordinary()
    }

    pub fn check_privileged(&self, slot: &str) -> Result<(), AppError> {
        let (id, records) = self.data()?;
        let entry = records.get(slot).ok_or(VaultError::MissingSlot)?;
        entry.validate_domain(true)?;
        self.verifier
            .borrow_mut()
            .check(*id, slot, entry.value.encoded())
    }
}

pub(super) struct VaultProvider {
    pub slot: String,
    /// Only authentication stages may request a privileged password. The
    /// receiving helper can advertise a limit below the local maximum.
    pub auth_limit: Option<usize>,
}

fn authentication(slot: &str, limit: usize) -> Result<Secret, AppError> {
    // Serialize the first biometric check across independent CLI
    // processes, including a simultaneous revoke or key rotation.
    let vault = Vault::edit()?;
    let entry = vault.entry(slot, true)?;
    privilege::use_slot(vault.id, slot, entry.value.encoded(), limit)
}

impl Provider for VaultProvider {
    fn shallow_status(&self) -> Status {
        Status::Configured
    }

    fn resolve(&self) -> Result<Secret, AppError> {
        if self.auth_limit.is_some() {
            return Err(VaultError::DomainMismatch.into());
        }
        Vault::read()?.entry(&self.slot, false)?.ordinary()
    }

    fn store(&self, value: Secret) -> Result<(), AppError> {
        let mut vault = Vault::edit()?;
        let source = vault.records.get(&self.slot).and_then(|e| e.source.clone());
        let mut admin = self
            .auth_limit
            .is_some()
            .then(|| Admin::confirm(Purpose::Edit))
            .transpose()?;
        vault.store_value(&self.slot, value, source, admin.as_mut())?;
        vault.save_verified()
    }

    fn resolve_confidential(&self, line_oriented: bool) -> Result<Secret, ConfidentialError> {
        let value = match (self.auth_limit, line_oriented) {
            (Some(limit), false) => authentication(&self.slot, limit),
            _ => self.resolve(),
        };
        value.map_err(|error| match error {
            AppError::Vault(VaultError::InvalidAuthentication) => ConfidentialError::Value,
            AppError::Vault(reason) => ConfidentialError::Vault(reason),
            AppError::Keychain(failure) => ConfidentialError::Keychain(failure),
            _ => ConfidentialError::Vault(VaultError::Storage),
        })
    }
}

pub(super) fn delete(slot: &str, privileged: bool) -> Result<StoredDeletion, AppError> {
    let mut vault = Vault::edit()?;
    let Some(entry) = vault.records.get(slot) else {
        return Ok(StoredDeletion::Absent);
    };
    entry.validate_domain(privileged)?;
    if privileged {
        Admin::confirm(Purpose::Edit)?;
        privilege::lock(vault.id)?;
    }
    vault.records.remove(slot);
    vault.save()?;
    Ok(StoredDeletion::Deleted)
}
