//! GStreamer-free scripted monitor for `playout-server` handler tests.

use super::*;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Instant;

/// How a fake [`MonitorHandle`] behaves.
#[derive(Clone, Debug)]
pub enum FakeBehavior {
    /// `create_session` succeeds with this answer until `max_viewers` sessions exist
    /// (then `Full`). The session id is `fake-<n>`.
    Accept {
        answer_sdp: String,
        ice_restart_sdpfrag: String,
        max_viewers: usize,
    },
    /// Every `create_session` fails with this error (also used by the Phase 0 stub).
    Unavailable {
        error: MonitorError,
        max_viewers: usize,
    },
}

impl FakeBehavior {
    /// Accepts viewers with a syntactically valid dummy answer.
    pub fn accept(max_viewers: usize) -> Self {
        FakeBehavior::Accept {
            answer_sdp: "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n".into(),
            ice_restart_sdpfrag: "a=ice-ufrag:new\r\na=ice-pwd:newnewnewnewnewnewnew\r\n".into(),
            max_viewers,
        }
    }
}

/// A call recorded by a fake handle. Credentials are never recorded, only their presence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FakeCall {
    Create {
        offer_len: usize,
        policy: IcePolicy,
        servers: usize,
        has_credentials: bool,
        max_age: Option<Duration>,
    },
    Candidate {
        id: SessionId,
        mline_index: u32,
        candidate: String,
    },
    IceRestart {
        id: SessionId,
    },
    Close {
        id: SessionId,
    },
}

pub(crate) struct FakeBackend {
    behavior: FakeBehavior,
    state: Mutex<State>,
    events: tokio::sync::broadcast::Sender<MonitorEvent>,
}

#[derive(Default)]
struct State {
    next: u64,
    sessions: BTreeMap<String, Instant>,
    calls: Vec<FakeCall>,
}

impl FakeBackend {
    pub(crate) fn new(behavior: FakeBehavior) -> Self {
        Self {
            behavior,
            state: Mutex::default(),
            events: tokio::sync::broadcast::channel(64).0,
        }
    }
    fn max(&self) -> usize {
        match &self.behavior {
            FakeBehavior::Accept { max_viewers, .. }
            | FakeBehavior::Unavailable { max_viewers, .. } => *max_viewers,
        }
    }
}

type Fut<T> = Pin<Box<dyn Future<Output = Result<T, MonitorError>> + Send>>;

impl Backend for FakeBackend {
    fn create_session(&self, offer_sdp: String, ice: SessionIce) -> Fut<NewSession> {
        let mut st = self.state.lock().unwrap();
        st.calls.push(FakeCall::Create {
            offer_len: offer_sdp.len(),
            policy: ice.policy,
            servers: ice.servers.len(),
            has_credentials: ice.servers.iter().any(|s| s.credential.is_some()),
            max_age: ice.max_age,
        });
        let res = match &self.behavior {
            FakeBehavior::Unavailable { error, .. } => Err(error.clone()),
            FakeBehavior::Accept {
                answer_sdp,
                max_viewers,
                ..
            } => {
                if st.sessions.len() >= *max_viewers {
                    Err(MonitorError::Full { max: *max_viewers })
                } else {
                    st.next += 1;
                    let id = format!("fake-{}", st.next);
                    st.sessions.insert(id.clone(), Instant::now());
                    let _ = self.events.send(MonitorEvent::Opened {
                        id: SessionId(id.clone()),
                    });
                    Ok(NewSession {
                        id: SessionId(id),
                        answer_sdp: answer_sdp.clone(),
                    })
                }
            }
        };
        Box::pin(async move { res })
    }

    fn add_remote_candidate(
        &self,
        id: &SessionId,
        mline_index: u32,
        candidate: &str,
    ) -> Result<(), MonitorError> {
        let mut st = self.state.lock().unwrap();
        st.calls.push(FakeCall::Candidate {
            id: id.clone(),
            mline_index,
            candidate: candidate.to_string(),
        });
        if st.sessions.contains_key(&id.0) {
            Ok(())
        } else {
            Err(MonitorError::UnknownSession)
        }
    }

    fn ice_restart(&self, id: &SessionId, _ufrag: String, _pwd: String) -> Fut<IceRestartAnswer> {
        let mut st = self.state.lock().unwrap();
        st.calls.push(FakeCall::IceRestart { id: id.clone() });
        let res = match (&self.behavior, st.sessions.contains_key(&id.0)) {
            (
                FakeBehavior::Accept {
                    ice_restart_sdpfrag,
                    ..
                },
                true,
            ) => Ok(IceRestartAnswer {
                sdpfrag: ice_restart_sdpfrag.clone(),
            }),
            _ => Err(MonitorError::UnknownSession),
        };
        Box::pin(async move { res })
    }

    fn close_session(&self, id: &SessionId) -> bool {
        let mut st = self.state.lock().unwrap();
        st.calls.push(FakeCall::Close { id: id.clone() });
        let removed = st.sessions.remove(&id.0).is_some();
        if removed {
            let _ = self.events.send(MonitorEvent::Closed {
                id: id.clone(),
                reason: CloseReason::Deleted,
            });
        }
        removed
    }

    fn stats(&self) -> MonitorStats {
        let st = self.state.lock().unwrap();
        MonitorStats {
            enabled: !matches!(
                &self.behavior,
                FakeBehavior::Unavailable {
                    error: MonitorError::Disabled,
                    ..
                }
            ),
            viewers: st.sessions.len(),
            capacity: self.max(),
            sessions: st
                .sessions
                .iter()
                .map(|(id, t)| SessionStats {
                    id: SessionId(id.clone()),
                    state: "connecting".into(),
                    selected_pair: None,
                    age_s: t.elapsed().as_secs(),
                })
                .collect(),
            ..Default::default()
        }
    }

    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<MonitorEvent> {
        self.events.subscribe()
    }

    fn fake_calls(&self) -> Vec<FakeCall> {
        self.state.lock().unwrap().calls.clone()
    }
}
