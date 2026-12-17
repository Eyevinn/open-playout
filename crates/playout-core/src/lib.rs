//! Playlist model, validation, scheduling and SCTE-35 model. No GStreamer, network or
//! async-runtime dependencies: everything here is pure and deterministically testable.
//!
//! Modules:
//! * [`timerange`]: exact-ns TAMS timerange parsing (small copy; `tams-client` has the full one).
//! * [`scheduler`]: the sequential playback state machine (clock and events in, decisions out),
//!   including the frozen-horizon calculation (ADR 0001 §12).
//! * [`scte35`]: cue helpers and absolute cue positioning (ADR 0001 §13, modelled only in M2).
//! * [`edit`]: inert M3 types (edit operations, frozen horizon configuration).

pub mod edit;
pub mod scheduler;
pub mod scte35;
pub mod timerange;
mod validate;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Errors from loading or validating a [`Playlist`]. Item-level errors carry the item id
/// (or index when the id itself is the problem) so callers can report precisely.
#[derive(Debug, thiserror::Error)]
pub enum PlaylistError {
    /// The JSON could not be parsed into the playlist model.
    #[error("invalid playlist json: {0}")]
    Json(#[from] serde_json::Error),
    /// The playlist has no items.
    #[error("playlist has no items")]
    Empty,
    /// Item at this index has a timerange whose end is not after its start.
    #[error("item {0}: timerange end must be after start")]
    BadTimerange(usize),
    /// Item id is empty or whitespace.
    #[error("item {index}: id must not be empty")]
    EmptyItemId {
        /// Position of the item in the playlist.
        index: usize,
    },
    /// Two items share an id.
    #[error("duplicate item id {id:?} (items {first} and {second})")]
    DuplicateItemId {
        /// The repeated id.
        id: String,
        /// Index of first occurrence.
        first: usize,
        /// Index of second occurrence.
        second: usize,
    },
    /// The timerange string is not a valid TAMS timerange.
    #[error("item {item:?}: invalid timerange: {source}")]
    InvalidTimerange {
        /// Item id.
        item: String,
        /// Parse failure.
        #[source]
        source: timerange::TimeRangeError,
    },
    /// The timerange has no start or no end (live/open-ended items are not supported before M3).
    #[error("item {item:?}: timerange must have both start and end")]
    UnboundedTimerange {
        /// Item id.
        item: String,
    },
    /// The TAMS store URL is not a plain http(s) URL.
    #[error("item {item:?}: invalid store url: {reason}")]
    InvalidStore {
        /// Item id.
        item: String,
        /// What is wrong.
        reason: String,
    },
    /// A flow id is the nil UUID.
    #[error("item {item:?}: {field} must not be the nil uuid")]
    NilFlowId {
        /// Item id.
        item: String,
        /// `flow_id` or `audio_flows[i]`.
        field: String,
    },
    /// The same flow id appears twice in one item (video and audio, or audio repeated).
    #[error("item {item:?}: flow {flow} listed more than once")]
    DuplicateFlow {
        /// Item id.
        item: String,
        /// The repeated flow id.
        flow: Uuid,
    },
    /// A SCTE-35 cue failed its sanity check.
    #[error("item {item:?}: scte35 cue {cue_index}: {reason}")]
    InvalidCue {
        /// Item id.
        item: String,
        /// Index in the item's cue list.
        cue_index: usize,
        /// What is wrong.
        reason: String,
    },
}

/// Reference to media in a TAMS store (Time-addressable Media Store).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TamsRef {
    /// Base URL of the TAMS service, e.g. <https://tams.example.com>
    pub store: String,
    /// Flow id (video flow). Audio flows are resolved via the flow's source collection
    /// or listed explicitly in `audio_flows`.
    pub flow_id: Uuid,
    #[serde(default)]
    pub audio_flows: Vec<Uuid>,
    /// TAMS timerange string, e.g. "[0:0_10:0)". Validated in playout-core via
    /// [`timerange`]; fully resolved against the store in tams-client.
    pub timerange: String,
}

impl TamsRef {
    /// Parse `timerange` into exact half-open `[start, end)` TAI nanoseconds.
    /// Requires both bounds; does not check `end > start` (see [`Playlist::validate`]).
    pub fn range_ns(&self) -> Result<(i64, i64), timerange::TimeRangeError> {
        timerange::TimeRange::parse(&self.timerange)?.half_open_ns()
    }
}

/// Where an offset is measured from.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CueAnchor {
    ItemStart,
    ItemEnd,
}

/// SCTE-35 cue generated from the playlist (ADR 0001 §13).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Scte35Cue {
    /// splice_insert: out-of-network (ad break start) with optional duration/auto-return.
    SpliceOut {
        event_id: u32,
        anchor: CueAnchor,
        /// Offset in milliseconds from the anchor (may be negative).
        offset_ms: i64,
        duration_ms: Option<u64>,
        #[serde(default)]
        auto_return: bool,
    },
    /// splice_insert: return to network.
    SpliceIn {
        event_id: u32,
        anchor: CueAnchor,
        offset_ms: i64,
    },
    /// time_signal with a segmentation descriptor.
    TimeSignal {
        event_id: u32,
        anchor: CueAnchor,
        offset_ms: i64,
        segmentation_type_id: u8,
        #[serde(default)]
        upid: Option<String>,
        duration_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlaylistItem {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    /// Hard start time (RFC 3339). If absent the item follows the previous one (ADR §11).
    #[serde(default)]
    pub start_time: Option<String>,
    pub tams: TamsRef,
    #[serde(default)]
    pub scte35: Vec<Scte35Cue>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Playlist {
    pub id: String,
    /// Monotonic revision, bumped on every change; used for If-Match concurrency (ADR §11).
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub name: Option<String>,
    /// Restart from the first item after the last one.
    #[serde(default, rename = "loop")]
    pub loop_playlist: bool,
    pub items: Vec<PlaylistItem>,
}

impl Playlist {
    /// Parse JSON and [`validate`](Self::validate).
    pub fn from_json(s: &str) -> Result<Self, PlaylistError> {
        let p: Playlist = serde_json::from_str(s)?;
        p.validate()?;
        Ok(p)
    }

    /// Validate structure: non-empty, unique non-empty item ids, valid bounded timeranges
    /// with `end > start`, non-nil unique flow ids, http(s) store URLs without embedded
    /// credentials, and sane SCTE-35 cues. Reports the first problem found, in item order.
    /// Does not contact any store.
    pub fn validate(&self) -> Result<(), PlaylistError> {
        validate::validate_playlist(self)
    }

    /// Nominal duration of each item in ns (`end - start` of its timerange).
    /// Fails like [`validate`](Self::validate) on a bad timerange.
    pub fn item_durations_ns(&self) -> Result<Vec<i64>, PlaylistError> {
        self.items
            .iter()
            .enumerate()
            .map(|(i, it)| validate::item_duration_ns(i, it))
            .collect()
    }
}

/// One media object (a TS segment) of a flow, as resolved from a TAMS store.
/// Shared contract between `tams-client` (produces) and `playout-pipeline` (consumes).
#[derive(Debug, Clone, PartialEq)]
pub struct MediaSegment {
    pub object_id: String,
    /// Presigned GET URLs, tried in order. Never contain credentials we own; may expire.
    pub urls: Vec<String>,
    /// Start of this segment on the flow timeline (TAI nanoseconds).
    pub start_ns: i64,
    /// End (exclusive) on the flow timeline (TAI nanoseconds).
    pub end_ns: i64,
    /// Offset to add to the object's own timestamps to get flow time (TAMS `ts_offset`), ns.
    pub ts_offset_ns: i64,
    /// Portion of the object actually used, in object time (TAMS `object_timerange`), if partial.
    pub object_range_ns: Option<(i64, i64)>,
}

/// Properties of the flow needed to check the program format (ADR §11).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FlowFormat {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<(u32, u32)>,
    pub video_codec: Option<String>,
    pub container: Option<String>,
    pub audio_channels: Option<u32>,
    pub audio_sample_rate: Option<u32>,
}

/// A playlist item resolved to concrete media: ordered segments plus exact trim,
/// ready to be played. Produced by `tams-client`, consumed by `playout-pipeline`.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedClip {
    pub item_id: String,
    pub format: FlowFormat,
    /// Segments in presentation order covering at least [in_ns, out_ns).
    pub segments: Vec<MediaSegment>,
    /// Exact in/out on the flow timeline (TAI ns) requested by the playlist item.
    pub in_ns: i64,
    pub out_ns: i64,
}

impl ResolvedClip {
    pub fn duration_ns(&self) -> i64 {
        self.out_ns - self.in_ns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example() {
        let s = include_str!("../../../examples/playlist.json");
        let p = Playlist::from_json(s).unwrap();
        assert_eq!(p.items.len(), 2);
        assert_eq!(p.revision, 1);
        assert_eq!(p.items[0].scte35.len(), 2);
    }
}
