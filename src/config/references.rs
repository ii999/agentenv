//! Reference and store identity information shared by readers and writers.
use super::{Config, CredentialDef, CredentialRef, CredentialUsage, Provider};
use crate::path::render_segments;

#[derive(Debug, serde::Serialize)]
pub struct CredentialUse {
    pub profile: String,
    pub entry: String,
    pub path: String,
    pub usage: &'static str,
    pub target: Option<String>,
}

impl CredentialDef {
    pub fn injection_target<'a>(&'a self, reference: &'a CredentialRef) -> Option<&'a str> {
        self.permits(CredentialUsage::Environment)
            .then(|| {
                reference
                    .target_override
                    .as_deref()
                    .or(self.inject_as.as_deref())
            })
            .flatten()
    }
}

impl Config {
    pub fn references(&self, definition: &CredentialDef) -> Vec<CredentialUse> {
        let mut uses = Vec::new();
        for profile in &self.profiles {
            for (entry_name, value) in &profile.entries {
                let entry = value.as_table().expect("validated profile entry");
                let prefix = render_segments(["profiles", &profile.name, entry_name].into_iter());
                super::validate::walk_entry_references(entry, &mut |path, reference| {
                    let Ok(reference) = reference else { return };
                    if reference.name != definition.name {
                        return;
                    }
                    let usage = match entry.get("kind").and_then(toml::Value::as_str) {
                        Some("sudo-target") if path == "sudo.credential" => "sudo",
                        Some("sudo-target") => "ssh-password",
                        Some("login") => "fill",
                        _ => "environment",
                    };
                    uses.push(CredentialUse {
                        profile: profile.name.clone(),
                        entry: entry_name.clone(),
                        path: format!("{prefix}.{path}"),
                        usage,
                        target: if usage == "environment" {
                            definition.injection_target(reference).map(str::to_owned)
                        } else {
                            None
                        },
                    });
                });
            }
        }
        uses
    }

    pub fn sharing_store(&self, definition: &CredentialDef) -> Vec<String> {
        self.credentials
            .iter()
            .filter(|other| other.name != definition.name)
            .filter(|other| match (&definition.provider, &other.provider) {
                (
                    Provider::Keychain { service, account },
                    Provider::Keychain {
                        service: s,
                        account: a,
                    },
                ) => crate::credential::same_keychain_item((s, a), (service, account)),
                (Provider::Vault { slot }, Provider::Vault { slot: second }) => slot == second,
                _ => false,
            })
            .map(|other| other.name.clone())
            .collect()
    }
}
