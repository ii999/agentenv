//! Apply a set of explicit project choices as one validated configuration edit.
use super::{
    build_value, ensure_table, resolve_write_profile, set_at_path, string_item,
    upgrade_sensitive_violations, AppError, Item, LoadedDocument, Segments, TableLike, ValueSpec,
};
use crate::config::{self, CredentialRef};
use crate::project::{self, model::ProjectFileMeta, ProjectContext};
use std::path::Path;
use toml_edit::DocumentMut;

pub enum Choice {
    Field(Segments, ValueSpec),
    Bind(Segments, String),
    Copy { target: String, source: Segments },
}

pub fn apply(
    cwd: &Path,
    approved: &ProjectContext,
    flag: Option<&str>,
    create_profile: Option<&str>,
    choices: Vec<Choice>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<(), AppError> {
    let ProjectContext::Trusted { meta, .. } = approved else {
        return Err(AppError::ProjectTrust(
            "approve the current project before setup".into(),
        ));
    };
    // A second writer may have held the configuration lock for the entire
    // time a user was reviewing a different project file.
    let confirm_approval = || {
        if &project::resolve(cwd, env)? != approved {
            return Err(AppError::ProjectTrust("project approval changed before setup could save. Review 'agentenv project status' and retry".into()));
        }
        Ok(())
    };
    let path = config::locate::resolve_path(None, env)?;
    if let Some(description) = create_profile {
        if matches!(std::fs::symlink_metadata(&path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            let Some(name) = flag.filter(|profile| !profile.is_empty()) else {
                return Err(AppError::Usage(
                    "--create-profile requires --profile NAME".into(),
                ));
            };
            let mut document = DocumentMut::new();
            document["version"] = toml_edit::value(1);
            populate(&mut document, name, Some(description), meta, choices)?;
            let text = document.to_string();
            let root = config::parse_config(&path, &text)?;
            config::validate::decode(&root)
                .map_err(AppError::Config)
                .map_err(upgrade_sensitive_violations)?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    super::config_error(
                        parent.display().to_string(),
                        format!("cannot create the config directory: {error}"),
                    )
                })?;
            }
            confirm_approval()?;
            return super::write_new_file(&path, &text);
        }
    }
    let mut loaded = LoadedDocument::load(env)?;
    let profile = if create_profile.is_some() {
        resolve_write_profile(&loaded.config, flag, create_profile, env)?
    } else {
        loaded
            .config
            .select_profile(flag, env("AGENTENV_PROFILE").as_deref(), meta.pin.as_ref())?
            .name
            .clone()
    };
    populate(
        &mut loaded.document,
        &profile,
        create_profile,
        meta,
        choices,
    )?;
    let text = loaded
        .validated_text()
        .map_err(upgrade_sensitive_violations)?;
    confirm_approval()?;
    loaded.publish_if_current(&text)
}

fn populate(
    document: &mut DocumentMut,
    profile: &str,
    create_profile: Option<&str>,
    meta: &ProjectFileMeta,
    choices: Vec<Choice>,
) -> Result<(), AppError> {
    let required = |name: &str| {
        meta.requires.iter().find(|req| req.entry == name)
        .ok_or_else(|| AppError::Usage(format!("the project does not require '{name}'. Use 'agentenv set' for unrelated changes")))
    };
    let mut edits = Vec::new();
    for choice in choices {
        match choice {
            Choice::Copy { target, source } => {
                required(&target)?;
                let [from, entry] = source.as_slice() else {
                    return Err(AppError::Usage(
                        "--from requires ENTRY=PROFILE.ENTRY".into(),
                    ));
                };
                let item = document
                    .get("profiles")
                    .and_then(|profiles| profiles.get(from))
                    .and_then(|p| p.get(entry))
                    .filter(|item| item.is_table_like())
                    .ok_or_else(|| {
                        AppError::NotFound(format!(
                            "no entry '{}' to copy. Run 'agentenv list --profiles'",
                            source.render()
                        ))
                    })?;
                edits.push((target, None, item.clone()));
            }
            Choice::Field(path, spec) => {
                let value = build_value(&spec)?;
                edits.push((path.as_slice()[0].clone(), Some(path), Item::Value(value)));
            }
            Choice::Bind(path, name) => {
                let text = format!("credential://{name}");
                CredentialRef::parse(&text).map_err(|_| {
                    AppError::Usage(
                        "--bind requires a credential name, optionally followed by ?as=ENV".into(),
                    )
                })?;
                edits.push((path.as_slice()[0].clone(), Some(path), string_item(&text)));
            }
        }
    }
    let profiles = ensure_table(document.as_table_mut(), "profiles", "profiles")?;
    let target = ensure_table(profiles, profile, &format!("profiles.{profile}"))?;
    if let Some(description) = create_profile {
        target.insert("description", string_item(description));
    }
    let mut created = Vec::new();
    for (entry, path, item) in edits {
        let requirement = required(&entry)?;
        let Some(path) = path else {
            if target.contains_key(&entry) {
                return Err(AppError::Usage(format!(
                    "'{entry}' already exists. Setup only copies missing entries"
                )));
            }
            target.insert(&entry, item);
            continue;
        };
        if path.len() < 2 {
            return Err(AppError::Usage(
                "specify an entry and a field, e.g. --set llm.model=example".into(),
            ));
        }
        if !target.contains_key(&entry) {
            created.push(requirement);
        }
        if has_path(target, &path) {
            return Err(AppError::Usage(format!(
                "'{}' already exists. Use 'agentenv set' to replace an existing value",
                path.render()
            )));
        }
        let Item::Value(value) = item else {
            unreachable!("field edits hold TOML values")
        };
        set_at_path(target, &format!("profiles.{profile}"), &path, value)?;
    }
    for requirement in created {
        let table = ensure_table(target, &requirement.entry, &requirement.entry)?;
        if !table.contains_key("description") {
            table.insert("description", string_item(&requirement.reason));
        }
    }
    Ok(())
}

fn has_path(table: &dyn TableLike, path: &Segments) -> bool {
    let mut current = table;
    for (index, key) in path.as_slice().iter().enumerate() {
        let Some(item) = current.get(key) else {
            return false;
        };
        if index + 1 == path.len() {
            return true;
        }
        let Some(subtable) = item.as_table_like() else {
            return true;
        };
        current = subtable;
    }
    false
}
