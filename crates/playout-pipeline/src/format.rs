//! The fixed program format (ADR 0001 §3, §11).

use gstreamer as gst;
use std::fmt;
use std::str::FromStr;

/// Samples per audio chunk pushed to the program (one AAC frame).
pub const AUDIO_CHUNK_SAMPLES: u64 = 1024;
/// Bytes per sample per channel in the raw program audio (F32LE).
pub const AUDIO_BYTES_PER_SAMPLE: usize = 4;

/// Program output format. All clips must match it exactly; nothing is scaled or
/// frame-rate converted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramFormat {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub sample_rate: u32,
    pub channels: u32,
}

impl Default for ProgramFormat {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps_num: 25,
            fps_den: 1,
            sample_rate: 48_000,
            channels: 2,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error(
    "invalid format '{0}': expected WIDTHxHEIGHT@FPS, e.g. 1280x720@25 or 1920x1080@30000/1001"
)]
pub struct FormatParseError(pub String);

impl FromStr for ProgramFormat {
    type Err = FormatParseError;

    /// Parses `WxH@FPS` where FPS is an integer, a fraction (`30000/1001`) or one of the
    /// NTSC shorthands `29.97`, `59.94`, `23.976`. Audio stays 48 kHz stereo.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || FormatParseError(s.to_string());
        let (dims, fps) = s.split_once('@').ok_or_else(err)?;
        let (w, h) = dims.split_once(['x', 'X']).ok_or_else(err)?;
        let width: u32 = w.trim().parse().map_err(|_| err())?;
        let height: u32 = h.trim().parse().map_err(|_| err())?;
        let fps = fps.trim();
        let (fps_num, fps_den) = if let Some((n, d)) = fps.split_once('/') {
            (n.parse().map_err(|_| err())?, d.parse().map_err(|_| err())?)
        } else {
            match fps {
                "23.976" | "23.98" => (24000, 1001),
                "29.97" => (30000, 1001),
                "59.94" => (60000, 1001),
                _ => (fps.parse().map_err(|_| err())?, 1),
            }
        };
        if width == 0
            || height == 0
            || fps_num == 0
            || fps_den == 0
            || width % 2 != 0
            || height % 2 != 0
        {
            return Err(err());
        }
        Ok(Self {
            width,
            height,
            fps_num,
            fps_den,
            ..Self::default()
        })
    }
}

impl fmt::Display for ProgramFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}@", self.width, self.height)?;
        if self.fps_den == 1 {
            write!(f, "{}", self.fps_num)?;
        } else {
            write!(f, "{}/{}", self.fps_num, self.fps_den)?;
        }
        write!(f, " {} Hz {}ch", self.sample_rate, self.channels)
    }
}

impl ProgramFormat {
    /// The program format as a flow description (what a conforming TAMS flow must match).
    pub fn flow_format(&self) -> playout_core::FlowFormat {
        playout_core::FlowFormat {
            width: Some(self.width),
            height: Some(self.height),
            frame_rate: Some((self.fps_num, self.fps_den)),
            video_codec: Some("video/h264".into()),
            container: Some("video/mp2t".into()),
            audio_channels: Some(self.channels),
            audio_sample_rate: Some(self.sample_rate),
        }
    }

    /// Raw video caps fed to the program (I420, fixed size and rate).
    pub fn video_caps(&self) -> gst::Caps {
        gst::Caps::builder("video/x-raw")
            .field("format", "I420")
            .field("width", self.width as i32)
            .field("height", self.height as i32)
            .field(
                "framerate",
                gst::Fraction::new(self.fps_num as i32, self.fps_den as i32),
            )
            .build()
    }

    /// Raw audio caps fed to the program (F32LE interleaved).
    pub fn audio_caps(&self) -> gst::Caps {
        gst::Caps::builder("audio/x-raw")
            .field("format", "F32LE")
            .field("layout", "interleaved")
            .field("rate", self.sample_rate as i32)
            .field("channels", self.channels as i32)
            .build()
    }

    /// Running time of video frame number `n` (exact, no drift for NTSC rates).
    pub fn video_pts(&self, n: u64) -> gst::ClockTime {
        gst::ClockTime::from_nseconds(
            n.saturating_mul(self.fps_den as u64)
                .saturating_mul(1_000_000_000)
                / self.fps_num as u64,
        )
    }

    pub fn frame_duration(&self) -> gst::ClockTime {
        self.video_pts(1)
    }

    /// Running time of audio sample number `n`.
    pub fn audio_pts(&self, n: u64) -> gst::ClockTime {
        gst::ClockTime::from_nseconds(n.saturating_mul(1_000_000_000) / self.sample_rate as u64)
    }

    pub fn audio_chunk_bytes(&self) -> usize {
        AUDIO_CHUNK_SAMPLES as usize * self.channels as usize * AUDIO_BYTES_PER_SAMPLE
    }

    /// One black I420 frame (limited-range black), without timestamps.
    pub fn black_frame(&self) -> gst::Buffer {
        let (w, h) = (self.width as usize, self.height as usize);
        let y = w * h;
        let c = (w / 2) * (h / 2);
        let mut data = vec![16u8; y];
        data.extend(std::iter::repeat_n(128u8, 2 * c));
        gst::Buffer::from_mut_slice(data)
    }

    /// One audio chunk of silence, without timestamps.
    pub fn silence_chunk(&self) -> gst::Buffer {
        gst::Buffer::from_mut_slice(vec![0u8; self.audio_chunk_bytes()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_formats() {
        let f: ProgramFormat = "1280x720@25".parse().unwrap();
        assert_eq!(
            (f.width, f.height, f.fps_num, f.fps_den),
            (1280, 720, 25, 1)
        );
        let f: ProgramFormat = "1920x1080@29.97".parse().unwrap();
        assert_eq!((f.fps_num, f.fps_den), (30000, 1001));
        let f: ProgramFormat = "640x360@30000/1001".parse().unwrap();
        assert_eq!((f.fps_num, f.fps_den), (30000, 1001));
        assert!("1280x720".parse::<ProgramFormat>().is_err());
        assert!("0x720@25".parse::<ProgramFormat>().is_err());
        assert!("1281x720@25".parse::<ProgramFormat>().is_err());
        assert!("axb@25".parse::<ProgramFormat>().is_err());
    }

    #[test]
    fn pts_grid_has_no_drift() {
        let f: ProgramFormat = "1920x1080@30000/1001".parse().unwrap();
        // 30000 frames at 30000/1001 fps is exactly 1001 s.
        assert_eq!(f.video_pts(30000), gst::ClockTime::from_seconds(1001));
        let f = ProgramFormat::default();
        assert_eq!(f.frame_duration(), gst::ClockTime::from_mseconds(40));
        assert_eq!(f.audio_pts(48_000), gst::ClockTime::from_seconds(1));
    }

    #[test]
    fn fill_buffers_have_right_size() {
        gst::init().unwrap();
        let f = ProgramFormat::default();
        assert_eq!(f.black_frame().size(), 1280 * 720 * 3 / 2);
        assert_eq!(f.silence_chunk().size(), 1024 * 2 * 4);
    }
}
