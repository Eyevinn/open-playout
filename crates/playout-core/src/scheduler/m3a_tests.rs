//! M3a: edits, take, cut, hard-timed items, replay (scenarios S1-S6b of `docs/milestones/M3.md`).

use super::*;
use crate::edit::{EditOp, InsertPosition};
use crate::{OverrunPolicy, Playlist, PlaylistItem, TamsRef};
use uuid::Uuid;

const S: i64 = 1_000_000_000;
const F: i64 = 40_000_000;

fn item(id: &str, secs: i64) -> PlaylistItem {
    PlaylistItem {
        id: id.into(),
        tams: TamsRef {
            store: "http://localhost:1".into(),
            flow_id: Uuid::from_u128(1),
            timerange: format!("[0:0_{secs}:0)"),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn pl(items: &[(&str, i64)]) -> Playlist {
    Playlist {
        id: "p".into(),
        revision: 1,
        name: None,
        loop_playlist: false,
        items: items.iter().map(|(i, s)| item(i, *s)).collect(),
    }
}

fn cfg() -> SchedulerConfig {
    SchedulerConfig {
        preroll_lead_ns: 5 * S,
        max_lookahead: 2,
        horizon: FrozenHorizon {
            duration_ns: 10 * S,
        },
        take_timeout_ns: 3 * S,
        timeline_origin_unix_ns: Some(0),
        ..SchedulerConfig::default()
    }
}

/// Scheduler plus an instant resolver (optionally holding some seqs), recording everything.
struct Sim {
    s: Scheduler,
    log: Vec<(i64, Event)>,
    all: Vec<Decision>,
    hold: Vec<u64>,
    held: Vec<u64>,
}

impl Sim {
    fn new(p: Playlist, cfg: SchedulerConfig) -> Self {
        let mut sim = Sim {
            s: Scheduler::new(p, cfg).unwrap(),
            log: vec![],
            all: vec![],
            hold: vec![],
            held: vec![],
        };
        sim.feed(0, Event::Start { index: 0 });
        sim
    }

    fn feed(&mut self, now: i64, ev: Event) -> Vec<Decision> {
        self.log.push((now, ev.clone()));
        let mut ds = self.s.handle(now, ev);
        let mut i = 0;
        while i < ds.len() {
            if let Decision::Resolve { slot, .. } = ds[i].clone() {
                if self.hold.contains(&slot.seq) {
                    self.held.push(slot.seq);
                } else {
                    let ev = Event::Resolved {
                        seq: slot.seq,
                        outcome: ResolveOutcome::Ready { duration_ns: None },
                    };
                    self.log.push((now, ev.clone()));
                    ds.extend(self.s.handle(now, ev));
                }
            }
            i += 1;
        }
        self.all.extend(ds.clone());
        ds
    }

    fn release(&mut self, now: i64, seq: u64) -> Vec<Decision> {
        self.held.retain(|s| *s != seq);
        self.hold.retain(|s| *s != seq);
        self.feed(
            now,
            Event::Resolved {
                seq,
                outcome: ResolveOutcome::Ready { duration_ns: None },
            },
        )
    }

    /// Tick at every wake-up time up to `until` (inclusive).
    fn run_to(&mut self, until: i64) {
        let mut guard = 0;
        loop {
            guard += 1;
            assert!(guard < 10_000);
            let Some(w) = self.s.next_wake_ns() else {
                break;
            };
            if w > until {
                break;
            }
            let t = w.max(self.s.last_now);
            self.feed(t, Event::Tick);
        }
        self.feed(until, Event::Tick);
    }

    fn started(&self) -> Vec<(String, i64)> {
        self.all
            .iter()
            .filter_map(|d| match d {
                Decision::ItemStarted { slot, at_ns, .. } => Some((slot.item_id.clone(), *at_ns)),
                _ => None,
            })
            .collect()
    }
}

fn replace_item(id: &str, with: PlaylistItem) -> EditRequest {
    EditRequest {
        if_match: Some(1),
        take: false,
        op: EditOp::ReplaceItem {
            item_id: id.into(),
            item: with,
        },
    }
}

fn edit(sim: &mut Sim, now: i64, id: u64, req: EditRequest) -> Vec<Decision> {
    sim.run_to(now);
    sim.feed(
        now,
        Event::Edit {
            request_id: id,
            request: req,
        },
    )
}

fn rejection(ds: &[Decision]) -> Option<EditRejection> {
    ds.iter().find_map(|d| match d {
        Decision::EditRejected { rejection, .. } => Some(rejection.clone()),
        _ => None,
    })
}

#[test]
fn s1_edit_before_horizon_replaces_item_and_bumps_revision() {
    let mut sim = Sim::new(pl(&[("A", 30), ("B", 30), ("C", 30)]), cfg());
    let ds = edit(&mut sim, 5 * S, 1, replace_item("C", item("D", 30)));
    assert!(matches!(
        ds.last(),
        Some(Decision::EditApplied {
            revision: 2,
            effect: EffectKind::None,
            ..
        })
    ));
    assert_eq!(sim.s.playlist().revision, 2);
    sim.run_to(100 * S);
    assert_eq!(
        sim.started(),
        vec![("A".into(), 0), ("B".into(), 30 * S), ("D".into(), 60 * S)]
    );
    assert!(
        matches!(sim.all.last(), Some(Decision::PlaylistEnded { at_ns, .. }) if *at_ns == 90 * S)
    );
}

#[test]
fn s2_edit_inside_horizon_is_rejected_beyond_is_accepted() {
    let mut sim = Sim::new(pl(&[("A", 30), ("B", 30), ("C", 30)]), cfg());
    sim.run_to(25 * S);
    let ds = sim.feed(
        25 * S,
        Event::Edit {
            request_id: 1,
            request: replace_item("B", item("D", 30)),
        },
    );
    let Some(EditRejection::TouchesFrozenItems {
        item_ids,
        frozen_until_ns,
    }) = rejection(&ds)
    else {
        panic!("{ds:?}")
    };
    assert_eq!(item_ids, ["B"]);
    assert!(frozen_until_ns >= 35 * S);
    assert_eq!(sim.s.playlist().revision, 1);
    // on-air item A is frozen as well
    let ds = sim.feed(
        25 * S,
        Event::Edit {
            request_id: 2,
            request: replace_item("A", item("D", 30)),
        },
    );
    assert!(matches!(
        rejection(&ds),
        Some(EditRejection::TouchesFrozenItems { .. })
    ));
    // C starts at 60 s: outside the horizon
    let ds = sim.feed(
        25 * S,
        Event::Edit {
            request_id: 3,
            request: replace_item("C", item("D", 30)),
        },
    );
    assert!(rejection(&ds).is_none());
    assert_eq!(sim.s.playlist().revision, 2);
}

#[test]
fn s2b_edit_with_take_cuts_to_the_replacement() {
    let mut sim = Sim::new(pl(&[("A", 30), ("B", 30), ("C", 30)]), cfg());
    sim.run_to(25 * S);
    let mut req = replace_item("B", item("D", 30));
    req.take = true;
    let ds = sim.feed(
        25 * S,
        Event::Edit {
            request_id: 1,
            request: req,
        },
    );
    assert!(ds
        .iter()
        .any(|d| matches!(d, Decision::CancelResolve { .. })));
    assert!(ds.iter().any(|d| matches!(
        d,
        Decision::CutTo { slot, at_ns, reason: CutReason::EditTake } if slot.item_id == "A" && *at_ns == 25 * S
    )));
    assert!(ds.iter().any(|d| matches!(
        d,
        Decision::EditApplied { effect: EffectKind::Took, item_id: Some(i), expected_at_ns: None, .. } if i == "D"
    )));
    sim.run_to(100 * S);
    let st = sim.started();
    assert_eq!(st[1], ("D".into(), 25 * S));
    assert_eq!(st[2], ("C".into(), 55 * S));
}

#[test]
fn stale_if_match_is_a_conflict_and_changes_nothing() {
    let mut sim = Sim::new(pl(&[("A", 30), ("B", 30), ("C", 30)]), cfg());
    edit(&mut sim, S, 1, replace_item("C", item("D", 30)));
    let ds = edit(&mut sim, 2 * S, 2, replace_item("C", item("E", 30)));
    assert_eq!(
        rejection(&ds),
        Some(EditRejection::RevisionMismatch { current: 2 })
    );
    assert_eq!(sim.s.playlist().items[2].id, "D");
}

#[test]
fn insert_and_remove_keep_the_on_air_sequence() {
    let mut sim = Sim::new(pl(&[("A", 30), ("B", 30), ("C", 30)]), cfg());
    sim.run_to(40 * S); // B on air
    let mut r = replace_item("C", item("C", 30));
    r.op = EditOp::Insert {
        at: InsertPosition::Before("A".into()),
        items: vec![item("X", 10)],
    };
    // X before the (played) A shifts indices; allowed, playback is unaffected.
    let ds = sim.feed(
        40 * S,
        Event::Edit {
            request_id: 1,
            request: r,
        },
    );
    assert!(rejection(&ds).is_none(), "{ds:?}");
    let r2 = EditRequest {
        if_match: Some(2),
        take: false,
        op: EditOp::Append {
            items: vec![item("Z", 10)],
        },
    };
    sim.feed(
        41 * S,
        Event::Edit {
            request_id: 2,
            request: r2,
        },
    );
    sim.run_to(200 * S);
    let ids: Vec<_> = sim.started().into_iter().map(|(i, _)| i).collect();
    assert_eq!(ids, ["A", "B", "C", "Z"]);
}

#[test]
fn s4_take_cold_item_skips_between_and_cuts_at_a_frame() {
    let mut sim = Sim::new(pl(&[("A", 60), ("B", 30), ("C", 30)]), cfg());
    sim.run_to(10 * S + 3_000_000);
    sim.hold.push(1); // B ... not needed; C is taken
    sim.hold.clear();
    sim.hold.push(2);
    let now = 10 * S + 3_000_000;
    let ds = sim.feed(
        now,
        Event::Take {
            request_id: 1,
            item_id: "C".into(),
            if_match: Some(1),
        },
    );
    assert!(ds.iter().any(|d| matches!(d, Decision::ItemSkipped { slot, reason: SkipReason::Taken, .. } if slot.item_id == "B")));
    assert!(ds
        .iter()
        .any(|d| matches!(d, Decision::Resolve { slot, .. } if slot.item_id == "C")));
    assert!(matches!(
        ds.last(),
        Some(Decision::EditApplied {
            effect: EffectKind::Took,
            expected_at_ns: None,
            ..
        })
    ));
    // ready 1.2 s later
    let t = now + 1_200_000_000;
    let ds = sim.release(t, 2);
    let at = ds
        .iter()
        .find_map(|d| match d {
            Decision::CutTo {
                at_ns,
                reason: CutReason::Take,
                ..
            } => Some(*at_ns),
            _ => None,
        })
        .expect("cut");
    assert!(at >= t && at - t < F && at % F == 0);
    sim.run_to(at + 1);
    assert!(sim.started().contains(&("C".into(), at)));
    sim.run_to(200 * S);
    // A is not resumed; C ends 30 s after it started.
    let ends: Vec<_> = sim
        .all
        .iter()
        .filter_map(|d| match d {
            Decision::PlaylistEnded { at_ns, .. } => Some(*at_ns),
            _ => None,
        })
        .collect();
    assert_eq!(ends, [at + 30 * S]);
}

#[test]
fn s4b_take_timeout_falls_back_to_fill_until_ready() {
    let mut sim = Sim::new(pl(&[("A", 60), ("B", 30)]), cfg());
    sim.hold.push(1);
    sim.run_to(10 * S);
    sim.feed(
        10 * S,
        Event::Take {
            request_id: 1,
            item_id: "B".into(),
            if_match: None,
        },
    );
    assert_eq!(
        sim.s.next_wake_ns(),
        Some(13 * S).min(sim.s.next_transition_ns())
    );
    sim.run_to(13 * S);
    let timed_out = sim
        .all
        .iter()
        .any(|d| matches!(d, Decision::TakeTimedOut { at_ns, .. } if *at_ns == 13 * S));
    assert!(timed_out);
    assert!(sim.all.iter().any(|d| matches!(d, Decision::FillStarted { expected_end_ns, .. } if *expected_end_ns == i64::MAX)));
    assert_eq!(sim.s.current().unwrap().kind, PlannedKind::Fill);
    // item arrives after 5 s
    sim.release(15 * S + 10_000_000, 1);
    sim.run_to(16 * S);
    let (id, at) = sim.started().pop().unwrap();
    assert_eq!(id, "B");
    assert_eq!(at, 15 * S + 40_000_000);
    assert!(sim
        .all
        .iter()
        .any(|d| matches!(d, Decision::FillEnded { at_ns, .. } if *at_ns == at)));
}

#[test]
fn s5_cut_with_prerolled_next_item_is_immediate() {
    let mut sim = Sim::new(pl(&[("A", 30), ("B", 30)]), cfg());
    sim.run_to(26 * S); // B was requested at 25 s and is pre-rolled
    let ds = sim.feed(
        26 * S + 5_000_000,
        Event::Cut {
            request_id: 1,
            if_match: Some(1),
        },
    );
    assert!(matches!(
        ds.last(),
        Some(Decision::EditApplied { effect: EffectKind::Cut, expected_at_ns: Some(a), .. }) if *a == 26 * S + F
    ));
    sim.run_to(26 * S + F);
    assert!(sim.started().contains(&("B".into(), 26 * S + F)));
}

#[test]
fn cut_at_last_item_and_stale_revision_are_rejected() {
    let mut sim = Sim::new(pl(&[("A", 30)]), cfg());
    let ds = sim.feed(
        S,
        Event::Cut {
            request_id: 1,
            if_match: None,
        },
    );
    assert!(matches!(
        rejection(&ds),
        Some(EditRejection::Invalid { .. })
    ));
    let ds = sim.feed(
        S,
        Event::Take {
            request_id: 2,
            item_id: "A".into(),
            if_match: Some(9),
        },
    );
    assert!(matches!(
        rejection(&ds),
        Some(EditRejection::RevisionMismatch { current: 1 })
    ));
    let ds = sim.feed(
        S,
        Event::Take {
            request_id: 3,
            item_id: "nope".into(),
            if_match: None,
        },
    );
    assert!(matches!(
        rejection(&ds),
        Some(EditRejection::UnknownItem { .. })
    ));
}

fn hard(id: &str, secs: i64, at_unix_s: i64) -> PlaylistItem {
    let mut i = item(id, secs);
    // 1970-01-01T00:00:SSZ
    i.start_time = Some(format!(
        "1970-01-01T00:{:02}:{:02}Z",
        at_unix_s / 60,
        at_unix_s % 60
    ));
    i
}

#[test]
fn s6_hard_time_overrun_cuts_previous_item() {
    let mut p = pl(&[("A", 40)]);
    p.items.push(hard("B", 20, 30));
    let mut sim = Sim::new(p, cfg());
    assert!(sim.all.iter().any(|d| matches!(d, Decision::CutTo { at_ns, reason: CutReason::HardTime, .. } if *at_ns == 30 * S)));
    sim.run_to(100 * S);
    assert_eq!(sim.started(), vec![("A".into(), 0), ("B".into(), 30 * S)]);
    assert!(
        matches!(sim.all.last(), Some(Decision::PlaylistEnded { at_ns, .. }) if *at_ns == 50 * S)
    );
}

#[test]
fn s6b_hard_time_underrun_fills_until_the_hard_time() {
    let mut p = pl(&[("A", 20)]);
    p.items.push(hard("B", 10, 30));
    let mut sim = Sim::new(p, cfg());
    sim.run_to(100 * S);
    assert!(sim.all.iter().any(|d| matches!(d, Decision::FillStarted { at_ns, expected_end_ns, slot } if *at_ns == 20 * S && *expected_end_ns == 30 * S && slot.item_id == "B")));
    assert_eq!(sim.started(), vec![("A".into(), 0), ("B".into(), 30 * S)]);
}

#[test]
fn hard_time_policies_extend_and_skip_next_and_whole_item_past() {
    // extend: B starts late and reports it.
    let mut p = pl(&[("A", 40)]);
    let mut b = hard("B", 20, 30);
    b.on_overrun = Some(OverrunPolicy::Extend);
    p.items.push(b);
    let mut sim = Sim::new(p, cfg());
    sim.run_to(100 * S);
    assert!(sim.all.iter().any(|d| matches!(d, Decision::HardTimeMissed { planned_ns, actual_ns, .. } if *planned_ns == 30 * S && *actual_ns == 40 * S)));
    assert_eq!(sim.started()[1], ("B".into(), 40 * S));
    // skip_next: B is skipped.
    let mut p = pl(&[("A", 40), ("C", 10)]);
    let mut b = hard("B", 20, 30);
    b.on_overrun = Some(OverrunPolicy::SkipNext);
    p.items.insert(1, b);
    let mut sim = Sim::new(p, cfg());
    sim.run_to(100 * S);
    assert!(sim.all.iter().any(|d| matches!(d, Decision::ItemSkipped { reason: SkipReason::HardTimePassed, slot, .. } if slot.item_id == "B")));
    // whole item in the past at load
    let p = Playlist {
        items: vec![hard("B", 5, 1), item("C", 5)],
        ..pl(&[])
    };
    let mut sim = Sim {
        s: Scheduler::new(p, cfg()).unwrap(),
        log: vec![],
        all: vec![],
        hold: vec![],
        held: vec![],
    };
    sim.feed(10 * S, Event::Start { index: 0 });
    assert!(sim.all.iter().any(|d| matches!(
        d,
        Decision::ItemSkipped {
            reason: SkipReason::HardTimePassed,
            ..
        }
    )));
    assert_eq!(sim.started(), vec![("C".into(), 10 * S)]);
}

#[test]
fn start_time_is_rejected_in_looping_playlists() {
    let mut p = pl(&[("A", 10)]);
    p.items.push(hard("B", 10, 30));
    p.loop_playlist = true;
    assert!(Scheduler::new(p, cfg()).is_err());
}

#[test]
fn replay_of_the_event_log_reproduces_decisions() {
    let mut sim = Sim::new(pl(&[("A", 30), ("B", 30), ("C", 30)]), cfg());
    edit(&mut sim, 5 * S, 1, replace_item("C", item("D", 30)));
    sim.run_to(41 * S);
    sim.feed(
        41 * S + 3,
        Event::Cut {
            request_id: 2,
            if_match: None,
        },
    );
    sim.run_to(120 * S);
    let again = replay(pl(&[("A", 30), ("B", 30), ("C", 30)]), cfg(), &sim.log).unwrap();
    assert_eq!(again, sim.all);
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

#[test]
fn prop_random_edits_never_change_the_frozen_prefix_without_take() {
    for seed in 0..60u64 {
        let mut r = Lcg(seed + 1);
        let names = ["A", "B", "C", "D", "E", "F"];
        let n = 2 + r.next(4) as usize;
        let mut sim = Sim::new(
            pl(&names[..n]
                .iter()
                .map(|n| (*n, 10 + r.next(20) as i64))
                .collect::<Vec<_>>()),
            cfg(),
        );
        let mut counter = 0u32;
        let mut t = 0i64;
        let mut last_rev = 1;
        for step in 0..25 {
            t += (r.next(8) as i64) * S;
            sim.run_to(t);
            let view = sim.s.editability(t);
            let before = sim.s.playlist().clone();
            let frozen: Vec<PlaylistItem> = view
                .items
                .iter()
                .filter(|i| matches!(i.state, Editability::Frozen(_)))
                .map(|i| before.items[i.index].clone())
                .collect();
            counter += 1;
            let new_item = item(&format!("N{counter}"), 5 + r.next(20) as i64);
            let ids: Vec<String> = before.items.iter().map(|i| i.id.clone()).collect();
            let pick = |r: &mut Lcg| ids[r.next(ids.len() as u64) as usize].clone();
            let op = match r.next(4) {
                0 => EditOp::ReplaceItem {
                    item_id: pick(&mut r),
                    item: new_item,
                },
                1 => EditOp::Remove {
                    item_ids: vec![pick(&mut r)],
                },
                2 => EditOp::Insert {
                    at: InsertPosition::After(pick(&mut r)),
                    items: vec![new_item],
                },
                _ => EditOp::Append {
                    items: vec![new_item],
                },
            };
            let ds = sim.feed(
                t,
                Event::Edit {
                    request_id: step,
                    request: EditRequest {
                        if_match: None,
                        take: false,
                        op,
                    },
                },
            );
            let after = sim.s.playlist();
            match rejection(&ds) {
                Some(_) => assert_eq!(
                    after, &before,
                    "rejection must not change anything (seed {seed})"
                ),
                None => {
                    assert_eq!(after.revision, before.revision + 1);
                    assert!(after.revision > last_rev);
                    last_rev = after.revision;
                    // every frozen item is still there, unchanged, in the same relative order
                    let mut at = 0usize;
                    for f in &frozen {
                        let j = after
                            .items
                            .iter()
                            .position(|i| i.id == f.id)
                            .unwrap_or_else(|| panic!("frozen {} vanished (seed {seed})", f.id));
                        assert_eq!(&after.items[j], f);
                        assert!(j >= at, "frozen order changed (seed {seed})");
                        at = j;
                    }
                }
            }
        }
        // the scheduler must still be able to play out whatever is left
        sim.run_to(t + 2000 * S);
        assert!(
            matches!(sim.s.phase(), Phase::Finished),
            "seed {seed}: {:?}",
            sim.s.phase()
        );
    }
}

// ---- M3b: live items -------------------------------------------------------------------

use crate::scheduler::{Scte35Config, WindowOutcome};
use crate::{CueAnchor, ResolvedWindow, Scte35Cue};

fn live_item(id: &str, start_s: i64, budget_s: u64, live_edge: bool) -> PlaylistItem {
    let mut i = item(id, 1);
    i.tams.timerange = format!("[{start_s}:0_");
    i.tams.live_edge = live_edge;
    i.duration_ms = Some(budget_s * 1000);
    i
}

fn window(head_s: i64, covered_s: i64, ended: bool) -> WindowOutcome {
    WindowOutcome::Ready(ResolvedWindow {
        format: Default::default(),
        segments: vec![],
        covered_to_ns: covered_s * S,
        head_ns: Some(head_s * S),
        ended,
    })
}

fn windows(ds: &[Decision]) -> Vec<WindowRequest> {
    ds.iter()
        .filter_map(|d| match d {
            Decision::ResolveWindow { window, .. } => Some(window.clone()),
            _ => None,
        })
        .collect()
}

fn live_sim() -> Sim {
    Sim::new(
        Playlist {
            items: vec![live_item("L", 100, 40, false), item("X", 10)],
            ..pl(&[])
        },
        cfg(),
    )
}

#[test]
fn live_item_anchors_requests_windows_and_refills() {
    let mut sim = live_sim();
    let first = windows(&sim.all);
    assert_eq!(first.len(), 1);
    assert_eq!(
        (first[0].from_ns, first[0].to_ns, first[0].after_ns),
        (100 * S, 120 * S, None)
    );
    assert!(sim.all.iter().any(
        |d| matches!(d, Decision::LiveAnchor { at_ns: 0, flow_ns, .. } if *flow_ns == 100 * S)
    ));
    // the item budget is the clock: 40 s
    assert_eq!(sim.s.current().unwrap().end_ns, 40 * S);
    // window comes back covering to 110 s: only 9 s ahead of the playhead (101) < 10 s refill
    let ds = sim.feed(
        S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(110, 110, false),
        },
    );
    let w = windows(&ds);
    assert_eq!(w.len(), 1, "{ds:?}");
    assert_eq!(
        (w[0].from_ns, w[0].after_ns, w[0].wait_ms),
        (110 * S, Some(110 * S), 1000)
    );
    assert!(w[0].to_ns <= 101 * S + 20 * S + 1);
    // never more than one outstanding
    let ds = sim.feed(S + 300_000_000, Event::Tick);
    assert!(windows(&ds).is_empty());
}

#[test]
fn live_starvation_resume_and_resync() {
    let mut sim = live_sim();
    sim.feed(
        S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(105, 105, false),
        },
    );
    // playhead reaches the head at 5 s; the wake-up is scheduled
    sim.run_to(5 * S + 100_000_000);
    assert!(sim
        .all
        .iter()
        .any(|d| matches!(d, Decision::LiveStarved { .. })));
    // data returns after 2 s (< 4 s resync): resumed in place
    let ds = sim.feed(
        7 * S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(110, 110, false),
        },
    );
    assert!(
        ds.iter().any(|d| matches!(d, Decision::LiveResumed { .. })),
        "{ds:?}"
    );
    // starve again at 10 s, return after 6 s (> 4 s): resync to head - 6 s
    sim.run_to(10 * S + 100_000_000);
    let n = sim
        .all
        .iter()
        .filter(|d| matches!(d, Decision::LiveStarved { .. }))
        .count();
    assert_eq!(n, 2);
    let ds = sim.feed(
        16 * S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(130, 130, false),
        },
    );
    let Some(Decision::LiveResynced {
        skipped_ns,
        flow_ns,
        ..
    }) = ds
        .iter()
        .find(|d| matches!(d, Decision::LiveResynced { .. }))
    else {
        panic!("{ds:?}")
    };
    assert_eq!(*flow_ns, 124 * S);
    assert!(*skipped_ns > 0);
    assert!(ds
        .iter()
        .any(|d| matches!(d, Decision::LiveAnchor { flow_ns, .. } if *flow_ns == 124 * S)));
    // the item still ends at its budget: 40 s
    sim.run_to(41 * S);
    assert!(sim.started().contains(&("X".into(), 40 * S)));
}

#[test]
fn live_edge_probes_head_then_starts_delay_behind_it() {
    let mut sim = Sim::new(
        Playlist {
            items: vec![live_item("L", 0, 30, true), item("X", 10)],
            ..pl(&[])
        },
        cfg(),
    );
    let w = windows(&sim.all);
    assert_eq!((w[0].from_ns, w[0].to_ns), (0, 0), "head probe");
    let ds = sim.feed(
        2 * S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(200, 200, false),
        },
    );
    // the anchor is announced once, when L is on air (the start is held for the first segments)
    assert!(anchors(&ds).0.is_empty(), "{ds:?}");
    assert_eq!(
        windows(&ds)[0].from_ns,
        194 * S,
        "first real window follows the probe"
    );
    let ds = sim.feed(
        2 * S + 200_000_000,
        Event::WindowResolved {
            seq: 0,
            outcome: seg_window(201, 194),
        },
    );
    let (a, started) = anchors(&ds);
    assert_eq!(a.len(), 1, "{ds:?}");
    assert!(started.is_some_and(|s| s < a[0].0));
    assert_eq!(
        (a[0].1, a[0].2),
        (2 * S + 200_000_000, 194 * S + 200_000_000)
    );
}

#[test]
fn closed_live_flow_is_not_starvation() {
    let mut sim = live_sim();
    sim.feed(
        S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(105, 105, true),
        },
    );
    sim.run_to(20 * S);
    assert!(!sim
        .all
        .iter()
        .any(|d| matches!(d, Decision::LiveStarved { .. })));
    assert!(sim.all.iter().all(
        |d| !matches!(d, Decision::ResolveWindow { window, .. } if window.after_ns.is_some())
    ));
    sim.run_to(41 * S);
    assert!(sim.started().contains(&("X".into(), 40 * S)));
}

#[test]
fn failed_window_is_retried_not_fatal() {
    let mut sim = live_sim();
    sim.feed(
        S,
        Event::WindowResolved {
            seq: 0,
            outcome: WindowOutcome::Failed { reason: "x".into() },
        },
    );
    sim.run_to(3 * S);
    assert!(windows(&sim.all).len() >= 2);
}

// ---- M3c: SCTE-35 cues -----------------------------------------------------------------

fn cue_cfg() -> SchedulerConfig {
    SchedulerConfig {
        scte35: Some(Scte35Config { preroll_ns: 6 * S }),
        ..cfg()
    }
}

fn splice_out(id: u32, off_ms: i64, anchor: CueAnchor) -> Scte35Cue {
    Scte35Cue::SpliceOut {
        event_id: id,
        anchor,
        offset_ms: off_ms,
        duration_ms: Some(15_000),
        auto_return: true,
    }
}

fn cues(ds: &[Decision]) -> Vec<CueDecision> {
    ds.iter()
        .filter_map(|d| match d {
            Decision::Cue(c) => Some(c.clone()),
            _ => None,
        })
        .collect()
}

fn cue_playlist() -> Playlist {
    let mut p = pl(&[("A", 30), ("B", 30), ("C", 30)]);
    p.items[0].scte35 = vec![splice_out(100, -10_000, CueAnchor::ItemEnd)];
    p.items[1].scte35 = vec![Scte35Cue::SpliceIn {
        event_id: 100,
        anchor: CueAnchor::ItemStart,
        offset_ms: 0,
    }];
    p
}

#[test]
fn s9_cues_are_sent_one_preroll_ahead_with_idr() {
    let mut sim = Sim::new(cue_playlist(), cue_cfg());
    sim.run_to(13 * S);
    assert!(cues(&sim.all).is_empty(), "nothing before at - preroll");
    sim.run_to(14 * S);
    let c = cues(&sim.all);
    assert_eq!(c.len(), 1);
    assert_eq!(
        (c[0].at_ns, c[0].send_by_ns, c[0].kind, c[0].late),
        (20 * S, 14 * S, crate::scte35::SpliceKind::Out, false)
    );
    assert!(sim
        .all
        .iter()
        .any(|d| matches!(d, Decision::ForceIdr { at_ns } if *at_ns == 20 * S)));
    sim.run_to(24 * S);
    let c = cues(&sim.all);
    assert_eq!(c.len(), 2);
    assert_eq!(
        (c[1].at_ns, c[1].kind),
        (30 * S, crate::scte35::SpliceKind::In)
    );
    // item start of B carries a cue: IDR at its start
    assert!(sim
        .all
        .iter()
        .any(|d| matches!(d, Decision::ForceIdr { at_ns } if *at_ns == 30 * S)));
    assert_eq!(
        sim.s.pending_cues().len(),
        1,
        "only the splice-in is still ahead"
    );
    sim.run_to(31 * S);
    assert!(sim.s.pending_cues().is_empty());
}

#[test]
fn s10_edit_beyond_horizon_never_emits_a_cue_for_the_removed_item() {
    let mut p = cue_playlist();
    p.items[2].scte35 = vec![splice_out(7, 0, CueAnchor::ItemStart)];
    let mut sim = Sim::new(p, cue_cfg());
    sim.run_to(5 * S);
    let r = EditRequest {
        if_match: Some(1),
        take: false,
        op: EditOp::Remove {
            item_ids: vec!["C".into()],
        },
    };
    let ds = sim.feed(
        5 * S,
        Event::Edit {
            request_id: 1,
            request: r,
        },
    );
    assert!(rejection(&ds).is_none());
    sim.run_to(100 * S);
    assert!(cues(&sim.all).iter().all(|c| c.event_id != 7));
    assert!(!sim
        .all
        .iter()
        .any(|d| matches!(d, Decision::CueCancel { .. })));
}

#[test]
fn s10b_take_after_cue_sent_cancels_it() {
    let mut sim = Sim::new(cue_playlist(), cue_cfg());
    sim.run_to(25 * S); // both cues sent (B's splice-in at 30 s sent at 24 s)
    assert_eq!(cues(&sim.all).len(), 2);
    // take C: B (and its cue) is skipped, A's splice-out at 20 s already happened
    let ds = sim.feed(
        25 * S,
        Event::Take {
            request_id: 1,
            item_id: "C".into(),
            if_match: None,
        },
    );
    assert!(
        ds.iter().any(|d| matches!(
            d,
            Decision::CueCancel {
                event_id: 100,
                kind: crate::scte35::SpliceKind::In,
                ..
            }
        )),
        "{ds:?}"
    );
    sim.run_to(60 * S);
    // no splice-in for B is re-announced
    assert_eq!(cues(&sim.all).len(), 2);
}

#[test]
fn s11_late_and_missed_cues_after_a_take() {
    for (offset_ms, expect_late, expect_missed) in [(3000i64, true, false), (500, false, true)] {
        let mut p = pl(&[("A", 60), ("B", 30), ("C", 30)]);
        p.items[2].scte35 = vec![Scte35Cue::SpliceIn {
            event_id: 9,
            anchor: CueAnchor::ItemStart,
            offset_ms,
        }];
        let mut sim = Sim::new(p, cue_cfg());
        sim.run_to(10 * S);
        let ds = sim.feed(
            10 * S,
            Event::Take {
                request_id: 1,
                item_id: "C".into(),
                if_match: None,
            },
        );
        sim.run_to(11 * S);
        let all: Vec<_> = ds.iter().chain(sim.all.iter()).cloned().collect();
        let sent = cues(&all);
        let missed = all
            .iter()
            .any(|d| matches!(d, Decision::CueMissed { event_id: 9, .. }));
        assert_eq!(missed, expect_missed, "offset {offset_ms}");
        assert_eq!(
            sent.first().map(|c| c.late),
            expect_late
                .then_some(true)
                .or(if expect_missed { None } else { Some(false) }),
            "offset {offset_ms}"
        );
    }
}

#[test]
fn at_most_one_cue_section_per_frame() {
    let mut p = pl(&[("A", 30), ("B", 30)]);
    p.items[0].scte35 = vec![
        splice_out(1, -10_000, CueAnchor::ItemEnd),
        Scte35Cue::TimeSignal {
            event_id: 2,
            anchor: CueAnchor::ItemEnd,
            offset_ms: -10_000,
            segmentation_type_id: 0x34,
            upid: None,
            duration_ms: None,
        },
    ];
    let mut sim = Sim::new(p, cue_cfg());
    sim.run_to(14 * S);
    let c = cues(&sim.all);
    assert_eq!(c.len(), 2);
    assert_ne!(c[0].send_by_ns, c[1].send_by_ns);
    assert_eq!(c[1].send_by_ns - c[0].send_by_ns, F);
    assert!(c.iter().all(|x| x.send_by_ns % F == 0 && x.at_ns == 20 * S));
}

#[test]
fn cues_follow_a_hard_time_cut() {
    let mut p = Playlist {
        items: vec![item("A", 40)],
        ..pl(&[])
    };
    p.items[0].scte35 = vec![splice_out(1, -5_000, CueAnchor::ItemEnd)];
    p.items.push(hard("B", 20, 30));
    let mut sim = Sim::new(p, cue_cfg());
    // A is cut at 30 s by the hard time: the cue moves from 35 s to 25 s
    sim.run_to(20 * S);
    let c = cues(&sim.all);
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].at_ns, 25 * S);
}

#[test]
fn live_resyncs_when_the_head_advances_but_never_catches_up() {
    // S8 shape: after a pause the head returns ~8 s behind the playhead and stays there.
    let mut sim = live_sim();
    sim.feed(
        S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(105, 105, false),
        },
    );
    sim.run_to(6 * S); // starved from ~5 s
    assert!(sim
        .all
        .iter()
        .any(|d| matches!(d, Decision::LiveStarved { .. })));
    // head advances to 108 at 8 s (playhead is at 108 already), 112 at 10 s (playhead 110, ahead of head?)
    sim.feed(
        8 * S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(99 + 8, 107, false),
        },
    );
    sim.feed(
        9 * S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(99 + 9, 108, false),
        },
    );
    assert!(
        !sim.all
            .iter()
            .any(|d| matches!(d, Decision::LiveResynced { .. })),
        "not yet 4 s"
    );
    let ds = sim.feed(
        10 * S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(99 + 10, 109, false),
        },
    );
    // starved since 5 s: 5 s > live_resync (4 s), head advanced, still behind -> resync
    let Some(Decision::LiveResynced { flow_ns, .. }) = ds
        .iter()
        .find(|d| matches!(d, Decision::LiveResynced { .. }))
    else {
        panic!("{ds:?}")
    };
    assert_eq!(*flow_ns, (109 - 6) * S);
    assert!(ds.iter().any(|d| matches!(d, Decision::LiveAnchor { .. })));
}

#[test]
fn live_item_is_warmed_one_preroll_ahead_of_its_start() {
    // A (20 s) then live_edge L (30 s): the head probe and the anchor come before L starts.
    let mut sim = Sim::new(
        Playlist {
            items: vec![item("A", 20), live_item("L", 0, 30, true), item("X", 10)],
            ..pl(&[])
        },
        cfg(),
    );
    sim.run_to(14 * S);
    assert!(
        windows(&sim.all).is_empty(),
        "nothing before the pre-roll window opens"
    );
    sim.run_to(15 * S);
    let probes: Vec<_> = sim
        .all
        .iter()
        .filter_map(|d| match d {
            Decision::ResolveWindow { slot, window } => {
                Some((slot.item_id.clone(), window.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(probes.len(), 1, "{probes:?}");
    assert_eq!(probes[0].0, "L");
    assert_eq!((probes[0].1.from_ns, probes[0].1.to_ns), (0, 0));
    // head answers at 16 s: anchor is placed at L's planned start (20 s), 4 s of head growth included
    let ds = sim.feed(
        16 * S,
        Event::WindowResolved {
            seq: 1,
            outcome: window(200, 200, false),
        },
    );
    assert!(anchors(&ds).0.is_empty(), "no anchor before L is on air");
    // no refill requests while L is not on air
    sim.run_to(19 * S);
    // probe + first real window (warm feed), nothing else
    assert_eq!(windows(&sim.all).len(), 2, "{:?}", windows(&sim.all));
    assert_eq!(windows(&sim.all)[1].from_ns, 198 * S);
    // L starts on time; no extra probe or re-anchor
    let before = sim.all.len();
    sim.run_to(20 * S);
    assert!(sim.started().contains(&("L".into(), 20 * S)));
    // the anchor is re-announced once the slot is on air, with the same mapping
    assert!(sim.all[before..].iter().any(|d| matches!(
        d,
        Decision::LiveAnchor { at_ns, flow_ns, .. } if *at_ns == 20 * S && *flow_ns == (200 + 4 - 6) * S
    )));
}

#[test]
fn bounded_start_live_item_announces_its_anchor_ahead_too() {
    let mut sim = Sim::new(
        Playlist {
            items: vec![item("A", 20), live_item("L", 100, 30, false)],
            ..pl(&[])
        },
        cfg(),
    );
    sim.run_to(21 * S);
    assert!(sim.all.iter().any(|d| matches!(d, Decision::LiveAnchor { at_ns, flow_ns, slot } if *at_ns == 20 * S && *flow_ns == 100 * S && slot.item_id == "L")));
    let w: Vec<_> = windows(&sim.all);
    assert_eq!((w[0].from_ns, w[0].to_ns), (100 * S, 120 * S));
}

#[test]
fn idle_live_state_does_not_spin_the_wake_up() {
    let mut sim = live_sim();
    sim.feed(
        S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(140, 140, false),
        },
    );
    sim.run_to(2 * S);
    // nothing outstanding, far ahead of the playhead: the next wake must be in the future
    assert!(sim.s.next_wake_ns().unwrap() > 2 * S);
}

fn seg_window(head_s: i64, from_s: i64) -> WindowOutcome {
    WindowOutcome::Ready(ResolvedWindow {
        format: Default::default(),
        segments: vec![crate::MediaSegment {
            object_id: "o".into(),
            urls: vec![],
            start_ns: from_s * S,
            end_ns: (from_s + 2) * S,
            ts_offset_ns: 0,
            object_range_ns: None,
        }],
        covered_to_ns: (from_s + 2) * S,
        head_ns: Some(head_s * S),
        ended: false,
    })
}

#[test]
fn first_live_item_start_waits_for_anchor_and_first_segments() {
    let mut sim = Sim::new(
        Playlist {
            items: vec![live_item("L", 0, 30, true), item("X", 10)],
            ..pl(&[])
        },
        cfg(),
    );
    // probe sent at Start; L is Resolved but must not start yet
    assert_eq!(windows(&sim.all).len(), 1);
    assert!(sim.started().is_empty());
    sim.feed(
        S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(200, 200, false),
        },
    );
    assert!(sim.started().is_empty(), "anchored but no segments yet");
    let w = windows(&sim.all);
    assert_eq!(
        w.len(),
        2,
        "first real window requested right after the anchor"
    );
    assert_eq!(w[1].from_ns, 194 * S);
    sim.run_to(S + 300_000_000);
    let ds = sim.feed(
        S + 500_000_000,
        Event::WindowResolved {
            seq: 0,
            outcome: seg_window(201, 194),
        },
    );
    let st = sim.started();
    assert_eq!(st, vec![("L".into(), S + 500_000_000)], "{ds:?}");
    // budget runs from the first frame: L ends 30 s later, X follows
    sim.run_to(100 * S);
    assert_eq!(sim.started()[1], ("X".into(), S + 500_000_000 + 30 * S));
}

#[test]
fn first_live_item_start_is_bounded_by_a_timeout() {
    let mut sim = Sim::new(
        Playlist {
            items: vec![live_item("L", 0, 30, true), item("X", 10)],
            ..pl(&[])
        },
        cfg(),
    );
    sim.run_to(3 * S);
    assert!(sim.started().is_empty());
    sim.run_to(5 * S);
    let st = sim.started();
    assert_eq!(st.len(), 1);
    assert!(st[0].1 > 4 * S && st[0].1 <= 5 * S, "{st:?}");
}

/// `(index, at_ns, flow_ns)` of every `LiveAnchor` and the index of the first `ItemStarted`.
fn anchors(ds: &[Decision]) -> (Vec<(usize, i64, i64)>, Option<usize>) {
    let a = ds
        .iter()
        .enumerate()
        .filter_map(|(i, d)| match d {
            Decision::LiveAnchor { at_ns, flow_ns, .. } => Some((i, *at_ns, *flow_ns)),
            _ => None,
        })
        .collect();
    let s = ds
        .iter()
        .position(|d| matches!(d, Decision::ItemStarted { .. }));
    (a, s)
}

#[test]
fn first_item_with_known_start_anchors_once_at_item_start() {
    // `[6 s_` as the first item: one anchor mapping the item start to content 6 s, no probe.
    let mut sim = Sim::new(
        Playlist {
            items: vec![live_item("L", 6, 40, false), item("X", 10)],
            ..pl(&[])
        },
        cfg(),
    );
    sim.run_to(2 * S);
    let (a, started) = anchors(&sim.all);
    assert_eq!(a.len(), 1, "{a:?}");
    assert_eq!((a[0].1, a[0].2), (0, 6 * S));
    assert!(
        started.is_some_and(|s| s < a[0].0),
        "anchor follows ItemStarted"
    );
    assert_eq!(windows(&sim.all)[0].from_ns, 6 * S);
}

#[test]
fn live_edge_first_item_anchor_is_reannounced_at_the_held_start() {
    let mut sim = Sim::new(
        Playlist {
            items: vec![live_item("L", 0, 30, true), item("X", 10)],
            ..pl(&[])
        },
        cfg(),
    );
    sim.feed(
        S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(200, 200, false),
        },
    );
    sim.feed(
        S + 500_000_000,
        Event::WindowResolved {
            seq: 0,
            outcome: seg_window(201, 194),
        },
    );
    let (a, started) = anchors(&sim.all);
    let last = *a.last().unwrap();
    // item starts at 1.5 s; flow position keeps the live delay: head 200 + 0.5 - 6
    assert_eq!((last.1, last.2), (S + 500_000_000, 194 * S + 500_000_000));
    assert!(
        started.is_some_and(|s| s < last.0),
        "final anchor follows ItemStarted"
    );
}

/// At most one `LiveAnchor` per live slot unless a `LiveResynced` happened.
fn assert_single_anchor(all: &[Decision]) {
    let resynced = all
        .iter()
        .any(|d| matches!(d, Decision::LiveResynced { .. }));
    let mut seen: std::collections::BTreeMap<u64, usize> = Default::default();
    for d in all {
        if let Decision::LiveAnchor { slot, .. } = d {
            *seen.entry(slot.seq).or_default() += 1;
        }
    }
    for (seq, n) in seen {
        assert!(n == 1 || resynced, "slot {seq} anchored {n} times");
    }
}

#[test]
fn live_edge_first_item_anchors_once_whatever_the_ordering() {
    // Ordering A: probe and segments answered before the (late) Resolved of the slot.
    // Ordering B: the slot is on air before the probe answer (timeout path).
    for resolve_first in [true, false] {
        let mut sim = Sim::new(
            Playlist {
                items: vec![live_item("L", 0, 30, true), item("X", 10)],
                ..pl(&[])
            },
            cfg(),
        );
        sim.feed(
            400_000_000,
            Event::WindowResolved {
                seq: 0,
                outcome: window(200, 200, false),
            },
        );
        if resolve_first {
            sim.run_to(700_000_000);
        }
        sim.feed(
            700_000_000,
            Event::WindowResolved {
                seq: 0,
                outcome: seg_window(201, 194),
            },
        );
        sim.run_to(20 * S);
        assert_single_anchor(&sim.all);
        assert_eq!(anchors(&sim.all).0.len(), 1);
    }
    // Ordering B: nothing answers within live_resync, the item starts, a late probe answer anchors.
    let mut sim = Sim::new(
        Playlist {
            items: vec![live_item("L", 0, 30, true), item("X", 10)],
            ..pl(&[])
        },
        cfg(),
    );
    sim.run_to(5 * S);
    assert!(!sim.started().is_empty());
    sim.feed(
        6 * S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(300, 300, false),
        },
    );
    // a second late answer must not re-anchor
    sim.feed(
        7 * S,
        Event::WindowResolved {
            seq: 0,
            outcome: window(301, 301, false),
        },
    );
    assert_single_anchor(&sim.all);
}

#[test]
fn live_edge_first_item_with_late_resolve_still_waits_and_anchors_once() {
    // The real driver resolves the slot after the probe answer (0.4 s vs 0.68 s in e2e).
    let mut sim = Sim::new(
        Playlist {
            items: vec![live_item("L", 0, 30, true), item("X", 10)],
            ..pl(&[])
        },
        cfg(),
    );
    // (Sim resolves immediately; emulate the late path by answering the probe first and the
    // first real window after a delay, checking no start happens in between.)
    sim.feed(
        400_000_000,
        Event::WindowResolved {
            seq: 0,
            outcome: window(200, 200, false),
        },
    );
    sim.run_to(680_000_000);
    assert!(sim.started().is_empty(), "held until the first segments");
    sim.feed(
        680_000_000,
        Event::WindowResolved {
            seq: 0,
            outcome: seg_window(201, 194),
        },
    );
    sim.run_to(40 * S);
    assert_single_anchor(&sim.all);
    let (a, _) = anchors(&sim.all);
    assert_eq!(a.len(), 1);
    // mapping keeps the live delay at the real start
    let start = sim.started()[0].1;
    assert_eq!(a[0].1, start);
}

fn replace_all(p: Playlist) -> EditRequest {
    EditRequest {
        if_match: None,
        take: false,
        op: EditOp::Replace { playlist: p },
    }
}

fn idle_cfg(after_end: bool) -> SchedulerConfig {
    SchedulerConfig {
        allow_idle: true,
        idle_after_end: after_end,
        ..cfg()
    }
}

#[test]
fn empty_playlist_idles_until_an_edit_supplies_items() {
    assert!(
        Scheduler::new(pl(&[]), cfg()).is_err(),
        "default rejects empty"
    );
    let mut sim = Sim::new(pl(&[]), idle_cfg(false));
    assert_eq!(sim.s.phase(), Phase::Idle);
    sim.run_to(30 * S);
    assert!(sim.started().is_empty());
    // take and cut are refused while idle
    let ds = sim.feed(
        30 * S,
        Event::Take {
            request_id: 1,
            item_id: "A".into(),
            if_match: None,
        },
    );
    assert!(rejection(&ds).is_some(), "{ds:?}");
    let ds = sim.feed(
        30 * S,
        Event::Edit {
            request_id: 2,
            request: replace_all(pl(&[("A", 10), ("B", 10)])),
        },
    );
    assert!(rejection(&ds).is_none(), "{ds:?}");
    sim.run_to(31 * S);
    assert_eq!(sim.s.phase(), Phase::Running);
    assert_eq!(sim.started()[0].0, "A");
    sim.run_to(60 * S);
    assert!(sim.started().iter().any(|(i, _)| i == "B"));
}

#[test]
fn ended_playlist_parks_idle_and_a_new_playlist_can_start() {
    let mut sim = Sim::new(pl(&[("A", 5)]), idle_cfg(true));
    sim.run_to(20 * S);
    assert_eq!(sim.s.phase(), Phase::Idle);
    assert!(!sim
        .all
        .iter()
        .any(|d| matches!(d, Decision::PlaylistEnded { .. })));
    sim.run_to(40 * S);
    assert_eq!(sim.started().len(), 1);
    let ds = sim.feed(
        40 * S,
        Event::Edit {
            request_id: 1,
            request: replace_all(pl(&[("N", 5)])),
        },
    );
    assert!(rejection(&ds).is_none(), "{ds:?}");
    sim.run_to(41 * S);
    assert_eq!(
        sim.started().last().unwrap().0,
        "N",
        "{ds:?} {:?}",
        sim.s.phase()
    );
    sim.run_to(60 * S);
    assert_eq!(
        sim.s.phase(),
        Phase::Idle,
        "parked again after the new playlist ends"
    );
}

#[test]
fn default_still_finishes_when_the_playlist_ends() {
    let mut sim = Sim::new(pl(&[("A", 5)]), cfg());
    sim.run_to(20 * S);
    assert_eq!(sim.s.phase(), Phase::Finished);
    assert!(sim
        .all
        .iter()
        .any(|d| matches!(d, Decision::PlaylistEnded { .. })));
}

#[test]
fn stop_while_idle_reports_stopped() {
    let mut sim = Sim::new(pl(&[]), idle_cfg(false));
    let ds = sim.feed(S, Event::Stop);
    assert!(ds.iter().any(|d| matches!(d, Decision::Stopped { .. })));
}
