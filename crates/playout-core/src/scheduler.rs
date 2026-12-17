//! Sequential playback scheduler: a pure, deterministic state machine (ADR 0001 §12).
//!
//! The scheduler never reads a clock, never does I/O and never spawns anything. The caller
//! owns the clock (monotonic nanoseconds on any origin) and feeds `(now_ns, Event)` pairs into
//! [`Scheduler::handle`]; the scheduler answers with an ordered list of [`Decision`]s that the
//! integration code (e.g. `PlaylistSource` plus the server) carries out. The same event sequence
//! always yields the same decisions.
//!
//! # Model
//! Playback is a sequence of *slots*. A slot is one occurrence of a playlist item; with a looping
//! playlist the slot sequence number `seq` keeps counting across loops while `index` wraps.
//!
//! ```text
//! Start(index) --> Resolve(slot 0) .. Resolved --> ItemStarted(0) .. ItemEnded(0)/ItemStarted(1) ..
//!                       ^ Resolve(slot n+1) is issued `preroll_lead_ns` before slot n+1 is due
//! ```
//!
//! * The first slot starts when it is resolved (the clock value of the `Resolved` event).
//! * Every later slot starts *exactly* at the previous slot's end (gapless, no drift): start and
//!   end times are computed from durations only, never from when ticks happen to arrive.
//!   Decisions carry these scheduled times in `at_ns`.
//! * Durations are the nominal timerange duration until the resolver reports the real one
//!   ([`ResolveOutcome::Ready`]).
//! * A slot that failed to resolve, or is still unresolved when it is due, is skipped
//!   ([`Decision::ItemSkipped`]) and its time is covered by a fallback fill
//!   ([`FillPolicy`], [`Decision::FillStarted`]) so the timeline keeps its shape. A resolved
//!   item with zero duration is skipped without fill.
//! * With `loop` the playlist restarts ([`Decision::Looped`]); otherwise the scheduler emits
//!   [`Decision::PlaylistEnded`] after the last slot. If a full pass consumes no time at all
//!   (all items skipped with zero fill) it stops with [`EndReason::Stalled`] rather than spin.
//! * `now_ns` must be non-decreasing; a smaller value is clamped to the last one seen.
//!
//! The pre-roll window ([`SchedulerConfig::preroll_lead_ns`], [`SchedulerConfig::max_lookahead`])
//! decides *when* `Resolve` is requested; short items simply cause several slots to be requested
//! at once.

use crate::edit::{EditRejection, EditRequest, FrozenHorizon};
use crate::grid::FrameRate;
use crate::scte35::{CueDecision, SpliceKind};
use crate::{OverrunPolicy, Playlist, PlaylistError, ResolvedWindow, WindowRequest};
use serde::Serialize;
use std::collections::BTreeMap;

/// What to put on air for a skipped (failed) item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillPolicy {
    /// Fill for the item's nominal duration (the timeline keeps its shape).
    NominalDuration,
    /// Fill for a fixed duration in ns. `Fixed(0)` means skip without any fill.
    Fixed(i64),
}

/// Global default for hard-timed items; a per-item `on_overrun` overrides it.
pub type HardTimePolicy = OverrunPolicy;

/// SCTE-35 settings of the scheduler (M3). `None` in [`SchedulerConfig::scte35`] = no cues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scte35Config {
    /// Send each cue this long before its splice point. Default 6 s; must be within 5..=8 s and
    /// strictly below the frozen horizon, so cues are only ever sent for frozen items.
    pub preroll_ns: i64,
}

impl Default for Scte35Config {
    fn default() -> Self {
        Self {
            preroll_ns: 6_000_000_000,
        }
    }
}

/// Scheduler tuning. All times are nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerConfig {
    /// Request resolution of a slot this long before it is due. Default 10 s.
    pub preroll_lead_ns: i64,
    /// Maximum number of slots beyond the current one that may be requested ahead. Default 2.
    pub max_lookahead: usize,
    /// Fallback fill for skipped items. Default [`FillPolicy::NominalDuration`].
    pub fill: FillPolicy,
    /// Frozen horizon used by [`Scheduler::editability`]. Default 10 s.
    pub horizon: FrozenHorizon,
    /// Program frame rate `(num, den)`; every `at_ns` in decisions is snapped to this grid. Default 25/1.
    pub frame_rate: FrameRate,
    /// Global hard-time overrun policy. Default [`OverrunPolicy::Cut`].
    pub hard_time: HardTimePolicy,
    /// Resolve at most this far beyond the playhead (live sliding window). Default 20 s.
    pub window_ahead_ns: i64,
    /// Request the next window when less than this remains ahead. Default 10 s.
    pub window_refill_ns: i64,
    /// Live start / resync position is `head - live_delay`. Default 6 s.
    pub live_delay_ns: i64,
    /// Starved longer than this: jump to `head - live_delay` when segments return. Default 4 s.
    pub live_resync_ns: i64,
    /// A take waits at most this long for the first frame before black fill. Default 3 s.
    pub take_timeout_ns: i64,
    /// SCTE-35 injection; `None` (default) disables cue derivation.
    pub scte35: Option<Scte35Config>,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            preroll_lead_ns: 10_000_000_000,
            max_lookahead: 2,
            fill: FillPolicy::NominalDuration,
            horizon: FrozenHorizon::default(),
            frame_rate: (25, 1),
            hard_time: OverrunPolicy::Cut,
            window_ahead_ns: 20_000_000_000,
            window_refill_ns: 10_000_000_000,
            live_delay_ns: 6_000_000_000,
            live_resync_ns: 4_000_000_000,
            take_timeout_ns: 3_000_000_000,
            scte35: None,
        }
    }
}

impl SchedulerConfig {
    /// Startup invariants: non-zero frame rate; SCTE-35 pre-roll within 5..=8 s and strictly below the
    /// frozen horizon; window refill not larger than the window. Returns a human-readable reason.
    pub fn validate(&self) -> Result<(), String> {
        if self.frame_rate.0 == 0 || self.frame_rate.1 == 0 {
            return Err("frame_rate must be non-zero".into());
        }
        if self.window_refill_ns > self.window_ahead_ns {
            return Err("window_refill must not exceed window_ahead".into());
        }
        if let Some(c) = self.scte35 {
            if !(5_000_000_000..=8_000_000_000).contains(&c.preroll_ns) {
                return Err("scte35 preroll must be within 5..=8 s".into());
            }
            if c.preroll_ns >= self.horizon.duration_ns {
                return Err("scte35 preroll must be below the frozen horizon".into());
            }
        }
        Ok(())
    }
}

/// Identifies one occurrence of a playlist item in the play order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SlotRef {
    /// Play-order sequence number, 0 for the first slot, counting across loops.
    pub seq: u64,
    /// Index into the playlist's items.
    pub index: usize,
    /// The item id.
    pub item_id: String,
}

/// Why a slot was skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum SkipReason {
    /// The resolver reported failure (message from the resolver; must not contain secrets).
    ResolveFailed(String),
    /// Still unresolved when the item was due; gapless playout cannot wait.
    NotReadyInTime,
    /// The item resolved to zero (or negative) duration.
    ZeroDuration,
    /// Jumped over by a take of a later item.
    Taken,
    /// Hard-timed item whose whole time span was already past when loaded (or policy `skip_next`).
    HardTimePassed,
}

/// Why the on-air item was cut or truncated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CutReason {
    /// Explicit take of another item.
    Take,
    /// Explicit cut.
    Cut,
    /// The next item is hard-timed and the on-air item overran it.
    HardTime,
    /// Edit with `take: true` cut to the first changed frozen item.
    EditTake,
}

/// Result of a [`WindowRequest`], reported via [`Event::WindowResolved`].
#[derive(Debug, Clone, PartialEq)]
pub enum WindowOutcome {
    /// Segments found (possibly none yet for a live flow).
    Ready(ResolvedWindow),
    /// Resolution failed (message must not contain secrets).
    Failed {
        /// Human-readable reason.
        reason: String,
    },
}

/// Why the playlist stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum EndReason {
    /// The last item finished (non-looping playlist).
    Completed,
    /// A full pass over the playlist consumed no time; stopping instead of spinning.
    Stalled,
}

/// Result of resolving a slot, reported by the resolver via [`Event::Resolved`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveOutcome {
    /// Resolved; `duration_ns` overrides the nominal duration if the real one differs.
    Ready {
        /// Actual playable duration, if known.
        duration_ns: Option<i64>,
    },
    /// Resolution failed.
    Failed {
        /// Human-readable reason.
        reason: String,
    },
}

/// Input to the state machine.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Begin playback at the given playlist item index (ignored unless idle).
    Start {
        /// First item index; clamped to the last item if out of range.
        index: usize,
    },
    /// Time advanced. Carries no data: `now_ns` is the information.
    Tick,
    /// A requested slot finished resolving. Unknown/stale slots are ignored.
    Resolved {
        /// Slot sequence number from the [`Decision::Resolve`].
        seq: u64,
        /// The outcome.
        outcome: ResolveOutcome,
    },
    /// Stop playback.
    Stop,
    /// Apply an edit (M3). Answered with [`Decision::EditApplied`] or [`Decision::EditRejected`].
    Edit {
        /// Correlates the answer; chosen by the caller.
        request_id: u64,
        /// The edit.
        request: EditRequest,
    },
    /// Put `item_id` on air as soon as its first frame is ready (M3).
    Take {
        /// Correlates the answer.
        request_id: u64,
        /// Item to take.
        item_id: String,
        /// Required playlist revision, if any.
        if_match: Option<u64>,
    },
    /// End the on-air item now; the next item starts (M3).
    Cut {
        /// Correlates the answer.
        request_id: u64,
        /// Required playlist revision, if any.
        if_match: Option<u64>,
    },
    /// A [`Decision::ResolveWindow`] finished (M3).
    WindowResolved {
        /// Sequence number of the slot the window belongs to.
        seq: u64,
        /// The outcome.
        outcome: WindowOutcome,
    },
    /// Engine feedback: the slot's first frame is on air at `at_ns`. Only used for drift logging.
    OnAir {
        /// Slot sequence number.
        seq: u64,
        /// Measured time on the timeline, ns.
        at_ns: i64,
    },
}

/// Output of the state machine. All `at_ns` are scheduled timeline times, not "now".
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum Decision {
    /// Start resolving / pre-rolling this slot; it is needed by `needed_by_ns`.
    Resolve {
        /// Slot to resolve.
        slot: SlotRef,
        /// Estimated time the slot goes on air.
        needed_by_ns: i64,
    },
    /// The slot went on air.
    ItemStarted {
        /// Slot.
        slot: SlotRef,
        /// Start time.
        at_ns: i64,
        /// Expected end time (`at_ns` + duration).
        expected_end_ns: i64,
    },
    /// The slot finished.
    ItemEnded {
        /// Slot.
        slot: SlotRef,
        /// End time.
        at_ns: i64,
    },
    /// The slot is not played.
    ItemSkipped {
        /// Slot.
        slot: SlotRef,
        /// When the skip took effect.
        at_ns: i64,
        /// Why.
        reason: SkipReason,
    },
    /// Fallback fill (black/slate) goes on air in place of a skipped slot.
    FillStarted {
        /// The skipped slot being covered.
        slot: SlotRef,
        /// Start time.
        at_ns: i64,
        /// Expected end.
        expected_end_ns: i64,
    },
    /// Fallback fill ended.
    FillEnded {
        /// The skipped slot that was covered.
        slot: SlotRef,
        /// End time.
        at_ns: i64,
    },
    /// The playlist wrapped around to its first item.
    Looped {
        /// Time of the wrap.
        at_ns: i64,
        /// Number of completed passes (1 for the first wrap).
        iteration: u64,
    },
    // ---- M3 additions (emitted once the corresponding scheduler slice lands) ----
    /// Resolve a sliding window of a slot's flow (live items and lazy resolution).
    ResolveWindow {
        /// Slot the window belongs to.
        slot: SlotRef,
        /// What to resolve.
        window: WindowRequest,
    },
    /// An outstanding window request is no longer needed.
    CancelResolve {
        /// Slot sequence number.
        seq: u64,
    },
    /// End the on-air slot at `at_ns` (frame aligned) and go to the next scheduled one.
    CutTo {
        /// Slot being cut.
        slot: SlotRef,
        /// Cut time.
        at_ns: i64,
        /// Why.
        reason: CutReason,
    },
    /// The on-air slot now ends at `new_end_ns` instead of its previous end.
    ItemTruncated {
        /// Slot.
        slot: SlotRef,
        /// New end.
        new_end_ns: i64,
        /// Why.
        reason: CutReason,
    },
    /// A hard-timed item could not start on time (previous item ran over under policy `extend`, or loaded late).
    HardTimeMissed {
        /// The hard-timed slot.
        slot: SlotRef,
        /// Planned hard time.
        planned_ns: i64,
        /// Actual start.
        actual_ns: i64,
    },
    /// A take did not become ready within `take_timeout`; black fill covers until it is.
    TakeTimedOut {
        /// Slot being taken.
        slot: SlotRef,
        /// Time of the timeout.
        at_ns: i64,
    },
    /// A live item's flow head is behind the playhead; fill runs while it stays behind.
    LiveStarved {
        /// Slot.
        slot: SlotRef,
        /// Time.
        at_ns: i64,
        /// How far the head is behind the playhead.
        behind_ns: i64,
    },
    /// Segments returned within the resync limit; playback continues in place.
    LiveResumed {
        /// Slot.
        slot: SlotRef,
        /// Time.
        at_ns: i64,
    },
    /// Starved longer than `live_resync`: the playhead jumped to `head - live_delay`.
    LiveResynced {
        /// Slot.
        slot: SlotRef,
        /// Time.
        at_ns: i64,
        /// Flow time skipped.
        skipped_ns: i64,
    },
    /// An edit/take/cut was applied.
    EditApplied {
        /// Request id from the event.
        request_id: u64,
        /// New (or unchanged, for take/cut) revision.
        revision: u64,
        /// Items starting before this time are frozen.
        frozen_until_ns: i64,
    },
    /// An edit/take/cut was rejected; nothing changed.
    EditRejected {
        /// Request id from the event.
        request_id: u64,
        /// Reason.
        rejection: EditRejection,
    },
    /// Send this SCTE-35 cue: inject the section at `cue.send_by_ns`.
    Cue(CueDecision),
    /// Send a cancel section for a cue sent earlier (its item was removed by take/cut).
    CueCancel {
        /// Event id to cancel.
        event_id: u32,
        /// Kind of the original cue (selects `splice_insert` vs `time_signal` cancel encoding).
        kind: SpliceKind,
        /// Send before this time (before the original splice point).
        send_by_ns: i64,
    },
    /// A cue could not be sent in time and was dropped.
    CueMissed {
        /// Event id.
        event_id: u32,
        /// Owning item.
        item_id: String,
        /// Splice point.
        at_ns: i64,
        /// Lead time that remained.
        lead_ns: i64,
    },
    /// Force an IDR frame at this timeline time (splice point or item start with cues).
    ForceIdr {
        /// Frame-aligned timeline time.
        at_ns: i64,
    },
    /// No more items will play.
    PlaylistEnded {
        /// Time.
        at_ns: i64,
        /// Why.
        reason: EndReason,
    },
    /// Playback was stopped by [`Event::Stop`].
    Stopped {
        /// Time.
        at_ns: i64,
    },
}

/// Coarse state of the scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Phase {
    /// Not started.
    Idle,
    /// Started; waiting for the first slot to resolve.
    WaitingFirst,
    /// An item or fill is on air.
    Running,
    /// Playlist ended.
    Finished,
    /// Stopped by the caller.
    Stopped,
}

/// Kind of a planned timeline entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum PlannedKind {
    /// Media item.
    Item,
    /// Fallback fill for a failed item.
    Fill,
    /// Skipped without any time on the timeline.
    Skipped,
}

/// One entry of the expected timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlannedSlot {
    /// Slot.
    pub slot: SlotRef,
    /// What will be on air.
    pub kind: PlannedKind,
    /// Expected start, ns.
    pub start_ns: i64,
    /// Expected end, ns.
    pub end_ns: i64,
}

/// Why an item is frozen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum FrozenReason {
    /// Currently on air.
    OnAir,
    /// Requested for resolution / pre-rolled (next up).
    PreRolled,
    /// Starts within the frozen horizon.
    WithinHorizon,
}

/// Whether an item may be edited (M3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Editability {
    /// Already played (non-looping playlists); editing it has no effect on air.
    Played,
    /// Frozen; editing requires an explicit take/cut.
    Frozen(FrozenReason),
    /// Free to edit.
    Editable,
}

/// Editability of one playlist item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemEditability {
    /// Index into the playlist.
    pub index: usize,
    /// Item id.
    pub item_id: String,
    /// State.
    pub state: Editability,
}

/// Result of [`Scheduler::editability`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HorizonView {
    /// The clock value this view was computed for.
    pub now_ns: i64,
    /// Items starting before this time are frozen.
    pub frozen_until_ns: i64,
    /// One entry per playlist item, in playlist order.
    pub items: Vec<ItemEditability>,
}

impl HorizonView {
    /// Whether the item with this id is frozen (on air, pre-rolled or within the horizon).
    pub fn is_frozen(&self, item_id: &str) -> bool {
        self.items
            .iter()
            .any(|i| i.item_id == item_id && matches!(i.state, Editability::Frozen(_)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SlotState {
    Resolving,
    Ready(i64),
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CurKind {
    Item,
    Fill,
}

#[derive(Debug, Clone, Copy)]
struct Current {
    seq: u64,
    index: usize,
    start: i64,
    end: i64,
    kind: CurKind,
}

/// The scheduler. See the [module docs](self).
#[derive(Debug, Clone)]
pub struct Scheduler {
    playlist: Playlist,
    durations: Vec<i64>,
    cfg: SchedulerConfig,
    phase: Phase,
    base_index: usize,
    /// Sequence number of the next slot to begin.
    next_seq: u64,
    current: Option<Current>,
    /// Requested slots that have not begun yet.
    slots: BTreeMap<u64, SlotState>,
    warm: bool,
    last_now: i64,
    zero_run: usize,
    loop_announced: Option<u64>,
}

impl Scheduler {
    /// Create a scheduler for a playlist (validated here).
    pub fn new(playlist: Playlist, cfg: SchedulerConfig) -> Result<Self, PlaylistError> {
        playlist.validate()?;
        let durations = playlist.item_durations_ns()?;
        Ok(Self {
            playlist,
            durations,
            cfg,
            phase: Phase::Idle,
            base_index: 0,
            next_seq: 0,
            current: None,
            slots: BTreeMap::new(),
            warm: false,
            last_now: i64::MIN,
            zero_run: 0,
            loop_announced: None,
        })
    }

    /// The playlist being played.
    pub fn playlist(&self) -> &Playlist {
        &self.playlist
    }

    /// Current coarse phase.
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// The slot currently on air (item or fill) with its start/end, if any.
    pub fn current(&self) -> Option<PlannedSlot> {
        self.current.map(|c| PlannedSlot {
            slot: self.slot_ref(c.seq, c.index),
            kind: match c.kind {
                CurKind::Item => PlannedKind::Item,
                CurKind::Fill => PlannedKind::Fill,
            },
            start_ns: c.start,
            end_ns: c.end,
        })
    }

    /// The next time at which a `Tick` would change anything (end of the current slot), if any.
    /// Lets a driver sleep exactly until then instead of polling. Resolve requests may be due
    /// earlier; see [`next_resolve_due_ns`](Self::next_resolve_due_ns).
    pub fn next_transition_ns(&self) -> Option<i64> {
        self.current.map(|c| c.end)
    }

    /// The time at which the next not-yet-requested slot should be requested, if any.
    pub fn next_resolve_due_ns(&self) -> Option<i64> {
        let cur = self.current?;
        let mut start = cur.end;
        for k in 0..self.cfg.max_lookahead {
            let seq = self.next_seq + k as u64;
            self.index_of(seq)?;
            if !self.slots.contains_key(&seq) {
                return Some(start.saturating_sub(self.cfg.preroll_lead_ns));
            }
            start = start.saturating_add(self.dur(seq)?);
        }
        None
    }

    /// Feed one event at clock time `now_ns`; returns the resulting decisions in order.
    pub fn handle(&mut self, now_ns: i64, event: Event) -> Vec<Decision> {
        let now = now_ns.max(self.last_now);
        self.last_now = now;
        let mut out = Vec::new();
        match event {
            Event::Start { index } => {
                if self.phase == Phase::Idle {
                    self.base_index = index.min(self.playlist.items.len() - 1);
                    self.phase = Phase::WaitingFirst;
                    self.advance(now, &mut out);
                    self.pump_resolve(now, &mut out);
                }
            }
            Event::Tick => {
                self.catch_up(now, true, &mut out);
                self.pump_resolve(now, &mut out);
            }
            Event::Resolved { seq, outcome } => {
                // A resolution arriving exactly at a boundary still counts for that boundary.
                self.catch_up(now, false, &mut out);
                let nominal = self.index_of(seq).map(|i| self.durations[i]).unwrap_or(0);
                if let Some(state) = self.slots.get_mut(&seq) {
                    *state = match outcome {
                        ResolveOutcome::Ready { duration_ns } => {
                            SlotState::Ready(duration_ns.unwrap_or(nominal))
                        }
                        ResolveOutcome::Failed { reason } => SlotState::Failed(reason),
                    };
                    if self.phase == Phase::WaitingFirst && seq == self.next_seq {
                        self.advance(now, &mut out);
                    }
                }
                self.catch_up(now, true, &mut out);
                self.pump_resolve(now, &mut out);
            }
            Event::Stop => {
                if matches!(self.phase, Phase::WaitingFirst | Phase::Running) {
                    self.phase = Phase::Stopped;
                    self.current = None;
                    self.slots.clear();
                    out.push(Decision::Stopped { at_ns: now });
                }
            }
            // M3 stubs: edits are rejected until the scheduler slice lands; feedback is ignored.
            Event::Edit { request_id, .. }
            | Event::Take { request_id, .. }
            | Event::Cut { request_id, .. } => out.push(Decision::EditRejected {
                request_id,
                rejection: EditRejection::NotImplemented,
            }),
            Event::WindowResolved { .. } | Event::OnAir { .. } => {}
        }
        out
    }

    /// Earliest clock time at which the caller must call [`handle`](Self::handle) again (with
    /// `Event::Tick`) even if no command or resolution arrives: the minimum of the next
    /// transition and the next resolve request. M3 adds next window, cue and hard-time deadlines.
    /// `None` = sleep until an event arrives.
    pub fn next_wake_ns(&self) -> Option<i64> {
        match (self.next_transition_ns(), self.next_resolve_due_ns()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Expected timeline from the current slot (inclusive) for up to `max_items` entries,
    /// based on known durations (nominal until resolved). Empty unless running.
    pub fn timeline(&self, max_items: usize) -> Vec<PlannedSlot> {
        let mut v = Vec::new();
        let Some(cur) = self.current else {
            return v;
        };
        if max_items == 0 {
            return v;
        }
        v.push(self.current().expect("current is some"));
        let mut start = cur.end;
        let mut seq = self.next_seq;
        while v.len() < max_items {
            let Some(idx) = self.index_of(seq) else { break };
            let (kind, d) = self.planned(seq, idx);
            v.push(PlannedSlot {
                slot: self.slot_ref(seq, idx),
                kind,
                start_ns: start,
                end_ns: start + d,
            });
            start += d;
            seq += 1;
            if v.len() > self.playlist.items.len() * 4 + max_items {
                break;
            }
        }
        v
    }

    /// Which items may still be edited at `now_ns` (M3 frozen horizon). The on-air item and
    /// requested (pre-rolled) slots are frozen, as is everything starting before
    /// `now + horizon`. Played items (non-looping) are reported as [`Editability::Played`].
    pub fn editability(&self, now_ns: i64) -> HorizonView {
        let n = self.playlist.items.len();
        let mut st = vec![Editability::Editable; n];
        let mut frozen_until = now_ns.saturating_add(self.cfg.horizon.duration_ns);
        match self.phase {
            Phase::Idle | Phase::Stopped => {}
            Phase::Finished => st.iter_mut().for_each(|s| *s = Editability::Played),
            Phase::WaitingFirst => {
                if let Some(i) = self.index_of(self.next_seq) {
                    st[i] = Editability::Frozen(FrozenReason::PreRolled);
                }
            }
            Phase::Running => {
                let cur = self.current.expect("running has current");
                if !self.playlist.loop_playlist {
                    for s in st.iter_mut().take(cur.index).skip(self.base_index) {
                        *s = Editability::Played;
                    }
                }
                st[cur.index] = Editability::Frozen(FrozenReason::OnAir);
                for &seq in self.slots.keys() {
                    if let Some(i) = self.index_of(seq) {
                        if !matches!(st[i], Editability::Frozen(_)) {
                            st[i] = Editability::Frozen(FrozenReason::PreRolled);
                        }
                    }
                }
                let mut start = cur.end;
                frozen_until = frozen_until.max(cur.end);
                for k in 0..=n as u64 {
                    let seq = self.next_seq + k;
                    let Some(i) = self.index_of(seq) else { break };
                    if let Some(&last) = self.slots.keys().next_back() {
                        if seq <= last {
                            if let Some(d) = self.dur(seq) {
                                start += d;
                            }
                            frozen_until = frozen_until.max(start);
                            continue;
                        }
                    }
                    if start >= now_ns.saturating_add(self.cfg.horizon.duration_ns) {
                        break;
                    }
                    if !matches!(st[i], Editability::Frozen(_)) {
                        st[i] = Editability::Frozen(FrozenReason::WithinHorizon);
                    }
                    start += self.dur(seq).unwrap_or(0);
                }
            }
        }
        HorizonView {
            now_ns,
            frozen_until_ns: frozen_until,
            items: st
                .into_iter()
                .enumerate()
                .map(|(index, state)| ItemEditability {
                    index,
                    item_id: self.playlist.items[index].id.clone(),
                    state,
                })
                .collect(),
        }
    }

    // ---- internals -------------------------------------------------------------------

    fn index_of(&self, seq: u64) -> Option<usize> {
        let n = self.playlist.items.len() as u64;
        let abs = self.base_index as u64 + seq;
        if self.playlist.loop_playlist {
            Some((abs % n) as usize)
        } else if abs < n {
            Some(abs as usize)
        } else {
            None
        }
    }

    fn slot_ref(&self, seq: u64, index: usize) -> SlotRef {
        SlotRef {
            seq,
            index,
            item_id: self.playlist.items[index].id.clone(),
        }
    }

    fn fill_ns(&self, nominal: i64) -> i64 {
        match self.cfg.fill {
            FillPolicy::NominalDuration => nominal,
            FillPolicy::Fixed(d) => d.max(0),
        }
    }

    /// Planned kind and time consumed for a not-yet-begun slot.
    fn planned(&self, seq: u64, idx: usize) -> (PlannedKind, i64) {
        let nominal = self.durations[idx];
        match self.slots.get(&seq) {
            Some(SlotState::Ready(d)) if *d <= 0 => (PlannedKind::Skipped, 0),
            Some(SlotState::Ready(d)) => (PlannedKind::Item, *d),
            Some(SlotState::Failed(_)) => {
                let f = self.fill_ns(nominal);
                if f > 0 {
                    (PlannedKind::Fill, f)
                } else {
                    (PlannedKind::Skipped, 0)
                }
            }
            _ => (PlannedKind::Item, nominal),
        }
    }

    fn dur(&self, seq: u64) -> Option<i64> {
        let idx = self.index_of(seq)?;
        Some(self.planned(seq, idx).1)
    }

    /// Process slot transitions up to `now` (`inclusive`: a slot ending exactly at `now` ends).
    fn catch_up(&mut self, now: i64, inclusive: bool, out: &mut Vec<Decision>) {
        while self.phase == Phase::Running {
            let cur = self.current.expect("running has current");
            let due = if inclusive {
                cur.end <= now
            } else {
                cur.end < now
            };
            if !due {
                break;
            }
            let slot = self.slot_ref(cur.seq, cur.index);
            out.push(match cur.kind {
                CurKind::Item => Decision::ItemEnded {
                    slot,
                    at_ns: cur.end,
                },
                CurKind::Fill => Decision::FillEnded {
                    slot,
                    at_ns: cur.end,
                },
            });
            self.current = None;
            self.advance(cur.end, out);
        }
    }

    /// Request resolution of upcoming slots whose pre-roll window has opened.
    fn pump_resolve(&mut self, now: i64, out: &mut Vec<Decision>) {
        let Some(cur) = self.current else { return };
        let mut start = cur.end;
        for k in 0..self.cfg.max_lookahead {
            let seq = self.next_seq + k as u64;
            let Some(idx) = self.index_of(seq) else { break };
            if !self.slots.contains_key(&seq) {
                if start.saturating_sub(self.cfg.preroll_lead_ns) <= now {
                    self.slots.insert(seq, SlotState::Resolving);
                    out.push(Decision::Resolve {
                        slot: self.slot_ref(seq, idx),
                        needed_by_ns: start,
                    });
                } else {
                    break;
                }
            }
            start += self.dur(seq).unwrap_or(0);
        }
    }

    /// Begin the next slot at timeline time `at`, skipping/filling as needed.
    fn advance(&mut self, at: i64, out: &mut Vec<Decision>) {
        loop {
            let seq = self.next_seq;
            let Some(idx) = self.index_of(seq) else {
                self.finish(at, EndReason::Completed, out);
                return;
            };
            if self.playlist.loop_playlist {
                let abs = self.base_index as u64 + seq;
                let n = self.playlist.items.len() as u64;
                if abs > 0 && abs % n == 0 && self.loop_announced != Some(seq) {
                    self.loop_announced = Some(seq);
                    out.push(Decision::Looped {
                        at_ns: at,
                        iteration: abs / n,
                    });
                }
            }
            let slot = self.slot_ref(seq, idx);
            let state = match self.slots.get(&seq) {
                Some(s) => s.clone(),
                None => {
                    self.slots.insert(seq, SlotState::Resolving);
                    out.push(Decision::Resolve {
                        slot: slot.clone(),
                        needed_by_ns: at,
                    });
                    SlotState::Resolving
                }
            };
            let skip_reason = match state {
                SlotState::Ready(d) if d > 0 => {
                    self.slots.remove(&seq);
                    self.current = Some(Current {
                        seq,
                        index: idx,
                        start: at,
                        end: at.saturating_add(d),
                        kind: CurKind::Item,
                    });
                    self.next_seq += 1;
                    self.warm = true;
                    self.zero_run = 0;
                    self.phase = Phase::Running;
                    out.push(Decision::ItemStarted {
                        slot,
                        at_ns: at,
                        expected_end_ns: at.saturating_add(d),
                    });
                    return;
                }
                SlotState::Ready(_) => SkipReason::ZeroDuration,
                SlotState::Failed(r) => SkipReason::ResolveFailed(r),
                SlotState::Resolving => {
                    if !self.warm {
                        self.phase = Phase::WaitingFirst;
                        self.current = None;
                        return;
                    }
                    SkipReason::NotReadyInTime
                }
            };
            self.slots.remove(&seq);
            self.next_seq += 1;
            let fill = if skip_reason == SkipReason::ZeroDuration {
                0
            } else {
                self.fill_ns(self.durations[idx])
            };
            out.push(Decision::ItemSkipped {
                slot: slot.clone(),
                at_ns: at,
                reason: skip_reason,
            });
            if fill > 0 {
                self.current = Some(Current {
                    seq,
                    index: idx,
                    start: at,
                    end: at.saturating_add(fill),
                    kind: CurKind::Fill,
                });
                self.warm = true;
                self.zero_run = 0;
                self.phase = Phase::Running;
                out.push(Decision::FillStarted {
                    slot,
                    at_ns: at,
                    expected_end_ns: at.saturating_add(fill),
                });
                return;
            }
            self.zero_run += 1;
            if self.zero_run >= self.playlist.items.len() && self.playlist.loop_playlist {
                self.finish(at, EndReason::Stalled, out);
                return;
            }
        }
    }

    fn finish(&mut self, at: i64, reason: EndReason, out: &mut Vec<Decision>) {
        self.phase = Phase::Finished;
        self.current = None;
        self.slots.clear();
        out.push(Decision::PlaylistEnded { at_ns: at, reason });
    }
}

#[cfg(test)]
mod tests;
