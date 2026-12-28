//! Versioned authenticated envelopes for the live vault and portable backups.
//! The encrypted index contains lengths and selectors, never credential
//! strings. Values follow as raw UTF-8 in the same authenticated message.

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{aead::AeadInPlace, KeyInit, XChaCha20Poly1305};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::{Entry, Origin, Records, Stored, VaultError};
use crate::config::model::is_valid_credential_name;
use crate::credential::{CapturedSecret, Secret};
use crate::error::AppError;

pub(super) type Key = Zeroizing<[u8; 32]>;
pub(super) type Id = [u8; 16];

const LIVE: &[u8; 8] = b"AEVAULT\x02";
const BACKUP: &[u8; 8] = b"AEBACKU\x02";
const LEGACY: &[u8; 8] = b"AEVAULT\x01";
const OLD_BACKUP: &[u8; 8] = b"AEBACKU\x01";
const PREFIX: usize = 8 + 16;
const NONCE: usize = 24;
const TAG: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Live,
    Backup,
    Legacy,
    OldBackup,
}

impl Kind {
    fn magic(self) -> &'static [u8; 8] {
        match self {
            Self::Live => LIVE,
            Self::Backup => BACKUP,
            Self::Legacy => LEGACY,
            Self::OldBackup => OLD_BACKUP,
        }
    }
    pub fn portable(self) -> bool {
        matches!(self, Self::Backup | Self::OldBackup)
    }
    pub fn legacy(self) -> bool {
        matches!(self, Self::Legacy | Self::OldBackup)
    }
}

pub(super) fn random<const SIZE: usize>() -> Result<[u8; SIZE], AppError> {
    let mut bytes = [0; SIZE];
    getrandom::fill(&mut bytes).map_err(|_| VaultError::Random)?;
    Ok(bytes)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexEntry {
    slot: String,
    length: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    privileged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<Origin>,
}

fn encode(records: &Records, kind: Kind) -> Result<Zeroizing<Vec<u8>>, AppError> {
    let index: Vec<_> = records
        .iter()
        .map(|(slot, entry)| IndexEntry {
            slot: slot.clone(),
            length: entry.value.encoded().as_str().len(),
            privileged: entry.value.privileged(),
            // A backup from another machine grants no authority to delete items here.
            source: if kind.portable() {
                None
            } else {
                entry.source.clone()
            },
        })
        .collect();
    let length: usize = index.iter().map(|row| row.length).sum();
    let index = serde_json::to_vec(&index).map_err(|_| VaultError::Format)?;
    // Reserve the authentication tag too so that sealing cannot reallocate
    // a buffer previously containing plaintext.
    let mut body = Zeroizing::new(Vec::with_capacity(8 + index.len() + length + TAG));
    body.extend_from_slice(&(index.len() as u64).to_le_bytes());
    body.extend_from_slice(&index);
    for entry in records.values() {
        body.extend_from_slice(entry.value.encoded().as_str().as_bytes());
    }
    Ok(body)
}

fn decode(body: &[u8], kind: Kind) -> Option<Records> {
    let (length, body) = body.split_first_chunk::<8>()?;
    let length = usize::try_from(u64::from_le_bytes(*length)).ok()?;
    let (index, mut payload) = body.split_at_checked(length)?;
    let rows: Vec<IndexEntry> = serde_json::from_slice(index).ok()?;
    let mut records = Records::new();
    for row in rows {
        if !is_valid_credential_name(&row.slot)
            || records.contains_key(&row.slot)
            || (row.privileged && kind.legacy())
            || row
                .source
                .as_ref()
                .is_some_and(|source| kind.portable() || !source.is_valid())
        {
            return None;
        }
        let (bytes, rest) = payload.split_at_checked(row.length)?;
        let value = CapturedSecret::new(bytes.to_vec()).into_secret().ok()?;
        records.insert(
            row.slot,
            Entry {
                value: if row.privileged {
                    Stored::Protected(value)
                } else {
                    Stored::Ordinary(value)
                },
                source: row.source,
            },
        );
        payload = rest;
    }
    payload.is_empty().then_some(records)
}

pub(super) struct Envelope {
    kind: Kind,
    prefix: [u8; PREFIX],
    nonce: [u8; NONCE],
    sealed: Zeroizing<Vec<u8>>,
}

impl Envelope {
    pub fn classify(file: &[u8]) -> Result<Kind, AppError> {
        [Kind::Live, Kind::Backup, Kind::Legacy, Kind::OldBackup]
            .into_iter()
            .find(|kind| file.starts_with(kind.magic()))
            .ok_or(VaultError::Format.into())
    }

    pub fn parse(file: &[u8], kind: Kind) -> Result<Self, AppError> {
        let magic = kind.magic();
        if !file.starts_with(magic) || file.len() < PREFIX + NONCE + TAG {
            return Err(VaultError::Format.into());
        }
        let mut prefix = [0; PREFIX];
        prefix.copy_from_slice(&file[..PREFIX]);
        let mut nonce = [0; NONCE];
        nonce.copy_from_slice(&file[PREFIX..PREFIX + NONCE]);
        Ok(Self {
            kind,
            prefix,
            nonce,
            sealed: Zeroizing::new(file[PREFIX + NONCE..].to_vec()),
        })
    }

    pub fn id(&self) -> Id {
        self.prefix[LIVE.len()..]
            .try_into()
            .expect("fixed size vault identifier")
    }

    pub fn open(mut self, key: &Key) -> Result<Records, AppError> {
        let cipher = XChaCha20Poly1305::new((&**key).into());
        cipher
            .decrypt_in_place((&self.nonce).into(), &self.prefix, &mut *self.sealed)
            .map_err(|_| {
                if self.kind.portable() {
                    VaultError::Backup
                } else {
                    VaultError::Integrity
                }
            })?;
        decode(&self.sealed, self.kind).ok_or_else(|| VaultError::Format.into())
    }
}

pub(super) fn seal(records: &Records, id: Id, key: &Key, kind: Kind) -> Result<Vec<u8>, AppError> {
    let mut body = encode(records, kind)?;
    let mut bytes = Vec::with_capacity(PREFIX + NONCE + body.len() + TAG);
    bytes.extend_from_slice(kind.magic());
    bytes.extend_from_slice(&id);
    let nonce = random::<NONCE>()?;
    XChaCha20Poly1305::new((&**key).into())
        .encrypt_in_place((&nonce).into(), &bytes, &mut *body)
        .map_err(|_| VaultError::Seal)?;
    bytes.extend_from_slice(&nonce);
    bytes.extend_from_slice(&body);
    Ok(bytes)
}

pub(super) fn backup_key(passphrase: &[u8], salt: &Id) -> Result<Key, AppError> {
    if passphrase.is_empty() {
        return Err(AppError::Usage(
            "enter a non-empty backup passphrase".into(),
        ));
    }
    // RFC 9106's second recommended Argon2id profile. Version 1 fixes the
    // parameters so an untrusted archive cannot request arbitrary resources.
    let params = Params::new(64 * 1024, 3, 4, Some(32)).map_err(|_| VaultError::Derive)?;
    let mut key = Zeroizing::new([0; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(passphrase, salt, &mut key[..])
        .map_err(|_| VaultError::Derive)?;
    Ok(key)
}

/// Inner records bind the key generation, purpose and slot. A valid payload
/// for one name cannot be presented under another name, even by a holder
/// of the ordinary vault key. The reserved grant label is not a slot name.
pub(super) fn protect(
    key: &Key,
    id: &Id,
    label: &str,
    plaintext: &[u8],
) -> Result<Secret, AppError> {
    let nonce = random::<NONCE>()?;
    let mut buffer = Zeroizing::new(Vec::with_capacity(plaintext.len() + TAG));
    buffer.extend_from_slice(plaintext);
    let aad = inner_context(id, label);
    XChaCha20Poly1305::new((&**key).into())
        .encrypt_in_place((&nonce).into(), &aad, &mut *buffer)
        .map_err(|_| VaultError::Seal)?;
    let mut bytes = nonce.to_vec();
    bytes.extend_from_slice(&buffer);
    CapturedSecret::new(data_encoding::BASE64URL_NOPAD.encode(&bytes).into_bytes())
        .into_secret()
        .map_err(|_| VaultError::Seal.into())
}

pub(super) fn unprotect(
    key: &Key,
    id: &Id,
    label: &str,
    sealed: &Secret,
) -> Result<Zeroizing<Vec<u8>>, AppError> {
    let data = data_encoding::BASE64URL_NOPAD
        .decode(sealed.as_str().as_bytes())
        .map_err(|_| VaultError::Integrity)?;
    let (nonce, ciphertext) = data
        .split_first_chunk::<NONCE>()
        .ok_or(VaultError::Integrity)?;
    let mut body = Zeroizing::new(ciphertext.to_vec());
    XChaCha20Poly1305::new((&**key).into())
        .decrypt_in_place(nonce.into(), &inner_context(id, label), &mut *body)
        .map_err(|_| VaultError::Integrity)?;
    Ok(body)
}

fn inner_context(id: &Id, label: &str) -> Vec<u8> {
    let mut context = b"agentenv-privileged\x02".to_vec();
    context.extend_from_slice(id);
    context.extend_from_slice(label.as_bytes());
    context
}

/// Check the recovered value before accepting a new protected slot in
/// either the live vault or a portable archive.
pub(super) fn seal_slot(
    key: &Key,
    id: &Id,
    slot: &str,
    value: &Secret,
) -> Result<Secret, AppError> {
    let encrypted = protect(key, id, slot, value.as_str().as_bytes())?;
    if open_slot(key, id, slot, &encrypted)?.as_str() != value.as_str() {
        return Err(VaultError::Integrity.into());
    }
    Ok(encrypted)
}

pub(super) fn open_slot(
    key: &Key,
    id: &Id,
    slot: &str,
    sealed: &Secret,
) -> Result<Secret, AppError> {
    let mut bytes = unprotect(key, id, slot, sealed)?;
    let value = CapturedSecret::new(std::mem::take(&mut *bytes))
        .into_secret()
        .map_err(|_| VaultError::Integrity)?;
    value
        .validate_authentication(255)
        .map_err(|_| VaultError::InvalidAuthentication)?;
    Ok(value)
}
