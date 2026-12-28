//! Only compiled into debug test executables using an isolated file store.
use std::env;
use std::io::Write;

use data_encoding::HEXLOWER;

use super::engine::{Engine, Item, Moment, Platform};
use super::{Id, Purpose, Transport, VaultError};
use crate::credential::{test_store::TestStore, Secret};
use crate::error::AppError;

pub(super) fn service() -> Option<Box<dyn Transport>> {
    let store = TestStore::from_environment()?;
    Some(Box::new(Engine::new(Fixture(store))))
}

struct Fixture(TestStore);

impl Item {
    fn fixture_name(self) -> &'static str {
        match self {
            Self::Key => "test-vault-privileged-key",
            Self::Grant => "test-vault-grant",
        }
    }
}

impl Platform for Fixture {
    fn authenticate(&mut self, purpose: Purpose) -> Result<(), AppError> {
        if let Some(path) = env::var_os("AGENTENV_TEST_VAULT_PROMPTS") {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut file| writeln!(file, "{purpose:?}"))
                .map_err(|_| VaultError::Storage)?;
        }
        match env::var("AGENTENV_TEST_VAULT_AUTH").as_deref() {
            Ok("allow") => Ok(()),
            Ok("owner") if purpose != Purpose::Sudo => Ok(()),
            Ok("cancel") => Err(VaultError::Cancelled.into()),
            Ok("locked") => Err(VaultError::TouchIdLocked.into()),
            _ if purpose == Purpose::Sudo => Err(VaultError::TouchIdUnavailable.into()),
            _ => Err(VaultError::IdentityUnavailable.into()),
        }
    }

    fn moment(&self) -> Result<Moment, AppError> {
        let seconds = env::var("AGENTENV_TEST_VAULT_SECONDS").unwrap_or_else(|_| "1".into());
        let boot = env::var("AGENTENV_TEST_VAULT_BOOT").unwrap_or_else(|_| "1".into());
        Ok(Moment {
            boot: [boot.parse().map_err(|_| VaultError::Clock)?; 16],
            user: 501,
            nanos: seconds
                .parse::<u64>()
                .ok()
                .and_then(|s| s.checked_mul(1_000_000_000))
                .ok_or(VaultError::Clock)?,
        })
    }

    fn read(&mut self, id: Id, item: Item) -> Result<Option<Secret>, AppError> {
        // Simulate a platform key becoming unreadable immediately after
        // publication. The old generation remains available for rollback.
        if let Some(baseline) = env::var_os("AGENTENV_TEST_VAULT_REQUIRE_ACTIVE_FILE") {
            let (active, _) = super::super::location()?;
            let read = |path| std::fs::read(path).map_err(|_| VaultError::Storage);
            if item == Item::Key && read(active)? != read(baseline.into())? {
                return Ok(None);
            }
        }
        self.0.read(item.fixture_name(), &HEXLOWER.encode(&id))
    }

    fn save(&mut self, id: Id, item: Item, data: &Secret) -> Result<(), AppError> {
        self.0
            .write(item.fixture_name(), &HEXLOWER.encode(&id), data)
    }

    fn remove(&mut self, id: Id, item: Item) -> Result<(), AppError> {
        self.0
            .delete(item.fixture_name(), &HEXLOWER.encode(&id))
            .map(|_| ())
    }
}
