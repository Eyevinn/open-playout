//! The program -> monitor tap (M4.md D2).
//!
//! Contract (tested): `offer_*` never blocks more than 100 us, never fails, never panics into the
//! caller, and costs one relaxed atomic load while no viewer is connected. It hands a ref-counted
//! (shallow) copy of the raw frame, re-stamped onto the monitor pipeline's timeline, to the
//! monitor pipeline's bounded, leaky appsrc and counts drops. No lock taken here is ever held by
//! monitor code across an operation that can wait: the shared locks are only `try_`-locked.

use super::MonitorConfig;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, RwLock};

/// A forward PTS jump larger than this (or a backward one larger than [`BACK_JUMP`]) re-anchors the tap.
const FWD_JUMP: gst::ClockTime = gst::ClockTime::from_seconds(3);
const BACK_JUMP: gst::ClockTime = gst::ClockTime::from_seconds(1);

/// The monitor pipeline's two inputs plus the clock needed to map program time onto it.
pub(crate) struct TapSrcs {
    pub video: gst_app::AppSrc,
    pub audio: gst_app::AppSrc,
    pub clock: gst::Clock,
    pub base_time: gst::ClockTime,
    pub video_max_buffers: u64,
    pub audio_max_buffers: u64,
}

struct Anchor {
    gen: u64,
    /// Program PTS that maps to `r0`.
    base_pts: gst::ClockTime,
    /// Monitor pipeline running time of the first buffer after (re-)anchoring.
    r0: gst::ClockTime,
    max_pts: gst::ClockTime,
    /// Highest monitor timestamp handed out; a re-anchor never goes below it.
    last_out: gst::ClockTime,
    discont_v: bool,
    discont_a: bool,
}

/// State shared between the tap (program threads) and the monitor actor.
pub(crate) struct TapShared {
    /// Monitor wants frames (viewers > 0 and the pipeline is up).
    pub on: AtomicBool,
    /// Bumped by the monitor when it enables the tap: the next buffer re-anchors.
    pub gen: AtomicU64,
    pub srcs: RwLock<Option<TapSrcs>>,
    pub dropped_video: AtomicU64,
    pub dropped_audio: AtomicU64,
    pub enqueued_video: AtomicU64,
    pub enqueued_audio: AtomicU64,
    pub panics: AtomicU64,
    anchor: Mutex<Option<Anchor>>,
}

impl TapShared {
    pub(crate) fn new() -> Self {
        Self {
            on: AtomicBool::new(false),
            gen: AtomicU64::new(0),
            srcs: RwLock::new(None),
            dropped_video: AtomicU64::new(0),
            dropped_audio: AtomicU64::new(0),
            enqueued_video: AtomicU64::new(0),
            enqueued_audio: AtomicU64::new(0),
            panics: AtomicU64::new(0),
            anchor: Mutex::new(None),
        }
    }
}

#[derive(Clone)]
pub(crate) struct MonitorTap {
    pub(crate) shared: Arc<TapShared>,
    enabled: bool,
}

impl MonitorTap {
    pub(crate) fn new(cfg: &MonitorConfig, shared: Arc<TapShared>) -> Self {
        Self {
            shared,
            enabled: cfg.enabled,
        }
    }

    /// Raw I420 program frame, called after the program push succeeded.
    pub(crate) fn offer_video(&self, buf: &gst::Buffer) {
        self.offer(buf, true);
    }

    /// Raw F32 program audio buffer, called after the program push succeeded.
    pub(crate) fn offer_audio(&self, buf: &gst::Buffer) {
        self.offer(buf, false);
    }

    fn offer(&self, buf: &gst::Buffer, video: bool) {
        if !self.enabled || !self.shared.on.load(Relaxed) {
            return;
        }
        let r = catch_unwind(AssertUnwindSafe(|| self.offer_inner(buf, video)));
        if r.is_err() {
            // Never propagate into the program path; stop feeding the monitor until it re-enables.
            self.shared.panics.fetch_add(1, Relaxed);
            self.shared.on.store(false, Relaxed);
        }
    }

    fn drop_one(&self, video: bool) {
        let c = if video {
            &self.shared.dropped_video
        } else {
            &self.shared.dropped_audio
        };
        c.fetch_add(1, Relaxed);
    }

    fn offer_inner(&self, buf: &gst::Buffer, video: bool) {
        let Some(pts) = buf.pts() else {
            return;
        };
        // try_*: if the monitor is swapping its pipeline we drop instead of waiting.
        let Ok(srcs) = self.shared.srcs.try_read() else {
            self.drop_one(video);
            return;
        };
        let Some(s) = srcs.as_ref() else {
            return;
        };
        let (out, discont) = {
            let Ok(mut a) = self.shared.anchor.try_lock() else {
                self.drop_one(video);
                return;
            };
            let gen = self.shared.gen.load(Relaxed);
            let mut need = match a.as_ref() {
                None => true,
                Some(x) => x.gen != gen,
            };
            if let Some(x) = a.as_ref() {
                if !need && (pts + BACK_JUMP < x.max_pts || pts > x.max_pts + FWD_JUMP) {
                    // Program epoch change / seek: map the new position onto "now".
                    need = true;
                }
            }
            if need {
                let Some(now) = s.clock.time() else {
                    return;
                };
                let Some(mut r0) = now.checked_sub(s.base_time) else {
                    return;
                };
                if let Some(prev) = a.as_ref() {
                    if prev.gen == gen {
                        // Program epoch change: keep the monitor timeline monotonic.
                        r0 = r0.max(prev.last_out + gst::ClockTime::from_mseconds(1));
                    }
                }
                *a = Some(Anchor {
                    gen,
                    base_pts: pts,
                    r0,
                    max_pts: pts,
                    last_out: r0,
                    discont_v: true,
                    discont_a: true,
                });
            }
            let Some(x) = a.as_mut() else {
                return;
            };
            if pts > x.max_pts {
                x.max_pts = pts;
            }
            // r0 + (pts - base_pts), saturating at 0 for buffers slightly before the anchor.
            let out = if pts >= x.base_pts {
                x.r0 + (pts - x.base_pts)
            } else {
                x.r0.checked_sub(x.base_pts - pts)
                    .unwrap_or(gst::ClockTime::ZERO)
            };
            if out > x.last_out {
                x.last_out = out;
            }
            let flag = if video {
                &mut x.discont_v
            } else {
                &mut x.discont_a
            };
            let d = *flag;
            *flag = false;
            (out, d)
        };
        let (src, max) = if video {
            (&s.video, s.video_max_buffers)
        } else {
            (&s.audio, s.audio_max_buffers)
        };
        // Shallow copy: the memory stays shared with the program's buffer, only metadata is new.
        let mut nb = buf.copy();
        {
            let Some(b) = nb.get_mut() else {
                return;
            };
            b.set_pts(out);
            b.set_dts(gst::ClockTime::NONE);
            if discont {
                b.set_flags(gst::BufferFlags::DISCONT);
            }
        }
        // The appsrc is leaky (downstream): a full queue drops its oldest buffer, never blocks.
        let level: u64 = src.property("current-level-buffers");
        if level >= max {
            self.drop_one(video);
        }
        if src.push_buffer(nb).is_ok() {
            let c = if video {
                &self.shared.enqueued_video
            } else {
                &self.shared.enqueued_audio
            };
            c.fetch_add(1, Relaxed);
        }
    }
}
