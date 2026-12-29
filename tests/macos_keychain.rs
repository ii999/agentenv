//! Native helper integration using only a disposable Keychain and synthetic values.

#![cfg(all(target_os = "macos", feature = "test-support"))]

#[path = "helpers/macos_keychain.rs"]
mod keychain_fixture;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;

use assert_cmd::cargo::cargo_bin;
use core_foundation::base::TCFType;
use security_framework::os::macos::keychain::SecKeychain;
use security_framework_sys::base::SecKeychainRef;
use sha2::{Digest, Sha256};

extern "C" {
    fn SecKeychainLock(keychain: SecKeychainRef) -> i32;
}

// Security.framework's interaction setting belongs to the whole process.
static KEYCHAIN_INTERACTION: Mutex<()> = Mutex::new(());

struct Fixture {
    keychain: SecKeychain,
    keychain_path: PathBuf,
    directory: tempfile::TempDir,
    config: PathBuf,
    binary: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let keychain_path = directory.path().join("native-helper.keychain");
        let keychain = keychain_fixture::create(
            &keychain_path,
            "agentenv-native-fixture",
            Some(directory.path()),
        );
        let config = directory.path().join("config.toml");
        fs::write(
            &config,
            r#"version = 1
default_profile = "test"
[profiles.test]
description = "Native fixture."
[credentials.fixture]
description = "Synthetic native credential."
provider = "keychain"
service = "agentenv-test-native-helper"
account = "fixture"
inject_as = "AGENTENV_SYNTHETIC_TOKEN"
[profiles.test.token]
description = "Synthetic token consumer."
credential = "credential://fixture"
"#,
        )
        .unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        Self {
            keychain,
            keychain_path,
            directory,
            config,
            binary: cargo_bin("agentenv"),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.binary);
        command
            .env_clear()
            .current_dir(self.directory.path())
            .env("HOME", self.directory.path())
            .env("XDG_DATA_HOME", self.directory.path().join("data"))
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("AGENTENV_FILE", &self.config)
            .env("AGENTENV_TEST_NATIVE_KEYCHAIN", &self.keychain_path)
            .env("AGENTENV_TEST_KEYCHAIN_NO_UI", "1")
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn without_companion(&mut self) {
        self.binary = self.directory.path().join("agentenv");
        fs::copy(cargo_bin("agentenv"), &self.binary).unwrap();
    }

    fn setup(&self, replace: bool) -> Output {
        let source = cargo_bin("agentenv-keychain-helper");
        let mut command = self.command(&["keychain", "setup", "--json", "--from"]);
        command.arg(source);
        if replace {
            command.arg("--replace-helper");
        }
        command.output().unwrap()
    }

    fn helper(&self) -> PathBuf {
        self.directory
            .path()
            .join("data/agentenv/macos-keychain/agentenv-keychain-helper")
    }

    fn store(&self, value: &str, lose_reply: bool) -> Output {
        let mut command = self.command(&["credential", "set", "fixture"]);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if lose_reply {
            command.env("AGENTENV_TEST_KEYCHAIN_DROP_STORE_REPLY", "1");
        }
        let mut child = command.spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(value.as_bytes()).unwrap();
        // Piped credential entry strips one conventional terminating newline.
        input.write_all(b"\n").unwrap();
        drop(input);
        child.wait_with_output().unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        keychain_fixture::delete(&self.keychain);
    }
}

#[track_caller]
fn success(output: &Output) {
    assert!(
        output.status.success(),
        "status: {}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn digest(path: &Path) -> Vec<u8> {
    Sha256::digest(fs::read(path).unwrap()).to_vec()
}

#[test]
fn native_helper_preserves_values_and_setup_and_classifies_lock_and_store_failures() {
    let _interaction = KEYCHAIN_INTERACTION
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let _no_ui = SecKeychain::disable_user_interaction().unwrap();
    let mut fixture = Fixture::new();
    let before = fixture.run(&["keychain", "status", "--json"]);
    success(&before);
    let before: serde_json::Value = serde_json::from_slice(&before.stdout).unwrap();
    assert_eq!(before["helper"]["status"], "not-installed");
    assert!(
        !fixture.directory.path().join("data").exists(),
        "status does not enroll an identity"
    );

    success(&fixture.setup(false));
    let original = fs::read(fixture.helper()).unwrap();
    let original_hash = digest(&fixture.helper());
    let value = format!("  native-密钥-🙂\n{}\r\n", "x".repeat(20_000));
    success(&fixture.store(&value, false));
    success(&fixture.run(&["credential", "check", "fixture"]));
    let checked = fixture.run(&[
        "run",
        "--with",
        "token",
        "--",
        "/bin/sh",
        "-c",
        "test \"$AGENTENV_SYNTHETIC_TOKEN\" = \"$1\"",
        "fixture",
        &value,
    ]);
    success(&checked);
    assert!(checked.stdout.is_empty() && checked.stderr.is_empty());
    assert!(
        fixture
            .keychain
            .find_generic_password("agentenv-test-native-helper", "fixture")
            .is_err(),
        "an unrelated executable cannot read the helper's credential without authorization"
    );

    let reused = fixture.setup(false);
    success(&reused);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&reused.stdout).unwrap()["details"]["reused"],
        true
    );
    assert_eq!(
        digest(&fixture.helper()),
        original_hash,
        "setup retains the exact signed helper"
    );

    let uncertain = fixture.store("synthetic-replacement", true);
    assert_eq!(uncertain.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&uncertain.stderr).contains("may have been stored"));
    success(&fixture.run(&["credential", "check", "fixture"]));

    assert_eq!(
        unsafe { SecKeychainLock(fixture.keychain.as_concrete_TypeRef()) },
        0
    );
    let locked = fixture.run(&["keychain", "status", "--json"]);
    success(&locked);
    let locked: serde_json::Value = serde_json::from_slice(&locked.stdout).unwrap();
    assert_eq!(locked["keychain"]["unlocked"], false);
    assert_eq!(
        locked["helper"]["status"], "ready",
        "helper signature verification needs no unlocked Keychain"
    );
    let denied = fixture.run(&["credential", "check", "fixture"]);
    assert_eq!(denied.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&denied.stderr).contains("Keychain locked"));
    assert!(String::from_utf8_lossy(&denied.stderr).contains("interaction"));
    let wrapper = fixture.directory.path().join("confidential-resolver");
    let quoted = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\"'\"'"));
    fs::write(&wrapper, format!(
        "#!/bin/sh\nexport HOME={}\nexport XDG_DATA_HOME={}\nexport AGENTENV_TEST_NATIVE_KEYCHAIN={}\nexport AGENTENV_TEST_KEYCHAIN_NO_UI=1\nexec {} \"$@\"\n",
        quoted(fixture.directory.path()), quoted(&fixture.directory.path().join("data")),
        quoted(&fixture.keychain_path), quoted(&cargo_bin("agentenv")),
    )).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let definition = agentenv::config::CredentialDef {
        name: "fixture".into(),
        description: "Synthetic locked-Keychain resolver fixture.".into(),
        provider: agentenv::config::Provider::Keychain {
            service: "agentenv-test-native-helper".into(),
            account: "fixture".into(),
        },
        inject_as: Some("AGENTENV_SYNTHETIC_TOKEN".into()),
        policy: Default::default(),
        usages: vec![agentenv::config::CredentialUsage::Environment],
    };
    let resolution = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(agentenv::credential::resolver::resolve_detailed(
            &wrapper,
            &definition,
            agentenv::credential::resolver::ResolutionStage::Fill,
            8192,
            std::time::Duration::from_secs(5),
        ))
        .unwrap_err();
    assert!(
        matches!(resolution, agentenv::credential::resolver::ResolveError::Keychain(error)
        if error.locked == Some(true) && error.reason == agentenv::credential::KeychainReason::InteractionUnavailable)
    );
    fixture
        .keychain
        .unlock(Some("agentenv-native-fixture"))
        .unwrap();
    success(&fixture.run(&["credential", "check", "fixture"]));

    let mut changed = original.clone();
    changed.push(0);
    let staged = fixture.directory.path().join("modified-helper");
    fs::write(&staged, changed).unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o700)).unwrap();
    fs::rename(&staged, fixture.helper()).unwrap();
    let modified = fixture.run(&["credential", "check", "fixture"]);
    assert_eq!(modified.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&modified.stderr).contains("could not be verified"));
    assert!(
        !fixture.setup(false).status.success(),
        "ordinary setup cannot silently replace a modified helper"
    );
    fs::write(&staged, original).unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o700)).unwrap();
    fs::rename(&staged, fixture.helper()).unwrap();
    success(&fixture.run(&["credential", "check", "fixture"]));
}

#[test]
fn native_vault_survives_helper_reuse_and_original_cleanup() {
    let _interaction = KEYCHAIN_INTERACTION
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let _no_ui = SecKeychain::disable_user_interaction().unwrap();
    let mut fixture = Fixture::new();
    success(&fixture.setup(false));
    let original_config = fs::read(&fixture.config).unwrap();
    success(&fixture.store("synthetic-vault-value", false));
    success(&fixture.run(&["vault", "migrate", "--all"]));
    success(&fixture.run(&["vault", "status", "--verify"]));
    let vault_config = fs::read(&fixture.config).unwrap();
    assert!(vault_config != original_config);
    fs::write(&fixture.config, &original_config).unwrap();
    success(&fixture.run(&["credential", "check", "fixture"]));
    fs::write(&fixture.config, &vault_config).unwrap();
    success(&fixture.run(&["vault", "cleanup", "--all", "--yes"]));
    fs::write(&fixture.config, original_config).unwrap();
    let removed = fixture.run(&["credential", "check", "fixture", "--json"]);
    assert_eq!(removed.status.code(), Some(4));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&removed.stdout).unwrap()["reason"],
        "missing"
    );
    fs::write(&fixture.config, vault_config).unwrap();
    success(&fixture.setup(false));
    let delivered = fixture.run(&[
        "run",
        "--with",
        "token",
        "--",
        "/bin/sh",
        "-c",
        r#"test "$AGENTENV_SYNTHETIC_TOKEN" = synthetic-vault-value"#,
    ]);
    success(&delivered);
    assert!(delivered.stdout.is_empty() && delivered.stderr.is_empty());
    assert_eq!(
        unsafe { SecKeychainLock(fixture.keychain.as_concrete_TypeRef()) },
        0
    );
    success(&fixture.run(&["vault", "status"]));
    let locked = fixture.run(&["vault", "status", "--verify"]);
    assert_eq!(locked.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&locked.stderr).contains("Keychain locked"));
    fixture
        .keychain
        .unlock(Some("agentenv-native-fixture"))
        .unwrap();
    success(&fixture.run(&["credential", "check", "fixture"]));
}

#[test]
fn native_migration_preserves_an_occupied_destination_and_can_resume_after_a_lost_ack() {
    let _interaction = KEYCHAIN_INTERACTION
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let _no_ui = SecKeychain::disable_user_interaction().unwrap();
    let fixture = Fixture::new();
    success(&fixture.setup(false));
    success(&fixture.store("first-synthetic", false));
    let migrate = [
        "credential",
        "migrate",
        "fixture",
        "--to",
        "keychain",
        "--service",
        "agentenv-test-native-helper",
        "--account",
        "migrated",
    ];
    let original = fs::read(&fixture.config).unwrap();
    let unconfirmed = fixture
        .command(&migrate)
        .env("AGENTENV_TEST_KEYCHAIN_DROP_STORE_REPLY", "1")
        .output()
        .unwrap();
    assert_eq!(unconfirmed.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&unconfirmed.stderr).contains("did not confirm"));
    assert!(fs::read(&fixture.config).unwrap() == original);

    success(&fixture.store("other-synthetic", false));
    let conflict = fixture.run(&migrate);
    assert_eq!(conflict.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("destination"));
    assert!(fs::read(&fixture.config).unwrap() == original);

    success(&fixture.store("first-synthetic", false));
    success(&fixture.run(&migrate));
    assert!(fs::read_to_string(&fixture.config)
        .unwrap()
        .contains("migrated"));
    success(&fixture.run(&["credential", "check", "fixture"]));
}

#[test]
fn credential_remove_deletes_the_native_item_through_the_helper() {
    let _interaction = KEYCHAIN_INTERACTION
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let _no_ui = SecKeychain::disable_user_interaction().unwrap();
    let fixture = Fixture::new();
    success(&fixture.setup(false));
    let status = fixture.run(&["keychain", "status", "--json"]);
    success(&status);
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(
        status["helper"]["details"]["revision"],
        agentenv::macos::VAULT_UNLOCK_REVISION
    );

    success(&fixture.store("native-remove-value", false));
    success(&fixture.run(&["unset", "token"]));
    let removed = fixture.run(&[
        "credential",
        "remove",
        "fixture",
        "--delete-stored",
        "--yes",
    ]);
    success(&removed);
    let stdout = String::from_utf8_lossy(&removed.stdout);
    assert!(stdout.contains("Deleted the keychain value"), "{stdout}");
    assert!(!fs::read_to_string(&fixture.config)
        .unwrap()
        .contains("[credentials.fixture]"));
    assert_eq!(
        fixture
            .keychain
            .find_generic_password("agentenv-test-native-helper", "fixture")
            .map(|_| ())
            .unwrap_err()
            .code(),
        -25300,
        "the item no longer exists"
    );

    // A definition whose item is already gone is still removed.
    success(&fixture.run(&[
        "credential",
        "add",
        "fixture",
        "--description",
        "Synthetic native credential.",
        "--provider",
        "keychain",
        "--service",
        "agentenv-test-native-helper",
        "--account",
        "fixture",
        "--inject-as",
        "AGENTENV_SYNTHETIC_TOKEN",
    ]));
    let absent = fixture.run(&[
        "credential",
        "remove",
        "fixture",
        "--delete-stored",
        "--yes",
    ]);
    success(&absent);
    assert!(String::from_utf8_lossy(&absent.stdout).contains("No keychain value was stored"));
}

#[test]
fn helper_refuses_an_invocation_without_a_private_channel() {
    let output = Command::new(cargo_bin("agentenv-keychain-helper"))
        .arg("--serve")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    assert!(output.stdout.is_empty());
}

#[test]
fn missing_helper_fails_without_implicit_installation_or_cli_substitution() {
    let _interaction = KEYCHAIN_INTERACTION
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let _no_ui = SecKeychain::disable_user_interaction().unwrap();
    let mut fixture = Fixture::new();
    fixture.without_companion();
    for args in [
        vec!["--version"],
        vec!["--help"],
        vec!["keychain", "status", "--json"],
    ] {
        success(&fixture.run(&args));
    }
    for args in [vec!["--identity"], vec!["--serve"]] {
        assert_eq!(fixture.run(&args).status.code(), Some(1));
    }
    let missing = fixture.run(&["credential", "check", "fixture"]);
    assert_eq!(missing.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("keychain setup"));
    assert_eq!(
        fixture
            .store("synthetic-unwritten-value", false)
            .status
            .code(),
        Some(4)
    );
    assert!(!fixture.directory.path().join("data").exists());
    assert_eq!(
        fixture
            .keychain
            .find_generic_password("agentenv-test-native-helper", "fixture")
            .unwrap_err()
            .code(),
        -25300,
        "failed storage does not create a credential"
    );

    assert!(!fixture.run(&["keychain", "setup"]).status.success());
    assert!(!fixture.helper().exists());
    assert!(!fixture
        .helper()
        .parent()
        .unwrap()
        .join("signing.toml")
        .exists());
    let mut selected_cli = fixture.command(&["keychain", "setup", "--from"]);
    selected_cli.arg(&fixture.binary);
    assert!(!selected_cli.output().unwrap().status.success());
    assert!(!fixture.helper().exists());

    let candidate = fixture.directory.path().join("agentenv-keychain-helper");
    fs::write(&candidate, b"invalid executable").unwrap();
    fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!fixture.run(&["keychain", "setup"]).status.success());
    assert!(!fixture.helper().exists());
    fs::remove_file(candidate).unwrap();
    success(&fixture.setup(false));
    success(&fixture.store("synthetic-explicitly-stored-value", false));
    success(&fixture.run(&["credential", "check", "fixture"]));
}

#[test]
#[ignore = "opens system unlock windows for a disposable Keychain; requires explicit local UI verification"]
fn system_unlock_resumes_read_and_cancellation_remains_explicit() {
    let _interaction = KEYCHAIN_INTERACTION
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let fixture = Fixture::new();
    success(&fixture.setup(false));
    success(&fixture.store("synthetic-unlock-fixture", false));
    for should_unlock in [true, false] {
        assert_eq!(
            unsafe { SecKeychainLock(fixture.keychain.as_concrete_TypeRef()) },
            0
        );
        let mut command = fixture.command(&["credential", "check", "fixture"]);
        command
            .env_remove("AGENTENV_TEST_KEYCHAIN_NO_UI")
            .env("HOME", std::env::var_os("HOME").expect("real desktop home"));
        println!(
            "System unlock fixture phase: {}. Keychain: {}",
            if should_unlock {
                "complete unlock"
            } else {
                "cancel unlock"
            },
            fixture.keychain_path.display()
        );
        let result = command.output().unwrap();
        if should_unlock {
            success(&result);
            let status = fixture.run(&["keychain", "status", "--json"]);
            success(&status);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&status.stdout).unwrap()["keychain"]
                    ["unlocked"],
                true
            );
        } else {
            assert_eq!(result.status.code(), Some(4));
            assert!(String::from_utf8_lossy(&result.stderr).contains("cancelled"));
            let status = fixture.run(&["keychain", "status", "--json"]);
            success(&status);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&status.stdout).unwrap()["keychain"]
                    ["unlocked"],
                false
            );
        }
    }
}

#[test]
fn native_privileged_helper_isolates_keys_and_reuses_only_the_sudo_grant() {
    verify_privileged_helper(false);
}

#[test]
#[ignore = "requires Touch ID and a separate system identity confirmation using a disposable keychain"]
fn touch_id_and_backup_confirmation_on_disposable_vault() {
    verify_privileged_helper(true);
}

fn verify_privileged_helper(interactive: bool) {
    use agentenv::config::{CredentialDef, CredentialUsage, Provider};
    use agentenv::credential::resolver::{resolve_detailed, ResolutionStage, ResolveError};
    use agentenv::credential::vault::VaultError;
    let _interaction = KEYCHAIN_INTERACTION
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let _no_ui = SecKeychain::disable_user_interaction().unwrap();
    let fixture = Fixture::new();
    success(&fixture.setup(false));
    success(&fixture.store("synthetic-native-privilege", false));
    success(&fixture.run(&["unset", "token"]));
    success(&fixture.run(&["credential", "update", "fixture", "--usage", "sudo"]));
    let verified = |args: &[&str]| {
        let out = fixture
            .command(args)
            .env("AGENTENV_TEST_VAULT_AUTH", "allow")
            .output()
            .unwrap();
        success(&out);
        out
    };
    let cmd = ["vault", "migrate", "--all"];
    let denied = fixture.run(&cmd);
    assert_eq!(denied.status.code(), Some(4));
    verified(&cmd);
    let status = || {
        let out = fixture.run(&["vault", "status", "--verify", "--json"]);
        success(&out);
        let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(data["privileged_items"], 1);
        data["authorization_remaining_seconds"].as_u64().unwrap()
    };
    assert_eq!(status(), 0);
    let definition = CredentialDef {
        name: "fixture".into(),
        description: "Test native privileged delivery.".into(),
        provider: Provider::Vault {
            slot: "fixture".into(),
        },
        usages: vec![CredentialUsage::Sudo],
        policy: Default::default(),
        inject_as: None,
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let resolve = |permit: bool| {
        let wrapper = fixture.directory.path().join("privileged-resolver");
        let quoted = |p: &Path| format!("'{}'", p.to_string_lossy().replace('\'', "'\"'\"'"));
        let verification = match (interactive, permit) {
            (true, true) => "unset AGENTENV_TEST_KEYCHAIN_NO_UI AGENTENV_TEST_VAULT_AUTH",
            (false, true) => "export AGENTENV_TEST_KEYCHAIN_NO_UI=1 AGENTENV_TEST_VAULT_AUTH=allow",
            (_, false) => "export AGENTENV_TEST_KEYCHAIN_NO_UI=1 AGENTENV_TEST_VAULT_AUTH=deny",
        };
        fs::write(&wrapper, format!(
            "#!/bin/sh\nexport HOME={}\nexport XDG_DATA_HOME={}\nexport AGENTENV_TEST_NATIVE_KEYCHAIN={}\n{verification}\nexec {} \"$@\"\n",
            quoted(fixture.directory.path()),quoted(&fixture.directory.path().join("data")),
            quoted(&fixture.keychain_path),quoted(&fixture.binary)
        )).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
        runtime.block_on(resolve_detailed(
            &wrapper,
            &definition,
            ResolutionStage::Sudo,
            255,
            std::time::Duration::from_secs(if interactive { 240 } else { 15 }),
        ))
    };
    assert_eq!(
        resolve(false).unwrap_err(),
        ResolveError::Vault(VaultError::IdentityUnavailable)
    );
    assert_eq!(status(), 0);
    if interactive {
        println!("Confirm the 24-hour grant for the disposable vault with Touch ID.");
    }
    resolve(true).unwrap();
    assert!((86_300..=86_400).contains(&status()));
    resolve(false).unwrap();
    if interactive {
        println!("A separate process reused the grant. Confirm the disposable vault backup.");
        let file = fixture.directory.path().join("test.aev");
        let mut child = fixture
            .command(&[
                "vault",
                "backup",
                file.to_str().unwrap(),
                "--passphrase-stdin",
            ])
            .env_remove("AGENTENV_TEST_KEYCHAIN_NO_UI")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"synthetic-backup-only")
            .unwrap();
        success(&child.wait_with_output().unwrap());
        assert!(file.is_file());
        success(&fixture.run(&["vault", "lock"]));
        assert_eq!(status(), 0);
        return;
    }
    // Only the disposable Keychain is locked. Its independent lock can
    // prevent access without ending the existing biometric authorization.
    let mut store = fixture.keychain.clone();
    // SAFETY: store owns a reference to this fixture's temporary Keychain.
    assert_eq!(unsafe { SecKeychainLock(store.as_concrete_TypeRef()) }, 0);
    assert!(
        matches!(resolve(false), Err(ResolveError::Keychain(failure)) if failure.locked == Some(true))
    );
    store.unlock(Some("agentenv-native-fixture")).unwrap();
    assert!((86_300..=86_400).contains(&status()));
    resolve(false).unwrap();
    let denied = fixture.run(&["vault", "rotate-key"]);
    assert_eq!(
        denied.status.code(),
        Some(4),
        "sudo approval cannot authorize rotation"
    );
    success(&fixture.run(&["vault", "lock"]));
    assert_eq!(status(), 0);
    assert!(resolve(false).is_err());
    verified(&["vault", "unlock"]);
    success(&fixture.run(&["vault", "unlock"]));
    assert_eq!(fixture.run(&["vault", "renew"]).status.code(), Some(4));
    resolve(false).unwrap();
    verified(&["vault", "renew"]);
    resolve(false).unwrap();
    let rotated = verified(&["vault", "rotate-key", "--json"]);
    let change: serde_json::Value = serde_json::from_slice(&rotated.stdout).unwrap();
    assert_eq!(status(), 0);
    assert!(resolve(false).is_err());
    verified(&[
        "vault",
        "retire-key",
        change["previous"].as_str().unwrap(),
        "--yes",
    ]);
    success(&fixture.run(&["credential", "check", "fixture"]));
}
