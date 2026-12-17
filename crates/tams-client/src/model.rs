//! TAMS wire models (flows, segments) and their parsing into the shared
//! `playout-core` types. Parsing is tolerant of absent optional fields but
//! strict about what the playout depends on (timeranges, object ids).
//!
//! Shapes follow what `eyevinn-tams-gateway` returns and what Eyevinn/strom
//! (`backend/src/tams/client.rs`, `.../replay/source/tams.rs`) and
//! Eyevinn/open-replay (`src/lib/tams.ts`) parse (Apache-2.0).

use crate::error::{TamsError, UnavailableKind};
use crate::secret::redact_url;
use crate::timerange::{parse_timestamp, TimeRange};
use playout_core::MediaSegment;
use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const FORMAT_VIDEO: &str = "urn:x-nmos:format:video";
pub const FORMAT_AUDIO: &str = "urn:x-nmos:format:audio";
pub const FORMAT_DATA: &str = "urn:x-nmos:format:data";
pub const FORMAT_MULTI: &str = "urn:x-nmos:format:multi";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowKind {
    Video,
    Audio,
    Data,
    Multi,
    Other(String),
}

impl FlowKind {
    fn parse(s: &str) -> FlowKind {
        match s {
            FORMAT_VIDEO => FlowKind::Video,
            FORMAT_AUDIO => FlowKind::Audio,
            FORMAT_DATA => FlowKind::Data,
            FORMAT_MULTI => FlowKind::Multi,
            o => FlowKind::Other(o.to_string()),
        }
    }
}

/// The parts of `essence_parameters` the playout cares about.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EssenceParameters {
    pub frame_rate: Option<(u32, u32)>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
}

/// One member of a multi flow's `flow_collection`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionMember {
    pub id: String,
    pub role: Option<String>,
    /// `container_mapping.audio_track` was present.
    pub is_audio_track: bool,
    /// Channel count given in `container_mapping.audio_track`, if any.
    pub audio_track_channels: Option<u32>,
    pub track_index: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flow {
    pub id: String,
    pub source_id: Option<String>,
    pub kind: FlowKind,
    pub codec: Option<String>,
    pub container: Option<String>,
    pub essence: EssenceParameters,
    pub collection: Vec<CollectionMember>,
    /// The flow's own `timerange` metadata when the store reports one (gateway 0.3.0 may
    /// not). An end bound means the flow is closed (no more segments will be appended).
    pub timerange: Option<TimeRange>,
}

fn u32_of(v: &Value) -> Option<u32> {
    v.as_u64().and_then(|n| u32::try_from(n).ok())
}

fn parse_frame_rate(v: &Value) -> Option<(u32, u32)> {
    let (n, d) = match v {
        Value::Object(o) => (
            u32_of(o.get("numerator")?)?,
            o.get("denominator").and_then(u32_of).unwrap_or(1),
        ),
        Value::String(s) => match s.split_once('/') {
            Some((n, d)) => (n.trim().parse().ok()?, d.trim().parse().ok()?),
            None => (s.trim().parse().ok()?, 1),
        },
        Value::Number(n) => (u32::try_from(n.as_u64()?).ok()?, 1),
        _ => return None,
    };
    (n > 0 && d > 0).then_some((n, d))
}

fn nonempty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

impl Flow {
    pub fn parse(v: &Value) -> Result<Flow, TamsError> {
        let id = nonempty_str(v.get("id"))
            .ok_or_else(|| TamsError::unavailable(UnavailableKind::Protocol, "flow without id"))?;
        let ep = v.get("essence_parameters");
        let get = |k: &str| ep.and_then(|e| e.get(k));
        let essence = EssenceParameters {
            frame_rate: get("frame_rate").and_then(parse_frame_rate),
            width: get("frame_width").and_then(u32_of),
            height: get("frame_height").and_then(u32_of),
            sample_rate: get("sample_rate").and_then(u32_of),
            channels: get("channels").and_then(u32_of),
        };
        let collection = v
            .get("flow_collection")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(parse_member).collect())
            .unwrap_or_default();
        Ok(Flow {
            id,
            source_id: nonempty_str(v.get("source_id")),
            kind: FlowKind::parse(v.get("format").and_then(Value::as_str).unwrap_or("")),
            codec: nonempty_str(v.get("codec")),
            container: nonempty_str(v.get("container")),
            essence,
            collection,
            timerange: v
                .get("timerange")
                .and_then(Value::as_str)
                .and_then(|t| t.parse::<TimeRange>().ok()),
        })
    }
}

fn parse_member(v: &Value) -> Option<CollectionMember> {
    // v6 style: plain id strings; v7 style: { id, role, container_mapping }.
    if let Some(s) = v.as_str() {
        return Some(CollectionMember {
            id: s.to_string(),
            role: None,
            is_audio_track: false,
            audio_track_channels: None,
            track_index: None,
        });
    }
    let id = nonempty_str(v.get("id"))?;
    let cm = v.get("container_mapping");
    let audio = cm.and_then(|c| c.get("audio_track"));
    let channels = audio.and_then(|a| {
        a.get("channels")
            .or_else(|| a.get("channel_count"))
            .and_then(|c| match c {
                Value::Array(arr) => u32::try_from(arr.len()).ok(),
                other => u32_of(other),
            })
    });
    Some(CollectionMember {
        id,
        role: nonempty_str(v.get("role")),
        is_audio_track: audio.is_some(),
        audio_track_channels: channels.filter(|c| *c > 0),
        track_index: cm.and_then(|c| c.get("track_index")).and_then(u32_of),
    })
}

/// Parse one segment object from a listing into the shared [`MediaSegment`].
pub fn parse_segment(v: &Value) -> Result<MediaSegment, TamsError> {
    let proto = |m: String| TamsError::unavailable(UnavailableKind::Protocol, m);
    let object_id = nonempty_str(v.get("object_id"))
        .ok_or_else(|| proto("segment without object_id".into()))?;
    let tr: TimeRange = v
        .get("timerange")
        .and_then(Value::as_str)
        .ok_or_else(|| proto(format!("segment {object_id}: missing timerange")))?
        .parse()
        .map_err(|e| proto(format!("segment {object_id}: {e}")))?;
    let (start_ns, end_ns) = tr.bounds().ok_or_else(|| {
        proto(format!(
            "segment {object_id}: timerange is empty or unbounded"
        ))
    })?;
    let ts_offset_ns = match v.get("ts_offset").and_then(Value::as_str) {
        Some(s) => {
            parse_timestamp(s).map_err(|e| proto(format!("segment {object_id}: ts_offset: {e}")))?
        }
        None => 0,
    };
    let object_range_ns = match v.get("object_timerange").and_then(Value::as_str) {
        Some(s) => {
            let r: TimeRange = s
                .parse()
                .map_err(|e| proto(format!("segment {object_id}: object_timerange: {e}")))?;
            r.bounds()
        }
        None => None,
    };
    let mut urls = Vec::new();
    if let Some(arr) = v.get("get_urls").and_then(Value::as_array) {
        for u in arr {
            let url = u.as_str().or_else(|| u.get("url").and_then(Value::as_str));
            if let Some(url) = url {
                match reqwest::Url::parse(url) {
                    Ok(p) if matches!(p.scheme(), "http" | "https") => urls.push(url.to_string()),
                    _ => tracing::warn!(
                        "segment {object_id}: ignoring unusable get_url {}",
                        redact_url(url)
                    ),
                }
            }
        }
    }
    Ok(MediaSegment {
        object_id,
        urls,
        start_ns,
        end_ns,
        ts_offset_ns,
        object_range_ns,
    })
}

/// Parameters of a segment listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentQuery {
    pub timerange: Option<TimeRange>,
    /// Page size requested from the store.
    pub limit: Option<u32>,
    pub reverse_order: bool,
    /// Ask for `object_timerange` (sub-object trimming). Default true.
    pub include_object_timerange: bool,
    /// Long-poll: hold the first page until a segment newer than this (TAI ns) exists.
    /// Ignored by stores without the gateway extension.
    pub newer_than: Option<i64>,
    /// Long-poll hold time in ms (used with `newer_than`).
    pub wait_ms: Option<u64>,
}

impl Default for SegmentQuery {
    fn default() -> Self {
        SegmentQuery {
            timerange: None,
            limit: None,
            reverse_order: false,
            include_object_timerange: true,
            newer_than: None,
            wait_ms: None,
        }
    }
}

impl SegmentQuery {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn timerange(mut self, tr: TimeRange) -> Self {
        self.timerange = Some(tr);
        self
    }
    pub fn limit(mut self, n: u32) -> Self {
        self.limit = Some(n);
        self
    }
    pub fn reverse_order(mut self, v: bool) -> Self {
        self.reverse_order = v;
        self
    }
    pub fn include_object_timerange(mut self, v: bool) -> Self {
        self.include_object_timerange = v;
        self
    }
    pub fn long_poll(mut self, newer_than_ns: i64, wait_ms: u64) -> Self {
        self.newer_than = Some(newer_than_ns);
        self.wait_ms = Some(wait_ms);
        self
    }
}

/// Opaque position of the next page of a listing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PageToken(pub(crate) PageTokenInner);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum PageTokenInner {
    /// `X-Paging-NextKey`, sent back as the `page` query parameter.
    Key(String),
    /// `Link: <url>; rel="next"`, already validated as same-origin.
    Url(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SegmentPage {
    pub segments: Vec<MediaSegment>,
    pub next: Option<PageToken>,
}

/// Extract the `rel="next"` target from a `Link` header value (absolute or relative).
pub(crate) fn link_next(header: &str) -> Option<String> {
    let mut rest = header;
    while let Some(lt) = rest.find('<') {
        let after = &rest[lt + 1..];
        let gt = after.find('>')?;
        let target = &after[..gt];
        let tail = &after[gt + 1..];
        let params_end = tail.find('<').unwrap_or(tail.len());
        let params = &tail[..params_end];
        let is_next = params.split(';').any(|p| {
            let p = p.trim().trim_start_matches(',').trim();
            let p = p.replace(' ', "");
            p == "rel=\"next\"" || p == "rel=next"
        });
        if is_next {
            return Some(target.to_string());
        }
        rest = &tail[params_end..];
    }
    None
}

/// When a presigned URL expires, from its query: AWS SigV4 (`X-Amz-Date` +
/// `X-Amz-Expires`) or an absolute `Expires=<epoch secs>`. `None` if unknown.
pub fn presigned_expiry(url: &str) -> Option<SystemTime> {
    let u = reqwest::Url::parse(url).ok()?;
    let q = |name: &str| {
        u.query_pairs()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.into_owned())
    };
    if let (Some(date), Some(exp)) = (q("X-Amz-Date"), q("X-Amz-Expires")) {
        let start = parse_amz_date(&date)?;
        return Some(start + Duration::from_secs(exp.parse().ok()?));
    }
    q("Expires")
        .and_then(|e| e.parse::<u64>().ok())
        .and_then(|s| UNIX_EPOCH.checked_add(Duration::from_secs(s)))
}

/// `YYYYMMDDTHHMMSSZ` to a `SystemTime`.
fn parse_amz_date(s: &str) -> Option<SystemTime> {
    let b = s.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(4..6)?, n(6..8)?);
    let (hh, mm, ss) = (n(9..11)?, n(11..13)?, n(13..15)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    // days_from_civil (Howard Hinnant)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hh * 3600 + mm * 60 + ss;
    UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(secs).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn flow_video() {
        let f = Flow::parse(&json!({
            "id": "f1", "source_id": "s1", "format": FORMAT_VIDEO, "codec": "video/h264",
            "container": "video/mp2t",
            "essence_parameters": {"frame_rate": {"numerator": 25, "denominator": 1},
                                   "frame_width": 1280, "frame_height": 720}
        }))
        .unwrap();
        assert_eq!(f.kind, FlowKind::Video);
        assert_eq!(f.essence.frame_rate, Some((25, 1)));
        assert_eq!((f.essence.width, f.essence.height), (Some(1280), Some(720)));
        assert_eq!(f.codec.as_deref(), Some("video/h264"));
    }

    #[test]
    fn frame_rate_shapes() {
        assert_eq!(
            parse_frame_rate(&json!({"numerator": 30000, "denominator": 1001})),
            Some((30000, 1001))
        );
        assert_eq!(parse_frame_rate(&json!({"numerator": 25})), Some((25, 1)));
        assert_eq!(parse_frame_rate(&json!("24000/1001")), Some((24000, 1001)));
        assert_eq!(parse_frame_rate(&json!(50)), Some((50, 1)));
        assert_eq!(
            parse_frame_rate(&json!({"numerator": 0, "denominator": 1})),
            None
        );
        assert_eq!(parse_frame_rate(&json!(null)), None);
    }

    #[test]
    fn flow_multi_members() {
        let f = Flow::parse(&json!({
            "id": "m", "format": FORMAT_MULTI, "container": "video/mp2t",
            "flow_collection": [
                {"id": "v", "role": "video", "container_mapping": {"track_index": 0}},
                {"id": "a", "role": "audio", "container_mapping": {"track_index": 1, "audio_track": {"channels": 2}}},
                "plain-id"
            ]
        }))
        .unwrap();
        assert_eq!(f.kind, FlowKind::Multi);
        assert_eq!(f.collection.len(), 3);
        assert!(!f.collection[0].is_audio_track);
        assert!(f.collection[1].is_audio_track);
        assert_eq!(f.collection[1].audio_track_channels, Some(2));
        assert_eq!(f.collection[1].track_index, Some(1));
        assert_eq!(f.collection[2].id, "plain-id");
    }

    #[test]
    fn segment_full() {
        let s = parse_segment(&json!({
            "object_id": "b/o", "timerange": "[10:0_12:0)", "ts_offset": "-2:0",
            "object_timerange": "[0:500000000_2:500000000)",
            "get_urls": [{"url": "https://s3.example/o?sig=1", "label": "a"}, "http://x/y", {"url": "ftp://nope"}, {"label": "no url"}]
        }))
        .unwrap();
        assert_eq!((s.start_ns, s.end_ns), (10_000_000_000, 12_000_000_000));
        assert_eq!(s.ts_offset_ns, -2_000_000_000);
        assert_eq!(s.object_range_ns, Some((500_000_000, 2_500_000_000)));
        assert_eq!(s.urls, vec!["https://s3.example/o?sig=1", "http://x/y"]);
    }

    #[test]
    fn segment_minimal_and_errors() {
        let s = parse_segment(&json!({"object_id": "o", "timerange": "[1:0_2:0)"})).unwrap();
        assert_eq!(s.ts_offset_ns, 0);
        assert!(s.object_range_ns.is_none() && s.urls.is_empty());
        for bad in [
            json!({"timerange": "[1:0_2:0)"}),
            json!({"object_id": "o"}),
            json!({"object_id": "o", "timerange": "[1:0_"}),
            json!({"object_id": "o", "timerange": "()"}),
            json!({"object_id": "o", "timerange": "[1:0_2:0)", "ts_offset": "bogus"}),
            json!({"object_id": "o", "timerange": "[1:0_2:0)", "object_timerange": "bogus"}),
        ] {
            assert!(
                matches!(
                    parse_segment(&bad),
                    Err(TamsError::Unavailable {
                        kind: UnavailableKind::Protocol,
                        ..
                    })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn link_header() {
        assert_eq!(
            link_next("</x?page=9>; rel=\"next\"").as_deref(),
            Some("/x?page=9")
        );
        assert_eq!(
            link_next("<https://a/p1>; rel=\"prev\", <https://a/p3>; rel=next").as_deref(),
            Some("https://a/p3")
        );
        assert_eq!(link_next("<x>; rel=\"prev\""), None);
        assert_eq!(link_next(""), None);
        assert_eq!(link_next("garbage"), None);
    }

    #[test]
    fn presigned_expiry_parsing() {
        // 2024-01-01T00:00:00Z = 1704067200
        let e = presigned_expiry(
            "https://s3/o?X-Amz-Date=20240101T000000Z&X-Amz-Expires=3600&X-Amz-Signature=z",
        )
        .unwrap();
        assert_eq!(e, UNIX_EPOCH + Duration::from_secs(1_704_067_200 + 3600));
        assert_eq!(
            presigned_expiry("https://s3/o?Expires=1700000000").unwrap(),
            UNIX_EPOCH + Duration::from_secs(1_700_000_000)
        );
        assert_eq!(presigned_expiry("https://s3/o"), None);
        assert_eq!(
            presigned_expiry("https://s3/o?X-Amz-Date=bogus&X-Amz-Expires=1"),
            None
        );
        // leap day
        assert_eq!(
            presigned_expiry("https://s3/o?X-Amz-Date=20240229T120000Z&X-Amz-Expires=0").unwrap(),
            UNIX_EPOCH + Duration::from_secs(1_709_208_000)
        );
    }
}
