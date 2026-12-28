//! Playwright attaches to a browser.bind endpoint. The embedded bridge sees
//! target metadata first and receives the secret only after revalidation.
use serde_json::json;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use url::{Host, Url};

use super::{
    Backend, BrowserTarget, Deadline, Delivery, Effect, FillError, FillPolicy, PageMatch, Reason,
};

const BRIDGE: &str = include_str!("../../adapters/browser/src/bridge.ts");
const REQUIREMENTS: &str = "requires Node.js 24+ and playwright-core 1.59+ matching the host. Set AGENTENV_PLAYWRIGHT_CORE to the absolute package directory";

struct Runtime {
    node: PathBuf,
    core: PathBuf,
}

fn runtime() -> Option<Runtime> {
    let node = std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(if cfg!(windows) { "node.exe" } else { "node" }))
        .find(|file| file.is_file())?;
    let core = match std::env::var_os("AGENTENV_PLAYWRIGHT_CORE") {
        Some(path) => PathBuf::from(path),
        None => {
            let config = crate::config::locate::resolve_path(None, &|key| {
                (key != "AGENTENV_FILE")
                    .then(|| std::env::var(key).ok())
                    .flatten()
            })
            .ok()?;
            config
                .parent()?
                .join("node_modules")
                .join("playwright-core")
        }
    };
    if !core.is_absolute() || !core.join("index.js").is_file() {
        return None;
    }
    let package: serde_json::Value =
        serde_json::from_slice(&std::fs::read(core.join("package.json")).ok()?).ok()?;
    let version = semver::Version::parse(package["version"].as_str()?).ok()?;
    if package["name"] != "playwright-core" || version.major != 1 || version.minor < 59 {
        return None;
    }
    Some(Runtime { node, core })
}

pub fn capability() -> (bool, &'static str) {
    if runtime().is_some() {
        (true, "Node.js and playwright-core found. Use a matching host's loopback browser.bind endpoint")
    } else {
        (false, REQUIREMENTS)
    }
}

fn endpoint(value: &str) -> Result<Url, FillError> {
    let invalid = || {
        FillError::new(
            Reason::ConnectFailed,
            "use a loopback ws:// browser.bind endpoint without user information or a fragment",
        )
    };
    let mut url = Url::parse(value).map_err(|_| invalid())?;
    if url.scheme() != "ws"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    match url.host() {
        Some(Host::Ipv4(ip)) if ip.is_loopback() => (),
        Some(Host::Ipv6(ip)) if ip.is_loopback() => (),
        Some(Host::Domain("localhost")) => {
            url.set_host(Some("127.0.0.1")).map_err(|_| invalid())?
        }
        _ => return Err(invalid()),
    }
    Ok(url)
}

pub struct Playwright {
    target: BrowserTarget,
    family: &'static str,
    policy: Option<FillPolicy>,
    child: Option<Child>,
}

impl Playwright {
    pub fn new(target: BrowserTarget, family: &'static str) -> Self {
        Self {
            target,
            family,
            policy: None,
            child: None,
        }
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<(), FillError> {
        let input = self
            .child
            .as_mut()
            .and_then(|child| child.stdin.as_mut())
            .ok_or_else(unavailable)?;
        input
            .write_u32(bytes.len() as u32)
            .await
            .map_err(|_| unavailable())?;
        input.write_all(bytes).await.map_err(|_| unavailable())?;
        input.flush().await.map_err(|_| unavailable())
    }

    async fn expect(&mut self, expected: &str) -> Result<(), FillError> {
        let output = self
            .child
            .as_mut()
            .and_then(|child| child.stdout.as_mut())
            .ok_or_else(unavailable)?;
        let mut bytes = Vec::new();
        loop {
            let byte = output.read_u8().await.map_err(|_| unavailable())?;
            if byte == b'\n' {
                break;
            }
            if bytes.len() >= 48 {
                return Err(unavailable());
            }
            bytes.push(byte);
        }
        if bytes == expected.as_bytes() {
            return Ok(());
        }
        let status = String::from_utf8(bytes).map_err(|_| unavailable())?;
        let reason = serde_json::from_value::<Reason>(status.into()).map_err(|_| unavailable())?;
        let message = match reason {
            Reason::BackendUnavailable => REQUIREMENTS,
            Reason::ConnectFailed => "cannot attach to the shared endpoint. Check browser.bind and the Playwright versions",
            Reason::Permission => "the page or a frame is outside the allowed origins",
            Reason::RecordingConflict => "stop recording and close DevTools before filling",
            Reason::PageAbsent | Reason::PageAmbiguous | Reason::ContextAbsent => "select one existing page and context on the shared browser",
            Reason::TargetChanged => "the selected page, frame or input changed after preparation",
            Reason::VersionUnsupported => "check the Playwright version and selected browser family",
            Reason::CleanupUnconfirmed => "the shared Playwright client did not confirm disconnection",
            _ => "check the frame chain and select one visible, editable text field",
        };
        Err(FillError::new(reason, message))
    }
}

fn unavailable() -> FillError {
    FillError::new(Reason::BackendUnavailable, REQUIREMENTS)
}

impl Backend for Playwright {
    fn name(&self) -> &'static str {
        "playwright"
    }

    fn restrict(&mut self, policy: &FillPolicy) -> Result<(), FillError> {
        if !policy.allows_page(&self.target.page_url) {
            return Err(super::destination_denied());
        }
        self.policy = Some(policy.clone());
        Ok(())
    }

    async fn prepare(&mut self, deadline: &Deadline) -> Result<(), FillError> {
        let url = endpoint(&self.target.endpoint)?;
        let Runtime { node, core } = runtime().ok_or_else(unavailable)?;
        let request = json!({
            "core":core, "endpoint":url.as_str(), "family":self.family, "page":self.target.page_url,
            "ignoreQuery":self.target.page_match == PageMatch::OriginPath,
            "context":self.target.context_index, "frames":self.target.frame_selectors,
            "selector":self.target.selector, "origins":self.policy.as_ref().map(|p| &p.origins),
            "username":self.target.username, "timeout":deadline.remaining().as_millis().max(1),
        })
        .to_string();
        if request.len() > 1024 * 1024 {
            return Err(FillError::new(
                Reason::TargetUnfillable,
                "the Playwright target exceeds 1 MiB",
            ));
        }
        let mut command = Command::new(node);
        command
            .env_clear()
            .current_dir(&core)
            .args(["--input-type=module-typescript", "--eval", BRIDGE])
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for key in ["SystemRoot", "WINDIR", "TMPDIR", "TMP", "TEMP"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        self.child = Some(command.spawn().map_err(|_| unavailable())?);
        self.send(request.as_bytes()).await?;
        self.expect("prepared").await
    }

    async fn deliver(&mut self, delivery: &Delivery) -> Result<Effect, FillError> {
        self.send(&[1]).await?;
        self.expect("ready").await?;
        if self.target.username.is_some() {
            // A username input event can redirect, replace the form or block
            // for longer than a short-lived password remains valid.
            delivery.begin_mutation()?;
            self.send(&[2]).await?;
            self.expect("username-filled").await?;
        }
        let value = delivery.begin_mutation()?;
        self.send(value.as_str().as_bytes()).await?;
        self.expect("delivered").await?;
        Ok(if self.target.username.is_some() {
            Effect::FieldsFilled
        } else {
            Effect::FieldFilled
        })
    }

    async fn release(&mut self, _grace: &Deadline) -> Result<(), FillError> {
        if let Some(mut child) = self.child.take() {
            let failed = || {
                FillError::new(
                    Reason::CleanupUnconfirmed,
                    "could not stop the Playwright bridge",
                )
            };
            if child.try_wait().map_err(|_| failed())?.is_none() {
                child.kill().await.map_err(|_| failed())?;
            }
        }
        Ok(())
    }
}
