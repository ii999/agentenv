//! A stdin run owns the write end until the credential has been handed off.
//! Ordinary runs keep the direct exec path.
use std::convert::Infallible;
use std::process::{Command, ExitStatus, Stdio};
use tokio::io::AsyncWriteExt;

use crate::credential::Secret;
use crate::error::AppError;

pub(super) fn launch(
    mut command: Command,
    secret: Secret,
    newline: bool,
) -> Result<Infallible, AppError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| AppError::Credential(format!("cannot prepare the stdin pipe: {error}")))?;
    command.stdin(Stdio::piped());
    let status = runtime.block_on(transfer(command, secret, newline))?;
    drop(runtime);
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            // SAFETY: the child has been reaped. Restore the default action
            // before relaying its termination to this process.
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
                libc::raise(signal);
            }
            std::process::exit(128 + signal);
        }
    }
    std::process::exit(status.code().unwrap_or(1))
}

async fn transfer(command: Command, secret: Secret, newline: bool) -> Result<ExitStatus, AppError> {
    #[cfg(unix)]
    let mut signals = {
        use tokio::signal::unix::{signal, SignalKind};
        let listen = |kind| {
            signal(kind).map_err(|error| {
                AppError::Credential(format!(
                    "cannot forward termination to the stdin target: {error}"
                ))
            })
        };
        (
            listen(SignalKind::interrupt())?,
            listen(SignalKind::terminate())?,
            listen(SignalKind::hangup())?,
        )
    };
    let mut child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            AppError::TargetNotExecutable(format!("cannot start the stdin target: {error}"))
        })?;
    let mut pipe = child.stdin.take().expect("piped child stdin");
    let write = async move {
        pipe.write_all(secret.as_str().as_bytes()).await?;
        if newline {
            pipe.write_all(b"\n").await?;
        }
        pipe.shutdown().await
    };
    tokio::pin!(write);
    let mut result = None;
    loop {
        #[cfg(unix)]
        let forward = async {
            tokio::select! {
                _ = signals.0.recv() => libc::SIGINT,
                _ = signals.1.recv() => libc::SIGTERM,
                _ = signals.2.recv() => libc::SIGHUP,
            }
        };
        #[cfg(windows)]
        let forward = std::future::pending::<i32>();
        tokio::select! {
            biased;
            sent = &mut write, if result.is_none() => result = Some(sent),
            status = child.wait() => {
                let status = status.map_err(|error| AppError::TargetNotExecutable(format!("cannot wait for the stdin target: {error}")))?;
                if status.success() && !matches!(result, Some(Ok(()))) {
                    return Err(AppError::Credential("the target exited before the complete stdin write was confirmed. Check the target before retrying".into()));
                }
                return Ok(status);
            }
            _signal = forward => {
                #[cfg(unix)]
                if let Some(pid) = child.id() {
                    // SAFETY: this child has not been reaped and still owns the PID.
                    unsafe { libc::kill(pid as libc::pid_t, _signal); }
                }
            }
        }
    }
}
