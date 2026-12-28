//! Vault transitions own the config lock before acquiring the vault lock.
//! Publish a verified copy before changing a binding. A failed publication
//! may leave an unreferenced copy, but never removes the source.

use super::{lifecycle::ExpiryEdit, read_current, string_item, LoadedDocument};
use crate::config::{Config, CredentialDef, Provider};
use crate::credential::{
    self,
    vault::{
        privilege::{Admin, Purpose},
        Origin, Vault, VaultError,
    },
    Secret, StoredDeletion,
};
use crate::error::AppError;
use std::collections::{BTreeMap, BTreeSet};

/// Hold the configuration lock before the vault lock when a legacy file
/// needs usage information from the active configuration. An absent config
/// is also a snapshot, so creating one mid-operation forces a new review.
pub(crate) struct BindingFile {
    path: std::path::PathBuf,
    original: Option<String>,
    _lock: Option<super::ConfigWriteLock>,
}

impl BindingFile {
    pub(crate) fn load(
        env: &impl Fn(&str) -> Option<String>,
        preview: bool,
    ) -> Result<(Self, Option<Config>), AppError> {
        let path = crate::config::locate::resolve_path(None, env)?;
        if matches!(std::fs::symlink_metadata(&path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok((
                Self {
                    path,
                    original: None,
                    _lock: None,
                },
                None,
            ));
        }
        let target = super::resolve_existing_target(&path)?;
        let lock = if preview {
            None
        } else {
            Some(super::ConfigWriteLock::acquire(&target)?)
        };
        let original = read_current(&target)?;
        let root = crate::config::parse_config(&target, &original)?;
        let config = crate::config::validate::decode(&root).map_err(AppError::Config)?;
        Ok((
            Self {
                path,
                original: Some(original),
                _lock: lock,
            },
            Some(config),
        ))
    }

    pub(crate) fn verify(&self) -> Result<(), AppError> {
        let unchanged = match &self.original {
            Some(original) => read_current(&self.path)? == *original,
            None => {
                matches!(std::fs::symlink_metadata(&self.path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            }
        };
        if !unchanged {
            return Err(AppError::Usage(
                "the configuration changed during domain selection. Review the current bindings before retrying".into(),
            ));
        }
        Ok(())
    }
}

pub struct Selection {
    pub names: Vec<String>,
    pub all: bool,
    pub exclude: Vec<String>,
    pub exclude_auth: bool,
}

impl Selection {
    pub fn single(name: String) -> Self {
        Self {
            names: vec![name],
            all: false,
            exclude: vec![],
            exclude_auth: false,
        }
    }

    fn excludes(&self, item: &CredentialDef) -> bool {
        self.exclude.contains(&item.name)
            || self.exclude_auth && item.usages.iter().any(|u| u.authentication())
    }

    fn select<'a>(
        &self,
        config: &'a Config,
        provider: Option<&str>,
    ) -> Result<Vec<&'a CredentialDef>, AppError> {
        if self.all == !self.names.is_empty()
            || !self.all && (!self.exclude.is_empty() || self.exclude_auth)
        {
            return Err(AppError::Usage(
                "specify credential names or --all. Exclusions apply to --all".into(),
            ));
        }
        for name in self.names.iter().chain(&self.exclude) {
            let def = config
                .credential(name)
                .ok_or_else(|| AppError::NotFound(format!("credential '{name}' is not defined")))?;
            if let Some(kind) = provider.filter(|_| !self.all) {
                if def.provider.kind() != kind {
                    return Err(AppError::Usage(format!(
                        "credential '{name}' does not use the {kind} provider"
                    )));
                }
            }
        }
        let mut selected = Vec::new();
        for def in &config.credentials {
            if !self.all && !self.names.contains(&def.name)
                || provider.is_some_and(|kind| def.provider.kind() != kind)
            {
                continue;
            }
            // An alias must not bring an explicitly excluded password into
            // the vault under another name.
            if self.all
                && (self.excludes(def)
                    || config
                        .sharing_store(def)
                        .iter()
                        .filter_map(|name| config.credential(name))
                        .any(|other| self.excludes(other)))
            {
                continue;
            }
            selected.push(def);
        }
        Ok(selected)
    }
}

#[derive(serde::Serialize)]
pub struct Binding {
    pub credential: String,
    pub slot: String,
    pub provider: &'static str,
    pub usages: Vec<&'static str>,
}

fn origin(def: &CredentialDef) -> Option<Origin> {
    match &def.provider {
        Provider::Keychain { service, account } => Some(Origin {
            service: service.clone(),
            account: account.clone(),
        }),
        _ => None,
    }
}

fn plan(
    config: &Config,
    selection: &Selection,
    keychain_only: bool,
) -> Result<Vec<Binding>, AppError> {
    let selected = selection.select(config, keychain_only.then_some("keychain"))?;
    let mut sources: Vec<(Origin, String)> = Vec::new();
    let mut bindings = Vec::new();
    for def in selected {
        if matches!(&def.provider, Provider::Vault { .. }) {
            return Err(AppError::Usage(format!(
                "credential '{}' already uses the vault",
                def.name
            )));
        }
        if config
            .sharing_store(def)
            .iter()
            .filter_map(|name| config.credential(name))
            .any(|other| other.privileged() != def.privileged())
        {
            return Err(AppError::Usage(format!("credential '{}' shares a source across security domains. Assign distinct keychain values before migrating", def.name)));
        }
        let mut slot = def.name.clone();
        if let Some(item) = origin(def) {
            if let Some((_, existing)) = sources.iter().find(|(source, _)| source.same_item(&item))
            {
                slot.clone_from(existing);
            } else {
                sources.push((item, slot.clone()));
            }
        }
        if config
            .credentials
            .iter()
            .any(|other| matches!(&other.provider, Provider::Vault { slot: used } if used == &slot))
        {
            return Err(AppError::Usage(format!("vault slot '{slot}' is already bound. Rename the source credential before migrating")));
        }
        bindings.push(Binding {
            credential: def.name.clone(),
            slot,
            provider: def.provider.kind(),
            usages: def.usages.iter().map(|u| u.token()).collect(),
        });
    }
    Ok(bindings)
}

pub fn migrate(
    selection: &Selection,
    keychain_only: bool,
    dry_run: bool,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Vec<Binding>, AppError> {
    if dry_run {
        return plan(&Config::load(None, env)?, selection, keychain_only);
    }
    let mut loaded = LoadedDocument::load(env)?;
    let plan = plan(&loaded.config, selection, keychain_only)?;
    if plan.is_empty() {
        return Ok(plan);
    }
    let existing = loaded
        .config
        .credentials
        .iter()
        .any(|d| matches!(d.provider, Provider::Vault { .. }));
    // Unlock an existing destination before asking for individual originals.
    // A command provider may itself invoke agentenv, so never hold a vault
    // lock while running it.
    let destination = if plan.iter().all(|binding| binding.provider == "keychain")
        && (existing || credential::vault::location()?.1)
    {
        Some(Vault::edit()?)
    } else {
        None
    };
    struct Copy {
        value: Secret,
        source: Option<Origin>,
        privileged: bool,
    }
    // Before importing even ordinary values on Windows, exercise the
    // identity path required to export or recover them. Confirm once per batch.
    let needs_confirmation = cfg!(windows)
        || plan.iter().any(|b| {
            loaded
                .config
                .credential(&b.credential)
                .is_some_and(CredentialDef::privileged)
        });
    let mut admin = needs_confirmation
        .then(|| Admin::confirm(Purpose::Migrate))
        .transpose()?;
    let mut copies = BTreeMap::<String, Copy>::new();
    let mut cutoffs = Vec::new();
    for binding in &plan {
        let name = &binding.credential;
        let def = loaded.credential(name)?;
        if let Some(entry) = copies.get(&binding.slot) {
            credential::validate_uses(def, &entry.value)?;
        } else {
            let value = credential::inspect(def, None).map_err(|error| {
                AppError::Credential(format!(
                    "could not migrate '{name}'. No definitions changed. {error}"
                ))
            })?;
            copies.insert(
                binding.slot.clone(),
                Copy {
                    privileged: def.privileged(),
                    value,
                    source: origin(def),
                },
            );
        }
        let value = &copies[&binding.slot].value;
        let expiry = if def.policy.lease {
            value.expires_at()
        } else {
            def.policy.expires_at
        };
        credential::check_lifetime(expiry, None).map_err(AppError::Lifetime)?;
        cutoffs.push(expiry);
        let lease_expiry = expiry.filter(|_| def.policy.lease);
        let table = loaded.definition_mut(name);
        for field in ["service", "account", "name", "argv", "output"] {
            table.remove(field);
        }
        table.insert("provider", string_item("vault"));
        table.insert("slot", string_item(&binding.slot));
        if let Some(lease_expiry) = lease_expiry {
            ExpiryEdit::Set(lease_expiry).apply(table);
        }
    }
    let config = loaded.validated_text()?;
    let mut vault = match destination {
        Some(vault) => vault,
        None => Vault::for_migration(existing)?,
    };
    for (slot, entry) in copies {
        let auth = if entry.privileged {
            admin.as_mut()
        } else {
            None
        };
        vault.import(&slot, entry.value, entry.source, auth)?;
    }
    vault.save_verified()?;
    for expiry in cutoffs {
        credential::check_lifetime(expiry, None).map_err(|_| {
            AppError::Credential(
                "a source expired during migration. The encrypted copy was saved and the original definitions were retained".into()
            )
        })?;
    }
    loaded.publish_if_current(&config).map_err(|error| {
        AppError::Credential(format!(
            "verified encrypted copies were saved but the configuration could not be switched. The original sources were retained. {error}"
        ))
    })?;
    Ok(plan)
}

#[derive(serde::Serialize)]
pub struct Cleanup {
    pub credentials: Vec<String>,
    pub slots: Vec<String>,
    pub status: &'static str,
}

fn original(definition: &CredentialDef, source: &Origin) -> CredentialDef {
    let mut def = definition.clone();
    def.provider = Provider::Keychain {
        service: source.service.clone(),
        account: source.account.clone(),
    };
    def
}

fn unchanged(
    def: &CredentialDef,
    vault: &Vault,
    slots: &[String],
    mut admin: Option<&mut Admin>,
) -> Result<bool, AppError> {
    let current = match credential::provider_for(def).resolve() {
        Ok(value) => value,
        Err(AppError::MissingCredential(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    for slot in slots {
        if !vault.matches(slot, &current, admin.as_deref_mut())? {
            return Err(AppError::Usage(format!(
                "the original and vault values for '{}' differ. Both were kept",
                def.name
            )));
        }
    }
    Ok(true)
}

fn retire(
    loaded: &LoadedDocument,
    vault: &mut Vault,
    old: &CredentialDef,
    slots: &[String],
    admin: Option<&mut Admin>,
) -> Result<&'static str, AppError> {
    let present = unchanged(old, vault, slots, admin)?;
    if read_current(&loaded.resolved_path)? != loaded.original {
        return Err(AppError::Usage(
            "the configuration changed before cleanup. Review the current references".into(),
        ));
    }
    vault.verify_current()?;
    let status = if present {
        credential::delete_stored(old)?
    } else {
        StoredDeletion::Absent
    };
    for slot in slots {
        vault.records.get_mut(slot).expect("retained entry").source = None;
    }
    vault.save().map_err(|error| {
        AppError::Credential(format!(
            "the source is gone but its cleanup record could not be retired. {error}"
        ))
    })?;
    Ok(match status {
        StoredDeletion::Deleted => "deleted",
        StoredDeletion::Absent => "absent",
    })
}

/// A single keychain item can have receipts in several slots if aliases
/// migrated in separate commands. Apply exclusions, comparisons, deletion
/// and receipt retirement to the original as a whole.
pub fn cleanup(
    selection: &Selection,
    confirmed: bool,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Vec<Cleanup>, AppError> {
    let loaded = LoadedDocument::load(env)?;
    let config = &loaded.config;
    let selected = selection.select(config, Some("vault"))?;
    if selected.is_empty() {
        return Ok(Vec::new());
    }
    let mut vault = Vault::edit()?;
    let sources = vault.retained_sources();
    let mut seen = BTreeSet::new();
    let mut candidates = Vec::new();
    for def in selected {
        let Provider::Vault { slot } = &def.provider else {
            unreachable!("selected vault provider")
        };
        let Some((index, group)) = sources
            .iter()
            .enumerate()
            .find(|(_, group)| group.slots.contains(slot))
        else {
            if selection.all {
                continue;
            }
            return Err(AppError::Usage(format!(
                "credential '{}' has no retained keychain source",
                def.name
            )));
        };
        if !seen.insert(index) {
            continue;
        }
        let aliases: Vec<_> = config
            .credentials
            .iter()
            .filter(|other| {
                matches!(&other.provider, Provider::Vault { slot } if group.slots.contains(slot))
            })
            .collect();
        if group
            .slots
            .iter()
            .any(|slot| vault.records[slot].privileged() != def.privileged())
        {
            return Err(VaultError::DomainMismatch.into());
        }
        let old = original(def, &group.source);
        let shared = config.sharing_store(&old);
        if selection.all
            && (aliases.iter().any(|other| selection.excludes(other))
                || shared
                    .iter()
                    .filter_map(|name| config.credential(name))
                    .any(|other| selection.excludes(other)))
        {
            continue;
        }
        if !shared.is_empty() {
            return Err(AppError::Usage(format!(
                "original of '{}' is still used by {}. No sources were deleted",
                def.name,
                shared.join(", ")
            )));
        }
        candidates.push((
            old,
            Cleanup {
                credentials: aliases.into_iter().map(|d| d.name.clone()).collect(),
                slots: group.slots.clone(),
                status: "retained",
            },
        ));
    }
    if confirmed {
        let require_owner = !candidates.is_empty()
            && (cfg!(windows) || candidates.iter().any(|(old, _)| old.privileged()));
        let mut admin = require_owner
            .then(|| Admin::confirm(Purpose::Cleanup))
            .transpose()?;
        // Read each original once, immediately before deletion. A later
        // refusal or conflict reports how much of the batch completed.
        for (index, (old, item)) in candidates.iter_mut().enumerate() {
            item.status = retire(&loaded, &mut vault, old, &item.slots, admin.as_mut()).map_err(|error| {
                let unit = if index == 1 { "item" } else { "items" };
                AppError::Credential(format!(
                    "cleanup stopped at '{}' after {index} completed {unit}. The vault remains in use. {error}",
                    old.name
                ))
            })?;
        }
    }
    Ok(candidates.into_iter().map(|(_, item)| item).collect())
}
