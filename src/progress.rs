//! Transfer progress reporting for `sync:SEND` / `sync:RECV` file transfers.
//!
//! Progress is reported in bytes. The percentage is derived from
//! `transferred / total`; `total` is `None` when the size is not known up
//! front (for example when pushing from an arbitrary reader without a
//! declared length, or when the remote `STAT` lookup failed before a pull).
//!
//! A progress callback returns `true` to continue the transfer or `false`
//! to cancel it. Cancelling aborts the transfer at the next chunk boundary
//! and surfaces as [`crate::AdbError::Cancelled`]; a partially written
//! destination file is left in place for the caller to clean up.

/// Byte-level progress snapshot for a single file transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferProgress {
    /// Bytes transferred so far.
    pub transferred: u64,
    /// Total bytes expected, when known.
    pub total: Option<u64>,
}

impl TransferProgress {
    pub fn new(transferred: u64, total: Option<u64>) -> Self {
        Self { transferred, total }
    }

    /// Completion percentage in `0.0..=100.0`, or `None` when the total
    /// size is unknown. A zero-byte transfer with a known total of `0`
    /// reports `100.0`.
    pub fn percent(&self) -> Option<f64> {
        match self.total {
            Some(0) => Some(100.0),
            Some(total) => Some((self.transferred as f64 / total as f64 * 100.0).min(100.0)),
            None => None,
        }
    }

    /// Whether the transfer has reached its known total size.
    pub fn is_complete(&self) -> bool {
        matches!(self.total, Some(total) if self.transferred >= total)
    }
}

/// Progress callback invoked after each transferred chunk (and once at the
/// start with `transferred == 0`, before any `SEND` frame is written or
/// destination file is created). Return `false` to cancel the transfer.
///
/// This `Send` variant is used by the async API. Public methods accept any
/// `impl FnMut(TransferProgress) -> bool + Send` (including `&mut` closures)
/// and erase it to this type internally.
pub type ProgressCallback<'a> = &'a mut (dyn FnMut(TransferProgress) -> bool + Send);

/// Blocking-API counterpart of [`ProgressCallback`] without a `Send` bound,
/// so blocking callers can capture non-`Send` state (e.g. `Rc`) in the
/// closure. Public blocking methods accept any
/// `impl FnMut(TransferProgress) -> bool` and erase it to this type.
pub type LocalProgressCallback<'a> = &'a mut dyn FnMut(TransferProgress) -> bool;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_from_bytes() {
        assert_eq!(TransferProgress::new(0, Some(200)).percent(), Some(0.0));
        assert_eq!(TransferProgress::new(50, Some(200)).percent(), Some(25.0));
        assert_eq!(TransferProgress::new(200, Some(200)).percent(), Some(100.0));
        assert_eq!(TransferProgress::new(300, Some(200)).percent(), Some(100.0));
        assert_eq!(TransferProgress::new(0, Some(0)).percent(), Some(100.0));
        assert_eq!(TransferProgress::new(50, None).percent(), None);
    }

    #[test]
    fn is_complete_needs_known_total() {
        assert!(TransferProgress::new(200, Some(200)).is_complete());
        assert!(!TransferProgress::new(199, Some(200)).is_complete());
        assert!(!TransferProgress::new(200, None).is_complete());
    }
}
