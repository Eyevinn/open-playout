//! Broadcast status exposed to the control API (current item, position, fill counters).

use gstreamer as gst;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayState {
    /// Output pipeline is connecting / first clip is preparing.
    Starting,
    /// A clip is on air.
    Playing,
    /// No clip on air; black + silence is being sent.
    Filling,
    /// Source exhausted and EOS sent downstream.
    Finished,
    /// Engine stopped.
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputState {
    Connecting,
    Up,
    /// Output failed; supervisor is reconnecting.
    Reconnecting,
    Down,
}

#[derive(Debug, Clone)]
pub struct CurrentItem {
    pub uri: String,
    /// 0-based index of the clip in play order (loop iterations count separately).
    pub sequence: u64,
    /// Position within the clip (video frames emitted from the clip).
    pub position: gst::ClockTime,
    pub duration: Option<gst::ClockTime>,
}

#[derive(Debug, Clone)]
pub struct PlayoutStatus {
    pub state: PlayState,
    pub output: OutputState,
    pub current: Option<CurrentItem>,
    /// Program running time of the next video frame slot.
    pub program_position: gst::ClockTime,
    pub clips_started: u64,
    pub clips_completed: u64,
    pub clips_failed: u64,
    pub fill_video_frames: u64,
    pub fill_audio_chunks: u64,
    /// Number of distinct underflow episodes (data expected but queue empty).
    pub underflows: u64,
    pub output_restarts: u64,
    pub last_error: Option<String>,
}

impl Default for PlayoutStatus {
    fn default() -> Self {
        Self {
            state: PlayState::Starting,
            output: OutputState::Connecting,
            current: None,
            program_position: gst::ClockTime::ZERO,
            clips_started: 0,
            clips_completed: 0,
            clips_failed: 0,
            fill_video_frames: 0,
            fill_audio_chunks: 0,
            underflows: 0,
            output_restarts: 0,
            last_error: None,
        }
    }
}

#[derive(Clone, Default)]
pub struct StatusHandle(Arc<Mutex<PlayoutStatus>>);

impl StatusHandle {
    pub fn snapshot(&self) -> PlayoutStatus {
        self.0.lock().unwrap().clone()
    }

    pub(crate) fn update(&self, f: impl FnOnce(&mut PlayoutStatus)) {
        f(&mut self.0.lock().unwrap());
    }
}
