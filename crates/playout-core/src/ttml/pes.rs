//! EN 303 560 V1.1.1 byte encoders: the `PES_data_field` (§5.2.2.2.1 table 16) and the
//! `TTML_subtitling_descriptor` (§5.2.1.1 table 1). Byte-identical to what
//! `playout-pipeline/tests/spike_ttml.rs` proved through `mpegtsmux`.

use crate::scte35::crc32_mpeg2;

/// `segment_type` of an uncompressed TTML document (table 17).
pub const SEGMENT_TYPE_TTML: u8 = 0x01;
/// `dvb_ttml_profile` of the default conformance point (EBU-TT-D with constraints or IMSC1
/// Text, table 5).
pub const PROFILE_DEFAULT: u8 = 0x00;
/// `subtitle_purpose` "same-language dialogue" (table 2), as used by the spike.
pub const PURPOSE_SAME_LANG_DIALOGUE: u8 = 0x00;
/// `TTS_suitability` "unknown" (table 3), as used by the spike.
pub const TTS_UNKNOWN: u8 = 0x0;
/// `descriptor_tag` of the DVB extension descriptor.
pub const EXTENSION_DESCRIPTOR_TAG: u8 = 0x7F;
/// `descriptor_tag_extension` of the TTML_subtitling_descriptor.
pub const TTML_DESCRIPTOR_TAG_EXTENSION: u8 = 0x20;

/// Largest value of the 16-bit `PES_packet_length` (bytes after the length field).
pub const MAX_PES_PACKET_LENGTH: usize = 65_535;
/// PES bytes counted by `PES_packet_length` before the payload, as `mpegtsmux` writes them for
/// this stream (stream_id 0xBD, full header): 2 flag bytes + `PES_header_data_length` (3)
/// + PTS (5, `PTS_DTS_flags = 10`, table 15). No DTS, ESCR or other optional fields.
pub const PES_HEADER_OVERHEAD: usize = 3 + 5;
/// Largest `PES_data_field` that fits one PES: 65535 - 8 = 65527 bytes.
pub const MAX_PES_DATA_FIELD: usize = MAX_PES_PACKET_LENGTH - PES_HEADER_OVERHEAD;
/// `PES_data_field` bytes around the document: segment_mediatime (6) + num_of_segments (1)
/// + segment_type (1) + segment_length (2) + CRC_32 (4).
pub const PES_DATA_FIELD_OVERHEAD: usize = 6 + 1 + 1 + 2 + 4;
/// Largest TTML document that fits one PES: 65527 - 14 = 65513 bytes (GStreamer 1.26 splits
/// larger non-video PES, and EN 303 560 §5.2.2.2.2 requires one segment per PES).
pub const MAX_TTML_DOCUMENT_BYTES: usize = MAX_PES_DATA_FIELD - PES_DATA_FIELD_OVERHEAD;
/// Largest `segment_mediatime` (48 bits).
pub const MAX_SEGMENT_MEDIATIME: u64 = (1 << 48) - 1;

/// Encoder errors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PesError {
    /// The document would not fit one PES.
    #[error("TTML document of {bytes} bytes does not fit one PES (max {max})")]
    TooLarge {
        /// Document size.
        bytes: usize,
        /// [`MAX_TTML_DOCUMENT_BYTES`].
        max: usize,
    },
    /// The document is empty (send [`super::EMPTY_DOCUMENT`] instead).
    #[error("empty TTML document")]
    Empty,
    /// `segment_mediatime` does not fit 48 bits.
    #[error("segment_mediatime {0} exceeds 48 bits")]
    Mediatime(u64),
    /// Descriptor configuration out of range.
    #[error("invalid TTML_subtitling_descriptor: {0}")]
    Descriptor(String),
}

/// `PES_data_field` (table 16) with one uncompressed TTML segment: `segment_mediatime` (48 bits,
/// 100 us units), `num_of_segments` = 1, `segment_type` 0x01, `segment_length`, the document,
/// `CRC_32` (MPEG-2) over everything before it. No `data_identifier` prefix.
pub fn pes_data_field(mediatime_100us: u64, doc: &[u8]) -> Result<Vec<u8>, PesError> {
    if mediatime_100us > MAX_SEGMENT_MEDIATIME {
        return Err(PesError::Mediatime(mediatime_100us));
    }
    if doc.is_empty() {
        return Err(PesError::Empty);
    }
    if doc.len() > MAX_TTML_DOCUMENT_BYTES {
        return Err(PesError::TooLarge {
            bytes: doc.len(),
            max: MAX_TTML_DOCUMENT_BYTES,
        });
    }
    let mut f = Vec::with_capacity(doc.len() + PES_DATA_FIELD_OVERHEAD);
    f.extend_from_slice(&mediatime_100us.to_be_bytes()[2..]);
    f.push(1);
    f.push(SEGMENT_TYPE_TTML);
    f.extend_from_slice(&(doc.len() as u16).to_be_bytes());
    f.extend_from_slice(doc);
    let crc = crc32_mpeg2(&f);
    f.extend_from_slice(&crc.to_be_bytes());
    Ok(f)
}

/// Configuration of a `TTML_subtitling_descriptor` (table 1) for one subtitle track.
/// No fonts, no qualifier, no text; one profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TtmlSubtitlingDescriptor {
    /// ISO 639-2 code, 3 lowercase ASCII letters (as validated for `SubtitleFlow::lang`).
    pub lang: String,
    /// `subtitle_purpose` (6 bits), e.g. [`PURPOSE_SAME_LANG_DIALOGUE`].
    pub purpose: u8,
    /// `TTS_suitability` (2 bits), e.g. [`TTS_UNKNOWN`].
    pub tts_suitability: u8,
    /// `dvb_ttml_profile`, normally [`PROFILE_DEFAULT`].
    pub profile: u8,
}

impl TtmlSubtitlingDescriptor {
    /// Same-language dialogue, TTS unknown, default profile: what the spike signalled.
    pub fn new(lang: &str) -> Self {
        TtmlSubtitlingDescriptor {
            lang: lang.to_string(),
            purpose: PURPOSE_SAME_LANG_DIALOGUE,
            tts_suitability: TTS_UNKNOWN,
            profile: PROFILE_DEFAULT,
        }
    }

    /// The complete descriptor bytes, tag and length included.
    pub fn encode(&self) -> Result<Vec<u8>, PesError> {
        let l = self.lang.as_bytes();
        if l.len() != 3 || !l.iter().all(|b| b.is_ascii_lowercase()) {
            return Err(PesError::Descriptor(format!(
                "lang {:?} must be 3 lowercase ASCII letters",
                self.lang
            )));
        }
        if self.purpose > 0x3F {
            return Err(PesError::Descriptor(format!(
                "subtitle_purpose {:#x} exceeds 6 bits",
                self.purpose
            )));
        }
        if self.tts_suitability > 0x3 {
            return Err(PesError::Descriptor(format!(
                "TTS_suitability {:#x} exceeds 2 bits",
                self.tts_suitability
            )));
        }
        let body = [
            TTML_DESCRIPTOR_TAG_EXTENSION,
            l[0],
            l[1],
            l[2],
            (self.purpose << 2) | self.tts_suitability,
            // essential_font_usage_flag 0, qualifier_present_flag 0, reserved 00,
            // dvb_ttml_profile_count 1.
            0x01,
            self.profile,
            0x00, // text_length
        ];
        let mut d = Vec::with_capacity(2 + body.len());
        d.push(EXTENSION_DESCRIPTOR_TAG);
        d.push(body.len() as u8);
        d.extend_from_slice(&body);
        Ok(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verbatim copy of the spike's stand-in encoder (`spike_ttml.rs`), the proven reference.
    fn spike_pes_data_field(mediatime_100us: u64, doc: &[u8]) -> Vec<u8> {
        let mut f = mediatime_100us.to_be_bytes()[2..].to_vec();
        f.push(1);
        f.push(0x01);
        f.extend((doc.len() as u16).to_be_bytes());
        f.extend(doc);
        let crc = crc32_mpeg2(&f);
        f.extend(crc.to_be_bytes());
        f
    }

    const EMPTY: &[u8] = br#"<tt xml:lang="" xmlns="http://www.w3.org/ns/ttml" />"#;

    #[test]
    fn pes_data_field_matches_spike_bytes() {
        let doc = br#"<?xml version="1.0" encoding="UTF-8"?><tt xmlns="http://www.w3.org/ns/ttml" xml:lang="sv"><body><div><p begin="1.0s" end="1.5s">Undertext 1/0: r\xc3\xa4ksm\xc3\xb6rg\xc3\xa5s</p></div></body></tt>"#;
        for (i, d) in [(1u64, &doc[..]), (3, EMPTY)] {
            let got = pes_data_field(i * 10_000, d).unwrap();
            assert_eq!(got, spike_pes_data_field(i * 10_000, d));
            assert_eq!(crc32_mpeg2(&got), 0, "CRC over the whole field is 0");
        }
        // Fixed header bytes for the empty document at 3 s (30000 x 100 us).
        let got = pes_data_field(30_000, EMPTY).unwrap();
        assert_eq!(
            &got[..10],
            &[
                0x00,
                0x00,
                0x00,
                0x00,
                0x75,
                0x30,
                0x01,
                0x01,
                0x00,
                EMPTY.len() as u8
            ]
        );
        assert_eq!(&got[10..10 + EMPTY.len()], EMPTY);
        assert_eq!(got.len(), EMPTY.len() + PES_DATA_FIELD_OVERHEAD);
        let crc = crc32_mpeg2(&got[..got.len() - 4]);
        assert_eq!(&got[got.len() - 4..], &crc.to_be_bytes());
    }

    #[test]
    fn mediatime_uses_48_bits() {
        let got = pes_data_field(MAX_SEGMENT_MEDIATIME, EMPTY).unwrap();
        assert_eq!(&got[..6], &[0xFF; 6]);
        assert_eq!(
            pes_data_field(MAX_SEGMENT_MEDIATIME + 1, EMPTY),
            Err(PesError::Mediatime(MAX_SEGMENT_MEDIATIME + 1))
        );
    }

    #[test]
    fn size_limit_is_one_pes() {
        assert_eq!(MAX_PES_DATA_FIELD, 65_527);
        assert_eq!(MAX_TTML_DOCUMENT_BYTES, 65_513);
        let max = vec![b'x'; MAX_TTML_DOCUMENT_BYTES];
        let f = pes_data_field(0, &max).unwrap();
        assert_eq!(f.len(), MAX_PES_DATA_FIELD);
        assert!(f.len() + PES_HEADER_OVERHEAD <= MAX_PES_PACKET_LENGTH);
        let over = vec![b'x'; MAX_TTML_DOCUMENT_BYTES + 1];
        assert_eq!(
            pes_data_field(0, &over),
            Err(PesError::TooLarge {
                bytes: MAX_TTML_DOCUMENT_BYTES + 1,
                max: MAX_TTML_DOCUMENT_BYTES
            })
        );
        assert_eq!(pes_data_field(0, b""), Err(PesError::Empty));
    }

    #[test]
    fn descriptor_matches_spike_bytes() {
        let d = TtmlSubtitlingDescriptor::new("swe").encode().unwrap();
        assert_eq!(
            d,
            [0x7F, 0x08, 0x20, b's', b'w', b'e', 0x00, 0x01, 0x00, 0x00]
        );
        let d = TtmlSubtitlingDescriptor {
            purpose: 0x3F,
            tts_suitability: 0x2,
            ..TtmlSubtitlingDescriptor::new("eng")
        }
        .encode()
        .unwrap();
        assert_eq!(d[6], 0xFE);
    }

    #[test]
    fn descriptor_rejects_bad_config() {
        for (lang, purpose, tts) in [
            ("sv", 0, 0),
            ("SWE", 0, 0),
            ("swed", 0, 0),
            ("sw\u{e9}", 0, 0),
            ("swe", 0x40, 0),
            ("swe", 0, 4),
        ] {
            let d = TtmlSubtitlingDescriptor {
                purpose,
                tts_suitability: tts,
                ..TtmlSubtitlingDescriptor::new(lang)
            };
            assert!(d.encode().is_err(), "{lang} {purpose} {tts}");
        }
    }
}
