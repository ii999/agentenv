//! `credential fill`: deliver a credential into a browser or desktop
//! destination, and `credential fill --capabilities`.

use std::time::Duration;

use agentenv::config::login::{Destination, Username};
use agentenv::config::{Config, CredentialDef, Profile};
use agentenv::error::AppError;
use agentenv::fill::cdp::CdpBackend;
use agentenv::fill::{self, Backend, BrowserTarget, FillError, Outcome, PageMatch, Reason};
#[cfg(target_os = "macos")]
use agentenv::fill::{DesktopInput, DesktopProcess, DesktopRole, DesktopTarget};
#[cfg(target_os = "macos")]
use agentenv::macos::responsibility::{responsibility, Responsibility};
use clap::{Args, ValueEnum};

use super::credential::credential_for;
use super::Output;

#[derive(Debug, Args)]
pub struct CredentialFillArgs {
    /// Credential to fill into a single field.
    pub name: Option<String>,
    /// Use a saved login in the selected profile, without submitting.
    #[arg(long, conflicts_with = "name", value_name = "ENTRY")]
    pub with: Option<String>,
    #[arg(skip)]
    username: Option<Username>,
    #[arg(skip)]
    windows_login: Option<(String, String)>,
    /// Report compiled backends and runtime availability; resolves nothing.
    #[arg(long)]
    pub capabilities: bool,
    /// Request the operating-system permission the desktop backend needs
    /// (macOS Accessibility for agentenv itself); resolves nothing.
    #[arg(long)]
    pub setup: bool,
    /// Destination backend.
    #[arg(long, value_enum, value_name = "BACKEND")]
    pub backend: Option<FillBackendKind>,
    /// Browser endpoint: the CDP remote-debugging HTTP URL, or the host's
    /// shared Playwright WebSocket URL.
    #[arg(long, value_name = "URL")]
    pub endpoint: Option<String>,
    /// URL of the page to fill.
    #[arg(long, value_name = "URL")]
    pub page_url: Option<String>,
    /// How --page-url is compared with open pages (default: exact).
    #[arg(long, value_enum, value_name = "MODE")]
    pub page_match: Option<PageMatchArg>,
    /// Browser context index; 0 is the default context.
    #[arg(long, value_name = "N")]
    pub context_index: Option<usize>,
    /// Strict chain of iframe selectors from the main frame; repeatable.
    #[arg(long = "frame-selector", value_name = "CSS")]
    pub frame_selectors: Vec<String>,
    /// CSS selector of the single target element.
    #[arg(long, value_name = "CSS")]
    pub selector: Option<String>,
    /// Playwright browser family.
    #[arg(long, value_enum, value_name = "FAMILY")]
    pub browser: Option<BrowserFamilyArg>,
    /// Desktop: the target process id (Windows: the expected foreground
    /// process).
    #[arg(long, value_name = "PID")]
    pub expect_pid: Option<u32>,
    /// Desktop (macOS): bundle identifier of the single running target
    /// application.
    #[arg(long, value_name = "ID", conflicts_with = "expect_pid")]
    pub expect_bundle_id: Option<String>,
    /// Desktop (macOS): exact title of the window to search.
    #[arg(long, value_name = "TITLE")]
    pub window_title: Option<String>,
    /// Desktop (macOS): role of the target text input.
    #[arg(long, value_enum, value_name = "ROLE")]
    pub element_role: Option<ElementRoleArg>,
    /// Desktop (macOS): exact label of the target text input (its title,
    /// description, placeholder, identifier, or label text).
    #[arg(long, value_name = "TEXT")]
    pub element_label: Option<String>,
    /// Desktop (macOS): how the value is delivered (default: value).
    #[arg(long, value_enum, value_name = "METHOD")]
    pub input: Option<InputArg>,
    /// Whole-operation deadline in milliseconds (default 30000).
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=300_000), value_name = "MS")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FillBackendKind {
    /// Chrome DevTools Protocol connection to an existing Chromium browser.
    Cdp,
    /// Playwright protocol connection to a host's shared browser endpoint.
    Playwright,
    /// Focused desktop input.
    Desktop,
    /// Scripted destination for the integration tests (debug builds only).
    #[cfg(all(feature = "test-support", debug_assertions))]
    Test,
}

impl FillBackendKind {
    fn token(self) -> &'static str {
        match self {
            Self::Cdp => "cdp",
            Self::Playwright => "playwright",
            Self::Desktop => "desktop",
            #[cfg(all(feature = "test-support", debug_assertions))]
            Self::Test => "test",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PageMatchArg {
    Exact,
    OriginPath,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ElementRoleArg {
    TextField,
    SecureTextField,
    TextArea,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum InputArg {
    /// Replace the element's accessibility value.
    Value,
    /// Focus the element, select its content, and post key events.
    Keys,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BrowserFamilyArg {
    Chromium,
    Firefox,
    Webkit,
}

pub(super) fn execute(
    config: &Config,
    profile: Option<&Profile>,
    mut args: CredentialFillArgs,
    json: bool,
) -> Result<Output, AppError> {
    startup_cancellation()?;
    if args.capabilities {
        reject_mode_arguments(&args, "--capabilities")?;
        #[cfg(target_os = "macos")]
        if responsibility() == Responsibility::Reexec {
            return run_self_responsible();
        }
        return capabilities(json);
    }
    if args.setup {
        reject_mode_arguments(&args, "--setup")?;
        return setup(json);
    }
    if let Some(profile) = profile {
        apply_login(&mut args, profile)?;
    }
    let Some(name) = args.name.as_deref() else {
        return Err(AppError::Usage(
            "credential fill requires a credential name, --with <LOGIN> or --capabilities"
                .to_owned(),
        ));
    };
    let Some(kind) = args.backend else {
        return Err(AppError::Usage(
            "credential fill requires --backend <cdp|playwright|desktop>".to_owned(),
        ));
    };
    validate_backend_arguments(&args, kind)?;

    let definition = credential_for(config, name)?;
    fill::check_fillable(definition)?;
    #[cfg(target_os = "macos")]
    if kind == FillBackendKind::Desktop {
        startup_cancellation()?;
        match responsibility() {
            Responsibility::Own => {}
            Responsibility::Reexec => return run_self_responsible(),
            Responsibility::Refused => {
                return Err(fill::macos_desktop::responsibility_refused().into())
            }
        }
    }

    let executable = std::env::current_exe().map_err(|_| {
        AppError::Fill(
            "backend-unavailable: could not determine the agentenv executable path".to_owned(),
        )
    })?;
    let timeout = args
        .timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(fill::DEFAULT_TIMEOUT);
    let outcome = run_selected(kind, &args, definition, &executable, timeout)?;
    let effect = match outcome.effect {
        fill::Effect::FieldFilled => "field-filled",
        fill::Effect::FieldsFilled => "fields-filled",
        fill::Effect::InputSent => "input-sent",
    };
    let stdout = if json {
        serde_json::to_string(&outcome).map_err(|_| {
            AppError::Fill("delivery-failed: the outcome could not be encoded".to_owned())
        })? + "\n"
    } else {
        format!(
            "Credential '{name}' delivered through the {} backend ({effect}).\n",
            outcome.backend
        )
    };
    Ok(Output::success(stdout, String::new()))
}

fn apply_login(args: &mut CredentialFillArgs, profile: &Profile) -> Result<(), AppError> {
    let entry = agentenv::path::single_entry_name(args.with.as_deref().expect("selected login"))?;
    let login = profile.logins.get(&entry).ok_or_else(|| {
        AppError::NotFound(format!(
            "'{entry}' is not a saved login in profile '{}'. Check its kind with 'agentenv show'",
            profile.name
        ))
    })?;
    if args.page_url.is_some()
        || args.selector.is_some()
        || !args.frame_selectors.is_empty()
        || args.expect_bundle_id.is_some()
        || args.window_title.is_some()
        || args.element_label.is_some()
        || args.element_role.is_some()
    {
        return Err(AppError::Usage(
            "--with supplies the destination and fields. Remove the conflicting target options"
                .into(),
        ));
    }
    args.name = Some(login.password.clone());
    args.username = login.username.clone();
    match &login.destination {
        Destination::Browser { url, frames } => {
            args.backend.get_or_insert(FillBackendKind::Cdp);
            args.page_url = Some(url.clone());
            args.frame_selectors = frames.clone();
            args.selector = Some(login.password_field.clone());
        }
        Destination::Mac {
            bundle_id,
            window_title,
        } => {
            if !cfg!(target_os = "macos") || args.expect_pid.is_some() {
                return Err(AppError::Usage(
                    "a macOS login selects its application by bundle ID on macOS".into(),
                ));
            }
            args.backend.get_or_insert(FillBackendKind::Desktop);
            args.expect_bundle_id = Some(bundle_id.clone());
            args.window_title = window_title.clone();
            args.element_label = Some(login.password_field.clone());
            args.element_role = Some(ElementRoleArg::SecureTextField);
        }
        Destination::Windows { executable } => {
            if !cfg!(windows) || args.backend.is_some_and(|b| b != FillBackendKind::Desktop) {
                return Err(AppError::Usage(
                    "a Windows login needs the desktop backend on Windows".into(),
                ));
            }
            args.backend = Some(FillBackendKind::Desktop);
            args.windows_login = Some((executable.clone(), login.password_field.clone()));
        }
    }
    Ok(())
}

/// Fails with `cancelled` (exit 8) when the startup latch recorded a signal.
/// Every fill mode consults it before an action with effects or a success
/// report, because only a backend run installs the asynchronous forwarder.
fn startup_cancellation() -> Result<(), AppError> {
    match agentenv::cancel::signal_received() {
        Some(_) => Err(cancelled_before_delivery()),
        None => Ok(()),
    }
}

fn cancelled_before_delivery() -> AppError {
    FillError::new(
        Reason::Cancelled,
        "the operation was cancelled before delivery; nothing was changed",
    )
    .into()
}

/// Constructs the selected backend and runs the operation on it.
fn run_selected(
    kind: FillBackendKind,
    args: &CredentialFillArgs,
    definition: &CredentialDef,
    executable: &std::path::Path,
    timeout: Duration,
) -> Result<Outcome, AppError> {
    match kind {
        FillBackendKind::Cdp => {
            let mut backend = CdpBackend::new(browser_target(args)?);
            run_backend(&mut backend, definition, executable, timeout)
        }
        #[cfg(windows)]
        FillBackendKind::Desktop => {
            let mut backend =
                fill::desktop::DesktopBackend::new(args.expect_pid.expect("validated PID"))
                    .with_login(args.windows_login.clone(), args.username.clone());
            run_backend(&mut backend, definition, executable, timeout)
        }
        #[cfg(target_os = "macos")]
        FillBackendKind::Desktop => {
            let mut backend = fill::macos_desktop::DesktopBackend::new(desktop_target(args))
                .with_username(args.username.clone());
            run_backend(&mut backend, definition, executable, timeout)
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        FillBackendKind::Desktop => Err(FillError::new(
            Reason::BackendUnavailable,
            "the desktop backend is not available in this build",
        )
        .into()),
        FillBackendKind::Playwright => {
            let family = match args.browser.expect("validated browser family") {
                BrowserFamilyArg::Chromium => "chromium",
                BrowserFamilyArg::Firefox => "firefox",
                BrowserFamilyArg::Webkit => "webkit",
            };
            let mut backend = fill::playwright::Playwright::new(browser_target(args)?, family);
            run_backend(&mut backend, definition, executable, timeout)
        }
        #[cfg(all(feature = "test-support", debug_assertions))]
        FillBackendKind::Test => {
            let mut backend =
                fill::test_backend::TestBackend::from_environment().ok_or_else(|| {
                    FillError::new(
                        Reason::BackendUnavailable,
                        "the test backend needs AGENTENV_FILL_TEST_BEHAVIOR",
                    )
                })?;
            run_backend(&mut backend, definition, executable, timeout)
        }
    }
}

/// Runs the coordinator on its own runtime with SIGINT, SIGTERM, and SIGHUP
/// forwarded as cancellation so the resolver is reaped and the backend
/// released instead of dying on the default signal action.
fn run_backend<B: Backend>(
    backend: &mut B,
    definition: &CredentialDef,
    executable: &std::path::Path,
    timeout: Duration,
) -> Result<Outcome, AppError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| {
            AppError::Fill("backend-unavailable: could not initialize the fill runtime".to_owned())
        })?;
    let (cancel, mut cancellation) = agentenv::cancel::channel();
    super::signals::install_signal_forwarder(&runtime, cancel, || {
        AppError::Fill("backend-unavailable: could not install cancellation handlers".to_owned())
    })?;
    let cancelled = async move {
        cancellation.requested().await;
    };
    let result = runtime.block_on(fill::run(
        backend, definition, executable, timeout, cancelled,
    ));
    // The backend's release already bounded cleanup by the grace period and
    // reported anything unconfirmed; a blocked worker must not hold the
    // result back.
    runtime.shutdown_background();
    result
}

/// Re-executes this command as its own responsible process so macOS checks
/// agentenv's Accessibility permission instead of the launching host's. The
/// child writes the command's output and its exit status becomes ours.
#[cfg(target_os = "macos")]
fn run_self_responsible() -> Result<Output, AppError> {
    startup_cancellation()?;
    let status = agentenv::macos::responsibility::run_self_responsible().map_err(|_| {
        AppError::Fill(
            "backend-unavailable: could not start agentenv as its own responsible process"
                .to_owned(),
        )
    })?;
    Ok(Output {
        stdout: String::new(),
        stderr: String::new(),
        status,
    })
}

/// The desktop target named by validated arguments.
#[cfg(target_os = "macos")]
fn desktop_target(args: &CredentialFillArgs) -> DesktopTarget {
    DesktopTarget {
        process: match (&args.expect_bundle_id, args.expect_pid) {
            (Some(identifier), _) => DesktopProcess::BundleId(identifier.clone()),
            (None, pid) => DesktopProcess::Pid(pid.expect("validated process selector")),
        },
        window_title: args.window_title.clone(),
        role: args.element_role.map(|role| match role {
            ElementRoleArg::TextField => DesktopRole::TextField,
            ElementRoleArg::SecureTextField => DesktopRole::SecureTextField,
            ElementRoleArg::TextArea => DesktopRole::TextArea,
        }),
        label: args.element_label.clone(),
        input: match args.input.unwrap_or(InputArg::Value) {
            InputArg::Value => DesktopInput::Value,
            InputArg::Keys => DesktopInput::Keys,
        },
    }
}

/// The browser target named by CDP or Playwright arguments, validated.
pub(super) fn browser_target(args: &CredentialFillArgs) -> Result<BrowserTarget, AppError> {
    let backend = args.backend.map(|kind| kind.token()).unwrap_or("browser");
    let required = |value: &Option<String>, flag: &str| {
        value
            .clone()
            .ok_or_else(|| AppError::Usage(format!("--backend {backend} requires {flag}")))
    };
    let endpoint = required(&args.endpoint, "--endpoint")?;
    let page_url = required(&args.page_url, "--page-url")?;
    if !page_url.contains("://") {
        return Err(AppError::Usage(
            "--page-url must be an absolute URL with a scheme and host".to_owned(),
        ));
    }
    Ok(BrowserTarget {
        endpoint,
        page_url,
        page_match: match args.page_match.unwrap_or(PageMatchArg::Exact) {
            PageMatchArg::Exact => PageMatch::Exact,
            PageMatchArg::OriginPath => PageMatch::OriginPath,
        },
        context_index: args.context_index,
        frame_selectors: args.frame_selectors.clone(),
        selector: required(&args.selector, "--selector")?,
        username: args.username.clone(),
    })
}

fn validate_backend_arguments(
    args: &CredentialFillArgs,
    kind: FillBackendKind,
) -> Result<(), AppError> {
    let forbid = |present: bool, flag: &str| {
        if present {
            Err(AppError::Usage(format!(
                "{flag} does not apply to --backend {}",
                kind.token()
            )))
        } else {
            Ok(())
        }
    };
    match kind {
        FillBackendKind::Cdp => {
            browser_target(args)?;
            forbid(args.browser.is_some(), "--browser")?;
            forbid_desktop(args, &forbid)?;
        }
        FillBackendKind::Playwright => {
            browser_target(args)?;
            if args.browser.is_none() {
                return Err(AppError::Usage(
                    "--backend playwright requires --browser <chromium|firefox|webkit>".to_owned(),
                ));
            }
            forbid_desktop(args, &forbid)?;
        }
        FillBackendKind::Desktop => {
            let pid_valid = args
                .expect_pid
                .is_some_and(|pid| pid != 0 && pid <= i32::MAX as u32);
            if cfg!(target_os = "macos") {
                if !pid_valid && args.expect_bundle_id.as_deref().is_none_or(str::is_empty) {
                    return Err(AppError::Usage(
                        "--backend desktop requires --expect-pid with a positive process id or --expect-bundle-id".to_owned(),
                    ));
                }
                for (value, flag) in [
                    (&args.window_title, "--window-title"),
                    (&args.element_label, "--element-label"),
                ] {
                    if value.as_deref().is_some_and(str::is_empty) {
                        return Err(AppError::Usage(format!("{flag} must not be empty")));
                    }
                }
            } else {
                if !pid_valid {
                    return Err(AppError::Usage(
                        "--backend desktop requires --expect-pid with a positive process id"
                            .to_owned(),
                    ));
                }
                for (present, flag) in [
                    (args.expect_bundle_id.is_some(), "--expect-bundle-id"),
                    (args.window_title.is_some(), "--window-title"),
                    (args.element_role.is_some(), "--element-role"),
                    (args.element_label.is_some(), "--element-label"),
                    (args.input.is_some(), "--input"),
                ] {
                    if present {
                        return Err(AppError::Usage(format!(
                            "{flag} applies to --backend desktop on macOS only"
                        )));
                    }
                }
            }
            forbid(args.endpoint.is_some(), "--endpoint")?;
            forbid(args.page_url.is_some(), "--page-url")?;
            forbid(args.page_match.is_some(), "--page-match")?;
            forbid(args.selector.is_some(), "--selector")?;
            forbid(!args.frame_selectors.is_empty(), "--frame-selector")?;
            forbid(args.context_index.is_some(), "--context-index")?;
            forbid(args.browser.is_some(), "--browser")?;
        }
        #[cfg(all(feature = "test-support", debug_assertions))]
        FillBackendKind::Test => {}
    }
    Ok(())
}

/// Rejects the desktop-only flags for a browser backend.
fn forbid_desktop(
    args: &CredentialFillArgs,
    forbid: &impl Fn(bool, &str) -> Result<(), AppError>,
) -> Result<(), AppError> {
    forbid(args.expect_pid.is_some(), "--expect-pid")?;
    forbid(args.expect_bundle_id.is_some(), "--expect-bundle-id")?;
    forbid(args.window_title.is_some(), "--window-title")?;
    forbid(args.element_role.is_some(), "--element-role")?;
    forbid(args.element_label.is_some(), "--element-label")?;
    forbid(args.input.is_some(), "--input")
}

/// `--capabilities` and `--setup` resolve nothing and take no destination.
fn reject_mode_arguments(args: &CredentialFillArgs, mode: &str) -> Result<(), AppError> {
    if args.name.is_some()
        || args.with.is_some()
        || args.backend.is_some()
        || args.endpoint.is_some()
        || args.page_url.is_some()
        || args.page_match.is_some()
        || args.selector.is_some()
        || !args.frame_selectors.is_empty()
        || args.context_index.is_some()
        || args.browser.is_some()
        || args.expect_pid.is_some()
        || args.expect_bundle_id.is_some()
        || args.window_title.is_some()
        || args.element_role.is_some()
        || args.element_label.is_some()
        || args.input.is_some()
        || args.timeout_ms.is_some()
        || (args.capabilities && args.setup)
    {
        return Err(AppError::Usage(format!(
            "{mode} takes no credential name, destination, timeout, or other mode arguments"
        )));
    }
    Ok(())
}

/// Requests the macOS permissions for agentenv itself and reports them.
#[cfg(target_os = "macos")]
fn setup(json: bool) -> Result<Output, AppError> {
    match responsibility() {
        Responsibility::Own => {}
        Responsibility::Reexec => return run_self_responsible(),
        Responsibility::Refused => return Err(fill::macos_desktop::responsibility_refused().into()),
    }
    // A signal recorded before or during the permission requests cancels
    // setup before any further request or report.
    let Some(state) = fill::macos_desktop::request_access() else {
        return Err(cancelled_before_delivery());
    };
    if state.sandboxed && !state.accessibility {
        return Err(AppError::Fill(
            "permission: agentenv is running inside a sandbox (such as a coding agent's command sandbox), where macOS withholds Accessibility; run 'agentenv credential fill --setup' outside the sandbox".to_owned(),
        ));
    }
    if !state.accessibility {
        return Err(AppError::Fill(
            "permission: agentenv is listed but not yet allowed; enable agentenv under System Settings > Privacy & Security > Accessibility, then run 'agentenv credential fill --setup' again".to_owned(),
        ));
    }
    let stdout = if json {
        serde_json::to_string(&serde_json::json!({
            "version": 1,
            "desktop": {
                "accessibility": state.accessibility,
                "post_events": state.post_events,
            },
        }))
        .map_err(|_| {
            AppError::Fill("delivery-failed: the setup report could not be encoded".to_owned())
        })? + "\n"
    } else {
        format!(
            "Accessibility: granted to agentenv\nKey events: {}\n",
            if state.post_events {
                "granted"
            } else {
                "not granted (needed for --input keys); allow agentenv under System Settings > Privacy & Security"
            }
        )
    };
    Ok(Output::success(stdout, String::new()))
}

#[cfg(not(target_os = "macos"))]
fn setup(_json: bool) -> Result<Output, AppError> {
    Err(AppError::Usage(
        "--setup applies to macOS only; this platform needs no desktop permission setup".to_owned(),
    ))
}

fn capabilities(json: bool) -> Result<Output, AppError> {
    let output = capability_report(json)?;
    // A signal recorded while the report was assembled cancels it.
    startup_cancellation()?;
    Ok(output)
}

fn capability_report(json: bool) -> Result<Output, AppError> {
    // Permissions are queried only once macOS confirms agentenv is
    // responsible for itself; otherwise only the sandbox state is read.
    #[cfg(target_os = "macos")]
    let refused = responsibility() == Responsibility::Refused;
    #[cfg(target_os = "macos")]
    let access = if refused {
        fill::macos_desktop::AccessState {
            accessibility: false,
            post_events: false,
            sandboxed: fill::macos_desktop::sandboxed(),
        }
    } else {
        fill::macos_desktop::access_state()
    };
    #[cfg(target_os = "macos")]
    let locked = !refused && fill::macos_desktop::screen_locked();
    #[cfg(target_os = "macos")]
    let desktop = (
        true,
        access.accessibility && !locked,
        if locked {
            "the screen is locked. Unlock the macOS session before filling"
        } else if refused && access.sandboxed {
            "unavailable inside a sandbox (such as a coding agent's command sandbox); run agentenv outside the sandbox"
        } else if refused {
            "unavailable: macOS kept attributing agentenv to the application that launched it; run agentenv from another launcher, such as Terminal"
        } else if access.accessibility && access.post_events {
            "macOS Accessibility value setter (--input value) and per-process key events (--input keys); target found by bundle id or pid and element label, role, or focus"
        } else if access.accessibility {
            "macOS Accessibility value setter (--input value); key events (--input keys) are not permitted, run 'agentenv credential fill --setup'"
        } else if access.sandboxed {
            "unavailable inside a sandbox (such as a coding agent's command sandbox); run agentenv outside the sandbox"
        } else {
            "macOS Accessibility permission is missing; run 'agentenv credential fill --setup'"
        },
    );
    #[cfg(windows)]
    let desktop = (
        true,
        true,
        "Windows UI Automation Edit control and Unicode SendInput; permission and focus are checked per target",
    );
    #[cfg(not(any(windows, target_os = "macos")))]
    let desktop = (false, false, "not included in this build");
    let (playwright, detail) = fill::playwright::capability();
    let backends = [
        (
            "cdp",
            true,
            true,
            "attaches to a Chromium-family browser through a loopback remote debugging port",
        ),
        ("playwright", true, playwright, detail),
        ("desktop", desktop.0, desktop.1, desktop.2),
    ];
    if json {
        let mut table = serde_json::Map::new();
        for (name, compiled, available, detail) in backends {
            table.insert(
                name.to_owned(),
                serde_json::json!({ "compiled": compiled, "available": if name == "desktop" && cfg!(windows) { None } else { Some(available) }, "detail": detail }),
            );
        }
        let document = serde_json::json!({
            "version": 1,
            "backends": table,
            "resolver": { "confidential": true },
        });
        return Ok(Output::success(
            serde_json::to_string(&document).map_err(|_| {
                AppError::Fill("delivery-failed: capabilities could not be encoded".to_owned())
            })? + "\n",
            String::new(),
        ));
    }
    let mut text = String::new();
    for (name, compiled, available, detail) in backends {
        text.push_str(&format!(
            "{name}: {} ({detail})\n",
            match (compiled, available) {
                (true, _) if name == "desktop" && cfg!(windows) =>
                    "compiled, target/permission-dependent",
                (true, true) => "available",
                (true, false) => "compiled, unavailable",
                _ => "not compiled",
            }
        ));
    }
    text.push_str("confidential resolver: available\n");
    Ok(Output::success(text, String::new()))
}
