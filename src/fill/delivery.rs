//! The delivery gate: the coordinator's handle on the resolved value.
//!
//! This module is private so that no backend, even one inside `crate::fill`,
//! can reach the value except through [`Delivery::begin_mutation`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use super::{Deadline, FillError, Reason};
use crate::credential::Secret;

/// The delivery phase's view of the operation: the shared deadline, the
/// resolved value, and the point of no return. The value is handed out only
/// by [`Delivery::begin_mutation`], so a backend cannot send it without
/// marking the mutation point; until then, expiry or cancellation means
/// nothing was changed.
pub struct Delivery {
    deadline: Deadline,
    secret: OnceLock<Secret>,
    mutation_started: AtomicBool,
}

impl Delivery {
    pub(super) fn new(deadline: Deadline) -> Self {
        Self {
            deadline,
            secret: OnceLock::new(),
            mutation_started: AtomicBool::new(false),
        }
    }

    /// Stores the resolved value once; a second call is an error.
    pub(super) fn provide(&self, secret: Secret) -> Result<(), Secret> {
        self.secret.set(secret)
    }

    pub fn deadline(&self) -> &Deadline {
        &self.deadline
    }

    pub fn remaining(&self) -> Duration {
        self.deadline.remaining()
    }

    /// Fails when a latched signal asked the process to stop
    /// ([`Reason::Cancelled`]) or the deadline has passed
    /// ([`Reason::Timeout`]). The failure is uncertain once mutation has
    /// started. Backends whose delivery is a sequence of synchronous steps
    /// call this between steps, because the coordinator observes
    /// cancellation and expiry only when the operation yields.
    pub fn check(&self) -> Result<(), FillError> {
        let started = self.mutation_started();
        let error = if crate::cancel::signal_received().is_some() {
            if started {
                FillError::uncertain(
                    Reason::Cancelled,
                    "the operation was cancelled during delivery",
                )
            } else {
                FillError::new(
                    Reason::Cancelled,
                    "the operation was cancelled before delivery; nothing was changed",
                )
            }
        } else if self.deadline.expired() {
            if started {
                FillError::uncertain(
                    Reason::Timeout,
                    "the deadline expired during delivery; inspect the field before retrying",
                )
            } else {
                FillError::new(
                    Reason::Timeout,
                    "the deadline expired before insertion; nothing was changed",
                )
            }
        } else {
            return Ok(());
        };
        Err(error)
    }

    /// Marks the start of mutation and returns the value to send. Fails
    /// without mutation when [`Delivery::check`] does; after `Ok`, every
    /// later failure is reported as uncertain.
    pub fn begin_mutation(&self) -> Result<&Secret, FillError> {
        self.check()?;
        let secret = self.secret.get().ok_or_else(|| {
            FillError::new(
                Reason::DeliveryFailed,
                "delivery started before the credential was resolved",
            )
        })?;
        crate::credential::check_lifetime(secret.expires_at(), None).map_err(|_| {
            FillError::new(Reason::Timeout, "the credential expired before delivery")
        })?;
        self.mutation_started.store(true, Ordering::SeqCst);
        Ok(secret)
    }

    pub fn mutation_started(&self) -> bool {
        self.mutation_started.load(Ordering::SeqCst)
    }
}
