//! End-to-end vault workflows. Every subprocess sees a private data
//! directory and only the synthetic platform store in that directory.
#![cfg(all(feature = "test-support", debug_assertions))]
mod helpers;
#[path = "vault/privilege.rs"]
mod privilege;

use std::fs;
use std::path::PathBuf;

use helpers::{
    assert_exit, command_with_project_discovery, read_config, staged_config, Run, SENTINELS,
    SENTINEL_ARRAY, SENTINEL_NESTED, SENTINEL_PLAIN, SENTINEL_UPPER,
};
use serde_json::{json, Value};

const CONFIG: &str = r#"version = 1
default_profile = "work"

[profiles.work]
description = "Test profile."

[profiles.work.client]
description = "Keep this entry."
token = "credential://demo" # Keep this comment.
other = "credential://other"

[credentials.demo]
description = "First token."
provider = "keychain"
service = "fixture.service"
account = "first"
inject_as = "DEMO"
expires_at = "2099-01-01T00:00:00Z"

[credentials.alias]
description = "Read the same token through a pipe."
provider = "keychain"
service = "fixture.service"
account = "first"
usages = ["stdin"]

[credentials.other]
description = "Second token."
provider = "keychain"
service = "fixture.service"
account = "second"
inject_as = "OTHER"

[credentials.admin]
description = "Synthetic administrator."
provider = "keychain"
service = "fixture.service"
account = "third"
usages = ["sudo"]
"#;

const MASTER: &str = "io.github.ii999.agentenv.vault.v2";
const MIGRATE: &[&str] = &["vault", "migrate", "--all", "--exclude-auth"];
const VERIFY: &[&str] = &["vault", "status", "--verify"];
const CLEAN: &[&str] = &["vault", "cleanup", "--all", "--yes"];

struct Fixture {
    directory: tempfile::TempDir,
    config: PathBuf,
    file: PathBuf,
    store: PathBuf,
    reads: PathBuf,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let (directory, config) = staged_config(config);
        let root = directory.path();
        Self {
            config,
            file: root.join("agentenv/vault/credentials.aev"),
            store: root.join("keychain.json"),
            reads: root.join("reads"),
            directory,
        }
    }

    fn seeded() -> Self {
        let fixture = Self::new(CONFIG);
        for (name, value) in [
            ("demo", SENTINEL_PLAIN),
            ("other", SENTINEL_NESTED),
            ("admin", SENTINEL_ARRAY),
        ] {
            fixture.input(&["credential", "set", name], value, 0);
        }
        fixture
    }

    fn command(&self) -> assert_cmd::Command {
        let mut cmd = command_with_project_discovery(&self.config);
        let root = self.directory.path();
        cmd.env("AGENTENV_NO_PROJECT", "1")
            .env("HOME", root)
            .env("XDG_DATA_HOME", root)
            .env("LOCALAPPDATA", root)
            .env("AGENTENV_TEST_KEYCHAIN", &self.store)
            .env("AGENTENV_TEST_VAULT_AUTH", "allow")
            .env("AGENTENV_TEST_VAULT_PROMPTS", root.join("prompt-log"))
            .env("AGENTENV_TEST_KEYCHAIN_READ_COUNT", &self.reads);
        cmd
    }

    #[track_caller]
    fn input(&self, args: &[&str], value: &str, code: i32) -> Run {
        let run = Run::from_output(
            self.command()
                .args(args)
                .write_stdin(value)
                .output()
                .unwrap(),
            args,
        );
        assert_exit(&run, code, "vault operation");
        run
    }

    #[track_caller]
    fn run(&self, args: &[&str]) -> Run {
        self.input(args, "", 0)
    }

    #[track_caller]
    fn report(&self, args: &[&str], code: i32) -> Value {
        let run = self.input(&[&["--json"], args].concat(), "", code);
        serde_json::from_str(&run.stdout).unwrap()
    }

    fn items(&self) -> Vec<Value> {
        serde_json::from_slice(&fs::read(&self.store).unwrap()).unwrap()
    }

    fn set_items(&self, items: &[Value]) {
        fs::write(&self.store, serde_json::to_vec(items).unwrap()).unwrap();
    }

    fn reads(&self) -> u64 {
        let count = if self.reads.exists() {
            fs::metadata(&self.reads).unwrap().len()
        } else {
            0
        };
        fs::write(&self.reads, b"").unwrap();
        count
    }

    fn assert_encrypted(&self, bytes: &[u8]) {
        let master = self
            .items()
            .into_iter()
            .find(|i| i["service"] == MASTER)
            .unwrap();
        let key = serde_json::from_value::<Vec<u8>>(master["value"].clone()).unwrap();
        assert!(!bytes.windows(key.len()).any(|part| part == key));
        for marker in SENTINELS.iter().copied().chain(["fixture.service", "demo"]) {
            assert!(!bytes
                .windows(marker.len())
                .any(|part| part == marker.as_bytes()));
        }
    }
}

#[test]
fn preview_excludes_sensitive_aliases_and_reads_nothing() {
    let config = format!("{CONFIG}\n[credentials.shell]\ndescription='SSH alias.'\nprovider='keychain'\nservice='fixture.service'\naccount='second'\nusages=['ssh-password']\n");
    let f = Fixture::new(&config);
    let preview = f.report(&[MIGRATE, &["--dry-run"]].concat(), 0);
    let bindings = preview["bindings"].as_array().unwrap();
    assert_eq!(bindings.len(), 2);
    assert_eq!(bindings[0]["slot"], "demo");
    assert_eq!(bindings[1]["slot"], "demo");
    let excluded = f.report(&[MIGRATE, &["--dry-run", "--exclude", "alias"]].concat(), 0);
    assert_eq!(excluded["bindings"], json!([]));
    assert_eq!(f.report(&["vault", "status"], 0)["initialized"], false);
    assert_eq!(read_config(&f.config), config);
    assert!(!f.file.parent().unwrap().exists());
    assert!(!f.store.exists());
    assert_eq!(f.reads(), 0);
}

#[test]
fn migration_preserves_references_policies_and_originals_until_explicit_cleanup() {
    let f = Fixture::seeded();
    let sources = f.items();
    f.run(MIGRATE);
    let current = f.items();
    assert_eq!(current.len(), sources.len() + 1);
    assert!(sources.iter().all(|item| current.contains(item)));
    assert_eq!(current.last().unwrap()["service"], MASTER);
    f.assert_encrypted(&fs::read(&f.file).unwrap());

    let text = read_config(&f.config);
    assert!(text.starts_with(CONFIG.split("[credentials.demo]").next().unwrap()));
    assert!(!SENTINELS.iter().any(|s| text.contains(s)));
    let config: toml::Value = toml::from_str(&text).unwrap();
    let defs = &config["credentials"];
    assert_eq!(defs["admin"]["provider"].as_str(), Some("keychain"));
    assert_eq!(defs["demo"]["slot"], defs["alias"]["slot"]);
    assert_eq!(
        defs["demo"]["expires_at"].as_str(),
        Some("2099-01-01T00:00:00Z")
    );
    assert!(defs["alias"].get("expires_at").is_none());
    assert!(defs["demo"].get("service").is_none());
    let status = f.report(VERIFY, 0);
    assert_eq!(status["items"], 2);
    assert_eq!(status["retained_sources"], 2);
    assert_eq!(f.report(MIGRATE, 0)["bindings"], json!([]));
    let preview = f.report(&["vault", "cleanup", "--all"], 0);
    assert_eq!(preview["items"].as_array().unwrap().len(), 2);
    assert!(f.items() == current);
    f.reads();
    let result = f.report(CLEAN, 0);
    assert_eq!(f.reads(), 3, "one master key and one read per original");
    assert!(result["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["status"] == "deleted"));
    assert_eq!(f.items().len(), 2);
    assert_eq!(f.report(VERIFY, 0)["retained_sources"], 0);
    for name in ["demo", "alias", "other", "admin"] {
        f.run(&["credential", "check", name]);
    }
}

#[test]
fn migrating_an_alias_checks_its_own_value_limits_without_another_lookup() {
    let f = Fixture::new(&CONFIG.replace("usages = [\"stdin\"]", "usages = [\"fill\"]"));
    f.input(&["credential", "set", "demo"], "multiple\nlines", 0);
    let original = read_config(&f.config);
    f.input(&["vault", "migrate", "demo", "alias"], "", 4);
    assert_eq!(f.reads(), 1);
    assert!(!f.file.exists());
    assert_eq!(read_config(&f.config), original);
}

#[test]
fn failed_source_or_occupied_destination_keeps_original_bindings() {
    let f = Fixture::new(CONFIG);
    f.input(&["credential", "set", "demo"], SENTINEL_PLAIN, 0);
    let old = f.items();
    f.input(MIGRATE, "", 4);
    assert!(f.items() == old);
    assert_eq!(read_config(&f.config), CONFIG);
    assert!(!f.file.exists());
    f.input(&["credential", "set", "other"], SENTINEL_NESTED, 0);
    f.run(MIGRATE);
    let saved = fs::read(&f.file).unwrap();
    fs::write(&f.config, CONFIG).unwrap();
    f.input(&["credential", "set", "demo"], SENTINEL_ARRAY, 0);
    let conflicting = f.items();
    f.input(MIGRATE, "", 1);
    assert_eq!(read_config(&f.config), CONFIG);
    assert!(f.items() == conflicting);
    assert!(fs::read(&f.file).unwrap() == saved);
}

#[test]
fn cleanup_refuses_referenced_or_changed_originals() {
    let f = Fixture::seeded();
    f.run(&["vault", "migrate", "demo"]);
    let before = f.items();
    assert!(f.input(CLEAN, "", 1).stderr.contains("alias"));
    assert!(f.items() == before);
    f.run(&["credential", "remove", "alias"]);
    let mut changed = before;
    changed[0]["value"] = json!(SENTINEL_UPPER.as_bytes());
    f.set_items(&changed);
    assert!(f.input(CLEAN, "", 4).stderr.contains("differ"));
    assert!(f.items() == changed);
    assert_eq!(f.report(VERIFY, 0)["retained_sources"], 1);
}

#[test]
fn one_operation_reads_the_master_only_once_even_on_refusal() {
    let f = Fixture::seeded();
    f.run(MIGRATE);
    f.reads();
    f.run(&["credential", "list", "--json"]);
    f.run(&["credential", "refs", "demo"]);
    f.run(&["run", "--plan", "--with", "client"]);
    f.run(&["doctor", "--with", "client"]);
    assert_eq!(f.reads(), 0);
    let doctor = ["doctor", "--resolve", "--with", "client"];
    f.run(&doctor);
    assert_eq!(f.reads(), 1);
    #[cfg(unix)]
    {
        f.run(&["run", "--with", "client", "--stdin-from", "alias", "--", "/bin/sh", "-c",
            r#"test -n "$DEMO" && test "$DEMO" = "$(cat)" && test -n "$OTHER" && test "$OTHER" != "$DEMO""#]);
        assert_eq!(f.reads(), 1);
    }
    f.set_items(&[]);
    let failed = f.report(&doctor, 4);
    assert_eq!(f.reads(), 1);
    assert_eq!(
        failed["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|check| check["reason"] == "key-missing")
            .count(),
        2
    );
}

#[test]
fn missing_wrong_or_damaged_key_material_never_reinitializes_the_vault() {
    let f = Fixture::seeded();
    f.run(MIGRATE);
    let bytes = fs::read(&f.file).unwrap();
    let mut items = f.items();
    let mut key = items.pop().unwrap();
    f.set_items(&items);
    assert_eq!(f.report(&["vault", "init"], 4)["reason"], "key-missing");
    assert!(f.items() == items);
    key["value"] = json!("0".repeat(64).as_bytes());
    items.push(key);
    f.set_items(&items);
    assert_eq!(f.report(VERIFY, 4)["reason"], "integrity");
    items.last_mut().unwrap()["value"] = json!(b"invalid");
    f.set_items(&items);
    assert_eq!(
        f.report(&["credential", "check", "demo"], 4)["reason"],
        "key-invalid"
    );
    assert!(fs::read(&f.file).unwrap() == bytes);
}

#[test]
fn damaged_ciphertext_cannot_drive_a_write_or_a_cleanup() {
    let f = Fixture::seeded();
    f.run(MIGRATE);
    let original = f.items();
    let mut bytes = fs::read(&f.file).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&f.file, &bytes).unwrap();
    assert_eq!(f.report(CLEAN, 4)["reason"], "integrity");
    f.input(&["credential", "set", "demo"], SENTINEL_UPPER, 4);
    assert!(f.items() == original);
    assert!(fs::read(&f.file).unwrap() == bytes);
    fs::write(&f.file, &bytes[..20]).unwrap();
    assert_eq!(f.report(VERIFY, 4)["reason"], "format");
    fs::remove_file(&f.file).unwrap();
    f.reads();
    assert_eq!(
        f.report(&["vault", "migrate", "admin"], 4)["reason"],
        "uninitialized"
    );
    assert_eq!(f.reads(), 0);
    assert!(!f.file.exists());
}

#[test]
fn portable_backup_recovers_into_a_new_store_and_carries_no_deletion_rights() {
    let f = Fixture::seeded();
    f.run(MIGRATE);
    let encrypted = fs::read(&f.file).unwrap();
    let config = read_config(&f.config);
    let items = f.items();
    let archive = f.directory.path().join("portable.aev");
    let backup = [
        "vault",
        "backup",
        archive.to_str().unwrap(),
        "--passphrase-stdin",
    ];
    f.input(&backup, "\n", 1);
    f.input(&backup, "two\nlines", 1);
    assert!(!archive.exists());
    f.input(&backup, &format!("{SENTINEL_UPPER}\r\n"), 0);
    let data = fs::read(&archive).unwrap();
    f.assert_encrypted(&data);
    assert!(data != encrypted);
    f.input(&backup, SENTINEL_UPPER, 4);
    assert!(fs::read(&archive).unwrap() == data);

    let restore = [
        "vault",
        "restore",
        archive.to_str().unwrap(),
        "--passphrase-stdin",
    ];
    let replace = [&restore[..], &["--replace"]].concat();
    f.input(&replace, SENTINEL_ARRAY, 4);
    f.input(&restore, SENTINEL_UPPER, 1);
    assert!(fs::read(&f.file).unwrap() == encrypted);
    assert!(f.items() == items);
    let second = Fixture::new(&config);
    second.input(&restore, SENTINEL_UPPER, 0);
    let keys = second.items();
    assert_eq!(keys.len(), 1);
    assert!(keys[0]["value"] != items.last().unwrap()["value"]);
    assert_eq!(second.report(VERIFY, 0)["retained_sources"], 0);
    assert_eq!(second.report(CLEAN, 0)["items"], json!([]));
    second.run(&["credential", "check", "demo"]);
    assert_eq!(read_config(&second.config), config);

    f.set_items(&[]);
    let output = f.input(&[&["--json"], &replace[..]].concat(), SENTINEL_UPPER, 0);
    let report: Value = serde_json::from_str(&output.stdout).unwrap();
    assert!(fs::read(report["previous"].as_str().unwrap()).unwrap() == encrypted);
    assert_eq!(f.report(VERIFY, 0)["items"], 2);
    assert_eq!(read_config(&f.config), config);
    assert!(fs::read(&f.file).unwrap() != encrypted);
}

#[test]
fn vault_lifecycle_pins_slots_and_requires_explicit_sharing() {
    let f = Fixture::new("version=1\n[credentials.token]\ndescription='Shared.'\nprovider='vault'\nusages=['stdin']\n");
    assert!(f
        .input(&["credential", "set", "token"], SENTINEL_PLAIN, 4)
        .stderr
        .contains("vault init"));
    assert_eq!(f.report(&["vault", "init"], 0)["created"], true);
    assert_eq!(f.report(&["vault", "init"], 0)["created"], false);
    assert_eq!(f.items().len(), 1);
    assert_eq!(f.report(VERIFY, 4)["missing"], json!(["token"]));
    f.input(&["credential", "set", "token"], SENTINEL_PLAIN, 0);
    f.run(&["credential", "rename", "token", "pipe"]);
    f.run(&["credential", "check", "pipe"]);
    let args = [
        "credential",
        "add",
        "token",
        "--provider",
        "vault",
        "--description",
        "Second alias.",
        "--usage",
        "fill",
    ];
    f.input(&args, "", 1);
    f.run(&[&args[..], &["--slot", "token"]].concat());
    f.input(&["credential", "rotate", "pipe"], SENTINEL_NESTED, 1);
    f.input(
        &["credential", "rotate", "pipe", "--shared"],
        "two\nlines",
        1,
    );
    f.input(
        &["credential", "rotate", "pipe", "--shared"],
        SENTINEL_NESTED,
        0,
    );
    let delete = ["credential", "remove", "pipe", "--delete-stored", "--yes"];
    f.input(&delete, "", 1);
    f.run(&[
        "credential",
        "migrate",
        "token",
        "--to",
        "keychain",
        "--service",
        "return",
        "--account",
        "copy",
    ]);
    assert!(f
        .items()
        .iter()
        .any(|item| item["service"] == "return"
            && item["value"] == json!(SENTINEL_NESTED.as_bytes())));
    f.run(&delete);
    assert_eq!(f.report(VERIFY, 0)["items"], 0);
    f.run(&["credential", "check", "token"]);
}

#[test]
fn master_key_namespace_is_inaccessible_from_definitions_and_migration() {
    let f = Fixture::new(&CONFIG.replace("fixture.service", MASTER));
    assert!(f
        .input(&["validate"], "", 2)
        .combined()
        .contains("reserved"));
    let f = Fixture::seeded();
    let before = f.items();
    let err = f.input(
        &[
            "credential",
            "migrate",
            "demo",
            "--to",
            "keychain",
            "--service",
            MASTER,
        ],
        "",
        2,
    );
    assert!(err.combined().contains("reserved"));
    assert!(before == f.items());
    assert_eq!(f.reads(), 0);
    assert_eq!(read_config(&f.config), CONFIG);
}

#[test]
fn concurrent_writers_keep_all_independent_slots() {
    let f = Fixture::new("version = 1\n");
    f.run(&["vault", "init"]);
    let names: Vec<_> = (0..8).map(|n| format!("item{n}")).collect();
    for name in &names {
        f.run(&[
            "credential",
            "add",
            name,
            "--description",
            "Concurrent item.",
            "--provider",
            "vault",
            "--usage",
            "stdin",
        ]);
    }
    let start = std::sync::Barrier::new(names.len());
    std::thread::scope(|scope| {
        for name in &names {
            scope.spawn(|| {
                start.wait();
                f.input(&["credential", "set", name], SENTINEL_PLAIN, 0);
            });
        }
    });
    assert_eq!(f.report(VERIFY, 0)["items"], names.len());
    assert_eq!(f.items().len(), 1);
}

fn edit_during_lookup(f: &Fixture, args: &[&str], edit: impl FnOnce()) -> Run {
    use std::time::{Duration, Instant};
    let root = f.directory.path();
    let mut command = f.command();
    command
        .env("AGENTENV_TEST_KEYCHAIN_READ_BARRIER", root)
        .args(args);
    let child = std::thread::spawn(move || command.output().unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !root.join("paused").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    edit();
    fs::write(root.join("resume"), b"").unwrap();
    let result = Run::from_output(child.join().unwrap(), args);
    assert!(root.join("paused").exists());
    result
}

#[test]
fn external_edit_during_authorization_stops_cleanup_before_deletion() {
    let f = Fixture::seeded();
    f.run(MIGRATE);
    let before = f.items();
    let changed = b"concurrent change";
    let result = edit_during_lookup(&f, CLEAN, || fs::write(&f.file, changed).unwrap());
    assert_exit(&result, 4, "stale vault");
    assert!(result.stderr.contains("vault file changed"));
    assert!(f.items() == before);
    assert!(fs::read(&f.file).unwrap() == changed);
}

#[test]
fn interrupted_publication_keeps_the_edit_and_allows_a_verified_retry() {
    let f = Fixture::seeded();
    let changed = format!("{CONFIG}\n# Concurrent edit.\n");
    let result = edit_during_lookup(&f, MIGRATE, || fs::write(&f.config, &changed).unwrap());
    assert_exit(&result, 4, "stale configuration");
    assert!(result.stderr.contains("original sources were retained"));
    assert_eq!(read_config(&f.config), changed);
    assert_eq!(f.report(VERIFY, 0)["unbound"], json!(["demo", "other"]));
    f.run(&["credential", "check", "demo"]);
    let items = f.items();
    f.run(MIGRATE);
    assert!(read_config(&f.config).contains("# Concurrent edit."));
    assert!(f.items() == items);
    assert_eq!(f.report(VERIFY, 0)["unbound"], json!([]));
}

#[test]
fn partial_cleanup_keeps_the_changed_source_and_reports_progress() {
    let f = Fixture::seeded();
    f.run(MIGRATE);
    let mut items = f.items();
    items[1]["value"] = json!(SENTINEL_UPPER.as_bytes());
    f.set_items(&items);
    let result = f.report(CLEAN, 4);
    let message = result["message"].as_str().unwrap();
    assert!(message.contains("other") && message.contains("after 1 completed"));
    let remaining = f.items();
    assert!(!remaining.contains(&items[0]) && remaining.contains(&items[1]));
    assert_eq!(f.report(VERIFY, 0)["retained_sources"], 1);
    f.run(&["credential", "check", "demo"]);
    f.run(&["credential", "check", "other"]);
}

#[cfg(unix)]
#[test]
fn live_storage_rejects_links_and_permissive_files() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let f = Fixture::seeded();
    f.run(MIGRATE);
    let dir = f.file.parent().unwrap();
    let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(dir), 0o700);
    assert_eq!(mode(&f.file), 0o600);
    assert_eq!(mode(&dir.join(".lock")), 0o600);
    fs::set_permissions(&f.file, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(f.report(VERIFY, 4)["reason"], "permissions");
    fs::set_permissions(&f.file, fs::Permissions::from_mode(0o600)).unwrap();
    let external = f.directory.path().join("external");
    fs::hard_link(&f.file, &external).unwrap();
    assert_eq!(f.report(VERIFY, 4)["reason"], "permissions");
    fs::remove_file(&f.file).unwrap();
    symlink(&external, &f.file).unwrap();
    assert_eq!(f.report(VERIFY, 4)["reason"], "permissions");
    let old = fs::read(&external).unwrap();
    f.input(&["credential", "set", "demo"], SENTINEL_NESTED, 4);
    assert!(fs::read(&external).unwrap() == old);
}

#[cfg(any(unix, windows))]
#[test]
fn fill_uses_the_confidential_resolver_and_never_delivers_on_failure() {
    let f = Fixture::seeded();
    f.run(MIGRATE);
    let sink = f.directory.path().join("sink");
    let args = ["--json", "credential", "fill", "demo", "--backend", "test"];
    let fill = || {
        Run::from_output(
            f.command()
                .args(args)
                .env("AGENTENV_FILL_TEST_SINK", &sink)
                .env("AGENTENV_FILL_TEST_BEHAVIOR", "filled")
                .output()
                .unwrap(),
            &args,
        )
    };
    assert_exit(&fill(), 0, "fill uses the migrated slot");
    assert!(fs::read(&sink).unwrap() == SENTINEL_PLAIN.as_bytes());
    fs::remove_file(&sink).unwrap();
    f.set_items(&[]);
    let denied = fill();
    assert_exit(&denied, 4, "missing master key");
    assert!(denied.stderr.contains("keychain item is missing"));
    assert!(!sink.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn authentication_resolver_obeys_limits_and_keeps_the_master_private() {
    use agentenv::config::{CredentialDef, CredentialUsage, Provider};
    use agentenv::credential::resolver::{resolve_detailed, ResolutionStage, ResolveError};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let f = Fixture::seeded();
    f.run(&["vault", "migrate", "admin"]);
    let wrapper = f.directory.path().join("resolver");
    let quoted =
        |p: &std::path::Path| format!("'{}'", p.to_string_lossy().replace('\'', "'\"'\"'"));
    fs::write(&wrapper, format!(
        "#!/bin/sh\nexport XDG_DATA_HOME={}\nexport AGENTENV_TEST_KEYCHAIN={}\nexport AGENTENV_TEST_VAULT_AUTH=allow\nexec {} \"$@\"\n",
        quoted(f.directory.path()), quoted(&f.store), quoted(std::path::Path::new(env!("CARGO_BIN_EXE_agentenv"))),
    )).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let mut def = CredentialDef {
        name: "admin".to_owned(),
        description: "Test.".to_owned(),
        provider: Provider::Vault {
            slot: "admin".into(),
        },
        inject_as: None,
        policy: Default::default(),
        usages: vec![CredentialUsage::Sudo],
    };
    let timeout = Duration::from_secs(5);
    // A challenge can specify a lower limit than our local transport.
    // Refusing that value must not start a reusable authorization.
    let refused = resolve_detailed(
        &wrapper,
        &def,
        ResolutionStage::Sudo,
        SENTINEL_ARRAY.len() - 1,
        timeout,
    )
    .await
    .unwrap_err();
    assert_eq!(refused, ResolveError::Value);
    assert_eq!(f.report(VERIFY, 0)["authorization_remaining_seconds"], 0);
    for (usage, stage) in [
        (CredentialUsage::Sudo, ResolutionStage::Sudo),
        (CredentialUsage::SshPassword, ResolutionStage::SshPassword),
    ] {
        def.usages = vec![usage];
        let value = resolve_detailed(&wrapper, &def, stage, 255, timeout)
            .await
            .unwrap();
        assert!(value.validate_authentication(SENTINEL_ARRAY.len()).is_ok());
        let too_long = resolve_detailed(&wrapper, &def, stage, SENTINEL_ARRAY.len() - 1, timeout)
            .await
            .unwrap_err();
        assert_eq!(too_long, ResolveError::Value);
        assert_eq!(
            resolve_detailed(&wrapper, &def, ResolutionStage::Fill, 255, timeout)
                .await
                .unwrap_err(),
            ResolveError::NotPermitted
        );
    }
    let master = f
        .items()
        .into_iter()
        .find(|item| item["service"] == MASTER)
        .unwrap();
    def.provider = Provider::Keychain {
        service: MASTER.to_owned(),
        account: master["account"].as_str().unwrap().to_owned(),
    };
    assert_eq!(
        resolve_detailed(&wrapper, &def, ResolutionStage::SshPassword, 255, timeout)
            .await
            .unwrap_err(),
        ResolveError::Provider
    );
}

#[cfg(unix)]
#[test]
fn migrating_a_json_lease_freezes_the_issued_expiration() {
    let config = r#"version=1
[credentials.expiring]
description="One lease."
provider="command"
argv=["/bin/sh", "-c", "printf '%s' \"$FIXTURE_LEASE\""]
output="json"
inject_as="ISSUED"
"#;
    let f = Fixture::new(config);
    let args = ["credential", "migrate", "expiring", "--to", "vault"];
    let expiry = "2097-08-10T00:00:00Z";
    let run = Run::from_output(
        f.command()
            .env(
                "FIXTURE_LEASE",
                json!({"value":SENTINEL_PLAIN,"expires_at":expiry}).to_string(),
            )
            .args(args)
            .output()
            .unwrap(),
        &args,
    );
    assert_exit(&run, 0, "migrate a command lease");
    assert_eq!(
        f.report(&["credential", "check", "expiring"], 0)["expires_at"],
        expiry
    );
    let text = read_config(&f.config);
    assert!(!text.contains(SENTINEL_PLAIN));
    assert!(!text.contains("argv") && !text.contains("output"));
    assert_eq!(f.report(VERIFY, 0)["retained_sources"], 0);
}

#[test]
fn cleanup_excludes_the_original_across_separately_migrated_aliases() {
    let config = CONFIG
        .replace("usages = [\"stdin\"]", "usages = [\"sudo\"]")
        .replace("inject_as = \"DEMO\"", "usages = [\"sudo\"]")
        .replace("token = \"credential://demo\" # Keep this comment.", "");
    let f = Fixture::new(&config);
    f.input(&["credential", "set", "demo"], SENTINEL_PLAIN, 0);
    f.run(&["vault", "migrate", "demo"]);
    f.run(&["vault", "migrate", "alias"]);
    let before = f.items();
    for filter in [
        &["--exclude-auth"][..],
        &["--exclude", "alias"],
        &["--exclude", "demo"],
    ] {
        let args = [&["vault", "cleanup", "--all"][..], filter].concat();
        assert_eq!(f.report(&args, 0)["items"], json!([]));
        assert_eq!(
            f.report(&[&args[..], &["--yes"]].concat(), 0)["items"],
            json!([])
        );
        assert!(f.items() == before);
    }
    let inventory = f.report(VERIFY, 0);
    assert_eq!(inventory["items"], 2);
    assert_eq!(inventory["retained_sources"], 1);
    let preview = f.report(&["vault", "cleanup", "--all"], 0);
    assert_eq!(preview["items"].as_array().unwrap().len(), 1);
    assert_eq!(preview["items"][0]["credentials"], json!(["demo", "alias"]));
    assert_eq!(preview["items"][0]["slots"], json!(["alias", "demo"]));
    f.input(&["credential", "rotate", "alias"], SENTINEL_NESTED, 0);
    f.input(CLEAN, "", 4);
    assert!(f.items() == before);
    f.input(&["credential", "rotate", "alias"], SENTINEL_PLAIN, 0);
    f.reads();
    assert_eq!(f.report(CLEAN, 0)["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        f.reads(),
        3,
        "one ordinary key, one privileged key and one original"
    );
    assert_eq!(f.report(VERIFY, 0)["retained_sources"], 0);
    assert_eq!(f.items().len(), 2);
    f.run(&["credential", "check", "demo"]);
    f.run(&["credential", "check", "alias"]);
}
