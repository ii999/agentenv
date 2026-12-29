//! Vault administration returns status and names only. No credential or
//! backup passphrase crosses the reporting boundary.
use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};

use agentenv::config::{self, write::vault as transfer, Config, Provider};
use agentenv::credential::vault;
use agentenv::error::AppError;
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use time::{OffsetDateTime, UtcOffset};
use zeroize::Zeroizing;

use super::{json_line, Output};

const LOCKED: &str = if cfg!(target_os = "macos") {
    "Privileged access is locked. The next use requires Touch ID.\n"
} else if cfg!(windows) {
    "Privileged access is locked. The next use requires Windows verification. Run 'agentenv vault preflight' to check availability.\n"
} else {
    "Privileged access is locked. The next use requires platform identity confirmation.\n"
};

#[derive(Debug, Args)]
pub struct VaultArgs {
    #[command(subcommand)]
    command: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Check Windows desktop, verification and local key storage without opening the vault.
    #[cfg(windows)]
    Preflight {
        /// Test a real identity confirmation without granting privileged access.
        #[arg(long)]
        verify: bool,
    },
    /// Initialize a private encrypted vault, or verify an existing one.
    Init,
    /// Separate the security domains of a version 1 vault after identity confirmation.
    Upgrade {
        #[command(flatten)]
        domains: Domains,
        /// Preview configured slot assignments without unlocking or writing the vault.
        #[arg(long)]
        dry_run: bool,
    },
    /// Authorize all privileged slots for 24 hours, or reuse the current deadline.
    Unlock,
    /// Confirm your identity again to restart an active 24-hour authorization.
    Renew,
    /// Revoke the shared authorization after any in-flight vault operation finishes.
    Lock,
    /// Rotate both master keys and preserve the previous encrypted file for recovery.
    #[command(visible_alias = "rotate")]
    RotateKey,
    /// Permanently remove the keys for a preserved previous file after verification.
    RetireKey {
        /// Previous encrypted file reported by upgrade, restore or rotate-key.
        previous: PathBuf,
        /// Confirm that old copies using this generation will be unreadable.
        #[arg(long, required = true)]
        yes: bool,
    },
    /// Inspect local storage without unlocking it unless --verify is set.
    Status {
        /// Authenticate the file and compare its slots to the current config.
        #[arg(long)]
        verify: bool,
    },
    /// Copy selected keychain entries and switch the configuration after readback.
    Migrate {
        #[command(flatten)]
        selection: Selection,
        /// Preview the bindings without accessing any credential or vault key.
        #[arg(long)]
        dry_run: bool,
    },
    /// Review retained originals. Deletion requires --yes and matching values.
    Cleanup {
        #[command(flatten)]
        selection: Selection,
        /// Show retained originals without deleting them (the default).
        #[arg(long, conflicts_with = "yes")]
        dry_run: bool,
        /// Permanently delete verified original keychain items.
        #[arg(long)]
        yes: bool,
    },
    /// Confirm your identity and export a portable encrypted backup.
    #[command(visible_alias = "export")]
    Backup(Archive),
    /// Confirm your identity and restore a portable backup with fresh local keys.
    Restore {
        #[command(flatten)]
        archive: Archive,
        #[command(flatten)]
        domains: Domains,
        /// Preserve the existing encrypted file beside the vault before replacing it.
        #[arg(long)]
        replace: bool,
    },
}

#[derive(Debug, Args)]
struct Domains {
    /// Classify an unbound version 1 slot as ordinary. Repeat as needed.
    #[arg(long, value_name = "SLOT")]
    ordinary_slot: Vec<String>,
    /// Classify an unbound version 1 slot as privileged. Repeat as needed.
    #[arg(long, value_name = "SLOT")]
    privileged_slot: Vec<String>,
}

#[derive(Debug, Args)]
struct Archive {
    /// Encrypted backup file.
    file: PathBuf,
    /// Read the passphrase from a pipe instead of a hidden terminal prompt.
    #[arg(long)]
    passphrase_stdin: bool,
}

#[derive(Debug, Args)]
struct Selection {
    #[arg(
        value_name = "NAME",
        required_unless_present = "all",
        conflicts_with = "all"
    )]
    names: Vec<String>,
    /// Select all applicable credentials in this configuration.
    #[arg(long)]
    all: bool,
    /// Exclude a credential and its aliases from --all. Repeat as needed.
    #[arg(long, requires = "all", value_name = "NAME")]
    exclude: Vec<String>,
    /// Exclude sudo and SSH passwords and their aliases from --all.
    #[arg(long, requires = "all")]
    exclude_auth: bool,
}

impl From<Selection> for transfer::Selection {
    fn from(args: Selection) -> Self {
        Self {
            names: args.names,
            all: args.all,
            exclude: args.exclude,
            exclude_auth: args.exclude_auth,
        }
    }
}

pub(super) fn execute(
    args: VaultArgs,
    json_output: bool,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Output, AppError> {
    match perform(args.command, env) {
        Ok((text, report, code)) => Ok(Output {
            status: code,
            stdout: if json_output { json_line(report) } else { text },
            stderr: String::new(),
        }),
        Err(error) if json_output => Ok(Output {
            status: error.exit_code(),
            stderr: String::new(),
            stdout: json_line(json!({
                "version": 1, "status": "failed",
                "reason": match &error {
                    AppError::Usage(_) => json!("usage"),
                    AppError::Config(_) => json!("configuration"),
                    _ => super::credential::failure_reason(&error),
                },
                "message": error.to_string(),
            })),
        }),
        Err(error) => Err(error),
    }
}

fn perform(
    command: Action,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<(String, Value, i32), AppError> {
    let (text, report) = match command {
        #[cfg(windows)]
        Action::Preflight { verify } => return preflight(verify),
        Action::Init => {
            let created = vault::initialize()?;
            let (file, _) = vault::location()?;
            let action = if created { "Created" } else { "Verified" };
            (
                format!("{action} encrypted vault at {}.\n", file.display()),
                json!({"version": 1, "status": "ready", "created": created, "file": file.to_string_lossy()}),
            )
        }
        Action::Status { verify } => return status(verify, env),
        Action::Unlock => authorize(vault::Authorization::Unlock)?,
        Action::Renew => authorize(vault::Authorization::Renew)?,
        Action::Lock => {
            vault::lock()?;
            (LOCKED.into(), json!({"version":1,"status":"locked"}))
        }
        Action::Upgrade { domains, dry_run } => {
            let classification = vault::Classification::load(
                env,
                domains.ordinary_slot,
                domains.privileged_slot,
                dry_run,
            )?;
            if dry_run {
                let mut text = String::new();
                let mut assignments = Vec::new();
                for (slot, privileged) in classification.assignments() {
                    let domain = if *privileged {
                        "privileged"
                    } else {
                        "ordinary"
                    };
                    text.push_str(&format!("{slot} → {domain}\n"));
                    assignments.push(json!({"slot":slot,"domain":domain}));
                }
                text.push_str("This preview uses configuration and declared slots only. The vault was not opened.\n");
                (
                    text,
                    json!({"version":1,"status":"preview","assignments":assignments}),
                )
            } else {
                change_report("upgraded", vault::upgrade(&classification)?)
            }
        }
        Action::RotateKey => change_report("rotated", vault::rotate()?),
        Action::RetireKey { previous, yes: _ } => {
            vault::retire(&previous)?;
            (
                "Retired the previous master keys. The active vault is unchanged.\n".into(),
                json!({"version":1,"status":"retired","previous":previous.to_string_lossy()}),
            )
        }
        Action::Migrate { selection, dry_run } => {
            let bindings = transfer::migrate(&selection.into(), true, dry_run, env)?;
            let mut text = String::new();
            for row in &bindings {
                text.push_str(&format!(
                    "{} → vault slot '{}' ({})\n",
                    row.credential,
                    row.slot,
                    row.usages.join(", ")
                ));
            }
            if dry_run {
                text.push_str(&format!(
                    "{} definitions selected. No values were read or changed.\n",
                    bindings.len()
                ));
            } else {
                text.push_str(&format!(
                    "Migrated {} definitions. Original keychain items were retained.\n",
                    bindings.len()
                ));
            }
            (
                text,
                json!({
                    "version": 1, "status": if dry_run { "preview" } else { "migrated" },
                    "bindings": bindings, "sources_retained": true,
                }),
            )
        }
        Action::Cleanup { selection, yes, .. } => {
            let items = transfer::cleanup(&selection.into(), yes, env)?;
            let mut text = String::new();
            for row in &items {
                text.push_str(&format!(
                    "{} ({}): {}\n",
                    row.credentials.join(", "),
                    row.slots.join(", "),
                    row.status
                ));
            }
            if items.is_empty() {
                text.push_str("No retained keychain items for this selection.\n");
            } else if !yes {
                text.push_str("No items were deleted. Add --yes to compare the copies and delete matching originals.\n");
            }
            (
                text,
                json!({"version": 1, "status": if yes { "complete" } else { "preview" }, "items": items}),
            )
        }
        Action::Backup(archive) => {
            let passphrase = archive.passphrase(true)?;
            let count = vault::backup(&archive.file, &passphrase)?;
            (
                format!("Backed up {count} encrypted items. Keep your configuration and backup passphrase separately.\n"),
                json!({"version": 1, "status": "backed-up", "items": count, "file": archive.file.to_string_lossy()}),
            )
        }
        Action::Restore {
            archive,
            replace,
            domains,
        } => {
            let passphrase = archive.passphrase(false)?;
            let classification = vault::Classification::load(
                env,
                domains.ordinary_slot,
                domains.privileged_slot,
                false,
            )?;
            let change = vault::restore(&archive.file, &passphrase, replace, classification)?;
            change_report("restored", change)
        }
    };
    Ok((text, report, 0))
}

#[cfg(windows)]
fn preflight(verify: bool) -> Result<(String, Value, i32), AppError> {
    let state = vault::windows_preflight(verify)?;
    let mut text = format!(
        "Windows build {}. {}\n",
        state.windows_build,
        state.hello.description()
    );
    let status = if let Some(error) = state.reason {
        text.push_str(&format!("Verification unavailable. {error}.\n"));
        "unavailable"
    } else if state.verified {
        text.push_str("Identity confirmed. This check did not grant privileged access.\n");
        "verified"
    } else {
        text.push_str("Local key storage is available. ");
        if state.hello == vault::HelloStatus::Available {
            text.push_str("Use Windows Hello for identity confirmation.\n");
        } else {
            text.push_str("Choose Windows sign-in to verify the account running agentenv.\n");
        }
        text.push_str("Run 'agentenv vault preflight --verify' to test confirmation without granting access.\n");
        "ready"
    };
    let mut report = json!(state);
    report["version"] = json!(1);
    report["status"] = json!(status);
    if let Some(error) = state.reason {
        report["message"] = json!(error.to_string());
    }
    Ok((text, report, if state.reason.is_some() { 4 } else { 0 }))
}

fn change_report(status: &str, change: vault::Change) -> (String, Value) {
    let mut text=format!(
        "Vault {status}. Verified {} items, including {} privileged. The configuration is unchanged. Run 'agentenv vault status --verify' to check bindings.\n",
        change.items,change.privileged
    );
    if let Some(saved) = &change.previous {
        text.push_str(&format!("Previous encrypted file: {}\nThe previous keys were kept for rollback. Retire them only after verifying recovery.\n", saved.display()));
        if status == "upgraded" {
            text.push_str("The previous version 1 file still uses a single key for all credentials. Retained keychain originals keep their existing access rules.\n");
        }
    }
    (
        text,
        json!({
            "version":1,"status":status,"format_version":2,"items":change.items,
            "privileged_items":change.privileged,
            "previous":change.previous.as_ref().map(|p|p.to_string_lossy()),
        }),
    )
}

fn authorize(action: vault::Authorization) -> Result<(String, Value), AppError> {
    let seconds = vault::authorize(action)?;
    let status = match action {
        vault::Authorization::Unlock => "unlocked",
        vault::Authorization::Renew => "renewed",
    };
    let mut text = format!("Access to all privileged vault slots is {status}.\n");
    let mut report = json!({"version": 1, "status": status});
    authorization_time(OffsetDateTime::now_utc(), seconds, &mut text, &mut report);
    Ok((text, report))
}

// Wall time is a planning estimate. The platform elapsed clock enforces expiry.
fn authorization_time(now: OffsetDateTime, seconds: u64, text: &mut String, report: &mut Value) {
    report["authorization_remaining_seconds"] = json!(seconds);
    if seconds == 0 {
        report["authorization_expires_at"] = Value::Null;
        return;
    }
    let deadline = now.replace_nanosecond(0).expect("zero nanoseconds")
        + std::time::Duration::from_secs(seconds);
    let local = match UtcOffset::local_offset_at(deadline) {
        Ok(offset) => deadline.to_offset(offset),
        Err(_) => {
            text.push_str("Local time is unavailable. The deadline is shown in UTC.\n");
            report["authorization_time_warning"] = json!("local-offset-unavailable");
            deadline
        }
    };
    let expires = agentenv::credential::timestamp(local);
    text.push_str(&format!(
        "Privileged authorization expires in {seconds} seconds (approximately {expires}).\n"
    ));
    report["authorization_expires_at"] = json!(expires);
}

fn status(
    verify: bool,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<(String, Value, i32), AppError> {
    let (path, present) = vault::location()?;
    let mut report = json!({
        "version": 1, "file": path.to_string_lossy(), "initialized": present, "verified": false,
    });
    let mut text = format!("Vault: {}\n", path.display());
    if !present {
        text.push_str(
            "Not initialized. Run 'agentenv vault init' or restore an encrypted backup.\n",
        );
        report["status"] = json!("uninitialized");
        return Ok((text, report, if verify { 4 } else { 0 }));
    }
    if !verify {
        let version = vault::format_hint()?;
        report["format_version"] = json!(version);
        report["upgrade_required"] = json!(version.map(|v| v == 1));
        text.push_str(match version {
            Some(1) => "The file has a version 1 marker. Review 'agentenv vault upgrade --dry-run' before upgrading.\n",
            Some(2) => "Version 2 file present. Use --verify to authenticate it and check bindings.\n",
            _ => "Unrecognized vault marker. Check the file and run 'agentenv vault status --verify'.\n",
        });
        report["status"] = json!("present");
        return Ok((text, report, 0));
    }
    let vault::Inventory {
        slots,
        retained_sources: retained,
        privileged_slots,
        authorization_remaining_seconds,
        #[cfg(windows)]
        ordinary_key_persistence,
    } = vault::inventory()?;
    let observed = OffsetDateTime::now_utc();
    let mut missing = Vec::new();
    let mut mismatched = Vec::new();
    let mut bound = std::collections::BTreeSet::new();
    let config_file = config::locate::resolve_path(None, env)?;
    if !matches!(std::fs::symlink_metadata(&config_file), Err(e) if e.kind() == io::ErrorKind::NotFound)
    {
        let config = Config::load(None, env)?;
        for definition in config.credentials {
            let privileged = definition.privileged();
            if let Provider::Vault { slot } = definition.provider {
                if !slots.contains(&slot) {
                    missing.push(definition.name);
                } else if privileged != privileged_slots.contains(&slot) {
                    mismatched.push(definition.name);
                }
                bound.insert(slot);
            }
        }
    }
    let unbound: Vec<_> = slots.difference(&bound).collect();
    let count = slots.len();
    text.push_str(&format!(
        "Verified {count} encrypted items. {retained} retained keychain sources.\n"
    ));
    if !unbound.is_empty() {
        text.push_str(&format!(
            "Unbound slots: {}\n",
            unbound
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !missing.is_empty() {
        text.push_str(&format!("Missing vault values: {}\n", missing.join(", ")));
    }
    if !mismatched.is_empty() {
        text.push_str(&format!(
            "Security domain mismatch: {}\n",
            mismatched.join(", ")
        ));
    }
    let privileged = privileged_slots.len();
    text.push_str(&format!(
        "Ordinary items: {}. Privileged items: {privileged}.\n",
        count - privileged
    ));
    if privileged > 0 && authorization_remaining_seconds == 0 {
        text.push_str(LOCKED);
    }
    let ready = missing.is_empty() && mismatched.is_empty();
    report = json!({
        "version": 1, "status": if ready { "ready" } else { "incomplete" },
        "initialized": true, "verified": true, "file": path.to_string_lossy(),
        "items": count, "slots": slots, "unbound": unbound,
        "format_version": 2, "upgrade_required": false, "retained_sources": retained, "missing": missing,
        "privileged_items":privileged, "ordinary_items": count-privileged,
        "privileged_slots":privileged_slots, "domain_mismatches": mismatched,
    });
    authorization_time(
        observed,
        authorization_remaining_seconds,
        &mut text,
        &mut report,
    );
    #[cfg(windows)]
    {
        report["ordinary_key_persistence"] = json!(ordinary_key_persistence);
        if matches!(ordinary_key_persistence, "enterprise" | "session") {
            text.push_str("The ordinary key uses an earlier storage policy. Run 'agentenv vault rotate-key' to create local keys. Previous keys remain until retirement.\n");
        }
    }
    Ok((text, report, if ready { 0 } else { 4 }))
}

impl Archive {
    fn passphrase(&self, confirm: bool) -> Result<Zeroizing<Vec<u8>>, AppError> {
        if self.file == Path::new("-") {
            return Err(AppError::Usage(
                "select a backup file instead of standard input or output".into(),
            ));
        }
        // Avoid asking for a passphrase when the requested file cannot be used.
        // Publication still refuses an intervening file creation atomically.
        let metadata = if confirm {
            std::fs::symlink_metadata(&self.file)
        } else {
            self.file.metadata()
        };
        match metadata {
            Ok(_) if confirm => {
                return Err(AppError::Credential(
                    "the backup destination already exists. Choose an unused file name".into(),
                ))
            }
            Err(error) if confirm && error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(AppError::Credential(format!(
                    "cannot inspect the backup path. Check its location and permissions. {error}"
                )))
            }
            Ok(file) if !file.is_file() => {
                return Err(AppError::Usage(
                    "choose a regular file containing a portable vault backup".into(),
                ))
            }
            _ => {}
        }
        #[cfg(windows)]
        vault::check_windows_recovery()?;
        let input_error = |_| {
            AppError::Usage("could not read a backup passphrase. Use an interactive terminal or --passphrase-stdin with a private pipe".into())
        };
        let bytes = if self.passphrase_stdin {
            if io::stdin().is_terminal() {
                return Err(AppError::Usage(
                    "omit --passphrase-stdin for a hidden terminal prompt".into(),
                ));
            }
            let mut buf = Zeroizing::new(Vec::new());
            io::stdin().read_to_end(&mut buf).map_err(input_error)?;
            if buf.last() == Some(&b'\n') {
                buf.pop();
                if buf.last() == Some(&b'\r') {
                    buf.pop();
                }
            }
            buf
        } else {
            let phrase = Zeroizing::new(
                rpassword::prompt_password("Backup passphrase: ")
                    .map_err(input_error)?
                    .into_bytes(),
            );
            if confirm {
                let repeat = Zeroizing::new(
                    rpassword::prompt_password("Confirm passphrase: ")
                        .map_err(input_error)?
                        .into_bytes(),
                );
                if phrase != repeat {
                    return Err(AppError::Usage(
                        "the backup passphrases did not match".into(),
                    ));
                }
            }
            phrase
        };
        if bytes.is_empty()
            || bytes.iter().any(|v| matches!(v, 0 | b'\r' | b'\n'))
            || std::str::from_utf8(&bytes).is_err()
        {
            return Err(AppError::Usage(
                "use a non-empty single-line UTF-8 backup passphrase".into(),
            ));
        }
        Ok(bytes)
    }
}
