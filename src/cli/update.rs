//! The `update` command: report or install a newer release over the
//! running executable bundle and its installed agent-skill copies.

use std::io;

use clap::Args;
use serde_json::{json, Value};

use agentenv::config::{Config, SudoTransport};
use agentenv::error::AppError;
use agentenv::update::{self, Options, Outcome, Report, Status};

use super::{json_line, Output};

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Report the installed and latest versions without changing anything.
    #[arg(long)]
    pub check: bool,
    /// Install this release tag instead of the latest release; may downgrade.
    #[arg(long, value_name = "TAG")]
    pub version: Option<String>,
    /// Reinstall even when the installed version already matches.
    #[arg(long)]
    pub force: bool,
    /// Update the executable bundle; leave installed agent skills unchanged.
    #[arg(long)]
    pub no_skill: bool,
}

pub(super) fn execute(
    args: UpdateArgs,
    json: bool,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Output, AppError> {
    let options = Options {
        tag: args.version,
        force: args.force,
        skip_skill: args.no_skill,
    };
    // Progress goes straight to stderr so a long download is visible while
    // it happens; stdout carries the final report.
    let mut progress: Box<dyn io::Write> = if json {
        Box::new(io::sink())
    } else {
        Box::new(io::stderr())
    };

    if args.check {
        let status = update::check(&options, env, &mut progress)?;
        let stdout = if json {
            json_line(status_json(&status))
        } else {
            status_text(&status)
        };
        return Ok(Output::success(stdout, String::new()));
    }

    match update::apply(&options, env, &mut progress)? {
        Outcome::UpToDate(status) => {
            let stdout = if json {
                json_line(status_json(&status))
            } else {
                format!(
                    "agentenv {} is already the latest release.\n",
                    status.current
                )
            };
            Ok(Output::success(stdout, String::new()))
        }
        Outcome::Updated(report) => {
            // Compatible helper changes are suggested when a target connects;
            // only an incompatible release lists every SSH target here.
            let reason = redeployment_reason(&report);
            let redeployments = if reason.is_some() {
                helper_redeployments(env)
            } else {
                Vec::new()
            };
            let stdout = if json {
                json_line(report_json(&report, &redeployments))
            } else {
                report_text(&report, reason.as_deref(), &redeployments)
            };
            let status = if report.skill_failures.is_empty() {
                0
            } else {
                7
            };
            Ok(Output {
                stdout,
                stderr: String::new(),
                status,
            })
        }
    }
}

fn status_text(status: &Status) -> String {
    let mut text = format!(
        "installed: agentenv {}\nlatest:    agentenv {} ({})\n",
        status.current, status.available, status.target
    );
    if status.is_newer() {
        text.push_str("Run 'agentenv update' to install it.\n");
    } else if status.is_current() {
        text.push_str("The installed version is up to date.\n");
    } else {
        text.push_str(&format!(
            "The installed version is newer than the latest release; pass --version {} to move to it.\n",
            status.tag
        ));
    }
    text
}

fn status_json(status: &Status) -> Value {
    json!({
        "current": status.current.to_string(),
        "available": status.available.to_string(),
        "tag": status.tag,
        "target": status.target,
        "update_available": status.is_newer(),
        "binary": status.binary,
        "skills": status.skills,
    })
}

/// The last release whose client accepts only a remote sudo helper built by
/// that same release; later clients accept any helper of their protocol.
const LAST_EXACT_HELPER_RELEASE: semver::Version = semver::Version::new(0, 6, 0);

/// Why helpers deployed for the previous build stop working with the
/// installed release, or `None` when they keep working: the release speaks
/// another helper protocol, or the update moves down to a release whose client
/// requires a helper from itself.
fn redeployment_reason(report: &Report) -> Option<String> {
    if report.sudo_helper_protocol != agentenv::sudo::PROTOCOL_VERSION {
        Some(format!(
            "This release changes the remote sudo helper protocol from {} to {}, so helpers deployed earlier no longer work with it",
            agentenv::sudo::PROTOCOL_VERSION,
            report.sudo_helper_protocol
        ))
    } else if report.to < report.from && report.to <= LAST_EXACT_HELPER_RELEASE {
        Some(format!(
            "agentenv {} accepts only remote sudo helpers built by the same release",
            report.to
        ))
    } else {
        None
    }
}

/// One SSH sudo target whose remote helper the installed release cannot use
/// and that must be redeployed for it.
struct HelperRedeployment {
    profile: String,
    entry: String,
}

impl HelperRedeployment {
    fn command(&self) -> String {
        format!(
            "agentenv --profile={} sudo --with={} --deploy-helper",
            super::shell_word(&self.profile),
            super::entry_word(&self.entry)
        )
    }
}

/// The SSH sudo targets of the configuration this executable would load.
/// The update never touches a remote host; this only names the explicit
/// commands that bring the remote helpers to the new protocol. A missing or
/// invalid configuration is `agentenv validate`'s business and yields none.
fn helper_redeployments(env: &impl Fn(&str) -> Option<String>) -> Vec<HelperRedeployment> {
    let Ok(config) = Config::load(None, env) else {
        return Vec::new();
    };
    let mut targets = Vec::new();
    for profile in &config.profiles {
        for entry in profile.entries.keys() {
            if let Some(target) = config.sudo_target(profile, entry) {
                if matches!(target.transport, SudoTransport::Ssh(_)) {
                    targets.push(HelperRedeployment {
                        profile: profile.name.clone(),
                        entry: entry.clone(),
                    });
                }
            }
        }
    }
    targets
}

fn report_text(
    report: &Report,
    reason: Option<&str>,
    redeployments: &[HelperRedeployment],
) -> String {
    let mut text = format!(
        "Updated agentenv {} -> {} at {}\n",
        report.from,
        report.to,
        report.binary.display()
    );
    for skill in &report.skills {
        text.push_str(&format!(
            "Refreshed the agent skill at {}\n",
            skill.display()
        ));
    }
    for failure in &report.skill_failures {
        text.push_str(&format!(
            "The agent skill at {} was not refreshed: {}. Rerun 'agentenv update --force' after fixing it.\n",
            failure.path.display(),
            failure.error
        ));
    }
    if let (Some(reason), false) = (reason, redeployments.is_empty()) {
        text.push_str(&format!("{reason}; run, per SSH target:\n"));
        for redeployment in redeployments {
            text.push_str(&format!("  {}\n", redeployment.command()));
        }
    }
    text
}

fn report_json(report: &Report, redeployments: &[HelperRedeployment]) -> Value {
    json!({
        "from": report.from.to_string(),
        "to": report.to.to_string(),
        "tag": report.tag,
        "binary": report.binary,
        "skills": report.skills,
        "skill_failures": report
            .skill_failures
            .iter()
            .map(|failure| json!({ "path": failure.path, "error": failure.error }))
            .collect::<Vec<_>>(),
        "sudo_helper_protocol": report.sudo_helper_protocol,
        "helper_redeployments": redeployments
            .iter()
            .map(|redeployment| json!({
                "profile": redeployment.profile,
                "entry": redeployment.entry,
                "command": redeployment.command(),
            }))
            .collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(from: &str, to: &str, sudo_helper_protocol: u16) -> Report {
        Report {
            from: semver::Version::parse(from).unwrap(),
            to: semver::Version::parse(to).unwrap(),
            tag: format!("v{to}"),
            binary: std::path::PathBuf::from("/bin/agentenv"),
            skills: Vec::new(),
            skill_failures: Vec::new(),
            sudo_helper_protocol,
        }
    }

    #[test]
    fn redeployment_is_needed_only_for_another_protocol_or_an_exact_helper_release() {
        let current = agentenv::sudo::PROTOCOL_VERSION;
        assert_eq!(
            redeployment_reason(&report("0.7.0", "99.0.0", current)),
            None
        );
        assert_eq!(
            redeployment_reason(&report("0.7.0", "0.6.1", current)),
            None
        );
        // Reinstalling the running version is never a downgrade.
        assert_eq!(
            redeployment_reason(&report("0.6.0", "0.6.0", current)),
            None
        );
        assert!(redeployment_reason(&report("0.7.0", "99.0.0", current + 1))
            .unwrap()
            .contains(&format!("from {current} to {}", current + 1)));
        assert!(redeployment_reason(&report("0.7.0", "0.6.0", current))
            .unwrap()
            .contains("agentenv 0.6.0 accepts only"));
        assert!(redeployment_reason(&report("0.7.0", "0.5.0", current)).is_some());
    }
}
