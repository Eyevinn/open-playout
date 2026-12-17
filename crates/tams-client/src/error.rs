//! Error type with the gone / unavailable / format-unknown split from ADR 0001 §14.

use crate::timerange::{format_timestamp, TimeRangeError};
use std::fmt;

/// Why a store (or the token service) could not be consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableKind {
    /// Token missing/rejected, token service failed, or HTTP 401/403.
    Auth,
    /// Connection failure or timeout.
    Network,
    /// HTTP 5xx / 429 / other unexpected status.
    Server,
    /// The store broke the protocol (bad JSON, cross-origin `Link`, paging loop, redirect...).
    Protocol,
}

impl fmt::Display for UnavailableKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            UnavailableKind::Auth => "auth",
            UnavailableKind::Network => "network",
            UnavailableKind::Server => "server",
            UnavailableKind::Protocol => "protocol",
        })
    }
}

/// Errors from the TAMS client.
///
/// Classification (ADR 0001 §14):
/// - [`Gone`](TamsError::Gone) and [`NotCovered`](TamsError::NotCovered): the
///   media definitely is not there (404, empty listing, deleted object, gap in
///   the requested range) - the playlist item is invalid.
/// - [`Unavailable`](TamsError::Unavailable) and [`Truncated`](TamsError::Truncated):
///   state unknown (token, network, 5xx, incomplete listing) - retry or skip the
///   pre-check, do not reject the item.
/// - [`FormatUnknown`](TamsError::FormatUnknown): the flow exists but its format
///   cannot be established or is unsupported.
///
/// No variant ever contains a token or a presigned-URL query string.
#[derive(Debug, thiserror::Error)]
pub enum TamsError {
    #[error("gone: {what}")]
    Gone { what: String },
    #[error("requested range not covered by segments: {}", describe_gap(.from_ns, .to_ns))]
    NotCovered { from_ns: i64, to_ns: i64 },
    #[error("unavailable ({kind}){}: {detail}", status_suffix(.status))]
    Unavailable {
        kind: UnavailableKind,
        status: Option<u16>,
        detail: String,
    },
    #[error("flow format unknown: {0}")]
    FormatUnknown(String),
    #[error("segment listing truncated: more than {max_pages} pages (refusing a partial result)")]
    Truncated { max_pages: usize },
    #[error("invalid input: {0}")]
    Invalid(String),
}

fn status_suffix(s: &Option<u16>) -> String {
    s.map(|s| format!(" HTTP {s}")).unwrap_or_default()
}

fn describe_gap(from: &i64, to: &i64) -> String {
    format!("[{}_{})", format_timestamp(*from), format_timestamp(*to))
}

impl TamsError {
    pub(crate) fn unavailable(kind: UnavailableKind, detail: impl Into<String>) -> Self {
        TamsError::Unavailable {
            kind,
            status: None,
            detail: detail.into(),
        }
    }

    pub(crate) fn gone(what: impl Into<String>) -> Self {
        TamsError::Gone { what: what.into() }
    }

    /// The media definitely does not exist (item invalid, e.g. 409 on a playlist edit).
    pub fn is_gone(&self) -> bool {
        matches!(self, TamsError::Gone { .. } | TamsError::NotCovered { .. })
    }

    /// State unknown; a retry later may succeed and the item must not be rejected because of it.
    pub fn is_unknown(&self) -> bool {
        matches!(
            self,
            TamsError::Unavailable { .. } | TamsError::Truncated { .. }
        )
    }
}

impl From<TimeRangeError> for TamsError {
    fn from(e: TimeRangeError) -> Self {
        TamsError::Invalid(e.to_string())
    }
}
