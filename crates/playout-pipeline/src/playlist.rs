//! `ClipResolver`: turns playlist items into concrete media. Implemented by the server on top of
//! `tams-client` (this crate does not depend on it); used by [`crate::SchedulerDriver`], which
//! resolves lazily and never on the engine thread.

use playout_core::{
    FlowFormat, PlaylistItem, Preflight, ResolvedClip, ResolvedWindow, WindowRequest,
};
use std::future::Future;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("not found: {0}")]
    NotFound(String),
    /// Existed once, content has been removed.
    #[error("gone: {0}")]
    Gone(String),
    #[error("store unavailable: {0}")]
    Unavailable(String),
    #[error("timed out after {0:?}")]
    Timeout(Duration),
    /// Pre-flight: the flow's format differs from the program format.
    #[error("format mismatch: {0}")]
    FormatMismatch(String),
    #[error("{0}")]
    Other(String),
}

/// Turns a playlist item into concrete media. Implemented by the server on top of
/// `tams-client`. Callable concurrently; must not block the thread.
pub trait ClipResolver: Send + Sync + 'static {
    fn resolve(
        &self,
        item: &PlaylistItem,
    ) -> impl Future<Output = Result<ResolvedClip, ResolveError>> + Send;

    /// Resolves a sliding window of segments of a (live) item (M3b). Not supported by default.
    fn resolve_window(
        &self,
        item: &PlaylistItem,
        req: &WindowRequest,
    ) -> impl Future<Output = Result<ResolvedWindow, ResolveError>> + Send {
        let _ = (item, req);
        async {
            Err(ResolveError::Other(
                "window resolution is not supported".into(),
            ))
        }
    }

    /// Pre-flight of an edit: does the flow exist, cover the timerange and match `program`?
    /// The default reports "unknown" (the edit is applied and listed as unverified).
    fn preflight(
        &self,
        item: &PlaylistItem,
        program: &FlowFormat,
    ) -> impl Future<Output = Result<Preflight, ResolveError>> + Send {
        let _ = (item, program);
        async {
            Err(ResolveError::Unavailable(
                "pre-flight is not supported".into(),
            ))
        }
    }
}
