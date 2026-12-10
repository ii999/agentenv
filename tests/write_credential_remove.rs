//! Integration coverage for `agentenv credential remove`: reference checks,
//! format-preserving definition removal, and opt-in deletion of the stored
//! keychain value.

mod helpers;

use helpers::{assert_exit, assert_mentions, read_config, run_ac, staged_config};

const CONFIG: &str = r#"version = 1
default_profile = "work"

[profiles.work]
description = "Work environment."

[profiles.work.llm]
description = "LLM entry."
api_key = "credential://llm_token"

[profiles.work.admin]
description = "Production administrator."
kind = "sudo-target"

[profiles.work.admin.sudo]
transport = "ssh"
credential = "credential://sudo_password"
auth_user = "deploy"
run_as = "root"
sudo_path = "/usr/bin/sudo"

[profiles.work.admin.sudo.ssh]
mode = "explicit"
hostname = "203.0.113.10"
user = "deploy"
port = 2222
host_key_alias = "agentenv-prod"
known_hosts_file = "/etc/ssh/known_hosts"
helper_path = "/home/deploy/.local/libexec/agentenv-sudo-helper"

[profiles.work.admin.sudo.ssh.auth]
method = "password"
credential = "credential://login_password"

# Unused env credential kept for removal.
[credentials.unused_env]
description = "Unused env credential."
provider = "env"
name = "UNUSED_TOKEN"
inject_as = "UNUSED"

[credentials.llm_token]
description = "LLM token."
provider = "env"
name = "LLM_TOKEN"
inject_as = "LLM_API_KEY"

[credentials.sudo_password]
description = "Sudo password."
provider = "keychain"
service = "agentenv.test"
account = "sudo"
usages = ["sudo"]

[credentials.login_password]
description = "SSH login password."
provider = "keychain"
service = "agentenv.test"
account = "login"
usages = ["ssh-password"]

[credentials.unused_keychain]
description = "Unused keychain credential."
provider = "keychain"
service = "agentenv.test"
account = "unused"
inject_as = "UNUSED_KEYCHAIN"
"#;

#[test]
fn remove_deletes_only_the_unreferenced_definition() {
    let (_dir, config) = staged_config(CONFIG);

    let run = run_ac(&config, &[], &["credential", "remove", "unused_env"]);
    assert_exit(&run, 0, "an unreferenced definition is removed");
    assert_mentions(
        &run,
        "Removed credential definition 'unused_env'",
        "success",
    );

    let after = read_config(&config);
    assert!(!after.contains("[credentials.unused_env]"), "{after}");
    assert!(!after.contains("UNUSED_TOKEN"), "{after}");
    let expected = CONFIG.replace(
        "# Unused env credential kept for removal.\n[credentials.unused_env]\ndescription = \"Unused env credential.\"\nprovider = \"env\"\nname = \"UNUSED_TOKEN\"\ninject_as = \"UNUSED\"\n\n",
        "",
    );
    assert_eq!(after, expected, "every other byte of the file is preserved");
}

#[test]
fn remove_refuses_every_kind_of_reference_and_leaves_the_file_unchanged() {
    let (_dir, config) = staged_config(CONFIG);

    for (name, path) in [
        ("llm_token", "profiles.work.llm.api_key"),
        ("sudo_password", "profiles.work.admin.sudo.credential"),
        (
            "login_password",
            "profiles.work.admin.sudo.ssh.auth.credential",
        ),
    ] {
        let run = run_ac(&config, &[], &["credential", "remove", name]);
        assert_exit(&run, 1, "a referenced credential is refused");
        assert_mentions(&run, path, "the referencing path is listed");
        assert_eq!(read_config(&config), CONFIG, "a refusal never writes");
    }
}

#[test]
fn remove_reports_unknown_credentials_and_rejects_json() {
    let (_dir, config) = staged_config(CONFIG);

    let missing = run_ac(&config, &[], &["credential", "remove", "nope"]);
    assert_exit(&missing, 3, "an undefined credential is not found");

    let json = run_ac(
        &config,
        &[],
        &["--json", "credential", "remove", "unused_env"],
    );
    assert_exit(&json, 1, "write commands have no JSON output");
    assert_eq!(read_config(&config), CONFIG);
}

#[test]
fn delete_stored_is_refused_for_externally_managed_providers() {
    let (_dir, config) = staged_config(CONFIG);

    let run = run_ac(
        &config,
        &[],
        &[
            "credential",
            "remove",
            "unused_env",
            "--delete-stored",
            "--yes",
        ],
    );
    assert_exit(&run, 1, "env values are not stored by agentenv");
    assert_mentions(&run, "env provider", "the provider is named");
    assert_eq!(read_config(&config), CONFIG);
}

#[test]
fn yes_requires_delete_stored() {
    let (_dir, config) = staged_config(CONFIG);

    let run = run_ac(
        &config,
        &[],
        &["credential", "remove", "unused_env", "--yes"],
    );
    assert_exit(&run, 1, "--yes without --delete-stored is a usage error");
    assert_mentions(&run, "--delete-stored", "the missing flag is named");
    assert_eq!(read_config(&config), CONFIG);
}

/// Stored-value deletion runs against the file-backed test keychain, which
/// exists only with the `test-support` feature.
#[cfg(feature = "test-support")]
mod stored {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::helpers::{
        assert_exit, assert_mentions, assert_omits, read_config, run_ac, staged_config, Run,
    };
    use super::CONFIG;

    const SENTINEL: &str = "credential-remove-sentinel-5q2w";

    fn store_with(directory: &Path, accounts: &[&str]) -> PathBuf {
        let records: Vec<_> = accounts
            .iter()
            .map(|account| {
                serde_json::json!({
                    "service": "agentenv.test",
                    "account": account,
                    "value": format!("{SENTINEL}-{account}").into_bytes(),
                })
            })
            .collect();
        let path = directory.join("store.json");
        fs::write(&path, serde_json::to_vec(&records).unwrap()).unwrap();
        path
    }

    fn stored_accounts(store: &Path) -> Vec<String> {
        let records: Vec<serde_json::Value> =
            serde_json::from_slice(&fs::read(store).unwrap()).unwrap();
        records
            .iter()
            .map(|record| record["account"].as_str().unwrap().to_owned())
            .collect()
    }

    fn remove(config: &Path, store: &Path, args: &[&str]) -> Run {
        let mut full = vec!["credential", "remove"];
        full.extend_from_slice(args);
        run_ac(
            config,
            &[("AGENTENV_TEST_KEYCHAIN", store.to_str().unwrap())],
            &full,
        )
    }

    #[test]
    fn without_delete_stored_the_value_is_kept() {
        let (dir, config) = staged_config(CONFIG);
        let store = store_with(dir.path(), &["unused", "sudo"]);

        let run = remove(&config, &store, &["unused_keychain"]);
        assert_exit(&run, 0, "the definition is removed");
        assert_mentions(&run, "was kept", "the kept value is reported");
        assert!(!read_config(&config).contains("[credentials.unused_keychain]"));
        assert_eq!(stored_accounts(&store), ["unused", "sudo"]);
    }

    #[test]
    fn delete_stored_needs_confirmation_without_a_terminal() {
        let (dir, config) = staged_config(CONFIG);
        let store = store_with(dir.path(), &["unused"]);

        let run = remove(&config, &store, &["unused_keychain", "--delete-stored"]);
        assert_exit(&run, 1, "a non-terminal deletion needs --yes");
        assert_mentions(&run, "--yes", "the confirmation flag is named");
        assert_eq!(read_config(&config), CONFIG);
        assert_eq!(stored_accounts(&store), ["unused"]);
    }

    #[test]
    fn delete_stored_removes_only_this_value_then_the_definition() {
        let (dir, config) = staged_config(CONFIG);
        let store = store_with(dir.path(), &["sudo", "unused", "login"]);

        let run = remove(
            &config,
            &store,
            &["unused_keychain", "--delete-stored", "--yes"],
        );
        assert_exit(&run, 0, "the value and definition are removed");
        assert_mentions(
            &run,
            "Deleted the keychain value",
            "the deletion is reported",
        );
        assert_omits(&run, SENTINEL, "no stored value is printed");
        assert!(!read_config(&config).contains("[credentials.unused_keychain]"));
        assert_eq!(stored_accounts(&store), ["sudo", "login"]);
    }

    #[test]
    fn an_absent_value_is_reported_and_the_definition_still_removed() {
        let (dir, config) = staged_config(CONFIG);
        let store = store_with(dir.path(), &["sudo"]);

        let run = remove(
            &config,
            &store,
            &["unused_keychain", "--delete-stored", "--yes"],
        );
        assert_exit(&run, 0, "an absent value does not block removal");
        assert_mentions(&run, "No keychain value was stored", "absence is reported");
        assert!(!read_config(&config).contains("[credentials.unused_keychain]"));
        assert_eq!(stored_accounts(&store), ["sudo"]);
    }

    #[test]
    fn a_shared_keychain_item_is_not_deleted() {
        let shared = format!(
            "{CONFIG}\n[credentials.unused_alias]\ndescription = \"Alias.\"\nprovider = \"keychain\"\nservice = \"agentenv.test\"\naccount = \"unused\"\ninject_as = \"ALIAS\"\n"
        );
        let (dir, config) = staged_config(&shared);
        let store = store_with(dir.path(), &["unused"]);

        let run = remove(
            &config,
            &store,
            &["unused_keychain", "--delete-stored", "--yes"],
        );
        assert_exit(&run, 1, "a shared item is refused");
        assert_mentions(&run, "'unused_alias'", "the sharing definition is named");
        assert_eq!(read_config(&config), shared);
        assert_eq!(stored_accounts(&store), ["unused"]);
    }

    // Directory permissions do not stop root, and Windows has no mode bits.
    #[cfg(unix)]
    #[test]
    fn an_unwritable_config_directory_keeps_the_stored_value() {
        use std::os::unix::fs::PermissionsExt;

        let (config_dir, config) = staged_config(CONFIG);
        let store_dir = tempfile::TempDir::new().unwrap();
        let store = store_with(store_dir.path(), &["unused"]);
        fs::set_permissions(config_dir.path(), fs::Permissions::from_mode(0o555)).unwrap();

        let run = remove(
            &config,
            &store,
            &["unused_keychain", "--delete-stored", "--yes"],
        );
        fs::set_permissions(config_dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_exit(&run, 2, "the replacement file cannot be created");
        assert_eq!(read_config(&config), CONFIG);
        assert_eq!(stored_accounts(&store), ["unused"], "the value is kept");
    }

    // A locked file can be read and its directory written, but rename over
    // it fails; the removal must fail before the value is touched.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_locked_config_file_keeps_the_stored_value() {
        let (dir, config) = staged_config(CONFIG);
        let store = store_with(dir.path(), &["unused"]);
        let lock = |flag: &str| {
            let status = std::process::Command::new("/usr/bin/chflags")
                .arg(flag)
                .arg(&config)
                .status()
                .unwrap();
            assert!(status.success());
        };
        lock("uchg");

        let run = remove(
            &config,
            &store,
            &["unused_keychain", "--delete-stored", "--yes"],
        );
        lock("nouchg");
        assert_exit(&run, 2, "the config file cannot be replaced");
        assert_eq!(read_config(&config), CONFIG);
        assert_eq!(stored_accounts(&store), ["unused"], "the value is kept");
    }

    #[test]
    fn a_refused_deletion_restores_the_definition() {
        let (dir, config) = staged_config(CONFIG);
        let store = dir.path().join("store.json");
        fs::write(&store, b"not a test store").unwrap();

        let run = remove(
            &config,
            &store,
            &["unused_keychain", "--delete-stored", "--yes"],
        );
        assert_exit(&run, 4, "the provider refuses the deletion");
        assert_mentions(&run, "was restored", "the restore is reported");
        assert_eq!(read_config(&config), CONFIG, "the definition is back");
    }

    // The removal holds the config write lock from loading the file until the
    // deletion has an outcome, so a competing writer cannot add a definition
    // for the item that is about to be deleted.
    #[test]
    fn a_competing_writer_waits_until_the_deletion_finishes() {
        use std::time::{Duration, Instant};

        let (dir, config) = staged_config(CONFIG);
        let store = store_with(dir.path(), &["unused"]);
        let barrier = tempfile::TempDir::new().unwrap();
        // assert_cmd cannot spawn, and both processes must run at once.
        let agentenv = || {
            let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin("agentenv"));
            command.env_clear();
            for name in ["PATH", "SYSTEMROOT"] {
                if let Some(value) = std::env::var_os(name) {
                    command.env(name, value);
                }
            }
            command
                .current_dir(dir.path())
                .env("AGENTENV_FILE", &config)
                .env("AGENTENV_NO_PROJECT", "1");
            command
        };
        let mut removal = agentenv();
        removal
            .env("AGENTENV_TEST_KEYCHAIN", &store)
            .env("AGENTENV_TEST_KEYCHAIN_DELETE_BARRIER", barrier.path())
            .args([
                "credential",
                "remove",
                "unused_keychain",
                "--delete-stored",
                "--yes",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let removal = removal.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !barrier.path().join("paused").exists() {
            assert!(
                Instant::now() < deadline,
                "the removal reaches the deletion"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let mut alias = agentenv();
        alias
            .args([
                "credential",
                "add",
                "unused_alias",
                "--description",
                "Alias.",
                "--provider",
                "keychain",
                "--service",
                "agentenv.test",
                "--account",
                "unused",
                "--inject-as",
                "ALIAS",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut alias = alias.spawn().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            alias.try_wait().unwrap().is_none(),
            "the competing writer waits for the lock"
        );
        assert!(!read_config(&config).contains("unused_alias"));

        fs::write(barrier.path().join("resume"), b"").unwrap();
        let removal = removal.wait_with_output().unwrap();
        assert!(removal.status.success(), "{removal:?}");
        let alias = alias.wait_with_output().unwrap();
        assert!(alias.status.success(), "{alias:?}");
        assert!(
            String::from_utf8_lossy(&alias.stderr).contains("Waiting for another agentenv command")
        );
        let after = read_config(&config);
        assert!(!after.contains("[credentials.unused_keychain]"), "{after}");
        assert!(after.contains("[credentials.unused_alias]"), "{after}");
        assert!(stored_accounts(&store).is_empty());
    }

    #[test]
    fn a_referenced_credential_keeps_its_value() {
        let (dir, config) = staged_config(CONFIG);
        let store = store_with(dir.path(), &["sudo"]);

        let run = remove(
            &config,
            &store,
            &["sudo_password", "--delete-stored", "--yes"],
        );
        assert_exit(&run, 1, "references are checked before any deletion");
        assert_eq!(read_config(&config), CONFIG);
        assert_eq!(stored_accounts(&store), ["sudo"]);
    }
}
