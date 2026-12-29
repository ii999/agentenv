//! Only the native helper and isolated test stores instantiate this engine.
use std::collections::BTreeMap;

use data_encoding::HEXLOWER;
use zeroize::Zeroizing;

use super::super::format::{self, Id, Key};
use super::{Authorization, Command, Purpose, Response, Transport};
use crate::config::model::is_valid_credential_name;
use crate::credential::{vault::VaultError, CapturedSecret, Secret};
use crate::error::AppError;

const SECOND: u64 = 1_000_000_000;
const LIFETIME: u64 = 24 * 60 * 60 * SECOND;
const GRANT: &str = "sudo/grant";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Item {
    Key,
    Grant,
}

#[cfg(any(target_os = "macos", windows))]
impl Item {
    pub(crate) fn invalid(self) -> VaultError {
        match self {
            Self::Key => VaultError::KeyInvalid,
            Self::Grant => VaultError::GrantInvalid,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Moment {
    pub boot: [u8; 16],
    pub user: u32,
    pub nanos: u64,
}

impl Moment {
    fn encode(self) -> [u8; 28] {
        let mut bytes = [0; 28];
        bytes[..16].copy_from_slice(&self.boot);
        bytes[16..20].copy_from_slice(&self.user.to_le_bytes());
        bytes[20..].copy_from_slice(&self.nanos.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (boot, rest) = bytes.split_first_chunk::<16>()?;
        let (user, nanos) = rest.split_first_chunk::<4>()?;
        Some(Self {
            boot: *boot,
            user: u32::from_le_bytes(*user),
            nanos: u64::from_le_bytes(nanos.try_into().ok()?),
        })
    }

    fn remaining(self, now: Self) -> u64 {
        if self.boot != now.boot || self.user != now.user {
            return 0;
        }
        now.nanos
            .checked_sub(self.nanos)
            .map_or(0, |elapsed| LIFETIME.saturating_sub(elapsed))
    }
}

pub(crate) trait Platform {
    fn authenticate(&mut self, purpose: Purpose) -> Result<(), AppError>;
    fn moment(&self) -> Result<Moment, AppError>;
    fn read(&mut self, id: Id, item: Item) -> Result<Option<Secret>, AppError>;
    fn save(&mut self, id: Id, item: Item, data: &Secret) -> Result<(), AppError>;
    fn remove(&mut self, id: Id, item: Item) -> Result<(), AppError>;
}

pub(crate) struct Engine<P> {
    platform: P,
    keys: BTreeMap<Id, Key>,
    scope: Scope,
}

impl<P: Platform> Engine<P> {
    pub(crate) fn new(platform: P) -> Self {
        Self {
            platform,
            keys: BTreeMap::new(),
            scope: Scope::default(),
        }
    }

    fn key(&mut self, id: Id, create: bool) -> Result<Key, AppError> {
        if let Some(key) = self.keys.get(&id) {
            return Ok(key.clone());
        }
        let mut key = Zeroizing::new([0; 32]);
        let existing = self.platform.read(id, Item::Key)?;
        if let Some(value) = existing {
            let encoded = value.as_str().as_bytes();
            if encoded.len() != 64 || HEXLOWER.decode_mut(encoded, &mut *key).is_err() {
                return Err(VaultError::KeyInvalid.into());
            }
        } else if create {
            getrandom::fill(&mut *key).map_err(|_| VaultError::Random)?;
            let encoded = CapturedSecret::new(HEXLOWER.encode(&*key).into_bytes())
                .into_secret()
                .map_err(|_| VaultError::KeyInvalid)?;
            self.platform.save(id, Item::Key, &encoded)?;
            let saved = self
                .platform
                .read(id, Item::Key)?
                .ok_or(VaultError::PrivilegedKeyMissing)?;
            if saved.as_str() != encoded.as_str() {
                return Err(VaultError::KeyInvalid.into());
            }
        } else {
            return Err(VaultError::PrivilegedKeyMissing.into());
        }
        self.keys.insert(id, key.clone());
        Ok(key)
    }

    fn remaining(&mut self, id: Id, key: &Key) -> Result<u64, AppError> {
        let Some(record) = self.platform.read(id, Item::Grant)? else {
            return Ok(0);
        };
        let bytes =
            format::unprotect(key, &id, GRANT, &record).map_err(|_| VaultError::GrantInvalid)?;
        let start = Moment::decode(&bytes).ok_or(VaultError::GrantInvalid)?;
        Ok(start.remaining(self.platform.moment()?))
    }

    fn confirm(&mut self) -> Result<Moment, AppError> {
        self.platform.authenticate(Purpose::Sudo)?;
        self.platform.moment()
    }

    fn save_grant(&mut self, id: Id, key: &Key, start: Moment) -> Result<(), AppError> {
        let record = format::protect(key, &id, GRANT, &start.encode())?;
        self.platform.save(id, Item::Grant, &record)
    }

    fn authorize(
        &mut self,
        id: Id,
        slot: &str,
        sealed: &Secret,
        action: Authorization,
    ) -> Result<Response, AppError> {
        let key = self.key(id, false)?;
        format::open_slot(&key, &id, slot, sealed)?;
        let active = self.remaining(id, &key)?;
        match action {
            Authorization::Unlock if active > 0 => {
                return Ok(Response::Remaining(active.div_ceil(SECOND)))
            }
            Authorization::Renew if active == 0 => return Err(VaultError::GrantExpired.into()),
            _ => {}
        }
        // Leave the old record in place until fresh confirmation succeeds.
        let start = self.confirm()?;
        self.save_grant(id, &key, start)?;
        let remaining = self.remaining(id, &key)?;
        if remaining == 0 {
            return Err(VaultError::Denied.into());
        }
        Ok(Response::Remaining(remaining.div_ceil(SECOND)))
    }

    fn release(
        &mut self,
        id: Id,
        slot: &str,
        input: &Secret,
        limit: u8,
    ) -> Result<Secret, AppError> {
        let key = self.key(id, false)?;
        let start = if self.remaining(id, &key)? == 0 {
            Some(self.confirm()?)
        } else {
            None
        };
        let value = format::open_slot(&key, &id, slot, input)?;
        if value.as_str().len() > usize::from(limit) {
            return Err(VaultError::InvalidAuthentication.into());
        }
        if let Some(start) = start {
            // A failed request must never create an authorization.
            self.save_grant(id, &key, start)?;
        }
        // Check again after any blocking work. Reuse never moves the start.
        if self.remaining(id, &key)? == 0 {
            return Err(VaultError::Denied.into());
        }
        Ok(value)
    }

    fn seal(
        &mut self,
        id: Id,
        slot: &str,
        value: &Secret,
        create: bool,
    ) -> Result<Response, AppError> {
        value
            .validate_authentication(255)
            .map_err(|_| VaultError::InvalidAuthentication)?;
        let key = self.key(id, create)?;
        Ok(Response::Value(format::seal_slot(&key, &id, slot, value)?))
    }
}

#[derive(Default)]
struct Scope {
    purpose: Option<Purpose>,
    generation: Option<Id>,
    rotate_from: Option<Id>,
}

impl Scope {
    // Bind every multi-frame operation to one generation and purpose.
    // Only rotation can use a second generation, always as its source.
    fn authorize(&mut self, command: &Command) -> Result<(), AppError> {
        use Command::*;
        use Purpose as P;
        let id = match (self.purpose, command) {
            (None, Begin { purpose }) if *purpose != P::Sudo && self.generation.is_none() => {
                return Ok(())
            }
            (None, Check { id, .. } | Status { id }) => id,
            (None, Use { id, .. } | Authorize { id, .. } | Lock { id })
                if self.generation.is_none() =>
            {
                id
            }
            (Some(P::Backup), Open { id, .. }) => id,
            (Some(P::Export), Open { id, .. }) if self.generation.is_none() => id,
            (Some(P::Cleanup | P::Migrate), Compare { id, .. }) => id,
            (Some(P::Edit | P::Migrate | P::Upgrade | P::Restore), Seal { id, .. }) => id,
            (Some(P::Rotate), Rekey { old, id, .. }) if old != id => {
                if self.rotate_from.get_or_insert(*old) != old {
                    return Err(VaultError::Denied.into());
                }
                id
            }
            (Some(P::Retire), Retire { id }) if self.generation.is_none() => id,
            _ => return Err(VaultError::Denied.into()),
        };
        if self.generation.get_or_insert(*id) != id {
            return Err(VaultError::Denied.into());
        }
        Ok(())
    }
}

impl<P: Platform> Transport for Engine<P> {
    fn call(&mut self, command: Command, input: Option<&Secret>) -> Result<Response, AppError> {
        if command.payload() != input.is_some() {
            return Err(VaultError::Denied.into());
        }
        self.scope.authorize(&command)?;
        let payload = |slot: &str| {
            if !is_valid_credential_name(slot) {
                return Err(VaultError::Denied);
            }
            input.ok_or(VaultError::Denied)
        };
        match command {
            Command::Begin { purpose } => {
                self.platform.authenticate(purpose)?;
                self.scope.purpose = Some(purpose);
            }
            Command::Authorize { id, slot, action } => {
                return self.authorize(id, &slot, payload(&slot)?, action);
            }
            Command::Use { id, slot, limit } => {
                let value = self.release(id, &slot, payload(&slot)?, limit)?;
                return Ok(Response::Value(value));
            }
            Command::Check { id, slot } => {
                // A diagnostic validates the item inside the helper and
                // returns no credential bytes. It never grants sudo access.
                let key = self.key(id, false)?;
                format::open_slot(&key, &id, &slot, payload(&slot)?)?;
            }
            Command::Open { id, slot } => {
                let key = self.key(id, false)?;
                return Ok(Response::Value(format::open_slot(
                    &key,
                    &id,
                    &slot,
                    payload(&slot)?,
                )?));
            }
            Command::Compare { id, slot } => {
                let (sealed, expected) = payload(&slot)?
                    .as_str()
                    .split_once('\n')
                    .ok_or(VaultError::Denied)?;
                let sealed = CapturedSecret::new(sealed.as_bytes().to_vec())
                    .into_secret()
                    .map_err(|_| VaultError::Integrity)?;
                let key = self.key(id, false)?;
                let value = format::open_slot(&key, &id, &slot, &sealed)?;
                return Ok(Response::Compared(value.as_str() == expected));
            }
            Command::Rekey {
                old,
                id,
                slot,
                create,
            } => {
                let key = self.key(old, false)?;
                let value = format::open_slot(&key, &old, &slot, payload(&slot)?)?;
                return self.seal(id, &slot, &value, create);
            }
            Command::Seal { id, slot, create } => {
                return self.seal(id, &slot, payload(&slot)?, create);
            }
            Command::Status { id } => {
                let key = self.key(id, false)?;
                return Ok(Response::Remaining(
                    self.remaining(id, &key)?.div_ceil(SECOND),
                ));
            }
            Command::Lock { id } => self.platform.remove(id, Item::Grant)?,
            Command::Retire { id } => {
                self.platform.remove(id, Item::Grant)?;
                self.platform.remove(id, Item::Key)?;
            }
        }
        Ok(Response::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::{Authorization, Command, Purpose, Scope};

    #[test]
    fn helper_sessions_cannot_change_purpose_or_generation() {
        let open = |id| Command::Open {
            id,
            slot: "admin".into(),
        };
        let check = Command::Check {
            id: [1; 16],
            slot: "admin".into(),
        };
        let deliver = Command::Use {
            id: [1; 16],
            slot: "admin".into(),
            limit: 255,
        };
        let mut diagnostic = Scope::default();
        let unlock = Command::Authorize {
            id: [1; 16],
            slot: "admin".into(),
            action: Authorization::Unlock,
        };
        diagnostic.authorize(&check).unwrap();
        assert!(diagnostic.authorize(&unlock).is_err());
        assert!(diagnostic.authorize(&deliver).is_err());
        assert!(diagnostic.authorize(&open([1; 16])).is_err());
        assert!(diagnostic
            .authorize(&Command::Begin {
                purpose: Purpose::Backup
            })
            .is_err());

        let confirmed = |purpose| Scope {
            purpose: Some(purpose),
            ..Default::default()
        };
        for purpose in [
            Purpose::Cleanup,
            Purpose::Migrate,
            Purpose::Retire,
            Purpose::Edit,
            Purpose::Rotate,
            Purpose::Restore,
            Purpose::Upgrade,
        ] {
            let mut scope = confirmed(purpose);
            assert!(scope.authorize(&unlock).is_err());
            assert!(scope.authorize(&open([1; 16])).is_err());
            assert!(scope.authorize(&deliver).is_err());
        }
        let mut backup = confirmed(Purpose::Backup);
        backup.authorize(&open([1; 16])).unwrap();
        assert!(backup.authorize(&open([2; 16])).is_err());
        assert!(backup.authorize(&Command::Retire { id: [1; 16] }).is_err());
        let mut export = confirmed(Purpose::Export);
        export.authorize(&open([1; 16])).unwrap();
        assert!(export.authorize(&open([1; 16])).is_err());
        let mut rotation = confirmed(Purpose::Rotate);
        let rekey = |old, id| Command::Rekey {
            old,
            id,
            slot: "admin".into(),
            create: true,
        };
        rotation.authorize(&rekey([1; 16], [2; 16])).unwrap();
        assert!(rotation.authorize(&rekey([3; 16], [2; 16])).is_err());
        assert!(rotation.authorize(&rekey([1; 16], [3; 16])).is_err());
    }
}
