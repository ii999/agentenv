//! Changing the key generation never overwrites an existing keychain item.
//! Retain the original ciphertext until the user chooses to retire its keys.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::config::{write::vault::BindingFile, Provider};
use crate::error::AppError;

use super::files::{self, Access, Storage};
use super::format::{self, Envelope, Id, Kind};
use super::privilege::{self, Admin, Purpose};
use super::{key_item, load_key, Records, Stored, Vault, VaultError};

/// Version 1 did not record the security domain. Classify slots only from
/// the owning configuration or explicit choices for retained unbound slots.
pub struct Classification {
    file: BindingFile,
    direct: Vec<(super::Origin, bool)>,
    bindings: BTreeMap<String, bool>,
    explicit: BTreeSet<String>,
}

impl Classification {
    pub fn load(
        env: &impl Fn(&str) -> Option<String>,
        ordinary: Vec<String>,
        privileged: Vec<String>,
        preview: bool,
    ) -> Result<Self, AppError> {
        let (file, config) = BindingFile::load(env, preview)?;
        let mut result = Self {
            file,
            bindings: BTreeMap::new(),
            explicit: BTreeSet::new(),
            direct: Vec::new(),
        };
        if let Some(config) = config {
            for def in &config.credentials {
                if let Provider::Vault { slot } = &def.provider {
                    result.bindings.insert(slot.clone(), def.privileged());
                } else if let Provider::Keychain { service, account } = &def.provider {
                    result.direct.push((
                        super::Origin {
                            service: service.clone(),
                            account: account.clone(),
                        },
                        def.privileged(),
                    ));
                }
            }
        }
        for (slots, domain) in [(ordinary, false), (privileged, true)] {
            for slot in slots {
                if !crate::config::model::is_valid_credential_name(&slot)
                    || result.bindings.insert(slot.clone(), domain).is_some()
                {
                    return Err(AppError::Usage(
                        "classify each unbound slot once. Configured slots already have a domain"
                            .into(),
                    ));
                }
                result.explicit.insert(slot);
            }
        }
        Ok(result)
    }

    pub fn assignments(&self) -> impl Iterator<Item = (&String, &bool)> {
        self.bindings.iter()
    }

    fn validate(&self, records: &Records, legacy: bool) -> Result<(), AppError> {
        if !legacy && !self.explicit.is_empty() {
            return Err(AppError::Usage(
                "explicit slot classifications are only available for legacy data".into(),
            ));
        }
        for name in &self.explicit {
            if !records.contains_key(name) {
                return Err(AppError::Usage(format!(
                    "the legacy file has no slot '{name}'"
                )));
            }
        }
        let mut sources: Vec<_> = self
            .direct
            .iter()
            .map(|(source, domain)| (source, *domain))
            .collect();
        for (name, entry) in records {
            match self.bindings.get(name) {
                None if legacy => return Err(AppError::Usage(format!(
                    "legacy slot '{name}' has no binding. Supply --privileged-slot {name} or --ordinary-slot {name} after checking its purpose"
                ))),
                Some(domain) if !legacy => entry.validate_domain(*domain)?,
                Some(domain) => {
                    if *domain {
                        entry.value.encoded().validate_authentication(255)
                            .map_err(|_| VaultError::InvalidAuthentication)?;
                    }
                    if let Some(source) = &entry.source {
                        if sources.iter().any(|(other, high)| high != domain && other.same_item(source)) {
                            return Err(AppError::Usage(format!(
                                "legacy slot '{name}' shares a keychain original across security domains. Review its aliases before upgrading"
                            )));
                        }
                        sources.push((source, *domain));
                    }
                }
                None => {}
            }
        }
        self.file.verify()
    }
}

pub struct Change {
    pub items: usize,
    pub privileged: usize,
    pub previous: Option<PathBuf>,
}

fn read_live(data: &[u8], kind: Kind) -> Result<(Id, Records), AppError> {
    let envelope = Envelope::parse(data, kind)?;
    let id = envelope.id();
    let key = load_key(&id, kind.legacy())?;
    Ok((id, envelope.open(&key)?))
}

fn verify_protected(id: Id, records: &Records) -> Result<(), AppError> {
    let mut verifier = privilege::Verifier::default();
    for (slot, entry) in records {
        if let Stored::Protected(value) = &entry.value {
            verifier.check(id, slot, value)?;
        }
    }
    Ok(())
}

pub fn backup(path: &Path, passphrase: &[u8]) -> Result<usize, AppError> {
    let storage = Storage::acquire(Access::Read)?;
    let kind = Envelope::classify(storage.contents()?)?;
    if kind.portable() {
        return Err(VaultError::Format.into());
    }
    let mut admin = Admin::confirm(Purpose::Backup)?;
    let (id, mut records) = read_live(storage.contents()?, kind)?;
    let salt = format::random()?;
    let key = format::backup_key(passphrase, &salt)?;
    for (slot, entry) in &mut records {
        entry.source = None;
        if let Stored::Protected(sealed) = &entry.value {
            let clear = admin.open(id, slot, sealed)?;
            entry.value = Stored::Protected(format::seal_slot(&key, &salt, slot, &clear)?);
        }
    }
    let kind = if kind.legacy() {
        Kind::OldBackup
    } else {
        Kind::Backup
    };
    let encrypted = format::seal(&records, salt, &key, kind)?;
    let check = Envelope::parse(&encrypted, kind)?.open(&key)?;
    super::compare_records(&records, &check)?;
    storage.verify_current()?;
    files::write_copy(path, &encrypted)?;
    Ok(records.len())
}

pub fn upgrade(classification: &Classification) -> Result<Change, AppError> {
    let storage = Storage::acquire(Access::Edit)?;
    match Envelope::classify(storage.contents()?)? {
        Kind::Legacy => {}
        Kind::Live => {
            return Err(AppError::Usage(
                "the vault already uses separate security domains".into(),
            ))
        }
        _ => return Err(VaultError::Format.into()),
    }
    let mut admin = Admin::confirm(Purpose::Upgrade)?;
    let (_, records) = read_live(storage.contents()?, Kind::Legacy)?;
    classification.validate(&records, true)?;
    replace(storage, records, Some(classification), None, &mut admin)
}

pub fn rotate() -> Result<Change, AppError> {
    let vault = Vault::edit()?;
    let mut admin = Admin::confirm(Purpose::Rotate)?;
    verify_protected(vault.id, &vault.records)?;
    replace(
        vault.storage,
        vault.records,
        None,
        Some(vault.id),
        &mut admin,
    )
}

pub fn restore(
    path: &Path,
    passphrase: &[u8],
    replace_existing: bool,
    mut classification: Classification,
) -> Result<Change, AppError> {
    let data = std::fs::read(path)
        .map_err(|e| AppError::Credential(format!("could not read the encrypted backup: {e}")))?;
    let kind = Envelope::classify(&data)?;
    if !kind.portable() {
        return Err(VaultError::Format.into());
    }
    let backup = Envelope::parse(&data, kind)?;
    let salt = backup.id();
    let key = format::backup_key(passphrase, &salt)?;
    let mut records = backup.open(&key)?;
    classification.validate(&records, kind.legacy())?;
    let storage = Storage::acquire(Access::Create)?;
    if storage.present() && !replace_existing {
        return Err(AppError::Usage("a vault already exists. Use --replace to preserve its encrypted file and restore the backup in its place".into()));
    }
    let mut admin = Admin::confirm(Purpose::Restore)?;
    if !kind.legacy() {
        for (slot, entry) in &mut records {
            classification
                .bindings
                .insert(slot.clone(), entry.privileged());
            if let Stored::Protected(sealed) = &entry.value {
                entry.value = Stored::Ordinary(format::open_slot(&key, &salt, slot, sealed)?);
            }
        }
    }
    replace(storage, records, Some(&classification), None, &mut admin)
}

fn replace(
    storage: Storage,
    records: Records,
    classify: Option<&Classification>,
    old_id: Option<Id>,
    admin: &mut Admin,
) -> Result<Change, AppError> {
    storage.verify_current()?;
    if let Some(classification) = classify {
        classification.file.verify()?;
    }
    let mut new = Vault::new(storage, Records::new())?;
    for (slot, mut entry) in records {
        match entry.value {
            Stored::Ordinary(value) => {
                let privileged = match classify {
                    Some(c) => *c.bindings.get(&slot).ok_or(VaultError::DomainMismatch)?,
                    None => false,
                };
                let grant = if privileged { Some(&mut *admin) } else { None };
                new.import(&slot, value, entry.source, grant)?;
            }
            Stored::Protected(sealed) => {
                let prior = old_id.ok_or(VaultError::Format)?;
                let encrypted =
                    admin.rekey(prior, new.id, &slot, &sealed, !new.has_privileged())?;
                entry.value = Stored::Protected(encrypted);
                new.records.insert(slot, entry);
            }
        }
    }
    // Check both independently stored keys and all encrypted records before
    // switching the active path. All new grants start empty.
    let bytes = format::seal(&new.records, new.id, &new.key, Kind::Live)?;
    let (id, staged) = read_live(&bytes, Kind::Live)?;
    super::compare_records(&new.records, &staged)?;
    verify_protected(id, &staged)?;
    new.verify_current()?;
    let (previous, original) = if new.storage.present() {
        let original = new.storage.contents()?;
        let saved = new.storage.preserve()?;
        // A restore can replace a damaged file whose keys are unavailable.
        // Invalidate the grant for any recognizable prior v2 generation.
        if let Ok(envelope) = Envelope::parse(original, Kind::Live) {
            privilege::lock(envelope.id())?;
        }
        (Some(saved), Some(original.to_owned()))
    } else {
        (None, None)
    };
    if let Some(classification) = classify {
        classification.file.verify()?;
    }
    new.storage.publish(bytes)?;
    let verify = || -> Result<(), AppError> {
        new.verify_current()?;
        let (published, reloaded) = read_live(new.storage.contents()?, Kind::Live)?;
        if published != new.id {
            return Err(VaultError::Integrity.into());
        }
        super::compare_records(&new.records, &reloaded)?;
        verify_protected(published, &reloaded)
    };
    if let Err(error) = verify() {
        if let Some(original) = original {
            if let Err(rollback) = new.storage.publish(original) {
                return Err(AppError::Credential(format!(
                    "the new vault failed verification and automatic rollback failed. Inspect the active file and the preserved previous file. Verification failed with {error}. Rollback failed with {rollback}"
                )));
            }
            return Err(AppError::Credential(format!(
                "the new vault failed verification. Restored the previous encrypted file. {error}"
            )));
        }
        return Err(AppError::Credential(format!(
            "the new vault was published but verification failed. Keep the portable backup and inspect 'vault status --verify'. {error}"
        )));
    }
    Ok(Change {
        items: new.records.len(),
        privileged: new.records.values().filter(|e| e.privileged()).count(),
        previous,
    })
}

/// Retirement is intentionally separate from publication. Require a verified
/// current vault and an authenticated previous file from this data directory.
pub fn retire(path: &Path) -> Result<(), AppError> {
    let current = Vault::edit()?;
    let data = current.storage.previous(path)?;
    let kind = Envelope::classify(&data)?;
    if kind.portable() {
        return Err(VaultError::Format.into());
    }
    let previous = Envelope::parse(&data, kind)?;
    let id = previous.id();
    if id == current.id {
        return Err(AppError::Usage(
            "the selected file uses the active master key. No keys were removed".into(),
        ));
    }
    let mut admin = Admin::confirm(Purpose::Retire)?;
    previous.open(&load_key(&id, kind.legacy())?)?;
    // A prompt can stay open while the platform store or a recovery file
    // changes outside agentenv. Confirm the active keys again before deletion.
    if load_key(&current.id, false)? != current.key {
        return Err(VaultError::KeyInvalid.into());
    }
    verify_protected(current.id, &current.records)?;
    current.verify_current()?;
    if current.storage.previous(path)? != data {
        return Err(AppError::Usage(
            "the previous file changed during confirmation. Review the recovery copy before retrying".into()
        ));
    }
    if !kind.legacy() {
        admin.retire(id).map_err(|error| {
            AppError::Credential(format!(
                "could not confirm removal of the old privileged key and grant. The ordinary key was kept. Check the previous file before retrying. {error}"
            ))
        })?;
    }
    key_item(&id, kind.legacy()).delete().map_err(|error| {
        AppError::Credential(format!(
            "could not confirm removal of the previous ordinary key. Earlier retirement steps may have completed. The active vault is unchanged. {error}"
        ))
    })?;
    Ok(())
}
