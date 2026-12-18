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

use crate::control::EffectKind;
use crate::edit::{EditRejection, EditRequest, FrozenHorizon};
use crate::grid::{frame_start_ns, nearest_frame, quantize_to_frame_ns, FrameRate};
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
    /// Unix time in ns of timeline 0 (set once at start). Needed to place hard-timed items
    /// (`start_time`); `None` = `start_time` is ignored.
    pub timeline_origin_unix_ns: Option<i64>,
    /// Accept an empty playlist: the scheduler idles (black/silence from the engine) until an edit
    /// supplies items. Default false (an empty playlist is rejected).
    pub allow_idle: bool,
    /// A non-looping playlist that ends parks the scheduler idle instead of finishing, so a later
    /// edit can start a new playlist. Default false ([`Decision::PlaylistEnded`]).
    pub idle_after_end: bool,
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
            timeline_origin_unix_ns: None,
            allow_idle: false,
            idle_after_end: false,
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
        /// Flow time skipped (from where starvation began to the new position).
        skipped_ns: i64,
        /// New flow position (`head - live_delay`) that timeline `at_ns` now maps to.
        flow_ns: i64,
    },
    /// A live item's timeline is anchored to the flow: timeline `at_ns` plays flow position
    /// `flow_ns`; from there flow time advances 1:1 with the timeline. Emitted when the live item
    /// has its start position (`[S_`: at once; `live_edge`: once the head is known) and after a resync.
    LiveAnchor {
        /// Slot.
        slot: SlotRef,
        /// Timeline time (frame aligned).
        at_ns: i64,
        /// Flow position (TAI ns).
        flow_ns: i64,
    },
    /// An edit/take/cut was applied.
    EditApplied {
        /// Request id from the event.
        request_id: u64,
        /// New (or unchanged, for take/cut) revision.
        revision: u64,
        /// Items starting before this time are frozen.
        frozen_until_ns: i64,
        /// What happened on air.
        effect: EffectKind,
        /// Item going on air (take/cut/take-edit).
        item_id: Option<String>,
        /// Frame-aligned timeline time of the cut, when already known (`None` for a cold take:
        /// the actual start is reported by `ItemStarted`).
        expected_at_ns: Option<i64>,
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

#[derive(Debug, Clone)]
struct Current {
    seq: u64,
    /// Playlist index at the time the slot began; refreshed after edits (`None` if the item was removed).
    index: Option<usize>,
    /// Item id; kept so decisions about a slot name it even after an edit removed it.
    item_id: String,
    start: i64,
    end: i64,
    kind: CurKind,
    /// Gap fill (hard-time underrun or take wait): covers time *before* slot `seq` starts and
    /// does not consume the slot.
    gap: bool,
}

/// A take waiting for its target slot to become ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingTake {
    seq: u64,
    requested_at: i64,
    reason: CutReason,
    timed_out: bool,
}

/// The scheduler. See the [module docs](self).
#[derive(Debug, Clone)]
pub struct Scheduler {
    playlist: Playlist,
    durations: Vec<i64>,
    cfg: SchedulerConfig,
    phase: Phase,
    /// `index_of(seq) = base_index + seq` (mod n when looping). Rebased after edits.
    base_index: i64,
    /// Sequence number of the next slot to begin.
    next_seq: u64,
    current: Option<Current>,
    /// Requested slots that have not begun yet.
    slots: BTreeMap<u64, SlotState>,
    /// Item id each requested slot was requested for (to detect stale requests after edits).
    slot_item: BTreeMap<u64, String>,
    pending_take: Option<PendingTake>,
    live: Option<LiveState>,
    /// Set by `set_current` for a live item that still needs its first window request.
    live_start: Option<(u64, usize, i64)>,
    /// Cues announced so far, by `(slot seq, cue index)`.
    cues: BTreeMap<(u64, usize), CueRec>,
    /// Slots for which a `ForceIdr` at the item start was already emitted.
    idr_started: Vec<u64>,
    /// Parked: nothing to play (empty or ended playlist); an edit with items starts it.
    idle_wait: bool,
    warm: bool,
    /// An item has been announced on air at least once.
    item_started: bool,
    last_now: i64,
    zero_run: usize,
    loop_announced: Option<u64>,
}

const OPEN_END: i64 = i64::MAX;
/// Minimum gap between two window requests of a live item, so a gateway that ignores long-poll
/// is not hammered (the resolver polls at `PLAYOUT_LIVE_POLL_MS`).
const LIVE_MIN_REQUEST_GAP_NS: i64 = 250_000_000;
/// Long-poll hold requested for refill windows.
const LIVE_WAIT_MS: u64 = 1_000;

/// Sliding-window and starvation state of the live item on air (M3b).
#[derive(Debug, Clone)]
struct LiveState {
    seq: u64,
    /// Flow position at timeline `anchor_tl`; `None` until known (`live_edge` before the head is seen).
    anchor_flow: Option<i64>,
    anchor_tl: i64,
    /// End of the newest segment seen.
    head: Option<i64>,
    /// Listing is complete up to here (flow time).
    covered_to: i64,
    outstanding: bool,
    /// No new request before this timeline time.
    not_before: i64,
    /// Starvation start: `(timeline time, flow position when it began)`.
    starved: Option<(i64, i64)>,
    /// Head when the starvation began (to see whether new segments arrived since).
    starved_head: Option<i64>,
    /// The flow is closed: no more segments will appear.
    ended: bool,
    /// A window with segments was received after the anchor was known (the feed can start).
    got_window: bool,
    /// The anchor was unknown at creation (head probe): the slot start waits for the first segments.
    gated: bool,
    /// A `LiveAnchor` was emitted for this slot (single-source: once when on air, then resyncs).
    announced: bool,
    /// At least one window result has been received (before that the head is simply unknown).
    responded: bool,
}

impl LiveState {
    fn playhead(&self, now: i64) -> Option<i64> {
        self.anchor_flow
            .map(|a| a.saturating_add(now - self.anchor_tl))
    }
}

/// Snapshot of the live item on air (for `GET /status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LiveStatus {
    /// Flow position currently playing (TAI ns).
    pub playhead_flow_ns: i64,
    /// End of the newest segment seen.
    pub head_ns: Option<i64>,
    /// Fill is running because the head is behind the playhead.
    pub starved: bool,
    /// The flow is closed.
    pub ended: bool,
}

/// A cue already announced (sent, or dropped as missed) for a slot.
#[derive(Debug, Clone)]
struct CueRec {
    decision: CueDecision,
    missed: bool,
}

impl Scheduler {
    /// Create a scheduler for a playlist (validated here).
    pub fn new(playlist: Playlist, cfg: SchedulerConfig) -> Result<Self, PlaylistError> {
        if cfg.allow_idle {
            playlist.validate_allow_empty()?;
        } else {
            playlist.validate()?;
        }
        let durations = playlist.item_durations_ns()?;
        let idle_wait = playlist.items.is_empty();
        Ok(Self {
            playlist,
            durations,
            cfg,
            phase: Phase::Idle,
            base_index: 0,
            next_seq: 0,
            current: None,
            slots: BTreeMap::new(),
            slot_item: BTreeMap::new(),
            pending_take: None,
            live: None,
            live_start: None,
            cues: BTreeMap::new(),
            idr_started: Vec::new(),
            warm: false,
            item_started: false,
            last_now: i64::MIN,
            zero_run: 0,
            loop_announced: None,
            idle_wait,
        })
    }

    /// The playlist being played (including its current `revision`).
    pub fn playlist(&self) -> &Playlist {
        &self.playlist
    }

    /// The configuration.
    pub fn config(&self) -> &SchedulerConfig {
        &self.cfg
    }

    /// Current coarse phase.
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// The slot currently on air (item or fill) with its start/end, if any. An open-ended fill
    /// (waiting for a take) reports `end_ns = i64::MAX`.
    pub fn current(&self) -> Option<PlannedSlot> {
        self.current.as_ref().map(|c| PlannedSlot {
            slot: self.cur_slot(c),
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
        self.current
            .as_ref()
            .map(|c| c.end)
            .filter(|&e| e != OPEN_END)
    }

    /// The time at which the next not-yet-requested slot should be requested, if any.
    pub fn next_resolve_due_ns(&self) -> Option<i64> {
        let cur = self.current.as_ref()?;
        let mut start = cur.end;
        if start == OPEN_END {
            return None;
        }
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

    /// Time at which a waiting take gives up and falls back to black fill.
    fn next_take_deadline_ns(&self) -> Option<i64> {
        self.pending_take
            .filter(|t| !t.timed_out)
            .map(|t| t.requested_at.saturating_add(self.cfg.take_timeout_ns))
    }

    /// Earliest clock time at which the caller must call [`handle`](Self::handle) again (with
    /// `Event::Tick`) even if no command or resolution arrives: the minimum of the next
    /// transition (slot end, hard-time cut, gap end), the next resolve request and a pending
    /// take timeout. `None` = sleep until an event arrives.
    pub fn next_wake_ns(&self) -> Option<i64> {
        [
            self.next_transition_ns(),
            self.next_resolve_due_ns(),
            self.next_take_deadline_ns(),
            self.next_live_wake_ns(),
            self.next_cue_due_ns(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Feed one event at clock time `now_ns`; returns the resulting decisions in order.
    ///
    /// Deterministic: the same `(now_ns, Event)` sequence from the same start state always yields
    /// the same decisions (see [`replay`]).
    pub fn handle(&mut self, now_ns: i64, event: Event) -> Vec<Decision> {
        let now = now_ns.max(self.last_now);
        self.last_now = now;
        let mut out = Vec::new();
        match event {
            Event::Start { index } => {
                if self.phase == Phase::Idle && !self.idle_wait {
                    self.base_index = index.min(self.playlist.items.len() - 1) as i64;
                    self.phase = Phase::WaitingFirst;
                    self.advance(now, &mut out);
                    self.pump_resolve(now, &mut out);
                    self.enforce_hard_time(now, &mut out);
                }
            }
            Event::Tick => {
                if self.phase == Phase::WaitingFirst {
                    self.advance(now, &mut out);
                }
                self.catch_up(now, true, &mut out);
                self.check_take(now, &mut out);
                self.catch_up(now, true, &mut out);
                self.pump_resolve(now, &mut out);
                self.enforce_hard_time(now, &mut out);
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
                    self.on_resolved_for_take(seq, now, &mut out);
                }
                self.catch_up(now, true, &mut out);
                self.check_take(now, &mut out);
                self.pump_resolve(now, &mut out);
                self.enforce_hard_time(now, &mut out);
            }
            Event::Stop => {
                if matches!(self.phase, Phase::WaitingFirst | Phase::Running)
                    || (self.phase == Phase::Idle && self.idle_wait)
                {
                    self.idle_wait = false;
                    self.phase = Phase::Stopped;
                    self.current = None;
                    self.slots.clear();
                    self.pending_take = None;
                    self.live = None;
                    out.push(Decision::Stopped { at_ns: now });
                }
            }
            Event::Edit {
                request_id,
                request,
            } => self.on_edit(now, request_id, request, &mut out),
            Event::Take {
                request_id,
                item_id,
                if_match,
            } => self.on_take(now, request_id, &item_id, if_match, &mut out),
            Event::Cut {
                request_id,
                if_match,
            } => self.on_cut(now, request_id, if_match, &mut out),
            Event::WindowResolved { seq, outcome } => {
                self.catch_up(now, true, &mut out);
                self.on_window(now, seq, outcome, &mut out);
                if self.phase == Phase::WaitingFirst {
                    self.advance(now, &mut out);
                }
            }
            Event::OnAir { .. } => {}
        }
        self.pump_live(now, &mut out);
        self.pump_cues(now, &mut out);
        out
    }

    /// Expected timeline from the current slot (inclusive) for up to `max_items` entries,
    /// based on known durations (nominal until resolved). Empty unless running.
    pub fn timeline(&self, max_items: usize) -> Vec<PlannedSlot> {
        let mut v = Vec::new();
        let Some(cur) = self.current.as_ref() else {
            return v;
        };
        if max_items == 0 {
            return v;
        }
        v.push(self.current().expect("current is some"));
        let mut start = cur.end;
        let mut seq = self.next_seq;
        while v.len() < max_items && start != OPEN_END {
            let Some(idx) = self.index_of(seq) else { break };
            let (kind, d) = self.planned(seq, idx);
            v.push(PlannedSlot {
                slot: self.slot_ref(seq, idx),
                kind,
                start_ns: start,
                end_ns: start.saturating_add(d),
            });
            start = start.saturating_add(d);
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
        let horizon_end = now_ns.saturating_add(self.cfg.horizon.duration_ns);
        let mut frozen_until = horizon_end;
        match self.phase {
            Phase::Idle | Phase::Stopped => {}
            Phase::Finished => st.iter_mut().for_each(|s| *s = Editability::Played),
            Phase::WaitingFirst => {
                if let Some(i) = self.index_of(self.next_seq) {
                    st[i] = Editability::Frozen(FrozenReason::PreRolled);
                }
            }
            Phase::Running => {
                let cur = self.current.as_ref().expect("running has current");
                let cur_idx = self.playlist.items.iter().position(|i| i.id == cur.item_id);
                if !self.playlist.loop_playlist {
                    if let Some(ci) = cur_idx {
                        let base = self.base_index.max(0) as usize;
                        for s in st.iter_mut().take(ci).skip(base) {
                            *s = Editability::Played;
                        }
                    }
                }
                if let Some(ci) = cur_idx {
                    st[ci] = Editability::Frozen(FrozenReason::OnAir);
                }
                for &seq in self.slots.keys() {
                    if let Some(i) = self.index_of(seq) {
                        if !matches!(st[i], Editability::Frozen(_)) {
                            st[i] = Editability::Frozen(FrozenReason::PreRolled);
                        }
                    }
                }
                let mut start = cur.end;
                if start != OPEN_END {
                    frozen_until = frozen_until.max(start);
                } else {
                    start = now_ns;
                }
                let last_req = self.slots.keys().next_back().copied();
                for k in 0..=n as u64 {
                    let seq = self.next_seq + k;
                    let Some(i) = self.index_of(seq) else { break };
                    if last_req.is_some_and(|last| seq <= last) {
                        start = start.saturating_add(self.dur(seq).unwrap_or(0));
                        frozen_until = frozen_until.max(start);
                        continue;
                    }
                    if start >= horizon_end {
                        break;
                    }
                    if !matches!(st[i], Editability::Frozen(_)) {
                        st[i] = Editability::Frozen(FrozenReason::WithinHorizon);
                    }
                    start = start.saturating_add(self.dur(seq).unwrap_or(0));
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

    // ---- edits, take and cut ---------------------------------------------------------

    fn reject(&self, request_id: u64, rejection: EditRejection, out: &mut Vec<Decision>) {
        out.push(Decision::EditRejected {
            request_id,
            rejection,
        });
    }

    fn invalid(message: &str) -> EditRejection {
        EditRejection::Invalid {
            message: message.to_string(),
        }
    }

    fn applied(
        &self,
        now: i64,
        request_id: u64,
        effect: EffectKind,
        item_id: Option<String>,
        expected_at_ns: Option<i64>,
        out: &mut Vec<Decision>,
    ) {
        out.push(Decision::EditApplied {
            request_id,
            revision: self.playlist.revision,
            frozen_until_ns: self.editability(now).frozen_until_ns,
            effect,
            item_id,
            expected_at_ns,
        });
    }

    fn check_revision(&self, if_match: Option<u64>) -> Result<(), EditRejection> {
        match if_match {
            Some(m) if m != self.playlist.revision => Err(EditRejection::RevisionMismatch {
                current: self.playlist.revision,
            }),
            _ => Ok(()),
        }
    }

    fn on_edit(&mut self, now: i64, request_id: u64, req: EditRequest, out: &mut Vec<Decision>) {
        self.catch_up(now, true, out);
        if matches!(self.phase, Phase::Finished | Phase::Stopped) {
            return self.reject(request_id, Self::invalid("playlist is not running"), out);
        }
        let view = self.editability(now);
        let new = match crate::edit::apply(&self.playlist, &req, &view) {
            Ok(p) => p,
            Err(r) => return self.reject(request_id, r, out),
        };
        // Frozen items in play order (on-air first), from the OLD playlist, for take-edits.
        let frozen_order: Vec<(u64, String)> = if req.take && self.phase == Phase::Running {
            let mut v = Vec::new();
            if let Some(c) = &self.current {
                v.push((c.seq, c.item_id.clone()));
            }
            for seq in self.next_seq..self.next_seq + self.playlist.items.len() as u64 {
                let Some(i) = self.index_of(seq) else { break };
                let id = &self.playlist.items[i].id;
                if view.is_frozen(id) {
                    v.push((seq, id.clone()));
                } else {
                    break;
                }
            }
            v
        } else {
            Vec::new()
        };
        if self.idle_wait {
            // Parked: the edited playlist replaces whatever was there and starts from its first item.
            self.playlist = new;
            self.durations = self
                .playlist
                .item_durations_ns()
                .unwrap_or_else(|_| vec![0; self.playlist.items.len()]);
            self.idle_wait = false;
            self.phase = Phase::WaitingFirst;
            self.warm = false;
            self.item_started = false;
            self.zero_run = 0;
            self.base_index = -(self.next_seq as i64);
            self.slots.clear();
            self.slot_item.clear();
            self.applied(now, request_id, EffectKind::None, None, None, out);
            self.advance(now, out);
            self.pump_resolve(now, out);
            self.enforce_hard_time(now, out);
            return;
        }
        let touched = crate::edit::touched_frozen(&self.playlist, &new, &view);
        let old = std::mem::replace(&mut self.playlist, new);
        self.durations = self
            .playlist
            .item_durations_ns()
            .unwrap_or_else(|_| vec![0; self.playlist.items.len()]);

        let first_changed = frozen_order
            .iter()
            .position(|(_, id)| touched.contains(id))
            .map(|k| (k, frozen_order[k].0));
        match (first_changed, self.phase) {
            (Some((k, fseq)), Phase::Running) => {
                self.edit_take(now, request_id, &old, &frozen_order, k, fseq, out)
            }
            _ => {
                self.rebase(out);
                self.applied(now, request_id, EffectKind::None, None, None, out);
            }
        }
        self.pump_resolve(now, out);
        self.enforce_hard_time(now, out);
    }

    /// Re-anchor `seq -> index` after an edit that left the frozen prefix intact, and cancel
    /// requested slots whose item changed.
    fn rebase(&mut self, out: &mut Vec<Decision>) {
        let n = self.playlist.items.len();
        let find = |pl: &Playlist, id: &str| pl.items.iter().position(|i| i.id == id);
        let anchor = if let Some(c) = &self.current {
            find(&self.playlist, &c.item_id).map(|ci| (ci, c.seq))
        } else if let Some(id) = self.slot_item.get(&self.next_seq) {
            find(&self.playlist, id).map(|ci| (ci, self.next_seq))
        } else {
            None
        };
        match anchor {
            Some((ci, seq)) => self.base_index = ci as i64 - seq as i64,
            None => self.base_index = self.base_index.clamp(0, n as i64 - 1),
        }
        if let Some(c) = self.current.as_mut() {
            c.index = self.playlist.items.iter().position(|i| i.id == c.item_id);
        }
        let stale: Vec<u64> = self
            .slots
            .keys()
            .copied()
            .filter(|seq| {
                let now_id = self.index_of(*seq).map(|i| &self.playlist.items[i].id);
                now_id != self.slot_item.get(seq)
            })
            .collect();
        for seq in stale {
            self.slots.remove(&seq);
            self.slot_item.remove(&seq);
            out.push(Decision::CancelResolve { seq });
            if self.pending_take.is_some_and(|t| t.seq == seq) {
                self.pending_take = None;
            }
        }
    }

    /// Edit with `take`: apply (already swapped in) and cut to the first changed frozen item.
    #[allow(clippy::too_many_arguments)]
    fn edit_take(
        &mut self,
        now: i64,
        request_id: u64,
        old: &Playlist,
        frozen_order: &[(u64, String)],
        k: usize,
        fseq: u64,
        out: &mut Vec<Decision>,
    ) {
        let cur = self.current.clone().expect("running has current");
        let n = self.playlist.items.len();
        let find = |id: &str| self.playlist.items.iter().position(|i| i.id == id);
        // Target position in the new playlist.
        let (pos, anchor): (usize, Option<(usize, u64)>) = if k > 0 {
            let (pseq, pid) = &frozen_order[k - 1];
            match find(pid) {
                Some(pj) => (pj + 1, Some((pj, *pseq))),
                None => (0, None),
            }
        } else {
            let old_ci = old
                .items
                .iter()
                .position(|i| i.id == cur.item_id)
                .unwrap_or(0);
            let survivors = old.items[..old_ci]
                .iter()
                .filter(|i| find(&i.id).is_some())
                .count();
            (survivors, None)
        };
        let _ = fseq;
        let loopy = self.playlist.loop_playlist;
        let pos = if loopy && n > 0 { pos % n } else { pos };
        // Anchor the seq mapping: previous item if it survived, else just after the on-air slot.
        let target_seq = match anchor {
            Some((pj, pseq)) => {
                self.base_index = pj as i64 - pseq as i64;
                pseq + 1
            }
            None => {
                let t = cur.seq + 1;
                self.base_index = pos as i64 - t as i64;
                t
            }
        };
        if let Some(c) = self.current.as_mut() {
            c.index = None;
        }
        // Drop requests that no longer match their item (before/after the target).
        let stale: Vec<u64> = self
            .slots
            .keys()
            .copied()
            .filter(|seq| {
                let now_id = self.index_of(*seq).map(|i| &self.playlist.items[i].id);
                *seq != target_seq || now_id != self.slot_item.get(seq)
            })
            .collect();
        for seq in stale {
            self.slots.remove(&seq);
            self.slot_item.remove(&seq);
            out.push(Decision::CancelResolve { seq });
        }
        self.pending_take = None;
        self.next_seq = target_seq;
        if self.index_of(target_seq).is_none() {
            // Nothing follows (non-looping, on-air item removed): end the on-air slot now.
            let at = self.ceil_frame(now);
            self.cut_current(at, CutReason::EditTake, out);
            self.applied(now, request_id, EffectKind::Cut, None, Some(at), out);
            return;
        }
        let item_id = self.item_id_of(target_seq);
        let expected = self.begin_take(now, target_seq, CutReason::EditTake, false, out);
        self.applied(now, request_id, EffectKind::Took, item_id, expected, out);
    }

    fn item_id_of(&self, seq: u64) -> Option<String> {
        self.index_of(seq)
            .map(|i| self.playlist.items[i].id.clone())
    }

    fn on_take(
        &mut self,
        now: i64,
        request_id: u64,
        item_id: &str,
        if_match: Option<u64>,
        out: &mut Vec<Decision>,
    ) {
        self.catch_up(now, true, out);
        if self.idle_wait {
            return self.reject(request_id, Self::invalid("playlist is idle"), out);
        }
        if let Err(r) = self.check_revision(if_match) {
            return self.reject(request_id, r, out);
        }
        if !self.playlist.items.iter().any(|i| i.id == item_id) {
            return self.reject(
                request_id,
                EditRejection::UnknownItem {
                    item_id: item_id.to_string(),
                },
                out,
            );
        }
        if self.phase != Phase::Running {
            return self.reject(request_id, Self::invalid("playlist is not running"), out);
        }
        if self
            .current
            .as_ref()
            .is_some_and(|c| c.item_id == item_id && !c.gap)
        {
            return self.reject(request_id, Self::invalid("item is already on air"), out);
        }
        let n = self.playlist.items.len() as u64;
        let target = (self.next_seq..self.next_seq + n)
            .find(|&s| self.item_id_of(s).as_deref() == Some(item_id));
        let Some(target) = target else {
            return self.reject(
                request_id,
                Self::invalid("item has already played and cannot be taken"),
                out,
            );
        };
        let expected = self.begin_take(now, target, CutReason::Take, true, out);
        self.applied(
            now,
            request_id,
            EffectKind::Took,
            Some(item_id.to_string()),
            expected,
            out,
        );
        self.pump_resolve(now, out);
        self.enforce_hard_time(now, out);
    }

    fn on_cut(
        &mut self,
        now: i64,
        request_id: u64,
        if_match: Option<u64>,
        out: &mut Vec<Decision>,
    ) {
        self.catch_up(now, true, out);
        if let Err(r) = self.check_revision(if_match) {
            return self.reject(request_id, r, out);
        }
        if self.phase != Phase::Running {
            return self.reject(request_id, Self::invalid("playlist is not running"), out);
        }
        let target = self.next_seq;
        let Some(item_id) = self.item_id_of(target) else {
            return self.reject(
                request_id,
                Self::invalid("there is no next item to cut to"),
                out,
            );
        };
        let expected = self.begin_take(now, target, CutReason::Cut, false, out);
        self.applied(
            now,
            request_id,
            EffectKind::Cut,
            Some(item_id),
            expected,
            out,
        );
        self.pump_resolve(now, out);
        self.enforce_hard_time(now, out);
    }

    /// Start a take of `target` (a seq >= `next_seq`): slots in between are dropped, the target is
    /// requested if needed, and if it is ready the on-air slot is cut at the next frame boundary.
    /// Returns that boundary when known.
    fn begin_take(
        &mut self,
        now: i64,
        target: u64,
        reason: CutReason,
        skip_between: bool,
        out: &mut Vec<Decision>,
    ) -> Option<i64> {
        for seq in self.next_seq..target {
            if skip_between {
                if let Some(idx) = self.index_of(seq) {
                    out.push(Decision::ItemSkipped {
                        slot: self.slot_ref(seq, idx),
                        at_ns: now,
                        reason: SkipReason::Taken,
                    });
                }
            }
            if self.slots.remove(&seq).is_some() {
                self.slot_item.remove(&seq);
                out.push(Decision::CancelResolve { seq });
            }
        }
        self.next_seq = target;
        // A failed or empty earlier result is retried for an explicit take.
        if matches!(self.slots.get(&target), Some(SlotState::Failed(_)))
            || matches!(self.slots.get(&target), Some(SlotState::Ready(d)) if *d <= 0)
        {
            self.slots.remove(&target);
        }
        if !self.slots.contains_key(&target) {
            let idx = self.index_of(target).expect("target is in the playlist");
            self.slots.insert(target, SlotState::Resolving);
            self.slot_item
                .insert(target, self.playlist.items[idx].id.clone());
            out.push(Decision::Resolve {
                slot: self.slot_ref(target, idx),
                needed_by_ns: now,
            });
        }
        if matches!(self.slots.get(&target), Some(SlotState::Ready(d)) if *d > 0) {
            Some(self.cut_current(self.ceil_frame(now), reason, out))
        } else {
            self.pending_take = Some(PendingTake {
                seq: target,
                requested_at: now,
                reason,
                timed_out: false,
            });
            None
        }
    }

    /// End the current slot at `at` (if it would end later). Returns `at`.
    fn cut_current(&mut self, at: i64, reason: CutReason, out: &mut Vec<Decision>) -> i64 {
        if let Some(c) = &self.current {
            if c.end > at {
                let slot = self.cur_slot(c);
                let at = at.max(c.start);
                self.current.as_mut().expect("checked").end = at;
                out.push(Decision::CutTo {
                    slot,
                    at_ns: at,
                    reason,
                });
                return at;
            }
        }
        at
    }

    /// A requested slot finished resolving: if a take waits for it, complete or abort the take.
    fn on_resolved_for_take(&mut self, seq: u64, now: i64, out: &mut Vec<Decision>) {
        let Some(t) = self.pending_take.filter(|t| t.seq == seq) else {
            return;
        };
        match self.slots.get(&seq) {
            Some(SlotState::Ready(d)) if *d > 0 => {
                self.pending_take = None;
                let at = self.ceil_frame(now);
                if let Some(c) = &self.current {
                    if c.gap && c.end == OPEN_END {
                        // Waiting in take fill: end it at the boundary; the slot starts there.
                        self.current.as_mut().expect("checked").end = at;
                        return;
                    }
                }
                self.cut_current(at, t.reason, out);
            }
            _ => {
                // Failed or zero length: abort the take; normal skip/fill handling applies.
                self.pending_take = None;
                if let Some(c) = self.current.as_mut() {
                    if c.gap && c.end == OPEN_END {
                        c.end = now;
                    }
                }
            }
        }
    }

    /// Give up waiting for a take after `take_timeout`: black fill until the target is ready.
    fn check_take(&mut self, now: i64, out: &mut Vec<Decision>) {
        let Some(t) = self.pending_take else { return };
        if t.timed_out || now < t.requested_at.saturating_add(self.cfg.take_timeout_ns) {
            return;
        }
        if let Some(p) = self.pending_take.as_mut() {
            p.timed_out = true;
        }
        if let Some(idx) = self.index_of(t.seq) {
            out.push(Decision::TakeTimedOut {
                slot: self.slot_ref(t.seq, idx),
                at_ns: now,
            });
        }
        let at = self.ceil_frame(now);
        self.cut_current(at, t.reason, out);
    }

    // ---- live items (M3b) ------------------------------------------------------------

    /// Slot state of the live item on air, if any: `(playhead flow position, head, starving)`.
    /// `ControlView.live_head_lag_ns` is `head - playhead` (negative while starved).
    pub fn live_status(&self, now_ns: i64) -> Option<LiveStatus> {
        let l = self.live.as_ref()?;
        let playhead = l.playhead(now_ns)?;
        Some(LiveStatus {
            playhead_flow_ns: playhead,
            head_ns: l.head,
            starved: l.starved.is_some(),
            ended: l.ended,
        })
    }

    /// Cues announced (sent or scheduled to be sent) whose splice point is still ahead.
    pub fn pending_cues(&self) -> Vec<CueDecision> {
        self.cues
            .values()
            .filter(|c| !c.missed && c.decision.at_ns > self.last_now)
            .map(|c| c.decision.clone())
            .collect()
    }

    /// The slot of a take that is still waiting for its first frame, if any.
    pub fn taking(&self) -> Option<SlotRef> {
        let t = self.pending_take?;
        self.index_of(t.seq).map(|i| self.slot_ref(t.seq, i))
    }

    /// Slot reference of slot `seq` (the one on air, or an upcoming one).
    fn live_slot(&self, seq: u64) -> Option<SlotRef> {
        if let Some(c) = self.current.as_ref().filter(|c| c.seq == seq) {
            return Some(self.cur_slot(c));
        }
        self.index_of(seq).map(|i| self.slot_ref(seq, i))
    }

    /// Create the live state of slot `seq` (item `idx`) whose timeline start is `start`, and send its
    /// first request: the window `[S, S+window_ahead)` for `[S_`, or a head probe for `live_edge`.
    fn new_live(
        &self,
        seq: u64,
        idx: usize,
        start: i64,
        now: i64,
        out: &mut Vec<Decision>,
    ) -> LiveState {
        let item = &self.playlist.items[idx];
        let range = crate::timerange::TimeRange::parse(&item.tams.timerange).ok();
        let anchor = if item.tams.live_edge {
            None
        } else {
            range.and_then(|r| r.start_ns)
        };
        let mut l = LiveState {
            seq,
            anchor_flow: anchor,
            anchor_tl: start,
            head: None,
            covered_to: anchor.unwrap_or(0),
            outstanding: false,
            not_before: now,
            starved: None,
            starved_head: None,
            ended: false,
            got_window: false,
            gated: anchor.is_none(),
            announced: false,
            responded: false,
        };
        let req = match anchor {
            Some(a) => (a, a.saturating_add(self.cfg.window_ahead_ns), None),
            // Head probe: `from == to` asks only for the head of the flow.
            None => (0, 0, None),
        };
        self.send_window(&mut l, now, req, out);
        l
    }

    /// Emit the one `LiveAnchor` of a live slot, once the slot is on air and its anchor is known.
    fn announce_anchor(&self, l: &mut LiveState, out: &mut Vec<Decision>) {
        if l.announced || self.current.as_ref().is_none_or(|c| c.seq != l.seq) {
            return;
        }
        if let (Some(a), Some(slot)) = (l.anchor_flow, self.live_slot(l.seq)) {
            l.announced = true;
            out.push(Decision::LiveAnchor {
                slot,
                at_ns: l.anchor_tl,
                flow_ns: a,
            });
        }
    }

    fn pump_live(&mut self, now: i64, out: &mut Vec<Decision>) {
        // The slot went on air: adopt a warm state (prepared one pre-roll ahead) or start fresh.
        if let Some((seq, idx, start)) = self.live_start.take() {
            match self.live.take() {
                Some(mut l) if l.seq == seq => {
                    // Re-align to the actual start (a live_edge item keeps its live delay, so
                    // its flow position moves too), then announce the single anchor.
                    if l.anchor_flow.is_some()
                        && l.anchor_tl != start
                        && self.playlist.items[idx].tams.live_edge
                    {
                        l.anchor_flow = l.anchor_flow.map(|a| a + (start - l.anchor_tl));
                    }
                    l.anchor_tl = start;
                    self.announce_anchor(&mut l, out);
                    self.live = Some(l);
                }
                _ => {
                    let mut l = self.new_live(seq, idx, start, now, out);
                    self.announce_anchor(&mut l, out);
                    self.live = Some(l);
                }
            }
        }
        // Warm-up: a live item that is next and already requested gets its probe/first window and
        // anchor one pre-roll ahead, so the feed is warm at its Start.
        let cur_seq = self.current.as_ref().map(|c| c.seq);
        if let Some(l) = &self.live {
            if Some(l.seq) != cur_seq && l.seq != self.next_seq {
                let l = self.live.take().expect("checked");
                if l.outstanding {
                    out.push(Decision::CancelResolve { seq: l.seq });
                }
            }
        }
        if self.live.is_none() && self.phase == Phase::WaitingFirst && !self.item_started {
            // First item of the playlist is live: probe now and hold its start until anchored.
            let seq = self.next_seq;
            if let Some(idx) = self.index_of(seq) {
                // Only live_edge items need the early probe; an item with a known anchor
                // starts its feed with the slot, as before.
                if self.slots.contains_key(&seq) && self.playlist.items[idx].tams.live_edge {
                    let l = self.new_live(seq, idx, now, now, out);
                    self.live = Some(l);
                }
            }
        }
        if self.live.is_none() {
            if let Some(cur) = self.current.as_ref() {
                let seq = self.next_seq;
                if cur.end != OPEN_END && self.slots.contains_key(&seq) {
                    if let Some(idx) = self.index_of(seq) {
                        if self.playlist.items[idx].tams.is_live() {
                            let start = cur.end;
                            let l = self.new_live(seq, idx, start, now, out);
                            self.live = Some(l);
                        }
                    }
                }
            }
        }
        let Some(mut l) = self.live.take() else {
            return;
        };
        if Some(l.seq) != cur_seq {
            // Warm (next slot): only the first request and its answer; no refills or starvation yet.
            if !l.outstanding && now >= l.not_before {
                match l.anchor_flow {
                    None => self.send_window(&mut l, now, (0, 0, None), out),
                    Some(a) if !l.got_window => {
                        // first real window, so the feed has segments when the slot starts
                        let to = a.saturating_add(self.cfg.window_ahead_ns);
                        l.covered_to = l.covered_to.max(a);
                        self.send_window(&mut l, now, (a, to, None), out);
                    }
                    _ => {}
                }
            }
            self.live = Some(l);
            return;
        }
        self.eval_live(&mut l, now, out);
        if let Some(playhead) = l.playhead(now) {
            let refill = self.cfg.window_refill_ns;
            if !l.outstanding
                && !l.ended
                && now >= l.not_before
                && l.covered_to.saturating_sub(playhead) < refill
            {
                let to = playhead
                    .saturating_add(self.cfg.window_ahead_ns)
                    .max(l.covered_to.saturating_add(1));
                let req = (l.covered_to, to, Some(l.covered_to));
                self.send_window(&mut l, now, req, out);
            }
        } else if !l.outstanding && now >= l.not_before {
            // live_edge, head still unknown: probe again.
            self.send_window(&mut l, now, (0, 0, None), out);
        }
        self.live = Some(l);
    }

    fn send_window(
        &self,
        l: &mut LiveState,
        now: i64,
        (from, to, after): (i64, i64, Option<i64>),
        out: &mut Vec<Decision>,
    ) {
        let Some(slot) = self.live_slot(l.seq) else {
            return;
        };
        l.outstanding = true;
        l.not_before = now.saturating_add(LIVE_MIN_REQUEST_GAP_NS);
        out.push(Decision::ResolveWindow {
            window: WindowRequest {
                item_id: slot.item_id.clone(),
                from_ns: from,
                to_ns: to,
                after_ns: after,
                wait_ms: if after.is_some() { LIVE_WAIT_MS } else { 0 },
            },
            slot,
        });
    }

    fn on_window(&mut self, now: i64, seq: u64, outcome: WindowOutcome, out: &mut Vec<Decision>) {
        let Some(mut l) = self.live.take() else {
            return;
        };
        if l.seq != seq {
            self.live = Some(l);
            return;
        }
        l.outstanding = false;
        if matches!(outcome, WindowOutcome::Ready(_)) {
            l.responded = true;
        }
        match outcome {
            WindowOutcome::Failed { .. } => {
                l.not_before = now.saturating_add(LIVE_MIN_REQUEST_GAP_NS);
            }
            WindowOutcome::Ready(w) => {
                if let Some(h) = w.head_ns {
                    l.head = Some(l.head.map_or(h, |o| o.max(h)));
                }
                l.ended |= w.ended;
                if l.anchor_flow.is_some() && !w.segments.is_empty() {
                    l.got_window = true;
                }
                if l.anchor_flow.is_none() {
                    if let Some(h) = l.head {
                        // live_edge: start at head - live_delay.
                        // The anchor is placed at the (planned) start of the slot when that is still
                        // ahead, so a warm item is in place at its Start; head moves 1:1 until then.
                        let at = l.anchor_tl.max(self.ceil_frame(now));
                        let a = (h + (at - now) - self.cfg.live_delay_ns).max(0);
                        l.anchor_flow = Some(a);
                        l.anchor_tl = at;
                        l.covered_to = a;
                        self.announce_anchor(&mut l, out);
                    }
                } else {
                    l.covered_to = l.covered_to.max(w.covered_to_ns);
                }
            }
        }
        if self.current.as_ref().is_some_and(|c| c.seq == seq) {
            self.eval_live(&mut l, now, out);
        }
        self.live = Some(l);
    }

    /// Starvation bookkeeping: head behind the playhead means fill is running.
    fn eval_live(&self, l: &mut LiveState, now: i64, out: &mut Vec<Decision>) {
        let Some(c) = self.current.as_ref() else {
            return;
        };
        let slot = self.cur_slot(c);
        let Some(playhead) = l.playhead(now) else {
            // No anchor yet (live_edge head unknown): the slot is on air but has nothing to play.
            if l.starved.is_none() && now > l.anchor_tl {
                l.starved = Some((now, 0));
                out.push(Decision::LiveStarved {
                    slot,
                    at_ns: now,
                    behind_ns: 0,
                });
            }
            return;
        };
        if l.ended {
            // Closed flow: fill until the budget ends; not a starvation.
            l.starved = None;
            return;
        }
        let starved_now = match l.head {
            Some(h) => h < playhead,
            None => l.responded, // empty live flow; before the first answer the head is just unknown
        };
        // Starved longer than live_resync while segments keep arriving (head advanced) but the
        // playhead never catches up: resync instead of filling forever.
        let advanced = match (l.head, l.starved_head) {
            (Some(h), Some(h0)) => h > h0,
            (Some(_), None) => true,
            _ => false,
        };
        let stuck = l
            .starved
            .is_some_and(|(t0, _)| now - t0 > self.cfg.live_resync_ns && advanced);
        match (starved_now && !stuck, l.starved) {
            (true, None) => {
                l.starved = Some((now, playhead));
                l.starved_head = l.head;
                out.push(Decision::LiveStarved {
                    slot,
                    at_ns: now,
                    behind_ns: l.head.map_or(0, |h| playhead - h),
                });
            }
            (false, Some((t0, p0))) => {
                l.starved = None;
                l.starved_head = None;
                if now - t0 > self.cfg.live_resync_ns {
                    let head = l.head.unwrap_or(playhead);
                    let new_anchor = (head - self.cfg.live_delay_ns).max(0);
                    let at = self.ceil_frame(now);
                    l.anchor_flow = Some(new_anchor);
                    l.anchor_tl = at;
                    l.covered_to = new_anchor;
                    out.push(Decision::LiveResynced {
                        slot: slot.clone(),
                        at_ns: at,
                        skipped_ns: (new_anchor - p0).max(0),
                        flow_ns: new_anchor,
                    });
                    out.push(Decision::LiveAnchor {
                        slot,
                        at_ns: at,
                        flow_ns: new_anchor,
                    });
                } else {
                    out.push(Decision::LiveResumed { slot, at_ns: now });
                }
            }
            _ => {}
        }
    }

    /// Next time the live item needs attention: refill due, retry, or the playhead reaching the head.
    fn next_live_wake_ns(&self) -> Option<i64> {
        let l = self.live.as_ref()?;
        let mut w: Option<i64> = None;
        let mut upd = |t: i64| w = Some(w.map_or(t, |o: i64| o.min(t)));
        let active = self.current.as_ref().is_some_and(|c| c.seq == l.seq);
        if !active {
            // Warm slot: only the head probe (retry) is pending; a first item waits at most
            // live_resync for its anchor.
            let mut t: Option<i64> = None;
            if !l.outstanding && (l.anchor_flow.is_none() || !l.got_window) {
                t = Some(l.not_before.max(self.last_now));
            }
            if self.phase == Phase::WaitingFirst && (l.anchor_flow.is_none() || !l.got_window) {
                let d = l
                    .anchor_tl
                    .saturating_add(self.cfg.live_resync_ns)
                    .saturating_add(1);
                if d > self.last_now {
                    t = Some(t.map_or(d, |x| x.min(d)));
                }
            }
            return t;
        }
        if !l.outstanding && !l.ended {
            if l.anchor_flow.is_none() {
                upd(l.not_before.max(self.last_now));
            }
            if let Some(a) = l.anchor_flow {
                // timeline time when covered_to - playhead drops below the refill margin
                let due = l
                    .anchor_tl
                    .saturating_add(l.covered_to - self.cfg.window_refill_ns - a);
                upd(due.saturating_add(1).max(l.not_before));
            }
        }
        if let Some((t0, _)) = l.starved {
            let t = t0.saturating_add(self.cfg.live_resync_ns).saturating_add(1);
            if t > self.last_now {
                upd(t);
            }
        }
        if let (Some(a), Some(h)) = (l.anchor_flow, l.head) {
            if l.starved.is_none() && !l.ended {
                upd(l.anchor_tl.saturating_add(h - a).saturating_add(1));
            }
        }
        w.map(|t| t.max(self.last_now.max(0)))
    }

    // ---- SCTE-35 cues (M3c) ------------------------------------------------------------

    fn cue_timing(&self) -> Option<crate::scte35::CueTiming> {
        let c = self.cfg.scte35?;
        Some(crate::scte35::CueTiming {
            frame_rate: self.cfg.frame_rate,
            preroll_ns: c.preroll_ns,
            ..Default::default()
        })
    }

    /// Cue positions of the planned item slots, as `(seq, slot start, slot end, item index)`.
    fn planned_item_slots(&self) -> Vec<(u64, i64, i64, usize)> {
        self.timeline(self.playlist.items.len() + 4)
            .into_iter()
            .filter(|p| p.kind == PlannedKind::Item && p.end_ns != OPEN_END)
            .map(|p| (p.slot.seq, p.start_ns, p.end_ns, p.slot.index))
            .collect()
    }

    /// Earliest time a not-yet-announced cue becomes due to be sent (`at - preroll`).
    fn next_cue_due_ns(&self) -> Option<i64> {
        let timing = self.cue_timing()?;
        let mut best: Option<i64> = None;
        for (seq, start, end, idx) in self.planned_item_slots() {
            let item = &self.playlist.items[idx];
            for abs in crate::scte35::absolute_cues(item, start, end) {
                if self.cues.contains_key(&(seq, abs.cue_index)) {
                    continue;
                }
                let d = crate::scte35::cue_decision(&abs, &timing);
                if d.at_ns > self.last_now {
                    best = Some(best.map_or(d.send_by_ns, |b| b.min(d.send_by_ns)));
                }
            }
        }
        best.map(|t| t.max(self.last_now))
    }

    /// Reconcile announced cues with the current plan: announce cues that became due, cancel and
    /// re-announce cues whose splice point moved, cancel cues whose item is gone (take/cut), and
    /// force an IDR at each splice point and at the start of every item that carries cues.
    /// At most one section per frame: later cues of the same frame are sent one frame later.
    fn pump_cues(&mut self, now: i64, out: &mut Vec<Decision>) {
        let Some(timing) = self.cue_timing() else {
            return;
        };
        if self.phase != Phase::Running {
            return;
        }
        let frame = frame_start_ns(1, self.cfg.frame_rate).max(1);
        // Desired cues: those within the pre-roll window of the planned slots.
        let mut desired: BTreeMap<(u64, usize), crate::scte35::AbsoluteCue> = BTreeMap::new();
        let mut starts: Vec<(u64, i64)> = Vec::new();
        for (seq, start, end, idx) in self.planned_item_slots() {
            let item = &self.playlist.items[idx];
            if item.scte35.is_empty() {
                continue;
            }
            // Item-start IDR for items with cues, requested one pre-roll ahead.
            if start > now && start - now <= timing.preroll_ns && !self.idr_started.contains(&seq) {
                starts.push((seq, start));
            }
            for abs in crate::scte35::absolute_cues(item, start, end) {
                desired.insert((seq, abs.cue_index), abs);
            }
        }
        for (seq, start) in starts {
            self.idr_started.push(seq);
            out.push(Decision::ForceIdr { at_ns: start });
        }
        // 1. cancel / re-announce what changed.
        let keys: Vec<(u64, usize)> = self.cues.keys().copied().collect();
        for key in keys {
            let rec = self.cues[&key].clone();
            if rec.decision.at_ns <= now {
                self.cues.remove(&key); // splice point reached: nothing left to manage
                continue;
            }
            let fresh = desired
                .get(&key)
                .map(|abs| crate::scte35::cue_decision(abs, &timing));
            let same = fresh.as_ref().is_some_and(|f| {
                f.at_ns == rec.decision.at_ns
                    && f.item_id == rec.decision.item_id
                    && f.event_id == rec.decision.event_id
                    && f.kind == rec.decision.kind
                    && f.duration_ns == rec.decision.duration_ns
            });
            if same {
                continue;
            }
            self.cues.remove(&key);
            if !rec.missed {
                out.push(Decision::CueCancel {
                    event_id: rec.decision.event_id,
                    kind: rec.decision.kind,
                    send_by_ns: now,
                });
            }
        }
        // 2. announce cues that are now due.
        let mut used: Vec<i64> = self
            .cues
            .values()
            .filter(|c| !c.missed && c.decision.send_by_ns >= now)
            .map(|c| c.decision.send_by_ns)
            .collect();
        for (key, abs) in desired {
            if self.cues.contains_key(&key) {
                continue;
            }
            let d = crate::scte35::cue_decision(&abs, &timing);
            if d.at_ns <= now || d.send_by_ns > now {
                continue; // past, or not due yet
            }
            let lead = d.at_ns - now;
            if lead <= timing.min_lead_ns {
                out.push(Decision::CueMissed {
                    event_id: d.event_id,
                    item_id: d.item_id.clone(),
                    at_ns: d.at_ns,
                    lead_ns: lead,
                });
                self.cues.insert(
                    key,
                    CueRec {
                        decision: d,
                        missed: true,
                    },
                );
                continue;
            }
            let mut d = d;
            d.late = lead < timing.min_preroll_ns;
            // One section per frame: take the first free frame at or after now.
            let mut send = self.ceil_frame(now);
            while used.contains(&send) {
                send += frame;
            }
            used.push(send);
            d.send_by_ns = send;
            out.push(Decision::Cue(d.clone()));
            out.push(Decision::ForceIdr { at_ns: d.at_ns });
            self.cues.insert(
                key,
                CueRec {
                    decision: d,
                    missed: false,
                },
            );
        }
    }

    // ---- time helpers ----------------------------------------------------------------

    fn ceil_frame(&self, ns: i64) -> i64 {
        let k = nearest_frame(ns, self.cfg.frame_rate);
        let t = frame_start_ns(k, self.cfg.frame_rate);
        if t >= ns {
            t
        } else {
            frame_start_ns(k + 1, self.cfg.frame_rate)
        }
    }

    /// Hard start of item `idx` on the timeline (frame aligned), if it has `start_time` and the
    /// timeline origin is known.
    fn hard_time(&self, idx: usize) -> Option<i64> {
        let origin = self.cfg.timeline_origin_unix_ns?;
        let st = self.playlist.items[idx].start_time.as_ref()?;
        let unix = crate::rfc3339::parse_unix_ns(st)?;
        Some(quantize_to_frame_ns(
            unix.checked_sub(origin)?,
            self.cfg.frame_rate,
        ))
    }

    fn policy(&self, idx: usize) -> crate::OverrunPolicy {
        self.playlist.items[idx]
            .on_overrun
            .unwrap_or(self.cfg.hard_time)
    }

    /// If the next slot is hard-timed and the on-air item would run past its hard time, cut the
    /// on-air item at the hard time (policy `cut`).
    fn enforce_hard_time(&mut self, now: i64, out: &mut Vec<Decision>) {
        if self.phase != Phase::Running {
            return;
        }
        let Some(cur) = &self.current else { return };
        if cur.kind != CurKind::Item {
            return;
        }
        let Some(idx) = self.index_of(self.next_seq) else {
            return;
        };
        let Some(h) = self.hard_time(idx) else { return };
        if cur.end <= h || self.policy(idx) != crate::OverrunPolicy::Cut {
            return;
        }
        let at = h.max(self.ceil_frame(now)).max(cur.start);
        self.cut_current(at, CutReason::HardTime, out);
    }

    // ---- internals -------------------------------------------------------------------

    fn index_of(&self, seq: u64) -> Option<usize> {
        let n = self.playlist.items.len() as i64;
        if n == 0 {
            return None;
        }
        let abs = self.base_index.checked_add(seq as i64)?;
        if self.playlist.loop_playlist {
            Some(abs.rem_euclid(n) as usize)
        } else if (0..n).contains(&abs) {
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

    fn cur_slot(&self, c: &Current) -> SlotRef {
        SlotRef {
            seq: c.seq,
            index: c.index.unwrap_or(0),
            item_id: c.item_id.clone(),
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
            let cur = self.current.clone().expect("running has current");
            let due = if inclusive {
                cur.end <= now
            } else {
                cur.end < now
            };
            if !due {
                break;
            }
            let slot = self.cur_slot(&cur);
            if self.live.as_ref().is_some_and(|l| l.seq == cur.seq) {
                let l = self.live.take().expect("checked");
                if l.outstanding {
                    out.push(Decision::CancelResolve { seq: l.seq });
                }
            }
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
        let Some(cur) = &self.current else { return };
        let mut start = cur.end;
        if start == OPEN_END {
            return;
        }
        for k in 0..self.cfg.max_lookahead {
            let seq = self.next_seq + k as u64;
            let Some(idx) = self.index_of(seq) else { break };
            if !self.slots.contains_key(&seq) {
                if start.saturating_sub(self.cfg.preroll_lead_ns) <= now {
                    self.slots.insert(seq, SlotState::Resolving);
                    self.slot_item
                        .insert(seq, self.playlist.items[idx].id.clone());
                    out.push(Decision::Resolve {
                        slot: self.slot_ref(seq, idx),
                        needed_by_ns: start,
                    });
                } else {
                    break;
                }
            }
            start = start.saturating_add(self.dur(seq).unwrap_or(0));
        }
    }

    fn set_current(
        &mut self,
        seq: u64,
        idx: usize,
        start: i64,
        end: i64,
        kind: CurKind,
        gap: bool,
    ) {
        self.current = Some(Current {
            seq,
            index: Some(idx),
            item_id: self.playlist.items[idx].id.clone(),
            start,
            end,
            kind,
            gap,
        });
        self.warm = true;
        self.zero_run = 0;
        self.phase = Phase::Running;
        if self.live.as_ref().is_none_or(|l| l.seq != seq) {
            self.live = None;
        }
        self.live_start = None;
        if kind == CurKind::Item && !gap && self.playlist.items[idx].tams.is_live() {
            self.live_start = Some((seq, idx, start));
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
                let abs = self.base_index + seq as i64;
                let n = self.playlist.items.len() as i64;
                if abs > 0 && abs.rem_euclid(n) == 0 && self.loop_announced != Some(seq) {
                    self.loop_announced = Some(seq);
                    out.push(Decision::Looped {
                        at_ns: at,
                        iteration: (abs / n) as u64,
                    });
                }
            }
            let slot = self.slot_ref(seq, idx);
            let state = match self.slots.get(&seq) {
                Some(s) => s.clone(),
                None => {
                    self.slots.insert(seq, SlotState::Resolving);
                    self.slot_item
                        .insert(seq, self.playlist.items[idx].id.clone());
                    out.push(Decision::Resolve {
                        slot: slot.clone(),
                        needed_by_ns: at,
                    });
                    SlotState::Resolving
                }
            };
            let hard = self.hard_time(idx);
            // Hard-timed underrun: fill with black/silence until the hard time.
            if let Some(h) = hard {
                if h > at && !matches!(state, SlotState::Failed(_)) {
                    self.set_current(seq, idx, at, h, CurKind::Fill, true);
                    out.push(Decision::FillStarted {
                        slot,
                        at_ns: at,
                        expected_end_ns: h,
                    });
                    return;
                }
            }
            let skip_reason = match state {
                SlotState::Ready(d) if d > 0 => {
                    let waiting_anchor = !self.item_started
                        && self.live.as_ref().is_some_and(|l| {
                            l.seq == seq
                                && l.gated
                                && !l.got_window
                                && at - l.anchor_tl <= self.cfg.live_resync_ns
                        });
                    if waiting_anchor {
                        self.phase = Phase::WaitingFirst;
                        self.current = None;
                        return;
                    }
                    let late = hard.filter(|&h| at > h);
                    let past = late.is_some_and(|h| {
                        at >= h.saturating_add(d)
                            || self.policy(idx) == crate::OverrunPolicy::SkipNext
                    });
                    if past {
                        SkipReason::HardTimePassed
                    } else {
                        if let Some(h) = late {
                            if at - h >= frame_start_ns(1, self.cfg.frame_rate) {
                                out.push(Decision::HardTimeMissed {
                                    slot: slot.clone(),
                                    planned_ns: h,
                                    actual_ns: at,
                                });
                            }
                        }
                        self.slots.remove(&seq);
                        self.slot_item.remove(&seq);
                        self.set_current(seq, idx, at, at.saturating_add(d), CurKind::Item, false);
                        self.next_seq += 1;
                        self.item_started = true;
                        out.push(Decision::ItemStarted {
                            slot,
                            at_ns: at,
                            expected_end_ns: at.saturating_add(d),
                        });
                        return;
                    }
                }
                SlotState::Ready(_) => SkipReason::ZeroDuration,
                SlotState::Failed(r) => SkipReason::ResolveFailed(r),
                SlotState::Resolving => {
                    if self.pending_take.is_some_and(|t| t.seq == seq) {
                        // Waiting for a take target: black fill, open-ended, until it is ready.
                        self.set_current(seq, idx, at, OPEN_END, CurKind::Fill, true);
                        out.push(Decision::FillStarted {
                            slot,
                            at_ns: at,
                            expected_end_ns: OPEN_END,
                        });
                        return;
                    }
                    if !self.warm {
                        self.phase = Phase::WaitingFirst;
                        self.current = None;
                        return;
                    }
                    SkipReason::NotReadyInTime
                }
            };
            self.slots.remove(&seq);
            self.slot_item.remove(&seq);
            self.next_seq += 1;
            let fill = if matches!(
                skip_reason,
                SkipReason::ZeroDuration | SkipReason::HardTimePassed
            ) {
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
                self.set_current(seq, idx, at, at.saturating_add(fill), CurKind::Fill, false);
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
        if reason == EndReason::Completed && self.cfg.idle_after_end {
            // Keep the output alive: the engine fills until an edit starts a new playlist.
            self.phase = Phase::Idle;
            self.idle_wait = true;
            self.current = None;
            self.slots.clear();
            self.slot_item.clear();
            self.pending_take = None;
            self.live = None;
            return;
        }
        self.phase = Phase::Finished;
        self.current = None;
        self.slots.clear();
        self.slot_item.clear();
        self.pending_take = None;
        self.live = None;
        out.push(Decision::PlaylistEnded { at_ns: at, reason });
    }
}

/// Replay a recorded event log against a fresh scheduler and return all decisions in order.
///
/// A production incident can be reproduced from `(config, playlist, [(now_ns, Event)])`; the
/// result is identical to what the live scheduler decided (determinism contract).
pub fn replay(
    playlist: Playlist,
    cfg: SchedulerConfig,
    log: &[(i64, Event)],
) -> Result<Vec<Decision>, PlaylistError> {
    let mut s = Scheduler::new(playlist, cfg)?;
    Ok(log
        .iter()
        .flat_map(|(now, ev)| s.handle(*now, ev.clone()))
        .collect())
}

#[cfg(test)]
mod m3a_tests;
#[cfg(test)]
mod tests;
