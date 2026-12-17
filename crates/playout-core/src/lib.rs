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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlaylistItem {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    pub tams: TamsRef,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Playlist {
    pub id: String,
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
    }
}
