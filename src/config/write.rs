//! Config mutation: the format-preserving read–modify–validate–write
//! pipeline behind `set`, `unset`, `init`, and the `credential add`,
//! `credential update`, and `credential remove` definition edits (SPEC-001 of
//! change 002).
//!
//! Every mutation follows one path: load and pre-validate the current file,
//! apply the mutation to a `toml_edit` document (comments, blank lines, and
//! key order are preserved; replaced values keep their decor), re-validate
//! the serialized result with [`validate::decode`], and atomically replace
//! the file only when validation passes. A refused mutation leaves the file
//! byte-identical.
//!
//! Diagnostics follow the SPEC-019 boundary: no open-schema profile value
//! and no user-supplied value is echoed; paths, credential names, and
//! `credential://` reference strings may appear.

pub mod lifecycle;
pub mod setup;
pub mod vault;
use crate::fs_atomic::Stage;
use lifecycle::PolicyEdit;
use std::fs;
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, Table, TableLike, Value};

use super::model::{
    check_env_provider, check_inject_as, is_valid_credential_name, is_valid_env_name,
    CredentialUsage, UsageListCheck, UsageRuleViolation,
};
use super::validate;
use super::{Config, CredentialDef};
use crate::error::{AppError, Violation};
use crate::path::Segments;
use crate::project::model::ProjectPin;

/// A parsed `--type` selection with the raw value argument.
#[derive(Debug, Clone)]
pub enum ValueSpec {
    /// Written as a TOML string (the default).
    String(String),
    /// Parsed as a TOML integer.
    Int(String),
    /// Parsed as a TOML float (`inf` and `nan` accepted, mirroring reads).
    Float(String),
    /// Parsed as `true` or `false`.
    Bool(String),
    /// Parsed as JSON and converted (objects become inline tables; `null`
    /// is rejected).
    Json(String),
}

/// One `set` invocation.
#[derive(Debug, Clone)]
pub struct SetRequest {
    /// The explicit `--profile` flag value, when given.
    pub profile_flag: Option<String>,
    /// The raw target path in the segment grammar.
    pub path: String,
    /// The value and its typing.
    pub value: ValueSpec,
    /// `--description`: written to the entry named by the first path segment.
    pub description: Option<String>,
    /// `--create-profile <text>`: create the (absent) `--profile` profile
    /// with this description.
    pub create_profile: Option<String>,
}

/// Provider selection for `credential add`, mirroring the credential schema.
#[derive(Debug, Clone)]
pub enum ProviderSpec {
    /// `provider = "env"` with its `name` field.
    Env { var: String },
    /// `provider = "keychain"` with `service` and `account`.
    Keychain { service: String, account: String },
    /// Omitting the slot selects a new name. Explicit slots can reuse an item.
    Vault { slot: Option<String> },
    /// `provider = "command"` with the ordered `argv`.
    Command { argv: Vec<String> },
}

/// One `credential add` invocation.
#[derive(Debug, Clone)]
pub struct CredentialAddRequest {
    /// The credential name (validated against `[A-Za-z0-9_-]+`).
    pub name: String,
    /// The required description.
    pub description: String,
    /// The provider and its fields.
    pub provider: ProviderSpec,
    /// The required injection target.
    pub inject_as: Option<String>,
    pub usages: Vec<CredentialUsage>,
    /// Whether the invocation selected at least one `--usage`; omitted usage
    /// retains the compact legacy definition while meaning environment-only.
    pub explicit_usages: bool,
    pub policy: PolicyEdit,
    pub lease: bool,
}

#[derive(Debug, Clone)]
pub struct CredentialUpdateRequest {
    pub name: String,
    pub policy: PolicyEdit,
    pub usages: Vec<CredentialUsage>,
    pub inject_as: Option<String>,
}

/// Applies a `set` mutation and returns the success message.
pub fn set(
    request: SetRequest,
    env: &impl Fn(&str) -> Option<String>,
    project_pin: Option<&ProjectPin>,
) -> Result<String, AppError> {
    let segments = Segments::parse(&request.path)?;
    let mut loaded = LoadedDocument::load(env)?;
    let profile_name = if request.create_profile.is_some() {
        resolve_write_profile(
            &loaded.config,
            request.profile_flag.as_deref(),
            request.create_profile.as_deref(),
            env,
        )?
    } else {
        let env_profile = super::env_value(env, "AGENTENV_PROFILE");
        loaded
            .config
            .select_profile(
                request.profile_flag.as_deref(),
                env_profile.as_deref(),
                project_pin,
            )?
            .name
            .clone()
    };
    if request.description.is_some() && segments.len() == 1 {
        return Err(AppError::Usage(
            "--description writes an entry's description, so the target path needs at least \
             two segments (<entry>.<field>); to set a profile or entry description directly, \
             target its description path without --description"
                .to_owned(),
        ));
    }
    let value = build_value(&request.value)?;

    let root: &mut dyn TableLike = loaded.document.as_table_mut();
    let profiles = ensure_table(root, "profiles", "profiles")?;
    let profile_path = format!("profiles.{profile_name}");
    let profile = ensure_table(profiles, &profile_name, &profile_path)?;
    if let Some(profile_description) = &request.create_profile {
        profile.insert("description", string_item(profile_description));
    }
    if let Some(entry_description) = &request.description {
        let entry_name = &segments.as_slice()[0];
        let entry_path = format!("{profile_path}.{entry_name}");
        let entry = ensure_table(profile, entry_name, &entry_path)?;
        entry.insert("description", string_item(entry_description));
    }
    set_at_path(profile, &profile_path, &segments, value)?;

    loaded
        .validate_and_persist()
        .map_err(upgrade_sensitive_violations)?;
    Ok(format!(
        "Set 'profiles.{profile_name}.{}'.\n",
        segments.render()
    ))
}

/// AC-002.7: sensitive-name violations produced by a `set` gain the
/// credential-workflow remedy. The scope decision stays entirely with the
/// validator; this only enriches the message it already produced.
fn upgrade_sensitive_violations(error: AppError) -> AppError {
    let AppError::Config(violations) = error else {
        return error;
    };
    AppError::Config(
        violations
            .into_iter()
            .map(|mut violation| {
                if violation
                    .message
                    .contains(validate::PLAINTEXT_SECRET_PHRASE)
                {
                    violation.message.push_str(
                        "; define the credential with 'agentenv credential add <name> ...' and \
                         store its value with 'agentenv credential set <name>'",
                    );
                }
                violation
            })
            .collect(),
    )
}

/// Applies an `unset` mutation and returns the success message.
pub fn unset(
    profile_flag: Option<&str>,
    path: &str,
    env: &impl Fn(&str) -> Option<String>,
    project_pin: Option<&ProjectPin>,
) -> Result<String, AppError> {
    let segments = Segments::parse(path)?;
    let mut loaded = LoadedDocument::load(env)?;
    let profile_name = {
        let env_profile = super::env_value(env, "AGENTENV_PROFILE");
        loaded
            .config
            .select_profile(profile_flag, env_profile.as_deref(), project_pin)?
            .name
            .clone()
    };
    let profile_path = format!("profiles.{profile_name}");
    let root: &mut dyn TableLike = loaded.document.as_table_mut();
    let profile = existing_table_like_mut(root, &["profiles".to_owned(), profile_name.clone()])
        .ok_or_else(|| not_found_path(&profile_path))?;
    remove_at_path(profile, &profile_path, &segments)?;

    loaded.validate_and_persist()?;
    Ok(format!("Removed '{profile_path}.{}'.\n", segments.render()))
}

/// Creates the config file at the resolved path (SPEC-004) and returns the
/// success message.
pub fn init(env: &impl Fn(&str) -> Option<String>) -> Result<String, AppError> {
    let path = super::locate::resolve_path(None, env)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_dir() => {
            return Err(config_error(
                path.display().to_string(),
                "the config path is a directory, not a file; point AGENTENV_FILE at a regular \
                 file"
                    .to_owned(),
            ));
        }
        Ok(_) => match fs::canonicalize(&path) {
            Ok(resolved) => {
                return Err(config_error(
                    resolved.display().to_string(),
                    "a config file already exists; edit it with 'agentenv set' or point \
                     AGENTENV_FILE elsewhere"
                        .to_owned(),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(config_error(
                    path.display().to_string(),
                    "the config path is a symlink to a nonexistent target; fix or remove the \
                     symlink and retry 'agentenv init'"
                        .to_owned(),
                ));
            }
            Err(error) => {
                return Err(config_error(
                    path.display().to_string(),
                    format!("cannot resolve the config path: {error}"),
                ));
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(config_error(
                path.display().to_string(),
                format!("cannot inspect the config path: {error}"),
            ));
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            config_error(
                parent.display().to_string(),
                format!("cannot create the config directory: {error}"),
            )
        })?;
    }
    const INIT_CONTENT: &str = "# agentenv configuration.\n\
        # Schema and command reference: see the agentenv README.\n\
        version = 1\n";
    write_new_file(&path, INIT_CONTENT)?;
    Ok(format!(
        "Created configuration file: {}\nAdd a first entry: agentenv set <entry>.<field> \
         <value> --profile <name> --create-profile \"<profile description>\" --description \
         \"<entry description>\"\n",
        path.display()
    ))
}

/// Applies a `credential add` mutation and returns the success message.
pub fn credential_add(
    request: CredentialAddRequest,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<String, AppError> {
    if !is_valid_credential_name(&request.name) {
        return Err(AppError::Usage(format!(
            "credential name '{}' must match [A-Za-z0-9_-]+; pick a name from that character set",
            request.name
        )));
    }
    validate_usage_selection(
        &request.usages,
        request.inject_as.as_deref(),
        &request.provider,
    )?;
    let mut loaded = LoadedDocument::load(env)?;
    if loaded.config.credential(&request.name).is_some() {
        return Err(AppError::Usage(format!(
            "credential '{}' is already defined; pick another name or edit \
             [credentials.{}] in the config file",
            request.name, request.name
        )));
    }

    let mut shared_slot = None;
    let mut definition = Table::new();
    definition.insert("description", string_item(&request.description));
    match &request.provider {
        ProviderSpec::Env { var } => {
            definition.insert("provider", string_item("env"));
            definition.insert("name", string_item(var));
        }
        ProviderSpec::Keychain { service, account } => {
            definition.insert("provider", string_item("keychain"));
            definition.insert("service", string_item(service));
            definition.insert("account", string_item(account));
        }
        ProviderSpec::Vault { slot } => {
            let target = slot.as_deref().unwrap_or(&request.name);
            shared_slot =
                loaded
                    .config
                    .credentials
                    .iter()
                    .find_map(|other| match &other.provider {
                        super::Provider::Vault { slot } if slot == target => {
                            Some(other.name.clone())
                        }
                        _ => None,
                    });
            if slot.is_none() && shared_slot.is_some() {
                return Err(AppError::Usage(format!(
                    "vault slot '{}' is already bound. Specify --slot explicitly to share it or choose a different slot",
                    request.name
                )));
            }
            definition.insert("provider", string_item("vault"));
            definition.insert("slot", string_item(target));
        }
        ProviderSpec::Command { argv } => {
            definition.insert("provider", string_item("command"));
            let mut array = toml_edit::Array::new();
            for argument in argv {
                array.push(Value::from(argument.as_str()));
            }
            definition.insert("argv", Item::Value(Value::Array(array)));
        }
    }
    if request.lease {
        if !matches!(request.provider, ProviderSpec::Command { .. }) {
            return Err(AppError::Usage(
                "--output json requires a command provider".into(),
            ));
        }
        definition.insert("output", string_item("json"));
    }
    request.policy.apply(&mut definition);
    if request.explicit_usages {
        insert_usages(&mut definition, &request.usages);
    }
    if let Some(inject_as) = &request.inject_as {
        definition.insert("inject_as", string_item(inject_as));
    }

    let credentials = ensure_table(loaded.document.as_table_mut(), "credentials", "credentials")?;
    credentials.insert(&request.name, Item::Table(definition));

    loaded.validate_and_persist()?;
    let mut message = format!("Credential '{}' added.", request.name);
    if let Some(alias) = shared_slot {
        message.push_str(&format!(
            " It shares a vault slot with '{alias}'. Check it with 'agentenv credential check {}' before replacing the shared value.",
            request.name
        ));
    } else if matches!(request.provider, ProviderSpec::Vault { .. }) {
        message.push_str(&format!(
            " For a new vault, run 'agentenv vault init' first. A slot may already contain a value from another configuration or a removed definition. Run 'agentenv credential check {0}' before using 'agentenv credential set {0}'.",
            request.name
        ));
    } else if matches!(request.provider, ProviderSpec::Keychain { .. }) {
        message.push_str(&format!(
            " Store its value with 'agentenv credential set {}'.",
            request.name
        ));
    }
    message.push('\n');
    Ok(message)
}

/// Replaces only usage metadata, preserving the provider definition and its
/// separately stored value. Validation completes before atomic replacement.
pub fn credential_update(
    request: CredentialUpdateRequest,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<String, AppError> {
    let mut loaded = LoadedDocument::load(env)?;
    let definition = loaded.config.credential(&request.name).ok_or_else(|| AppError::NotFound(format!("credential '{}' is not defined; run 'agentenv credential list' to see defined credentials", request.name)))?;
    if request.usages.is_empty() {
        if request.inject_as.is_some() {
            return Err(AppError::Usage(
                "specify --usage environment when changing --inject-as".into(),
            ));
        }
        request.policy.apply(loaded.definition_mut(&request.name));
        loaded.validate_and_persist()?;
        return Ok(format!("Credential '{}' policy updated.\n", request.name));
    }
    if matches!(definition.provider, super::Provider::Vault { .. })
        && request.usages.iter().any(|use_| use_.authentication()) != definition.privileged()
    {
        return Err(AppError::Usage("a vault slot cannot change security domains through a usage edit. Create a separate credential in the intended domain".into()));
    }
    let provider = match &definition.provider {
        super::Provider::Env { name } => ProviderSpec::Env { var: name.clone() },
        super::Provider::Keychain { service, account } => ProviderSpec::Keychain {
            service: service.clone(),
            account: account.clone(),
        },
        super::Provider::Vault { slot } => ProviderSpec::Vault {
            slot: Some(slot.clone()),
        },
        super::Provider::Command { argv } => ProviderSpec::Command { argv: argv.clone() },
    };
    validate_usage_selection(&request.usages, request.inject_as.as_deref(), &provider)?;
    if definition.permits(CredentialUsage::Environment)
        && !request.usages.contains(&CredentialUsage::Environment)
    {
        reject_environment_references(&loaded.config, &request.name)?;
    }
    let keys = ["credentials".to_owned(), request.name.clone()];
    let table = existing_table_like_mut(loaded.document.as_table_mut(), &keys)
        .expect("validated credential exists as a table");
    request.policy.apply(table);
    table.remove("usages");
    let mut usages = toml_edit::Array::new();
    for usage in &request.usages {
        usages.push(usage.token());
    }
    table.insert("usages", Item::Value(Value::Array(usages)));
    table.remove("inject_as");
    if let Some(inject_as) = &request.inject_as {
        table.insert("inject_as", string_item(inject_as));
    }
    loaded.validate_and_persist()?;
    Ok(format!(
        "Credential '{}' usages updated to {} (inject as: {}).\n",
        request.name,
        request
            .usages
            .iter()
            .map(|usage| usage.token())
            .collect::<Vec<_>>()
            .join(", "),
        request.inject_as.as_deref().unwrap_or("none")
    ))
}

/// A `credential remove` mutation that passed every configuration check but
/// has not been written.
pub struct PreparedCredentialRemoval {
    loaded: LoadedDocument,
    /// The validated replacement file contents.
    text: String,
    definition: CredentialDef,
    shared_store: Vec<String>,
}

/// A removal written to the config file. It keeps the file's previous
/// contents so a caller can put the definition back when a later step, such
/// as deleting the stored value, is refused.
pub struct PublishedCredentialRemoval {
    /// Held so no other agentenv writer can add a definition for the removed
    /// item before the caller finishes with it.
    _lock: ConfigWriteLock,
    path: PathBuf,
    mode: Option<u32>,
    original: String,
    written: String,
    name: String,
}

impl PreparedCredentialRemoval {
    /// The definition being removed, as it was loaded.
    pub fn definition(&self) -> &CredentialDef {
        &self.definition
    }

    /// Other keychain definitions that read the same platform credential
    /// store item, in config-file order. Deleting the stored value would
    /// break them.
    pub fn credentials_sharing_store(&self) -> &[String] {
        &self.shared_store
    }

    /// Refuses when the config file changed after
    /// [`prepare_credential_remove`] read it, then atomically replaces it.
    pub fn publish(self) -> Result<PublishedCredentialRemoval, AppError> {
        let path = self.loaded.resolved_path;
        if read_current(&path)? != self.loaded.original {
            return Err(config_error(
                path.display().to_string(),
                format!(
                    "the config file changed while 'credential remove' was running, so \
                     nothing was changed; rerun 'agentenv credential remove {}'",
                    self.definition.name
                ),
            ));
        }
        atomic_replace(&path, &self.text, self.loaded.mode)?;
        Ok(PublishedCredentialRemoval {
            _lock: self.loaded.lock,
            path,
            mode: self.loaded.mode,
            original: self.loaded.original,
            written: self.text,
            name: self.definition.name,
        })
    }

    /// Publishes the removal and returns the success message.
    pub fn commit(self) -> Result<String, AppError> {
        self.publish().map(|published| published.message())
    }
}

impl PublishedCredentialRemoval {
    pub fn message(&self) -> String {
        format!("Removed credential definition '{}'.\n", self.name)
    }

    /// Whether the config file still holds exactly what this removal wrote.
    /// The write lock excludes other agentenv writers; this catches an editor
    /// or another tool that changed the file.
    pub fn is_current(&self) -> Result<bool, AppError> {
        Ok(read_current(&self.path)? == self.written)
    }

    /// Writes the previous contents back, refusing when the file changed
    /// after this removal wrote it.
    pub fn restore(self) -> Result<(), AppError> {
        if !self.is_current()? {
            return Err(config_error(
                self.path.display().to_string(),
                format!(
                    "the config file changed after [credentials.{}] was removed, so the \
                     definition was not restored",
                    self.name
                ),
            ));
        }
        atomic_replace(&self.path, &self.original, self.mode)
    }
}

fn read_current(path: &Path) -> Result<String, AppError> {
    fs::read_to_string(path).map_err(|error| {
        config_error(
            path.display().to_string(),
            format!("cannot re-read the config file: {error}"),
        )
    })
}

/// Loads the config, refuses removal while any profile entry (including sudo
/// targets and SSH logins) references the credential, and validates the file
/// without the definition. Nothing is written.
pub fn prepare_credential_remove(
    name: &str,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<PreparedCredentialRemoval, AppError> {
    let mut loaded = LoadedDocument::load(env)?;
    let definition = loaded.config.credential(name).cloned().ok_or_else(|| {
        AppError::NotFound(format!(
            "credential '{name}' is not defined; run 'agentenv credential list' to see defined \
             credentials"
        ))
    })?;
    let references: Vec<_> = loaded
        .config
        .references(&definition)
        .into_iter()
        .map(|item| item.path)
        .collect();
    if !references.is_empty() {
        return Err(AppError::Usage(format!(
            "credential '{name}' is still referenced by {}; remove or replace those references, \
             then retry 'agentenv credential remove {name}'",
            references.join(", ")
        )));
    }
    let shared_store = loaded.config.sharing_store(&definition);
    let credentials =
        existing_table_like_mut(loaded.document.as_table_mut(), &["credentials".to_owned()])
            .expect("a defined credential lives in the credentials table");
    credentials.remove(name);
    let text = loaded.validated_text()?;
    Ok(PreparedCredentialRemoval {
        loaded,
        text,
        definition,
        shared_store,
    })
}

/// Checks a usage selection against the credential usage rules before the
/// file is touched, reporting the first broken rule in CLI terms.
fn validate_usage_selection(
    usages: &[CredentialUsage],
    inject_as: Option<&str>,
    provider: &ProviderSpec,
) -> Result<(), AppError> {
    let mut list = UsageListCheck::default();
    for usage in usages {
        list.add(*usage).map_err(usage_rule_error)?;
    }
    if let (_, Some(rule)) = list.finish() {
        return Err(usage_rule_error(rule));
    }
    if let Some(rule) = check_inject_as(usages, inject_as.is_some()) {
        return Err(usage_rule_error(rule));
    }
    // Past the inject_as rule, a target is present only with environment use.
    if inject_as.is_some_and(|name| !is_valid_env_name(name)) {
        return Err(AppError::Usage(
            "--inject-as is not a valid environment variable name (expected [A-Za-z_][A-Za-z0-9_]*)"
                .to_owned(),
        ));
    }
    if matches!(provider, ProviderSpec::Env { .. }) {
        if let Some(rule) = check_env_provider(usages) {
            return Err(usage_rule_error(rule));
        }
    }
    Ok(())
}

/// Phrases a broken usage rule in terms of the credential command flags.
fn usage_rule_error(rule: UsageRuleViolation) -> AppError {
    AppError::Usage(match rule {
        UsageRuleViolation::Empty => "at least one --usage is required".to_owned(),
        UsageRuleViolation::Duplicate { usage, .. } => {
            format!("--usage {} was specified more than once", usage.token())
        }
        UsageRuleViolation::AuthenticationCombined => {
            "--usage environment, fill and stdin cannot be combined with authentication usages"
                .to_owned()
        }
        UsageRuleViolation::InjectAsMissing => {
            "--usage environment requires --inject-as <ENV>".to_owned()
        }
        UsageRuleViolation::InjectAsForbidden => {
            "--inject-as is available only with --usage environment".to_owned()
        }
        UsageRuleViolation::EnvProviderAuthentication => {
            "the env provider cannot be used for sudo or SSH password authentication".to_owned()
        }
    })
}

fn insert_usages(definition: &mut Table, usages: &[CredentialUsage]) {
    // Preserve legacy output for the implicit default; explicit CLI usage is
    // normalized by the request and emitted for every new definition.
    let mut values = toml_edit::Array::new();
    for usage in usages {
        values.push(usage.token());
    }
    definition.insert("usages", Item::Value(Value::Array(values)));
}

fn reject_environment_references(config: &Config, credential_name: &str) -> Result<(), AppError> {
    for profile in &config.profiles {
        for (entry_name, value) in &profile.entries {
            let Some(entry) = value.as_table() else {
                continue;
            };
            if matches!(
                entry.get("kind").and_then(toml::Value::as_str),
                Some("sudo-target" | "login")
            ) {
                continue;
            }
            let mut found = false;
            super::validate::walk_entry_references(entry, &mut |_, reference| {
                if reference.is_ok_and(|reference| reference.name == credential_name) {
                    found = true;
                }
            });
            if found {
                return Err(AppError::Usage(format!("credential '{credential_name}' is referenced by profiles.{profile_name}.{entry_name} for environment injection; remove that reference before changing its usage", profile_name = profile.name)));
            }
        }
    }
    Ok(())
}

/// Serializes agentenv's own config writers. Each write command holds it
/// from reading the file until its replacement is written, and
/// `credential remove --delete-stored` holds it until the stored value's
/// deletion has an outcome, so no other agentenv write can interleave. The
/// lock lives on a hidden sibling file, `.<config file name>.agentenv-lock`,
/// that is created on first use and never removed, because removing a lock
/// file lets two writers lock different files. Readers take no lock: they
/// always see a complete file because writes replace it atomically.
struct ConfigWriteLock {
    _file: fs::File,
}

impl ConfigWriteLock {
    fn acquire(config: &Path) -> Result<Self, AppError> {
        let failed = |message: String| config_error(config.display().to_string(), message);
        let (Some(directory), Some(name)) = (config.parent(), config.file_name()) else {
            return Err(failed("the config path has no parent directory".to_owned()));
        };
        let mut lock_name = std::ffi::OsString::from(".");
        lock_name.push(name);
        lock_name.push(".agentenv-lock");
        let mut options = fs::OpenOptions::new();
        options.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(directory.join(lock_name))
            .map_err(|error| failed(format!("cannot open the config write lock: {error}")))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                eprintln!(
                    "Waiting for another agentenv command to finish writing {}.",
                    config.display()
                );
                file.lock().map_err(|error| {
                    failed(format!("cannot lock the config file for writing: {error}"))
                })?;
            }
            Err(fs::TryLockError::Error(error)) => {
                return Err(failed(format!(
                    "cannot lock the config file for writing: {error}"
                )))
            }
        }
        Ok(Self { _file: file })
    }
}

/// A loaded, pre-validated config file ready for one mutation.
struct LoadedDocument {
    /// The fully symlink-resolved file being replaced.
    resolved_path: PathBuf,
    /// Unix permission bits of the existing file.
    #[cfg_attr(not(unix), allow(dead_code))]
    mode: Option<u32>,
    /// Held until the mutation is written or abandoned.
    lock: ConfigWriteLock,
    /// The file contents as read, before the mutation.
    original: String,
    /// The format-preserving document the mutation edits.
    document: DocumentMut,
    /// The typed model of the pre-mutation file (profile and credential
    /// lookups).
    config: Config,
}

impl LoadedDocument {
    /// Locates, symlink-resolves, reads, parses, and pre-validates the
    /// config file (AC-001.5, EDGE-001, EDGE-013).
    fn load(env: &impl Fn(&str) -> Option<String>) -> Result<Self, AppError> {
        let path = super::locate::resolve_path(None, env)?;
        let resolved_path = resolve_existing_target(&path)?;
        let lock = ConfigWriteLock::acquire(&resolved_path)?;
        let text = fs::read_to_string(&resolved_path).map_err(|error| {
            config_error(
                resolved_path.display().to_string(),
                format!("cannot read the config file: {error}"),
            )
        })?;
        let root = super::parse_config(&resolved_path, &text)?;
        let config = validate::decode(&root).map_err(AppError::Config)?;
        let document = text.parse::<DocumentMut>().map_err(|error| {
            // The text already parsed as TOML above; a divergence between the
            // two parsers is surfaced explicitly, without echoing source.
            config_error(
                resolved_path.display().to_string(),
                format!(
                    "cannot parse the config file for editing{}: {}",
                    error
                        .span()
                        .map(|span| {
                            let (line, column) = super::line_column(&text, span.start);
                            format!(" (line {line}, column {column})")
                        })
                        .unwrap_or_default(),
                    error.message()
                ),
            )
        })?;
        let mode = file_mode(&resolved_path)?;
        Ok(Self {
            resolved_path,
            mode,
            lock,
            original: text,
            document,
            config,
        })
    }

    /// Serializes the mutated document, re-validates it with the same rule
    /// set as reads, and atomically replaces the file (SPEC-001).
    fn validate_and_persist(self) -> Result<(), AppError> {
        let text = self.validated_text()?;
        atomic_replace(&self.resolved_path, &text, self.mode)
    }

    /// Long edits may wait for another process or for user input. Detect
    /// external changes that bypass the agentenv writer lock.
    fn publish_if_current(&self, text: &str) -> Result<(), AppError> {
        if read_current(&self.resolved_path)? != self.original {
            return Err(config_error(
                self.resolved_path.display().to_string(),
                "the configuration changed during this operation. Review the current file before retrying".into(),
            ));
        }
        atomic_replace(&self.resolved_path, text, self.mode)
    }

    /// Serializes the mutated document and re-validates it without writing.
    fn validated_text(&self) -> Result<String, AppError> {
        let text = self.document.to_string();
        let root = super::parse_config(&self.resolved_path, &text)?;
        validate::decode(&root).map_err(AppError::Config)?;
        Ok(text)
    }
}

/// Resolves the config path for a mutation: the full symlink chain for an
/// existing file, an `agentenv init` hint when the file is missing, and an
/// explicit refusal for a dangling symlink.
fn resolve_existing_target(path: &Path) -> Result<PathBuf, AppError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Err(config_error(
            path.display().to_string(),
            "the config path is a directory, not a file; point AGENTENV_FILE at a regular file"
                .to_owned(),
        )),
        Ok(_) => fs::canonicalize(path).map_err(|error| {
            let message = if error.kind() == std::io::ErrorKind::NotFound {
                "the config path is a symlink to a nonexistent target; fix or remove the \
                 symlink"
                    .to_owned()
            } else {
                format!("cannot resolve the config path: {error}")
            };
            config_error(path.display().to_string(), message)
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(config_error(
            path.display().to_string(),
            "config file not found; run 'agentenv init' to create it or point AGENTENV_FILE \
             at an existing file"
                .to_owned(),
        )),
        Err(error) => Err(config_error(
            path.display().to_string(),
            format!("cannot inspect the config file: {error}"),
        )),
    }
}

/// Resolves the profile name a `set` writes to (AC-002.4 / AC-002.5).
fn resolve_write_profile(
    config: &Config,
    profile_flag: Option<&str>,
    create_profile: Option<&str>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<String, AppError> {
    if create_profile.is_some() {
        let Some(flag) = profile_flag else {
            return Err(AppError::Usage(
                "--create-profile requires an explicit --profile <name> naming the profile to \
                 create"
                    .to_owned(),
            ));
        };
        if flag.is_empty() {
            return Err(AppError::Usage(
                "--profile requires a profile name; run 'agentenv list --profiles' to see the \
                 defined profiles"
                    .to_owned(),
            ));
        }
        if config.profile(flag).is_some() {
            return Err(AppError::Usage(format!(
                "profile '{flag}' already exists; drop --create-profile to write into it"
            )));
        }
        return Ok(flag.to_owned());
    }
    let env_profile = super::env_value(env, "AGENTENV_PROFILE");
    Ok(config
        .select_profile(profile_flag, env_profile.as_deref(), None)?
        .name
        .clone())
}

/// Builds the TOML value for a `set` from its `--type` selection. Parse
/// failures are usage errors that do not echo the value (SPEC-006).
fn build_value(spec: &ValueSpec) -> Result<Value, AppError> {
    match spec {
        ValueSpec::String(text) => Ok(Value::from(text.as_str())),
        ValueSpec::Int(text) => text.parse::<i64>().map(Value::from).map_err(|_| {
            AppError::Usage(
                "--type int requires an integer value; the given value does not parse".to_owned(),
            )
        }),
        ValueSpec::Float(text) => {
            let keyword = matches!(
                text.as_str(),
                "inf" | "+inf" | "-inf" | "nan" | "+nan" | "-nan"
            );
            match text.parse::<f64>() {
                Ok(value) if keyword || value.is_finite() => Ok(Value::from(value)),
                // A finite literal overflowing to infinity is the float twin
                // of the JSON integer-range refusal.
                Ok(_) => Err(AppError::Usage(
                    "--type float overflows the TOML float range; write 'inf' or '-inf' \
                     explicitly if that is the intent"
                        .to_owned(),
                )),
                Err(_) => Err(AppError::Usage(
                    "--type float requires a floating-point value; the given value does not \
                     parse"
                        .to_owned(),
                )),
            }
        }
        ValueSpec::Bool(text) => match text.as_str() {
            "true" => Ok(Value::from(true)),
            "false" => Ok(Value::from(false)),
            _ => Err(AppError::Usage(
                "--type bool requires 'true' or 'false'".to_owned(),
            )),
        },
        ValueSpec::Json(text) => {
            let json: serde_json::Value = serde_json::from_str(text).map_err(|_| {
                AppError::Usage(
                    "--type json requires a valid JSON value; the given value does not parse"
                        .to_owned(),
                )
            })?;
            json_to_toml(&json)
        }
    }
}

/// Converts a JSON value to a `toml_edit` value: objects become inline
/// tables, `null` is refused (EDGE-004).
fn json_to_toml(json: &serde_json::Value) -> Result<Value, AppError> {
    match json {
        serde_json::Value::Null => Err(AppError::Usage(
            "--type json does not accept null: TOML has no null value".to_owned(),
        )),
        serde_json::Value::Bool(boolean) => Ok(Value::from(*boolean)),
        serde_json::Value::Number(number) => {
            // With arbitrary_precision the original literal is available, so
            // an integer-formed literal either fits i64 or is refused - it
            // never silently becomes a lossy float.
            let literal = number.as_str();
            if literal.contains(['.', 'e', 'E']) {
                number.as_f64().map(Value::from).ok_or_else(|| {
                    AppError::Usage(
                        "--type json number cannot be represented as a TOML float".to_owned(),
                    )
                })
            } else {
                literal.parse::<i64>().map(Value::from).map_err(|_| {
                    AppError::Usage(
                        "--type json integer is out of the TOML integer range".to_owned(),
                    )
                })
            }
        }
        serde_json::Value::String(text) => Ok(Value::from(text.as_str())),
        serde_json::Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(json_to_toml(item)?);
            }
            Ok(Value::Array(array))
        }
        serde_json::Value::Object(fields) => {
            let mut table = toml_edit::InlineTable::new();
            for (key, item) in fields {
                table.insert(key, json_to_toml(item)?);
            }
            Ok(Value::InlineTable(table))
        }
    }
}

/// Sets `value` at `segments` below `profile`, creating missing intermediate
/// tables (marked implicit) and carrying decor over replaced values. A leaf
/// that currently holds a structural table is refused: `set` writes exactly
/// one value and never silently deletes a table's contents.
fn set_at_path(
    profile: &mut dyn TableLike,
    profile_path: &str,
    segments: &Segments,
    value: Value,
) -> Result<(), AppError> {
    let parts = segments.as_slice();
    let mut current = profile;
    let mut current_path = profile_path.to_owned();
    for segment in &parts[..parts.len() - 1] {
        current_path = format!("{current_path}.{segment}");
        current = ensure_table(current, segment, &current_path)?;
    }
    let key = &parts[parts.len() - 1];
    match current.get_mut(key) {
        Some(Item::Table(_))
        | Some(Item::ArrayOfTables(_))
        | Some(Item::Value(Value::InlineTable(_))) => {
            return Err(AppError::NotFound(format!(
                "'{current_path}.{key}' is a table, not a single value; set a field inside it, \
                 or remove it first with 'agentenv unset {}'",
                segments.render()
            )));
        }
        Some(Item::Value(existing)) => {
            // AC-001.6: a replaced value keeps its decor (trailing comment,
            // spacing).
            let decor = existing.decor().clone();
            *existing = value;
            *existing.decor_mut() = decor;
        }
        Some(Item::None) | None => {
            current.insert(key, Item::Value(value));
        }
    }
    Ok(())
}

/// Removes the item at `segments` below `profile` (AC-003.1..3).
fn remove_at_path(
    profile: &mut dyn TableLike,
    profile_path: &str,
    segments: &Segments,
) -> Result<(), AppError> {
    let parts = segments.as_slice();
    let mut current = profile;
    let mut current_path = profile_path.to_owned();
    for segment in &parts[..parts.len() - 1] {
        current_path = format!("{current_path}.{segment}");
        current = match current.get_mut(segment) {
            Some(item) => match item.as_table_like_mut() {
                Some(table) => table,
                None => return Err(value_not_table(&current_path)),
            },
            None => return Err(not_found_path(&current_path)),
        };
    }
    let key = &parts[parts.len() - 1];
    if current.remove(key).is_none() {
        return Err(not_found_path(&format!("{current_path}.{key}")));
    }
    Ok(())
}

/// Gets or creates the table at `key` inside `parent`. Traversal accepts
/// standard and inline tables alike (the read path resolves both). A created
/// table is marked implicit so no header materializes unless it gains direct
/// values; an existing non-table value is an exit-3 conflict (AC-002.6).
fn ensure_table<'a>(
    parent: &'a mut dyn TableLike,
    key: &str,
    key_path: &str,
) -> Result<&'a mut dyn TableLike, AppError> {
    if parent.get(key).is_none() {
        let mut table = Table::new();
        table.set_implicit(true);
        // An inline-table parent converts the item to an inline table on
        // insert, so both parent kinds stay internally consistent.
        parent.insert(key, Item::Table(table));
    }
    match parent.get_mut(key).and_then(Item::as_table_like_mut) {
        Some(table) => Ok(table),
        None => Err(value_not_table(key_path)),
    }
}

/// The traversal conflict: a present, non-table item blocks a deeper path.
fn value_not_table(path: &str) -> AppError {
    AppError::NotFound(format!(
        "'{path}' holds a value, not a table; a deeper path cannot be created beneath it; \
         remove the value first with 'agentenv unset'"
    ))
}

/// Descends through existing tables (standard or inline) only, without
/// creating anything.
fn existing_table_like_mut<'a>(
    root: &'a mut dyn TableLike,
    keys: &[String],
) -> Option<&'a mut dyn TableLike> {
    let mut current = root;
    for key in keys {
        current = current.get_mut(key)?.as_table_like_mut()?;
    }
    Some(current)
}

fn not_found_path(path: &str) -> AppError {
    AppError::NotFound(format!(
        "'{path}' does not resolve to an existing table or field; run 'agentenv list' to \
         inspect the active profile"
    ))
}

fn string_item(text: &str) -> Item {
    Item::Value(Value::from(text))
}

fn config_error(path: String, message: String) -> AppError {
    AppError::Config(vec![Violation { path, message }])
}

/// The existing file's permission bits; a metadata failure surfaces instead
/// of silently narrowing the replacement to 0600 (AC-001.3).
fn file_mode(path: &Path) -> Result<Option<u32>, AppError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path)
            .map(|metadata| Some(metadata.mode() & 0o777))
            .map_err(|error| {
                config_error(
                    path.display().to_string(),
                    format!("cannot read config-file permissions: {error}"),
                )
            })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(None)
    }
}

/// Atomically replaces `path` with `content` through an owner-only
/// temporary file in the same directory, carrying over `mode` (AC-001.3,
/// AC-001.4).
fn atomic_replace(path: &Path, content: &str, mode: Option<u32>) -> Result<(), AppError> {
    crate::fs_atomic::replace(path, content.as_bytes(), mode).map_err(|failure| {
        let error = &failure.error;
        let message = match failure.stage {
            Stage::NoParent => "the config path has no parent directory".to_owned(),
            Stage::NoFileName => "the config path has no file name".to_owned(),
            Stage::Create if error.kind() == std::io::ErrorKind::AlreadyExists => format!(
                "cannot create a temporary file for the write: {error}; a leftover temporary file from an interrupted write may exist - remove it and retry"
            ),
            Stage::Create => format!("cannot create a temporary file for the write: {error}"),
            Stage::Write => format!("cannot write the updated config file: {error}"),
            Stage::Permissions => format!("cannot preserve config-file permissions: {error}"),
            Stage::Flush => format!("cannot flush the updated config file: {error}"),
            Stage::Rename => format!("cannot replace the config file: {error}"),
        };
        config_error(path.display().to_string(), message)
    })
}

/// Creates a brand-new file with exact 0600 bits on Unix (SPEC-004), fsyncs
/// it and its directory.
fn write_new_file(path: &Path, content: &str) -> Result<(), AppError> {
    crate::fs_atomic::create_new(path, content.as_bytes()).map_err(|failure| {
        let error = &failure.error;
        let message = match failure.stage {
            Stage::NoParent | Stage::NoFileName | Stage::Create => {
                format!("cannot create the config file: {error}")
            }
            Stage::Permissions => format!("cannot set config-file permissions: {error}"),
            Stage::Write => format!("cannot write the config file: {error}"),
            Stage::Flush | Stage::Rename => format!("cannot flush the config file: {error}"),
        };
        config_error(path.display().to_string(), message)
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::*;

    const COMMENTED_CONFIG: &str = "# top comment\nversion = 1\ndefault_profile = \"work\"\n\n\
        [profiles.work]\ndescription = \"Work env.\"  # profile note\n\n\
        [profiles.work.llm]\ndescription = \"LLM entry.\"\n\
        endpoint = \"https://old.example.com/v1\"  # prod\nmodel = \"m1\"\n";

    fn staged(content: &str) -> (TempDir, PathBuf, impl Fn(&str) -> Option<String>) {
        let dir = TempDir::new().expect("a temp dir");
        let path = dir.path().join("config.toml");
        fs::write(&path, content).expect("the config file is written");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
                .expect("permissions are set");
        }
        let path_text = path.display().to_string();
        let env = move |name: &str| match name {
            "AGENTENV_FILE" => Some(path_text.clone()),
            _ => None,
        };
        (dir, path, env)
    }

    fn set_request(path: &str, value: ValueSpec) -> SetRequest {
        SetRequest {
            profile_flag: None,
            path: path.to_owned(),
            value,
            description: None,
            create_profile: None,
        }
    }

    #[test]
    fn set_preserves_comments_blank_lines_and_decor() {
        // AC-001.1 + AC-001.6.
        let (_dir, path, env) = staged(COMMENTED_CONFIG);
        set(
            set_request(
                "llm.endpoint",
                ValueSpec::String("https://new.example.com/v1".to_owned()),
            ),
            &env,
            None,
        )
        .expect("the set succeeds");
        let after = fs::read_to_string(&path).expect("the file reads");
        assert!(after.contains("# top comment\n"), "{after}");
        assert!(after.contains("description = \"Work env.\"  # profile note\n"));
        assert!(
            after.contains("endpoint = \"https://new.example.com/v1\"  # prod\n"),
            "trailing decor survives the replacement: {after}"
        );
        assert!(after.contains("model = \"m1\"\n"));
    }

    #[test]
    fn refused_mutation_leaves_the_file_byte_identical() {
        // AC-001.2: a new entry without a description fails validation.
        let (_dir, path, env) = staged(COMMENTED_CONFIG);
        let before = fs::read_to_string(&path).expect("the file reads");
        let error = set(
            set_request("newentry.field", ValueSpec::String("x".to_owned())),
            &env,
            None,
        )
        .expect_err("the set is refused");
        match &error {
            AppError::Config(violations) => {
                assert!(
                    violations
                        .iter()
                        .any(|violation| violation.path.contains("newentry.description")),
                    "the violation names the missing description: {violations:?}"
                );
            }
            other => panic!("expected a config error, got {other:?}"),
        }
        let after = fs::read_to_string(&path).expect("the file reads");
        assert_eq!(before, after, "the refused write left the file untouched");
    }

    #[cfg(unix)]
    #[test]
    fn successful_write_preserves_permission_bits() {
        // AC-001.3 + EDGE-010 (0400 is a 0600 subset; 0640 is broader).
        use std::os::unix::fs::PermissionsExt;
        for mode in [0o600u32, 0o640] {
            let (_dir, path, env) = staged(COMMENTED_CONFIG);
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod works");
            set(
                set_request("llm.model", ValueSpec::String("m2".to_owned())),
                &env,
                None,
            )
            .expect("the set succeeds");
            let bits = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
            assert_eq!(bits, mode, "bits survive the replacement");
        }
    }

    #[test]
    fn pre_existing_invalid_file_is_refused_before_mutation() {
        // AC-001.5.
        let (_dir, path, env) = staged("version = 1\n[profiles.work]\n");
        let before = fs::read_to_string(&path).expect("the file reads");
        let error = set(
            set_request("llm.endpoint", ValueSpec::String("x".to_owned())),
            &env,
            None,
        )
        .expect_err("the pre-existing problem is refused");
        assert!(matches!(error, AppError::Config(_)), "{error:?}");
        let after = fs::read_to_string(&path).expect("the file reads");
        assert_eq!(before, after);
    }

    #[test]
    fn missing_file_names_the_init_remedy() {
        // EDGE-001.
        let dir = TempDir::new().expect("a temp dir");
        let path_text = dir.path().join("absent.toml").display().to_string();
        let env = move |name: &str| match name {
            "AGENTENV_FILE" => Some(path_text.clone()),
            _ => None,
        };
        let error = set(
            set_request("llm.endpoint", ValueSpec::String("x".to_owned())),
            &env,
            None,
        )
        .expect_err("the missing file is refused");
        match &error {
            AppError::Config(violations) => {
                assert!(
                    violations[0].message.contains("agentenv init"),
                    "{violations:?}"
                );
            }
            other => panic!("expected a config error, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_config_replaces_the_resolved_target() {
        // EDGE-005.
        let (dir, real_path, _unused_env) = staged(COMMENTED_CONFIG);
        let link_path = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&real_path, &link_path).expect("the symlink is created");
        let link_text = link_path.display().to_string();
        let env = move |name: &str| match name {
            "AGENTENV_FILE" => Some(link_text.clone()),
            _ => None,
        };
        set(
            set_request("llm.model", ValueSpec::String("m3".to_owned())),
            &env,
            None,
        )
        .expect("the set succeeds through the symlink");
        assert!(
            fs::symlink_metadata(&link_path)
                .expect("link metadata")
                .file_type()
                .is_symlink(),
            "the symlink is preserved"
        );
        let target_content = fs::read_to_string(&real_path).expect("the target reads");
        assert!(
            target_content.contains("model = \"m3\""),
            "{target_content}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_is_refused() {
        // EDGE-013.
        let dir = TempDir::new().expect("a temp dir");
        let link_path = dir.path().join("link.toml");
        std::os::unix::fs::symlink(dir.path().join("gone.toml"), &link_path)
            .expect("the symlink is created");
        let link_text = link_path.display().to_string();
        let env = move |name: &str| match name {
            "AGENTENV_FILE" => Some(link_text.clone()),
            _ => None,
        };
        let error = set(
            set_request("llm.model", ValueSpec::String("x".to_owned())),
            &env,
            None,
        )
        .expect_err("the dangling symlink is refused");
        match &error {
            AppError::Config(violations) => {
                assert!(violations[0].message.contains("symlink"), "{violations:?}");
            }
            other => panic!("expected a config error, got {other:?}"),
        }
    }

    #[test]
    fn implicit_parents_gain_no_headers() {
        // AC-001.1: profiles/work exist only through dotted headers; a set
        // must not materialize [profiles] or [profiles.work].
        let (_dir, path, env) = staged(COMMENTED_CONFIG);
        set(
            set_request("llm.model", ValueSpec::String("m4".to_owned())),
            &env,
            None,
        )
        .expect("the set succeeds");
        let after = fs::read_to_string(&path).expect("the file reads");
        assert!(!after.contains("[profiles]\n"), "{after}");
        assert!(after.contains("[profiles.work]\n"), "{after}");
    }

    const REMOVABLE: &str = "version = 1\n\n[credentials.old]\ndescription = \"d\"\nprovider = \"keychain\"\nservice = \"s\"\naccount = \"a\"\ninject_as = \"OLD\"\n";

    #[test]
    fn publishing_a_removal_refuses_a_file_changed_after_preparation() {
        let (_dir, path, env) = staged(REMOVABLE);
        let prepared = prepare_credential_remove("old", &env).expect("the removal prepares");
        let edited = format!("{REMOVABLE}# edited concurrently\n");
        fs::write(&path, &edited).expect("the file is edited");

        assert!(prepared.publish().is_err(), "a changed file is refused");
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    }

    #[test]
    fn a_published_removal_restores_only_its_own_write() {
        let (_dir, path, env) = staged(REMOVABLE);
        let published = prepare_credential_remove("old", &env)
            .and_then(PreparedCredentialRemoval::publish)
            .expect("the removal publishes");
        assert!(!fs::read_to_string(&path)
            .unwrap()
            .contains("[credentials.old]"));
        assert!(published.is_current().unwrap());
        published.restore().expect("the definition is restored");
        assert_eq!(fs::read_to_string(&path).unwrap(), REMOVABLE);

        let published = prepare_credential_remove("old", &env)
            .and_then(PreparedCredentialRemoval::publish)
            .expect("the removal publishes again");
        let edited = format!("{}# edited later\n", fs::read_to_string(&path).unwrap());
        fs::write(&path, &edited).expect("the file is edited");
        assert!(!published.is_current().unwrap());
        assert!(
            published.restore().is_err(),
            "a later edit is never overwritten"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    }
}
