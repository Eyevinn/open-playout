//! The playout engine: feeds the persistent program pipeline from clip decoders.
//!
//! One thread, clock driven. Output slots (video frames at the program frame rate, audio
//! chunks of 1024 samples) are numbered; slot `n` gets PTS `n * frame_duration`. Each
//! slot is filled from the on-air clip when data is available, otherwise with black /
//! silence. Because every emitted slot takes the next position on the grid, timestamps
//! are strictly monotonic across clips, loop iterations, fills and output restarts; the
//! running offset of a clip is simply the grid position at which it began.
//!
//! Slots are emitted up to `lead` ahead of the pipeline clock, so an underflow decision is
//! taken close to real time. The next clip is opened on a worker thread (probe, validate,
//! preroll) before the current one ends, so transitions are gapless; a clip that is not
//! ready in time is covered with fill.
//!
//! A/V alignment at clip boundaries: a clip ends when its shorter stream ends; the longer
//! one is truncated at that point (like `-shortest`). A clip without audio plays silence
//! (and vice versa black), neither counted as fill.

use crate::clip::{ClipDecoder, ClipError, ClipSpec, QueueSizes};
use crate::format::{ProgramFormat, AUDIO_CHUNK_SAMPLES};
use crate::program::{ProgramConfig, ProgramPipeline};
use crate::status::{CurrentItem, EventKind, PlayState, PlayoutStatus, StatusHandle};
use anyhow::Result;
use gstreamer as gst;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Fill (black / silence) is only committed for slots at most this far ahead of the
/// clock, so a clip that is about to deliver is not pre-empted by fill.
const FILL_MARGIN: gst::ClockTime = gst::ClockTime::from_mseconds(100);

/// Everything a clip opener needs; handed to [`ClipOpen::open`] on the clip-open thread.
pub struct OpenCtx {
    pub format: ProgramFormat,
    pub queues: QueueSizes,
    /// For clip implementations that report fill / retries / failed segments.
    pub status: StatusHandle,
}

/// Deferred clip construction; runs on a worker thread so it may block (resolve, fetch,
/// pre-roll) without delaying the on-air clip.
pub type OpenFn = Box<dyn FnOnce(&OpenCtx) -> Result<ClipDecoder, ClipError> + Send>;

pub struct ClipOpen {
    /// Human readable label for logs / status (never a URL with credentials).
    pub label: String,
    pub item_id: Option<String>,
    /// Index in the playlist, if any.
    pub index: Option<usize>,
    pub open: OpenFn,
}

/// What a [`ClipSource`] hands to the engine.
pub enum NextClip {
    /// A file / URI clip opened with `uridecodebin3` (M1).
    Spec(ClipSpec),
    /// A clip built by the source itself (segment clips, lazily resolved playlist items).
    Open(ClipOpen),
}

impl From<ClipSpec> for NextClip {
    fn from(s: ClipSpec) -> Self {
        NextClip::Spec(s)
    }
}

/// Supplies clips in play order. [`SingleFile`] (M1), [`crate::SegmentClip`] and
/// [`crate::PlaylistSource`] (M2) implement it. `next_clip` must not block: anything slow
/// belongs in the returned [`ClipOpen`].
pub trait ClipSource: Send + 'static {
    /// Next clip to play, or None when the programme is over.
    fn next_clip(&mut self) -> Option<NextClip>;

    /// The engine opens the next clip at least this long before the current one ends
    /// (the larger of this and `PlayoutConfig::preload_lead` applies).
    fn preload_lead(&self) -> Option<Duration> {
        None
    }
}

/// One clip, optionally looping forever.
pub struct SingleFile {
    spec: ClipSpec,
    looping: bool,
    served: bool,
}

impl SingleFile {
    pub fn new(spec: ClipSpec, looping: bool) -> Self {
        Self {
            spec,
            looping,
            served: false,
        }
    }
}

impl ClipSource for SingleFile {
    fn next_clip(&mut self) -> Option<NextClip> {
        if self.served && !self.looping {
            return None;
        }
        self.served = true;
        Some(self.spec.clone().into())
    }
}

#[derive(Debug, Clone)]
pub struct PlayoutConfig {
    pub program: ProgramConfig,
    pub queues: QueueSizes,
    /// How far ahead of the pipeline clock output slots are emitted.
    pub lead: Duration,
    /// Start opening the next clip this long before the current one ends.
    pub preload_lead: Duration,
    /// Fill duration after a failed clip before the next one is attempted.
    pub failure_fill: Duration,
    /// A clip that has produced no data this long after becoming current is failed.
    pub clip_start_timeout: Duration,
}

impl PlayoutConfig {
    pub fn new(program: ProgramConfig) -> Self {
        Self {
            program,
            queues: QueueSizes::default(),
            lead: Duration::from_millis(500),
            preload_lead: Duration::from_secs(5),
            failure_fill: Duration::from_secs(1),
            clip_start_timeout: Duration::from_secs(10),
        }
    }
}

/// Handle to a running playout.
pub struct Playout {
    status: StatusHandle,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Playout {
    pub fn start(cfg: PlayoutConfig, source: impl ClipSource) -> Result<Self> {
        gstreamer::init()?;
        let status = StatusHandle::default();
        let program = Arc::new(ProgramPipeline::new(&cfg.program, status.clone())?);
        let stop = Arc::new(AtomicBool::new(false));
        let mut engine = Engine::new(
            cfg,
            program.clone(),
            status.clone(),
            Box::new(source),
            stop.clone(),
        );
        program.start();
        let thread = std::thread::Builder::new()
            .name("playout-engine".into())
            .spawn(move || {
                engine.run();
                program.shutdown();
            })?;
        Ok(Self {
            status,
            stop,
            thread: Some(thread),
        })
    }

    /// Current broadcast status (item on air, position, fill counters).
    pub fn status(&self) -> PlayoutStatus {
        self.status.snapshot()
    }

    pub fn status_handle(&self) -> StatusHandle {
        self.status.clone()
    }

    /// True once the engine has stopped (source exhausted or `stop()` called).
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Requests a graceful stop: EOS is sent through the pipeline before shutdown.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    /// Blocks until the engine has finished; returns the final status.
    pub fn wait(mut self) -> PlayoutStatus {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.status.snapshot()
    }
}

impl Drop for Playout {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ---------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    /// Stream has data from the clip.
    Live,
    /// Clip has no such stream: play black / silence (not counted as fill).
    Silent,
    /// Stream finished; cursor position at which it ended.
    Done(gst::ClockTime),
}

/// Identity of a clip for logs and status.
#[derive(Clone)]
struct ClipMeta {
    label: String,
    item_id: Option<String>,
    index: Option<usize>,
}

struct Active {
    dec: ClipDecoder,
    meta: ClipMeta,
    v: St,
    a: St,
    a_buf: Vec<u8>,
    frames_out: u64,
    ready: bool,
    began: Instant,
}

enum Slot {
    /// No clip; waiting for the next one (or finished).
    None,
    /// Last clip failed; fill until the given program running time.
    Failed {
        until: gst::ClockTime,
    },
    Clip(Box<Active>),
}

struct Preload {
    handle: std::thread::JoinHandle<Result<ClipDecoder, ClipError>>,
    meta: ClipMeta,
}

struct Engine {
    cfg: PlayoutConfig,
    fmt: ProgramFormat,
    program: Arc<ProgramPipeline>,
    status: StatusHandle,
    source: Box<dyn ClipSource>,
    stop: Arc<AtomicBool>,

    preload_lead: Duration,
    cur: Slot,
    next: Option<Preload>,
    source_exhausted: bool,
    sequence: u64,

    started: bool,
    epoch: u64,
    v_n: u64,
    a_samples: u64,
    v_underflow: bool,
    a_underflow: bool,
    last_backlog_warn: Option<Instant>,
    black: gst::Buffer,
    silence: gst::Buffer,
}

impl Engine {
    fn new(
        cfg: PlayoutConfig,
        program: Arc<ProgramPipeline>,
        status: StatusHandle,
        source: Box<dyn ClipSource>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        let fmt = cfg.program.format;
        let preload_lead = cfg
            .preload_lead
            .max(source.preload_lead().unwrap_or_default());
        Self {
            preload_lead,
            fmt,
            black: fmt.black_frame(),
            silence: fmt.silence_chunk(),
            cfg,
            program,
            status,
            source,
            stop,
            cur: Slot::None,
            next: None,
            source_exhausted: false,
            sequence: 0,
            started: false,
            epoch: 0,
            v_n: 0,
            a_samples: 0,
            v_underflow: false,
            a_underflow: false,
            last_backlog_warn: None,
        }
    }

    fn run(&mut self) {
        tracing::info!(format = %self.fmt, "playout engine started");
        let finished = loop {
            if self.stop.load(Ordering::Acquire) {
                tracing::info!("stop requested");
                break false;
            }
            self.housekeeping();
            if let Some(now) = self.program.running_time() {
                if self.program.epoch() != self.epoch {
                    // Output (re)started: running time restarts at zero.
                    self.epoch = self.program.epoch();
                    self.started = false;
                }
                if !self.started {
                    self.check_ready();
                    if self.first_clip_resolved() {
                        self.init_cursors(now);
                    }
                }
                if self.started {
                    self.tick(now);
                    if self.is_finished_playing() {
                        break true;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        // Graceful end: EOS through encoders and muxer so the TS is complete.
        let drained = self.program.drain(self.cfg.lead + Duration::from_secs(5));
        if !drained {
            tracing::warn!("EOS did not reach the output sink before timeout");
        }
        self.cur = Slot::None;
        self.status.update(|s| {
            s.state = if finished {
                PlayState::Finished
            } else {
                PlayState::Stopped
            };
            s.current = None;
        });
        tracing::info!("playout engine stopped");
    }

    /// The first clip is decoding with data buffered (or has failed / there is none), so
    /// the timeline can start without opening with fill.
    fn first_clip_resolved(&self) -> bool {
        match &self.cur {
            Slot::Clip(c) => c.ready,
            Slot::Failed { .. } => true,
            Slot::None => self.source_exhausted,
        }
    }

    fn is_finished_playing(&self) -> bool {
        matches!(self.cur, Slot::None) && self.next.is_none() && self.source_exhausted
    }

    fn init_cursors(&mut self, now: gst::ClockTime) {
        let fd = self.fmt.frame_duration().nseconds().max(1);
        self.v_n = now.nseconds().div_ceil(fd);
        self.a_samples = (now.nseconds() * self.fmt.sample_rate as u64)
            .div_ceil(1_000_000_000 * AUDIO_CHUNK_SAMPLES)
            * AUDIO_CHUNK_SAMPLES;
        self.started = true;
    }

    // ---- clip lifecycle ---------------------------------------------------------

    fn housekeeping(&mut self) {
        // Surface decoder errors of the on-air clip.
        if let Slot::Clip(c) = &self.cur {
            if let Some(e) = c.dec.poll_error() {
                let meta = c.meta.clone();
                self.fail_clip(&meta, e, None, false);
            }
        }
        self.adopt_next();
        if let Slot::Failed { until } = self.cur {
            if self.program.running_time().is_some_and(|n| n >= until) {
                self.cur = Slot::None;
            }
        }
        // Start opening the next clip when due.
        if self.next.is_none() && !self.source_exhausted && self.preload_due() {
            match self.source.next_clip() {
                None => self.source_exhausted = true,
                Some(next) => {
                    let (meta, open): (ClipMeta, OpenFn) = match next {
                        NextClip::Spec(spec) => (
                            ClipMeta {
                                label: spec.uri.clone(),
                                item_id: None,
                                index: None,
                            },
                            Box::new(move |c: &OpenCtx| {
                                ClipDecoder::open(spec, &c.format, c.queues)
                            }),
                        ),
                        NextClip::Open(o) => (
                            ClipMeta {
                                label: o.label,
                                item_id: o.item_id,
                                index: o.index,
                            },
                            o.open,
                        ),
                    };
                    tracing::info!(clip = %meta.label, "preloading clip");
                    let ctx = OpenCtx {
                        format: self.fmt,
                        queues: self.cfg.queues,
                        status: self.status.clone(),
                    };
                    let handle = std::thread::Builder::new()
                        .name("clip-open".into())
                        .spawn(move || open(&ctx))
                        .expect("spawn clip-open");
                    self.next = Some(Preload { handle, meta });
                }
            }
        }
    }

    /// Takes a finished preload as the on-air clip when none is on air.
    fn adopt_next(&mut self) {
        if !matches!(self.cur, Slot::None) {
            return;
        }
        if self.next.as_ref().is_some_and(|p| p.handle.is_finished()) {
            let p = self.next.take().unwrap();
            match p.handle.join() {
                Ok(Ok(dec)) => self.begin_clip(dec, p.meta),
                Ok(Err(e)) => {
                    let (fallback, skipped) = match &e {
                        ClipError::Resolve { fallback, .. } => (Some(*fallback), true),
                        _ => (None, false),
                    };
                    self.fail_clip(&p.meta, e.to_string(), fallback, skipped);
                }
                Err(_) => {
                    self.fail_clip(&p.meta, "clip open thread panicked".into(), None, false);
                }
            }
        }
    }

    fn preload_due(&self) -> bool {
        match &self.cur {
            Slot::None | Slot::Failed { .. } => true,
            Slot::Clip(c) => {
                if c.dec.decode_finished() {
                    return true;
                }
                match c.dec.duration() {
                    Some(d) => {
                        let pos = self.fmt.video_pts(c.frames_out);
                        d.saturating_sub(pos)
                            <= gst::ClockTime::from_nseconds(self.preload_lead.as_nanos() as u64)
                    }
                    None => false,
                }
            }
        }
    }

    fn begin_clip(&mut self, dec: ClipDecoder, meta: ClipMeta) {
        self.sequence += 1;
        let sequence = self.sequence;
        tracing::info!(clip = %meta.label, sequence, "clip on air");
        let v = if dec.video.is_some() {
            St::Live
        } else {
            St::Silent
        };
        let a = if dec.audio.is_some() {
            St::Live
        } else {
            St::Silent
        };
        let duration = dec.duration();
        let uri = meta.label.clone();
        let (item_id, playlist_index) = (meta.item_id.clone(), meta.index);
        self.status.push_event(
            EventKind::ClipStarted,
            item_id.clone(),
            format!("{uri} on air"),
        );
        self.cur = Slot::Clip(Box::new(Active {
            dec,
            meta,
            v,
            a,
            a_buf: Vec::new(),
            frames_out: 0,
            ready: false,
            began: Instant::now(),
        }));
        self.status.update(|s| {
            s.clips_started += 1;
            s.current = Some(CurrentItem {
                uri,
                item_id,
                playlist_index,
                sequence,
                position: gst::ClockTime::ZERO,
                duration,
            });
        });
    }

    /// The clip cannot be played: cover its slot with black/silence for `fallback`
    /// (default `failure_fill`) on the program PTS grid, and carry on with the next one.
    fn fail_clip(
        &mut self,
        meta: &ClipMeta,
        err: String,
        fallback: Option<Duration>,
        skipped: bool,
    ) {
        let label = &meta.label;
        if skipped {
            tracing::error!(clip = %label, error = %err, "playlist item skipped; filling with black and silence");
        } else {
            tracing::error!(clip = %label, error = %err, "clip failed; filling with black and silence");
        }
        let fill = fallback.unwrap_or(self.cfg.failure_fill);
        // Measured from the next free slot of the grid, so the fill is a whole number of
        // frames starting exactly where the failed clip would have begun.
        let base = if self.started {
            self.fmt.video_pts(self.v_n)
        } else {
            self.program.running_time().unwrap_or_default()
        };
        let until = base + gst::ClockTime::from_nseconds(fill.as_nanos() as u64);
        self.cur = Slot::Failed { until };
        self.status.update(|s| {
            if skipped {
                s.items_skipped += 1;
            } else {
                s.clips_failed += 1;
            }
            s.last_error = Some(format!("{label}: {err}"));
            s.current = None;
        });
        self.status.push_event(
            if skipped {
                EventKind::ItemSkipped
            } else {
                EventKind::ClipFailed
            },
            meta.item_id.clone(),
            err,
        );
    }

    fn complete_if_done(&mut self) {
        if let Slot::Clip(c) = &self.cur {
            if matches!(c.v, St::Done(_)) && matches!(c.a, St::Done(_)) {
                tracing::info!(uri = %c.dec.spec.uri, frames = c.frames_out, "clip completed");
                self.cur = Slot::None;
                self.status.update(|s| {
                    s.clips_completed += 1;
                    s.current = None;
                });
            }
        }
    }

    // ---- slot emission ----------------------------------------------------------

    fn tick(&mut self, now: gst::ClockTime) {
        let lead = gst::ClockTime::from_nseconds(self.cfg.lead.as_nanos() as u64);
        let horizon = now + lead;

        // Fell far behind (engine stall)? Resynchronise instead of bursting stale slots.
        if self.fmt.video_pts(self.v_n) + gst::ClockTime::from_seconds(2) < now {
            tracing::warn!("program timeline fell behind the clock; resynchronising");
            self.init_cursors(now);
        }
        if self.program.video_backlog_bytes() > 128 * 1024 * 1024
            && self
                .last_backlog_warn
                .is_none_or(|t| t.elapsed() > Duration::from_secs(5))
        {
            self.last_backlog_warn = Some(Instant::now());
            tracing::warn!("program input backlog is large; output is not keeping up");
        }

        self.check_ready();
        while self.fmt.video_pts(self.v_n) <= horizon {
            if !self.emit_video(now) {
                break;
            }
            self.advance();
        }
        while self.fmt.audio_pts(self.a_samples) <= horizon {
            if !self.emit_audio(now) {
                break;
            }
            self.advance();
        }
        self.advance();

        let pos = self.fmt.video_pts(self.v_n);
        let (state, cur_pos) = match &self.cur {
            Slot::Clip(c) if c.ready => {
                (PlayState::Playing, Some(self.fmt.video_pts(c.frames_out)))
            }
            _ => (PlayState::Filling, None),
        };
        self.status.update(|s| {
            s.program_position = pos;
            s.state = state;
            if let (Some(p), Some(cur)) = (cur_pos, s.current.as_mut()) {
                cur.position = p;
            }
        });
    }

    /// Bookkeeping after a slot: clip completion, hand-over to the preloaded next clip.
    fn advance(&mut self) {
        if let Slot::Failed { until } = self.cur {
            if self.fmt.video_pts(self.v_n) >= until {
                self.cur = Slot::None;
            }
        }
        self.complete_if_done();
        self.adopt_next();
        self.check_ready();
    }

    /// A clip becomes ready once each of its streams has a buffer (or has ended).
    fn check_ready(&mut self) {
        let mut timed_out = None;
        if let Slot::Clip(c) = &mut self.cur {
            if !c.ready {
                // Start only once a little data is buffered, so the first burst of
                // slots (up to `lead`) cannot immediately underflow.
                let min_video = self.cfg.queues.video_frames.min(20);
                let min_audio = self.cfg.queues.audio_buffers.min(30);
                let ok = |q: &Option<Arc<crate::queue::BoundedQueue<gst::Buffer>>>, min: usize| {
                    q.as_ref().is_none_or(|q| q.len() >= min || q.is_closed())
                };
                if ok(&c.dec.video, min_video) && ok(&c.dec.audio, min_audio) {
                    c.ready = true;
                } else if c.began.elapsed() > self.cfg.clip_start_timeout {
                    timed_out = Some(c.meta.clone());
                }
            }
        }
        if let Some(meta) = timed_out {
            self.fail_clip(&meta, "no data within start timeout".into(), None, false);
        }
    }

    fn emit_video(&mut self, now: gst::ClockTime) -> bool {
        enum A {
            Data(gst::Buffer),
            Fill { underflow: bool },
            Black,
            Wait,
        }
        let cursor = self.fmt.video_pts(self.v_n);
        if self.is_finished_playing() {
            return false;
        }
        let action = match &mut self.cur {
            Slot::Clip(c) if c.ready => match c.v {
                St::Done(_) => A::Wait,
                St::Silent => match c.a {
                    St::Done(end) if cursor >= end => {
                        c.v = St::Done(cursor);
                        A::Wait
                    }
                    _ => A::Black,
                },
                St::Live => {
                    let q = c.dec.video.as_ref().unwrap();
                    if matches!(c.a, St::Done(end) if cursor >= end) {
                        // Audio ended first: truncate video here.
                        q.abort();
                        c.v = St::Done(cursor);
                        A::Wait
                    } else if let Some(b) = q.pop() {
                        c.frames_out += 1;
                        self.v_underflow = false;
                        A::Data(b)
                    } else if q.is_drained() {
                        c.v = St::Done(cursor);
                        A::Wait
                    } else {
                        A::Fill { underflow: true }
                    }
                }
            },
            // Clip not ready yet, failed, or none: cover with fill.
            _ => A::Fill { underflow: false },
        };
        let pts = self.fmt.video_pts(self.v_n);
        let dur = self.fmt.frame_duration();
        if matches!(action, A::Fill { .. }) && pts > now + FILL_MARGIN {
            // Not due yet: give the clip a chance to deliver before committing to fill.
            return false;
        }
        let (buf, filled) = match action {
            A::Wait => return false,
            A::Data(b) => (b, false),
            A::Black => (self.black.copy(), false),
            A::Fill { underflow } => {
                if underflow && !self.v_underflow {
                    tracing::warn!(position = %pts, "video underflow: inserting black");
                    self.status.update(|s| s.underflows += 1);
                }
                self.v_underflow = underflow;
                (self.black.copy(), true)
            }
        };
        let mut buf = buf;
        {
            let b = buf.make_mut();
            b.set_pts(pts);
            b.set_dts(gst::ClockTime::NONE);
            b.set_duration(dur);
        }
        if filled {
            self.status.update(|s| s.fill_video_frames += 1);
        }
        let _ = self.program.push_video(buf);
        self.v_n += 1;
        true
    }

    fn emit_audio(&mut self, now: gst::ClockTime) -> bool {
        enum A {
            Data(gst::Buffer),
            Fill { underflow: bool },
            Silent,
            Wait,
        }
        let chunk = self.fmt.audio_chunk_bytes();
        let cursor = self.fmt.audio_pts(self.a_samples);
        if self.is_finished_playing() {
            return false;
        }
        let action = match &mut self.cur {
            Slot::Clip(c) if c.ready => match c.a {
                St::Done(_) => A::Wait,
                St::Silent => match c.v {
                    St::Done(end) if cursor >= end => {
                        c.a = St::Done(cursor);
                        A::Wait
                    }
                    _ => A::Silent,
                },
                St::Live => {
                    let q = c.dec.audio.as_ref().unwrap();
                    if matches!(c.v, St::Done(end) if cursor >= end) {
                        q.abort();
                        c.a_buf.clear();
                        c.a = St::Done(cursor);
                        A::Wait
                    } else {
                        while c.a_buf.len() < chunk {
                            let Some(b) = q.pop() else { break };
                            let mapped = b.map_readable();
                            if let Ok(m) = &mapped {
                                c.a_buf.extend_from_slice(m.as_slice());
                            }
                        }
                        if c.a_buf.len() >= chunk {
                            self.a_underflow = false;
                            let rest = c.a_buf.split_off(chunk);
                            let data = std::mem::replace(&mut c.a_buf, rest);
                            A::Data(gst::Buffer::from_mut_slice(data))
                        } else if q.is_drained() {
                            if c.a_buf.is_empty() {
                                c.a = St::Done(cursor);
                                A::Wait
                            } else {
                                // Pad the tail to a whole chunk with silence.
                                let mut data = std::mem::take(&mut c.a_buf);
                                data.resize(chunk, 0);
                                A::Data(gst::Buffer::from_mut_slice(data))
                            }
                        } else {
                            A::Fill { underflow: true }
                        }
                    }
                }
            },
            _ => A::Fill { underflow: false },
        };
        let pts = self.fmt.audio_pts(self.a_samples);
        let dur = self.fmt.audio_pts(AUDIO_CHUNK_SAMPLES);
        if matches!(action, A::Fill { .. }) && pts > now + FILL_MARGIN {
            return false;
        }
        let (buf, filled) = match action {
            A::Wait => return false,
            A::Data(b) => (b, false),
            A::Silent => (self.silence.copy(), false),
            A::Fill { underflow } => {
                if underflow && !self.a_underflow {
                    tracing::warn!(position = %pts, "audio underflow: inserting silence");
                    self.status.update(|s| s.underflows += 1);
                }
                self.a_underflow = underflow;
                (self.silence.copy(), true)
            }
        };
        let mut buf = buf;
        {
            let b = buf.make_mut();
            b.set_pts(pts);
            b.set_dts(gst::ClockTime::NONE);
            b.set_duration(dur);
        }
        if filled {
            self.status.update(|s| s.fill_audio_chunks += 1);
        }
        let _ = self.program.push_audio(buf);
        self.a_samples += AUDIO_CHUNK_SAMPLES;
        true
    }
}
