//! Cancellation requested by a forwarded signal.
//!
//! A [`Canceller`] records the signal number that asked an operation to stop,
//! and every clone of the paired [`Cancellation`] observes it. Signal numbers
//! are positive and use POSIX numbering on every platform, because the remote
//! sudo protocol forwards them.
//!
//! On Unix, [`latch_signals`] also records the first signal from inside its
//! handler. [`signal_received`] reads that record synchronously, so code that
//! runs between asynchronous yield points (a delivery gate or a sequence of
//! blocking platform calls) can stop before the forwarded cancellation has
//! been scheduled.

use tokio::sync::watch;

/// Requests cancellation with a signal number.
#[derive(Debug)]
pub struct Canceller(watch::Sender<i32>);

/// Observes whether cancellation was requested, and with which signal.
#[derive(Debug, Clone)]
pub struct Cancellation(watch::Receiver<i32>);

/// A connected canceller and cancellation with no request yet.
pub fn channel() -> (Canceller, Cancellation) {
    let (sender, receiver) = watch::channel(0);
    (Canceller(sender), Cancellation(receiver))
}

impl Canceller {
    /// Requests cancellation with `signal`, whether or not anything still
    /// observes it.
    pub fn cancel(&self, signal: i32) {
        self.0.send_replace(signal);
    }
}

impl Cancellation {
    /// A cancellation that is never requested.
    pub fn never() -> Self {
        channel().1
    }

    /// The requesting signal, once cancellation has been requested.
    pub fn pending(&self) -> Option<i32> {
        let signal = *self.0.borrow();
        (signal > 0).then_some(signal)
    }

    /// Waits until cancellation is requested and returns its signal. When the
    /// canceller is dropped without a request, this never completes. The
    /// future is cancel-safe.
    pub async fn requested(&mut self) -> i32 {
        loop {
            if let Some(signal) = self.pending() {
                return signal;
            }
            if self.0.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}

#[cfg(unix)]
static SIGNAL_RECEIVED: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// Records the first SIGINT, SIGTERM, or SIGHUP the process receives,
/// replacing their default termination action. A command latches these
/// signals as soon as it knows it will own a cancellable operation, so a
/// signal during startup cancels that operation instead of killing the
/// process. Later handlers, such as tokio's, run alongside the latch.
#[cfg(unix)]
pub fn latch_signals() -> std::io::Result<()> {
    use std::sync::atomic::Ordering;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the action only performs an atomic compare-exchange, which
        // is async-signal-safe.
        unsafe {
            signal_hook_registry::register(signal, move || {
                let _ =
                    SIGNAL_RECEIVED.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
            })?;
        }
    }
    Ok(())
}

/// The first latched signal, observed synchronously from the moment its
/// handler ran. Always `None` when [`latch_signals`] was not called.
pub fn signal_received() -> Option<i32> {
    #[cfg(unix)]
    {
        let signal = SIGNAL_RECEIVED.load(std::sync::atomic::Ordering::SeqCst);
        (signal > 0).then_some(signal)
    }
    #[cfg(not(unix))]
    {
        None
    }
}
