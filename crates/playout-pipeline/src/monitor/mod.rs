//! WHEP confidence monitor (M4, `docs/milestones/M4.md` C1). The public API is frozen here; the
//! implementation is a separate monitor pipeline with per-viewer `webrtcbin` (see `actor.rs`),
//! fed by a non-blocking tap on the program's raw frames (`tap.rs`). No HTTP and no axum in this
//! crate; GStreamer lives here only.
//!
//! * [`MonitorHandle`]: what `playout-server` calls. Cheap to clone, `Send + Sync`.
//! * [`MonitorHandle::fake`]: a GStreamer-free handle with scripted behaviour for handler tests
//!   in `playout-server` (not a test-only item on purpose: other crates use it).
//! * [`MonitorTap`] (crate-private): called by `ProgramPipeline::push_video/push_audio`;
//!   non-blocking and infallible by contract (D2).

mod actor;
mod backend;
mod fake;
mod sdp;
mod tap;

pub use backend::ICE_RESTART_UNSUPPORTED;
pub use fake::{FakeBehavior, FakeCall};
pub(crate) use tap::MonitorTap;

use serde::Serialize;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// Monitor settings (`WHEP_*` env, see M4.md C4). Not part of `playout-core`.
#[derive(Debug, Clone)]
pub struct MonitorConfig {
    /// `WHEP_ENABLED`. `false`: the tap is a no-op and `create_session` answers `Disabled`.
    pub enabled: bool,
    /// Monitor video size (even dimensions).
    pub video_size: (u32, u32),
    pub video_fps: u32,
    pub video_kbps: u32,
    /// Key frame interval in seconds.
    pub keyint_s: u32,
    pub audio_kbps: u32,
    /// Viewer cap (sessions in any state).
    pub max_viewers: usize,
    /// Session removed if ICE has not connected by then.
    pub connect_timeout: Duration,
    /// Session removed after being ICE-disconnected this long.
    pub disconnected_timeout: Duration,
    /// Maximum wait for ICE gathering before the answer is returned.
    pub gather_timeout: Duration,
    /// Monitor pipeline restart backoff (min, max).
    pub restart_backoff: (Duration, Duration),
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            video_size: (640, 360),
            video_fps: 15,
            video_kbps: 800,
            keyint_s: 2,
            audio_kbps: 64,
            max_viewers: 4,
            connect_timeout: Duration::from_millis(20_000),
            disconnected_timeout: Duration::from_millis(10_000),
            gather_timeout: Duration::from_millis(4_000),
            restart_backoff: (Duration::from_secs(1), Duration::from_secs(10)),
        }
    }
}

/// A secret string whose `Debug`/`Display` never reveal the value.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }
    /// The only way to read the value; call sites should be few and audited.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}
impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

/// One ICE server, already minted for one session (nothing is shared between sessions).
#[derive(Clone, Debug)]
pub struct IceServer {
    /// `stun:h:3478`, `turn:h:3478?transport=tcp`; for `turns:` the already-rewritten shim URL.
    pub urls: Vec<String>,
    pub username: Option<String>,
    pub credential: Option<SecretString>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IcePolicy {
    All,
    Relay,
}

/// ICE settings of one server-side session.
#[derive(Clone, Debug)]
pub struct SessionIce {
    pub servers: Vec<IceServer>,
    pub policy: IcePolicy,
    /// Credential lifetime: the session is closed (`CredentialExpiry`) after this.
    pub max_age: Option<Duration>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct SessionId(pub String);

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug)]
pub struct NewSession {
    pub id: SessionId,
    /// Answer SDP with the gathered candidates inline.
    pub answer_sdp: String,
}

#[derive(Clone, Debug)]
pub struct IceRestartAnswer {
    /// `a=ice-ufrag`, `a=ice-pwd`, candidates (`application/trickle-ice-sdpfrag`).
    pub sdpfrag: String,
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum MonitorError {
    #[error("monitor disabled")]
    Disabled,
    #[error("monitor not ready")]
    NotReady,
    #[error("viewer limit reached ({max})")]
    Full { max: usize },
    #[error("invalid offer: {0}")]
    InvalidOffer(String),
    #[error("no common codec: {0}")]
    NoCommonCodec(String),
    #[error("ice gathering produced no candidates")]
    GatherTimeout,
    #[error("unknown session")]
    UnknownSession,
    #[error("internal: {0}")]
    Internal(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    Deleted,
    IceFailed,
    ConnectTimeout,
    Disconnected,
    CredentialExpiry,
    PipelineError,
    Shutdown,
}

impl CloseReason {
    /// Stable snake_case name (same as the serde representation), for logs and status JSON.
    pub fn as_str(&self) -> &'static str {
        match self {
            CloseReason::Deleted => "deleted",
            CloseReason::IceFailed => "ice_failed",
            CloseReason::ConnectTimeout => "connect_timeout",
            CloseReason::Disconnected => "disconnected",
            CloseReason::CredentialExpiry => "credential_expiry",
            CloseReason::PipelineError => "pipeline_error",
            CloseReason::Shutdown => "shutdown",
        }
    }
}

/// Monitor events for `/monitor/status` and logs. Never carry credentials, SDP or viewer addresses.
/// Serializes as `{"type":"closed","id":"..","reason":"ice_failed"}` etc.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MonitorEvent {
    Opened {
        id: SessionId,
    },
    Connected {
        id: SessionId,
        relay: bool,
        local_type: String,
        remote_type: String,
    },
    Closed {
        id: SessionId,
        reason: CloseReason,
    },
    PipelineRestarted,
    Dropped {
        video: u64,
        audio: u64,
    },
}

/// Selected ICE candidate pair of a connected session (types only, no addresses).
#[derive(Clone, Debug, Serialize)]
pub struct SelectedPair {
    pub local_type: String,
    pub remote_type: String,
    pub relay: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct SessionStats {
    pub id: SessionId,
    /// `connecting`, `connected`, `disconnected`, `closing`.
    pub state: String,
    pub selected_pair: Option<SelectedPair>,
    pub age_s: u64,
}

/// A recently closed session and why (kept for the last 16, ring buffer). No addresses, no credentials.
#[derive(Clone, Debug, Serialize)]
pub struct ClosedSession {
    pub id: SessionId,
    pub reason: CloseReason,
    /// Session lifetime.
    pub age_s: u64,
    /// Seconds since it was closed.
    pub ago_s: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct MonitorStats {
    pub enabled: bool,
    pub viewers: usize,
    pub capacity: usize,
    pub dropped_video: u64,
    pub dropped_audio: u64,
    pub restarts: u64,
    pub sessions: Vec<SessionStats>,
    /// Why recent sessions ended (newest last).
    pub recent_closed: Vec<ClosedSession>,
}

pub(crate) trait Backend: Send + Sync {
    fn create_session(
        &self,
        offer_sdp: String,
        ice: SessionIce,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<NewSession, MonitorError>> + Send>>;
    fn add_remote_candidate(
        &self,
        id: &SessionId,
        mline_index: u32,
        candidate: &str,
    ) -> Result<(), MonitorError>;
    fn ice_restart(
        &self,
        id: &SessionId,
        new_ufrag: String,
        new_pwd: String,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<IceRestartAnswer, MonitorError>> + Send>,
    >;
    fn close_session(&self, id: &SessionId) -> bool;
    fn stats(&self) -> MonitorStats;
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<MonitorEvent>;
    fn fake_calls(&self) -> Vec<FakeCall> {
        Vec::new()
    }
}

/// What `playout-server` calls. `Send + Sync`, cheap to clone, usable from tokio tasks.
/// None of its methods may touch a program thread (M4.md D2).
#[derive(Clone)]
pub struct MonitorHandle {
    inner: Arc<dyn Backend>,
}

impl fmt::Debug for MonitorHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MonitorHandle")
    }
}

impl MonitorHandle {
    /// GStreamer-free handle with scripted behaviour for handler tests (see [`FakeBehavior`]).
    pub fn fake(behavior: FakeBehavior) -> Self {
        Self {
            inner: Arc::new(fake::FakeBackend::new(behavior)),
        }
    }

    /// Calls recorded by a fake handle (empty for a real one).
    pub fn fake_calls(&self) -> Vec<FakeCall> {
        self.inner.fake_calls()
    }

    /// Creates a viewer session from a recvonly offer. The cap is checked first: when full, no
    /// GStreamer object is created. Returns within `gather_timeout + 1 s`.
    pub async fn create_session(
        &self,
        offer_sdp: &str,
        ice: SessionIce,
    ) -> Result<NewSession, MonitorError> {
        self.inner.create_session(offer_sdp.to_string(), ice).await
    }

    /// Trickle candidate from the client; an empty `candidate` is end-of-candidates.
    pub fn add_remote_candidate(
        &self,
        id: &SessionId,
        mline_index: u32,
        candidate: &str,
    ) -> Result<(), MonitorError> {
        self.inner.add_remote_candidate(id, mline_index, candidate)
    }

    /// ICE restart with the client's new credentials (M4.md D11).
    pub async fn ice_restart(
        &self,
        id: &SessionId,
        new_ufrag: &str,
        new_pwd: &str,
    ) -> Result<IceRestartAnswer, MonitorError> {
        self.inner
            .ice_restart(id, new_ufrag.to_string(), new_pwd.to_string())
            .await
    }

    /// `DELETE`. Idempotent: `false` for an unknown id.
    pub fn close_session(&self, id: &SessionId) -> bool {
        self.inner.close_session(id)
    }

    pub fn stats(&self) -> MonitorStats {
        self.inner.stats()
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<MonitorEvent> {
        self.inner.subscribe()
    }
}

/// Creates the tap (given to the program pipeline) and the handle (given to the server) of one
/// monitor. The monitor pipeline and its thread are only built when the first viewer arrives.
pub(crate) fn create(
    cfg: &MonitorConfig,
    format: &crate::format::ProgramFormat,
) -> (MonitorTap, MonitorHandle) {
    let shared = Arc::new(tap::TapShared::new());
    let tap = MonitorTap::new(cfg, shared.clone());
    if !cfg.enabled {
        let handle = MonitorHandle::fake(FakeBehavior::Unavailable {
            error: MonitorError::Disabled,
            max_viewers: cfg.max_viewers,
        });
        return (tap, handle);
    }
    let sh = actor::Shared::new(cfg.clone(), *format, shared);
    let handle = MonitorHandle {
        inner: Arc::new(backend::RealBackend::new(sh)),
    };
    (tap, handle)
}

#[cfg(test)]
mod tests;
