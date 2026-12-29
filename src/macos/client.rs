//! Secret-safe calls to the verified, persistent native credential helper.

use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use crate::credential::{
    KeychainFailure, KeychainOperation, KeychainReason, Secret, StoredDeletion,
};

use super::installation::{self, InstalledHelper};
use super::native::{Diagnostic, UnlockReport};
use super::protocol::{self, Reply, ReplyFrame, Request};

struct Helper(Child);

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn operation_of(request: &Request) -> KeychainOperation {
    match request {
        Request::Read { .. } | Request::Vault { .. } => KeychainOperation::Read,
        Request::Store { .. } | Request::Create { .. } => KeychainOperation::Store,
        Request::Status => KeychainOperation::Status,
        Request::Unlock => KeychainOperation::Unlock,
        Request::Delete { .. } => KeychainOperation::Delete,
        #[cfg(all(feature = "test-support", debug_assertions))]
        Request::DeleteFixture { .. } => KeychainOperation::Store,
    }
}

/// Verifies the installed helper and holds the shared installation lock for
/// the caller's exchange.
fn acquire() -> Result<InstalledHelper, KeychainFailure> {
    installation::installed_helper().map_err(|_| {
        let exists = installation::state_directory()
            .map(|directory| installation::has_installation(&directory))
            .unwrap_or(false);
        KeychainFailure::new(
            if exists {
                KeychainReason::HelperInvalid
            } else {
                KeychainReason::HelperMissing
            },
            KeychainOperation::Connect,
        )
    })
}

fn exchange(request: Request, secret: Option<&Secret>) -> Result<ReplyFrame, KeychainFailure> {
    exchange_with(acquire()?, request, secret)
}

fn launch(
    installed: &InstalledHelper,
    operation: KeychainOperation,
) -> Result<(Helper, UnixStream), KeychainFailure> {
    let failed = || KeychainFailure::new(KeychainReason::Transport, operation);
    let (parent, child) = UnixStream::pair().map_err(|_| failed())?;
    parent
        .set_read_timeout(Some(Duration::from_secs(300)))
        .map_err(|_| failed())?;
    parent
        .set_write_timeout(Some(Duration::from_secs(300)))
        .map_err(|_| failed())?;
    let descriptor = child.as_raw_fd();
    let mut command = Command::new(&installed.path);
    command
        .arg("--serve")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for name in [
        "HOME",
        "USER",
        "LOGNAME",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "__CF_USER_TEXT_ENCODING",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    #[cfg(all(feature = "test-support", debug_assertions))]
    for name in [
        "AGENTENV_TEST_NATIVE_KEYCHAIN",
        "AGENTENV_TEST_KEYCHAIN_NO_UI",
        "AGENTENV_TEST_KEYCHAIN_DROP_STORE_REPLY",
        "AGENTENV_TEST_VAULT_AUTH",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    unsafe {
        command.pre_exec(move || {
            if descriptor != 3 && libc::dup2(descriptor, 3) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(3, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let helper = Helper(command.spawn().map_err(|_| failed())?);
    drop(child);
    Ok((helper, parent))
}

fn exchange_with(
    installed: InstalledHelper,
    request: Request,
    secret: Option<&Secret>,
) -> Result<ReplyFrame, KeychainFailure> {
    let operation = operation_of(&request);
    let (mut helper, mut parent) = launch(&installed, operation)?;
    let incomplete = || {
        KeychainFailure::new(
            match request {
                Request::Store { .. } | Request::Create { .. } => KeychainReason::StoreUnconfirmed,
                Request::Delete { .. } => KeychainReason::DeleteUnconfirmed,
                _ => KeychainReason::Transport,
            },
            operation,
        )
    };
    protocol::write_request(&mut parent, &request, secret).map_err(|_| incomplete())?;
    let response = protocol::read_reply(&mut parent).map_err(|_| incomplete())?;
    let status = helper.0.wait().map_err(|_| incomplete())?;
    if !status.success() {
        return Err(incomplete());
    }
    if let Reply::Failed { error } = response.metadata {
        return Err(error);
    }
    Ok(response)
}

pub(crate) fn read(service: &str, account: &str) -> Result<Secret, KeychainFailure> {
    let response = exchange(
        Request::Read {
            service: service.into(),
            account: account.into(),
        },
        None,
    )?;
    match (response.metadata, response.secret) {
        (Reply::Read, Some(secret)) => Ok(secret),
        _ => Err(KeychainFailure::new(
            KeychainReason::Transport,
            KeychainOperation::Read,
        )),
    }
}

pub(crate) fn store(service: &str, account: &str, secret: &Secret) -> Result<(), KeychainFailure> {
    let response = exchange(
        Request::Store {
            service: service.into(),
            account: account.into(),
        },
        Some(secret),
    )?;
    match response.metadata {
        Reply::Stored => Ok(()),
        _ => Err(KeychainFailure::new(
            KeychainReason::StoreUnconfirmed,
            KeychainOperation::Store,
        )),
    }
}

/// Older helpers close the transport on unknown operations. Reject a
/// request they do not support before sending any payload.
fn require_revision(
    minimum: u32,
    operation: KeychainOperation,
) -> Result<InstalledHelper, KeychainFailure> {
    let installed = acquire()?;
    let revision = installation::helper_revision(&installed.path).map_err(|_| {
        KeychainFailure::new(KeychainReason::HelperInvalid, KeychainOperation::Connect)
    })?;
    if revision < minimum {
        return Err(KeychainFailure::new(
            KeychainReason::HelperOutdated,
            operation,
        ));
    }
    Ok(installed)
}

pub(crate) fn create(
    service: &str,
    account: &str,
    secret: &Secret,
) -> Result<bool, KeychainFailure> {
    let installed = require_revision(protocol::CREATE_REVISION, KeychainOperation::Store)?;
    let response = exchange_with(
        installed,
        Request::Create {
            service: service.into(),
            account: account.into(),
        },
        Some(secret),
    )?;
    match response.metadata {
        Reply::Stored => Ok(true),
        Reply::Occupied => Ok(false),
        _ => Err(KeychainFailure::new(
            KeychainReason::StoreUnconfirmed,
            KeychainOperation::Store,
        )),
    }
}

pub(crate) fn delete(service: &str, account: &str) -> Result<StoredDeletion, KeychainFailure> {
    let installed = require_revision(protocol::DELETE_REVISION, KeychainOperation::Delete)?;
    let response = exchange_with(
        installed,
        Request::Delete {
            service: service.into(),
            account: account.into(),
        },
        None,
    )?;
    match response.metadata {
        Reply::Deleted { found: true } => Ok(StoredDeletion::Deleted),
        Reply::Deleted { found: false } => Ok(StoredDeletion::Absent),
        _ => Err(KeychainFailure::new(
            KeychainReason::DeleteUnconfirmed,
            KeychainOperation::Delete,
        )),
    }
}

pub fn status() -> Result<Diagnostic, KeychainFailure> {
    let response = exchange(Request::Status, None)?;
    match response.metadata {
        Reply::Inspected { state } => Ok(state),
        _ => Err(KeychainFailure::new(
            KeychainReason::Transport,
            KeychainOperation::Status,
        )),
    }
}

pub fn unlock() -> Result<UnlockReport, KeychainFailure> {
    let response = exchange(Request::Unlock, None)?;
    match response.metadata {
        Reply::Unlocked { report } => Ok(report),
        _ => Err(KeychainFailure::new(
            KeychainReason::Transport,
            KeychainOperation::Unlock,
        )),
    }
}

#[cfg(all(feature = "test-support", debug_assertions))]
pub fn delete_fixture(service: &str, account: &str) -> Result<(), KeychainFailure> {
    let response = exchange(
        Request::DeleteFixture {
            service: service.into(),
            account: account.into(),
        },
        None,
    )?;
    match response.metadata {
        Reply::FixtureDeleted => Ok(()),
        _ => Err(KeychainFailure::new(
            KeychainReason::Transport,
            KeychainOperation::Store,
        )),
    }
}

use crate::credential::vault::{privilege, VaultError};
use crate::error::AppError;

pub(crate) struct VaultChannel {
    stream: UnixStream,
    _child: Helper,
    _installation: InstalledHelper,
}

impl VaultChannel {
    pub(crate) fn connect(first: &privilege::Command) -> Result<Self, AppError> {
        let minimum = match first {
            privilege::Command::Authorize { .. } => protocol::VAULT_UNLOCK_REVISION,
            _ => protocol::VAULT_REVISION,
        };
        let installed = require_revision(minimum, KeychainOperation::Connect).map_err(|error| {
            if error.reason == KeychainReason::HelperOutdated {
                AppError::Vault(VaultError::HelperOutdated)
            } else {
                AppError::Keychain(error)
            }
        })?;
        let (child, stream) =
            launch(&installed, KeychainOperation::Connect).map_err(AppError::Keychain)?;
        Ok(Self {
            stream,
            _child: child,
            _installation: installed,
        })
    }
}

impl privilege::Transport for VaultChannel {
    fn call(
        &mut self,
        request: privilege::Command,
        input: Option<&Secret>,
    ) -> Result<privilege::Response, AppError> {
        let failed = |_| {
            AppError::Keychain(KeychainFailure::new(
                KeychainReason::Transport,
                KeychainOperation::Connect,
            ))
        };
        protocol::write_request(&mut self.stream, &Request::Vault { request }, input)
            .map_err(failed)?;
        let response = protocol::read_reply(&mut self.stream).map_err(failed)?;
        match response.metadata {
            Reply::VaultDone => Ok(privilege::Response::Done),
            Reply::VaultCompared { same } => Ok(privilege::Response::Compared(same)),
            Reply::Read => Ok(privilege::Response::Value(
                response.secret.ok_or(VaultError::Denied)?,
            )),
            Reply::VaultRemaining { seconds } => Ok(privilege::Response::Remaining(seconds)),
            Reply::VaultFailed { error } => Err(error.into()),
            Reply::Failed { error } => Err(AppError::Keychain(error)),
            _ => Err(VaultError::Denied.into()),
        }
    }
}
