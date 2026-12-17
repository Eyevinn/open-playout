//! SCTE-35 cue model helpers (ADR 0001 §13).
//!
//! In Milestone 2 cues are only *modelled and validated*; nothing plays them. This module
//! provides pure accessors on [`Scte35Cue`], sanity limits, and the conversion of an item's
//! relative cues into absolute cue events on the playout timeline
//! ([`absolute_cues`]), which `playout-pipeline` will turn into splice sections in M3.

use crate::{CueAnchor, PlaylistItem, Scte35Cue};
use serde::Serialize;

/// Largest accepted absolute cue offset from its anchor: 24 hours.
pub const MAX_CUE_OFFSET_MS: i64 = 24 * 3600 * 1000;
/// How far outside the item `[start, end]` a cue may land: 1 hour.
pub const MAX_CUE_OUTSIDE_ITEM_MS: i64 = 3600 * 1000;
/// Longest splice/segmentation duration representable in SCTE-35 (33 bits of 90 kHz ticks), in ms.
pub const MAX_SPLICE_DURATION_MS: u64 = (1u64 << 33) / 90;

impl Scte35Cue {
    /// The SCTE-35 `splice_event_id` / segmentation event id.
    pub fn event_id(&self) -> u32 {
        match self {
            Scte35Cue::SpliceOut { event_id, .. }
            | Scte35Cue::SpliceIn { event_id, .. }
            | Scte35Cue::TimeSignal { event_id, .. } => *event_id,
        }
    }

    /// The anchor the offset is measured from.
    pub fn anchor(&self) -> CueAnchor {
        match self {
            Scte35Cue::SpliceOut { anchor, .. }
            | Scte35Cue::SpliceIn { anchor, .. }
            | Scte35Cue::TimeSignal { anchor, .. } => *anchor,
        }
    }

    /// Offset in ms from the anchor (negative = before the anchor).
    pub fn offset_ms(&self) -> i64 {
        match self {
            Scte35Cue::SpliceOut { offset_ms, .. }
            | Scte35Cue::SpliceIn { offset_ms, .. }
            | Scte35Cue::TimeSignal { offset_ms, .. } => *offset_ms,
        }
    }

    /// Declared duration in ms, if any.
    pub fn duration_ms(&self) -> Option<u64> {
        match self {
            Scte35Cue::SpliceOut { duration_ms, .. }
            | Scte35Cue::TimeSignal { duration_ms, .. } => *duration_ms,
            Scte35Cue::SpliceIn { .. } => None,
        }
    }

    /// Cue position in ns relative to the item start, given the item duration.
    pub fn offset_from_item_start_ns(&self, item_duration_ns: i64) -> i64 {
        let base = match self.anchor() {
            CueAnchor::ItemStart => 0,
            CueAnchor::ItemEnd => item_duration_ns,
        };
        base.saturating_add(self.offset_ms().saturating_mul(1_000_000))
    }

    /// Check sanity limits. `item_duration_ns` is the item's nominal duration.
    /// Returns a human-readable reason on failure.
    pub fn check(&self, item_duration_ns: i64) -> Result<(), String> {
        let off = self.offset_ms();
        if off.unsigned_abs() > MAX_CUE_OFFSET_MS as u64 {
            return Err(format!("offset_ms {off} exceeds +/-{MAX_CUE_OFFSET_MS} ms"));
        }
        if let Some(d) = self.duration_ms() {
            if d == 0 {
                return Err("duration_ms must be greater than 0".into());
            }
            if d > MAX_SPLICE_DURATION_MS {
                return Err(format!(
                    "duration_ms {d} exceeds SCTE-35 maximum {MAX_SPLICE_DURATION_MS}"
                ));
            }
        }
        match self {
            Scte35Cue::SpliceOut {
                auto_return: true,
                duration_ms: None,
                ..
            } => return Err("auto_return requires duration_ms".into()),
            Scte35Cue::TimeSignal { upid: Some(u), .. } if u.trim().is_empty() => {
                return Err("upid must not be empty".into())
            }
            _ => {}
        }
        let pos = self.offset_from_item_start_ns(item_duration_ns);
        let slack = MAX_CUE_OUTSIDE_ITEM_MS * 1_000_000;
        if pos < -slack || pos > item_duration_ns.saturating_add(slack) {
            return Err(format!(
                "cue lands {} ms from item start, outside the item (+/-{} ms slack)",
                pos / 1_000_000,
                MAX_CUE_OUTSIDE_ITEM_MS
            ));
        }
        Ok(())
    }
}

/// A cue positioned on the absolute playout timeline.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AbsoluteCue {
    /// Owning playlist item.
    pub item_id: String,
    /// Position in the cue list of the item (for stable ordering of equal times).
    pub cue_index: usize,
    /// Absolute time on the scheduler timeline, ns.
    pub at_ns: i64,
    /// The cue definition.
    pub cue: Scte35Cue,
}

/// Turn an item's relative cues into absolute events, sorted by `(at_ns, cue_index)`.
/// `item_start_ns`/`item_end_ns` are the item's planned start and end on the timeline.
pub fn absolute_cues(
    item: &PlaylistItem,
    item_start_ns: i64,
    item_end_ns: i64,
) -> Vec<AbsoluteCue> {
    let mut v: Vec<AbsoluteCue> = item
        .scte35
        .iter()
        .enumerate()
        .map(|(cue_index, cue)| {
            let base = match cue.anchor() {
                CueAnchor::ItemStart => item_start_ns,
                CueAnchor::ItemEnd => item_end_ns,
            };
            AbsoluteCue {
                item_id: item.id.clone(),
                cue_index,
                at_ns: base.saturating_add(cue.offset_ms().saturating_mul(1_000_000)),
                cue: cue.clone(),
            }
        })
        .collect();
    v.sort_by_key(|c| (c.at_ns, c.cue_index));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TamsRef;
    use uuid::Uuid;

    fn item(cues: Vec<Scte35Cue>) -> PlaylistItem {
        PlaylistItem {
            id: "a".into(),
            title: None,
            start_time: None,
            tams: TamsRef {
                store: "http://x".into(),
                flow_id: Uuid::from_u128(1),
                audio_flows: vec![],
                timerange: "[0:0_10:0)".into(),
            },
            scte35: cues,
        }
    }

    #[test]
    fn absolute_positions_sorted() {
        let it = item(vec![
            Scte35Cue::SpliceIn {
                event_id: 1,
                anchor: CueAnchor::ItemEnd,
                offset_ms: 0,
            },
            Scte35Cue::SpliceOut {
                event_id: 1,
                anchor: CueAnchor::ItemEnd,
                offset_ms: -5000,
                duration_ms: Some(1000),
                auto_return: true,
            },
        ]);
        let c = absolute_cues(&it, 100_000_000_000, 110_000_000_000);
        assert_eq!(c[0].at_ns, 105_000_000_000);
        assert_eq!(c[0].cue_index, 1);
        assert_eq!(c[1].at_ns, 110_000_000_000);
    }

    #[test]
    fn sanity_checks() {
        let dur = 10_000_000_000;
        let ok = Scte35Cue::SpliceOut {
            event_id: 1,
            anchor: CueAnchor::ItemEnd,
            offset_ms: -5000,
            duration_ms: Some(30_000),
            auto_return: true,
        };
        assert!(ok.check(dur).is_ok());
        let far = Scte35Cue::SpliceIn {
            event_id: 1,
            anchor: CueAnchor::ItemStart,
            offset_ms: 2 * 3600 * 1000,
        };
        assert!(far.check(dur).is_err());
        let huge = Scte35Cue::SpliceIn {
            event_id: 1,
            anchor: CueAnchor::ItemStart,
            offset_ms: i64::MIN,
        };
        assert!(huge.check(dur).is_err());
        let zero = Scte35Cue::SpliceOut {
            event_id: 1,
            anchor: CueAnchor::ItemStart,
            offset_ms: 0,
            duration_ms: Some(0),
            auto_return: false,
        };
        assert!(zero.check(dur).is_err());
        let ar = Scte35Cue::SpliceOut {
            event_id: 1,
            anchor: CueAnchor::ItemStart,
            offset_ms: 0,
            duration_ms: None,
            auto_return: true,
        };
        assert!(ar.check(dur).is_err());
        let up = Scte35Cue::TimeSignal {
            event_id: 1,
            anchor: CueAnchor::ItemStart,
            offset_ms: 0,
            segmentation_type_id: 0x34,
            upid: Some(" ".into()),
            duration_ms: None,
        };
        assert!(up.check(dur).is_err());
    }
}
