//! GStreamer pipelines: clip decode -> program bus -> (MPEG-TS/SRT, WHEP monitor).
//! See docs/ARCHITECTURE.md.

pub fn init() -> anyhow::Result<()> {
    gstreamer::init()?;
    Ok(())
}
