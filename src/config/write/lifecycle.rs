//! Changes to existing credential definitions under the config writer lock.
use super::{
    existing_table_like_mut, is_valid_credential_name, string_item, AppError, CredentialDef, Item,
    LoadedDocument, TableLike, Value,
};
use crate::config::{CredentialRef, CredentialUsage, Provider};
use crate::credential::{
    check_lifetime, copy_to_keychain, inspect, timestamp, Secret, SecretDomainError,
    FILL_VALUE_LIMIT,
};
use time::OffsetDateTime;

#[derive(Clone, Debug, Default)]
pub struct PolicyEdit {
    pub expiry: ExpiryEdit,
    pub destinations: Option<super::super::FillPolicy>,
}

#[derive(Debug, Clone, Copy, Default)]
pub enum ExpiryEdit {
    #[default]
    Preserve,
    Set(OffsetDateTime),
    Clear,
}

impl PolicyEdit {
    pub(super) fn apply(&self, table: &mut dyn TableLike) {
        self.expiry.apply(table);
        if let Some(policy) = &self.destinations {
            table.remove("fill");
            let mut fill = toml_edit::InlineTable::new();
            for (key, list) in [
                ("origins", &policy.origins),
                ("bundle_ids", &policy.bundle_ids),
                ("executables", &policy.executables),
            ] {
                if !list.is_empty() {
                    fill.insert(key, Value::Array(list.iter().map(String::as_str).collect()));
                }
            }
            if !fill.is_empty() {
                table.insert("fill", Item::Value(Value::InlineTable(fill)));
            }
        }
    }
}

impl ExpiryEdit {
    pub(super) fn apply(self, table: &mut dyn TableLike) {
        match self {
            Self::Preserve => (),
            Self::Clear => {
                table.remove("expires_at");
            }
            Self::Set(date) => {
                table.insert("expires_at", string_item(&timestamp(date)));
            }
        }
    }
}

impl LoadedDocument {
    pub(super) fn credential(&self, name: &str) -> Result<&CredentialDef, AppError> {
        self.config.credential(name).ok_or_else(|| {
            AppError::NotFound(format!(
                "credential '{name}' is not defined. Run 'agentenv credential list'"
            ))
        })
    }

    pub(super) fn definition_mut(&mut self, name: &str) -> &mut dyn TableLike {
        existing_table_like_mut(
            self.document.as_table_mut(),
            &["credentials".to_owned(), name.to_owned()],
        )
        .expect("validated credential exists")
    }
}

pub fn rename(
    name: &str,
    new: &str,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<String, AppError> {
    let mut loaded = LoadedDocument::load(env)?;
    if matches!(loaded.credential(name)?.provider, Provider::Vault { .. }) {
        let definition = loaded.definition_mut(name);
        if !definition.contains_key("slot") {
            definition.insert("slot", string_item(name));
        }
    }
    if !is_valid_credential_name(new) || loaded.config.credential(new).is_some() {
        return Err(AppError::Usage(
            "choose an unused credential name containing only ASCII letters, digits, '-' or '_'"
                .into(),
        ));
    }
    let root = loaded.document.as_table_mut();
    let credentials = root
        .get_mut("credentials")
        .and_then(Item::as_table_like_mut)
        .expect("validated credentials table");
    let old_key = credentials
        .key(name)
        .cloned()
        .expect("validated credential key");
    let item = credentials.remove(name).expect("validated credential");
    credentials.insert(new, item);
    let mut key = credentials.key_mut(new).expect("inserted key");
    *key.leaf_decor_mut() = old_key.leaf_decor().clone();
    *key.dotted_decor_mut() = old_key.dotted_decor().clone();
    let mut count = 0;
    if let Some(profiles) = root.get_mut("profiles").and_then(Item::as_table_like_mut) {
        for (_, profile) in profiles.iter_mut() {
            let profile = profile.as_table_like_mut().expect("validated profile");
            for (_, entry) in profile.iter_mut() {
                if let Some(entry) = entry.as_table_like_mut() {
                    count += rename_refs(entry, true, name, new);
                }
            }
        }
    }
    loaded.validate_and_persist()?;
    Ok(format!(
        "Renamed '{name}' to '{new}' and updated {count} references. The provider is unchanged.\n"
    ))
}

fn rename_refs(table: &mut dyn TableLike, top: bool, name: &str, new: &str) -> usize {
    let mut count = 0;
    for (key, item) in table.iter_mut() {
        if key.get() == "description" || (top && key.get() == "inject") {
            continue;
        }
        if let Some(nested) = item.as_table_like_mut() {
            count += rename_refs(nested, false, name, new);
        } else if let Some(value) = item.as_value_mut() {
            let Some(reference) = value
                .as_str()
                .and_then(|text| CredentialRef::parse(text).ok())
            else {
                continue;
            };
            if reference.name != name {
                continue;
            }
            let mut text = format!("credential://{new}");
            if let Some(target) = reference.target_override {
                text.push_str("?as=");
                text.push_str(&target);
            }
            let decor = value.decor().clone();
            *value = Value::from(text);
            *value.decor_mut() = decor;
            count += 1;
        }
    }
    count
}

/// Migrate the currently issued value, never deleting the source or replacing
/// an unrelated destination. If publication fails, both copies remain.
pub fn migrate(
    name: &str,
    service: &str,
    account: &str,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<String, AppError> {
    let mut loaded = LoadedDocument::load(env)?;
    let source = loaded.credential(name)?.clone();
    let mut destination = source.clone();
    destination.policy.lease = false;
    destination.provider = Provider::Keychain {
        service: service.into(),
        account: account.into(),
    };
    if let Provider::Keychain {
        service: s,
        account: a,
    } = &source.provider
    {
        if crate::credential::same_keychain_item((s, a), (service, account)) {
            return Err(AppError::Usage(
                "the source already uses this keychain item. Choose another service or account"
                    .into(),
            ));
        }
    }
    if !loaded.config.sharing_store(&destination).is_empty() {
        return Err(AppError::Usage(
            "another definition uses the destination. Choose an unused service and account".into(),
        ));
    }
    let table = loaded.definition_mut(name);
    for key in ["name", "argv", "output", "slot"] {
        table.remove(key);
    }
    table.insert("provider", string_item("keychain"));
    table.insert("service", string_item(service));
    table.insert("account", string_item(account));
    loaded.validated_text()?;
    let value = if let Provider::Vault { slot } = &source.provider {
        check_lifetime(source.policy.expires_at, None).map_err(AppError::Lifetime)?;
        let value = crate::credential::vault::export(slot, source.privileged())?
            .with_cutoff(source.policy.expires_at);
        crate::credential::validate_uses(&source, &value)?;
        check_lifetime(value.expires_at(), None).map_err(AppError::Lifetime)?;
        value
    } else {
        inspect(&source, None)?
    };
    if let Some(expiration) = value.expires_at() {
        ExpiryEdit::Set(expiration).apply(loaded.definition_mut(name));
    }
    let text = loaded.validated_text()?;
    let expires_at = value.expires_at();
    copy_to_keychain(name, service, account, value)?;
    check_lifetime(expires_at, None).map_err(|_| AppError::Credential(
        "the value expired during migration. The original source is still active and the expired copy remains in the keychain".into()
    ))?;
    loaded.publish_if_current(&text).map_err(|error| {
        AppError::Credential(format!("the destination keychain item was stored but the definition could not be switched. The source was retained. {error}"))
    })?;
    Ok(format!(
        "Credential '{name}' now reads the keychain. The original source was retained.\n"
    ))
}

/// The ordinary editor accepts any storable value. Rotation also has to
/// preserve the input domains of every definition sharing this item.
#[derive(Clone, Copy, Default)]
pub struct SavePolicy {
    authentication: bool,
    fill: bool,
    expires_at: Option<OffsetDateTime>,
}

impl SavePolicy {
    pub fn validate(self, candidate: Result<Secret, SecretDomainError>) -> Result<Secret, String> {
        let value = candidate.map_err(|error| {
            format!("{error}. Provide a non-empty UTF-8 value without NUL bytes")
        })?;
        if self.authentication {
            value.validate_authentication(255).map_err(|_| {
                "authentication requires one line of at most 255 UTF-8 bytes".to_owned()
            })?;
        }
        if self.fill {
            value.validate_fill(FILL_VALUE_LIMIT).map_err(|_| {
                format!("filling requires one line without control characters and at most {FILL_VALUE_LIMIT} UTF-8 bytes")
            })?;
        }
        check_lifetime(self.expires_at, None).map_err(|_| {
            "the replacement expired during entry. Restart rotation with a future expiration"
                .to_owned()
        })?;
        Ok(value)
    }
}

/// Hold the same lock across input and expiry publication. Extending the
/// expiry before a confirmed save would renew the previous value on cancel.
pub struct Rotation {
    loaded: LoadedDocument,
    name: String,
    updated: Option<String>,
    pub save_policy: SavePolicy,
}

impl Rotation {
    pub fn prepare(
        name: &str,
        expiry: ExpiryEdit,
        shared: bool,
        env: &impl Fn(&str) -> Option<String>,
    ) -> Result<Self, AppError> {
        let mut loaded = LoadedDocument::load(env)?;
        let def = loaded.credential(name)?;
        if !matches!(
            def.provider,
            Provider::Keychain { .. } | Provider::Vault { .. }
        ) {
            return Err(AppError::Usage("rotate externally managed values at their source. Run 'credential check' to verify availability".into()));
        }
        let aliases = loaded.config.sharing_store(def);
        if !aliases.is_empty() && !shared {
            return Err(AppError::Usage(format!("rotation would also change {}. Inspect 'credential refs {name}' and specify --shared to rotate this item", aliases.join(", "))));
        }
        let expires_at = match expiry {
            ExpiryEdit::Preserve => def.policy.expires_at,
            ExpiryEdit::Set(date) => Some(date),
            ExpiryEdit::Clear => None,
        };
        check_lifetime(expires_at, None)
            .map_err(|_| AppError::Usage("the definition expired. Supply --ttl, --expires-at or --clear-expiry for the replacement".into()))?;
        let mut save_policy = SavePolicy {
            expires_at,
            ..Default::default()
        };
        for item in loaded
            .config
            .credentials
            .iter()
            .filter(|item| item.name == name || aliases.contains(&item.name))
        {
            save_policy.authentication |= item.usages.iter().any(|usage| usage.authentication());
            save_policy.fill |= item.usages.contains(&CredentialUsage::Fill)
                || loaded
                    .config
                    .references(item)
                    .iter()
                    .any(|usage| usage.usage == "fill");
        }
        let updated = if matches!(expiry, ExpiryEdit::Preserve) {
            None
        } else {
            expiry.apply(loaded.definition_mut(name));
            Some(loaded.validated_text()?)
        };
        Ok(Self {
            loaded,
            name: name.to_owned(),
            updated,
            save_policy,
        })
    }

    pub fn config(&self) -> &crate::config::Config {
        &self.loaded.config
    }

    pub fn finish(self) -> Result<(), AppError> {
        if let Some(text) = self.updated {
            self.loaded.publish_if_current(&text).map_err(|error| AppError::Credential(format!(
                "the replacement for '{}' was stored but its expiration was not updated. Inspect the definition before retrying. {error}", self.name
            )))?;
        }
        Ok(())
    }
}
