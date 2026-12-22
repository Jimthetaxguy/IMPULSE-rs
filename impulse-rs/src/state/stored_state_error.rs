//! A failure reading or re-validating state already on disk.
//!
//! Loading a ledger re-checks every stored record with the same validators a
//! request goes through (`require_project`, a registration's `validate`, ...),
//! so a corrupt or foreign record fails with the very error types that, raised
//! against a request, mean "the caller got it wrong". Wrapping a load failure
//! in [`StoredStateError`] keeps the message byte-for-byte while hiding those
//! types from the daemon's refusal classifier (ADR-0025 rule 16): a request
//! that is fine but cannot be served because stored state is bad must never be
//! answered with a caller-facing code such as `ProjectMismatch` or
//! `InvalidRequest`.

use std::fmt;

/// An error raised while loading or validating stored state. Displays exactly
/// as the wrapped error does, and continues the wrapped error's source chain,
/// so `to_string()` and `{:#}` are unchanged.
pub struct StoredStateError(anyhow::Error);

impl StoredStateError {
    /// Mark `error` as a stored-state failure.
    pub fn wrap(error: anyhow::Error) -> anyhow::Error {
        if error.downcast_ref::<Self>().is_some() {
            return error;
        }
        anyhow::Error::new(Self(error))
    }
}

impl fmt::Display for StoredStateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Only the outermost message: the rest of the chain is reached through
        // `source`, exactly as it was before wrapping.
        write!(formatter, "{}", self.0)
    }
}

impl fmt::Debug for StoredStateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, formatter)
    }
}

impl std::error::Error for StoredStateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn wrapping_keeps_the_message_and_its_chain() {
        let original = Err::<(), _>(anyhow::anyhow!("record is foreign"))
            .context("Failed to read the ledger")
            .unwrap_err();
        let (plain, chained) = (original.to_string(), format!("{original:#}"));
        let wrapped = StoredStateError::wrap(original);
        assert_eq!(wrapped.to_string(), plain);
        assert_eq!(format!("{wrapped:#}"), chained);
        let outer = Err::<(), _>(wrapped).context("outer").unwrap_err();
        assert_eq!(format!("{outer:#}"), format!("outer: {chained}"));
        assert!(outer
            .chain()
            .any(|cause| cause.downcast_ref::<StoredStateError>().is_some()));
    }
}
