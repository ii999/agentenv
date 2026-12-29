//! Request and response frames on a private inherited local socket.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::credential::{CapturedSecret, KeychainFailure, Secret};

use super::native::{Diagnostic, UnlockReport};

/// Version of the helper frame format and its receipt. Raise it only for a
/// change an installed helper cannot handle: every credential operation
/// refuses a helper whose receipt records another protocol.
pub const VERSION: u32 = 1;
/// Revision of the helper's operations within [`VERSION`]. Revision 1 serves
/// read, store, status, and unlock. Revision 2 adds delete and revision 3
/// adds create-only migration. Revision 4 adds privileged vault operations.
/// Revision 5 adds explicit privileged vault unlock and renewal.
/// An installed helper with a lower revision keeps serving the operations
/// it has. The client refuses newer operations before sending them. Keep a
/// literal revision here because release checks read it from the source.
pub const REVISION: u32 = 5;
pub const VAULT_UNLOCK_REVISION: u32 = 5;
/// The first revision that supports privileged vault operations.
pub const VAULT_REVISION: u32 = 4;
/// The first revision that can store without replacing an existing item.
pub const CREATE_REVISION: u32 = 3;
/// The first revision that serves [`Request::Delete`].
pub const DELETE_REVISION: u32 = 2;
/// The `--identity` line. It stays fixed for a protocol: released updaters
/// compare a downloaded helper's identity byte for byte.
pub const IDENTITY: &str = "agentenv-keychain-helper 1";
const MAGIC: &[u8; 5] = b"AEKC\x01";
const REPLY_LIMIT: usize = 64 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Request {
    Vault {
        request: crate::credential::vault::privilege::Command,
    },
    Read {
        service: String,
        account: String,
    },
    Store {
        service: String,
        account: String,
    },
    /// Requires a helper of at least [`CREATE_REVISION`].
    Create {
        service: String,
        account: String,
    },
    Status,
    Unlock,
    /// Requires a helper of at least [`DELETE_REVISION`].
    Delete {
        service: String,
        account: String,
    },
    #[cfg(all(feature = "test-support", debug_assertions))]
    DeleteFixture {
        service: String,
        account: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Reply {
    VaultDone,
    VaultCompared {
        same: bool,
    },
    VaultRemaining {
        seconds: u64,
    },
    VaultFailed {
        error: crate::credential::vault::VaultError,
    },
    Read,
    Stored,
    Occupied,
    Inspected {
        state: Diagnostic,
    },
    Unlocked {
        report: UnlockReport,
    },
    /// `found` is false when no item matched, which is not a failure.
    Deleted {
        found: bool,
    },
    Failed {
        error: KeychainFailure,
    },
    #[cfg(all(feature = "test-support", debug_assertions))]
    FixtureDeleted,
}

pub(crate) struct RequestFrame {
    pub metadata: Request,
    pub secret: Option<Secret>,
}

/// The revision a helper reports for `--revision`, given its exit code and
/// output. A revision 1 helper refuses the argument with exit code 1 and no
/// standard output; anything else unexpected is `None`.
pub(crate) fn reported_revision(code: Option<i32>, stdout: &[u8]) -> Option<u32> {
    match code {
        Some(1) if stdout.is_empty() => Some(1),
        Some(0) => {
            let line = std::str::from_utf8(stdout).ok()?.strip_suffix('\n')?;
            if line.is_empty() || line.starts_with('0') || !line.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            line.parse::<u32>().ok().filter(|revision| *revision >= 2)
        }
        _ => None,
    }
}

pub(crate) struct ReplyFrame {
    pub metadata: Reply,
    pub secret: Option<Secret>,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid credential helper message",
    )
}

fn write_bytes(output: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let length = u32::try_from(bytes.len()).map_err(|_| invalid())?;
    output.write_all(&length.to_be_bytes())?;
    output.write_all(bytes)
}

fn read_bytes(input: &mut impl Read, limit: usize) -> io::Result<Zeroizing<Vec<u8>>> {
    let mut length = [0; 4];
    input.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > limit {
        return Err(invalid());
    }
    let mut bytes = Zeroizing::new(Vec::new());
    bytes.try_reserve_exact(length).map_err(|_| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            "credential message allocation failed",
        )
    })?;
    bytes.resize(length, 0);
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn check_magic(input: &mut impl Read) -> io::Result<()> {
    let mut magic = [0; 5];
    input.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid());
    }
    Ok(())
}

fn has_payload(metadata: &Request) -> bool {
    match metadata {
        Request::Vault { request } => request.payload(),
        other => matches!(other, Request::Store { .. } | Request::Create { .. }),
    }
}

pub(crate) fn write_request(
    output: &mut impl Write,
    metadata: &Request,
    secret: Option<&Secret>,
) -> io::Result<()> {
    if has_payload(metadata) != secret.is_some() {
        return Err(invalid());
    }
    let encoded = serde_json::to_vec(metadata).map_err(|_| invalid())?;
    output.write_all(MAGIC)?;
    write_bytes(output, &encoded)?;
    write_bytes(
        output,
        secret.map_or(&[], |value| value.as_str().as_bytes()),
    )?;
    output.flush()
}

pub(crate) fn read_request(input: &mut impl Read) -> io::Result<RequestFrame> {
    check_magic(input)?;
    // Keychain's string and data lengths are UInt32. The private same-user
    // transport preserves that boundary instead of narrowing supported values.
    let encoded = read_bytes(input, u32::MAX as usize)?;
    let metadata: Request = serde_json::from_slice(&encoded).map_err(|_| invalid())?;
    let bytes = read_bytes(input, u32::MAX as usize)?;
    let secret = if has_payload(&metadata) {
        Some(
            CapturedSecret::new(bytes.to_vec())
                .into_secret()
                .map_err(|_| invalid())?,
        )
    } else if bytes.is_empty() {
        None
    } else {
        return Err(invalid());
    };
    Ok(RequestFrame { metadata, secret })
}

pub(crate) fn write_reply(output: &mut impl Write, frame: &ReplyFrame) -> io::Result<()> {
    if matches!(frame.metadata, Reply::Read) != frame.secret.is_some() {
        return Err(invalid());
    }
    let encoded = serde_json::to_vec(&frame.metadata).map_err(|_| invalid())?;
    output.write_all(MAGIC)?;
    write_bytes(output, &encoded)?;
    write_bytes(
        output,
        frame
            .secret
            .as_ref()
            .map_or(&[], |value| value.as_str().as_bytes()),
    )?;
    output.flush()
}

pub(crate) fn read_reply(input: &mut impl Read) -> io::Result<ReplyFrame> {
    check_magic(input)?;
    let encoded = read_bytes(input, REPLY_LIMIT)?;
    let metadata: Reply = serde_json::from_slice(&encoded).map_err(|_| invalid())?;
    let bytes = read_bytes(input, u32::MAX as usize)?;
    let secret = if matches!(metadata, Reply::Read) {
        Some(
            CapturedSecret::new(bytes.to_vec())
                .into_secret()
                .map_err(|_| invalid())?,
        )
    } else if bytes.is_empty() {
        None
    } else {
        return Err(invalid());
    };
    Ok(ReplyFrame { metadata, secret })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_channel_preserves_long_unicode_and_multiline_credentials() {
        let value = format!("  密钥-🙂\r\n{}\n", "x".repeat(20_000));
        let secret = CapturedSecret::new(value.as_bytes().to_vec())
            .into_secret()
            .unwrap();
        let mut request = Vec::new();
        write_request(
            &mut request,
            &Request::Store {
                service: "service".into(),
                account: "account".into(),
            },
            Some(&secret),
        )
        .unwrap();
        let received = read_request(&mut request.as_slice()).unwrap();
        assert_eq!(received.secret.unwrap().as_str(), value);
        let mut response = Vec::new();
        write_reply(
            &mut response,
            &ReplyFrame {
                metadata: Reply::Read,
                secret: Some(secret),
            },
        )
        .unwrap();
        assert_eq!(
            read_reply(&mut response.as_slice())
                .unwrap()
                .secret
                .unwrap()
                .as_str(),
            value
        );
    }

    #[test]
    fn reported_revision_recognizes_legacy_refusals_and_current_helpers() {
        assert_eq!(reported_revision(Some(1), b""), Some(1));
        assert_eq!(
            reported_revision(Some(0), format!("{REVISION}\n").as_bytes()),
            Some(REVISION)
        );
        for (code, stdout) in [
            (Some(1), &b"1\n"[..]),
            (Some(4), b""),
            (None, b""),
            (Some(0), b"2"),
            (Some(0), b"1\n"),
            (Some(0), b"02\n"),
            (Some(0), b"\n"),
            (Some(0), b"2 extra\n"),
        ] {
            assert_eq!(reported_revision(code, stdout), None, "{code:?} {stdout:?}");
        }
    }

    #[test]
    fn metadata_only_responses_refuse_secret_payloads() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        write_bytes(&mut bytes, br#"{"status":"stored"}"#).unwrap();
        write_bytes(&mut bytes, b"synthetic-unexpected-data").unwrap();
        assert!(read_reply(&mut bytes.as_slice()).is_err());
    }
}
