//! Authorization tests use an isolated Keychain, a synthetic boot identity
//! and a controllable elapsed-time clock. No login credential is involved.
use super::*;
use agentenv::credential::vault::VaultError;

const ALL: &[&str] = &["vault", "migrate", "--all"];
const HIGH_KEY: &str = "test-vault-privileged-key";
const GRANT: &str = "test-vault-grant";

impl Fixture {
    fn separated() -> Self {
        let f = Self::seeded();
        let config=format!("{CONFIG}\n[credentials.deploy]\ndescription='Deploy.'\nprovider='keychain'\nservice='fixture.service'\naccount='fourth'\nusages=['sudo']\n");
        fs::write(&f.config, config).unwrap();
        f.input(&["credential", "set", "deploy"], SENTINEL_UPPER, 0);
        f.run(ALL);
        assert_eq!(f.prompts(), ["Migrate"]);
        f
    }

    fn prompts(&self) -> Vec<String> {
        let file = self.directory.path().join("prompt-log");
        let prompts = fs::read_to_string(&file).unwrap_or_default();
        fs::write(file, b"").unwrap();
        prompts.lines().map(str::to_owned).collect()
    }

    fn admin(&self, args: &[&str], reply: &str, input: &str, code: i32) -> Run {
        let out = self
            .command()
            .args(args)
            .env("AGENTENV_TEST_VAULT_AUTH", reply)
            .write_stdin(input)
            .output()
            .unwrap();
        let run = Run::from_output(out, args);
        assert_exit(&run, code, "owner confirmation");
        run
    }

    async fn consume(
        &self,
        slot: &str,
        seconds: u64,
        boot: u8,
        reply: &str,
    ) -> Result<(), agentenv::credential::resolver::ResolveError> {
        let root = self.directory.path();
        let size = if slot == "admin" {
            SENTINEL_ARRAY.len()
        } else {
            SENTINEL_UPPER.len()
        };
        let result = tokio::process::Command::new(env!("CARGO_BIN_EXE_test-vault-request"))
            .arg(env!("CARGO_BIN_EXE_agentenv"))
            .arg(slot)
            .arg(size.to_string())
            .current_dir(root)
            .env("HOME", root)
            .env("XDG_DATA_HOME", root)
            .env("LOCALAPPDATA", root)
            .env("AGENTENV_TEST_KEYCHAIN", &self.store)
            .env("AGENTENV_TEST_VAULT_PROMPTS", root.join("prompt-log"))
            .env("AGENTENV_TEST_VAULT_SECONDS", seconds.to_string())
            .env("AGENTENV_TEST_VAULT_BOOT", boot.to_string())
            .env("AGENTENV_TEST_VAULT_AUTH", reply)
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "resolver probe failed with {}",
            result.status
        );
        match serde_json::from_slice::<Option<VaultError>>(&result.stdout).unwrap() {
            Some(reason) => Err(agentenv::credential::resolver::ResolveError::Vault(reason)),
            None => Ok(()),
        }
    }
}

#[test]
fn ordinary_reads_and_writes_do_not_open_the_privileged_key() {
    let f = Fixture::separated();
    let current = f.items();
    let without: Vec<_> = current
        .iter()
        .filter(|item| item["service"] != HIGH_KEY)
        .cloned()
        .collect();
    assert_eq!(current.len(), without.len() + 1);
    f.set_items(&without);
    f.reads();
    f.run(&["credential", "check", "demo"]);
    assert_eq!(f.reads(), 1);
    f.input(&["credential", "rotate", "other"], SENTINEL_NESTED, 0);
    assert_eq!(f.reads(), 1);
    assert_eq!(
        f.report(&["credential", "check", "admin"], 4)["reason"],
        "privileged-key-missing"
    );
    f.input(&["credential", "set", "admin"], SENTINEL_PLAIN, 4);
    assert!(f.items() == without);
    f.set_items(&current);
    let verified = f.report(VERIFY, 0);
    assert_eq!(verified["ordinary_items"], 2);
    assert_eq!(verified["privileged_items"], 2);
    assert_eq!(verified["authorization_remaining_seconds"], 0);
    assert!(!f.prompts().iter().any(|p| p == "Sudo"));
}

#[test]
fn usage_changes_and_cross_domain_aliases_cannot_reclassify_a_slot() {
    let f = Fixture::separated();
    let original = read_config(&f.config);
    let encrypted = fs::read(&f.file).unwrap();
    f.input(
        &[
            "credential",
            "update",
            "admin",
            "--usage",
            "environment",
            "--inject-as",
            "LEAK",
        ],
        "",
        1,
    );
    f.input(
        &[
            "credential",
            "add",
            "alias2",
            "--description",
            "Alias.",
            "--provider",
            "vault",
            "--slot",
            "admin",
            "--usage",
            "fill",
        ],
        "",
        2,
    );
    assert_eq!(read_config(&f.config), original);
    let changed = original.replace("usages = [\"sudo\"]", "usages = [\"stdin\"]");
    assert_ne!(original, changed);
    fs::write(&f.config, changed).unwrap();
    assert_eq!(
        f.report(&["credential", "check", "admin"], 4)["reason"],
        "domain-mismatch"
    );
    let status = f.report(VERIFY, 4);
    assert_eq!(status["domain_mismatches"], json!(["admin"]));
    f.input(&["credential", "set", "admin"], SENTINEL_PLAIN, 4);
    assert!(fs::read(&f.file).unwrap() == encrypted);
    assert!(f.prompts().is_empty());
}

#[test]
fn migrating_mixed_source_aliases_fails_before_any_lookup() {
    let f = Fixture::new(&CONFIG.replace("usages = [\"stdin\"]", "usages = [\"sudo\"]"));
    f.input(&["vault", "migrate", "demo"], "", 1);
    f.input(ALL, "", 1);
    assert!(!f.file.exists());
    assert_eq!(f.reads(), 0);
}

#[tokio::test]
async fn explicit_unlock_and_renewal_prepare_later_consumers_without_sliding() {
    let f = Fixture::separated();
    let at = |action: &str, seconds: u64, reply: &str, code| {
        let args = ["vault", action, "--json"];
        let output = f
            .command()
            .args(args)
            .env("AGENTENV_TEST_VAULT_SECONDS", seconds.to_string())
            .env("AGENTENV_TEST_VAULT_AUTH", reply)
            .env("TZ", "Asia/Kathmandu")
            .output()
            .unwrap();
        let run = Run::from_output(output, &args);
        assert_exit(&run, code, action);
        serde_json::from_str::<Value>(&run.stdout).unwrap()
    };
    let locked = f.report(VERIFY, 0);
    assert_eq!(locked.get("authorization_expires_at"), Some(&Value::Null));
    assert_eq!(at("unlock", 1, "cancel", 4)["reason"], "cancelled");
    assert_eq!(f.report(VERIFY, 0)["authorization_remaining_seconds"], 0);
    let before = time::OffsetDateTime::now_utc().unix_timestamp();
    let unlocked = at("unlock", 1, "allow", 0);
    let after = time::OffsetDateTime::now_utc().unix_timestamp();
    assert_eq!(unlocked["status"], "unlocked");
    assert_eq!(unlocked["authorization_remaining_seconds"], 86400);
    let deadline =
        agentenv::credential::parse_expiry(unlocked["authorization_expires_at"].as_str().unwrap())
            .unwrap();
    assert!((before + 86400..=after + 86400).contains(&deadline.unix_timestamp()));
    #[cfg(target_os = "macos")]
    assert_eq!(deadline.offset().whole_minutes(), 345);
    assert!(f.report(VERIFY, 0)["authorization_expires_at"].is_string());
    assert_eq!(f.prompts(), ["Sudo", "Sudo"]);
    let granted = f.items();
    assert_eq!(
        at("unlock", 3601, "cancel", 0)["authorization_remaining_seconds"],
        82800
    );
    f.consume("deploy", 3602, 1, "cancel").await.unwrap();
    assert!(f.prompts().is_empty());
    assert_eq!(at("renew", 7201, "cancel", 4)["reason"], "cancelled");
    assert!(f.items() == granted);
    let renewed = at("renew", 7202, "allow", 0);
    assert_eq!(renewed["status"], "renewed");
    assert_eq!(renewed["authorization_remaining_seconds"], 86400);
    assert_eq!(f.prompts(), ["Sudo", "Sudo"]);
    f.consume("admin", 93601, 1, "cancel").await.unwrap();
    assert_eq!(at("renew", 93602, "allow", 4)["reason"], "grant-expired");
    assert!(f.prompts().is_empty());
    assert_eq!(at("unlock", 93603, "allow", 0)["status"], "unlocked");
    assert_eq!(f.prompts(), ["Sudo"]);
}

#[test]
fn explicit_unlock_requires_a_privileged_slot() {
    let f = Fixture::new(CONFIG);
    f.run(&["vault", "init"]);
    // Windows confirms identity during initialization. Count only unlock prompts.
    f.prompts();
    assert_eq!(
        f.report(&["vault", "unlock"], 4)["reason"],
        "no-privileged-slots"
    );
    assert!(f.prompts().is_empty());
}

#[tokio::test]
async fn one_shared_grant_expires_at_24_hours_without_sliding() {
    use agentenv::credential::resolver::ResolveError;
    let f = Fixture::separated();
    f.run(&["credential", "check", "admin"]);
    f.run(VERIFY);
    assert!(f.prompts().is_empty());
    assert_eq!(
        f.consume("admin", 99, 1, "cancel").await,
        Err(ResolveError::Vault(VaultError::Cancelled))
    );
    assert_eq!(
        f.consume("admin", 99, 1, "owner").await,
        Err(ResolveError::Vault(VaultError::TouchIdUnavailable))
    );
    assert_eq!(
        f.consume("deploy", 99, 1, "locked").await,
        Err(ResolveError::Vault(VaultError::TouchIdLocked))
    );
    assert!(!f.items().iter().any(|i| i["service"] == GRANT));
    f.prompts();
    f.consume("admin", 100, 1, "allow").await.unwrap();
    let granted = f.items();
    f.consume("deploy", 101, 1, "cancel").await.unwrap();
    // Model a sleep interval using the same boot and advanced continuous clock.
    f.consume("deploy", 86499, 1, "cancel").await.unwrap();
    assert!(f.items() == granted);
    assert_eq!(f.prompts(), ["Sudo"]);
    assert_eq!(
        f.consume("deploy", 86500, 1, "cancel").await,
        Err(ResolveError::Vault(VaultError::Cancelled))
    );
    f.consume("deploy", 86501, 1, "allow").await.unwrap();
    assert!(f.consume("admin", 86502, 2, "cancel").await.is_err());
    assert!(f.consume("admin", 1, 1, "cancel").await.is_err());
    assert_eq!(f.prompts(), ["Sudo", "Sudo", "Sudo", "Sudo"]);
    f.run(&["vault", "lock"]);
    assert!(f.consume("admin", 86503, 1, "cancel").await.is_err());
    assert_eq!(f.prompts(), ["Sudo"]);
}

#[tokio::test]
async fn concurrent_access_prompts_once_and_detects_a_modified_grant() {
    let f = Fixture::separated();
    let (a, b, c) = tokio::join!(
        f.consume("admin", 1, 1, "allow"),
        f.consume("deploy", 1, 1, "allow"),
        f.consume("admin", 1, 1, "allow")
    );
    a.unwrap();
    b.unwrap();
    c.unwrap();
    assert_eq!(f.prompts(), ["Sudo"]);
    assert_eq!(
        f.report(VERIFY, 0)["authorization_remaining_seconds"],
        86400
    );
    let mut store = f.items();
    let grant = store
        .iter_mut()
        .find(|item| item["service"] == GRANT)
        .unwrap();
    grant["value"] = json!(b"not-a-grant");
    f.set_items(&store);
    assert_eq!(
        f.consume("admin", 2, 1, "allow").await,
        Err(agentenv::credential::resolver::ResolveError::Vault(
            VaultError::GrantInvalid
        ))
    );
    let failure = f.report(VERIFY, 4);
    assert_eq!(failure["reason"], "grant-invalid");
    for action in ["unlock", "renew"] {
        assert_eq!(f.report(&["vault", action], 4)["reason"], "grant-invalid");
    }
    assert!(f.prompts().is_empty());
    assert!(failure["message"].as_str().unwrap().contains("vault lock"));
    f.run(&["vault", "lock"]);
    assert_eq!(f.report(VERIFY, 0)["authorization_remaining_seconds"], 0);
}

#[tokio::test]
async fn backup_export_and_rotation_never_reuse_or_seed_a_sudo_grant() {
    let f = Fixture::separated();
    f.consume("admin", 1, 1, "allow").await.unwrap();
    f.prompts();
    let old = f.items();
    let config = read_config(&f.config);
    let bytes = fs::read(&f.file).unwrap();
    for name in ["backup", "export"] {
        let args = ["vault", name, "protected.aev", "--passphrase-stdin"];
        f.admin(&args, "cancel", SENTINEL_PLAIN, 4);
        assert!(!f.directory.path().join("protected.aev").exists());
    }
    for name in ["admin", "demo"] {
        f.admin(
            &["credential", "migrate", name, "--to", "keychain"],
            "cancel",
            "",
            4,
        );
    }
    f.admin(&["vault", "rotate-key"], "cancel", "", 4);
    assert_eq!(
        f.prompts(),
        ["Backup", "Backup", "Export", "Export", "Rotate"]
    );
    assert!(f.items() == old && fs::read(&f.file).unwrap() == bytes);
    assert_eq!(read_config(&f.config), config);
    f.consume("deploy", 10, 1, "cancel").await.unwrap();
    let rotation = f.report(&["vault", "rotate-key"], 0);
    assert_eq!(f.prompts(), ["Rotate"]);
    assert_eq!(rotation["privileged_items"], 2);
    assert_eq!(f.report(VERIFY, 0)["authorization_remaining_seconds"], 0);
    assert!(f.consume("admin", 11, 1, "cancel").await.is_err());
    f.consume("deploy", 12, 1, "allow").await.unwrap();
    f.consume("admin", 13, 1, "cancel").await.unwrap();
    assert_eq!(f.prompts(), ["Sudo", "Sudo"]);
}

#[test]
fn retirement_verifies_both_files_and_cannot_remove_current_keys() {
    let f = Fixture::separated();
    let old = f.items();
    let bytes = fs::read(&f.file).unwrap();
    let change = f.report(&["vault", "rotate-key"], 0);
    let path = change["previous"].as_str().unwrap();
    assert!(fs::read(path).unwrap() == bytes);
    let active = fs::read(&f.file).unwrap();
    assert!(active != bytes);
    let after = f.items();
    assert_eq!(after.len(), old.len() + 2);
    let args = ["vault", "retire-key", path, "--yes"];
    f.input(&args[..3], "", 1);
    f.admin(&args, "cancel", "", 4);
    fs::write(path, &active).unwrap();
    f.input(&args, "", 1);
    fs::write(path, b"corrupt").unwrap();
    f.input(&args, "", 4);
    assert!(f.items() == after);
    fs::write(path, bytes).unwrap();
    f.run(&args);
    assert_eq!(f.items().len(), old.len());
    assert!(fs::read(&f.file).unwrap() == active);
    assert_eq!(f.report(VERIFY, 0)["items"], 4);
}

#[test]
fn encrypted_exports_retain_domains_but_not_receipts_or_grants() {
    let f = Fixture::separated();
    for file in ["one.export", "two.export"] {
        f.admin(
            &["vault", "export", file, "--passphrase-stdin"],
            "owner",
            SENTINEL_PLAIN,
            0,
        );
        let bytes = fs::read(f.directory.path().join(file)).unwrap();
        f.assert_encrypted(&bytes);
    }
    assert_eq!(f.prompts(), ["Backup", "Backup"]);
    let archive = f.directory.path().join("one.export");
    let target = Fixture::new(&read_config(&f.config));
    let args = [
        "vault",
        "restore",
        archive.to_str().unwrap(),
        "--passphrase-stdin",
    ];
    target.admin(&args, "cancel", SENTINEL_PLAIN, 4);
    assert!(!target.file.exists() && !target.store.exists());
    target.admin(&args, "owner", SENTINEL_PLAIN, 0);
    let report = target.report(VERIFY, 0);
    assert_eq!(report["privileged_items"], 2);
    assert_eq!(report["retained_sources"], 0);
    assert_eq!(report["authorization_remaining_seconds"], 0);
    assert_eq!(target.prompts(), ["Restore", "Restore"]);
}

#[test]
fn failed_key_readback_after_publication_rolls_back_the_exact_file() {
    let f = Fixture::separated();
    let original = fs::read(&f.file).unwrap();
    let path = f.directory.path().join("baseline");
    fs::write(&path, &original).unwrap();
    let before = f.items();
    let args = ["vault", "rotate-key"];
    let output = f
        .command()
        .args(args)
        .env("AGENTENV_TEST_VAULT_REQUIRE_ACTIVE_FILE", &path)
        .output()
        .unwrap();
    let run = Run::from_output(output, &args);
    assert_exit(&run, 4, "failed verification");
    assert!(run.stderr.contains("Restored the previous encrypted file"));
    assert!(fs::read(&f.file).unwrap() == original);
    let after = f.items();
    assert!(before.iter().all(|item| after.contains(item)));
    assert_eq!(f.report(VERIFY, 0)["privileged_items"], 2);
    f.run(&args);
    assert!(fs::read(&f.file).unwrap() != original);
}

#[test]
fn retiring_an_empty_privileged_domain_also_removes_its_old_key() {
    let f = Fixture::separated();
    for name in ["admin", "deploy"] {
        let args = ["credential", "remove", name, "--delete-stored", "--yes"];
        let original = read_config(&f.config);
        f.admin(&args, "cancel", "", 4);
        assert_eq!(read_config(&f.config), original);
        f.run(&args);
    }
    assert_eq!(f.report(VERIFY, 0)["privileged_items"], 0);
    let change = f.report(&["vault", "rotate-key"], 0);
    f.run(&[
        "vault",
        "retire-key",
        change["previous"].as_str().unwrap(),
        "--yes",
    ]);
    assert!(!f.items().iter().any(|i| i["service"] == HIGH_KEY));
    assert_eq!(f.report(VERIFY, 0)["ordinary_items"], 2);
}

#[test]
fn privileged_cleanup_compares_the_live_original_and_export_requires_its_own_confirmation() {
    let f = Fixture::separated();
    let original = f.items();
    let clean = ["vault", "cleanup", "admin", "--yes"];
    f.admin(&clean, "cancel", "", 4);
    assert!(f.items() == original);
    let mut changed = original.clone();
    let item = changed
        .iter_mut()
        .find(|item| item["account"] == "third")
        .unwrap();
    item["value"] = json!(SENTINEL_NESTED.as_bytes());
    f.set_items(&changed);
    let conflict = f.admin(&clean, "owner", "", 4);
    assert!(conflict.stderr.contains("Both were kept"));
    assert!(f.items() == changed);
    f.set_items(&original);
    f.admin(&clean, "owner", "", 0);
    assert!(!f.items().iter().any(|i| i["account"] == "third"));
    let export = [
        "credential",
        "migrate",
        "admin",
        "--to",
        "keychain",
        "--service",
        "fixture.export",
        "--account",
        "destination",
    ];
    f.admin(&export, "owner", "", 0);
    assert!(f.items().iter().any(
        |i| i["service"] == "fixture.export" && i["value"] == json!(SENTINEL_ARRAY.as_bytes())
    ));
    assert_eq!(f.prompts(), ["Cleanup", "Cleanup", "Cleanup", "Export"]);
    assert_eq!(f.report(VERIFY, 0)["authorization_remaining_seconds"], 0);
}

#[test]
fn ordinary_only_archives_still_require_owner_confirmation() {
    let f = Fixture::seeded();
    f.run(MIGRATE);
    #[cfg(windows)]
    assert_eq!(f.prompts(), ["Migrate"]);
    let args = ["vault", "backup", "ordinary.export", "--passphrase-stdin"];
    f.admin(&args, "cancel", SENTINEL_NESTED, 4);
    assert_eq!(f.prompts(), ["Backup"]);
    assert!(!f.directory.path().join("ordinary.export").exists());
}

// Construct the published v1 layout independently of the current encoder.
// The unbound slot represents data retained after removing a definition.
fn legacy_vault() -> Fixture {
    use chacha20poly1305::{aead::AeadInPlace, KeyInit, XChaCha20Poly1305};
    use data_encoding::HEXLOWER;
    let f = Fixture::new(
        "version=1\n[credentials.admin]\ndescription='Administrator.'\nprovider='vault'\nusages=['sudo']\n",
    );
    f.run(&["vault", "init"]);
    #[cfg(windows)]
    assert_eq!(f.prompts(), ["Initialize"]);
    let index = serde_json::to_vec(&json!([
        {"slot":"admin", "length":SENTINEL_ARRAY.len(), "source":{"service":"fixture.service","account":"third"}},
        {"slot":"unbound", "length":SENTINEL_NESTED.len()}
    ])).unwrap();
    let mut body = (index.len() as u64).to_le_bytes().to_vec();
    body.extend(index);
    body.extend(SENTINEL_ARRAY.as_bytes());
    body.extend(SENTINEL_NESTED.as_bytes());
    let mut id = [0; 16];
    let mut key = [0; 32];
    let mut nonce = [0; 24];
    getrandom::fill(&mut id).unwrap();
    getrandom::fill(&mut key).unwrap();
    getrandom::fill(&mut nonce).unwrap();
    let mut bytes = b"AEVAULT\x01".to_vec();
    bytes.extend(id);
    XChaCha20Poly1305::new((&key).into())
        .encrypt_in_place((&nonce).into(), &bytes, &mut body)
        .unwrap();
    bytes.extend(nonce);
    bytes.extend(body);
    fs::write(&f.file, bytes).unwrap();
    f.set_items(&[json!({
        "service":"io.github.ii999.agentenv.vault.v1",
        "account":HEXLOWER.encode(&id), "value":HEXLOWER.encode(&key).as_bytes()
    })]);
    f.reads();
    f
}

#[test]
fn upgrade_requires_unambiguous_bindings_and_retains_the_legacy_generation() {
    let f = legacy_vault();
    let old = fs::read(&f.file).unwrap();
    let items = f.items();
    let status = f.report(&["vault", "status"], 0);
    assert_eq!(status["upgrade_required"], true);
    assert_eq!(status["format_version"], 1);
    let preview = f.report(&["vault", "upgrade", "--dry-run"], 0);
    assert_eq!(
        preview["assignments"],
        json!([{"slot":"admin", "domain":"privileged"}])
    );
    assert_eq!(f.report(VERIFY, 4)["reason"], "upgrade-required");
    assert_eq!(f.reads(), 0);
    assert!(f.prompts().is_empty());
    f.admin(
        &["vault", "backup", "v1.export", "--passphrase-stdin"],
        "cancel",
        SENTINEL_PLAIN,
        4,
    );
    assert!(!f.directory.path().join("v1.export").exists());
    f.input(&["vault", "upgrade", "--ordinary-slot", "admin"], "", 1);
    let error = f.input(&["vault", "upgrade"], "", 1);
    assert!(error.stderr.contains("--privileged-slot unbound"));
    let args = ["vault", "upgrade", "--ordinary-slot", "unbound"];
    f.admin(&args, "cancel", "", 4);
    assert!(f.items() == items && fs::read(&f.file).unwrap() == old);
    let change = f.report(&args, 0);
    let path = change["previous"].as_str().unwrap();
    assert!(fs::read(path).unwrap() == old);
    let report = f.report(VERIFY, 0);
    assert_eq!(report["privileged_slots"], json!(["admin"]));
    assert_eq!(report["unbound"], json!(["unbound"]));
    assert_eq!(report["retained_sources"], 1);
    assert_eq!(report["authorization_remaining_seconds"], 0);
    f.run(&["vault", "retire-key", path, "--yes"]);
    assert!(!f.items().contains(&items[0]));
    f.run(&["credential", "check", "admin"]);
}

#[test]
fn upgrade_rechecks_legacy_classifications_during_system_prompts() {
    let f = legacy_vault();
    let old = fs::read(&f.file).unwrap();
    let items = f.items();
    let args = ["vault", "upgrade", "--ordinary-slot", "unbound"];
    let original = read_config(&f.config);
    let result = edit_during_lookup(&f, &args, || {
        fs::write(&f.config, original.replace("sudo", "stdin")).unwrap();
    });
    assert_exit(&result, 1, "intervening config edit");
    assert!(result.stderr.contains("configuration changed"));
    let alias = format!("{original}\n[credentials.direct]\ndescription='Direct.'\nprovider='keychain'\nservice='fixture.service'\naccount='third'\nusages=['stdin']\n");
    fs::write(&f.config, alias).unwrap();
    assert!(f
        .input(&args, "", 1)
        .stderr
        .contains("across security domains"));
    assert!(f.items() == items && fs::read(&f.file).unwrap() == old);
}

#[cfg(windows)]
#[test]
fn windows_rejects_migration_before_reading_originals_if_recovery_is_unavailable() {
    let f = Fixture::seeded();
    let sources = f.items();
    let cfg = read_config(&f.config);
    f.reads();
    for args in [
        MIGRATE,
        &["credential", "migrate", "other", "--to", "vault"],
    ] {
        f.admin(args, "deny", "", 4);
        assert!(f.items() == sources && !f.file.exists());
        assert_eq!(read_config(&f.config), cfg);
        assert_eq!(f.reads(), 0);
    }
    assert_eq!(f.prompts(), ["Migrate", "Migrate"]);
}

#[cfg(windows)]
#[test]
fn preflight_never_creates_a_vault_or_challenges_the_user_by_default() {
    let f = Fixture::new("version = 1\n");
    let output = f
        .command()
        .args(["vault", "preflight", "--json"])
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["verified"], false);
    assert!(report["windows_build"].is_number());
    assert!(report["interactive_desktop"].is_boolean());
    assert!(report["local_key_storage"].is_boolean());
    match output.status.code() {
        Some(0) => {
            assert_eq!(report["status"], "ready");
            assert!(matches!(
                report["method"].as_str(),
                Some("windows-hello" | "windows-sign-in")
            ));
        }
        Some(4) => {
            assert_eq!(report["status"], "unavailable");
            assert!(report["reason"].is_string());
        }
        status => panic!("unexpected preflight result {status:?}"),
    }
    assert!(!f.file.exists() && !f.store.exists());
    assert!(f.prompts().is_empty());
}
