//! Read-only reports and the single path from a run request to execution.
use agentenv::config::{is_valid_env_name, Config, Profile};
use agentenv::credential::{shallow_status, Status};
use agentenv::error::AppError;
use agentenv::project::ProjectContext;
use agentenv::runner::{EnvironmentMode, InjectionPlan};
use serde_json::json;

use super::{json_line, trusted_project_pin, Output, RunArgs};

pub(super) fn run(
    config: &Config,
    args: RunArgs,
    flag: Option<&str>,
    project: &ProjectContext,
    json: bool,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Output, AppError> {
    if json && !args.plan {
        return Err(AppError::Usage(
            "run does not support --json during execution. Use --plan --json to preview it".into(),
        ));
    }
    let selected = if args.entries.is_empty() && flag.is_none() {
        None
    } else {
        match config.profile_selection(
            flag,
            env("AGENTENV_PROFILE").as_deref(),
            trusted_project_pin(project),
        ) {
            Ok(selection) => Some(selection),
            Err(error) if json => return Ok(invalid_plan(error, None)),
            Err(error) => return Err(error),
        }
    };
    let mode = if args.pure {
        EnvironmentMode::pure(args.keep, !args.plan)?
    } else {
        EnvironmentMode::inherit()
    };
    let built = InjectionPlan::build(
        config,
        selected.map(|s| s.0),
        &args.entries,
        &args.session,
        args.stdin_from.as_deref(),
    );
    if !args.plan {
        return built?
            .resolve_and_launch(args.command, mode, args.stdin_newline, args.min_ttl)
            .map(|never| match never {});
    }
    let profile = selected.map(|(p, _)| &p.name);
    let selected_by = selected.map(|(_, source)| source);
    let plan = match built {
        Err(error) if json => return Ok(invalid_plan(error, selected)),
        other => other?,
    };
    let mut warnings: Vec<_> = plan
        .empty_entries
        .iter()
        .map(|entry| format!("'{entry}' contributes no variables"))
        .collect();
    warnings.extend(
        mode.missing
            .iter()
            .map(|name| format!("--keep {name} is not set in the parent")),
    );
    for def in plan.definitions() {
        let status = shallow_status(def, env);
        if args.min_ttl.is_some() && status != Status::Expired {
            let reason = if def.policy.lease && def.policy.expires_at.is_none() {
                Some("remaining lifetime can only be verified when issued".to_owned())
            } else {
                agentenv::credential::check_lifetime(def.policy.expires_at, args.min_ttl)
                    .err()
                    .map(|error| error.to_string())
            };
            if let Some(reason) = reason {
                let warning = format!("credential '{}': {reason}", def.name);
                if !warnings.contains(&warning) {
                    warnings.push(warning);
                }
            }
        }
        if matches!(
            status,
            Status::Expired | Status::NotSet | Status::CommandMissing
        ) {
            let warning = format!("credential '{}' is {status}", def.name);
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    }
    let mappings = mappings(&plan, Some(&mode), env);
    let stdin = plan.stdin.map(|def| json!({
        "credential":def.name, "provider":def.provider.kind(), "status":shallow_status(def, env).json_token(), "newline":args.stdin_newline,
    }));
    let stdout = if json {
        json_line(json!({
            "version":1, "valid":true, "profile":profile, "selected_by":selected_by, "pure":args.pure,
            "minimum_ttl_seconds":args.min_ttl.map(|minimum| minimum.whole_seconds()),
            "injections":mappings, "stdin":stdin, "missing_keep":mode.missing, "empty_entries":plan.empty_entries, "warnings":warnings,
        }))
    } else {
        let mut output = String::new();
        if let Some((profile, selected_by)) = selected {
            output.push_str(&format!("Profile: {} ({selected_by})\n", profile.name));
        }
        output.push_str(if args.pure {
            "Environment: pure\n"
        } else {
            "Environment: inherited\n"
        });
        output.push_str(&mapping_text(&mappings));
        if let Some(def) = plan.stdin {
            output.push_str(&format!(
                "  stdin ← credential://{}{}\n",
                def.name,
                if args.stdin_newline { " + LF" } else { "" }
            ));
        }
        for warning in warnings {
            output.push_str(&format!("Warning: {warning}\n"));
        }
        output
    };
    Ok(Output::success(stdout, String::new()))
}

fn invalid_plan(error: AppError, selection: Option<(&Profile, &str)>) -> Output {
    Output {
        status: error.exit_code(),
        stderr: String::new(),
        stdout: json_line(json!({
            "version":1, "valid":false, "error":error.to_string(),
            "profile":selection.map(|(profile, _)| &profile.name),
            "selected_by":selection.map(|(_, source)| source),
        })),
    }
}

#[derive(serde::Serialize)]
struct Mapping<'a> {
    target: &'a str,
    kind: &'static str,
    source: std::borrow::Cow<'a, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    credential: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    overrides: Option<bool>,
}

fn mappings<'a>(
    plan: &'a InjectionPlan<'_>,
    mode: Option<&EnvironmentMode>,
    env: &impl Fn(&str) -> Option<String>,
) -> Vec<Mapping<'a>> {
    plan.mappings()
        .map(|mapping| {
            let definition = mapping.credential;
            Mapping {
                target: mapping.target,
                kind: if definition.is_some() {
                    "credential"
                } else {
                    "field"
                },
                source: match definition {
                    Some(def) => format!("credential://{}", def.name).into(),
                    None => mapping.source.into(),
                },
                credential: definition.map(|def| def.name.as_str()),
                provider: definition.map(|def| def.provider.kind()),
                status: definition.map(|def| shallow_status(def, env).json_token()),
                overrides: mode.map(|mode| mode.carries(mapping.target)),
            }
        })
        .collect()
}

fn mapping_text(mappings: &[Mapping<'_>]) -> String {
    let mut text = String::new();
    for row in mappings {
        text.push_str(&format!("  {} ← {}", row.target, row.source));
        if let (Some(provider), Some(status)) = (row.provider, row.status) {
            text.push_str(&format!(" ({provider}: {status})"));
        }
        if row.overrides == Some(true) {
            text.push_str(" (overrides inherited value)");
        }
        text.push('\n');
    }
    text
}

pub(super) fn find(
    config: &Config,
    profiles: Vec<&Profile>,
    requested: &[String],
    json: bool,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Output, AppError> {
    if requested.iter().any(|name| !is_valid_env_name(name)) {
        return Err(AppError::Usage(
            "--provides requires an environment variable name".into(),
        ));
    }
    let mut matches = Vec::new();
    let mut text = String::new();
    for profile in profiles {
        for (name, value) in &profile.entries {
            // Only entries usable by run on their own can provide a target.
            let Ok(plan) =
                InjectionPlan::for_entry(config, name, value.as_table().expect("validated entry"))
            else {
                continue;
            };
            if !plan.provides(requested) {
                continue;
            }
            let rows = mappings(&plan, None, env);
            if json {
                matches.push(json!({"profile":profile.name,"entry":name,"injections":rows}));
            } else {
                text.push_str(&format!(
                    "{}: {}\n{}",
                    profile.name,
                    name,
                    mapping_text(&rows)
                ));
            }
        }
    }
    let stdout = if json {
        json_line(json!({"version":1,"matches":matches}))
    } else if text.is_empty() {
        "No entry provides all requested variables.\n".into()
    } else {
        text
    };
    Ok(Output::success(stdout, String::new()))
}
