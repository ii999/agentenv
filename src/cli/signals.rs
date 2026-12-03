//! Signal-to-cancellation forwarding for commands that own a long-running
//! operation with cleanup obligations: sudo execution and credential filling.

use agentenv::error::AppError;

/// Latches cancellation signals for commands that own a cancellable
/// operation, before project discovery and configuration loading, so a
/// signal during startup becomes a reported cancellation. Other commands keep
/// the default signal actions.
#[cfg(unix)]
pub fn latch_startup_signals(command: &super::Command) -> Result<(), AppError> {
    if !matches!(
        command,
        super::Command::Credential(super::CredentialArgs {
            command: super::CredentialCommand::Fill(_),
        })
    ) {
        return Ok(());
    }
    agentenv::cancel::latch_signals().map_err(|_| {
        AppError::Fill("backend-unavailable: could not install cancellation handlers".to_owned())
    })?;
    // Test builds can hold startup here, after the latch and before
    // configuration loading, so a test signals a known startup phase.
    #[cfg(all(feature = "test-support", debug_assertions))]
    if let Some(marker) = std::env::var_os("AGENTENV_TEST_STARTUP_PAUSE") {
        let _ = std::fs::write(marker, b"");
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    // A re-executed desktop fill starts with these signals blocked; the
    // latch now records them.
    #[cfg(target_os = "macos")]
    agentenv::macos::responsibility::release_startup_signals();
    Ok(())
}

/// Forwards SIGINT, SIGTERM, and SIGHUP (Ctrl-C elsewhere) into `cancel` as
/// the signal number. The command then cancels its operation and runs its
/// cleanup instead of dying on the default action.
#[cfg(unix)]
pub(super) fn install_signal_forwarder(
    runtime: &tokio::runtime::Runtime,
    cancel: agentenv::cancel::Canceller,
    error: impl Fn() -> AppError,
) -> Result<(), AppError> {
    runtime.block_on(async move {
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .map_err(|_| error())?;
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .map_err(|_| error())?;
        let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            .map_err(|_| error())?;
        tokio::spawn(async move {
            // A signal latched during startup, before these handlers existed,
            // cancels at once.
            if let Some(signal) = agentenv::cancel::signal_received() {
                cancel.cancel(signal);
                return;
            }
            let signal = tokio::select! {
                _ = interrupt.recv() => libc::SIGINT,
                _ = terminate.recv() => libc::SIGTERM,
                _ = hangup.recv() => libc::SIGHUP,
            };
            cancel.cancel(signal);
        });
        Ok(())
    })
}

/// Install both handlers before starting any operation. Signal numbers belong
/// to the remote POSIX protocol, not Windows console-event enum values.
#[cfg(windows)]
pub(super) fn install_signal_forwarder(
    runtime: &tokio::runtime::Runtime,
    cancel: agentenv::cancel::Canceller,
    error: impl Fn() -> AppError,
) -> Result<(), AppError> {
    runtime.block_on(async move {
        let mut interrupt = tokio::signal::windows::ctrl_c().map_err(|_| error())?;
        let mut stop = tokio::signal::windows::ctrl_break().map_err(|_| error())?;
        tokio::spawn(async move {
            // Both listeners live for the rest of the process. Once none
            // remains, tokio's console handler declines the event and the
            // default handler terminates the process in the middle of
            // cancellation cleanup; a repeated Ctrl+C must stay a no-op.
            let mut forwarded = false;
            loop {
                let signal = tokio::select! {
                    received = interrupt.recv() => received.map(|()| 2),
                    received = stop.recv() => received.map(|()| 15),
                };
                let Some(signal) = signal else {
                    return;
                };
                if !forwarded {
                    forwarded = true;
                    cancel.cancel(signal);
                }
            }
        });
        Ok(())
    })
}
