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
