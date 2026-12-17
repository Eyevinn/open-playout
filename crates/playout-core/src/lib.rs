//! Playlist model and validation. No GStreamer or network dependencies.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum PlaylistError {
    #[error("invalid playlist json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("playlist has no items")]
    Empty,
    #[error("item {0}: timerange end must be after start")]
    BadTimerange(usize),
}

/// Reference to media in a TAMS store (Time-addressable Media Store).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TamsRef {
    /// Base URL of the TAMS service, e.g. https://tams.example.com
    pub store: String,
    /// Flow id (video flow). Audio flows are resolved via the flow's source collection
    /// or listed explicitly in `audio_flows`.
    pub flow_id: Uuid,
    #[serde(default)]
    pub audio_flows: Vec<Uuid>,
    /// TAMS timerange string, e.g. "[0:0_10:0)". Parsed in tams-client.
    pub timerange: String,
}

/// Where an offset is measured from.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CueAnchor {
    ItemStart,
    ItemEnd,
}

/// SCTE-35 cue generated from the playlist (ADR 0001 §12).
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
    pub fn from_json(s: &str) -> Result<Self, PlaylistError> {
        let p: Playlist = serde_json::from_str(s)?;
        p.validate()?;
        Ok(p)
    }

    pub fn validate(&self) -> Result<(), PlaylistError> {
        if self.items.is_empty() {
            return Err(PlaylistError::Empty);
        }
        Ok(())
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
