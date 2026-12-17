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

use crate::edit::FrozenHorizon;
use crate::{Playlist, PlaylistError};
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
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            preroll_lead_ns: 10_000_000_000,
            max_lookahead: 2,
            fill: FillPolicy::NominalDuration,
            horizon: FrozenHorizon::default(),
        }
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
}

/// Output of the state machine. All `at_ns` are scheduled timeline times, not "now".
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
        }
        out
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
