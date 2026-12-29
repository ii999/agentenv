//! The privileged domain is served by the signed helper on macOS. The
//! client can request a single credential or a freshly confirmed operation.
//! Neither the domain key nor its authorization record crosses that channel.
use crate::credential::{CapturedSecret, Secret};
use crate::error::AppError;
use serde::{Deserialize, Serialize};

use super::format::Id;
use super::VaultError;

#[cfg(any(
    target_os = "macos",
    windows,
    all(feature = "test-support", debug_assertions)
))]
mod engine;
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(any(windows, test))]
mod windows_policy;
#[cfg(target_os = "macos")]
pub(crate) use engine::{Engine, Item, Moment, Platform};
#[cfg(windows)]
pub use windows_policy::{HelloStatus, VerificationMethod};

#[cfg(all(feature = "test-support", debug_assertions))]
mod fixture;

#[derive(Debug, Copy, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Purpose {
    Sudo,
    #[cfg(windows)]
    Initialize,
    Backup,
    Export,
    Upgrade,
    Restore,
    Rotate,
    Retire,
    Edit,
    Cleanup,
    Migrate,
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn reason(purpose: Purpose) -> &'static str {
    match purpose {
        Purpose::Sudo => {
            "Authorize the agentenv privileged vault for 24 hours, including lock and sleep."
        }
        #[cfg(windows)]
        Purpose::Initialize => {
            "Create the agentenv vault and verify that you can authorize recovery."
        }
        Purpose::Backup => "Back up every credential in the agentenv vault.",
        Purpose::Export => "Copy an agentenv vault credential to the system keychain.",
        Purpose::Upgrade => "Separate ordinary and privileged credentials in the agentenv vault.",
        Purpose::Restore => "Restore the agentenv vault from an encrypted backup.",
        Purpose::Rotate => "Rotate the agentenv vault master keys.",
        Purpose::Retire => "Permanently retire the master keys of an older agentenv vault.",
        Purpose::Edit => "Change a privileged credential in the agentenv vault.",
        Purpose::Cleanup => {
            "Compare vault credentials before removing their original keychain items."
        }
        Purpose::Migrate => "Migrate credentials into the local agentenv vault.",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Authorization {
    Unlock,
    Renew,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Command {
    Authorize {
        id: Id,
        slot: String,
        action: Authorization,
    },
    Begin {
        purpose: Purpose,
    },
    Use {
        id: Id,
        slot: String,
        limit: u8,
    },
    Check {
        id: Id,
        slot: String,
    },
    Open {
        id: Id,
        slot: String,
    },
    Compare {
        id: Id,
        slot: String,
    },
    Rekey {
        old: Id,
        id: Id,
        slot: String,
        create: bool,
    },
    Seal {
        id: Id,
        slot: String,
        create: bool,
    },
    Status {
        id: Id,
    },
    Lock {
        id: Id,
    },
    Retire {
        id: Id,
    },
}

impl Command {
    #[cfg(any(
        target_os = "macos",
        windows,
        all(feature = "test-support", debug_assertions)
    ))]
    pub(crate) fn payload(&self) -> bool {
        matches!(
            self,
            Self::Use { .. }
                | Self::Authorize { .. }
                | Self::Open { .. }
                | Self::Check { .. }
                | Self::Seal { .. }
                | Self::Compare { .. }
                | Self::Rekey { .. }
        )
    }
}

#[cfg_attr(
    not(any(
        target_os = "macos",
        windows,
        all(feature = "test-support", debug_assertions)
    )),
    expect(
        dead_code,
        reason = "unsupported systems reject the request before a transport can return a reply"
    )
)]
pub(crate) enum Response {
    Done,
    Value(Secret),
    Remaining(u64),
    Compared(bool),
}

pub(crate) trait Transport {
    fn call(&mut self, command: Command, input: Option<&Secret>) -> Result<Response, AppError>;
}

fn connect(_first: &Command) -> Result<Box<dyn Transport>, AppError> {
    #[cfg(all(feature = "test-support", debug_assertions))]
    if let Some(service) = fixture::service() {
        return Ok(service);
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(crate::macos::client::VaultChannel::connect(
            _first,
        )?))
    }
    #[cfg(windows)]
    {
        Ok(Box::new(engine::Engine::new(windows::Native)))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Err(VaultError::IdentityUnavailable.into())
    }
}

fn request(command: Command, input: Option<&Secret>) -> Result<Response, AppError> {
    connect(&command)?.call(command, input)
}

pub(super) fn authorize(
    id: Id,
    slot: &str,
    sealed: &Secret,
    action: Authorization,
) -> Result<u64, AppError> {
    match request(
        Command::Authorize {
            id,
            slot: slot.into(),
            action,
        },
        Some(sealed),
    )? {
        Response::Remaining(seconds) if seconds > 0 => Ok(seconds),
        _ => Err(VaultError::Denied.into()),
    }
}

pub(crate) fn use_slot(
    id: Id,
    slot: &str,
    value: &Secret,
    limit: usize,
) -> Result<Secret, AppError> {
    match request(
        Command::Use {
            id,
            slot: slot.into(),
            limit: u8::try_from(limit).map_err(|_| VaultError::InvalidAuthentication)?,
        },
        Some(value),
    )? {
        Response::Value(value) => Ok(value),
        _ => Err(VaultError::Denied.into()),
    }
}

/// Verify several slots from one generation in one diagnostic session.
/// This keeps the privileged key inside the helper for the whole operation.
#[derive(Default)]
pub(super) struct Verifier(Option<Box<dyn Transport>>);

impl Verifier {
    pub(super) fn check(&mut self, id: Id, slot: &str, value: &Secret) -> Result<(), AppError> {
        let command = Command::Check {
            id,
            slot: slot.into(),
        };
        let mut channel = match self.0.take() {
            Some(channel) => channel,
            None => connect(&command)?,
        };
        expect_done(channel.call(command, Some(value))?)?;
        self.0 = Some(channel);
        Ok(())
    }

    pub(super) fn remaining(self, id: Id) -> Result<u64, AppError> {
        let Some(mut channel) = self.0 else {
            return Ok(0);
        };
        match channel.call(Command::Status { id }, None)? {
            Response::Remaining(seconds) => Ok(seconds),
            _ => Err(VaultError::Denied.into()),
        }
    }
}

pub(crate) fn lock(id: Id) -> Result<(), AppError> {
    expect_done(request(Command::Lock { id }, None)?)
}

fn expect_done(reply: Response) -> Result<(), AppError> {
    match reply {
        Response::Done => Ok(()),
        _ => Err(VaultError::Denied.into()),
    }
}

/// One authorization bound to one short-lived helper invocation. The client
/// drops it at the end of the administrative command, including on error.
pub(crate) struct Admin(Box<dyn Transport>);

impl Admin {
    pub(crate) fn confirm(purpose: Purpose) -> Result<Self, AppError> {
        let command = Command::Begin { purpose };
        let mut channel = connect(&command)?;
        expect_done(channel.call(command, None)?)?;
        Ok(Self(channel))
    }

    pub(crate) fn open(&mut self, id: Id, slot: &str, sealed: &Secret) -> Result<Secret, AppError> {
        match self.0.call(
            Command::Open {
                id,
                slot: slot.into(),
            },
            Some(sealed),
        )? {
            Response::Value(secret) => Ok(secret),
            _ => Err(VaultError::Denied.into()),
        }
    }

    pub(super) fn matches(
        &mut self,
        id: Id,
        slot: &str,
        sealed: &Secret,
        expected: &Secret,
    ) -> Result<bool, AppError> {
        // The first field is Base64url. A newline unambiguously separates it
        // from the supplied credential, even for an invalid multi-line input.
        let mut pair = Vec::with_capacity(sealed.as_str().len() + 1 + expected.as_str().len());
        pair.extend_from_slice(sealed.as_str().as_bytes());
        pair.push(b'\n');
        pair.extend_from_slice(expected.as_str().as_bytes());
        let payload = CapturedSecret::new(pair)
            .into_secret()
            .map_err(|_| VaultError::Integrity)?;
        match self.0.call(
            Command::Compare {
                id,
                slot: slot.into(),
            },
            Some(&payload),
        )? {
            Response::Compared(same) => Ok(same),
            _ => Err(VaultError::Denied.into()),
        }
    }

    pub(super) fn rekey(
        &mut self,
        old: Id,
        id: Id,
        slot: &str,
        sealed: &Secret,
        create: bool,
    ) -> Result<Secret, AppError> {
        match self.0.call(
            Command::Rekey {
                old,
                id,
                slot: slot.into(),
                create,
            },
            Some(sealed),
        )? {
            Response::Value(ciphertext) => Ok(ciphertext),
            _ => Err(VaultError::Denied.into()),
        }
    }

    pub(crate) fn seal(
        &mut self,
        id: Id,
        slot: &str,
        value: &Secret,
        create: bool,
    ) -> Result<Secret, AppError> {
        match self.0.call(
            Command::Seal {
                id,
                slot: slot.into(),
                create,
            },
            Some(value),
        )? {
            Response::Value(ciphertext) => Ok(ciphertext),
            _ => Err(VaultError::Denied.into()),
        }
    }

    pub(crate) fn retire(&mut self, id: Id) -> Result<(), AppError> {
        expect_done(self.0.call(Command::Retire { id }, None)?)
    }
}
