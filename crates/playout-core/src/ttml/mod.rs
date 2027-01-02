//! DVB-TTML subtitles (ETSI EN 303 560 V1.1.1, issue #37): pure re-timing, splitting and
//! byte encoding, the subtitle counterpart of [`crate::scte35`]. No I/O, no GStreamer, no
//! external XML crate.
//!
//! * [`TtmlDocument::parse`]: a strict, bounded in-crate reader ([`xml`]) for the TTML subset
//!   used by EBU-TT-D and IMSC1 Text: media time base, `par` containers, `begin`/`end`/`dur`
//!   on `body`/`div`/`p`/`span`/`set` with inheritance, clock and offset time expressions with
//!   `ttp:frameRate`/`ttp:frameRateMultiplier`/`ttp:subFrameRate`/`ttp:tickRate` ([`time`],
//!   exact integer ns, checked arithmetic including rounding). No DOCTYPE, no entity
//!   expansion, hard limits on size, depth, nodes, attributes and namespace bindings.
//!   Malformed or unsupported input returns a [`TtmlError`], never a panic.
//! * [`item_documents`]: the TTML segments of one track of one item -> contiguous,
//!   self-contained documents on the program timeline, clipped to each segment's timerange
//!   and `object_timerange` and to the item's in/out, each active for at most 5 s
//!   (§5.2.3.3), with [`EMPTY_DOCUMENT`] where there is no text (§5.2.3.5). Only the styles
//!   and regions the kept content refers to are kept (with style chaining). A broken,
//!   unsupported, oversized or over-budget segment is reported and its stretch gets empty
//!   documents, so the track never stalls. The work per segment is bounded; see [`render`].
//! * [`empty_documents`]: empty documents for stretches without an item (black/silence).
//! * [`pes_data_field`] / [`TtmlSubtitlingDescriptor::encode`]: the `PES_data_field`
//!   (table 16) and the PMT descriptor (table 1), byte-identical to the spike
//!   (`playout-pipeline/tests/spike_ttml.rs`). One document must fit one PES
//!   ([`MAX_TTML_DOCUMENT_BYTES`]); GStreamer 1.26 splits larger non-video PES.
//!
//! Everything is per track and takes the language as a parameter; PID allocation (one PID per
//! language, or one PID with a changing PMT language) is the caller's decision.
//!
//! Time model: TTML media times in a segment are object time; `object + ts_offset = flow`;
//! `flow - in + program_start = program`. Output documents use whole ms on the program
//! timeline; the pipeline sets the PES PTS from [`SubtitleDocument::begin_ns`] and the
//! `segment_mediatime` from [`SubtitleDocument::segment_mediatime`] (the same instant).

mod document;
mod pes;
pub mod render;
pub mod time;
pub mod xml;

pub use document::TtmlDocument;
pub use pes::{
    pes_data_field, PesError, TtmlSubtitlingDescriptor, EXTENSION_DESCRIPTOR_TAG,
    MAX_PES_DATA_FIELD, MAX_PES_PACKET_LENGTH, MAX_SEGMENT_MEDIATIME, MAX_TTML_DOCUMENT_BYTES,
    PES_DATA_FIELD_OVERHEAD, PES_HEADER_OVERHEAD, PROFILE_DEFAULT, PURPOSE_SAME_LANG_DIALOGUE,
    SEGMENT_TYPE_TTML, TTML_DESCRIPTOR_TAG_EXTENSION, TTS_UNKNOWN,
};
pub use render::{
    clock_time, empty_documents, item_documents, EmptyDocuments, ItemPlacement, ItemSubtitles,
    SegmentError, SubtitleDocument, TtmlInput, MAX_ITEM_DURATION_NS, MAX_SEGMENT_WORK,
    WORK_PER_NODE,
};

/// TTML namespace.
pub const NS_TT: &str = "http://www.w3.org/ns/ttml";
/// TTML parameter namespace (`ttp:`).
pub const NS_TTP: &str = "http://www.w3.org/ns/ttml#parameter";

/// The empty document recommended by EN 303 560 §5.2.3.5.
pub const EMPTY_DOCUMENT: &str = r#"<tt xml:lang="" xmlns="http://www.w3.org/ns/ttml" />"#;

/// Longest activity of one document (EN 303 560 §5.2.3.3), ms.
pub const MAX_DOCUMENT_DURATION_MS: i64 = 5_000;

/// Why a TTML segment could not be used (or only partly). The caller falls back to empty
/// documents.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TtmlError {
    /// Not well-formed XML (or outside the accepted subset, e.g. a DOCTYPE).
    #[error("malformed XML at byte {offset}: {reason}")]
    Xml {
        /// Byte offset in the input.
        offset: usize,
        /// What is wrong.
        reason: String,
    },
    /// Input over [`xml::MAX_INPUT_BYTES`].
    #[error("TTML input of {bytes} bytes exceeds {max}")]
    TooLarge {
        /// Input size.
        bytes: usize,
        /// Limit.
        max: usize,
    },
    /// Well-formed XML but not a TTML document.
    #[error("not a TTML document: {0}")]
    NotTtml(String),
    /// Valid TTML outside the supported subset (e.g. `timeContainer="seq"`, SMPTE time base).
    #[error("unsupported TTML: {0}")]
    Unsupported(String),
    /// A time expression or timing parameter could not be parsed, or overflows.
    #[error("invalid time expression {expr:?}: {reason}")]
    Time {
        /// The expression (truncated to 64 chars).
        expr: String,
        /// What is wrong.
        reason: String,
    },
    /// A split document would not fit one PES.
    #[error("TTML document of {bytes} bytes exceeds {max} (one PES)")]
    DocumentTooLarge {
        /// Document size (at least; rendering stops at the limit).
        bytes: usize,
        /// [`MAX_TTML_DOCUMENT_BYTES`].
        max: usize,
    },
    /// Splitting the segment needs more than [`MAX_SEGMENT_WORK`] work units (too much
    /// content active across too many change points).
    #[error("splitting the segment needs more than {limit} work units")]
    WorkBudget {
        /// [`MAX_SEGMENT_WORK`].
        limit: u64,
    },
    /// Invalid item placement passed to [`item_documents`], or a segment whose `ts_offset`
    /// puts its object time outside `i64`.
    #[error("invalid placement: {0}")]
    Placement(String),
}

#[cfg(test)]
mod tests;
