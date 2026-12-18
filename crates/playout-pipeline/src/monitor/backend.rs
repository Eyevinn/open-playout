//! The real [`Backend`]: session negotiation (runs on the caller's tokio task, never on a program
//! thread) on top of the actor in `actor.rs` (topology, timeouts, restarts).

use super::actor::{Cmd, Phase, SessState, Session, Shared};
use super::sdp;
use super::*;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::Instant;

type Fut<T> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, MonitorError>> + Send>>;

pub(crate) struct RealBackend {
    sh: Arc<Shared>,
}

impl RealBackend {
    pub(crate) fn new(sh: Arc<Shared>) -> Self {
        Self { sh }
    }
}

impl Drop for RealBackend {
    fn drop(&mut self) {
        self.sh.shutdown();
    }
}

fn session(sh: &Shared, id: &SessionId) -> Option<Arc<Session>> {
    sh.sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .cloned()
}

fn webrtc_of(s: &Session) -> Option<gst::Element> {
    s.gst
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|v| v.webrtc.clone())
}

type Reply = tokio::sync::oneshot::Receiver<Result<Option<gst::Structure>, ()>>;

/// Emits a webrtcbin signal with a promise as its last argument; the reply arrives on the receiver.
/// (Synchronous on purpose: GLib values are not `Send` and must not live across an await.)
fn emit_with_promise(bin: &gst::Element, signal: &str, arg: &dyn ToValue) -> Reply {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let promise = gst::Promise::with_change_func(move |reply| {
        let _ = tx.send(match reply {
            Ok(s) => Ok(s.map(|s| s.to_owned())),
            Err(_) => Err(()),
        });
    });
    bin.emit_by_name::<()>(signal, &[arg, &promise]);
    rx
}

fn set_description(
    bin: &gst::Element,
    signal: &str,
    text: &str,
    kind: gst_webrtc::WebRTCSDPType,
) -> Result<Reply, MonitorError> {
    let desc = parse_desc(kind, text)?;
    Ok(emit_with_promise(bin, signal, &desc))
}

fn set_local_from_reply(bin: &gst::Element, reply: &gst::Structure) -> Result<Reply, MonitorError> {
    let answer = reply
        .get::<gst_webrtc::WebRTCSessionDescription>("answer")
        .map_err(|_| MonitorError::Internal("create-answer: no answer".into()))?;
    Ok(emit_with_promise(bin, "set-local-description", &answer))
}

async fn reply_of(rx: Reply) -> Result<Option<gst::Structure>, ()> {
    match tokio::time::timeout(Duration::from_secs(5), rx).await {
        Ok(Ok(r)) => r,
        _ => Err(()),
    }
}

fn parse_desc(
    kind: gst_webrtc::WebRTCSDPType,
    text: &str,
) -> Result<gst_webrtc::WebRTCSessionDescription, MonitorError> {
    let msg = gst_sdp::SDPMessage::parse_buffer(text.as_bytes())
        .map_err(|_| MonitorError::InvalidOffer("unparsable SDP".into()))?;
    Ok(gst_webrtc::WebRTCSessionDescription::new(kind, msg))
}

fn local_sdp(bin: &gst::Element) -> String {
    bin.property::<Option<gst_webrtc::WebRTCSessionDescription>>("local-description")
        .map(|d| d.sdp().to_string())
        .unwrap_or_default()
}

/// Waits for ICE gathering (or `max`). Fails with `GatherTimeout` when nothing usable was gathered:
/// SPIKE-M4.md: a failed TURN allocation (bad credentials, unreachable, wrong CA at the TLS shim)
/// is not an error for webrtcbin, gathering just completes with zero relay candidates.
async fn wait_gather(
    bin: &gst::Element,
    policy: IcePolicy,
    max: Duration,
) -> Result<String, MonitorError> {
    let start = Instant::now();
    let deadline = start + max;
    let mut saw_gathering = false;
    loop {
        let state = bin.property::<gst_webrtc::WebRTCICEGatheringState>("ice-gathering-state");
        saw_gathering |= state == gst_webrtc::WebRTCICEGatheringState::Gathering;
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if state == gst_webrtc::WebRTCICEGatheringState::Complete {
            // After an ICE restart the state can still read Complete from before: only trust it once
            // gathering was seen running, something usable exists, or a short grace has passed.
            let (total, relay) = sdp::count_candidates(&local_sdp(bin));
            let usable = match policy {
                IcePolicy::Relay => relay > 0,
                IcePolicy::All => total > 0,
            };
            if usable || saw_gathering || now.duration_since(start) >= Duration::from_millis(600) {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let sdp = local_sdp(bin);
    let (total, relay) = sdp::count_candidates(&sdp);
    let usable = match policy {
        IcePolicy::Relay => relay > 0,
        IcePolicy::All => total > 0,
    };
    if usable {
        Ok(sdp)
    } else {
        Err(MonitorError::GatherTimeout)
    }
}

async fn negotiate(
    sh: &Shared,
    s: &Session,
    webrtc: &gst::Element,
    remote_offer: &str,
) -> Result<String, MonitorError> {
    let rx = set_description(
        webrtc,
        "set-remote-description",
        remote_offer,
        gst_webrtc::WebRTCSDPType::Offer,
    )?;
    reply_of(rx)
        .await
        .map_err(|_| MonitorError::InvalidOffer("offer rejected by webrtcbin".into()))?;
    let rx = emit_with_promise(webrtc, "create-answer", &None::<gst::Structure>);
    let reply = reply_of(rx)
        .await
        .map_err(|_| MonitorError::Internal("create-answer failed".into()))?
        .ok_or_else(|| MonitorError::Internal("create-answer: empty reply".into()))?;
    let rx = set_local_from_reply(webrtc, &reply)?;
    reply_of(rx)
        .await
        .map_err(|_| MonitorError::Internal("set-local-description failed".into()))?;
    wait_gather(webrtc, s.policy, sh.cfg.gather_timeout).await
}

async fn create(
    sh: Arc<Shared>,
    offer: String,
    ice: SessionIce,
) -> Result<NewSession, MonitorError> {
    if !sh.cfg.enabled {
        return Err(MonitorError::Disabled);
    }
    // Server-side ICE URLs for webrtcbin. A url that cannot be used is dropped with a log (never
    // downgraded: `turns:` is refused by the builder, see sdp.rs); the log never has credentials.
    let mut urls = Vec::new();
    let mut turn_urls = 0;
    for srv in &ice.servers {
        for u in &srv.urls {
            match sdp::webrtcbin_ice_url(
                u,
                srv.username.as_deref(),
                srv.credential.as_ref().map(|c| c.expose()),
            ) {
                Ok((is_turn, url)) => {
                    turn_urls += is_turn as usize;
                    urls.push(url);
                }
                Err(e) => tracing::warn!(error = %e, "ice server url dropped"),
            }
        }
    }
    if ice.policy == IcePolicy::Relay && turn_urls == 0 {
        return Err(MonitorError::Internal(
            "relay policy without a usable TURN server".into(),
        ));
    }

    // Cap first: no GStreamer object exists for a rejected viewer.
    let id = SessionId(uuid::Uuid::new_v4().simple().to_string());
    let sess = {
        let mut map = sh.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= sh.cfg.max_viewers {
            return Err(MonitorError::Full {
                max: sh.cfg.max_viewers,
            });
        }
        let info = sdp::analyze_offer(&offer)?;
        let s = Arc::new(Session {
            id: id.clone(),
            created: Instant::now(),
            max_age: ice.max_age,
            policy: ice.policy,
            offer: Mutex::new(info.pruned.clone()),
            info,
            st: Mutex::new(SessState {
                phase: Phase::Connecting,
                since: Instant::now(),
                pair: None,
                connected_once: false,
            }),
            gst: Mutex::new(None),
            closing: AtomicBool::new(false),
            opened: AtomicBool::new(false),
            gate_open: Arc::new(AtomicBool::new(false)),
            rx: Arc::new(AtomicU64::new(0)),
            rx_seen: Mutex::new((0, Instant::now())),
        });
        map.insert(id.clone(), s.clone());
        s
    };

    let r = async {
        let tx = sh.ensure_actor()?;
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        tx.send(Cmd::Add {
            s: sess.clone(),
            urls,
            reply: rtx,
        })
        .map_err(|_| MonitorError::NotReady)?;
        tokio::time::timeout(Duration::from_secs(10), rrx)
            .await
            .map_err(|_| MonitorError::NotReady)?
            .map_err(|_| MonitorError::NotReady)??;
        let webrtc = webrtc_of(&sess).ok_or(MonitorError::NotReady)?;
        let remote = sess.offer.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let answer = negotiate(&sh, &sess, &webrtc, &remote).await?;
        Ok::<String, MonitorError>(answer)
    }
    .await;
    match r {
        Ok(answer_sdp) => {
            sess.opened.store(true, Relaxed);
            sh.emit(MonitorEvent::Opened { id: id.clone() });
            Ok(NewSession { id, answer_sdp })
        }
        Err(e) => {
            let reason = if e == MonitorError::GatherTimeout {
                CloseReason::IceFailed
            } else {
                CloseReason::PipelineError
            };
            sh.close(&id, reason);
            Err(e)
        }
    }
}

/// Message of the `MonitorError::Internal` returned by `ice_restart` (webrtcbin 1.28.7 cannot
/// answer an ICE restart: it keeps its credentials and announces no new candidates).
pub const ICE_RESTART_UNSUPPORTED: &str = "ice_restart_unsupported";

impl Backend for RealBackend {
    fn create_session(&self, offer_sdp: String, ice: SessionIce) -> Fut<NewSession> {
        Box::pin(create(self.sh.clone(), offer_sdp, ice))
    }

    fn add_remote_candidate(
        &self,
        id: &SessionId,
        mline_index: u32,
        candidate: &str,
    ) -> Result<(), MonitorError> {
        let s = session(&self.sh, id).ok_or(MonitorError::UnknownSession)?;
        let webrtc = webrtc_of(&s).ok_or(MonitorError::UnknownSession)?;
        let c = candidate.trim();
        if c.is_empty() {
            // End-of-candidates: webrtcbin needs no signal for it.
            return Ok(());
        }
        let c = c.strip_prefix("a=").unwrap_or(c);
        let c = if c.starts_with("candidate:") {
            c.to_string()
        } else {
            format!("candidate:{c}")
        };
        if !c.contains(" typ ") {
            return Err(MonitorError::InvalidOffer("malformed ICE candidate".into()));
        }
        webrtc.emit_by_name::<()>("add-ice-candidate", &[&mline_index, &c.as_str()]);
        Ok(())
    }

    fn ice_restart(
        &self,
        id: &SessionId,
        _new_ufrag: String,
        _new_pwd: String,
    ) -> Fut<IceRestartAnswer> {
        let known = session(&self.sh, id).is_some();
        Box::pin(async move {
            Err(if known {
                MonitorError::Internal(ICE_RESTART_UNSUPPORTED.into())
            } else {
                MonitorError::UnknownSession
            })
        })
    }

    fn close_session(&self, id: &SessionId) -> bool {
        self.sh.close(id, CloseReason::Deleted)
    }

    fn stats(&self) -> MonitorStats {
        let map = self.sh.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let sessions = map
            .values()
            .map(|s| {
                let st = s.st.lock().unwrap_or_else(|e| e.into_inner());
                SessionStats {
                    id: s.id.clone(),
                    state: match (s.closing.load(Relaxed), st.phase) {
                        (true, _) => "closing",
                        (_, Phase::Connecting) => "connecting",
                        (_, Phase::Connected) => "connected",
                        (_, Phase::Disconnected) => "disconnected",
                    }
                    .to_string(),
                    selected_pair: st.pair.clone(),
                    age_s: s.created.elapsed().as_secs(),
                }
            })
            .collect::<Vec<_>>();
        MonitorStats {
            enabled: self.sh.cfg.enabled,
            viewers: sessions.len(),
            capacity: self.sh.cfg.max_viewers,
            dropped_video: self.sh.tap.dropped_video.load(Relaxed),
            dropped_audio: self.sh.tap.dropped_audio.load(Relaxed),
            restarts: self.sh.restarts.load(Relaxed),
            sessions,
            recent_closed: self
                .sh
                .closed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(id, reason, age, at)| ClosedSession {
                    id: id.clone(),
                    reason: *reason,
                    age_s: age.as_secs(),
                    ago_s: at.elapsed().as_secs(),
                })
                .collect(),
        }
    }

    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<MonitorEvent> {
        self.sh.events.subscribe()
    }
}
