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
