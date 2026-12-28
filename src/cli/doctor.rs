//! Diagnostics for the active configuration, with explicit opt-in to provider access.

use agentenv::config::{Config, CredentialDef, Profile, Provider};
use agentenv::credential::{shallow_status, timestamp, ResolutionSession, Status};
use agentenv::error::AppError;
use agentenv::path::single_entry_name;
use agentenv::project::ProjectContext;
use agentenv::runner::InjectionPlan;
use clap::Args;
use serde::Serialize;
use serde_json::{json, Value};

use super::{
    credential, json_line, project::RequirementEntry, trusted_project_pin, validate, Output,
};

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Check only the requirements of the nearest approved project.
    #[arg(long, conflicts_with = "entries")]
    project: bool,
    /// Diagnose this run selection together, including injection conflicts.
    #[arg(long = "with", value_name = "ENTRY")]
    entries: Vec<String>,
    /// Actually access the selected providers. This may request authorization.
    #[arg(long)]
    resolve: bool,
}

#[derive(Default)]
struct Report {
    session: ResolutionSession,
    status: i32,
    checks: Vec<Check>,
}

#[derive(Serialize)]
struct Check {
    kind: &'static str,
    name: String,
    status: &'static str,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<Value>,
}

impl Report {
    fn add(
        &mut self,
        kind: &'static str,
        name: &str,
        status: &'static str,
        detail: impl Into<String>,
        exit: i32,
    ) {
        if self.status == 0 {
            self.status = exit;
        }
        self.checks.push(Check {
            kind,
            name: name.to_owned(),
            status,
            detail: detail.into(),
            reason: None,
        });
    }

    fn credential(
        &mut self,
        def: &CredentialDef,
        resolve: bool,
        env: &impl Fn(&str) -> Option<String>,
    ) {
        let name = &def.name;
        if resolve {
            match self.session.check(def, None, false) {
                Ok(expiry) => self.add(
                    "credential",
                    name,
                    "available",
                    expiry
                        .map(|t| format!("available until {}", timestamp(t)))
                        .unwrap_or_else(|| "provider returned a value".into()),
                    0,
                ),
                Err(error) => {
                    self.add(
                        "credential",
                        name,
                        "failed",
                        error.to_string(),
                        error.exit_code(),
                    );
                    self.checks.last_mut().expect("just added").reason =
                        Some(credential::failure_reason(&error));
                }
            }
            return;
        }
        let status = shallow_status(def, env);
        let (message, exit) = match (&def.provider, status) {
            (Provider::Env { name }, Status::NotSet) => {
                (format!("set {name} in the calling environment"), 4)
            }
            (_, Status::CommandMissing) => (
                "the configured executable is missing. Check its path".into(),
                4,
            ),
            (_, Status::Expired) => ("renew the expired credential".into(), 4),
            (_, Status::Configured) => (
                "configured but not resolved. Use --resolve to check availability".into(),
                0,
            ),
            _ => (status.to_string(), 0),
        };
        self.add("credential", name, status.json_token(), message, exit);
    }

    fn output(self, json: bool) -> Output {
        let stdout = if json {
            json_line(json!({"version":1,"ok":self.status == 0,"checks":self.checks}))
        } else {
            self.checks
                .iter()
                .map(|check| {
                    format!(
                        "[{}] {} {}: {}\n",
                        check.status.replace('_', " "),
                        check.kind,
                        check.name,
                        check.detail
                    )
                })
                .collect()
        };
        Output {
            stdout,
            stderr: String::new(),
            status: self.status,
        }
    }
}

pub(super) fn execute(
    args: DoctorArgs,
    flag: Option<&str>,
    project: &ProjectContext,
    json: bool,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Output, AppError> {
    let mut report = Report::default();
    let config = match validate::validate_config(env) {
        Ok(config) => {
            report.add("configuration", "file", "ok", "valid", 0);
            config
        }
        Err(AppError::Config(violations)) => {
            for error in violations {
                report.add("configuration", &error.path, "failed", error.message, 2);
            }
            return Ok(report.output(json));
        }
        Err(error) => return Err(error),
    };
    let requirements = match project {
        ProjectContext::Trusted { path, meta } => {
            report.add(
                "project",
                &path.display().to_string(),
                "trusted",
                "approved contents",
                0,
            );
            &meta.requires[..]
        }
        ProjectContext::Untrusted { path, .. } => {
            report.add(
                "project",
                &path.display().to_string(),
                "untrusted",
                "review 'agentenv project status' before approving this file",
                5,
            );
            return Ok(report.output(json));
        }
        ProjectContext::None if args.project => {
            report.add(
                "project",
                "file",
                "missing",
                "run 'agentenv project init' and review the file before approval",
                5,
            );
            return Ok(report.output(json));
        }
        ProjectContext::None => &[],
    };
    let (profile, origin) = match config.profile_selection(
        flag,
        env("AGENTENV_PROFILE").as_deref(),
        trusted_project_pin(project),
    ) {
        Ok(selected) => selected,
        Err(error) => {
            report.add(
                "profile",
                "selection",
                "failed",
                error.to_string(),
                error.exit_code(),
            );
            return Ok(report.output(json));
        }
    };
    report.add(
        "profile",
        &profile.name,
        "ok",
        format!("selected by {origin}"),
        0,
    );
    let mut selected = Vec::new();
    if args.entries.is_empty() {
        for requirement in requirements {
            let result = RequirementEntry::check(requirement, profile);
            if result.satisfied {
                report.add(
                    "requirement",
                    &requirement.entry,
                    "ok",
                    "required fields exist",
                    0,
                );
            } else {
                report.add(
                    "requirement",
                    &requirement.entry,
                    "missing",
                    format!(
                        "{} missing. Run 'agentenv project setup'",
                        result.missing.join(", ")
                    ),
                    6,
                );
            }
            if profile.entries.contains_key(&requirement.entry) {
                selected.push(requirement.entry.clone());
            }
        }
        if !args.project {
            selected = profile.entries.keys().cloned().collect();
        }
    } else {
        for entry in &args.entries {
            selected.push(single_entry_name(entry)?);
        }
    }
    inspect_entries(&mut report, &config, profile, &selected, &args, env);
    Ok(report.output(json))
}

fn inspect_entries(
    report: &mut Report,
    config: &Config,
    profile: &Profile,
    selected: &[String],
    args: &DoctorArgs,
    env: &impl Fn(&str) -> Option<String>,
) {
    let mut conflict = false;
    if !args.entries.is_empty() {
        match InjectionPlan::build(config, Some(profile), &args.entries, &[], None) {
            Err(error) => {
                report.add(
                    "injection",
                    "selection",
                    "failed",
                    error.to_string(),
                    error.exit_code(),
                );
                conflict = true;
            }
            Ok(plan) => {
                report.add("injection", "selection", "ok", "no conflicting targets", 0);
                for name in plan.empty_entries {
                    report.add(
                        "entry",
                        &name,
                        "warning",
                        "no environment variables will be injected",
                        0,
                    );
                }
            }
        }
    } else {
        for name in selected {
            let entry = profile.entries[name].as_table().expect("validated entry");
            if matches!(
                entry.get("kind").and_then(toml::Value::as_str),
                Some("sudo-target" | "login")
            ) {
                continue;
            }
            if let Err(error) = InjectionPlan::for_entry(config, name, entry) {
                report.add(
                    "injection",
                    name,
                    "failed",
                    error.to_string(),
                    error.exit_code(),
                );
                conflict = true;
            }
        }
    }
    for def in &config.credentials {
        if config
            .references(def)
            .iter()
            .any(|item| item.profile == profile.name && selected.contains(&item.entry))
        {
            report.credential(def, args.resolve && !conflict, env);
        }
    }
}
