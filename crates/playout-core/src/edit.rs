//! Live playlist edits (ADR 0001 §12, M3): vocabulary and the pure [`apply`] function
//! `(Playlist, EditRequest, HorizonView) -> Result<Playlist, EditRejection>`.
//!
//! **Status: Phase 0 stub.** [`apply`] currently returns [`EditRejection::NotImplemented`]; the
//! types are final (names may still change until the scheduler slice M3a lands).
//!
//! Semantics:
//! * Optimistic concurrency: `if_match` must equal the current [`crate::Playlist::revision`]
//!   or the edit is rejected with [`EditRejection::RevisionMismatch`] (HTTP 409, `revision_conflict`).
//! * Atomicity: an edit either applies completely (revision + 1) or not at all.
//! * Frozen horizon: items reported frozen by
//!   [`Scheduler::editability`](crate::scheduler::Scheduler::editability) may not be touched
//!   unless `take` is set, which requests an explicit immediate cut.

use crate::scheduler::HorizonView;
use crate::{Playlist, PlaylistItem};
use serde::{Deserialize, Serialize};

/// Frozen-horizon configuration: items starting within `duration_ns` of "now", plus the
/// on-air and pre-rolled items, cannot be edited without an explicit take (default 10 s).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenHorizon {
    /// Horizon length in nanoseconds.
    pub duration_ns: i64,
}

impl Default for FrozenHorizon {
    fn default() -> Self {
        Self {
            duration_ns: 10_000_000_000,
        }
    }
}

/// Where to insert items.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InsertPosition {
    /// Before the item with this id.
    Before(String),
    /// After the item with this id.
    After(String),
    /// At this index (0 = first).
    Index(usize),
}

/// One atomic edit operation on a playlist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EditOp {
    /// Replace the whole playlist content (items, name, loop); id is kept.
    Replace {
        /// New playlist; its `revision` is ignored and set by the server.
        playlist: Playlist,
    },
    /// Insert items at a position.
    Insert {
        /// Where to insert.
        at: InsertPosition,
        /// Items to insert, in order.
        items: Vec<PlaylistItem>,
    },
    /// Remove items by id.
    Remove {
        /// Ids to remove.
        item_ids: Vec<String>,
    },
    /// Replace one item, keeping its position.
    ReplaceItem {
        /// Id of the item to replace.
        item_id: String,
        /// The new item (its id may differ).
        item: PlaylistItem,
    },
    /// Append items at the end.
    Append {
        /// Items to append, in order.
        items: Vec<PlaylistItem>,
    },
}

/// A request to edit a playlist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditRequest {
    /// Revision the client based the edit on (`If-Match`). `None` = unconditional.
    #[serde(default)]
    pub if_match: Option<u64>,
    /// Allow touching frozen items by cutting immediately (explicit take/cut).
    #[serde(default)]
    pub take: bool,
    /// The operation.
    #[serde(flatten)]
    pub op: EditOp,
}

/// Why an edit is rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum EditRejection {
    /// `if_match` differs from the current revision.
    RevisionMismatch {
        /// Current revision.
        current: u64,
    },
    /// The edit touches items inside the frozen horizon and `take` was not set.
    TouchesFrozenItems {
        /// Ids of the frozen items concerned.
        item_ids: Vec<String>,
        /// Items starting before this timeline time (ns) are frozen.
        frozen_until_ns: i64,
    },
    /// A referenced item id does not exist.
    UnknownItem {
        /// The id.
        item_id: String,
    },
    /// The resulting playlist is invalid.
    Invalid {
        /// Validation message.
        message: String,
    },
    /// Stub marker: the operation is not implemented yet. Removed when [`apply`] lands (M3a).
    NotImplemented,
}

/// Apply `req` to `pl` and return the new playlist with `revision + 1`, or reject it.
///
/// Pure and atomic: on `Err` nothing changed. Accepted iff `req.if_match` (when present) equals
/// `pl.revision` and the frozen prefix of `view` (ids and content, including cues) is unchanged,
/// or `req.take` is set. The resulting playlist is validated.
///
/// **Phase 0 stub:** always returns [`EditRejection::NotImplemented`].
pub fn apply(
    pl: &Playlist,
    req: &EditRequest,
    view: &HorizonView,
) -> Result<Playlist, EditRejection> {
    let _ = (pl, req, view);
    Err(EditRejection::NotImplemented)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_stub_rejects() {
        let pl = Playlist {
            id: "p".into(),
            revision: 1,
            name: None,
            loop_playlist: false,
            items: vec![],
        };
        let view = HorizonView {
            now_ns: 0,
            frozen_until_ns: 0,
            items: vec![],
        };
        let req = EditRequest {
            if_match: Some(1),
            take: false,
            op: EditOp::Append { items: vec![] },
        };
        assert_eq!(apply(&pl, &req, &view), Err(EditRejection::NotImplemented));
    }
}
