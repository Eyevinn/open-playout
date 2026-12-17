//! GStreamer pipelines: clip decode -> persistent program pipeline -> MPEG-TS over SRT.
//! See docs/ARCHITECTURE.md and ADR 0001 §2, §5, §11.
//!
//! * [`ProgramPipeline`]: appsrc -> x264 (CBR) + AAC -> mpegtsmux (CBR, PCR) -> srtsink.
//! * [`ClipDecoder`]: decodes one clip, validates it against the [`ProgramFormat`].
//! * [`Playout`]: the engine that re-stamps, fills and feeds the program; exposes status.

pub mod clip;
pub mod engine;
pub mod format;
pub mod program;
mod queue;
pub mod srt;
pub mod status;

pub use clip::{probe, validate, ClipDecoder, ClipError, ClipSpec, MediaInfo, QueueSizes};
pub use engine::{ClipSource, Playout, PlayoutConfig, SingleFile};
pub use format::ProgramFormat;
pub use program::{Output, ProgramConfig, ProgramPipeline};
pub use srt::{SrtConfig, SrtUriError};
pub use status::{CurrentItem, OutputState, PlayState, PlayoutStatus, StatusHandle};

pub fn init() -> anyhow::Result<()> {
    gstreamer::init()?;
    Ok(())
}
