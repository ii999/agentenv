//! CLI workflows use disposable profiles, synthetic providers and a test store.
mod helpers;

use helpers::{
    assert_exit, assert_mentions, read_config, run_ac, staged_config, ProjectFixture, Run,
    SENTINEL_PLAIN,
};
use serde_json::{json, Value};

fn report(run: Run, code: i32) -> Value {
    assert_exit(&run, code, "structured report");
    serde_json::from_str(&run.stdout).expect("one JSON object")
}

const EXAMPLE: &str = include_str!("fixtures/example.toml");

#[test]
fn reverse_lookup_and_preview_share_aliases_and_hide_values() {
    let fixture = ProjectFixture::new(
        &EXAMPLE.replace(
            "credential://company_llm",
            "credential://company_llm?as=CLIENT_KEY",
        ),
        "version = 1\nprofile = 'work'\n",
    );
    fixture.approve();
    let env = [
        ("CLIENT_KEY", SENTINEL_PLAIN),
        ("COMPANY_LLM_TOKEN", SENTINEL_PLAIN),
    ];
    let found = report(
        fixture.run(
            &[
                "find",
                "--provides",
                "CLIENT_KEY",
                "--provides",
                "OPENAI_MODEL",
                "--all-profiles",
                "--json",
            ],
            &env,
        ),
        0,
    );
    let matches = found["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["entry"], "llm");
    assert_eq!(matches[0]["profile"], "work");
    let default_target = report(
        fixture.run(
            &[
                "find",
                "--provides",
                "OPENAI_API_KEY",
                "--all-profiles",
                "--json",
            ],
            &env,
        ),
        0,
    );
    assert_eq!(default_target["matches"].as_array().unwrap().len(), 1);
    assert_eq!(default_target["matches"][0]["profile"], "personal");
    let split = report(
        fixture.run(
            &[
                "find",
                "--all-profiles",
                "--provides",
                "OPENAI_API_KEY",
                "--provides",
                "OPENAI_MODEL",
                "--json",
            ],
            &env,
        ),
        0,
    );
    assert_eq!(
        split["matches"],
        json!([]),
        "the two profiles each supply only one requested target"
    );
    let plan = report(
        fixture.run(
            &[
                "run",
                "--with",
                "llm",
                "--with",
                "kubernetes",
                "--plan",
                "--json",
                "--",
                "does-not-exist",
            ],
            &env,
        ),
        0,
    );
    assert_eq!(plan["selected_by"], "project");
    assert_eq!(plan["empty_entries"], json!(["kubernetes"]));
    assert_eq!(plan["injections"][0]["target"], "CLIENT_KEY");
    assert_eq!(plan["injections"][0]["overrides"], true);
    assert_eq!(plan["injections"][1]["source"], "llm.endpoint");
    assert!(!plan.to_string().contains("example.com"));
    let pure = report(
        fixture.run(
            &[
                "run", "--with", "llm", "--plan", "--pure", "--keep", "MISSING", "--json",
            ],
            &env,
        ),
        0,
    );
    assert_eq!(pure["injections"][0]["overrides"], false);
    assert_eq!(pure["missing_keep"], json!(["MISSING"]));
}

#[test]
fn failed_profile_selection_is_a_machine_readable_plan() {
    let (_dir, path) = staged_config(EXAMPLE);
    let result = report(
        run_ac(
            &path,
            &[],
            &[
                "run",
                "--with",
                "llm",
                "--plan",
                "--profile",
                "removed",
                "--json",
            ],
        ),
        3,
    );
    assert_eq!(result["valid"], false);
    assert_eq!(result["profile"], Value::Null);
    assert!(result["error"].as_str().unwrap().contains("removed"));
}

#[test]
fn project_setup_respects_quoted_keys_and_a_late_explicit_description() {
    let fixture = ProjectFixture::without_project_file(EXAMPLE);
    let init = [
        "project",
        "init",
        "--require",
        r#""team.settings"."model id""#,
        "--reason",
        r#""team.settings"=Project default."#,
    ];
    assert_exit(&fixture.run(&init, &[]), 0, "init a quoted requirement");
    fixture.approve();
    let setup = report(
        fixture.run(
            &[
                "project",
                "setup",
                "--set",
                r#""team.settings"."model id"=fixture"#,
                "--set",
                r#""team.settings".description=Explicit."#,
                "--json",
            ],
            &[],
        ),
        0,
    );
    assert_eq!(setup["requirements"][0]["entry"], "team.settings");
    assert_eq!(setup["satisfied"], true);
    assert_eq!(
        fixture
            .run(&["get", r#""team.settings".description"#], &[])
            .stdout
            .trim(),
        "Explicit."
    );
    assert_exit(
        &fixture.run(&["doctor", "--project"], &[]),
        0,
        "project entry is addressable",
    );
}

#[test]
fn setup_refuses_to_commit_edits_for_a_revoked_project_snapshot() {
    use agentenv::config::write::{
        setup::{self, Choice},
        ValueSpec,
    };
    use agentenv::path::Segments;
    use agentenv::project;
    let fixture = ProjectFixture::new(EXAMPLE, "version = 1\n[requires.extra]\nreason = 'Test.'\n");
    fixture.approve();
    let env = |key: &str| match key {
        "AGENTENV_FILE" => Some(fixture.config.display().to_string()),
        helpers::STATE_BASE_ENV => Some(fixture.state.display().to_string()),
        _ => None,
    };
    let snapshot = project::resolve(&fixture.cwd, &env).unwrap();
    assert!(matches!(snapshot, project::ProjectContext::Trusted { .. }));
    assert_exit(
        &fixture.run(&["project", "revoke"], &[]),
        0,
        "approval revoked",
    );
    let choice = Choice::Field(
        Segments::parse("extra.model").unwrap(),
        ValueSpec::String("fixture".into()),
    );
    let error = setup::apply(&fixture.cwd, &snapshot, None, None, vec![choice], &env).unwrap_err();
    assert_eq!(error.exit_code(), 5);
    assert_eq!(read_config(&fixture.config), EXAMPLE);
}

#[test]
fn setup_respects_trust_and_never_replaces_existing_fields() {
    let project = ProjectFixture::without_project_file(EXAMPLE);
    let init = [
        "project",
        "init",
        "--profile",
        "dev",
        "--require",
        "llm.credential",
        "--require",
        "llm.model",
        "--reason",
        "llm=Build the docs.",
    ];
    assert_exit(&project.run(&init, &[]), 0, "local project created");
    assert_exit(&project.run(&init, &[]), 1, "refuse to replace a project");
    let create = [
        "project",
        "setup",
        "--profile",
        "dev",
        "--create-profile",
        "Development.",
        "--json",
    ];
    assert_exit(&project.run(&create, &[]), 5, "project not approved");
    assert_eq!(read_config(&project.config), EXAMPLE);
    project.approve();
    let pending = report(project.run(&create, &[]), 6);
    assert_eq!(
        pending["requirements"][0]["candidates"],
        json!(["work.llm", "personal.llm"])
    );
    let missing = report(
        project.run(
            &["project", "setup", "--from", "llm=work.llm", "--json"],
            &[],
        ),
        6,
    );
    assert_eq!(missing["credentials"][0]["status"], "not_set");
    let doctor = report(project.run(&["doctor", "--project", "--json"], &[]), 4);
    assert_eq!(doctor["ok"], false);
    assert!(doctor.to_string().contains("COMPANY_LLM_TOKEN"));
    let env = [("COMPANY_LLM_TOKEN", SENTINEL_PLAIN)];
    assert_eq!(
        report(
            project.run(&["doctor", "--project", "--resolve", "--json"], &env),
            0
        )["ok"],
        true
    );
    let before = read_config(&project.config);
    assert_exit(
        &project.run(
            &[
                "project",
                "setup",
                "--set",
                "llm.extra=ok",
                "--set",
                "llm.model=another",
            ],
            &[],
        ),
        1,
        "refuse partial writes",
    );
    assert_eq!(read_config(&project.config), before);
    std::fs::write(project.cwd.join(".agentenv.toml"), "version = 1\n").unwrap();
    assert_exit(
        &project.run(&["project", "setup"], &[]),
        5,
        "approval is tied to content",
    );
}

#[test]
fn setup_can_build_a_missing_entry_with_typed_fields_and_references() {
    let fixture = ProjectFixture::new(
        EXAMPLE,
        r#"version = 1
[requires.build]
reason = "Build the package."
fields = ["auth.token", "retries"]"#,
    );
    fixture.approve();
    let args = [
        "project",
        "setup",
        "--set-json",
        "build.retries=3",
        "--bind",
        "build.auth.token=company_llm?as=BUILD_KEY",
        "--json",
    ];
    let result = report(
        fixture.run(&args, &[("COMPANY_LLM_TOKEN", SENTINEL_PLAIN)]),
        0,
    );
    assert_eq!(result["satisfied"], true);
    assert_eq!(
        report(fixture.run(&["get", "build.retries", "--json"], &[]), 0),
        3
    );
    let refs = report(
        fixture.run(&["credential", "refs", "company_llm", "--json"], &[]),
        0,
    );
    assert_eq!(refs["references"][1]["target"], "BUILD_KEY");
}

#[cfg(unix)]
#[test]
fn previews_and_shallow_diagnostics_never_run_a_command() {
    let (dir, path) = staged_config(&format!(
        r#"{EXAMPLE}
[credentials.worker]
description = "Synthetic provider."
provider = "command"
argv = ["/bin/sh", "-c", "touch called && printf ok"]
inject_as = "OPENAI_MODEL"
[profiles.work.other]
description = "Other entry."
key = "credential://worker"
"#
    ));
    let run = |args: &[&str]| run_ac(&path, &[], args);
    assert_eq!(
        report(run(&["run", "--plan", "--session", "worker", "--json"]), 0)["injections"][0]
            ["status"],
        "configured"
    );
    let conflict = report(
        run(&[
            "run", "--plan", "--with", "llm", "--with", "other", "--json",
        ]),
        4,
    );
    assert_eq!(conflict["valid"], false);
    assert_mentions(
        &run(&["find", "--provides", "OPENAI_MODEL"]),
        "other",
        "lookup",
    );
    assert_exit(&run(&["doctor", "--with", "other"]), 0, "shallow check");
    assert_exit(
        &run(&["doctor", "--resolve", "--with", "llm", "--with", "other"]),
        4,
        "conflicts precede resolution",
    );
    assert!(!dir.path().join("called").exists());
    assert_exit(
        &run(&["doctor", "--resolve", "--with", "other"]),
        0,
        "explicit resolution",
    );
    assert!(dir.path().join("called").exists());
}

#[test]
fn renaming_tracks_actual_references_and_sharing_including_saved_logins() {
    let (_dir, path) = staged_config(&format!(
        r##"{EXAMPLE}
[credentials.other]
description = "Same store."
provider = "keychain"
service = "agentenv"
account = "openai-personal"
usages = ["fill"]
[profiles.work.portal]
description = "Website login."
kind = "login"
password = "credential://openai_personal"
url = "https://test.example/"
fields = {{ password = "#pass" }}
[profiles.work.extra]
description = "credential://openai_personal"
ignored = ["credential://openai_personal"]
nested = {{ key = "credential://openai_personal?as=SECOND" }} # keep
"##
    ));
    let run = |args: &[&str]| run_ac(&path, &[], args);
    let original = read_config(&path);
    assert_exit(
        &run(&["credential", "rename", "openai_personal", "other"]),
        1,
        "name collision",
    );
    assert_eq!(read_config(&path), original);
    assert_exit(
        &run(&["credential", "rename", "openai_personal", "changed"]),
        0,
        "rename across profiles",
    );
    let updated = read_config(&path);
    assert!(updated.contains("credential://changed?as=SECOND"));
    assert!(updated.contains("# keep"));
    assert_eq!(updated.matches("credential://openai_personal").count(), 2);
    let report_value = report(run(&["credential", "refs", "changed", "--json"]), 0);
    assert_eq!(report_value["shared_store"], json!(["other"]));
    let uses = report_value["references"].as_array().unwrap();
    assert_eq!(uses.len(), 3);
    assert!(uses
        .iter()
        .any(|item| item["usage"] == "fill" && item["target"].is_null()));
    assert_eq!(
        report(
            run(&["credential", "list", "--shared", "--unused", "--json"]),
            0
        )["credentials"][0]["name"],
        "other"
    );
}

#[cfg(feature = "test-support")]
#[test]
fn migration_and_rotation_retain_sources_and_reject_existing_destinations() {
    let (dir, path) = staged_config(EXAMPLE);
    let store = dir.path().join("test-store.json");
    let env = [
        ("COMPANY_LLM_TOKEN", SENTINEL_PLAIN),
        ("AGENTENV_TEST_KEYCHAIN", store.to_str().unwrap()),
    ];
    let run = |args: &[&str]| run_ac(&path, &env, args);
    let migrate = ["credential", "migrate", "company_llm", "--to", "keychain"];
    std::fs::write(
        &store,
        json!([{"service":"agentenv","account":"company_llm","value": [42]}]).to_string(),
    )
    .unwrap();
    let original = std::fs::read(&store).unwrap();
    assert_exit(&run(&migrate), 1, "occupied item");
    assert_eq!(read_config(&path), EXAMPLE);
    assert!(std::fs::read(&store).unwrap() == original);
    std::fs::write(&store, "[]").unwrap();
    assert_exit(&run(&migrate), 0, "migrate into a new keychain item");
    assert!(!read_config(&path).contains(SENTINEL_PLAIN));
    assert_eq!(
        report(run(&["credential", "refs", "company_llm", "--json"]), 0)["provider"],
        "keychain"
    );
    let stored: Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    assert!(stored[0]["value"] == json!(SENTINEL_PLAIN.as_bytes()));
    let args = ["credential", "rotate", "company_llm", "--ttl", "2h"];
    let mut command = helpers::command_with_project_discovery(&path);
    command
        .envs(env)
        .env("AGENTENV_NO_PROJECT", "1")
        .args(args)
        .write_stdin("replacement\n");
    assert_exit(
        &Run::from_output(command.output().unwrap(), &args),
        0,
        "renew",
    );
    assert_eq!(
        report(
            run(&[
                "credential",
                "check",
                "company_llm",
                "--min-ttl",
                "30m",
                "--json"
            ]),
            0
        )["status"],
        "available"
    );
    assert_eq!(
        report(
            run(&[
                "credential",
                "check",
                "company_llm",
                "--min-ttl",
                "3h",
                "--json"
            ]),
            4
        )["reason"],
        "too-short"
    );
    assert_eq!(
        report(run(&["credential", "list", "--expiring", "--json"]), 0)["credentials"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let stored: Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    assert!(stored[0]["value"] == json!(b"replacement"));
}

#[cfg(unix)]
#[test]
fn stdin_closes_after_exact_bytes_and_preserves_the_target_status() {
    let (_dir, path) = staged_config(
        r#"version = 1
[credentials.pipe]
description = "Pipe only."
provider = "env"
name = "INPUT"
usages = ["stdin"]
"#,
    );
    for (extra, expected) in [(&[][..], 5), (&["--stdin-newline"][..], 6)] {
        let mut args = vec!["run", "--pure", "--stdin-from", "pipe"];
        args.extend_from_slice(extra);
        let script = format!(r#"test -z "$INPUT" && test "$(wc -c)" -eq {expected} && exit 24"#);
        args.extend_from_slice(&["--", "/bin/sh", "-c", &script]);
        assert_exit(
            &run_ac(&path, &[("INPUT", "a b\n ")], &args),
            24,
            "bytes and exit code",
        );
    }
    assert_exit(
        &run_ac(&path, &[], &["run", "--session", "pipe", "--plan"]),
        4,
        "stdin only",
    );
}

#[cfg(unix)]
#[test]
fn leases_refresh_at_issue_and_never_extend_a_local_cutoff() {
    let (dir, path) = staged_config(
        r#"version = 1
[credentials.cloud]
description = "Short lived."
provider = "command"
argv = ["/bin/sh", "-c", "echo issued >> calls && cat lease"]
output = "json"
inject_as = "CLOUD"
"#,
    );
    let issue = |date: &str| {
        std::fs::write(
            dir.path().join("lease"),
            json!({"value": SENTINEL_PLAIN,"expires_at":date}).to_string(),
        )
        .unwrap();
    };
    let check = ["credential", "check", "cloud", "--json", "--min-ttl", "30m"];
    issue("2000-01-01T00:00:00Z");
    assert_eq!(report(run_ac(&path, &[], &check), 4)["reason"], "expired");
    issue("2099-01-01T00:00:00Z");
    assert_eq!(report(run_ac(&path, &[], &check), 0)["status"], "available");
    assert_exit(
        &run_ac(
            &path,
            &[],
            &["credential", "update", "cloud", "--ttl", "5m"],
        ),
        0,
        "new cutoff",
    );
    assert_eq!(report(run_ac(&path, &[], &check), 4)["reason"], "too-short");
    assert_exit(
        &run_ac(
            &path,
            &[],
            &[
                "run",
                "--session",
                "cloud",
                "--min-ttl",
                "1h",
                "--",
                "/usr/bin/true",
            ],
        ),
        4,
        "too little time at launch",
    );
    std::fs::write(
        &path,
        read_config(&path)
            .lines()
            .filter(|line| !line.starts_with("expires_at = "))
            .collect::<Vec<_>>()
            .join("\n")
            + "\nexpires_at = 2000-01-01T00:00:00Z\n",
    )
    .unwrap();
    assert_exit(
        &run_ac(
            &path,
            &[],
            &["run", "--session", "cloud", "--", "/usr/bin/true"],
        ),
        4,
        "expired definition",
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("calls"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn a_fill_only_definition_cannot_be_exported_or_redirected() {
    let (_dir, path) = staged_config(&format!(
        r#"{EXAMPLE}
[credentials.browser]
description = "Only fill the authorized origin."
provider = "env"
name = "MISSING"
usages = ["fill"]
fill = {{ origins = ["https://portal.example"] }}
[profiles.work.test]
description = "No environment export."
token = "credential://browser?as=ALIAS"
"#
    ));
    for args in [
        &["run", "--with", "test", "--plan"][..],
        &["run", "--stdin-from", "browser", "--plan"][..],
    ] {
        assert_exit(&run_ac(&path, &[], args), 4, "consumer restriction");
    }
    for backend in ["cdp", "playwright"] {
        let mut args = vec![
            "credential",
            "fill",
            "browser",
            "--backend",
            backend,
            "--page-url",
            "https://portal.example.evil.test/login",
            "--endpoint",
            "http://127.0.0.1:1",
            "--selector",
            "#pass",
        ];
        if backend == "playwright" {
            args.extend_from_slice(&["--browser", "firefox"]);
        }
        let run = run_ac(&path, &[], &args);
        assert_exit(&run, 8, "blocked before connection");
        assert_mentions(&run, "permission", "denied destination");
    }
}

#[test]
fn first_setup_publishes_a_valid_user_file_only_after_all_choices_validate() {
    let project = ProjectFixture::new(
        "version = 1\n",
        r#"version = 1
profile = "dev"
[requires.app]
reason = "Build the app."
fields = ["name", "features"]
"#,
    );
    project.approve();
    let new_config = project.state.join("initial").join("config.toml");
    let env = [("AGENTENV_FILE", new_config.to_str().unwrap())];
    let setup = |args: &[&str]| project.run(args, &env);
    assert_eq!(
        report(setup(&["project", "setup", "--json"]), 6)["status"],
        "needs-config"
    );
    let base = [
        "project",
        "setup",
        "--profile",
        "dev",
        "--create-profile",
        "Development.",
        "--set",
        "app.name=Build",
    ];
    let mut invalid = base.to_vec();
    invalid.extend(["--bind", "app.api_key=undefined"]);
    assert_exit(
        &setup(&invalid),
        2,
        "the reference must be valid even on the first write",
    );
    assert!(!new_config.exists());
    let mut valid = base.to_vec();
    valid.extend(["--set-json", r#"app.features=["trace"]"#, "--json"]);
    assert_eq!(report(setup(&valid), 0)["satisfied"], true);
    assert_exit(&setup(&["validate"]), 0, "valid first config");
    assert_exit(&setup(&["doctor", "--project"]), 0, "post-setup project");
}

#[cfg(all(feature = "test-support", unix))]
#[test]
fn confidential_provider_observes_the_lease_and_preserves_consumer_limits() {
    let (dir, path) = staged_config(
        r#"version = 1
[credentials.portal]
description = "Test lease."
provider = "command"
argv = ["/bin/cat", "response"]
output = "json"
usages = ["fill"]
"#,
    );
    let response = dir.path().join("response");
    let output = dir.path().join("received");
    let run = || {
        run_ac(
            &path,
            &[
                ("AGENTENV_FILL_TEST_BEHAVIOR", "filled"),
                ("AGENTENV_FILL_TEST_SINK", output.to_str().unwrap()),
            ],
            &[
                "credential",
                "fill",
                "portal",
                "--backend",
                "test",
                "--json",
            ],
        )
    };
    let provide = |value: &str, expiry: &str| {
        std::fs::write(
            &response,
            json!({"value":value,"expires_at":expiry}).to_string(),
        )
        .unwrap()
    };
    provide(SENTINEL_PLAIN, "2000-01-01T00:00:00Z");
    assert_exit(&run(), 4, "expired before delivery");
    assert!(!output.exists());
    provide("one\ntwo", "2099-01-01T00:00:00Z");
    assert_exit(&run(), 8, "multiline fill unsupported");
    let checked = report(
        run_ac(&path, &[], &["credential", "check", "portal", "--json"]),
        4,
    );
    assert_eq!(checked["status"], "unavailable");
    assert!(!output.exists());
    provide(SENTINEL_PLAIN, "2099-01-01T00:00:00Z");
    assert_eq!(report(run(), 0)["effect"], "field-filled");
    assert!(std::fs::read_to_string(&output).unwrap() == SENTINEL_PLAIN);
}

#[cfg(unix)]
#[test]
fn machine_checks_keep_external_diagnostics_out_of_the_report() {
    let (_dir, path) = staged_config(
        r#"version = 1
default_profile = "dev"
[profiles.dev]
description = "Development."
[profiles.dev.app]
description = "App."
key = "credential://test"
[credentials.test]
description = "Noisy CLI."
provider = "command"
argv = ["/bin/sh", "-c", "printf '%s' \"$NOISE\" >&2 && printf current"]
inject_as = "TOKEN"
"#,
    );
    for args in [
        &["credential", "check", "test", "--json"][..],
        &["doctor", "--project", "--json"][..],
        &["doctor", "--with", "app", "--resolve", "--json"][..],
    ] {
        let run = run_ac(&path, &[("NOISE", SENTINEL_PLAIN)], args);
        assert!(run.stderr.is_empty());
        report(run, if args.contains(&"--project") { 5 } else { 0 });
    }
}

#[cfg(feature = "test-support")]
#[test]
fn rotation_keeps_the_original_item_and_expiry_on_unusable_input() {
    let (dir, path) = staged_config(
        r#"version = 1
[credentials.admin]
description = "Synthetic administrator."
provider = "keychain"
service = "test"
account = "admin"
usages = ["sudo"]
[credentials.login]
description = "Synthetic login."
provider = "keychain"
service = "test"
account = "login"
usages = ["fill"]
[credentials.alias]
description = "Shared stdin source."
provider = "keychain"
service = "test"
account = "login"
usages = ["stdin"]
"#,
    );
    let store = dir.path().join("store.json");
    let run = |args: &[&str], value: &str| {
        let mut cmd = helpers::command_with_project_discovery(&path);
        cmd.env("AGENTENV_TEST_KEYCHAIN", &store)
            .env("AGENTENV_NO_PROJECT", "1")
            .args(args)
            .write_stdin(value);
        Run::from_output(cmd.output().unwrap(), args)
    };
    for name in ["admin", "login"] {
        assert_exit(
            &run(&["credential", "set", name], "original"),
            0,
            "seed valid value",
        );
    }
    let before = std::fs::read(&store).unwrap();
    let config = read_config(&path);
    let unsupported = run(&["credential", "rotate", "admin", "--json"], "replacement");
    assert_exit(
        &unsupported,
        1,
        "piped rotation cannot return a dialog receipt",
    );
    assert_mentions(
        &unsupported,
        "--input dialog",
        "keep the requested operation",
    );
    helpers::assert_omits(
        &unsupported,
        "credential set",
        "never redirect a rotation to an unchecked save",
    );
    for (name, value) in [
        ("admin", "a\nb"),
        ("admin", "密".repeat(86).as_str()),
        ("login", "a\tb"),
        ("alias", "a\nb"),
    ] {
        let result = run(
            &["credential", "rotate", name, "--shared", "--ttl", "1h"],
            value,
        );
        assert_exit(&result, 1, "invalid replacement");
        assert!(
            std::fs::read(&store).unwrap() == before,
            "the original item is intact"
        );
        assert_eq!(read_config(&path), config);
    }
    assert_exit(
        &run(&["credential", "rotate", "admin"], "valid\n"),
        0,
        "one trailing newline is stripped",
    );
    assert_exit(
        &run(&["credential", "check", "admin"], ""),
        0,
        "the new value is usable",
    );
}

#[cfg(feature = "test-support")]
#[test]
fn shared_rotation_requires_acknowledgment_and_failed_input_does_not_renew() {
    let (dir, path) = staged_config(
        r#"version = 1
[credentials.a]
description = "A."
provider = "keychain"
service = "shared"
account = "a"
usages = ["fill"]
expires_at = 2000-01-01T00:00:00Z
[credentials.b]
description = "B."
provider = "keychain"
service = "shared"
account = "a"
usages = ["stdin"]
"#,
    );
    let store = dir.path().join("store.json");
    let run = |args: &[&str], input: &str| {
        let mut command = helpers::command_with_project_discovery(&path);
        command
            .env("AGENTENV_TEST_KEYCHAIN", &store)
            .env("AGENTENV_NO_PROJECT", "1")
            .args(args)
            .write_stdin(input);
        Run::from_output(command.output().unwrap(), args)
    };
    let before = read_config(&path);
    let mut args = vec!["credential", "rotate", "a", "--ttl", "2h"];
    let rejected = run(&args, "synthetic");
    assert_exit(&rejected, 1, "shared item");
    assert_mentions(&rejected, "--shared", "named remedy");
    args.push("--shared");
    assert_exit(&run(&args, ""), 1, "bad input");
    assert_eq!(before, read_config(&path));
    assert!(!store.exists());
    assert_exit(&run(&args, "synthetic"), 0, "acknowledged rotation");
    assert_eq!(
        report(
            run(
                &["credential", "check", "a", "--min-ttl", "1h", "--json"],
                ""
            ),
            0
        )["status"],
        "available"
    );
    assert_eq!(
        report(
            run(
                &["credential", "check", "b", "--min-ttl", "1h", "--json"],
                ""
            ),
            4
        )["reason"],
        "unknown"
    );
}

#[test]
fn malformed_policies_and_mixed_authentication_are_refused_on_write() {
    let (_dir, path) = staged_config("version = 1\n");
    let mut args = vec![
        "credential",
        "add",
        "portal",
        "--provider",
        "keychain",
        "--service",
        "test",
        "--account",
        "test",
        "--description",
        "Portal.",
        "--usage",
        "fill",
    ];
    let run = |extra: &[&str]| run_ac(&path, &[], &[args.as_slice(), extra].concat());
    assert_exit(&run(&["--usage", "sudo"]), 1, "incompatible consumer");
    assert_exit(
        &run(&["--allow-origin", "https://portal.example/login"]),
        2,
        "paths cannot be origins",
    );
    assert_exit(
        &run(&["--allow-executable", "relative.exe"]),
        2,
        "require a full path",
    );
    assert_eq!(read_config(&path), "version = 1\n");
    args.extend([
        "--allow-origin",
        "https://PORTAL.example:443",
        "--allow-bundle-id",
        "com.example.Portal",
    ]);
    assert_exit(&run_ac(&path, &[], &args), 0, "two allowed destinations");
    let item = &report(run_ac(&path, &[], &["credential", "list", "--json"]), 0)["credentials"][0];
    assert_eq!(item["fill"]["origins"], json!(["https://portal.example"]));
    assert_eq!(item["fill"]["bundle_ids"], json!(["com.example.Portal"]));
    assert_eq!(item["inject_as"], Value::Null);
}
