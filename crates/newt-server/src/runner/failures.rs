//! What happens to a turn that failed before it had any effect outside:
//! run it again later, or give up and dead-letter its events. A turn whose
//! tool calls already reached the outside world is always run again, so a
//! policy is never asked about one.

use std::sync::Arc;

use newt_core::turn::TurnError;

/// Decides whether a failed turn runs again or its events are dead-lettered.
pub trait FailurePolicy: Send + Sync {
    fn on_failure(&self, failure: &FailedTurn<'_>) -> AfterFailure;
}

impl<T: FailurePolicy + ?Sized> FailurePolicy for Arc<T> {
    fn on_failure(&self, failure: &FailedTurn<'_>) -> AfterFailure {
        (**self).on_failure(failure)
    }
}

/// A turn that failed with no effect outside.
#[derive(Debug)]
#[non_exhaustive]
pub struct FailedTurn<'a> {
    pub agent: &'a str,
    pub session: &'a str,
    pub error: &'a TurnError,
    /// Failed attempts at this turn, this one included; 0 when cancelled.
    pub attempts: i32,
}

impl<'a> FailedTurn<'a> {
    /// A failed turn, as the runner hands one to a policy; for a policy's
    /// own tests.
    pub fn new(agent: &'a str, session: &'a str, error: &'a TurnError, attempts: i32) -> Self {
        Self {
            agent,
            session,
            error,
            attempts,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterFailure {
    /// Release the lease with backoff; the turn runs again.
    Retry,
    /// Dead-letter the turn's events with this reason.
    DeadLetter { reason: String },
}

/// The default: a cancelled turn is dead-lettered at once, any other after
/// `attempts` failed attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GiveUpAfter {
    pub attempts: i32,
}

impl Default for GiveUpAfter {
    fn default() -> Self {
        Self { attempts: 5 }
    }
}

impl FailurePolicy for GiveUpAfter {
    fn on_failure(&self, failure: &FailedTurn<'_>) -> AfterFailure {
        if failure.error.is_cancelled() {
            AfterFailure::DeadLetter {
                reason: "cancelled".to_owned(),
            }
        } else if failure.attempts >= self.attempts {
            AfterFailure::DeadLetter {
                reason: failure.error.to_string(),
            }
        } else {
            AfterFailure::Retry
        }
    }
}

#[cfg(test)]
mod tests {
    use newt_core::provider::ProviderError;

    use super::*;

    fn failed(error: &TurnError, attempts: i32) -> FailedTurn<'_> {
        FailedTurn {
            agent: "assistant",
            session: "ana",
            error,
            attempts,
        }
    }

    #[test]
    fn the_default_retries_until_the_fifth_attempt_and_gives_up_on_a_cancel_at_once() {
        let policy = GiveUpAfter::default();
        let error = TurnError::NoEndTurn;
        assert_eq!(policy.on_failure(&failed(&error, 4)), AfterFailure::Retry);
        assert_eq!(
            policy.on_failure(&failed(&error, 5)),
            AfterFailure::DeadLetter {
                reason: error.to_string()
            }
        );
        let cancelled = TurnError::Provider(ProviderError::Cancelled);
        assert_eq!(
            policy.on_failure(&failed(&cancelled, 0)),
            AfterFailure::DeadLetter {
                reason: "cancelled".to_owned()
            }
        );
    }
}
