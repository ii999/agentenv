//! Project files carry only names and requirements. The matching values and
//! any credential bindings stay in the private user configuration.
use std::path::Path;

use agentenv::config::write::setup::{self, Choice};
use agentenv::config::write::ValueSpec;
use agentenv::config::{resolve_in_entry, Config};
use agentenv::credential::{shallow_status, Status};
use agentenv::error::AppError;
use agentenv::path::{render_segments, single_entry_name, Segments};
use agentenv::project::{self, model, ProjectContext};
use clap::Args;
use serde_json::json;
use toml::{Table, Value};

use super::{json_line, Output, RequirementEntry};

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Required entry or entry.field. Repeat for multiple requirements.
    #[arg(long = "require", value_name = "PATH")]
    requirements: Vec<String>,
    /// Describe why this entry is required.
    #[arg(long = "reason", value_name = "ENTRY=TEXT")]
    reasons: Vec<String>,
}

#[derive(Debug, Args)]
pub struct SetupArgs {
    /// Add a missing ordinary field in the user configuration.
    #[arg(long = "set", value_name = "PATH=TEXT")]
    fields: Vec<String>,
    /// Add a missing typed field using a JSON value.
    #[arg(long = "set-json", value_name = "PATH=JSON")]
    typed: Vec<String>,
    /// Bind a missing field to an existing credential by name.
    #[arg(long = "bind", value_name = "PATH=NAME")]
    bindings: Vec<String>,
    /// Copy a local entry into a missing project entry.
    #[arg(long = "from", value_name = "ENTRY=PROFILE.ENTRY")]
    copies: Vec<String>,
    /// Create the explicitly selected profile with this description.
    #[arg(long, value_name = "DESCRIPTION")]
    create_profile: Option<String>,
}

fn assignment(text: &str) -> Result<(&str, &str), AppError> {
    text.split_once('=')
        .filter(|(path, _)| !path.is_empty())
        .ok_or_else(|| AppError::Usage("specify a name and value separated by '='".into()))
}

pub(super) fn init(
    cwd: &Path,
    args: &InitArgs,
    flag: Option<&str>,
    json: bool,
) -> Result<Output, AppError> {
    let path = cwd.join(".agentenv.toml");
    let mut root = Table::new();
    root.insert("version".into(), 1.into());
    if let Some(profile) = flag {
        root.insert("profile".into(), profile.into());
    }
    let mut requirements = Table::new();
    for name in &args.requirements {
        let segments = Segments::parse(name)?;
        let entry = &segments.as_slice()[0];
        let spec = requirements
            .entry(entry.clone())
            .or_insert_with(|| {
                let mut spec = Table::new();
                spec.insert(
                    "reason".into(),
                    format!("This project requires the '{entry}' configuration.").into(),
                );
                Value::Table(spec)
            })
            .as_table_mut()
            .expect("requirement table");
        if segments.len() > 1 {
            let field = render_segments(segments.as_slice()[1..].iter().map(String::as_str));
            let fields = spec
                .entry("fields")
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .expect("field list");
            if !fields.iter().any(|item| item.as_str() == Some(&field)) {
                fields.push(field.into());
            }
        }
    }
    for pair in &args.reasons {
        let (entry, reason) = assignment(pair)?;
        let spec = requirements
            .get_mut(&single_entry_name(entry)?)
            .and_then(Value::as_table_mut)
            .ok_or_else(|| AppError::Usage("each --reason must name a --require entry".into()))?;
        spec.insert("reason".into(), reason.into());
    }
    if !requirements.is_empty() {
        root.insert("requires".into(), Value::Table(requirements));
    }
    let text = toml::to_string_pretty(&root)
        .map_err(|_| AppError::Usage("cannot encode project requirements".into()))?;
    model::parse(text.as_bytes(), &path).map_err(AppError::Config)?;
    agentenv::fs_atomic::create_new(&path, text.as_bytes()).map_err(|error| {
        AppError::Usage(format!(
            "could not create '{}': {}. Project initialization never overwrites files",
            path.display(),
            error.error
        ))
    })?;
    let stdout = if json {
        json_line(json!({"version":1,"path":path,"status":"created","approved":false}))
    } else {
        format!(
            "Created {}. Review its contents and run 'agentenv project allow' before setup.\n",
            path.display()
        )
    };
    Ok(Output::success(stdout, String::new()))
}

fn choices(args: &SetupArgs) -> Result<Vec<Choice>, AppError> {
    let mut instructions = Vec::new();
    for pair in &args.copies {
        let (target, source) = assignment(pair)?;
        instructions.push(Choice::Copy {
            target: single_entry_name(target)?,
            source: Segments::parse(source)?,
        });
    }
    for (pairs, kind) in [
        (&args.fields, ValueSpec::String as fn(String) -> ValueSpec),
        (&args.typed, ValueSpec::Json),
    ] {
        for pair in pairs {
            let (path, value) = assignment(pair)?;
            instructions.push(Choice::Field(
                Segments::parse(path)?,
                kind(value.to_owned()),
            ));
        }
    }
    for pair in &args.bindings {
        let (path, name) = assignment(pair)?;
        instructions.push(Choice::Bind(Segments::parse(path)?, name.to_owned()));
    }
    Ok(instructions)
}

pub(super) fn execute(
    cwd: &Path,
    args: &SetupArgs,
    flag: Option<&str>,
    json: bool,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Output, AppError> {
    let project = project::resolve(cwd, env)?;
    let ProjectContext::Trusted { meta, .. } = &project else {
        let message = if matches!(project, ProjectContext::None) {
            "create a project file with 'agentenv project init' before setup"
        } else {
            "review 'agentenv project status' and approve the current project before setup"
        };
        return Err(AppError::ProjectTrust(message.into()));
    };
    let choices = choices(args)?;
    let applied = !choices.is_empty() || args.create_profile.is_some();
    if applied {
        setup::apply(
            cwd,
            &project,
            flag,
            args.create_profile.as_deref(),
            choices,
            env,
        )?;
        if project::resolve(cwd, env)? != project {
            return Err(AppError::ProjectTrust("local changes were saved but project approval changed. Review 'agentenv project status'".into()));
        }
    }
    let path = agentenv::config::locate::resolve_path(None, env)?;
    if matches!(std::fs::symlink_metadata(&path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        let message = "No user config exists. Use 'agentenv project setup --profile NAME --create-profile DESCRIPTION' to initialize it with the missing fields.";
        let stdout = if json {
            json_line(
                json!({"version":1, "status":"needs-config", "message":message, "applied":false,
                    "profile_pin":meta.pin.as_ref().map(|pin| &pin.name),
                    "requirements":meta.requires.iter().map(|req| json!({"entry":req.entry,"reason":req.reason,"missing":req.fields})).collect::<Vec<_>>()
                }),
            )
        } else {
            format!("{message}\n")
        };
        return Ok(Output {
            status: 6,
            stdout,
            stderr: String::new(),
        });
    }
    let config = Config::load(None, env)?;
    let (profile, source) = match config.profile_selection(
        flag,
        env("AGENTENV_PROFILE").as_deref(),
        meta.pin.as_ref(),
    ) {
        Ok(selected) => selected,
        Err(error) => {
            let message = format!("{error}. Use 'agentenv project setup --profile NAME --create-profile DESCRIPTION' for a new profile");
            let stdout = if json {
                json_line(
                    json!({"version":1,"status":"needs-profile","message":message,"applied":applied}),
                )
            } else {
                format!("{message}\n")
            };
            return Ok(Output {
                status: 6,
                stdout,
                stderr: String::new(),
            });
        }
    };
    let mut text = format!("Profile: {} ({source})\n", profile.name);
    let mut entries = Vec::new();
    let mut ready = true;
    for req in &meta.requires {
        let result = RequirementEntry::check(req, profile);
        let candidates = if !profile.entries.contains_key(&req.entry) {
            matching(&config, req)
        } else {
            Vec::new()
        };
        ready &= result.satisfied;
        text.push_str(&format!("{}: {}\n", req.entry, req.reason));
        let missing = if !profile.entries.contains_key(&req.entry) && !req.fields.is_empty() {
            req.fields.clone()
        } else {
            result.missing
        };
        for field in &missing {
            text.push_str(&format!("  Missing: {field}\n"));
        }
        for candidate in &candidates {
            let target = render_segments(std::iter::once(req.entry.as_str()));
            let argument = crate::cli::shell_word(&format!("{target}={candidate}"));
            text.push_str(&format!("  Available source for --from: {argument}\n"));
        }
        entries.push(json!({"entry":req.entry,"reason":req.reason,"satisfied":result.satisfied,"missing":missing,"candidates":candidates}));
    }
    let mut credentials = Vec::new();
    for def in &config.credentials {
        if !config.references(def).iter().any(|r| {
            r.profile == profile.name && meta.requires.iter().any(|req| req.entry == r.entry)
        }) {
            continue;
        }
        let status = shallow_status(def, env);
        ready &= matches!(status, Status::Available | Status::Configured);
        text.push_str(&format!("Credential '{}': {status}\n", def.name));
        credentials.push(json!({"name":def.name, "status":status.json_token()}));
    }
    let next = if ready {
        "Requirements satisfied. Run 'agentenv doctor --project --resolve' to verify provider access."
    } else {
        "Use 'agentenv project setup' with --from ENTRY=PROFILE.ENTRY, --set ENTRY.FIELD=VALUE or --bind ENTRY.FIELD=NAME. Check missing credentials with 'agentenv doctor --project'."
    };
    text.push_str(next);
    text.push('\n');
    let stdout = if json {
        json_line(
            json!({"version":1,"profile":profile.name,"selected_by":source,"applied":applied,"satisfied":ready,"requirements":entries,"credentials":credentials,"next":next}),
        )
    } else {
        text
    };
    Ok(Output {
        status: if ready { 0 } else { 6 },
        stdout,
        stderr: String::new(),
    })
}

fn matching(config: &Config, req: &model::Requirement) -> Vec<String> {
    let fields: Vec<_> = req
        .fields
        .iter()
        .map(|field| Segments::parse(field).expect("validated field path"))
        .collect();
    let mut candidates = Vec::new();
    for profile in &config.profiles {
        for (entry, value) in &profile.entries {
            if entry != &req.entry && fields.is_empty() {
                continue;
            }
            let table = value.as_table().expect("validated entry");
            if fields
                .iter()
                .all(|field| resolve_in_entry(table, field).is_some())
            {
                candidates.push(render_segments(
                    [profile.name.as_str(), entry.as_str()].into_iter(),
                ));
            }
        }
    }
    candidates
}
